use super::*;
use std::borrow::Cow;

pub(super) fn action_kind(action: &HookAction) -> &'static str {
    match action {
        HookAction::AppendSystemBlock { .. } => "append_system_block",
        HookAction::PatchRequest(_) => "patch_request",
        HookAction::PatchResponse(_) => "patch_response",
        HookAction::PatchToolResult(_) => "patch_tool_result",
        HookAction::ExposeTool(_) => "expose_tool",
        HookAction::ExposeGenerate { .. } => "expose_generate",
        HookAction::ExposeRead { .. } => "expose_read",
        HookAction::Respond(_) => "respond",
        HookAction::Reject(_) => "reject",
        HookAction::StreamAbort { .. } => "stream_abort",
    }
}

pub(super) async fn invoke_hook(
    session: &mut dyn HookSession,
    event: HookEvent<'_>,
    hook_id: &HookId,
    cancellation: stravia_runtime_contract::CancellationToken,
) -> Result<ActionBatch, HookError> {
    let event_kind = event.kind();
    let started = std::time::Instant::now();
    let (result, failure_kind) = match await_with_cancellation(
        std::panic::AssertUnwindSafe(session.handle(event)).catch_unwind(),
        cancellation,
    )
    .await
    {
        Err(()) => {
            tracing::warn!(
                hook_id = %hook_id,
                event = ?event_kind,
                elapsed_ms = started.elapsed().as_millis() as u64,
                error_kind = "cancelled",
                "hook failed"
            );
            return Err(HookError::Cancelled {
                hook_id: hook_id.clone(),
            });
        }
        Ok(Ok(result)) => (result, None),
        Ok(Err(_)) => (Err("hook panicked".into()), Some("panic")),
    };
    match &result {
        Ok(batch) => {
            let actions: Vec<&'static str> = batch.actions.iter().map(action_kind).collect();
            tracing::info!(
                hook_id = %hook_id,
                event = ?event_kind,
                elapsed_ms = started.elapsed().as_millis() as u64,
                action_count = actions.len(),
                actions = ?actions,
                "hook completed"
            );
        }
        Err(_) => tracing::warn!(
            hook_id = %hook_id,
            event = ?event_kind,
            elapsed_ms = started.elapsed().as_millis() as u64,
            error_kind = failure_kind.unwrap_or("returned"),
            "hook failed"
        ),
    }
    result.map_err(|message| HookError::Failed {
        hook_id: hook_id.clone(),
        message,
    })
}

pub(super) async fn await_with_cancellation<F, T>(
    future: F,
    cancellation: stravia_runtime_contract::CancellationToken,
) -> Result<T, ()>
where
    F: Future<Output = T>,
{
    tokio::pin!(future);
    tokio::select! {
        result = &mut future => Ok(result),
        _ = cancellation.cancelled() => Err(()),
    }
}

pub(super) fn should_skip_for_partial(
    descriptor: &HookDescriptor,
    completeness: &ContextCompleteness,
) -> bool {
    descriptor.requires_full_context && matches!(completeness, ContextCompleteness::Partial { .. })
}

