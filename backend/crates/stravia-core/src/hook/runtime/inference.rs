use super::*;
use crate::tool_execution::DetachedPlatformExecution;

impl HookRuntime {
    pub fn new(hooks: Vec<Arc<dyn Hook>>) -> Self {
        Self::with_tools(hooks, PlatformToolRegistry::default())
    }

    pub fn with_tools(hooks: Vec<Arc<dyn Hook>>, tools: PlatformToolRegistry) -> Self {
        Self {
            hooks: hooks.into(),
            forwarded_request_headers: Arc::default(),
            tools,
            dynamic_tool_loaders: Arc::from([]),
        }
    }

    pub(crate) fn set_forwarded_request_headers(
        &mut self,
        names: Vec<String>,
    ) -> anyhow::Result<()> {
        let mut allowed = Vec::new();
        for name in names {
            let name = http::HeaderName::try_from(name)?;
            let lower = name.as_str();
            if crate::plugin::network::is_sensitive_header_name(lower)
                || lower.starts_with("proxy-")
                || lower.contains("apikey")
                || lower.starts_with("x-auth_")
                || matches!(
                    lower,
                    "www-authenticate" | "x-stravia-csrf" | "x-stravia-approval" | "x-auth"
                )
            {
                tracing::warn!(
                    header = lower,
                    "sensitive request header excluded from hooks"
                );
            } else if allowed.len() < 32 && !allowed.contains(&name) {
                allowed.push(name);
            }
        }
        self.forwarded_request_headers = if allowed.is_empty() {
            Arc::default()
        } else {
            allowed.into()
        };
        Ok(())
    }

    pub(crate) fn custom_headers(
        &self,
        headers: &http::HeaderMap,
    ) -> std::collections::BTreeMap<String, String> {
        let mut selected = std::collections::BTreeMap::new();
        let mut remaining = 8192;
        for name in self.forwarded_request_headers.iter() {
            // 不接受重复或二进制值，避免中间件与 Hook 看到不同的归因。
            let mut values = headers.get_all(name).iter();
            if let Some(value) = values.next()
                && values.next().is_none()
                && !value.is_sensitive()
                && value.as_bytes().len() <= 4096
                && let Ok(text) = value.to_str()
                && !text.bytes().any(|b| b.is_ascii_control())
            {
                let text = text.trim();
                let size = name.as_str().len() + text.len();
                if !text.is_empty() && size <= remaining {
                    remaining -= size;
                    selected.insert(name.to_string(), text.to_owned());
                }
            }
        }
        selected
    }

    pub(crate) fn with_dynamic_tool_loaders(
        mut self,
        loaders: Vec<Arc<dyn super::types::DynamicPlatformToolLoader>>,
    ) -> Self {
        self.dynamic_tool_loaders = loaders.into();
        self
    }

    pub fn descriptors(&self) -> Vec<HookDescriptor> {
        self.hooks.iter().map(|hook| hook.descriptor()).collect()
    }

    pub(crate) fn begin(
        &self,
        context: SessionContext,
        request: &AiRequest,
        completeness: ContextCompleteness,
        processed_input_items: usize,
    ) -> Result<InferenceRun, HookError> {
        if processed_input_items > request.items.len() {
            return Err(HookError::Runtime {
                message: "processed input boundary is outside the request".into(),
            });
        }
        let sessions = self
            .hooks
            .iter()
            .map(|hook| {
                std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                    let descriptor = hook.descriptor();
                    RuntimeSession {
                        descriptor,
                        session: hook.create_session(&context),
                        delayed_events: 0,
                        held_variants: Vec::new(),
                    }
                }))
                .map_err(|_| HookError::Runtime {
                    message: "hook session creation panicked".into(),
                })
            })
            .collect::<Result<Vec<_>, _>>()?;
        // Only Request events expose snapshots. Other stages and stream
        // transformers use completeness alone; platform tools receive their
        // read scope, not a snapshot.
        let original = sessions
            .iter()
            .any(|session| {
                session.descriptor.accepts(EventKind::Request)
                    && !should_skip_for_partial(&session.descriptor, &completeness)
            })
            .then(|| Arc::new(ContextSnapshot::from_request(request, completeness.clone())));
        let read_declared = request
            .tools
            .iter()
            .flatten()
            .any(|tool| tool.name == "StraviaRead");
        Ok(InferenceRun {
            cancellation: context.cancellation.clone(),
            context,
            original: original.clone(),
            current: original,
            completeness,
            sessions,
            route: None,
            round: 0,
            processed_input_items,
            tools: self.tools.clone(),
            dynamic_tool_loaders: Arc::clone(&self.dynamic_tool_loaders),
            dynamic_tools_loaded: false,
            resuming: false,
            exposed_tools: HashMap::new(),
            private_tools: HashMap::new(),
            direct_delivery: None,
            exposed_tool_specs: HashMap::new(),
            tool_feedback_alias: None,
            tool_feedback_enabled: false,
            tool_feedback_rounds: 0,
            read_scope: if read_declared {
                ReadExposureScope::FULL
            } else {
                ReadExposureScope::NONE
            },
            advertised_read_scope: ReadExposureScope::NONE,
            image_intent: crate::model_turn::NativeImageIntent::from_request(request),
            generate_declared: request
                .tools
                .iter()
                .flatten()
                .any(|tool| tool.name == crate::media_generation::platform::TOOL_NAME),
            generation_models: None,
            active_generate_scope: GenerateExposureScope::default(),
            read_declared,
            inject_activity_title: true,
            skips: Vec::new(),
            stream_leg_open: false,
        })
    }
}

struct RuntimeSession {
    descriptor: HookDescriptor,
    session: Box<dyn HookSession>,
    delayed_events: usize,
    held_variants: Vec<SemanticVariant>,
}
pub(crate) struct InferenceRun {
    cancellation: stravia_runtime_contract::CancellationToken,
    context: SessionContext,
    original: Option<Arc<ContextSnapshot>>,
    current: Option<Arc<ContextSnapshot>>,
    completeness: ContextCompleteness,
    sessions: Vec<RuntimeSession>,
    route: Option<RouteContext>,
    pub(super) round: u32,
    processed_input_items: usize,
    tools: PlatformToolRegistry,
    dynamic_tool_loaders: Arc<[Arc<dyn super::types::DynamicPlatformToolLoader>]>,
    dynamic_tools_loaded: bool,
    resuming: bool,
    exposed_tools: HashMap<String, ToolId>,
    private_tools: HashMap<String, ToolId>,
    direct_delivery: Option<(String, String)>,
    exposed_tool_specs: HashMap<String, ToolSpec>,
    tool_feedback_alias: Option<String>,
    tool_feedback_enabled: bool,
    tool_feedback_rounds: u8,
    read_scope: ReadExposureScope,
    advertised_read_scope: ReadExposureScope,
    image_intent: crate::model_turn::NativeImageIntent,
    generate_declared: bool,
    generation_models: Option<Arc<crate::media_generation::config::AvailableGenerationModels>>,
    active_generate_scope: GenerateExposureScope,
    read_declared: bool,
    inject_activity_title: bool,
    skips: Vec<HookSkip>,
    stream_leg_open: bool,
}

impl InferenceRun {
    /// 每次尝试均使用未受上一目标裁剪的计划。
    pub(crate) fn client_tool_plan(&self) -> crate::model_turn::ClientToolPlan {
        crate::model_turn::ClientToolPlan {
            read: self.advertised_read_scope,
            generation_models: self.generation_models.clone(),
            generate_declared: self.generate_declared,
            native_image: self.image_intent,
            activity_title: self.inject_activity_title,
        }
    }

    /// 在流式工具调用可执行之前锁定本轮成功目标的生成范围。
    pub(crate) fn select_generate_scope(&mut self, scope: GenerateExposureScope) {
        self.active_generate_scope = scope;
    }

    pub(crate) fn set_platform_tool_display(
        &mut self,
        display: stravia_runtime_contract::hook::PlatformToolDisplay,
    ) {
        self.inject_activity_title =
            display == stravia_runtime_contract::hook::PlatformToolDisplay::Auto;
    }

    pub(crate) fn platform_activity_result(
        &self,
        id: &ToolId,
        raw_arguments: &str,
        result: &PlatformToolResult,
    ) -> Option<stravia_runtime_contract::protocol::ir::PlatformToolActivityResult> {
        self.tools.activity_result(id, raw_arguments, result)
    }

    pub(crate) async fn finish_marker_deliveries(
        &mut self,
        executions: Vec<crate::StartedMarkerDelivery>,
    ) -> Result<(), crate::history_marker::HistoryMarkerError> {
        for mut execution in executions {
            let raw_result = execution.result().await?;
            let _ = self.complete_marker_delivery(execution, raw_result).await?;
        }
        Ok(())
    }

    pub(crate) async fn complete_marker_delivery(
        &mut self,
        execution: crate::StartedMarkerDelivery,
        raw_result: Option<PlatformToolResult>,
    ) -> Result<Option<PlatformToolResult>, crate::history_marker::HistoryMarkerError> {
        let Some(mut result) = raw_result else {
            execution.finish(None).await?;
            return Ok(None);
        };
        let hook_failure = if self.cancellation.is_cancelled() {
            Some("owning Inference Run disappeared before delivery processing".to_owned())
        } else {
            match self.on_tool_result(&mut result).await {
                Ok(HookControl::Continue) => None,
                Ok(
                    HookControl::Respond(_)
                    | HookControl::Reject(_)
                    | HookControl::StreamAbort { .. },
                ) => Some("ToolResult Hook attempted response control".to_owned()),
                Err(error) => Some(error.to_string()),
            }
        };
        if let Some(error) = hook_failure {
            tracing::error!(error, "ToolResult Hook failed for Platform Tool delivery");
            crate::tool_execution::delivery_processing_error(&mut result);
        }
        let completed = result.clone();
        let reference = execution.marker_reference().to_owned();
        if let Some(text) = execution.finish(Some(result)).await? {
            self.direct_delivery = Some((reference, text));
        }
        Ok(Some(completed))
    }

    pub fn set_route(&mut self, route: RouteContext) {
        self.route = Some(route);
    }

    pub fn next_round(&mut self) {
        self.round += 1;
    }

    pub fn requires_terminal_buffering(&self) -> bool {
        // 组合可能用一组原生客户端调用替换模型产生的父调用；确定终态前不能先发半组帧。
        self.exposed_tools
            .values()
            .any(|id| self.tools.is_composite(id))
            || self.sessions.iter().any(|session| {
                session.session.requires_terminal_buffering()
                    && (session.descriptor.accepts(EventKind::UpstreamResponse)
                        || session.descriptor.accepts(EventKind::ClientOutput))
            })
    }

    pub(crate) fn detached_platform_execution(
        &self,
        call: PlatformToolCall,
        cancellation: stravia_runtime_contract::CancellationToken,
    ) -> DetachedPlatformExecution {
        let tool_feedback = self.negotiated_tool_feedback_alias() == Some(call.call.name.as_str());
        DetachedPlatformExecution::new(
            &self.tools,
            tool_feedback,
            call,
            ToolExecutionContext {
                request_id: self.context.request_id.clone(),
                run_id: self.context.run_id.clone(),
                tool_call_id: None,
                interaction_id: self.context.interaction_id.clone(),
                principal: self.context.principal.clone(),
                read_scope: self.read_scope,
                generate_scope: self.active_generate_scope,
                cancellation: self.cancellation.clone(),
                progress: None,
            },
            cancellation,
        )
    }
    /// 返回当前已注册且订阅 `EventKind::Request` 的 Hook ID 列表（用于零开销门控白盒 diff）。
    pub(crate) fn active_request_hook_ids(&self) -> Vec<String> {
        self.sessions
            .iter()
            .filter(|session| session.descriptor.accepts(EventKind::Request))
            .map(|session| session.descriptor.id.as_str().to_owned())
            .collect()
    }