pub(super) fn apply_response_actions(
    hook_id: &HookId,
    event: EventKind,
    response: &mut AiResponse,
    batch: ActionBatch,
) -> Result<(HookControl, bool), HookError> {
    let original = response.clone();
    let mut staged = response.clone();
    let mut control = None;
    let modified = batch.actions.iter().any(|action| {
        matches!(
            action,
            HookAction::PatchResponse(patch) if patch.modifies_client_output()
        )
    });

    for action in batch.actions {
        match action {
            HookAction::PatchResponse(patch) => {
                apply_response_patch(&mut staged, patch)
                    .map_err(|message| invalid_action(hook_id, event, message))?;
            }
            HookAction::Reject(rejection) if event == EventKind::UpstreamResponse => {
                set_control(hook_id, event, &mut control, HookControl::Reject(rejection))?;
            }
            HookAction::Respond(replacement) if event == EventKind::UpstreamResponse => {
                set_control(
                    hook_id,
                    event,
                    &mut control,
                    HookControl::Respond(replacement),
                )?;
            }
            HookAction::StreamAbort { message } => set_control(
                hook_id,
                event,
                &mut control,
                HookControl::StreamAbort { message },
            )?,
            HookAction::AppendSystemBlock { .. }
            | HookAction::PatchRequest(_)
            | HookAction::PatchToolResult(_)
            | HookAction::ExposeTool(_)
            | HookAction::ExposeGenerate { .. }
            | HookAction::ExposeRead { .. }
            | HookAction::Respond(_)
            | HookAction::Reject(_) => {
                return Err(invalid_action(
                    hook_id,
                    event,
                    "action is not valid during this response stage",
                ));
            }
        }
    }
    validate_response_protected_fields(&original, &staged)
        .map_err(|message| invalid_action(hook_id, event, message))?;
    *response = staged;
    Ok((control.unwrap_or(HookControl::Continue), modified))
}

pub(super) fn apply_response_patch(
    response: &mut AiResponse,
    patch: ResponsePatch,
) -> Result<(), String> {
    match patch {
        ResponsePatch::ReplaceCanonical(next) => *response = *next,
        ResponsePatch::SetContent(content) => response.replace_output_text(content),
        ResponsePatch::SetReasoning(reasoning) => {
            let replacement = reasoning.clone().unwrap_or_default();
            let mut found = false;
            for item in &mut response.items {
                if item.set_reasoning_text(if found { "" } else { &replacement }) {
                    found = true;
                }
            }
            if !found && let Some(reasoning) = reasoning {
                response.push_reasoning(reasoning, None);
            }
        }
        ResponsePatch::ReplaceItems(items) => response.items = items,
        ResponsePatch::SetToolArguments { call_id, arguments } => {
            serde_json::from_str::<serde_json::Value>(&arguments)
                .map_err(|error| format!("tool arguments are not valid JSON: {error}"))?;
            let mut found = false;
            for call in response.tool_calls_mut() {
                if call.id.as_str() == call_id.as_str() {
                    call.arguments = arguments.clone();
                    found = true;
                }
            }
            if !found {
                return Err(format!("tool call not found: {call_id}"));
            }
        }
        ResponsePatch::SetTrustedMediaTurnIds(turn_ids) => {
            response.trusted_media_turn_ids = turn_ids;
        }
    }
    Ok(())
}

pub(super) fn validate_response_protected_fields(
    original: &AiResponse,
    candidate: &AiResponse,
) -> Result<(), String> {
    if original.id != candidate.id {
        return Err("response id is read-only".into());
    }
    if original.model != candidate.model {
        return Err("response model is read-only".into());
    }
    if original.stop_reason != candidate.stop_reason {
        return Err("stop reason is read-only".into());
    }
    let original_signatures = original
        .protected_reasoning_signatures()
        .collect::<Vec<_>>();
    let candidate_signatures = candidate
        .protected_reasoning_signatures()
        .collect::<Vec<_>>();
    if original_signatures != candidate_signatures {
        return Err("reasoning signature is read-only".into());
    }
    if serde_json::to_value(&original.usage).ok() != serde_json::to_value(&candidate.usage).ok() {
        return Err("usage is read-only".into());
    }
    if serde_json::to_value(&original.error).ok() != serde_json::to_value(&candidate.error).ok() {
        return Err("response error is read-only".into());
    }
    if tool_call_identities(original) != tool_call_identities(candidate) {
        return Err("tool call ownership, ids, and names are read-only".into());
    }
    // 工具入参在此不做 JSON 校验：客户端工具的参数字节必须原样透传；
    // 平台工具的参数错误在执行边界以 is_error 结果交回模型，绝不失败响应。
    Ok(())
}

pub(super) fn tool_call_identities(
    response: &AiResponse,
) -> Vec<(stravia_runtime_contract::protocol::ir::ToolCallId, String)> {
    response
        .tool_calls()
        .map(|call| (call.id.clone(), call.name.clone()))
        .collect()
}