    pub(crate) async fn on_request_with_provenance(
        &mut self,
        request: &mut AiRequest,
    ) -> Result<RequestHookOutcome, HookError> {
        self.on_request_inner(request).await
    }

    /// 按需写时复制版本：仅在动态组合工具改写 `request.tools` 或活跃 Request Hook
    /// 返回非空动作时触发 `Arc::make_mut`，其余场景保持原 `Arc<AiRequest>` 指针不变，
    /// 避免无谓深拷贝与上游 `CanonicalPrefixView` 失效。
    pub(crate) async fn on_request_arc_with_provenance(
        &mut self,
        request: &mut Arc<AiRequest>,
    ) -> Result<RequestHookOutcome, HookError> {
        self.on_request_inner(request).await
    }

    async fn on_request_inner<R: MutableAiRequest>(
        &mut self,
        request: &mut R,
    ) -> Result<RequestHookOutcome, HookError> {
        if self.processed_input_items > request.as_request().items.len() {
            return Err(HookError::Runtime {
                message: "processed input prefix was removed without a history rewrite".into(),
            });
        }
        if self.round > 0
            && let Some(current) = &mut self.current
        {
            Arc::make_mut(current).update_from_request(
                request.as_request(),
                ContextCompleteness::from_request(request.as_request()),
            );
        }
        if !self.dynamic_tools_loaded && !self.context.tools_fixed {
            self.dynamic_tools_loaded = true;
            let allow_dynamic = self
                .context
                .transparent_injections
                .is_none_or(|snapshot| snapshot.enabled);
            for loader in self.dynamic_tool_loaders.iter() {
                let name = loader.composite_name();
                let explicit = name.is_some_and(|name| {
                    request
                        .as_request()
                        .tools
                        .iter()
                        .flatten()
                        .any(|spec| spec.name == name)
                });
                if !(allow_dynamic || explicit) {
                    continue;
                }
                let extra = loader
                    .load(&self.context.principal, &self.context.project_id)
                    .await;
                let Some(name) = name else {
                    if let Err(error) = self.tools.extend(extra) {
                        tracing::warn!(%error, "failed to register dynamic platform tools for inference run");
                    }
                    continue;
                };
                let [tool] = extra.as_slice() else {
                    if extra.is_empty() && (!explicit || self.resuming) {
                        if explicit
                            && request.as_request().tools.is_some()
                            && let Some(specs) = request.make_request_mut().tools.as_mut()
                        {
                            specs.retain(|spec| spec.name != name);
                        }
                        continue;
                    }
                    return Ok(RequestHookOutcome {
                        control: HookControl::Reject(
                            stravia_runtime_contract::hook::HookRejection {
                                status: 403,
                                code: "tool_unavailable".into(),
                                message: "Requested tool is unavailable".into(),
                            },
                        ),
                        history_edits: Vec::new(),
                        refresh_context: false,
                    });
                };
                let id = tool.id();
                if !tool.is_composite()
                    || tool.external_name() != name
                    || self.tools.external_name(&id).is_some()
                {
                    return Err(HookError::Runtime {
                        message: "invalid composite tool registration".into(),
                    });
                }
                self.tools
                    .extend(extra)
                    .map_err(|error| HookError::Runtime {
                        message: error.to_string(),
                    })?;
                let specs = request
                    .make_request_mut()
                    .tools
                    .get_or_insert_with(Vec::new);
                specs.retain(|spec| spec.name != name);
                let names = specs.iter().map(|spec| spec.name.clone()).collect();
                let exposed =
                    self.tools
                        .expose(&id, &names, false)
                        .map_err(|error| HookError::Runtime {
                            message: error.to_string(),
                        })?;
                if exposed.provider_name != name {
                    return Err(HookError::Runtime {
                        message: "composite tool must preserve its external name".into(),
                    });
                }
                self.exposed_tools.insert(exposed.provider_name.clone(), id);
                self.exposed_tool_specs
                    .insert(exposed.provider_name, exposed.spec.clone());
                specs.push(exposed.spec);
            }
        }
        let mut history_edits = Vec::new();
        for index in 0..self.sessions.len() {
            let accepts = self.sessions[index].descriptor.accepts(EventKind::Request);
            if !accepts {
                continue;
            }
            if should_skip_for_partial(&self.sessions[index].descriptor, &self.completeness) {
                self.skips.push(HookSkip {
                    hook_id: self.sessions[index].descriptor.id.clone(),
                    event: EventKind::Request,
                    reason: "requires_full_context_on_partial".into(),
                });
                continue;
            }

            let hook_view = hook_request_view(request.as_request());
            let event = HookEvent::Request {
                session: &self.context,
                original: self
                    .original
                    .as_deref()
                    .expect("Request consumer has a snapshot"),
                read_scope: self.read_scope,
                read_declared: self.read_declared,
                current: &hook_view,
                input_start: self.processed_input_items,
                context: self
                    .current
                    .as_deref()
                    .expect("Request consumer has a snapshot"),
                route: self.route.as_ref(),
                round: self.round,
            };
            let runtime_session = &mut self.sessions[index];
            let hook_id = runtime_session.descriptor.id.clone();
            let batch = invoke_hook(
                &mut *runtime_session.session,
                event,
                &hook_id,
                self.cancellation.clone(),
            )
            .await?;
            if batch.actions.is_empty() {
                continue;
            }
            let outcome = apply_request_actions(
                &runtime_session.descriptor.id,
                request.make_request_mut(),
                self.current
                    .as_mut()
                    .expect("Request consumer has a snapshot"),
                self.processed_input_items,
                &mut ToolExposure {
                    tools: &mut self.exposed_tools,
                    specs: &mut self.exposed_tool_specs,
                    read_scope: &mut self.read_scope,
                    generation_models: &mut self.generation_models,
                    advertised_read_scope: &mut self.advertised_read_scope,
                    inject_activity_title: self.inject_activity_title,
                },
                &self.tools,
                batch,
            )?;
            if outcome
                .history_edits
                .iter()
                .any(|edit| matches!(edit, RequestHistoryEdit::ReplaceContext))
            {
                self.processed_input_items = 0;
            }
            history_edits.extend(outcome.history_edits);
            self.completeness = self
                .current
                .as_ref()
                .expect("Request consumer has a snapshot")
                .completeness
                .clone();
            if !matches!(outcome.control, HookControl::Continue) {
                self.processed_input_items = request.as_request().items.len();
                return Ok(RequestHookOutcome {
                    control: outcome.control,
                    history_edits,
                    refresh_context: false,
                });
            }
        }
        self.processed_input_items = request.as_request().items.len();
        Ok(RequestHookOutcome {
            control: HookControl::Continue,
            history_edits,
            refresh_context: false,
        })
    }