pub(super) fn apply_tool_result_actions(
    hook_id: &HookId,
    result: &mut PlatformToolResult,
    batch: ActionBatch,
) -> Result<HookControl, HookError> {
    let mut staged = result.clone();
    for action in batch.actions {
        match action {
            HookAction::PatchToolResult(ToolResultPatch::SetContent(content)) => {
                staged.content = content;
                staged.content_kind =
                    stravia_runtime_contract::protocol::ir::ToolResultContentKind::Json;
            }
            HookAction::PatchToolResult(ToolResultPatch::SetError(is_error)) => {
                staged.is_error = is_error;
            }
            HookAction::PatchToolResult(ToolResultPatch::SetMetadata(metadata)) => {
                staged.metadata = metadata;
            }
            _ => {
                return Err(invalid_action(
                    hook_id,
                    EventKind::ToolResult,
                    "action is not valid during ToolResult",
                ));
            }
        }
    }
    *result = staged;
    Ok(HookControl::Continue)
}
pub(super) struct ToolExposure<'a> {
    pub tools: &'a mut HashMap<String, ToolId>,
    pub specs: &'a mut HashMap<String, ToolSpec>,
    pub read_scope: &'a mut ReadExposureScope,
    pub generation_models:
        &'a mut Option<Arc<crate::media_generation::config::AvailableGenerationModels>>,
    pub advertised_read_scope: &'a mut ReadExposureScope,
    pub inject_activity_title: bool,
}

pub(super) fn apply_request_actions(
    hook_id: &HookId,
    request: &mut AiRequest,
    current: &mut Arc<ContextSnapshot>,
    input_start: usize,
    exposure: &mut ToolExposure<'_>,
    registry: &PlatformToolRegistry,
    batch: ActionBatch,
) -> Result<RequestHookOutcome, HookError> {
    if batch.actions.is_empty() {
        return Ok(RequestHookOutcome {
            control: HookControl::Continue,
            history_edits: Vec::new(),
            refresh_context: false,
        });
    }
    let rewrites_history = batch.actions.iter().any(|action| {
        matches!(action, HookAction::PatchRequest(patch) if matches!(patch.as_ref(), RequestPatch::ReplaceContextSpans(_)))
    });
    let rewrites_input = batch.actions.iter().any(|action| {
        matches!(action, HookAction::PatchRequest(patch) if matches!(patch.as_ref(), RequestPatch::SpliceInput { .. }))
    });
    let prefix_len = if rewrites_history {
        0
    } else if rewrites_input {
        input_start
    } else {
        request.items.len()
    };
    // 事务只复制尚未处理的输入。已提交历史在提交/失败两条路径都原样移回，
    // 路由和工具参数变更不会为了暂存而克隆旧图片、思考或工具结果。
    let mut prefix = std::mem::take(&mut request.items);
    request.items = prefix.split_off(prefix_len);
    let result = apply_request_actions_staged(
        hook_id,
        request,
        current,
        InputScope {
            start: input_start.saturating_sub(prefix_len),
            offset: prefix_len,
        },
        exposure,
        registry,
        batch,
    );
    prefix.append(&mut request.items);
    request.items = prefix;
    if result.as_ref().is_ok_and(|outcome| outcome.refresh_context) {
        let completeness = ContextCompleteness::from_request(request);
        Arc::make_mut(current).update_from_request(request, completeness);
    }
    result
}

#[derive(Clone, Copy)]
struct InputScope {
    /// 暂存请求内未处理输入的起点。
    start: usize,
    /// 暂存 items 在完整执行历史中的偏移。
    offset: usize,
}