    #[cfg(test)]
    pub async fn on_upstream_response(
        &mut self,
        request: &AiRequest,
        response: &mut AiResponse,
    ) -> Result<HookControl, HookError> {
        Ok(self
            .on_upstream_response_outcome(request, response)
            .await?
            .control)
    }

    pub(crate) async fn on_upstream_response_outcome(
        &mut self,
        request: &AiRequest,
        response: &mut AiResponse,
    ) -> Result<ResponseHookOutcome, HookError> {
        let route = self.route.as_ref().ok_or_else(|| HookError::Runtime {
            message: "route context is required before UpstreamResponse".into(),
        })?;
        let hook_request = std::cell::OnceCell::new();
        let mut modified = false;
        for index in 0..self.sessions.len() {
            let accepts = self.sessions[index]
                .descriptor
                .accepts(EventKind::UpstreamResponse);
            if !accepts {
                continue;
            }
            if should_skip_for_partial(&self.sessions[index].descriptor, &self.completeness) {
                self.skips.push(HookSkip {
                    hook_id: self.sessions[index].descriptor.id.clone(),
                    event: EventKind::UpstreamResponse,
                    reason: "requires_full_context_on_partial".into(),
                });
                continue;
            }
            let hook_request = hook_request.get_or_init(|| hook_request_view(request));
            let classified = self.classify_tool_calls(response);
            let event = HookEvent::UpstreamResponse {
                session: &self.context,
                request: hook_request,
                response,
                classified: &classified,
                route,
                round: self.round,
            };
            let runtime_session = &mut self.sessions[index];
            let hook_id = runtime_session.descriptor.id.clone();
            let batch = invoke_hook(
                &mut *runtime_session.session,
                event,
                &hook_id,
                self.cancellation.clone(),
            )
            .await?;
            let (control, patched) = apply_response_actions(
                &runtime_session.descriptor.id,
                EventKind::UpstreamResponse,
                response,
                batch,
            )?;
            modified |= patched;
            if !matches!(control, HookControl::Continue) {
                return Ok(ResponseHookOutcome { control, modified });
            }
        }
        Ok(ResponseHookOutcome {
            control: HookControl::Continue,
            modified,
        })
    }

    pub async fn on_tool_result(
        &mut self,
        result: &mut PlatformToolResult,
    ) -> Result<HookControl, HookError> {
        let route = self.route.as_ref().ok_or_else(|| HookError::Runtime {
            message: "route context is required before ToolResult".into(),
        })?;
        for index in 0..self.sessions.len() {
            let accepts = self.sessions[index]
                .descriptor
                .accepts(EventKind::ToolResult);
            if !accepts {
                continue;
            }
            if should_skip_for_partial(&self.sessions[index].descriptor, &self.completeness) {
                self.skips.push(HookSkip {
                    hook_id: self.sessions[index].descriptor.id.clone(),
                    event: EventKind::ToolResult,
                    reason: "requires_full_context_on_partial".into(),
                });
                continue;
            }
            let event = HookEvent::ToolResult {
                session: &self.context,
                result,
                route,
                round: self.round,
            };
            let runtime_session = &mut self.sessions[index];
            let hook_id = runtime_session.descriptor.id.clone();
            let batch = invoke_hook(
                &mut *runtime_session.session,
                event,
                &hook_id,
                self.cancellation.clone(),
            )
            .await?;
            let control = apply_tool_result_actions(&runtime_session.descriptor.id, result, batch)?;
            if !matches!(control, HookControl::Continue) {
                return Ok(control);
            }
        }
        Ok(HookControl::Continue)
    }

    pub async fn on_client_output(
        &mut self,
        response: &mut AiResponse,
    ) -> Result<HookControl, HookError> {
        Ok(self.on_client_output_outcome(response).await?.control)
    }