fn apply_request_actions_staged(
    hook_id: &HookId,
    request: &mut AiRequest,
    current: &mut Arc<ContextSnapshot>,
    input: InputScope,
    exposure: &mut ToolExposure<'_>,
    registry: &PlatformToolRegistry,
    batch: ActionBatch,
) -> Result<RequestHookOutcome, HookError> {
    let mut staged_request = Cow::Borrowed(&*request);
    let mut staged_context = current.clone();
    let mut staged_tools = exposure.tools.clone();
    let mut staged_tool_specs = exposure.specs.clone();
    let mut staged_read_scope = *exposure.read_scope;
    let mut staged_generation_models = None;
    let mut staged_advertised_read_scope = *exposure.advertised_read_scope;
    let mut protected_specs: HashMap<String, ToolSpec> = staged_request
        .tools
        .iter()
        .flatten()
        .map(|tool| (tool.name.clone(), tool.clone()))
        .collect();
    protected_specs.extend(staged_tool_specs.clone());
    let mut control = None;
    let mut history_edits = Vec::new();
    let mut refresh_context = false;

    for action in batch.actions {
        match action {
            HookAction::AppendSystemBlock {
                id,
                content,
                priority,
            } => {
                if id.trim().is_empty() || content.trim().is_empty() {
                    return Err(invalid_action(
                        hook_id,
                        EventKind::Request,
                        "Empty system block id or content",
                    ));
                }
                staged_request
                    .to_mut()
                    .meta
                    .system_blocks
                    .insert(id, (priority, content));
            }
            HookAction::PatchRequest(patch) => {
                if refresh_context && matches!(patch.as_ref(), RequestPatch::ReplaceContextSpans(_))
                {
                    Arc::make_mut(&mut staged_context).update_from_request(
                        &staged_request,
                        ContextCompleteness::from_request(&staged_request),
                    );
                }
                let (edit, refresh) = apply_request_patch(
                    staged_request.to_mut(),
                    &mut staged_context,
                    input,
                    *patch,
                )
                .map_err(|message| invalid_action(hook_id, EventKind::Request, message))?;
                history_edits.extend(edit);
                refresh_context |= refresh;
            }
            HookAction::ExposeRead { scope, advertised } => {
                let tool_id = ToolId::new("stravia-read");
                let provider_name = "StraviaRead".to_string();
                let mut spec = match staged_tool_specs.get(&provider_name) {
                    Some(spec) => spec.clone(),
                    None => {
                        registry
                            .expose(&tool_id, &HashSet::new(), exposure.inject_activity_title)
                            .map_err(|error| {
                                invalid_action(hook_id, EventKind::Request, error.to_string())
                            })?
                            .spec
                    }
                };
                // 合并执行范围与展示范围，由单一事实源统一渲染 StraviaRead 描述。
                staged_read_scope = staged_read_scope.union(scope);
                staged_advertised_read_scope =
                    staged_advertised_read_scope.union(advertised.unwrap_or(scope));
                let raw_read_schema = stravia_web_access_contract::read_path::model_input_schema();
                spec.parameters = if exposure.inject_activity_title {
                    crate::hook::activity::inject_activity_title_parameter(
                        raw_read_schema,
                        spec.strict.unwrap_or(false),
                    )
                } else {
                    raw_read_schema
                };
                spec.description = Some(crate::public_tools::read::render_description(
                    staged_advertised_read_scope,
                ));
                let tools = staged_request.to_mut().tools.get_or_insert_with(Vec::new);
                tools.retain(|tool| tool.name != provider_name);
                tools.push(spec.clone());
                protected_specs.insert(provider_name.clone(), spec.clone());
                staged_tools.insert(provider_name.clone(), tool_id);
                staged_tool_specs.insert(provider_name, spec);
            }
            HookAction::ExposeGenerate { image, speech } => {
                let tool_id = ToolId::new(crate::media_generation::platform::TOOL_ID);
                if staged_tools.values().any(|exposed| exposed == &tool_id) {
                    continue;
                }
                let existing_names: HashSet<String> = staged_request
                    .tools
                    .iter()
                    .flatten()
                    .map(|tool| tool.name.clone())
                    .chain(staged_tools.keys().cloned())
                    .collect();
                let mut exposed = registry
                    .expose(&tool_id, &existing_names, exposure.inject_activity_title)
                    .map_err(|error| {
                        invalid_action(hook_id, EventKind::Request, error.to_string())
                    })?;
                crate::media_generation::platform::apply_scope(
                    &mut exposed.spec,
                    &image,
                    &speech,
                    exposure.inject_activity_title,
                );
                staged_generation_models =
                    Some(crate::media_generation::config::AvailableGenerationModels {
                        image,
                        speech,
                    });
                if let Some(stravia_runtime_contract::protocol::ir::ToolChoice::Named { name }) =
                    staged_request.to_mut().tool_choice.as_mut()
                    && registry.external_name(&tool_id) == Some(name.as_str())
                    && protected_specs.contains_key(name)
                    && !existing_names.contains(name)
                {
                    name.clone_from(&exposed.provider_name);
                }
                protected_specs.insert(exposed.provider_name.clone(), exposed.spec.clone());
                staged_request
                    .to_mut()
                    .tools
                    .get_or_insert_with(Vec::new)
                    .push(exposed.spec.clone());
                staged_tools.insert(exposed.provider_name.clone(), tool_id);
                staged_tool_specs.insert(exposed.provider_name, exposed.spec);
            }
            HookAction::ExposeTool(tool_id) => {
                if staged_tools.values().any(|exposed| exposed == &tool_id) {
                    continue;
                }
                let existing_names: HashSet<String> = staged_request
                    .tools
                    .iter()
                    .flatten()
                    .map(|tool| tool.name.clone())
                    .chain(staged_tools.keys().cloned())
                    .collect();
                let exposed = registry
                    .expose(&tool_id, &existing_names, exposure.inject_activity_title)
                    .map_err(|error| {
                        invalid_action(hook_id, EventKind::Request, error.to_string())
                    })?;
                // A hook may adopt an explicit client declaration. Preserve its
                // forced selection through the registry's collision-safe rename,
                // but never redirect a still-present client-owned tool.
                if let Some(stravia_runtime_contract::protocol::ir::ToolChoice::Named { name }) =
                    staged_request.to_mut().tool_choice.as_mut()
                    && registry.external_name(&tool_id) == Some(name.as_str())
                    && protected_specs.contains_key(name)
                    && !existing_names.contains(name)
                {
                    name.clone_from(&exposed.provider_name);
                }
                protected_specs.insert(exposed.provider_name.clone(), exposed.spec.clone());
                staged_request
                    .to_mut()
                    .tools
                    .get_or_insert_with(Vec::new)
                    .push(exposed.spec.clone());
                staged_tools.insert(exposed.provider_name.clone(), tool_id);
                staged_tool_specs.insert(exposed.provider_name, exposed.spec);
            }
            HookAction::Respond(response) => set_control(
                hook_id,
                EventKind::Request,
                &mut control,
                HookControl::Respond(response),
            )?,
            HookAction::Reject(rejection) => set_control(
                hook_id,
                EventKind::Request,
                &mut control,
                HookControl::Reject(rejection),
            )?,
            HookAction::StreamAbort { .. } => {
                return Err(invalid_action(
                    hook_id,
                    EventKind::Request,
                    "StreamAbort is not valid during Request",
                ));
            }
            HookAction::PatchResponse(_) | HookAction::PatchToolResult(_) => {
                return Err(invalid_action(
                    hook_id,
                    EventKind::Request,
                    "response and tool-result patches are not valid during Request",
                ));
            }
        }
    }

    if let Cow::Owned(staged_request) = staged_request {
        *request = staged_request;
    }
    *current = staged_context;
    *exposure.tools = staged_tools;
    *exposure.specs = staged_tool_specs;
    *exposure.read_scope = staged_read_scope;
    if let Some(models) = staged_generation_models {
        *exposure.generation_models = Some(Arc::new(models));
    }
    *exposure.advertised_read_scope = staged_advertised_read_scope;
    Ok(RequestHookOutcome {
        control: control.unwrap_or(HookControl::Continue),
        history_edits,
        refresh_context,
    })
}