    pub(crate) async fn on_client_output_outcome(
        &mut self,
        response: &mut AiResponse,
    ) -> Result<ResponseHookOutcome, HookError> {
        let route = self.route.as_ref().ok_or_else(|| HookError::Runtime {
            message: "route context is required before ClientOutput".into(),
        })?;
        let mut modified = false;
        for index in 0..self.sessions.len() {
            let accepts = self.sessions[index]
                .descriptor
                .accepts(EventKind::ClientOutput);
            if !accepts {
                continue;
            }
            if should_skip_for_partial(&self.sessions[index].descriptor, &self.completeness) {
                self.skips.push(HookSkip {
                    hook_id: self.sessions[index].descriptor.id.clone(),
                    event: EventKind::ClientOutput,
                    reason: "requires_full_context_on_partial".into(),
                });
                continue;
            }
            let event = HookEvent::ClientOutput {
                session: &self.context,
                response,
                route,
                round: self.round,
            };
            let runtime_session = &mut self.sessions[index];
            let hook_id = runtime_session.descriptor.id.clone();
            let batch = invoke_hook(
                &mut *runtime_session.session,
                event,
                &hook_id,
                self.cancellation.clone(),
            )
            .await?;
            let (control, patched) = apply_response_actions(
                &runtime_session.descriptor.id,
                EventKind::ClientOutput,
                response,
                batch,
            )?;
            modified |= patched;
            if !matches!(control, HookControl::Continue) {
                return Ok(ResponseHookOutcome { control, modified });
            }
        }
        Ok(ResponseHookOutcome {
            control: HookControl::Continue,
            modified,
        })
    }

    pub fn has_exposed_tools(&self) -> bool {
        !self.exposed_tools.is_empty()
    }

    /// Offer one alias for the Proxy Run. A later declaration wins over the
    /// alias without changing any previously recorded tool-call history.
    pub(crate) fn offer_tool_feedback(&mut self, request: &AiRequest) -> Option<String> {
        const MAX_FEEDBACK_ROUNDS: u8 = 3;
        self.tool_feedback_enabled = false;
        if self.tool_feedback_rounds >= MAX_FEEDBACK_ROUNDS {
            return None;
        }
        let declared = |name: &str| {
            self.exposed_tools.contains_key(name)
                || request.tools.iter().flatten().any(|tool| tool.name == name)
        };
        if let Some(alias) = &self.tool_feedback_alias {
            return (!declared(alias)).then(|| alias.clone());
        }
        let alias = loop {
            let candidate = crate::model_turn::new_tool_feedback_alias();
            if !declared(&candidate) {
                break candidate;
            }
        };
        self.tool_feedback_alias = Some(alias.clone());
        Some(alias)
    }

    pub(crate) fn set_tool_feedback_enabled(&mut self, enabled: bool) {
        self.tool_feedback_enabled = enabled;
    }

    pub(crate) fn negotiated_tool_feedback_alias(&self) -> Option<&str> {
        self.tool_feedback_alias
            .as_deref()
            .filter(|_| self.tool_feedback_enabled)
    }

    pub(crate) fn record_tool_feedback_round(&mut self, calls: &[PlatformToolCall]) {
        if let Some(alias) = self.negotiated_tool_feedback_alias()
            && calls.iter().any(|call| call.call.name == alias)
        {
            self.tool_feedback_rounds += 1;
        }
    }

    pub(crate) fn resume_composition(&mut self) {
        self.resuming = true;
    }

    pub(crate) fn composite_loader(
        &self,
        name: &str,
    ) -> Option<Arc<dyn crate::hook::DynamicPlatformToolLoader>> {
        self.dynamic_tool_loaders
            .iter()
            .find(|loader| loader.composite_name() == Some(name))
            .cloned()
    }

    pub(crate) fn is_composite(&self, id: &ToolId) -> bool {
        self.tools.is_composite(id)
    }

    pub(crate) fn take_direct_delivery(&mut self, reference: &str) -> Option<String> {
        let (owner, text) = self.direct_delivery.take()?;
        (owner == reference && !text.trim().is_empty()).then_some(text)
    }

    /// 只裁剪当前发给模型的副本；后续轮次仍按完整的授权声明重新规划。
    pub(crate) fn model_request(&mut self, request: &Arc<AiRequest>) -> Arc<AiRequest> {
        self.private_tools.clear();
        self.direct_delivery = None;
        let mut model = request.clone();
        let Some(specs) = &request.tools else {
            return model;
        };
        let active = specs
            .iter()
            .filter_map(|spec| self.exposed_tools.get(&spec.name));
        for parent in active.filter(|id| self.tools.is_composite(id)) {
            for spec in specs {
                if let Some(child) = self.exposed_tools.get(&spec.name)
                    && !self.tools.is_composite(child)
                    && self.tools.composed_only(parent, child)
                {
                    self.private_tools.insert(spec.name.clone(), child.clone());
                }
            }
        }
        if !self.private_tools.is_empty()
            && let Some(tools) = Arc::make_mut(&mut model).tools.as_mut()
        {
            tools.retain(|spec| !self.private_tools.contains_key(&spec.name));
        }
        model
    }

    pub(crate) fn child_plan(&self, request: &AiRequest) -> crate::tool_composition::Plan {
        crate::tool_composition::Plan::new(
            request,
            &self.tools,
            &self.exposed_tools,
            self.negotiated_tool_feedback_alias(),
            &self.context,
            self.read_scope,
            self.active_generate_scope,
        )
        .with_private_tools(&self.private_tools)
    }

    pub(crate) fn is_platform_tool(&self, name: &str) -> bool {
        self.negotiated_tool_feedback_alias() == Some(name)
            || (self.exposed_tools.contains_key(name) && !self.private_tools.contains_key(name))
    }