fn apply_request_patch(
    request: &mut AiRequest,
    current: &mut Arc<ContextSnapshot>,
    input: InputScope,
    patch: RequestPatch,
) -> Result<(Option<RequestHistoryEdit>, bool), String> {
    let mut refresh_context = false;
    match patch {
        RequestPatch::SpliceInput { range, items } => {
            let input_len = request
                .items
                .len()
                .checked_sub(input.start)
                .ok_or("processed input boundary is outside the request")?;
            if range.start > range.end || range.end > input_len {
                return Err("input rewrite is outside the unprocessed input".into());
            }
            let inserted = items.len();
            let start = input.start + range.start;
            let end = input.start + range.end;
            request.items.splice(start..end, items);
            return Ok((
                Some(RequestHistoryEdit::Splice {
                    range: input.offset + start..input.offset + end,
                    inserted,
                }),
                true,
            ));
        }
        RequestPatch::SetMediaRouting(plan) => request.meta.media_routing = plan,
        RequestPatch::SetModel(model) => {
            if model.trim().is_empty() {
                return Err("model cannot be empty".into());
            }
            request.model = model;
        }
        RequestPatch::SetSystem(system) => {
            request.instructions = system;
            request
                .parameters
                .reset(stravia_runtime_contract::protocol::ir::ParameterReset::Instructions);
            refresh_context = true;
        }
        RequestPatch::SetGeneration(generation) => request.generation = generation,
        RequestPatch::ReplaceTools(tools) => request.tools = tools,
        RequestPatch::SetToolChoice(tool_choice) => request.tool_choice = tool_choice,
        RequestPatch::SetParameters(parameters) => {
            request.parameters = *parameters;
            refresh_context = true;
        }
        RequestPatch::ReplaceContextSpans(rewrites) => {
            let current = Arc::make_mut(current);
            current
                .apply_rewrites(&rewrites)
                .map_err(|error| error.to_string())?;
            current.write_to_request(request);
            return Ok((Some(RequestHistoryEdit::ReplaceContext), false));
        }
    }
    Ok((None, refresh_context))
}
pub(super) fn redact_vendor_map(
    values: &std::collections::HashMap<String, serde_json::Value>,
) -> std::collections::HashMap<String, serde_json::Value> {
    values
        .iter()
        .filter(|(key, _)| !crate::hook::is_secret_key(key))
        .map(|(key, value)| (key.clone(), crate::hook::redact_vendor_value(value)))
        .collect()
}