    pub(crate) fn exposed_tool_names(&self) -> impl Iterator<Item = String> + '_ {
        self.exposed_tools.keys().cloned()
    }

    /// 生成链继承客户端声明而非平台合并后的描述、工具选择或插件偏好。
    pub(crate) fn restore_client_tools(&self, current: &mut Arc<AiRequest>, client: &AiRequest) {
        if !self.has_exposed_tools() {
            return;
        }
        Self::restore_tool_controls(Arc::make_mut(current), client, |name| {
            self.exposed_tools.contains_key(name)
        });
    }

    pub(crate) fn restore_tool_controls(
        request: &mut AiRequest,
        client: &AiRequest,
        exposed: impl Fn(&str) -> bool,
    ) {
        // 媒体桥接说明只适用于本次计划，下一次继承时按新的范围重新生成。
        if request.meta.media_routing.as_ref().is_some_and(|plan| {
            plan.mode == stravia_runtime_contract::protocol::ir::request::MediaRoutingMode::Bridge
        }) {
            request.instructions.clone_from(&client.instructions);
        }
        if client
            .tools
            .iter()
            .flatten()
            .any(|tool| exposed(&tool.name))
        {
            request.tools.clone_from(&client.tools);
        } else if let Some(tools) = request.tools.as_mut() {
            tools.retain(|tool| !exposed(&tool.name));
            if tools.is_empty() {
                request.tools = None;
            }
        }
        if stravia_web_search::native_web_search_requested(client) {
            request
                .parameters
                .native_tools
                .clone_from(&client.parameters.native_tools);
            request.tool_choice.clone_from(&client.tool_choice);
        }
    }

    pub fn classify_tool_calls(&self, response: &AiResponse) -> ClassifiedToolCalls {
        let mut classified = ClassifiedToolCalls::default();
        let feedback_alias = self.negotiated_tool_feedback_alias();
        for item in &response.items {
            let is_namespaced =
                stravia_protocol_codec::codec::namespace_tools::item_namespace(item).is_some();
            for call in item.tool_calls.as_deref().into_iter().flatten() {
                let is_client_only = is_namespaced || call.format.is_plain_text();
                if !is_client_only && !self.private_tools.contains_key(&call.name) {
                    let tool_id = if feedback_alias == Some(call.name.as_str()) {
                        Some(ToolId::new(call.name.as_str()))
                    } else {
                        self.exposed_tools.get(&call.name).cloned()
                    };
                    if let Some(tool_id) = tool_id {
                        classified.platform.push(PlatformToolCall {
                            tool_id,
                            call: call.clone(),
                        });
                        continue;
                    }
                }
                classified.client.push(call.clone());
            }
        }
        classified
    }

    fn begin_stream_leg(&mut self) -> Result<(), HookError> {
        if self.stream_leg_open {
            return Ok(());
        }
        // Mark the leg open before third-party code runs so every failure
        // path can still perform the matching close callbacks exactly once.
        self.stream_leg_open = true;
        for runtime_session in &mut self.sessions {
            let hook_id = runtime_session.descriptor.id.clone();
            let _ = invoke_stream_callback(
                &mut *runtime_session.session,
                &hook_id,
                "begin",
                |transformer| transformer.begin(),
            )?;
            runtime_session.delayed_events = 0;
            runtime_session.held_variants.clear();
        }
        Ok(())
    }

    pub fn transform_stream(
        &mut self,
        delta: AiStreamDelta,
    ) -> Result<Vec<AiStreamDelta>, HookError> {
        self.begin_stream_leg()?;
        let terminal = matches!(
            delta,
            AiStreamDelta::Done { .. }
                | AiStreamDelta::StreamError { .. }
                | AiStreamDelta::UnexpectedEof
        );
        let mut output = if terminal {
            self.flush_stream()?
        } else {
            Vec::new()
        };
        let transformed = transform_through(
            &mut self.sessions,
            &self.completeness,
            &mut self.skips,
            vec![delta],
        )?;
        output.extend(transformed);
        Ok(output)
    }

    pub fn flush_stream(&mut self) -> Result<Vec<AiStreamDelta>, HookError> {
        if !self.stream_leg_open {
            return Ok(Vec::new());
        }
        let output = self.drain_stream(true);
        // drain_stream attempts every close callback, even after an error.
        // Do not permit a later cleanup path to close this leg a second time.
        self.stream_leg_open = false;
        output
    }

    fn drain_stream(&mut self, close: bool) -> Result<Vec<AiStreamDelta>, HookError> {
        let mut output = Vec::new();
        let mut first_error = None;
        for index in 0..self.sessions.len() {
            let accepts = self.sessions[index].descriptor.accepts(EventKind::Stream);
            if !accepts {
                continue;
            }
            if should_skip_for_partial(&self.sessions[index].descriptor, &self.completeness) {
                record_skip(
                    &mut self.skips,
                    &self.sessions[index].descriptor.id,
                    EventKind::Stream,
                    "requires_full_context_on_partial",
                );
                continue;
            }
            let flushed = {
                let runtime_session = &mut self.sessions[index];
                let hook_id = runtime_session.descriptor.id.clone();
                let max_buffered_bytes = runtime_session.descriptor.max_buffered_bytes;
                let events = match invoke_stream_callback(
                    &mut *runtime_session.session,
                    &hook_id,
                    if close { "close" } else { "flush" },
                    |transformer| {
                        if close {
                            transformer.close()
                        } else {
                            transformer.flush()
                        }
                    },
                ) {
                    Ok(Some(events)) => events,
                    Ok(None) => continue,
                    Err(error) => {
                        first_error.get_or_insert(error);
                        runtime_session.delayed_events = 0;
                        runtime_session.held_variants.clear();
                        continue;
                    }
                };
                if events.iter().any(|event| !is_semantic(event)) {
                    first_error.get_or_insert(invalid_action(
                        &hook_id,
                        EventKind::Stream,
                        "a transformer may flush only semantic events",
                    ));
                    runtime_session.delayed_events = 0;
                    runtime_session.held_variants.clear();
                    continue;
                }
                if events.iter().any(|event| {
                    semantic_variant(event)
                        .is_none_or(|variant| !runtime_session.held_variants.contains(&variant))
                }) {
                    first_error.get_or_insert(invalid_action(
                        &hook_id,
                        EventKind::Stream,
                        "flush changed the semantic variant or tool index",
                    ));
                    runtime_session.delayed_events = 0;
                    runtime_session.held_variants.clear();
                    continue;
                }
                let buffered_bytes = match invoke_stream_callback(
                    &mut *runtime_session.session,
                    &hook_id,
                    "buffered_bytes",
                    |transformer| Ok(transformer.buffered_bytes()),
                ) {
                    Ok(Some(buffered_bytes)) => buffered_bytes,
                    Ok(None) => 0,
                    Err(error) => {
                        first_error.get_or_insert(error);
                        runtime_session.delayed_events = 0;
                        runtime_session.held_variants.clear();
                        continue;
                    }
                };
                if buffered_bytes > max_buffered_bytes {
                    first_error.get_or_insert(invalid_action(
                        &hook_id,
                        EventKind::Stream,
                        format!(
                            "buffered {buffered_bytes} bytes, exceeding limit {max_buffered_bytes}"
                        ),
                    ));
                    runtime_session.delayed_events = 0;
                    runtime_session.held_variants.clear();
                    continue;
                }
                if buffered_bytes != 0 {
                    first_error.get_or_insert(invalid_action(
                        &hook_id,
                        EventKind::Stream,
                        "flush must leave the transformer buffer empty",
                    ));
                    runtime_session.delayed_events = 0;
                    runtime_session.held_variants.clear();
                    continue;
                }
                runtime_session.delayed_events = 0;
                runtime_session.held_variants.clear();
                events
            };
            if flushed.is_empty() {
                continue;
            }
            match transform_through(
                &mut self.sessions[index + 1..],
                &self.completeness,
                &mut self.skips,
                flushed,
            ) {
                Ok(transformed) => output.extend(transformed),
                Err(error) => {
                    first_error.get_or_insert(error);
                }
            }
        }
        match first_error {
            Some(error) => Err(error),
            None => Ok(output),
        }
    }
}