pub(super) fn hook_request_view(request: &AiRequest) -> Cow<'_, AiRequest> {
    let ingress = redact_vendor_map(&request.meta.vendor.ingress);
    let passthrough_safe = redact_vendor_map(&request.meta.vendor.passthrough_safe);
    if request.meta.raw.is_none()
        && request.meta.vendor.egress.is_empty()
        && ingress == request.meta.vendor.ingress
        && passthrough_safe == request.meta.vendor.passthrough_safe
    {
        return Cow::Borrowed(request);
    }
    let mut view = request.clone();
    view.meta.raw = None;
    view.meta.vendor.egress.clear();
    view.meta.vendor.ingress = ingress;
    view.meta.vendor.passthrough_safe = passthrough_safe;
    Cow::Owned(view)
}

pub(super) fn set_control(
    hook_id: &HookId,
    event: EventKind,
    current: &mut Option<HookControl>,
    next: HookControl,
) -> Result<(), HookError> {
    if current.is_some() {
        return Err(invalid_action(
            hook_id,
            event,
            "an action batch can contain only one control action",
        ));
    }
    *current = Some(next);
    Ok(())
}

pub(super) fn invalid_action(
    hook_id: &HookId,
    event: EventKind,
    message: impl Into<String>,
) -> HookError {
    HookError::InvalidAction {
        hook_id: hook_id.clone(),
        event,
        message: message.into(),
    }
}