fn invoke_stream_callback<T>(
    session: &mut dyn HookSession,
    hook_id: &HookId,
    operation: &'static str,
    callback: impl FnOnce(&mut dyn StreamTransformer) -> Result<T, String>,
) -> Result<Option<T>, HookError> {
    std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        let Some(transformer) = session.stream_transformer() else {
            return Ok(None);
        };
        callback(transformer).map(Some)
    }))
    .map_err(|_| HookError::Failed {
        hook_id: hook_id.clone(),
        message: format!("stream transformer {operation} panicked"),
    })?
    .map_err(|message| HookError::Failed {
        hook_id: hook_id.clone(),
        message,
    })
}

fn record_skip(skips: &mut Vec<HookSkip>, hook_id: &HookId, event: EventKind, reason: &str) {
    if skips
        .iter()
        .any(|skip| skip.hook_id == *hook_id && skip.event == event && skip.reason == reason)
    {
        return;
    }
    skips.push(HookSkip {
        hook_id: hook_id.clone(),
        event,
        reason: reason.into(),
    });
}

fn transform_through(
    sessions: &mut [RuntimeSession],
    completeness: &ContextCompleteness,
    skips: &mut Vec<HookSkip>,
    mut events: Vec<AiStreamDelta>,
) -> Result<Vec<AiStreamDelta>, HookError> {
    for runtime_session in sessions {
        if !runtime_session.descriptor.accepts(EventKind::Stream) {
            continue;
        }
        if should_skip_for_partial(&runtime_session.descriptor, completeness) {
            record_skip(
                skips,
                &runtime_session.descriptor.id,
                EventKind::Stream,
                "requires_full_context_on_partial",
            );
            continue;
        }
        let hook_id = runtime_session.descriptor.id.clone();
        let max_buffered_bytes = runtime_session.descriptor.max_buffered_bytes;
        let max_delayed_events = runtime_session.descriptor.max_delayed_events;
        let mut next = Vec::new();
        for event in events {
            let semantic = is_semantic(&event);
            let expected_variant = semantic_variant(&event);
            let Some(directive) = invoke_stream_callback(
                &mut *runtime_session.session,
                &hook_id,
                "transform",
                |transformer| transformer.transform(&event),
            )?
            else {
                next.push(event);
                continue;
            };
            if !semantic && !matches!(directive, StreamDirective::Pass) {
                return Err(invalid_action(
                    &hook_id,
                    EventKind::Stream,
                    "structural stream events are read-only",
                ));
            }
            let was_hold = matches!(directive, StreamDirective::Hold);
            match directive {
                StreamDirective::Pass => next.push(event),
                StreamDirective::Emit(mut output) | StreamDirective::Replace(mut output) => {
                    if !preserve_stream_coordinates(&event, &mut output)
                        || output.iter().any(|delta| {
                            !is_semantic(delta) || semantic_variant(delta) != expected_variant
                        })
                    {
                        return Err(invalid_action(
                            &hook_id,
                            EventKind::Stream,
                            "a transformer may change only the same semantic variant, output coordinates, and tool index",
                        ));
                    }
                    next.extend(output);
                    runtime_session.delayed_events = 0;
                }
                StreamDirective::Hold => {
                    runtime_session.delayed_events += 1;
                    if let Some(variant) = expected_variant {
                        runtime_session.held_variants.push(variant);
                    }
                }
                StreamDirective::Drop => {
                    runtime_session.delayed_events = 0;
                }
            }
            let buffered_bytes = invoke_stream_callback(
                &mut *runtime_session.session,
                &hook_id,
                "buffered_bytes",
                |transformer| Ok(transformer.buffered_bytes()),
            )?
            .unwrap_or(0);
            if buffered_bytes > max_buffered_bytes {
                return Err(invalid_action(
                    &hook_id,
                    EventKind::Stream,
                    format!(
                        "buffered {buffered_bytes} bytes, exceeding limit {max_buffered_bytes}"
                    ),
                ));
            }
            if runtime_session.delayed_events > max_delayed_events {
                return Err(invalid_action(
                    &hook_id,
                    EventKind::Stream,
                    format!(
                        "delayed {} events, exceeding limit {max_delayed_events}",
                        runtime_session.delayed_events
                    ),
                ));
            }
            if !was_hold && buffered_bytes == 0 {
                runtime_session.held_variants.clear();
            }
        }
        events = next;
    }
    Ok(events)
}

pub(super) fn preserve_stream_coordinates(
    source: &AiStreamDelta,
    output: &mut [AiStreamDelta],
) -> bool {
    match source {
        AiStreamDelta::TextDeltaWithMetadata {
            output_index: Some(output_index),
            content_index: Some(content_index),
            ..
        } => output.iter_mut().all(|delta| match delta {
            AiStreamDelta::TextDelta(text) => {
                *delta = AiStreamDelta::TextDeltaWithMetadata {
                    text: std::mem::take(text),
                    logprobs: Vec::new(),
                    obfuscation: None,
                    output_index: Some(*output_index),
                    content_index: Some(*content_index),
                };
                true
            }
            AiStreamDelta::TextDeltaWithMetadata {
                output_index: next_output,
                content_index: next_content,
                ..
            } => {
                if next_output.is_some_and(|next| next != *output_index)
                    || next_content.is_some_and(|next| next != *content_index)
                {
                    return false;
                }
                *next_output = Some(*output_index);
                *next_content = Some(*content_index);
                true
            }
            _ => true,
        }),
        AiStreamDelta::ThinkingDeltaWithMetadata {
            output_index: Some(output_index),
            content_index: Some(content_index),
            ..
        } => output.iter_mut().all(|delta| match delta {
            AiStreamDelta::ThinkingDelta(text) => {
                *delta = AiStreamDelta::ThinkingDeltaWithMetadata {
                    text: std::mem::take(text),
                    obfuscation: None,
                    output_index: Some(*output_index),
                    content_index: Some(*content_index),
                };
                true
            }
            AiStreamDelta::ThinkingDeltaWithMetadata {
                output_index: next_output,
                content_index: next_content,
                ..
            } => {
                if next_output.is_some_and(|next| next != *output_index)
                    || next_content.is_some_and(|next| next != *content_index)
                {
                    return false;
                }
                *next_output = Some(*output_index);
                *next_content = Some(*content_index);
                true
            }
            _ => true,
        }),
        AiStreamDelta::ReasoningSummaryDelta {
            output_index: Some(output_index),
            content_index: Some(content_index),
            ..
        } => output.iter_mut().all(|delta| match delta {
            AiStreamDelta::ThinkingDelta(text) => {
                *delta = AiStreamDelta::ReasoningSummaryDelta {
                    text: std::mem::take(text),
                    obfuscation: None,
                    output_index: Some(*output_index),
                    content_index: Some(*content_index),
                };
                true
            }
            AiStreamDelta::ReasoningSummaryDelta {
                output_index: next_output,
                content_index: next_content,
                ..
            } => {
                if next_output.is_some_and(|next| next != *output_index)
                    || next_content.is_some_and(|next| next != *content_index)
                {
                    return false;
                }
                *next_output = Some(*output_index);
                *next_content = Some(*content_index);
                true
            }
            _ => true,
        }),
        AiStreamDelta::RefusalDeltaWithIndex {
            output_index,
            content_index,
            ..
        } => output.iter_mut().all(|delta| match delta {
            AiStreamDelta::RefusalDelta(text) => {
                *delta = AiStreamDelta::RefusalDeltaWithIndex {
                    text: std::mem::take(text),
                    output_index: *output_index,
                    content_index: *content_index,
                };
                true
            }
            AiStreamDelta::RefusalDeltaWithIndex {
                output_index: next_output,
                content_index: next_content,
                ..
            } => *next_output == *output_index && *next_content == *content_index,
            _ => true,
        }),
        _ => true,
    }
}

pub(super) fn semantic_variant(delta: &AiStreamDelta) -> Option<SemanticVariant> {
    match delta {
        AiStreamDelta::TextDelta(_) | AiStreamDelta::TextDeltaWithMetadata { .. } => {
            Some(SemanticVariant::Text)
        }
        AiStreamDelta::RefusalDelta(_) | AiStreamDelta::RefusalDeltaWithIndex { .. } => {
            Some(SemanticVariant::Refusal)
        }
        AiStreamDelta::ThinkingDelta(_) | AiStreamDelta::ThinkingDeltaWithMetadata { .. } => {
            Some(SemanticVariant::Thinking)
        }
        AiStreamDelta::ReasoningSummaryDelta { .. } => Some(SemanticVariant::ReasoningSummary),
        AiStreamDelta::ToolCallDelta { index, .. } => Some(SemanticVariant::ToolCall(*index)),
        _ => None,
    }
}

trait MutableAiRequest {
    fn as_request(&self) -> &AiRequest;
    fn make_request_mut(&mut self) -> &mut AiRequest;
}

impl MutableAiRequest for AiRequest {
    #[inline]
    fn as_request(&self) -> &AiRequest {
        self
    }

    #[inline]
    fn make_request_mut(&mut self) -> &mut AiRequest {
        self
    }
}

impl MutableAiRequest for Arc<AiRequest> {
    #[inline]
    fn as_request(&self) -> &AiRequest {
        self.as_ref()
    }

    #[inline]
    fn make_request_mut(&mut self) -> &mut AiRequest {
        Arc::make_mut(self)
    }
}
