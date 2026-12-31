use std::collections::{BTreeMap, VecDeque};

use serde_json::{Value, json};
use stravia_protocol_contract::protocol::ids::GOOGLE_GEMINI_GENERATE_CONTENT_V1BETA;
use stravia_protocol_contract::protocol::ir::vendor_ext::{
    IngressCarrier, STRIPPED_THINKING_ORDINALS,
};
use stravia_protocol_contract::protocol::ir::{
    AiErrorKind, AiRequest, AiResponse, ContentBlock, MessageContent, Role, ToolChoice,
};
use stravia_protocol_contract::thinking::ThinkingLevel;
use stravia_vendor_common::{ResponseAccumulator, StreamDecoder, common, gemini};
use stravia_vendor_sdk::{ErrorKind, GuestHost, PluginError, ProviderSnapshot, read_http_body};

use crate::client;

const MAX_BODY: usize = 32 * 1024 * 1024;
const MAX_EVENT: usize = 16 * 1024 * 1024;
const MIN_THINKING_BUDGET: i32 = 1024;
const ANTHROPIC_OUTPUT_BUFFER: i32 = 4000;
const SKIP_THOUGHT_SIGNATURE_SENTINEL_RAW: &str = "skip_thought_signature_validator";
// 官方 CLI 1.5.21 ccpa.BuildRequest 将 32 字节哨兵写入 protobuf `bytes` 字段
// `Part.thought_signature`，protojson 序列化为 Standard Base64。
const SKIP_THOUGHT_SIGNATURE_SENTINEL_B64: &str = "c2tpcF90aG91Z2h0X3NpZ25hdHVyZV92YWxpZGF0b3I=";

fn is_skip_thought_signature_sentinel(sig: &str) -> bool {
    sig == SKIP_THOUGHT_SIGNATURE_SENTINEL_RAW || sig == SKIP_THOUGHT_SIGNATURE_SENTINEL_B64
}

#[derive(serde::Serialize)]
#[serde(rename_all = "camelCase")]
struct InferenceEnvelope<'a> {
    project: &'a str,
    #[serde(serialize_with = "serialize_agent_request_id")]
    request_id: AgentRequestId<'a>,
    request: &'a InferenceBody<'a>,
    model: &'a str,
    user_agent: &'static str,
    request_type: &'static str,
}

struct AgentRequestId<'a> {
    cascade_id: &'a str,
    timestamp_ms: i64,
    trajectory_id: uuid::Uuid,
    steps: u64,
}

// `body` 已经投影并排除了下游 labels；仅添加本次请求可以证实的元数据。
#[derive(serde::Serialize)]
struct InferenceBody<'a> {
    #[serde(flatten)]
    body: &'a Value,
    labels: RequestLabels<'a>,
}

#[derive(serde::Serialize)]
struct RequestLabels<'a> {
    request_id: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    model_enum: Option<&'a str>,
    cascade_id: String,
    root_cascade_id: String,
    #[serde(flatten)]
    fork: Option<crate::lifecycle::Fork>,
    trajectory_id: uuid::Uuid,
    trajectory_source: &'static str,
    last_step_index: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    last_execution_id: Option<String>,
    used_claude: String,
    used_claude_conservative: String,
    used_non_gemini_model: String,
}

impl<'a> RequestLabels<'a> {
    fn new(labels: crate::lifecycle::Labels, model_enum: Option<&'a str>) -> Self {
        Self {
            request_id: labels.request_id,
            model_enum,
            root_cascade_id: labels.cascade_id.clone(),
            fork: labels.fork,
            cascade_id: labels.cascade_id,
            trajectory_id: labels.trajectory_id,
            trajectory_source: "CORTEX_TRAJECTORY_SOURCE_CLI",
            last_step_index: labels.last_step_index.to_string(),
            last_execution_id: labels.last_execution_id,
            used_claude: labels.used_claude.to_string(),
            used_claude_conservative: labels.used_claude_conservative.to_string(),
            used_non_gemini_model: labels.used_non_gemini_model.to_string(),
        }
    }

    fn to_json(&self) -> Result<Value, PluginError> {
        serde_json::to_value(self)
            .map_err(|_| invalid("Antigravity request labels could not be encoded"))
    }
}

fn serialize_agent_request_id<S: serde::Serializer>(
    id: &AgentRequestId<'_>,
    serializer: S,
) -> Result<S::Ok, S::Error> {
    serializer.collect_str(&format_args!(
        "agent/{}/{}/{}/{}",
        id.cascade_id, id.timestamp_ms, id.trajectory_id, id.steps
    ))
}

// CLI 1.3.5 codeassistclient.getSessionID hashes the complete source bytes
// with FNV-1a64 and formats the result as a signed decimal int64.
fn native_session_id(source: &str) -> String {
    let hash = source
        .as_bytes()
        .iter()
        .fold(0xcbf29ce484222325u64, |hash, byte| {
            (hash ^ u64::from(*byte)).wrapping_mul(0x100000001b3)
        });
    (hash as i64).to_string()
}

pub(crate) fn infer(
    host: &GuestHost,
    mut provider: ProviderSnapshot,
    mut request: AiRequest,
) -> Result<AiResponse, PluginError> {
    request.model = provider
        .model
        .take()
        .filter(|id| !id.trim().is_empty())
        .ok_or_else(|| invalid("Antigravity requires an upstream model"))?;
    // Model families are canonical here; native selectors may be opaque aliases.
    let canonical_model = request.model.clone();
    let has_explicit_thinking_control =
        request.reasoning.target_control.is_none() && request.reasoning.level.is_some();
    let explicit_level = request.reasoning.level;
    let (
        selector_thinking,
        input_modalities,
        selector_max_output_tokens,
        selector_supports_thinking,
        selector_min_thinking_budget,
        selector_prefers_thinking_level,
        selector_prefers_thinking_budget,
        model_enum,
        api_provider,
        model_provider,
    ) = if let Some(table) = provider
        .model_metadata
        .as_ref()
        .and_then(|metadata| metadata.extensions.get(crate::selector::EXTENSION_KEY))
    {
        let selection = crate::selector::resolve(table, request.reasoning.target_control.as_ref())?;
        request.model = selection.id.into();
        let effort = matches!(
            request.reasoning.target_control,
            Some(stravia_protocol_contract::thinking::TargetThinkingControl::Effort { .. })
        );
        if effort {
            // 真实 ID 与强度都来自所选档位；不能让通用 codec 再按 Effort 生成另一种控制。
            request.reasoning.target_control = None;
            request.reasoning.level = None;
        }
        (
            selection.thinking,
            selection.input_modalities,
            selection.max_output_tokens,
            selection.supports_thinking,
            selection.min_thinking_budget,
            selection.prefers_thinking_level,
            selection.prefers_thinking_budget,
            selection.model_enum,
            selection.api_provider,
            selection.model_provider,
        )
    } else {
        if let Some(selector) = provider
            .model_metadata
            .as_ref()
            .and_then(|metadata| metadata.selector.as_deref())
        {
            request.model = selector.into();
        }
        (
            None,
            &[][..],
            None,
            None,
            None,
            false,
            false,
            None,
            None,
            None,
        )
    };
    let is_claude = is_claude_target(api_provider, model_provider, &request.model);
    let wrapped_tool_results = collect_wrapped_tool_results(&request);
    // 在跨协议校验前删除 CLI 没有承诺的控制；最后的递归投影仍是唯一出口。
    request.generation.seed = None;
    request.generation.presence_penalty = None;
    request.generation.frequency_penalty = None;
    request.parallel_tool_calls = None;

    // The public Gemini codec collapses these levels to HIGH, but CLI master
    // distinguishes them. Keep its budget/mode precedence and selector behavior.
    let explicit_extended_level = match request.reasoning.target_control.as_ref() {
        Some(stravia_protocol_contract::thinking::TargetThinkingControl::Effort { value }) => {
            match ThinkingLevel::from_wire(value).ok() {
                Some(ThinkingLevel::Xhigh) => Some("EXTRA_HIGH"),
                Some(ThinkingLevel::Max) => Some("MAX"),
                _ => None,
            }
        }
        None => match request.reasoning.level {
            Some(ThinkingLevel::Xhigh) => Some("EXTRA_HIGH"),
            Some(ThinkingLevel::Max) => Some("MAX"),
            _ => None,
        },
        Some(stravia_protocol_contract::thinking::TargetThinkingControl::Hidden) => None,
    };
    // CLI 使用 private master Schema，不能让公开 Gemini codec 的能力校验
    // 拒绝 strict 或移除已核对的 schema 约束；这些边界由下方显式构造。
    let tools = request.tools.take();
    let tool_choice = request.tool_choice.take();
    let response_format = request.response_format.take();
    let stop = request.generation.stop.take();
    request.stream.enabled = true;
    let protocol = GOOGLE_GEMINI_GENERATE_CONTENT_V1BETA;
    let model = request.model.clone();
    let lifecycle_input =
        crate::lifecycle::Input::new(&provider, &request, api_provider, model_provider)?;
    let acp = if matches!(
        provider.options.get(crate::SYSTEM_PROMPT_PREFIX_OPTION),
        None | Some(Value::Bool(true))
    ) {
        let alias = crate::acp::feedback_alias(&provider);
        Some((
            prepare_prefixed_instructions(&mut request)?,
            crate::acp::FeedbackHistory::collect(&request, alias),
            alias,
        ))
    } else {
        None
    };
    let mut body = encode_history(&protocol.to_string(), &mut request)?;
    drop(request);
    let object = body
        .as_object_mut()
        .ok_or_else(|| invalid("Gemini request must be an object"))?;
    let effective_max_output_tokens = {
        let gen_config = object
            .entry("generationConfig")
            .or_insert_with(|| json!({}))
            .as_object_mut()
            .ok_or_else(|| invalid("generationConfig must be an object"))?;
        // 旧选择表可能只有各档位原生上限。有效规格优先，但不能超出本档硬上限。
        let explicit = gen_config
            .get("maxOutputTokens")
            .and_then(Value::as_u64)
            .and_then(|v| u32::try_from(v).ok());
        let budget = resolve_max_output_tokens(&provider, explicit, selector_max_output_tokens);
        gen_config.insert("maxOutputTokens".into(), budget.into());
        // 思考预算使用有符号整数；不缩小发送的 u32 输出上限。
        i32::try_from(budget).unwrap_or(i32::MAX)
    };
    if let Some(level) = explicit_extended_level
        && let Some(thinking) = object
            .get_mut("generationConfig")
            .and_then(|config| config.get_mut("thinkingConfig"))
            .and_then(Value::as_object_mut)
        && thinking.contains_key("thinkingLevel")
    {
        thinking.insert("thinkingLevel".into(), json!(level));
    }
    align_thinking_config(
        object,
        ThinkingAlignment {
            selector_thinking,
            supports_thinking: selector_supports_thinking,
            min_thinking_budget: selector_min_thinking_budget,
            prefers_thinking_level: selector_prefers_thinking_level,
            prefers_thinking_budget: selector_prefers_thinking_budget,
            has_explicit_thinking_control,
            explicit_level,
            is_claude,
            max_output_tokens: effective_max_output_tokens,
        },
    )?;
    // 同协议优先保留 raw 声明的 response schema 和原生工具；不重复添加 canonical 声明。
    // CLI 1.5.19 ccpa.buildFunctionDeclarations 将全部 functionDeclarations 合并入单个工具对象。
    if let Some(groups) = object.get_mut("tools").and_then(Value::as_array_mut)
        && groups.iter().any(|group| {
            group
                .get("functionDeclarations")
                .and_then(Value::as_array)
                .is_some_and(|declarations| !declarations.is_empty())
        })
    {
        merge_raw_function_groups(groups);
    } else if let Some(tools) = tools.filter(|tools| !tools.is_empty()) {
        let groups = object
            .entry("tools")
            .or_insert_with(|| Value::Array(Vec::new()))
            .as_array_mut()
            .ok_or_else(|| invalid("tools must be an array"))?;
        let mut declarations = Vec::with_capacity(tools.len());
        for tool in tools {
            let mut declaration = serde_json::Map::new();
            declaration.insert("name".into(), Value::String(tool.name));
            declaration.insert("parameters".into(), tool.parameters);
            if let Some(description) = tool.description {
                declaration.insert("description".into(), Value::String(description));
            }
            declarations.push(Value::Object(declaration));
        }
        groups.push(Value::Object(serde_json::Map::from_iter([(
            "functionDeclarations".into(),
            Value::Array(declarations),
        )])));
    }
    align_tool_config(object, tool_choice, is_claude);
    if stop.is_some() || response_format.is_some() {
        let config = object
            .entry("generationConfig")
            .or_insert_with(|| json!({}))
            .as_object_mut()
            .ok_or_else(|| invalid("generationConfig must be an object"))?;
        if let Some(stop) = stop {
            config.insert(
                "stopSequences".into(),
                Value::Array(stop.into_iter().map(Value::String).collect()),
            );
        }
        match response_format {
            Some(stravia_protocol_contract::protocol::ir::ResponseFormat::Text) => {
                config.insert("responseMimeType".into(), json!("text/plain"));
                config.remove("responseSchema");
            }
            Some(stravia_protocol_contract::protocol::ir::ResponseFormat::JsonObject) => {
                config.insert("responseMimeType".into(), json!("application/json"));
                config.remove("responseSchema");
            }
            Some(stravia_protocol_contract::protocol::ir::ResponseFormat::JsonSchema {
                schema,
                ..
            }) => {
                config.insert("responseMimeType".into(), json!("application/json"));
                config.insert("responseSchema".into(), schema);
            }
            None => {}
        }
    }
    sanitize_request(&mut body)?;
    if let Some((_, _, Some(alias))) = &acp {
        crate::acp::validate_feedback_alias(&body, alias)?;
    }
    drop_trailing_model_turns(&mut body);
    validate_contents_ending(&body)?;
    strip_malformed_thought_signatures(&mut body);
    let resolved_backend = crate::aicode::resolve_inference_backend(&provider)?;
    let headers = client::headers(&provider)?;
    // 仅当必定走 CCPA 时提前要求 project_id。
    let preloaded_project = if matches!(resolved_backend, crate::aicode::ResolvedBackend::Ccpa) {
        Some(client::project(host, &provider)?)
    } else {
        None
    };
    host.emit_started()?;
    let (reservation, lifecycle_labels) = crate::lifecycle::Reservation::begin(lifecycle_input)?;
    if let Some(event) = lifecycle_labels.session_event {
        host.log(stravia_vendor_sdk::LogLevel::Debug, event);
    }
    strip_tampered_thought_signatures(&mut body, &lifecycle_labels.signed_turns);
    strip_cross_model_thought_signatures(&mut body, &lifecycle_labels.signed_turns, is_claude);
    align_model_thought_signatures(&mut body, is_claude, &lifecycle_labels.signed_turns);
    validate_contents_ending(&body)?;
    let thinking_enabled = body
        .as_object()
        .is_some_and(thinking_config_enables_thinking);
    if client::is_google_managed_root(&provider)
        && !is_claude
        && thinking_enabled
        && (gemini::supports_imported_tool_history(&canonical_model)
            || gemini::supports_imported_tool_history(&model)
            || selector_supports_thinking == Some(true)
            || selector_prefers_thinking_level
            || selector_prefers_thinking_budget)
    {
        inject_skip_thought_signature_validators(&mut body);
    }
    align_function_response_keys(&mut body, wrapped_tool_results);
    align_function_response_roles(&mut body, is_claude);
    // Signed-turn integrity checks above compare canonical calls, before restoring native wire history.
    let tool_name_map = acp.map(|(parts, feedback_history, feedback_alias)| {
        let acp_config = crate::acp::PromptConfig::from_options(&provider.options);
        apply_system_prompt_prefix(&mut body, parts, &lifecycle_labels.cascade_id, &acp_config);
        crate::acp::apply_tool_alignment(
            &mut body,
            is_claude,
            input_modalities,
            feedback_alias,
            &feedback_history,
        )
    });
    let steps = lifecycle_labels.last_step_index.saturating_add(1);
    let labels = RequestLabels::new(lifecycle_labels, model_enum);
    let label_request_id = labels.request_id.clone();
    let send = |request| {
        read_inference_response(
            host,
            client::http_start(host, request)?,
            tool_name_map.as_ref(),
        )
    };
    let result = (|| {
        // 个人通道的 sessionId 按账号隔离，同账号切模型保持恒定，分叉时轮换。
        body["sessionId"] = Value::String(native_session_id(&labels.cascade_id));
        match resolved_backend {
            crate::aicode::ResolvedBackend::Aicode { forced, mut state } => {
                let labels_json = labels.to_json()?;
                match crate::aicode::infer(
                    host,
                    &provider,
                    &model,
                    &body,
                    &labels_json,
                    forced,
                    tool_name_map.as_ref(),
                    &mut state,
                )? {
                    crate::aicode::InferOutcome::Completed(response, terminal_deltas) => {
                        return Ok((*response, terminal_deltas));
                    }
                    crate::aicode::InferOutcome::FallbackCcpa => {}
                }
            }
            crate::aicode::ResolvedBackend::Ccpa => {}
        }
        let project = match preloaded_project {
            Some(project) => project,
            None => client::project(host, &provider)?,
        };
        let request = InferenceBody {
            body: &body,
            labels,
        };
        // agy 1.5.11 StreamGenerateContent samples the wall clock on each dispatch,
        // not at the start of the logical user turn.
        let request_id = AgentRequestId {
            cascade_id: &request.labels.cascade_id,
            timestamp_ms: chrono::Utc::now().timestamp_millis(),
            trajectory_id: request.labels.trajectory_id,
            steps,
        };
        let envelope = InferenceEnvelope {
            project: &project,
            model: &model,
            request: &request,
            user_agent: "antigravity",
            request_type: "agent",
            request_id,
        };
        let bytes = serde_json::to_vec(&envelope)
            .map_err(|_| invalid("Antigravity request could not be encoded"))?;
        send(stravia_vendor_sdk::net::Request {
            method: "POST".into(),
            url: format!(
                "{}?alt=sse",
                client::endpoint(&provider, "streamGenerateContent")
            ),
            headers,
            body: bytes,
        })
    })();
    reservation.finish(
        result
            .as_ref()
            .ok()
            .map(|(response, _)| response)
            .filter(|response| !response.is_error()),
    )?;
    let (response, terminal_deltas) = result.map_err(|mut error| {
        if error.upstream_status == Some(429) {
            use std::fmt::Write;
            let attempt_id = uuid::Uuid::new_v4();
            write!(
                error.message,
                " (Antigravity request_id: {}, attempt_id: {attempt_id})",
                label_request_id
            )
            .expect("writing to a String cannot fail");
        }
        error
    })?;
    for delta in &terminal_deltas {
        host.emit_delta(delta)?;
    }
    host.emit_completed(&response)?;
    Ok(response)
}

pub(crate) fn read_inference_response(
    host: &GuestHost,
    response: stravia_vendor_sdk::HttpResponse,
    tool_name_map: Option<&crate::acp::ToolNameMap>,
) -> Result<
    (
        AiResponse,
        Vec<stravia_protocol_contract::protocol::ir::AiStreamDelta>,
    ),
    PluginError,
> {
    let protocol = GOOGLE_GEMINI_GENERATE_CONTENT_V1BETA;
    let status = response.status()?;
    let headers = response.headers()?;
    if !(200..300).contains(&status) {
        let bytes = read_http_body(&response, MAX_EVENT)?;
        return Err(client::inference_upstream_error(
            status, &headers, &bytes, false,
        ));
    }
    let streaming = headers.iter().any(|field| {
        field.name.eq_ignore_ascii_case("content-type")
            && String::from_utf8_lossy(&field.bytes)
                .to_ascii_lowercase()
                .contains("text/event-stream")
    });
    if !streaming {
        let bytes = read_http_body(&response, MAX_BODY)?;
        let mut value: Value = serde_json::from_slice(&bytes)
            .map_err(|_| invalid_upstream("Antigravity returned invalid JSON"))?;
        if let Some(error) = inference_response_error(&value, &headers, false) {
            return Err(error);
        }
        let mut inner = value.get_mut("response").map(Value::take).unwrap_or(value);
        if let Some(error) = prompt_block_error(&inner, status)
            .or_else(|| empty_prohibited_candidate_error(&inner, status))
        {
            return Err(error);
        }
        crate::acp::restore_response_tool_names(&mut inner, tool_name_map)?;
        normalize_final_usage(&mut inner);
        stravia_vendor_common::ensure_native_platform();
        let inner_bytes = serde_json::to_vec(&inner)
            .map_err(|_| invalid_upstream("Antigravity response could not be encoded"))?;
        return stravia_vendor_sdk::codec::decode_response(
            &protocol.to_string(),
            &inner_bytes,
            None,
        )
        .map(|response| (response, Vec::new()))
        .map_err(|err| err.into_response_plugin_error());
    }
    stravia_vendor_common::ensure_native_platform();
    let mut decoder = stravia_vendor_sdk::codec::open_stream_decoder(&protocol.to_string(), None)
        .map_err(|err| err.into_response_plugin_error())?;
    let mut accumulator = stravia_vendor_sdk::codec::open_accumulator()
        .map_err(|err| err.into_response_plugin_error())?;
    let mut framing = EventFraming::default();
    let mut terminal = false;
    let mut emitted_output = false;
    let mut terminal_deltas = Vec::new();
    while let Some(chunk) = response.read_body()? {
        framing.push(&chunk, |payload| {
            decode_event(
                host,
                &mut decoder,
                &mut accumulator,
                &mut terminal,
                &mut emitted_output,
                &mut terminal_deltas,
                status,
                payload,
                &headers,
                tool_name_map,
            )
        })?;
    }
    framing.finish(|payload| {
        decode_event(
            host,
            &mut decoder,
            &mut accumulator,
            &mut terminal,
            &mut emitted_output,
            &mut terminal_deltas,
            status,
            payload,
            &headers,
            tool_name_map,
        )
    })?;
    let deltas = decoder
        .finish()
        .map_err(|err| err.into_response_plugin_error())?;
    emit_nonterminal_deltas(host, &mut accumulator, &deltas, &mut terminal_deltas)?;
    let response = accumulator
        .finish()
        .map_err(|err| err.into_response_plugin_error())?;
    if !terminal {
        let message = if response.usage.completion_tokens == 0
            && response.usage.reasoning_tokens.unwrap_or(0) == 0
            && !response_has_substantive_content(&response)
        {
            "Antigravity stream ended with no output before a finish reason"
        } else {
            "Antigravity stream ended before a finish reason"
        };
        return Err(common::model_error(AiErrorKind::UnexpectedEof, message));
    }
    Ok((response, terminal_deltas))
}

fn response_has_substantive_content(response: &AiResponse) -> bool {
    response.items.iter().any(|item| match &item.content {
        MessageContent::Text(text) => !text.is_empty(),
        MessageContent::Blocks(blocks) => blocks.iter().any(|block| match block {
            ContentBlock::Text { text, .. } => !text.is_empty(),
            ContentBlock::Thinking { thinking, .. } => !thinking.is_empty(),
            ContentBlock::Reasoning {
                summary, content, ..
            } => {
                summary.iter().any(|part| !part.is_empty())
                    || content.iter().any(|part| !part.is_empty())
            }
            ContentBlock::Refusal { refusal } => !refusal.is_empty(),
            _ => true,
        }),
    })
}

#[allow(clippy::too_many_arguments)]
fn decode_event(
    host: &GuestHost,
    decoder: &mut StreamDecoder,
    accumulator: &mut ResponseAccumulator,
    terminal: &mut bool,
    emitted_output: &mut bool,
    terminal_deltas: &mut Vec<stravia_protocol_contract::protocol::ir::AiStreamDelta>,
    status: u16,
    payload: &[u8],
    headers: &stravia_vendor_sdk::net::Fields,
    tool_name_map: Option<&crate::acp::ToolNameMap>,
) -> Result<(), PluginError> {
    if payload == b"[DONE]" {
        return Ok(());
    }
    let mut value: Value = serde_json::from_slice(payload)
        .map_err(|_| invalid_upstream("Antigravity stream contained invalid JSON"))?;
    if let Some(error) = inference_response_error(&value, headers, *emitted_output) {
        return Err(error);
    }
    let mut inner = value.get_mut("response").map(Value::take).unwrap_or(value);
    if let Some(error) = prompt_block_error(&inner, status) {
        return Err(error);
    }
    if !*emitted_output && let Some(error) = empty_prohibited_candidate_error(&inner, status) {
        return Err(error);
    }
    crate::acp::restore_response_tool_names(&mut inner, tool_name_map)?;
    *emitted_output |= inner
        .get("candidates")
        .and_then(Value::as_array)
        .is_some_and(|candidates| candidates.iter().any(candidate_has_substantive_parts));
    *terminal |= inner
        .get("candidates")
        .and_then(Value::as_array)
        .is_some_and(|candidates| {
            candidates.iter().any(|candidate| {
                candidate
                    .get("finishReason")
                    .and_then(Value::as_str)
                    .is_some_and(|reason| !reason.is_empty())
            })
        });
    if *terminal {
        normalize_final_usage(&mut inner);
    }
    let mut event = Vec::with_capacity(payload.len() + 8);
    event.extend_from_slice(b"data: ");
    serde_json::to_writer(&mut event, &inner)
        .map_err(|_| invalid_upstream("Antigravity stream response could not be decoded"))?;
    event.extend_from_slice(b"\n\n");
    let deltas = decoder
        .decode_chunk(&event)
        .map_err(|err| err.into_response_plugin_error())?;
    emit_nonterminal_deltas(host, accumulator, &deltas, terminal_deltas)
}

fn prompt_block_error(inner: &Value, status: u16) -> Option<PluginError> {
    let reason = inner
        .pointer("/promptFeedback/blockReason")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|reason| !reason.is_empty() && *reason != "BLOCK_REASON_UNSPECIFIED")?;
    let message = inner
        .pointer("/promptFeedback/blockReasonMessage")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|message| !message.is_empty())
        .map(str::to_owned)
        .unwrap_or_else(|| format!("Antigravity blocked the prompt ({reason})"));
    // 与裸 429 无 Retry-After 一致：上游已确定性拒收当前提示词，按同类 Provider
    // 非法请求处理，由宿主跳过同 vendor 目标、不计重试/冷却并缓存该请求指纹，避免重试风暴。
    Some(PluginError {
        kind: ErrorKind::upstream_vendor_invalid_request(),
        message,
        upstream_status: Some(status),
    })
}

fn empty_prohibited_candidate_error(inner: &Value, status: u16) -> Option<PluginError> {
    let candidates = inner.get("candidates").and_then(Value::as_array)?;
    if candidates.is_empty() || candidates.iter().any(candidate_has_substantive_parts) {
        return None;
    }
    let blocked = candidates.iter().find(|candidate| {
        candidate
            .get("finishReason")
            .and_then(Value::as_str)
            .is_some_and(|reason| reason == "PROHIBITED_CONTENT")
    })?;
    let message = blocked
        .get("finishMessage")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|message| !message.is_empty())
        .map(str::to_owned)
        .unwrap_or_else(|| "Antigravity blocked the response (PROHIBITED_CONTENT)".to_owned());
    Some(PluginError {
        kind: ErrorKind::upstream_vendor_invalid_request(),
        message,
        upstream_status: Some(status),
    })
}

fn candidate_has_substantive_parts(candidate: &Value) -> bool {
    candidate
        .pointer("/content/parts")
        .and_then(Value::as_array)
        .is_some_and(|parts| {
            parts.iter().any(|part| {
                if let Some(text) = part.get("text").and_then(Value::as_str) {
                    !text.is_empty()
                } else {
                    part.as_object().is_some_and(|object| !object.is_empty())
                }
            })
        })
}

fn emit_nonterminal_deltas(
    host: &GuestHost,
    accumulator: &mut ResponseAccumulator,
    deltas: &[stravia_protocol_contract::protocol::ir::AiStreamDelta],
    terminal: &mut Vec<stravia_protocol_contract::protocol::ir::AiStreamDelta>,
) -> Result<(), PluginError> {
    use stravia_protocol_contract::protocol::ir::AiStreamDelta;
    for delta in deltas {
        if matches!(
            delta,
            AiStreamDelta::Done { .. } | AiStreamDelta::ResponseTerminal { .. }
        ) {
            accumulator
                .push_deltas(std::slice::from_ref(delta))
                .map_err(|err| err.into_response_plugin_error())?;
            terminal.push(delta.clone());
        } else {
            common::emit_deltas(host, accumulator, std::slice::from_ref(delta))?;
        }
    }
    Ok(())
}

pub(crate) fn normalize_final_usage(response: &mut Value) {
    let Some(usage) = response
        .get_mut("usageMetadata")
        .and_then(Value::as_object_mut)
    else {
        return;
    };
    let Some(prompt) = usage.get("promptTokenCount").and_then(Value::as_u64) else {
        return;
    };
    let output_known = usage
        .get("candidatesTokenCount")
        .and_then(Value::as_u64)
        .is_some()
        || usage
            .get("totalTokenCount")
            .and_then(Value::as_u64)
            .is_some_and(|total| total >= prompt);
    if !output_known {
        return;
    }
    // Official CLI 1.2.16's private StreamGenerateContent response wraps
    // aiplatform.master.GenerateContentResponse. Its proto3 UsageMetadata
    // cached_content_token_count (int32, field 5) has implicit presence:
    // omission in a complete usage snapshot means zero, not unknown.
    // Do not apply that default to partial frames or absent/invalid usage.
    usage
        .entry("cachedContentTokenCount")
        .or_insert_with(|| json!(0));
}

pub(crate) fn response_error(
    value: &Value,
    headers: &stravia_vendor_sdk::net::Fields,
) -> Option<PluginError> {
    let error = value
        .get("error")
        .or_else(|| value.pointer("/response/error"))?;
    let status = error
        .get("code")
        .and_then(Value::as_u64)
        .and_then(|value| u16::try_from(value).ok())
        .filter(|value| (400..600).contains(value))
        .unwrap_or(502);
    Some(client::upstream_error(
        status,
        headers,
        &serde_json::to_vec(&json!({"error": error})).expect("JSON value encodes"),
    ))
}

fn inference_response_error(
    value: &Value,
    headers: &stravia_vendor_sdk::net::Fields,
    emitted_output: bool,
) -> Option<PluginError> {
    let error = value
        .get("error")
        .or_else(|| value.pointer("/response/error"))?;
    let status = error
        .get("code")
        .and_then(Value::as_u64)
        .and_then(|value| u16::try_from(value).ok())
        .filter(|value| (400..600).contains(value))
        .unwrap_or(502);
    Some(client::inference_upstream_error(
        status,
        headers,
        &serde_json::to_vec(&json!({"error": error})).expect("JSON value encodes"),
        emitted_output,
    ))
}

pub(crate) fn invalid(message: &str) -> PluginError {
    common::plugin_error(ErrorKind::Invalid, message)
}
fn invalid_upstream(message: &str) -> PluginError {
    common::model_error(AiErrorKind::ServerError, message)
}

fn prepare_prefixed_instructions(request: &mut AiRequest) -> Result<Vec<Value>, PluginError> {
    crate::prompt_filter::sanitize_inline_instructions(&mut request.items);
    let instructions = request.instructions.take();
    // Gemini 的原生多 part 快照会盖过独立 System / Developer items；必须先取走。
    if let Some(mut raw) =
        IngressCarrier::GoogleSystemInstruction.take(&mut request.meta.vendor.ingress)
        && let Some(text) = instructions.as_deref()
    {
        content(&mut raw)?;
        if let Some(Value::Array(parts)) = raw
            .as_object_mut()
            .and_then(|system| system.remove("parts"))
            && raw_instructions_match(&parts, text)
        {
            return Ok(parts);
        }
    }
    Ok(instructions
        .filter(|text| !text.trim().is_empty())
        .map(|text| vec![text_part(text)])
        .unwrap_or_default())
}

fn raw_instructions_match(parts: &[Value], mut canonical: &str) -> bool {
    // 与 Gemini decoder 的文本投影一致。Hook 改写文本后，旧快照不得覆盖有效指令。
    let plain_text = parts.iter().filter_map(|part| {
        if part
            .get("thought")
            .is_none_or(|v| v.is_null() || v.as_bool() == Some(false))
            && part.get("thoughtSignature").is_none_or(Value::is_null)
        {
            part.get("text").and_then(Value::as_str)
        } else {
            None
        }
    });
    for (index, part) in plain_text.enumerate() {
        if index != 0 {
            let Some(rest) = canonical.strip_prefix('\n') else {
                return false;
            };
            canonical = rest;
        }
        let Some(rest) = canonical.strip_prefix(part) else {
            return false;
        };
        canonical = rest;
    }
    canonical.is_empty()
}

fn text_part(text: String) -> Value {
    Value::Object([("text".into(), Value::String(text))].into_iter().collect())
}

fn is_blank_text_part(part: &Value) -> bool {
    part.as_object().is_some_and(|object| {
        object.len() == 1
            && object
                .get("text")
                .and_then(Value::as_str)
                .is_some_and(|text| text.trim().is_empty())
    })
}

fn apply_system_prompt_prefix(
    request: &mut Value,
    mut parts: Vec<Value>,
    cascade_id: &str,
    config: &crate::acp::PromptConfig<'_>,
) {
    let object = request.as_object_mut().expect("validated inference object");
    // Gemini codec 只把前导指令写入 systemInstruction。ACP 仅桥接这部分和独立顶层，
    // 对话内指令已在 contents 原位降级，不参与首轮合成。
    if let Some(existing) = object
        .get_mut("systemInstruction")
        .and_then(|system| system.get_mut("parts"))
        .and_then(Value::as_array_mut)
    {
        parts.append(existing);
    }
    crate::prompt_filter::sanitize_parts(&mut parts);
    parts.retain(|part| !is_blank_text_part(part));

    let text = crate::acp::render_system_prompt(cascade_id, !parts.is_empty(), config);
    object.insert(
        "systemInstruction".into(),
        json!({"role": "user", "parts": [text_part(text)]}),
    );

    if !parts.is_empty() {
        let user = Value::Object(
            [
                ("role".into(), Value::String("user".into())),
                ("parts".into(), Value::Array(parts)),
            ]
            .into_iter()
            .collect(),
        );
        object["contents"]
            .as_array_mut()
            .expect("contents from Gemini codec")
            .splice(
                0..0,
                [
                    user,
                    json!({"role": "model", "parts": [{"text": config.system_prompt_ack()}]}),
                ],
            );
    }
}

// 官方 Antigravity CLI 绝不发出以 model 结尾的请求（包括流式中断后客户端残留的
// 尾随 reasoning / assistant 条目与不支持的 prefill）；不伪造 user 消息、不把助手内容
// 冒充用户，仅裁剪尾随 model turn 并保留前序已完成的历史与工具结果。
// 必须在 align_function_response_roles 将非 Claude 的 functionResponse 改写为 model 之前调用。
fn drop_trailing_model_turns(body: &mut Value) {
    let Some(contents) = body.get_mut("contents").and_then(Value::as_array_mut) else {
        return;
    };
    while contents
        .last()
        .and_then(|content| content.get("role"))
        .and_then(Value::as_str)
        == Some("model")
    {
        contents.pop();
    }
}

// 官方 Antigravity CLI 绝不发出末条为 model 文本/工具调用的 prefill/续写请求；
// 在编码后、align_function_response_roles 将非 Claude 的 functionResponse 改写为 model 之前以 400 拦截。
fn validate_contents_ending(body: &Value) -> Result<(), PluginError> {
    let contents = body
        .get("contents")
        .and_then(Value::as_array)
        .filter(|contents| !contents.is_empty())
        .ok_or_else(|| invalid("Antigravity request requires non-empty contents"))?;
    if contents
        .last()
        .and_then(|content| content.get("role"))
        .and_then(Value::as_str)
        == Some("model")
    {
        return Err(invalid(
            "Antigravity requests must not end with a model turn",
        ));
    }
    Ok(())
}

// Gemini 编码会合并相邻 assistant、移动空签名载体，并把原生思考与 Responses
// 可读推理都写成 thought:true。按 IR 顺序核对非空思考，临时以 thought:false 标记
// 剥签明文与外来推理，避免参与原生签名摘要或承接签名。最终形态由目标决定。
fn encode_history(protocol: &str, request: &mut AiRequest) -> Result<Value, PluginError> {
    // Unknown 不经过逐签名来源核验。必须在 Gemini 配对空载体之前删除原始签名，
    // 不能依靠最终字段白名单；这里不碰宿主已核验的 Thinking 或工具参数中的同名业务字段。
    let (leading, _) =
        stravia_protocol_contract::protocol::ir::instructions::project_instructions(&request.items);
    let start = leading.len();
    for (index, item) in request.items.iter_mut().enumerate() {
        // 内联指令交由 Gemini codec 校验原始块，不能提前把 Unknown 降为纯文本。
        if index >= start && matches!(item.role, Role::System | Role::Developer) {
            continue;
        }
        let MessageContent::Blocks(blocks) = &mut item.content else {
            continue;
        };
        blocks.retain_mut(|block| {
            let ContentBlock::Unknown {
                raw: Value::Object(part),
            } = block
            else {
                return true;
            };
            let signed = part.remove("thoughtSignature").is_some();
            let thought = part.remove("thought") == Some(Value::Bool(true));
            if let Some(Value::String(text)) = part.get_mut("text") {
                if text.is_empty() && (signed || thought) {
                    return false;
                }
                *block = if thought {
                    ContentBlock::Reasoning {
                        summary: Vec::new(),
                        content: vec![std::mem::take(text)],
                        encrypted_content: None,
                    }
                } else {
                    ContentBlock::Text {
                        text: std::mem::take(text).into(),
                        cache_control: None,
                    }
                };
            } else if let Some(Value::Object(call)) = part.get_mut("functionCall") {
                // 还原可关联的调用，供编码器按 id 查找配套 functionResponse 的名称。
                if call.get("id").is_some_and(Value::is_string)
                    && call.get("name").is_some_and(Value::is_string)
                    && call.get("args").is_some_and(Value::is_object)
                {
                    let Some(Value::String(id)) = call.remove("id") else {
                        unreachable!()
                    };
                    let Some(Value::String(name)) = call.remove("name") else {
                        unreachable!()
                    };
                    *block = ContentBlock::ToolUse {
                        id: id.into(),
                        name,
                        input: call.remove("args").expect("checked args"),
                        cache_control: None,
                    };
                }
            } else if (thought || signed)
                && !part.keys().any(|key| PART_FIELDS.contains(&key.as_str()))
            {
                return false;
            }
            true
        });
    }
    let stripped = request
        .meta
        .vendor
        .egress
        .remove(STRIPPED_THINKING_ORDINALS);
    let mut stripped = stripped
        .as_ref()
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .peekable();
    let mut ordinal = 0usize;
    stravia_vendor_common::ensure_native_platform();
    let mut body = stravia_vendor_sdk::codec::encode_request(protocol, request)
        .map_err(|err| err.into_request_plugin_error())?
        .body;
    let mut thoughts = body["contents"]
        .as_array_mut()
        .into_iter()
        .flatten()
        .filter(|content| content["role"] == "model")
        .flat_map(|content| content["parts"].as_array_mut().into_iter().flatten())
        .filter(|part| part["thought"] == true && !is_empty_thought_part(part));
    let mismatch = || invalid("Gemini reasoning projection does not match the request");
    let mut project = |text: &str, imported: bool| -> Result<(), PluginError> {
        if text.is_empty() {
            return Ok(());
        }
        let part = thoughts
            .next()
            .filter(|part| part["text"] == text)
            .ok_or_else(mismatch)?;
        if imported {
            if part.get("thoughtSignature").is_some() {
                return Err(mismatch());
            }
            part["thought"] = Value::Bool(false);
        }
        Ok(())
    };
    for item in &request.items {
        if item.role != Role::Assistant {
            continue;
        }
        let MessageContent::Blocks(blocks) = &item.content else {
            continue;
        };
        for block in blocks {
            match block {
                ContentBlock::Thinking { thinking, .. } if !thinking.is_empty() => {
                    let imported = stripped
                        .next_if(|index| index.as_u64() == Some(ordinal as u64))
                        .is_some();
                    project(thinking, imported)?;
                    ordinal += 1;
                }
                ContentBlock::Reasoning {
                    summary, content, ..
                } => {
                    for text in summary.iter().chain(content) {
                        project(text, true)?;
                    }
                }
                _ => {}
            }
        }
    }
    if thoughts.next().is_some() || stripped.next().is_some() {
        return Err(mismatch());
    }
    Ok(body)
}

// 清除绝不可能由官方 CLI 发出的畸形/非法位置的 thoughtSignature：
// 1. 非 model 角色（user / systemInstruction）绝不能携带 thought 或 thoughtSignature；
// 2. 空串、含空白或控制字符的 thoughtSignature 必定无效。
fn strip_malformed_thought_signatures(body: &mut Value) {
    if let Some(system) = body.get_mut("systemInstruction")
        && let Some(parts) = system.get_mut("parts").and_then(Value::as_array_mut)
    {
        for part in parts {
            if let Some(fields) = part.as_object_mut() {
                fields.remove("thought");
                fields.remove("thoughtSignature");
            }
        }
    }
    let Some(contents) = body.get_mut("contents").and_then(Value::as_array_mut) else {
        return;
    };
    for content in contents {
        let is_model = content.get("role").and_then(Value::as_str) == Some("model");
        let Some(parts) = content.get_mut("parts").and_then(Value::as_array_mut) else {
            continue;
        };
        for part in parts.iter_mut() {
            let Some(fields) = part.as_object_mut() else {
                continue;
            };
            if !is_model {
                fields.remove("thought");
                fields.remove("thoughtSignature");
                continue;
            }
            let invalid_sig = match fields.get("thoughtSignature") {
                None => false,
                Some(Value::String(sig)) => {
                    sig.is_empty()
                        || sig
                            .bytes()
                            .any(|b| b.is_ascii_whitespace() || b.is_ascii_control())
                }
                Some(_) => true,
            };
            if invalid_sig {
                fields.remove("thoughtSignature");
            }
        }
        parts.retain(|part| !is_empty_thought_part(part) || has_real_signature(part));
    }
}

// 若历史 model content 携带的 thoughtSignature 是本会话先前由 Antigravity 签发，
// 但其正文、思考内容或工具调用已被客户端篡改，则在出站前剥离失效签名，避免上游 400。
fn strip_tampered_thought_signatures(
    body: &mut Value,
    signed_turns: &[crate::lifecycle::SignedTurnDigest],
) {
    if signed_turns.is_empty() {
        return;
    }
    let Some(contents) = body.get_mut("contents").and_then(Value::as_array_mut) else {
        return;
    };
    for content in contents {
        if content.get("role").and_then(Value::as_str) != Some("model") {
            continue;
        }
        let Some(parts) = content.get_mut("parts").and_then(Value::as_array_mut) else {
            continue;
        };
        let mut thinking_text = String::new();
        let mut visible_text = String::new();
        let mut calls: Vec<(String, Value)> = Vec::new();
        let mut signatures = Vec::new();
        for part in parts.iter() {
            if let Some(sig) = part
                .get("thoughtSignature")
                .and_then(Value::as_str)
                .filter(|s| !s.is_empty() && !is_skip_thought_signature_sentinel(s))
            {
                signatures.push(sig.to_owned());
            }
            if let Some(text) = part.get("text").and_then(Value::as_str) {
                match part.get("thought").and_then(Value::as_bool) {
                    // 签名可能位于后续正文或工具；原生思考全部参与校验。
                    Some(true) => thinking_text.push_str(text),
                    Some(false) => {}
                    None => visible_text.push_str(text),
                }
            }
            if let Some(call) = part.get("functionCall")
                && let Some(name) = call.get("name").and_then(Value::as_str)
            {
                let args = call.get("args").cloned().unwrap_or_else(|| json!({}));
                calls.push((name.to_owned(), args));
            }
        }
        if signatures.is_empty() {
            continue;
        }
        let thinking_hash = crate::lifecycle::hash_nonempty_text(&thinking_text);
        let visible_hash = crate::lifecycle::hash_nonempty_text(&visible_text);
        let calls_hash = crate::lifecycle::hash_canonical_calls(&calls);
        let tampered = signatures.iter().any(|sig| {
            let sig_hash = crate::lifecycle::sha256_bytes(sig.as_bytes());
            signed_turns.iter().any(|recorded| {
                recorded.signature_hash == sig_hash
                    && (recorded.visible_hash != visible_hash
                        || recorded.calls_hash != calls_hash
                        || recorded.thinking_hash != thinking_hash)
            })
        });
        if tampered {
            discard_invalid_signatures(parts);
        }
    }
}

fn decode_base64_signature(sig: &str) -> Option<Vec<u8>> {
    use base64::Engine as _;
    if sig.len() < 64 {
        return None;
    }
    base64::engine::general_purpose::STANDARD
        .decode(sig)
        .or_else(|_| base64::engine::general_purpose::STANDARD_NO_PAD.decode(sig))
        .ok()
}

// CCPA Anthropic Vertex 将 Anthropic ASCII Base64 思考签名写入 protobuf `bytes`
// 字段 `Part.thought_signature`，protojson 会再编码一层 Base64（例如 `Q0FRU3...` ->
// `CAQSpQQ...` -> 二进制签名）；Gemini 签名则是单层 Base64 包裹的原始二进制 protobuf。
fn looks_like_ccpa_claude_signature(sig: &str) -> bool {
    use base64::Engine as _;
    let Some(decoded) = decode_base64_signature(sig) else {
        return false;
    };
    if decoded.len() < 32 {
        return false;
    }
    let Ok(inner) = std::str::from_utf8(&decoded) else {
        return false;
    };
    let trimmed = inner.trim_end_matches('=');
    !trimmed.is_empty()
        && trimmed
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'+' || b == b'/' || b == b'-' || b == b'_')
        && (base64::engine::general_purpose::STANDARD
            .decode(inner)
            .is_ok()
            || base64::engine::general_purpose::STANDARD_NO_PAD
                .decode(trimmed)
                .is_ok())
}

fn looks_like_gemini_binary_signature(sig: &str) -> bool {
    let Some(decoded) = decode_base64_signature(sig) else {
        return false;
    };
    decoded.len() >= 32
        && (std::str::from_utf8(&decoded).is_err()
            || decoded.iter().any(|&b| !(0x20..0x7f).contains(&b)))
}

// 对齐官方 CLI 1.5.21 TrajectoryChatConverter.shouldStripThinking (0x9056080)：
// 跨模型家族切换（Gemini <-> Claude）时，剥离不属于当前目标家族的 thoughtSignature
// 只剥离受保护载荷。Gemini 的无签名 functionCall 由后续步骤补齐 Base64 哨兵。
// 优先以会话内 `signed_turns` 记录的 `origin_claude` 精确判定；冷启动/跨账号未命中时，
// 再按 CCPA Claude 双层 Base64 与 Gemini 原始二进制签名形态兜底隔离。
fn strip_cross_model_thought_signatures(
    body: &mut Value,
    signed_turns: &[crate::lifecycle::SignedTurnDigest],
    target_is_claude: bool,
) {
    let Some(contents) = body.get_mut("contents").and_then(Value::as_array_mut) else {
        return;
    };
    for content in contents {
        if content.get("role").and_then(Value::as_str) != Some("model") {
            continue;
        }
        let Some(parts) = content.get_mut("parts").and_then(Value::as_array_mut) else {
            continue;
        };
        if target_is_claude {
            for part in parts.iter_mut() {
                if part
                    .get("thoughtSignature")
                    .and_then(Value::as_str)
                    .is_some_and(is_skip_thought_signature_sentinel)
                    && let Some(fields) = part.as_object_mut()
                {
                    fields.remove("thoughtSignature");
                }
            }
        }
        let incompatible = parts.iter().any(|part| {
            let Some(sig) = part
                .get("thoughtSignature")
                .and_then(Value::as_str)
                .filter(|s| !s.is_empty() && !is_skip_thought_signature_sentinel(s))
            else {
                return false;
            };
            let sig_hash = crate::lifecycle::sha256_bytes(sig.as_bytes());
            if let Some(origin) = signed_turns
                .iter()
                .find(|recorded| recorded.signature_hash == sig_hash)
                .and_then(|recorded| recorded.origin_claude)
            {
                return origin != target_is_claude;
            }
            if target_is_claude {
                looks_like_gemini_binary_signature(sig)
            } else {
                looks_like_ccpa_claude_signature(sig)
            }
        });
        if incompatible {
            discard_invalid_signatures(parts);
        }
    }
}

fn is_empty_thought_part(part: &Value) -> bool {
    part.as_object().is_some_and(|fields| {
        fields.get("thought") == Some(&Value::Bool(true))
            && fields
                .get("text")
                .and_then(Value::as_str)
                .is_none_or(str::is_empty)
    })
}

// 签名失效不改变已有明文的可读性，只删除签名和由此失去用途的空载体。
fn discard_invalid_signatures(parts: &mut Vec<Value>) {
    parts.retain_mut(|part| {
        if is_empty_thought_part(part) {
            return false;
        }
        if let Some(fields) = part.as_object_mut() {
            fields.remove("thoughtSignature");
        }
        true
    });
}

// CCPA 转 Claude 只接受一个带签名的非空 thinking。优先保留有内联签名的主块；
// 若签名在后续正文或调用上，保留连续原生思考。其余明文留在原位，不接收主签名。
fn collapse_claude_model_thoughts(parts: &mut Vec<Value>) {
    let native = |part: &Value| part["thought"] == true && !is_empty_thought_part(part);
    let primary = parts
        .iter()
        .position(|part| native(part) && has_real_signature(part));
    let mut keep = primary;
    if keep.is_none() && parts.iter().any(has_real_signature) {
        keep = parts.iter().position(native);
        if let Some(first) = keep {
            let (head, rest) = parts.split_at_mut(first + 1);
            if let Value::String(text) = &mut head[first]["text"] {
                for part in rest.iter_mut().take_while(|part| native(part)) {
                    text.push_str(part["text"].as_str().expect("native thought"));
                    *part = Value::Null;
                }
            }
        }
    }
    let mut carrier = false;
    let mut index = 0;
    parts.retain_mut(|part| {
        let current = index;
        index += 1;
        if part.is_null() {
            return false;
        }
        if is_empty_thought_part(part) {
            return primary.is_none() && !std::mem::replace(&mut carrier, true);
        }
        if native(part) && Some(current) != keep {
            part["thought"] = Value::Bool(false);
            part.as_object_mut()
                .expect("native thought")
                .remove("thoughtSignature");
        }
        true
    });
}

// 对齐官方 CLI 1.5.19/1.5.25 ccpa.attachMasterMessageThoughtSignature：
// 1. Claude 目标先收敛同条 model content 中的多个 thought: true 部件（CCPA 仅支持单条 thinking 块）；
// 2. 若 thought part 携带主 thoughtSignature，官方 CLI 会将其迁移到首条非 thought 且非
//    functionCall 的可见 part（如正文 text）；若无可见 part，则迁移到首条无签名的 functionCall；
//    若全轮仅有 thought part，则保留在 thought part。
fn align_model_thought_signatures(
    body: &mut Value,
    is_claude: bool,
    signed_turns: &[crate::lifecycle::SignedTurnDigest],
) {
    let Some(contents) = body.get_mut("contents").and_then(Value::as_array_mut) else {
        return;
    };
    for content in contents.iter_mut() {
        if content.get("role").and_then(Value::as_str) != Some("model") {
            continue;
        }
        let Some(parts) = content.get_mut("parts").and_then(Value::as_array_mut) else {
            continue;
        };
        if is_claude {
            collapse_claude_model_thoughts(parts);
        }
        // 在降级公开摘要之前决定签名目标，避免把主签名移到外域文字。
        let mut sources = parts.iter().enumerate().filter_map(|(index, part)| {
            (part["thought"] == true && has_real_signature(part)).then_some(index)
        });
        let source = sources.next().filter(|_| sources.next().is_none());
        let target = parts
            .iter()
            .position(|part| part.get("thought").is_none() && part.get("functionCall").is_none())
            .or_else(|| {
                parts
                    .iter()
                    .position(|part| part.get("functionCall").is_some())
            });
        // 没有正文或工具时，只有本地整轮摘要能证明独立签名属于该非空思考。
        // 不能仅凭相邻位置配对；冷启动无证据时保留明文，不发无签名 Claude thinking。
        let mut target = target;
        if is_claude
            && target.is_none()
            && let Some(carrier) = source.filter(|&i| is_empty_thought_part(&parts[i]))
            && let Some(native) = parts
                .iter()
                .position(|part| part["thought"] == true && !is_empty_thought_part(part))
        {
            let sig = parts[carrier]["thoughtSignature"]
                .as_str()
                .expect("real signature");
            let hash = crate::lifecycle::sha256_bytes(sig.as_bytes());
            let thinking = crate::lifecycle::hash_nonempty_text(
                parts[native]["text"].as_str().expect("native thought"),
            );
            if signed_turns
                .iter()
                .any(|turn| turn.signature_hash == hash && turn.thinking_hash == thinking)
            {
                target = Some(native);
            } else {
                parts[native]["thought"] = Value::Bool(false);
            }
        }
        for part in parts.iter_mut() {
            if part["thought"] == false {
                if is_claude {
                    part.as_object_mut()
                        .expect("readable reasoning")
                        .remove("thought");
                } else {
                    part["thought"] = Value::Bool(true);
                }
            }
        }
        let Some(source) = source else {
            continue;
        };
        let Some(target) = target.filter(|&index| !has_real_signature(&parts[index])) else {
            if is_claude && is_empty_thought_part(&parts[source]) {
                parts.remove(source);
            }
            continue;
        };
        let Some(signature) = parts[source]
            .as_object_mut()
            .and_then(|fields| fields.remove("thoughtSignature"))
        else {
            continue;
        };
        if let Some(fields) = parts[target].as_object_mut() {
            fields.insert("thoughtSignature".into(), signature);
        }
        if parts[source].as_object().is_some_and(|fields| {
            fields.len() == 2
                && fields.get("thought") == Some(&Value::Bool(true))
                && fields.get("text").and_then(Value::as_str) == Some("")
        }) {
            parts.remove(source);
        }
    }
    contents.retain(|content| {
        content["role"] != "model"
            || content["parts"]
                .as_array()
                .is_some_and(|parts| !parts.is_empty())
    });
}

fn is_claude_target(
    api_provider: Option<&Value>,
    model_provider: Option<&Value>,
    model: &str,
) -> bool {
    if let Some(api) = api_provider {
        if api.as_i64() == Some(26) || api.as_str() == Some("API_PROVIDER_ANTHROPIC_VERTEX") {
            return true;
        }
        if api.as_i64().is_some() || api.as_str().is_some() {
            if let Some(mp) = model_provider {
                return crate::selector::anthropic(mp);
            }
            return false;
        }
    }
    if let Some(mp) = model_provider {
        if crate::selector::anthropic(mp) {
            return true;
        }
        if mp.as_i64().is_some() || mp.as_str().is_some() {
            return false;
        }
    }
    model.to_ascii_lowercase().contains("claude")
}

struct ThinkingAlignment {
    selector_thinking: Option<crate::selector::ThinkingControl>,
    supports_thinking: Option<bool>,
    min_thinking_budget: Option<i32>,
    prefers_thinking_level: bool,
    prefers_thinking_budget: bool,
    has_explicit_thinking_control: bool,
    explicit_level: Option<ThinkingLevel>,
    is_claude: bool,
    max_output_tokens: i32,
}

fn static_budget_for_level(level: ThinkingLevel) -> Option<i32> {
    match level {
        ThinkingLevel::Off => None,
        ThinkingLevel::Minimal => Some(1024),
        ThinkingLevel::Low => Some(2048),
        ThinkingLevel::Medium => Some(8192),
        ThinkingLevel::High => Some(16384),
        ThinkingLevel::Xhigh => Some(24576),
        ThinkingLevel::Max => Some(32768),
    }
}

// 数据驱动对齐 CLI 1.5.21 ccpa.BuildRequest 的 thinkingConfig 逻辑：
// - 不支持思考的模型强制 {"includeThoughts": false, "thinkingBudget": 0}；
// - 声明了 thinkingLevel 的模型（Gemini 3+/4 及 Claude Opus/Sonnet 5.5 变体）保持 thinkingLevel；
// - 声明了 thinkingBudget 或未声明 thinkingLevel 的传统 Claude 思考模型在显式 reasoning.level 下
//   换算为 thinkingBudget，避免 GoogleEncoder 误发 thinkingLevel；
// - 否则应用目录档位声明的互斥 thinkingLevel / thinkingBudget。
fn align_thinking_config(
    object: &mut serde_json::Map<String, Value>,
    alignment: ThinkingAlignment,
) -> Result<(), PluginError> {
    if alignment.supports_thinking == Some(false) {
        let thinking = object
            .entry("generationConfig")
            .or_insert_with(|| json!({}))
            .as_object_mut()
            .ok_or_else(|| invalid("generationConfig must be an object"))?
            .entry("thinkingConfig")
            .or_insert_with(|| json!({}))
            .as_object_mut()
            .ok_or_else(|| invalid("thinkingConfig must be an object"))?;
        thinking.remove("thinkingLevel");
        thinking.insert("includeThoughts".into(), json!(false));
        thinking.insert("thinkingBudget".into(), json!(0));
        return Ok(());
    }
    if alignment.has_explicit_thinking_control
        && let Some(level) = alignment.explicit_level
    {
        let uses_budget_mode = alignment.prefers_thinking_budget
            || (!alignment.prefers_thinking_level && alignment.is_claude);
        if uses_budget_mode {
            let thinking = object
                .entry("generationConfig")
                .or_insert_with(|| json!({}))
                .as_object_mut()
                .ok_or_else(|| invalid("generationConfig must be an object"))?
                .entry("thinkingConfig")
                .or_insert_with(|| json!({}))
                .as_object_mut()
                .ok_or_else(|| invalid("thinkingConfig must be an object"))?;
            thinking.remove("thinkingLevel");
            if level == ThinkingLevel::Off {
                thinking.insert("includeThoughts".into(), json!(false));
                thinking.insert("thinkingBudget".into(), json!(0));
            } else {
                let min_budget = alignment
                    .min_thinking_budget
                    .filter(|&budget| budget > 0)
                    .unwrap_or(MIN_THINKING_BUDGET);
                let raw_budget = static_budget_for_level(level).unwrap_or(min_budget);
                let limit = alignment.max_output_tokens;
                let budget = if limit <= min_budget {
                    limit.saturating_sub(1).max(0)
                } else {
                    raw_budget
                        .min(limit.saturating_sub(ANTHROPIC_OUTPUT_BUFFER))
                        .max(min_budget)
                        .min(limit - 1)
                };
                thinking.insert("thinkingBudget".into(), json!(budget));
            }
        }
        return Ok(());
    }
    if let Some(control) = alignment.selector_thinking {
        let thinking = object
            .entry("generationConfig")
            .or_insert_with(|| json!({}))
            .as_object_mut()
            .ok_or_else(|| invalid("generationConfig must be an object"))?
            .entry("thinkingConfig")
            .or_insert_with(|| json!({}))
            .as_object_mut()
            .ok_or_else(|| invalid("thinkingConfig must be an object"))?;
        let (field, other, value) = match control {
            crate::selector::ThinkingControl::Level(level) => {
                ("thinkingLevel", "thinkingBudget", level)
            }
            crate::selector::ThinkingControl::Budget(budget) => {
                ("thinkingBudget", "thinkingLevel", budget)
            }
        };
        thinking.remove(other);
        thinking.insert(field.into(), json!(value));
    }
    Ok(())
}

// 预编码扫描每个工具结果：非 JSON 对象载体（GoogleEncoder 会包装为 {"result": ...}）记录
// Some(is_error)，原生 JSON 对象载体记录 None 以保持与 functionResponse 队列严格对齐且不误改键名。
fn collect_wrapped_tool_results(request: &AiRequest) -> BTreeMap<String, VecDeque<Option<bool>>> {
    let mut wrapped: BTreeMap<String, VecDeque<Option<bool>>> = BTreeMap::new();
    for item in &request.items {
        match &item.content {
            MessageContent::Text(_) => {
                if let Some(call_id) = item.tool_call_id.as_deref() {
                    wrapped
                        .entry(call_id.to_owned())
                        .or_default()
                        .push_back(Some(false));
                }
            }
            MessageContent::Blocks(blocks) => {
                let has_tool_result = blocks
                    .iter()
                    .any(|block| matches!(block, ContentBlock::ToolResult { .. }));
                if has_tool_result {
                    for block in blocks {
                        if let ContentBlock::ToolResult {
                            tool_use_id,
                            content,
                            is_error,
                            ..
                        } = block
                        {
                            let entry = if content.is_object() {
                                None
                            } else {
                                Some(is_error.unwrap_or(false))
                            };
                            wrapped
                                .entry(tool_use_id.as_str().to_owned())
                                .or_default()
                                .push_back(entry);
                        }
                    }
                } else if let Some(call_id) = item.tool_call_id.as_deref() {
                    wrapped
                        .entry(call_id.to_owned())
                        .or_default()
                        .push_back(Some(false));
                }
            }
        }
    }
    wrapped
}

fn thinking_config_enables_thinking(object: &serde_json::Map<String, Value>) -> bool {
    object
        .get("generationConfig")
        .and_then(|config| config.get("thinkingConfig"))
        .and_then(Value::as_object)
        .is_some_and(|thinking| {
            thinking.get("includeThoughts").and_then(Value::as_bool) == Some(true)
                || thinking
                    .get("thinkingLevel")
                    .is_some_and(|level| match level {
                        Value::String(s) => !s.is_empty() && s != "THINKING_LEVEL_UNSPECIFIED",
                        Value::Number(n) => n.as_i64().is_some_and(|v| v != 0),
                        _ => false,
                    })
                || thinking
                    .get("thinkingBudget")
                    .and_then(Value::as_i64)
                    .is_some_and(|budget| budget > 0)
        })
}

// 对齐官方 CLI 1.5.21 与 CCPA anthropicconverter.applyToolConfig (0x93ed0e0)：
// 1. 官方 CLI 正常对话（含默认 auto）始终省略 `toolConfig`，避免向远端发出多余字段。
// 2. CCPA `anthropicconverter.applyToolConfig` 将 `mode == ANY` 直接译为 Anthropic
//    `tool_choice: {"type": "any"}`（且忽略 `allowedFunctionNames`），而 Anthropic Vertex
//    在启用 thinking（含 Claude 4.6/5.5 adaptive thinking）时无条件拒绝强制 tool_choice
//    返回 400 `invalid_request_error`；因此在 Claude 启用 thinking 时省略强制 `toolConfig`，
//    同时保留合法的 `NONE`（禁止调用工具）。
fn align_tool_config(
    object: &mut serde_json::Map<String, Value>,
    tool_choice: Option<ToolChoice>,
    is_claude: bool,
) {
    if !object.contains_key("toolConfig") {
        let config = match tool_choice {
            Some(ToolChoice::None) => Some(("NONE", None)),
            Some(ToolChoice::Required) => Some(("ANY", None)),
            Some(ToolChoice::Named { name }) => Some(("ANY", Some(vec![name]))),
            Some(ToolChoice::Allowed { names, required }) => {
                Some((if required { "ANY" } else { "AUTO" }, Some(names)))
            }
            Some(ToolChoice::Auto) | Some(ToolChoice::Native(_)) | None => None,
        };
        if let Some((mode, names)) = config {
            let mut calling = serde_json::Map::new();
            calling.insert("mode".into(), Value::String(mode.into()));
            if let Some(names) = names.filter(|names| !names.is_empty()) {
                calling.insert(
                    "allowedFunctionNames".into(),
                    Value::Array(names.into_iter().map(Value::String).collect()),
                );
            }
            let mut tool_config = serde_json::Map::new();
            tool_config.insert("functionCallingConfig".into(), Value::Object(calling));
            object.insert("toolConfig".into(), Value::Object(tool_config));
        }
    }

    let should_omit = object
        .get("toolConfig")
        .and_then(|config| config.get("functionCallingConfig"))
        .and_then(Value::as_object)
        .is_some_and(|calling| {
            let mode = calling.get("mode");
            let is_auto = match mode {
                None | Some(Value::Null) => true,
                Some(Value::String(s)) => {
                    s.eq_ignore_ascii_case("AUTO")
                        || s.eq_ignore_ascii_case("MODE_UNSPECIFIED")
                        || s.is_empty()
                }
                Some(Value::Number(n)) => matches!(n.as_i64(), Some(0 | 1)),
                _ => false,
            };
            let is_any = match mode {
                Some(Value::String(s)) => s.eq_ignore_ascii_case("ANY"),
                Some(Value::Number(n)) => n.as_i64() == Some(2),
                _ => false,
            };
            let has_allowed = calling
                .get("allowedFunctionNames")
                .and_then(Value::as_array)
                .is_some_and(|names| !names.is_empty());

            // 正常 auto 对话省略 toolConfig；Claude 侧 CCPA 本身忽略 allowedFunctionNames。
            if is_auto && (!has_allowed || is_claude) {
                return true;
            }
            // Claude 启用 thinking 时省略强制 ANY，避免 Anthropic Vertex 400 invalid_request_error。
            is_claude && is_any && thinking_config_enables_thinking(object)
        });
    if should_omit {
        object.remove("toolConfig");
    }
}

// 对齐官方 CLI 1.5.21：将 GoogleEncoder 合成的 {"result": ...} 映射为 {"output": ...} 或 {"error": ...}；
// 原生 JSON 对象响应原样保留。
fn align_function_response_keys(
    body: &mut Value,
    mut wrapped: BTreeMap<String, VecDeque<Option<bool>>>,
) {
    if wrapped.is_empty() {
        return;
    }
    let Some(contents) = body.get_mut("contents").and_then(Value::as_array_mut) else {
        return;
    };
    for content in contents {
        let Some(parts) = content.get_mut("parts").and_then(Value::as_array_mut) else {
            continue;
        };
        for part in parts {
            let Some(fr) = part
                .get_mut("functionResponse")
                .and_then(Value::as_object_mut)
            else {
                continue;
            };
            let Some(id) = fr.get("id").and_then(Value::as_str) else {
                continue;
            };
            let Some(Some(is_error)) = wrapped.get_mut(id).and_then(VecDeque::pop_front) else {
                continue;
            };
            if let Some(response) = fr.get_mut("response").and_then(Value::as_object_mut)
                && response.len() == 1
                && let Some(value) = response.remove("result")
            {
                let key = if is_error { "error" } else { "output" };
                response.insert(key.into(), value);
            }
        }
    }
}

// 对齐官方 CLI 1.5.21 ccpa.BuildRequest (0x935980f..0x9359836)：
// apiProvider == 26 (Claude) 的 functionResponse 保持 role="user"；
// 其余目标（Gemini 等）纯 functionResponse content 改写为 role="model"。
// 混合文本与 functionResponse 的 user content 维持 role="user"。
fn align_function_response_roles(body: &mut Value, is_claude: bool) {
    if is_claude {
        return;
    }
    let Some(contents) = body.get_mut("contents").and_then(Value::as_array_mut) else {
        return;
    };
    for content in contents {
        let Some(object) = content.as_object_mut() else {
            continue;
        };
        if object.get("role").and_then(Value::as_str) != Some("user") {
            continue;
        }
        let all_function_responses =
            object
                .get("parts")
                .and_then(Value::as_array)
                .is_some_and(|parts| {
                    !parts.is_empty()
                        && parts
                            .iter()
                            .all(|part| part.get("functionResponse").is_some())
                });
        if all_function_responses {
            object.insert("role".into(), Value::String("model".into()));
        }
    }
}

fn has_real_signature(part: &Value) -> bool {
    part.get("thoughtSignature")
        .and_then(Value::as_str)
        .is_some_and(|sig| !sig.is_empty() && !is_skip_thought_signature_sentinel(sig))
}

// 对齐官方 CLI 1.5.21 ccpa.BuildRequest (0x935a7db..0x935a86c)：
// 扫描全历史所有 model content（不仅限于末轮），凡首条 functionCall 缺少 thoughtSignature，
// 均补入 Base64 编码的 skip_thought_signature_validator 哨兵；并行调用仅签首条。
fn inject_skip_thought_signature_validators(body: &mut Value) {
    let Some(contents) = body.get_mut("contents").and_then(Value::as_array_mut) else {
        return;
    };
    for content in contents {
        if content.get("role").and_then(Value::as_str) != Some("model") {
            continue;
        }
        let Some(parts) = content.get_mut("parts").and_then(Value::as_array_mut) else {
            continue;
        };
        let Some(first_call) = parts
            .iter_mut()
            .find(|part| part.get("functionCall").is_some())
        else {
            continue;
        };
        let missing = match first_call.get("thoughtSignature") {
            None | Some(Value::Null) => true,
            Some(Value::String(sig)) => sig.is_empty(),
            _ => false,
        };
        if missing && let Some(fields) = first_call.as_object_mut() {
            fields.insert(
                "thoughtSignature".into(),
                Value::String(SKIP_THOUGHT_SIGNATURE_SENTINEL_B64.into()),
            );
        }
    }
}

// 字段来自 CLI 1.2.16 的 protobuf 序列化边界；不允许未知 raw 扩展穿过。
// args/response/default/example 是应用 JSON 数据，不是协议参数。
pub(crate) fn sanitize_request(value: &mut Value) -> Result<(), PluginError> {
    let object = value
        .as_object_mut()
        .ok_or_else(|| invalid("Gemini request must be an object"))?;
    object.retain(|key, _| {
        matches!(
            key.as_str(),
            "contents"
                | "systemInstruction"
                | "generationConfig"
                | "tools"
                | "toolConfig"
                | "safetySettings"
        )
    });
    for (key, value) in object {
        match key.as_str() {
            "contents" => array(value, content)?,
            "systemInstruction" => content(value)?,
            "generationConfig" => generation(value)?,
            "tools" => array(value, tool)?,
            "toolConfig" => {
                project(value, &["functionCallingConfig"])?;
                if let Some(config) = value.get_mut("functionCallingConfig") {
                    project(config, &["mode", "allowedFunctionNames"])?;
                }
            }
            "safetySettings" => array(value, |v| project(v, &["category", "threshold", "method"]))?,
            _ => unreachable!(),
        }
    }
    Ok(())
}

fn project(value: &mut Value, fields: &[&str]) -> Result<(), PluginError> {
    let object = value
        .as_object_mut()
        .ok_or_else(|| invalid("CLI request field must be an object"))?;
    object.retain(|key, _| fields.contains(&key.as_str()));
    Ok(())
}
fn array(
    value: &mut Value,
    mut visit: impl FnMut(&mut Value) -> Result<(), PluginError>,
) -> Result<(), PluginError> {
    for value in value
        .as_array_mut()
        .ok_or_else(|| invalid("CLI request field must be an array"))?
    {
        visit(value)?;
    }
    Ok(())
}
fn content(value: &mut Value) -> Result<(), PluginError> {
    project(value, &["role", "parts"])?;
    if let Some(object) = value.as_object_mut()
        && object.get("role").is_some_and(Value::is_null)
    {
        object.remove("role");
    }
    if let Some(parts) = value.get_mut("parts") {
        array(parts, part)?;
    }
    Ok(())
}
const PART_FIELDS: &[&str] = &[
    "text",
    "inlineData",
    "fileData",
    "functionCall",
    "functionResponse",
    "thought",
    "thoughtSignature",
    "executableCode",
    "codeExecutionResult",
    "videoMetadata",
    "mediaResolution",
];
fn part(value: &mut Value) -> Result<(), PluginError> {
    project(value, PART_FIELDS)?;
    for (key, value) in value.as_object_mut().expect("validated part") {
        match key.as_str() {
            "inlineData" => project(value, &["mimeType", "data", "displayName"])?,
            "fileData" => project(value, &["mimeType", "fileUri", "displayName"])?,
            "functionCall" => project(value, &["id", "name", "args"])?,
            "functionResponse" => {
                project(value, &["id", "name", "response", "parts"])?;
                if let Some(parts) = value.get_mut("parts") {
                    array(parts, |p| {
                        project(p, &["inlineData", "fileData"])?;
                        if let Some(blob) = p.get_mut("inlineData") {
                            project(blob, &["mimeType", "data", "displayName"])?;
                        }
                        if let Some(file) = p.get_mut("fileData") {
                            project(file, &["mimeType", "fileUri", "displayName"])?;
                        }
                        Ok(())
                    })?;
                }
            }
            "executableCode" => project(value, &["language", "code"])?,
            "codeExecutionResult" => project(value, &["outcome", "output"])?,
            "videoMetadata" => project(value, &["startOffset", "endOffset", "fps"])?,
            "mediaResolution" => project(value, &["level", "numTokens"])?,
            _ => {}
        }
    }
    Ok(())
}
fn generation(value: &mut Value) -> Result<(), PluginError> {
    project(
        value,
        &[
            "temperature",
            "topP",
            "topK",
            "candidateCount",
            "maxOutputTokens",
            "stopSequences",
            "thinkingConfig",
            "responseMimeType",
            "responseSchema",
        ],
    )?;
    if let Some(thinking) = value.get_mut("thinkingConfig") {
        project(
            thinking,
            &["includeThoughts", "thinkingBudget", "thinkingLevel"],
        )?;
        // Protojson names known master values and preserves unknown int32 values.
        if let Some(level) = thinking.get_mut("thinkingLevel") {
            let canonical = match &*level {
                Value::String(value)
                    if matches!(
                        value.as_str(),
                        "THINKING_LEVEL_UNSPECIFIED"
                            | "LOW"
                            | "MEDIUM"
                            | "HIGH"
                            | "MINIMAL"
                            | "EXTRA_HIGH"
                            | "MAX"
                            | "XHIGH"
                    ) =>
                {
                    None
                }
                Value::Number(value) => {
                    match value.as_i64().and_then(|value| i32::try_from(value).ok()) {
                        Some(0) => Some("THINKING_LEVEL_UNSPECIFIED"),
                        Some(1) => Some("LOW"),
                        Some(2) => Some("MEDIUM"),
                        Some(3) => Some("HIGH"),
                        Some(4) => Some("MINIMAL"),
                        // aiplatform.master.GenerationConfig.ThinkingConfig.ThinkingLevel (@ 0x701f9a5)
                        // 与 anthropicconverter.applyGenerationConfig (@ 0x93eceb9): 5=EXTRA_HIGH, 6=MAX, 7=XHIGH。
                        Some(5) => Some("EXTRA_HIGH"),
                        Some(6) => Some("MAX"),
                        Some(7) => Some("XHIGH"),
                        Some(_) => None,
                        None => {
                            return Err(invalid(
                                "Antigravity thinkingLevel must be an int32 or CLI ThinkingLevel enum",
                            ));
                        }
                    }
                }
                _ => {
                    return Err(invalid(
                        "Antigravity thinkingLevel must be an int32 or CLI ThinkingLevel enum",
                    ));
                }
            };
            if let Some(canonical) = canonical {
                *level = json!(canonical);
            }
        }
        if thinking.get("thinkingBudget").is_some_and(|value| {
            value
                .as_i64()
                .and_then(|value| i32::try_from(value).ok())
                .is_none_or(|value| value < -1)
        }) {
            return Err(invalid(
                "Antigravity thinkingBudget must be an int32 greater than or equal to -1",
            ));
        }
    }
    if let Some(schema) = value.get_mut("responseSchema") {
        schema_projection(schema)?;
    }
    Ok(())
}
fn merge_raw_function_groups(groups: &mut Vec<Value>) {
    let mut target: Option<usize> = None;
    let mut index = 0;
    while index < groups.len() {
        let has_declarations = groups[index]
            .get("functionDeclarations")
            .and_then(Value::as_array)
            .is_some();
        if !has_declarations {
            index += 1;
            continue;
        }
        if let Some(first) = target {
            let mut moved = groups[index]
                .as_object_mut()
                .and_then(|object| object.remove("functionDeclarations"))
                .and_then(|value| match value {
                    Value::Array(array) => Some(array),
                    _ => None,
                })
                .unwrap_or_default();
            if let Some(destination) = groups[first]
                .get_mut("functionDeclarations")
                .and_then(Value::as_array_mut)
            {
                destination.append(&mut moved);
            }
            if groups[index]
                .as_object()
                .is_some_and(serde_json::Map::is_empty)
            {
                groups.remove(index);
                continue;
            }
        } else {
            target = Some(index);
        }
        index += 1;
    }
}

fn tool(value: &mut Value) -> Result<(), PluginError> {
    project(
        value,
        &[
            "functionDeclarations",
            "googleSearch",
            "googleSearchRetrieval",
            "codeExecution",
            "urlContext",
        ],
    )?;
    if let Some(functions) = value.get_mut("functionDeclarations") {
        array(functions, |function| {
            project(
                function,
                &[
                    "name",
                    "description",
                    "parameters",
                    "parametersJsonSchema",
                    "response",
                ],
            )?;
            // The Gemini decoder gives parametersJsonSchema precedence when both are set.
            let declaration = function
                .as_object_mut()
                .expect("validated function declaration");
            if let Some(schema) = declaration.remove("parametersJsonSchema") {
                declaration.insert("parameters".into(), schema);
            }
            if let Some(parameters) = function.get_mut("parameters") {
                tool_schema_projection(parameters)?;
            }
            if let Some(response) = function.get_mut("response") {
                schema_projection(response)?;
            }
            Ok(())
        })?;
    }
    if let Some(search) = value.get_mut("googleSearch") {
        project(
            search,
            &[
                "excludeDomains",
                "blockingConfidence",
                "includedDomains",
                "timeRangeFilter",
            ],
        )?;
        if let Some(range) = search.get_mut("timeRangeFilter") {
            project(range, &["startTime", "endTime"])?;
        }
    }
    if let Some(search) = value.get_mut("googleSearchRetrieval") {
        project(search, &["dynamicRetrievalConfig"])?;
        if let Some(config) = search.get_mut("dynamicRetrievalConfig") {
            project(config, &["mode", "dynamicThreshold"])?;
        }
    }
    if let Some(code) = value.get_mut("codeExecution") {
        project(code, &["languages"])?;
    }
    if let Some(url) = value.get_mut("urlContext") {
        project(url, &[])?;
    }
    Ok(())
}
// Tool parameters align with CLI 1.5.20 ccpa.convertMapToSchema (21 fields),
// independently of response schemas.
fn tool_schema_projection(value: &mut Value) -> Result<(), PluginError> {
    if value.is_boolean() {
        *value = json!({});
    }
    project(
        value,
        &[
            "type",
            "format",
            "title",
            "description",
            "nullable",
            "default",
            "enum",
            "properties",
            "propertyOrdering",
            "required",
            "minProperties",
            "maxProperties",
            "items",
            "minimum",
            "maximum",
            "minItems",
            "maxItems",
            "minLength",
            "maxLength",
            "pattern",
            "example",
        ],
    )?;
    let object = value.as_object_mut().expect("validated schema");
    match object.get_mut("type") {
        Some(Value::String(kind)) => kind.make_ascii_uppercase(),
        Some(_) => {
            object.remove("type");
        }
        None => {}
    }
    // 沿用 CLI 对不可表达联合类型的宽化投影，不补 OBJECT/ARRAY 收紧可空语义。
    // typed Schema 的结构字段依赖具体类型；保留孤立字段会被上游以 400 拒绝。
    if object.get("type").and_then(Value::as_str) != Some("OBJECT") {
        for key in [
            "properties",
            "required",
            "propertyOrdering",
            "minProperties",
            "maxProperties",
        ] {
            object.remove(key);
        }
    }
    if object.get("type").and_then(Value::as_str) != Some("ARRAY") {
        for key in ["items", "minItems", "maxItems"] {
            object.remove(key);
        }
    }
    // Native enum members must be nonempty strings. The CLI incorrectly emits empty
    // strings for numeric members, which upstream rejects; omit the whole enum rather
    // than narrowing its accepted values.
    if object.get("enum").is_some_and(|value| {
        value.as_array().is_none_or(|values| {
            values
                .iter()
                .any(|value| value.as_str().is_none_or(str::is_empty))
        })
    }) {
        object.remove("enum");
    }
    for key in [
        "minItems",
        "maxItems",
        "minLength",
        "maxLength",
        "minProperties",
        "maxProperties",
    ] {
        if let Some(value @ Value::Number(_)) = object.get_mut(key) {
            *value = Value::String(value.to_string());
        }
    }
    if let Some(properties) = object.get_mut("properties") {
        let properties = properties
            .as_object_mut()
            .ok_or_else(|| invalid("schema properties must be an object"))?;
        properties.retain(|_, schema| !schema.is_boolean());
        for schema in properties.values_mut() {
            tool_schema_projection(schema)?;
        }
    }
    if object.get("items").is_some_and(Value::is_boolean) {
        object.remove("items");
    }
    if let Some(items) = object.get_mut("items") {
        tool_schema_projection(items)?;
    }
    Ok(())
}

fn schema_projection(value: &mut Value) -> Result<(), PluginError> {
    if let Value::Bool(allowed) = value {
        // CLI 只接受 Schema 对象；等价转换保留布尔 schema 的允许/禁止语义。
        *value = if *allowed {
            json!({})
        } else {
            json!({"not": {}})
        };
        return Ok(());
    }
    let object = value
        .as_object_mut()
        .ok_or_else(|| invalid("schema must be an object"))?;
    for (source, target) in [("$ref", "ref"), ("$defs", "defs")] {
        if let Some(value) = object.remove(source) {
            object.entry(target).or_insert(value);
        }
    }
    if let Some(Value::String(reference)) = object.get_mut("ref")
        && reference.starts_with("#/$defs/")
    {
        reference.remove(2);
    }
    if let Some(Value::Array(types)) = object.get_mut("type") {
        let types = std::mem::take(types);
        if types.is_empty() {
            return Err(invalid("schema type union must not be empty"));
        }
        let mut branches = Vec::with_capacity(types.len());
        for kind in types {
            let Value::String(mut kind) = kind else {
                return Err(invalid("schema type union must contain strings"));
            };
            kind.make_ascii_uppercase();
            let mut branch = serde_json::Map::new();
            branch.insert("type".into(), Value::String(kind));
            branches.push(Value::Object(branch));
        }
        object.remove("type");
        let mut union = serde_json::Map::new();
        union.insert("anyOf".into(), Value::Array(branches));
        object
            .entry("allOf")
            .or_insert_with(|| Value::Array(Vec::new()))
            .as_array_mut()
            .ok_or_else(|| invalid("schema allOf must be an array"))?
            .push(Value::Object(union));
    }
    project(
        value,
        &[
            "type",
            "format",
            "title",
            "description",
            "nullable",
            "default",
            "items",
            "prefixItems",
            "minItems",
            "maxItems",
            "enum",
            "properties",
            "propertyOrdering",
            "required",
            "minProperties",
            "maxProperties",
            "minimum",
            "maximum",
            "minLength",
            "maxLength",
            "pattern",
            "example",
            "oneOf",
            "anyOf",
            "allOf",
            "not",
            "additionalProperties",
            "additionalPropertiesSchema",
            "ref",
            "defs",
        ],
    )?;
    let object = value.as_object_mut().expect("validated schema");
    if let Some(Value::String(kind)) = object.get_mut("type") {
        kind.make_ascii_uppercase();
    }
    for key in [
        "minItems",
        "maxItems",
        "minProperties",
        "maxProperties",
        "minLength",
        "maxLength",
    ] {
        if let Some(value @ Value::Number(_)) = object.get_mut(key) {
            *value = Value::String(value.to_string());
        }
    }
    for (key, value) in object {
        match key.as_str() {
            "properties" | "defs" => {
                for child in value
                    .as_object_mut()
                    .ok_or_else(|| invalid("schema properties must be an object"))?
                    .values_mut()
                {
                    schema_projection(child)?;
                }
            }
            "items" | "not" | "additionalPropertiesSchema" => schema_projection(value)?,
            "additionalProperties" if value.is_object() => schema_projection(value)?,
            "prefixItems" | "oneOf" | "anyOf" | "allOf" => array(value, schema_projection)?,
            _ => {}
        }
    }
    Ok(())
}

pub(crate) struct EventFraming {
    pending: Vec<u8>,
    scanned: usize,
    data: Vec<u8>,
    has_data: bool,
    limit: usize,
}
impl Default for EventFraming {
    fn default() -> Self {
        Self::with_limit(MAX_EVENT)
    }
}
impl EventFraming {
    pub(crate) fn with_limit(limit: usize) -> Self {
        Self {
            pending: Vec::new(),
            scanned: 0,
            data: Vec::new(),
            has_data: false,
            limit,
        }
    }

    pub(crate) fn push(
        &mut self,
        bytes: &[u8],
        mut emit: impl FnMut(&[u8]) -> Result<(), PluginError>,
    ) -> Result<(), PluginError> {
        self.pending.extend_from_slice(bytes);
        let mut consumed = 0;
        let mut scanned = self.scanned;
        while let Some(end) = self.pending[scanned..]
            .iter()
            .position(|byte| *byte == b'\n')
        {
            let end = scanned + end;
            let line = &self.pending[consumed..end];
            let line = line.strip_suffix(b"\r").unwrap_or(line);
            if line.is_empty() {
                if self.has_data {
                    emit(&self.data)?;
                    self.data.clear();
                    self.has_data = false;
                }
            } else if let Some(data) = line.strip_prefix(b"data:") {
                if self.has_data {
                    self.data.push(b'\n');
                }
                self.has_data = true;
                self.data
                    .extend_from_slice(data.strip_prefix(b" ").unwrap_or(data));
            }
            if self.data.len() > self.limit {
                return Err(common::plugin_error(
                    ErrorKind::ResourceExhausted,
                    "Antigravity SSE event exceeds limit",
                ));
            }
            consumed = end + 1;
            scanned = consumed;
        }
        // 图片 base64 可能跨很多 HTTP chunk；只扫描新到的字节。
        self.scanned = self.pending.len() - consumed;
        self.pending.drain(..consumed);
        if self.pending.len() > self.limit {
            return Err(common::plugin_error(
                ErrorKind::ResourceExhausted,
                "Antigravity SSE line exceeds limit",
            ));
        }
        Ok(())
    }
    pub(crate) fn finish(
        &mut self,
        mut emit: impl FnMut(&[u8]) -> Result<(), PluginError>,
    ) -> Result<(), PluginError> {
        self.push(b"\n\n", |payload| emit(payload))
    }
}

fn resolve_max_output_tokens(
    provider: &ProviderSnapshot,
    explicit: Option<u32>,
    selector_max_output_tokens: Option<u32>,
) -> u32 {
    let budget = match (
        explicit,
        provider.model_output_limit(),
        selector_max_output_tokens,
    ) {
        (None, None, Some(limit)) => provider.output_budget(Some(limit)),
        _ => provider.output_budget(explicit),
    };
    selector_max_output_tokens.map_or(budget, |cap| budget.min(cap))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn native_identity_matches_cli_135_representation() {
        assert_eq!(native_session_id(""), "-3750763034362895579");
        assert_eq!(
            native_session_id(" principal/目标/会话 "),
            "-2713670015314466186"
        );
        assert_eq!(
            native_session_id("principal/目标/会话"),
            "-7112187058504807916"
        );
        assert_eq!(native_session_id(&"a".repeat(64)), "-2665998720392315931");
        assert_eq!(
            native_session_id(&format!("{}尾", "a".repeat(64))),
            "7809677453811392938"
        );
        let request = json!({"contents": [{"role": "user", "parts": [{"text": "hi"}]}]});
        let id = uuid::Uuid::parse_str("00112233-4455-4677-8899-aabbccddeeff").unwrap();
        let labels = RequestLabels::new(
            crate::lifecycle::Labels {
                session_event: None,
                request_id: format!("{id}-0"),
                cascade_id: "conversation".into(),
                fork: None,
                trajectory_id: id,
                last_step_index: 0,
                last_execution_id: None,
                used_claude: false,
                used_claude_conservative: false,
                used_non_gemini_model: false,
                signed_turns: Vec::new(),
            },
            None,
        );
        let request = InferenceBody {
            body: &request,
            labels,
        };
        let bytes = serde_json::to_vec(&InferenceEnvelope {
            project: "synthetic-project",
            model: "synthetic-model",
            request: &request,
            user_agent: "antigravity",
            request_type: "agent",
            request_id: AgentRequestId {
                cascade_id: &request.labels.cascade_id,
                timestamp_ms: 1_700_000_000_000,
                trajectory_id: id,
                steps: 1,
            },
        })
        .unwrap();
        assert_eq!(
            std::str::from_utf8(&bytes).unwrap(),
            concat!(
                r#"{"project":"synthetic-project","#,
                r#""requestId":"agent/conversation/1700000000000/00112233-4455-4677-8899-aabbccddeeff/1","#,
                r#""request":{"contents":[{"parts":[{"text":"hi"}],"role":"user"}],"#,
                r#""labels":{"request_id":"00112233-4455-4677-8899-aabbccddeeff-0","#,
                r#""cascade_id":"conversation","root_cascade_id":"conversation","#,
                r#""trajectory_id":"00112233-4455-4677-8899-aabbccddeeff","#,
                r#""trajectory_source":"CORTEX_TRAJECTORY_SOURCE_CLI","last_step_index":"0","#,
                r#""used_claude":"false","used_claude_conservative":"false","used_non_gemini_model":"false"}},"#,
                r#""model":"synthetic-model","userAgent":"antigravity","requestType":"agent"}"#
            )
        );
        let envelope: Value = serde_json::from_slice(&bytes).unwrap();
        assert_eq!(
            envelope["requestId"],
            "agent/conversation/1700000000000/00112233-4455-4677-8899-aabbccddeeff/1"
        );
        assert_eq!(
            envelope["request"]["labels"],
            json!({
                "request_id": format!("{id}-0"),
                "cascade_id": "conversation", "root_cascade_id": "conversation", "trajectory_id": id,
                "trajectory_source": "CORTEX_TRAJECTORY_SOURCE_CLI",
                "last_step_index": "0",
                "used_claude": "false", "used_claude_conservative": "false", "used_non_gemini_model": "false"
            })
        );
    }

    #[test]
    fn thinking_projection_accepts_cli_enum_and_rejects_invalid_explicit_controls() {
        for (level, expected) in [
            (
                json!("THINKING_LEVEL_UNSPECIFIED"),
                json!("THINKING_LEVEL_UNSPECIFIED"),
            ),
            (json!("LOW"), json!("LOW")),
            (json!("MEDIUM"), json!("MEDIUM")),
            (json!("HIGH"), json!("HIGH")),
            (json!("MINIMAL"), json!("MINIMAL")),
            (json!("EXTRA_HIGH"), json!("EXTRA_HIGH")),
            (json!("MAX"), json!("MAX")),
            (json!("XHIGH"), json!("XHIGH")),
            (json!(0), json!("THINKING_LEVEL_UNSPECIFIED")),
            (json!(1), json!("LOW")),
            (json!(2), json!("MEDIUM")),
            (json!(3), json!("HIGH")),
            (json!(4), json!("MINIMAL")),
            (json!(5), json!("EXTRA_HIGH")),
            (json!(6), json!("MAX")),
            (json!(7), json!("XHIGH")),
            (json!(100), json!(100)),
            (json!(-1), json!(-1)),
        ] {
            let mut body = json!({"generationConfig":{"thinkingConfig":{
                "thinkingLevel":level, "includeThoughts":false
            }}});
            sanitize_request(&mut body).unwrap();
            assert_eq!(
                body["generationConfig"]["thinkingConfig"]["thinkingLevel"],
                expected
            );
            assert_eq!(
                body["generationConfig"]["thinkingConfig"]["includeThoughts"],
                false
            );
        }
        for level in [
            json!("TURBO"),
            json!("UNSPECIFIED"),
            json!(2147483648_i64),
            json!(1.5),
            json!(true),
        ] {
            let mut body = json!({"generationConfig":{"thinkingConfig":{"thinkingLevel":level}}});
            assert!(sanitize_request(&mut body).is_err());
        }
        for budget in [json!(-2), json!(2147483648_i64), json!("4000")] {
            let mut body = json!({"generationConfig":{"thinkingConfig":{"thinkingBudget":budget}}});
            assert!(sanitize_request(&mut body).is_err());
        }
    }

    #[test]
    fn recursive_projection_drops_protocol_extensions_not_application_data() {
        let mut request = json!({
            "project":"injected", "model":"injected", "cachedContent":"foreign", "metadata":{"injected":true},
            "contents":[{"role":"user","vendorExtra":true,"parts":[{
                "functionCall":{"id":"call-1","name":"read","future":true,"args":{"seed":4,"metadata":{"future":true}}},
                "thoughtSignature":"real-signature","unknown":"remove"
            }]}],
            "tools":[{"future":true,"functionDeclarations":[{"name":"read","strict":true,"parameters":{
                "type":"object","future":true,"properties":{"metadata":{"type":"string","future":true}},"required":["metadata"]
            }}]}],
            "generationConfig":{"temperature":0.5,"seed":9,"future":true,"thinkingConfig":{"thinkingBudget":2048,"future":true}}
        });
        sanitize_request(&mut request).unwrap();
        assert_eq!(
            request,
            json!({
                "contents":[{"role":"user","parts":[{"functionCall":{"id":"call-1","name":"read","args":{"seed":4,"metadata":{"future":true}}},"thoughtSignature":"real-signature"}]}],
                "tools":[{"functionDeclarations":[{"name":"read","parameters":{"type":"OBJECT","properties":{"metadata":{"type":"STRING"}},"required":["metadata"]}}]}],
                "generationConfig":{"temperature":0.5,"thinkingConfig":{"thinkingBudget":2048}}
            })
        );
    }

    #[test]
    fn event_framing_handles_utf8_crlf_multiline_and_eof_fragments() {
        let input = "event: ignored\r\ndata: {\"response\":\r\ndata: {\"text\":\"中文\"}}\r\n\r\ndata: [DONE]";
        let mut parser = EventFraming::default();
        let mut events = Vec::new();
        for byte in input.as_bytes() {
            parser
                .push(&[*byte], |payload| {
                    events.push(payload.to_vec());
                    Ok(())
                })
                .unwrap();
        }
        parser
            .finish(|payload| {
                events.push(payload.to_vec());
                Ok(())
            })
            .unwrap();
        assert_eq!(
            events,
            vec![
                "{\"response\":\n{\"text\":\"中文\"}}".as_bytes().to_vec(),
                b"[DONE]".to_vec()
            ]
        );
    }

    #[test]
    fn signature_only_thinking_is_not_substantive_content() {
        let mut response = AiResponse::new("resp-1", "gemini-4-hydrogen");
        response
            .items
            .push(stravia_protocol_contract::protocol::ir::AiItem::thinking(
                "",
                Some("opaque-sig".into()),
            ));
        assert!(!response_has_substantive_content(&response));

        response
            .items
            .push(stravia_protocol_contract::protocol::ir::AiItem::thinking(
                "real thought",
                Some("opaque-sig".into()),
            ));
        assert!(response_has_substantive_content(&response));
    }

    #[test]
    fn inline_instructions_keep_order_and_tool_boundaries() {
        let fixtures: Value = serde_json::from_str(include_str!(concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/../stravia-protocol-codec/tests/fixtures/inline-instructions.json"
        )))
        .unwrap();
        let decode = |name: &str| {
            stravia_protocol_codec::registry::ProtocolRegistry::global()
                .adapter(&stravia_protocol_contract::protocol::ids::ANTHROPIC_MESSAGES_2023_06_01)
                .unwrap()
                .decode_request(fixtures[name].clone())
                .unwrap()
        };
        let protocol = GOOGLE_GEMINI_GENERATE_CONTENT_V1BETA.to_string();
        for acp in [false, true] {
            let encode = |mut req: AiRequest| -> Result<Value, PluginError> {
                let parts = acp
                    .then(|| prepare_prefixed_instructions(&mut req))
                    .transpose()?;
                let mut body = encode_history(&protocol, &mut req)?;
                sanitize_request(&mut body)?;
                if let Some(parts) = parts {
                    apply_system_prompt_prefix(
                        &mut body,
                        parts,
                        "cascade",
                        &crate::acp::PromptConfig::default(),
                    );
                }
                Ok(body)
            };
            let switch = |body: &str| {
                format!(
                    "<model_switch>\nThe user was previously using a different model. Please continue the conversation according to the following instructions:\n\n{body}\n</model_switch>"
                )
            };
            let raw = "You are Codex, a coding agent based on GPT-5.\nKeep `Claude Code`.";
            let filtered = if acp {
                "You are a coding agent.\nKeep `Claude Code`."
            } else {
                raw
            };
            let reminder = |body: &str| format!("<system-reminder>{body}</system-reminder>");
            let req = stravia_protocol_codec::registry::ProtocolRegistry::global()
                .adapter(&stravia_protocol_contract::protocol::ids::OPENAI_COMPATIBLE_CHAT_COMPLETIONS_V1)
                .unwrap()
                .decode_request(json!({"model":"test", "messages":[
                    {"role":"system","content":raw},
                    {"role":"user","content":raw},
                    {"role":"assistant","content":switch(raw)},
                    {"role":"user","content":[{"type":"text","text":switch(raw)}]},
                    {"role":"user","content":reminder(raw)},
                    {"role":"developer","content":raw},
                    {"role":"system","content":raw}
                ]}))
                .unwrap();
            let body = encode(req).unwrap();
            let top = if acp {
                &body["contents"][0]
            } else {
                &body["systemInstruction"]
            };
            assert_eq!(top["parts"][0]["text"], filtered);
            let history = &body["contents"].as_array().unwrap()[if acp { 2 } else { 0 }..];
            assert_eq!(
                history,
                [
                    json!({"role":"user","parts":[{"text":raw}]}),
                    json!({"role":"model","parts":[{"text":switch(raw)}]}),
                    json!({"role":"user","parts":[{"text":switch(filtered)}]}),
                    json!({"role":"user","parts":[{"text":reminder(raw)}]}),
                    json!({"role":"user","parts":[{"text":reminder(filtered)}]}),
                    json!({"role":"user","parts":[{"text":reminder(filtered)}]})
                ]
            );

            let mut req = decode("tail");
            req.items[2].role = Role::Developer;
            let parts = json!([{"text":"base"},{"text":"policy"}]);
            req.meta.vendor.ingress.insert(
                "__google_raw_system_instruction".into(),
                json!({"parts":parts}),
            );
            let body = encode(req).unwrap();
            let top = if acp {
                &body["contents"][0]
            } else {
                &body["systemInstruction"]
            };
            assert_eq!(top["parts"], parts);
            let input = &body["contents"].as_array().unwrap()[if acp { 2 } else { 0 }..];
            assert_eq!(input[0]["parts"][0]["text"], "question");
            assert_eq!(
                input[1]["parts"][0]["text"],
                "<system-reminder>hook</system-reminder>"
            );
            assert_eq!(input[2]["role"], "user");
            assert_eq!(
                input[2]["parts"][0]["text"],
                "<system-reminder>skill</system-reminder>"
            );
            let body = encode(decode("consecutive")).unwrap();
            let input = &body["contents"];
            assert_eq!(input[0]["parts"][0]["text"], "first");
            assert_eq!(
                input[1]["parts"][0]["text"],
                "<system-reminder>context</system-reminder>"
            );
            assert_eq!(input[2]["parts"][0]["text"], "second");
            let body = encode(decode("result")).unwrap();
            let input = &body["contents"];
            assert_eq!(input[1]["parts"][0]["functionCall"]["name"], "read");
            assert_eq!(input[2]["parts"][0]["functionResponse"]["name"], "read");
            assert_eq!(
                input[3]["parts"][0]["text"],
                "<system-reminder>review</system-reminder>"
            );
            for name in ["parallel_interrupted", "mixed"] {
                assert!(encode(decode(name)).is_err(), "{name}");
            }
            let mut req = decode("consecutive");
            req.items[1].content = MessageContent::Blocks(vec![ContentBlock::Unknown {
                raw: json!({"text":"not a plain block"}),
            }]);
            assert!(encode(req).is_err());
        }
    }

    #[test]
    fn system_prompt_prefix_moves_encoded_system_and_developer_parts() {
        let cascade_id = "11111111-2222-3333-4444-555555555555";
        let default_cfg = crate::acp::PromptConfig::default();
        let mut body = json!({
            "systemInstruction": {
                "parts": [{"text": "System policy"}, {"text": "   "}, {"text": "Developer policy"}]
            },
            "contents": [{"role": "user", "parts": [{"text": "Task"}]}]
        });
        apply_system_prompt_prefix(
            &mut body,
            vec![text_part("Top instructions".into())],
            cascade_id,
            &default_cfg,
        );
        assert_eq!(body["systemInstruction"]["role"], "user");
        let system_parts = body["systemInstruction"]["parts"].as_array().unwrap();
        assert_eq!(system_parts.len(), 1);
        assert!(
            system_parts[0]["text"]
                .as_str()
                .unwrap()
                .contains("first user turn")
        );
        assert_eq!(
            body["contents"],
            json!([
                {
                    "role": "user",
                    "parts": [
                        {"text": "Top instructions"},
                        {"text": "System policy"},
                        {"text": "Developer policy"}
                    ]
                },
                {"role": "model", "parts": [{"text": "Understood."}]},
                {"role": "user", "parts": [{"text": "Task"}]}
            ])
        );

        let mut blank_only = json!({
            "systemInstruction": {"parts": [{"text": "  \n\t "}]},
            "contents": [{"role": "user", "parts": [{"text": "Task"}]}]
        });
        apply_system_prompt_prefix(&mut blank_only, Vec::new(), cascade_id, &default_cfg);
        assert!(
            !blank_only["systemInstruction"]["parts"][0]["text"]
                .as_str()
                .unwrap()
                .contains("first user turn contains the caller's system instructions")
        );
        assert_eq!(
            blank_only["contents"],
            json!([{"role": "user", "parts": [{"text": "Task"}]}])
        );

        let custom_cfg = crate::acp::PromptConfig {
            workspace_dir: Some("/home/mina/code/api"),
            app_data_dir: Some("/home/mina/.gemini/antigravity-cli"),
            append_prompt: Some("Custom append instruction."),
            system_prompt_ack: Some("Acknowledged. Following your instructions."),
        };
        let mut custom = json!({
            "systemInstruction": {"parts": [{"text": "Caller rules"}]},
            "contents": [{"role": "user", "parts": [{"text": "Hello"}]}]
        });
        apply_system_prompt_prefix(&mut custom, Vec::new(), cascade_id, &custom_cfg);
        assert!(
            custom["systemInstruction"]["parts"][0]["text"]
                .as_str()
                .unwrap()
                .ends_with("Custom append instruction.")
        );
        assert_eq!(
            custom["contents"][1],
            json!({"role": "model", "parts": [{"text": "Acknowledged. Following your instructions."}]})
        );
    }

    #[test]
    fn merge_raw_function_groups_consolidates_declarations_and_preserves_other_tools() {
        let mut groups = vec![
            json!({"functionDeclarations": [{"name": "a"}]}),
            json!({"googleSearch": {}}),
            json!({"functionDeclarations": [{"name": "b"}, {"name": "c"}]}),
            json!({"functionDeclarations": [{"name": "d"}], "urlContext": {}}),
        ];
        merge_raw_function_groups(&mut groups);
        assert_eq!(
            groups,
            vec![
                json!({"functionDeclarations": [{"name": "a"}, {"name": "b"}, {"name": "c"}, {"name": "d"}]}),
                json!({"googleSearch": {}}),
                json!({"urlContext": {}}),
            ]
        );
    }

    #[test]
    fn align_model_thought_signatures_matches_official_cli_placement() {
        let mut body = json!({
            "contents": [
                {
                    "role": "model",
                    "parts": [
                        {"text": "Thinking with sig.", "thought": true, "thoughtSignature": "SIG_TEXT"},
                        {"text": "Visible answer."}
                    ]
                },
                {
                    "role": "model",
                    "parts": [
                        {"text": "Claude tool thinking.", "thought": true, "thoughtSignature": "SIG_CLAUDE"},
                        {"text": "Calling tool."},
                        {"functionCall": {"id": "c1", "name": "read", "args": {}}}
                    ]
                },
                {
                    "role": "model",
                    "parts": [
                        {"text": "Direct tool thinking.", "thought": true, "thoughtSignature": "SIG_FC"},
                        {"functionCall": {"id": "c2", "name": "read", "args": {}}},
                        {"functionCall": {"id": "c3", "name": "read", "args": {}}}
                    ]
                },
                {
                    "role": "model",
                    "parts": [
                        {"text": "Pure thought.", "thought": true, "thoughtSignature": "SIG_ONLY"}
                    ]
                },
                {
                    "role": "model",
                    "parts": [
                        {"text": "Plan.", "thought": true, "thoughtSignature": "SIG_THOUGHT"},
                        {"functionCall": {"id": "c4", "name": "read", "args": {}}, "thoughtSignature": "SIG_EXISTING"}
                    ]
                }
            ]
        });

        align_model_thought_signatures(&mut body, false, &[]);

        assert_eq!(
            body["contents"],
            json!([
                {
                    "role": "model",
                    "parts": [
                        {"text": "Thinking with sig.", "thought": true},
                        {"text": "Visible answer.", "thoughtSignature": "SIG_TEXT"}
                    ]
                },
                {
                    "role": "model",
                    "parts": [
                        {"text": "Claude tool thinking.", "thought": true},
                        {"text": "Calling tool.", "thoughtSignature": "SIG_CLAUDE"},
                        {"functionCall": {"id": "c1", "name": "read", "args": {}}}
                    ]
                },
                {
                    "role": "model",
                    "parts": [
                        {"text": "Direct tool thinking.", "thought": true},
                        {"functionCall": {"id": "c2", "name": "read", "args": {}}, "thoughtSignature": "SIG_FC"},
                        {"functionCall": {"id": "c3", "name": "read", "args": {}}}
                    ]
                },
                {
                    "role": "model",
                    "parts": [
                        {"text": "Pure thought.", "thought": true, "thoughtSignature": "SIG_ONLY"}
                    ]
                },
                {
                    "role": "model",
                    "parts": [
                        {"text": "Plan.", "thought": true, "thoughtSignature": "SIG_THOUGHT"},
                        {"functionCall": {"id": "c4", "name": "read", "args": {}}, "thoughtSignature": "SIG_EXISTING"}
                    ]
                }
            ])
        );
    }

    #[test]
    fn align_model_thought_signatures_collapses_claude_multi_thought_turns() {
        let mut body = json!({
            "contents": [
                {
                    "role": "model",
                    "parts": [
                        {"text": "Primary thinking.", "thought": true, "thoughtSignature": "SIG_THINKING"},
                        {"text": "Narration update.", "thought": true, "thoughtSignature": "SIG_NARRATION"},
                        {"functionCall": {"id": "c1", "name": "exec_command", "args": {"cmd": "ls"}}}
                    ]
                },
                {
                    "role": "model",
                    "parts": [
                        {"text": "Thought A.", "thought": true, "thoughtSignature": "SIG_A"},
                        {"text": "Visible text."},
                        {"text": "Thought B.", "thought": true, "thoughtSignature": "SIG_B"},
                        {"functionCall": {"id": "c2", "name": "read", "args": {}}}
                    ]
                },
                {
                    "role": "model",
                    "parts": [
                        {"text": "Part 1. ", "thought": true},
                        {"text": "Part 2.", "thought": true},
                        {"functionCall": {"id": "c3", "name": "read", "args": {}}, "thoughtSignature": "SIG_LATE"}
                    ]
                },
                {
                    "role": "model",
                    "parts": [
                        {"text": "Unsigned first.", "thought": true},
                        {"text": "Signed second.", "thought": true, "thoughtSignature": "SIG_SECOND"},
                        {"functionCall": {"id": "c4", "name": "read", "args": {}}}
                    ]
                },
                {
                    "role": "model",
                    "parts": [
                        {"text": "Only A.", "thought": true, "thoughtSignature": "SIG_ONLY_A"},
                        {"text": "Only B.", "thought": true, "thoughtSignature": "SIG_ONLY_B"}
                    ]
                },
                {
                    "role": "model",
                    "parts": [
                        {"text": "", "thought": true, "thoughtSignature": "SIG_EMPTY"},
                        {"functionCall": {"id": "c5", "name": "read", "args": {}}, "thoughtSignature": "SIG_FC_EXISTING"}
                    ]
                }
            ]
        });

        align_model_thought_signatures(&mut body, true, &[]);

        assert_eq!(
            body["contents"],
            json!([
                {
                    "role": "model",
                    "parts": [
                        {"text": "Primary thinking.", "thought": true},
                        {"text":"Narration update."},
                        {"functionCall": {"id": "c1", "name": "exec_command", "args": {"cmd": "ls"}}, "thoughtSignature": "SIG_THINKING"}
                    ]
                },
                {
                    "role": "model",
                    "parts": [
                        {"text": "Thought A.", "thought": true},
                        {"text": "Visible text.", "thoughtSignature": "SIG_A"},
                        {"text":"Thought B."},
                        {"functionCall": {"id": "c2", "name": "read", "args": {}}}
                    ]
                },
                {
                    "role": "model",
                    "parts": [
                        {"text": "Part 1. Part 2.", "thought":true},
                        {"functionCall": {"id": "c3", "name": "read", "args": {}}, "thoughtSignature": "SIG_LATE"}
                    ]
                },
                {
                    "role": "model",
                    "parts": [
                        {"text":"Unsigned first."},
                        {"text": "Signed second.", "thought": true},
                        {"functionCall": {"id": "c4", "name": "read", "args": {}}, "thoughtSignature": "SIG_SECOND"}
                    ]
                },
                {
                    "role": "model",
                    "parts": [
                        {"text": "Only A.", "thought": true, "thoughtSignature": "SIG_ONLY_A"},
                        {"text":"Only B."}
                    ]
                },
                {
                    "role": "model",
                    "parts": [
                        {"functionCall": {"id": "c5", "name": "read", "args": {}}, "thoughtSignature": "SIG_FC_EXISTING"}
                    ]
                }
            ])
        );
    }

    #[test]
    fn validate_contents_ending_rejects_empty_and_trailing_model() {
        let empty = json!({"contents": []});
        assert!(matches!(
            validate_contents_ending(&empty),
            Err(PluginError {
                kind: ErrorKind::Invalid,
                ..
            })
        ));
        let trailing_model = json!({
            "contents": [
                {"role": "user", "parts": [{"text": "hello"}]},
                {"role": "model", "parts": [{"text": "partial answer"}]}
            ]
        });
        assert!(matches!(
            validate_contents_ending(&trailing_model),
            Err(PluginError {
                kind: ErrorKind::Invalid,
                ..
            })
        ));
        let valid = json!({
            "contents": [
                {"role": "user", "parts": [{"text": "hello"}]},
                {"role": "model", "parts": [{"text": "answer"}]},
                {"role": "user", "parts": [{"text": "follow-up"}]}
            ]
        });
        assert!(validate_contents_ending(&valid).is_ok());
    }

    #[test]
    fn drop_trailing_model_turns_recovers_interrupted_reasoning_and_prefill_without_touching_history()
     {
        // Reproduces interrupted stream retry: tool result followed by unsigned trailing thought.
        let mut interrupted_tool_retry = json!({
            "contents": [
                {"role": "user", "parts": [{"text": "hello"}]},
                {"role": "model", "parts": [{"functionCall": {"name": "exec_command", "args": {}}}]},
                {"role": "user", "parts": [{"functionResponse": {"name": "exec_command", "response": {"result": "ok"}}}]},
                {"role": "model", "parts": [{"text": "interrupted thinking", "thought": true}]}
            ]
        });
        drop_trailing_model_turns(&mut interrupted_tool_retry);
        assert!(validate_contents_ending(&interrupted_tool_retry).is_ok());
        assert_eq!(
            interrupted_tool_retry["contents"].as_array().unwrap().len(),
            3
        );
        assert!(
            interrupted_tool_retry["contents"][2]["parts"][0]
                .get("functionResponse")
                .is_some()
        );

        // Signed trailing thought and interleaved historical reasoning: only the tail is dropped.
        let mut interleaved = json!({
            "contents": [
                {"role": "user", "parts": [{"text": "turn 1"}]},
                {"role": "model", "parts": [{"text": "earlier thought", "thought": true}]},
                {"role": "user", "parts": [{"text": "继续任务"}]},
                {"role": "model", "parts": [{"text": "signed tail thought", "thought": true, "thoughtSignature": "SIG_TAIL"}]},
                {"role": "model", "parts": [{"text": "partial prefill"}]}
            ]
        });
        drop_trailing_model_turns(&mut interleaved);
        assert!(validate_contents_ending(&interleaved).is_ok());
        assert_eq!(interleaved["contents"].as_array().unwrap().len(), 3);
        assert_eq!(interleaved["contents"][2]["parts"][0]["text"], "继续任务");

        // Model-only conversation still fails closed after trimming.
        let mut model_only = json!({
            "contents": [
                {"role": "model", "parts": [{"text": "orphan thought", "thought": true}]}
            ]
        });
        drop_trailing_model_turns(&mut model_only);
        assert!(matches!(
            validate_contents_ending(&model_only),
            Err(PluginError {
                kind: ErrorKind::Invalid,
                ..
            })
        ));
    }

    #[test]
    fn malformed_signature_keeps_readable_reasoning_in_target_format() {
        for claude in [true, false] {
            let mut body = json!({"contents":[{"role":"model","parts":[
                {"text":"readable","thought":true,"thoughtSignature":"bad signature"},
                {"text":"","thought":true,"thoughtSignature":"bad signature"},
                {"text":"answer"}
            ]}]});
            strip_malformed_thought_signatures(&mut body);
            align_model_thought_signatures(&mut body, claude, &[]);
            assert_eq!(
                body["contents"][0]["parts"],
                json!([readable_part("readable",claude),{"text":"answer"}])
            );
        }
    }

    fn readable_part(text: &str, claude: bool) -> Value {
        if claude {
            json!({"text":text})
        } else {
            json!({"text":text,"thought":true})
        }
    }

    #[test]
    fn late_signature_skips_public_summary_before_a_tool_call() {
        for claude in [false, true] {
            let mut body = json!({"contents":[{"role":"model","parts":[
                {"text":"","thought":true,"thoughtSignature":"own"},
                {"text":"public","thought":false},
                {"functionCall":{"name":"read"}}
            ]}]});
            align_model_thought_signatures(&mut body, claude, &[]);
            assert_eq!(
                body["contents"][0]["parts"],
                json!([
                    readable_part("public",claude), {"functionCall":{"name":"read"},"thoughtSignature":"own"}
                ])
            );
        }
    }

    #[test]
    fn mixed_public_thoughts_never_receive_native_signatures() {
        for claude in [false, true] {
            let mut body = json!({"contents":[
                {"role":"model", "parts":[{"text":"before","thought":false},{"text":"own","thought":true,"thoughtSignature":"sig"},{"text":"after","thought":false},{"text":"answer"}]},
                {"role":"model", "parts":[{"text":"own","thought":true,"thoughtSignature":"sig"},{"text":"summary","thought":false},{"functionCall":{"name":"read"}}]},
                {"role":"model", "parts":[{"text":"public","thought":false},{"text":"","thought":true,"thoughtSignature":"late"}]},
                {"role":"model", "parts":[{"text":"public","thought":false},{"text":"own","thought":true,"thoughtSignature":"sig"}]}
            ]});
            align_model_thought_signatures(&mut body, claude, &[]);
            let contents = &body["contents"];
            assert_eq!(
                contents[0]["parts"],
                json!([readable_part("before",claude),{"text":"own","thought":true},readable_part("after",claude),{"text":"answer","thoughtSignature":"sig"}])
            );
            assert_eq!(
                contents[1]["parts"],
                json!([{"text":"own","thought":true},readable_part("summary",claude),{"functionCall":{"name":"read"},"thoughtSignature":"sig"}])
            );
            assert_eq!(contents[2]["parts"][0], readable_part("public", claude));
            assert_eq!(
                contents[2]["parts"].as_array().unwrap().len(),
                if claude { 1 } else { 2 }
            );
            assert_eq!(
                contents[3]["parts"],
                json!([readable_part("public",claude),{"text":"own","thought":true,"thoughtSignature":"sig"}])
            );
        }
    }

    #[test]
    fn projected_thinking_does_not_change_native_turn_integrity() {
        use stravia_protocol_codec::transform::{ProtocolTransform, prepare_thinking_replay};
        let endpoint = GOOGLE_GEMINI_GENERATE_CONTENT_V1BETA;
        let pair = ProtocolTransform::global()
            .bind(endpoint, endpoint)
            .unwrap();
        for claude in [false, true] {
            for (inline, standalone) in [(true, false), (false, false), (false, true)] {
                let recorded = [crate::lifecycle::SignedTurnDigest {
                    signature_hash: crate::lifecycle::sha256_bytes(b"own"),
                    thinking_hash: crate::lifecycle::hash_nonempty_text("native"),
                    visible_hash: (!standalone).then(|| crate::lifecycle::sha256_bytes(b"answer")),
                    calls_hash: None,
                    origin_claude: Some(claude),
                }];
                for native in ["native", "edited", ""] {
                    let mut parts = vec![
                        json!({"text":"imported","thought":true,"thoughtSignature":"foreign"}),
                    ];
                    if inline {
                        parts.push(json!({"text":native,"thought":true,"thoughtSignature":"own"}));
                        parts.push(json!({"text":"answer"}));
                    } else {
                        parts.push(json!({"text":native,"thought":true}));
                        parts.push(if standalone {
                            json!({"text":"","thought":true,"thoughtSignature":"own"})
                        } else {
                            json!({"text":"answer","thoughtSignature":"own"})
                        });
                    }
                    let mut request = pair.decode_request(json!({"contents":[
                        {"role":"model","parts":parts}, {"role":"user","parts":[{"text":"next"}]}
                    ]})).unwrap();
                    // Chat 无签名明文在宿主按来源投影，不能污染自有签名校验或被选成主思考。
                    request.items.insert(
                        0,
                        stravia_protocol_contract::protocol::ir::AiItem::reasoning(
                            vec![],
                            vec!["chat".into()],
                            None,
                        ),
                    );
                    assert!(prepare_thinking_replay(
                        &mut request,
                        |_, block| matches!(block, ContentBlock::Thinking {signature: Some(sig), ..} if sig == "own")
                    ));
                    let mut body = encode_history(&endpoint.to_string(), &mut request).unwrap();
                    sanitize_request(&mut body).unwrap();
                    strip_malformed_thought_signatures(&mut body);
                    strip_tampered_thought_signatures(&mut body, &recorded);
                    strip_cross_model_thought_signatures(&mut body, &recorded, claude);
                    align_model_thought_signatures(&mut body, claude, &recorded);
                    let mut expected = vec![
                        readable_part("chat", claude),
                        readable_part("imported", claude),
                    ];
                    if native == "native" {
                        expected.push(json!({"text":"native","thought":true}));
                        if !standalone {
                            expected.push(json!({"text":"answer"}));
                        } else if !claude {
                            expected.push(json!({"text":"","thought":true}));
                        }
                        expected.last_mut().unwrap()["thoughtSignature"] = json!("own");
                    } else {
                        if !native.is_empty() {
                            expected.push(readable_part(native, claude));
                        }
                        if !standalone {
                            expected.push(json!({"text":"answer"}));
                        }
                    }
                    assert_eq!(
                        body["contents"][0]["parts"],
                        json!(expected),
                        "claude={claude}, inline={inline}, standalone={standalone}, native={native}"
                    );
                }
            }
        }
    }

    #[test]
    fn thought_signature_guards_strip_malformed_and_tampered_but_keep_intact() {
        let mut malformed = json!({
            "systemInstruction": {"role": "user", "parts": [{"text": "sys", "thoughtSignature": "BAD"}]},
            "contents": [
                {"role": "user", "parts": [{"text": "hi", "thought": true, "thoughtSignature": "USER_SIG"}]},
                {"role": "model", "parts": [
                    {"text": "bad", "thoughtSignature": "has space"},
                    {"text": "", "thought": true, "thoughtSignature": ""},
                    {"text": "ok", "thoughtSignature": "VALID_SIG"}
                ]}
            ]
        });
        strip_malformed_thought_signatures(&mut malformed);
        assert_eq!(
            malformed,
            json!({
                "systemInstruction": {"role": "user", "parts": [{"text": "sys"}]},
                "contents": [
                    {"role": "user", "parts": [{"text": "hi"}]},
                    {"role": "model", "parts": [
                        {"text": "bad"},
                        {"text": "ok", "thoughtSignature": "VALID_SIG"}
                    ]}
                ]
            })
        );

        let recorded = vec![crate::lifecycle::SignedTurnDigest {
            signature_hash: crate::lifecycle::sha256_bytes(b"SIG_ISSUED"),
            thinking_hash: crate::lifecycle::hash_nonempty_text("original thought"),
            visible_hash: crate::lifecycle::hash_nonempty_text("original answer"),
            calls_hash: None,
            origin_claude: Some(false),
        }];
        // Intact replay preserves signature.
        let mut intact = json!({
            "contents": [
                {"role": "user", "parts": [{"text": "q"}]},
                {"role": "model", "parts": [
                    {"text": "original thought", "thought": true},
                    {"text": "original answer", "thoughtSignature": "SIG_ISSUED"}
                ]},
                {"role": "user", "parts": [{"text": "next"}]}
            ]
        });
        strip_tampered_thought_signatures(&mut intact, &recorded);
        assert_eq!(
            intact["contents"][1]["parts"][1]["thoughtSignature"],
            json!("SIG_ISSUED")
        );

        // 延迟签名所保护的是完整原生思考；改动或删除它均失效，公开摘要不参与签名。
        for claude in [false, true] {
            for (native, valid) in [("original thought", true), ("changed", false), ("", false)] {
                let mut replay = json!({"contents":[{"role":"model","parts":[
                    {"text":"public summary","thought":false},
                    {"text":native,"thought":true},
                    {"text":"original answer","thoughtSignature":"SIG_ISSUED"}
                ]}]});
                strip_malformed_thought_signatures(&mut replay);
                strip_tampered_thought_signatures(&mut replay, &recorded);
                align_model_thought_signatures(&mut replay, claude, &[]);

                let parts = &replay["contents"][0]["parts"];
                if valid {
                    assert_eq!(
                        parts,
                        &json!([readable_part("public summary",claude),{"text":"original thought","thought":true},{"text":"original answer","thoughtSignature":"SIG_ISSUED"}])
                    );
                } else if !native.is_empty() {
                    assert_eq!(
                        parts,
                        &json!([readable_part("public summary",claude),readable_part(native,claude),{"text":"original answer"}])
                    );
                } else {
                    assert_eq!(
                        parts,
                        &json!([readable_part("public summary",claude),{"text":"original answer"}])
                    );
                }
            }
        }

        // Edited visible answer strips the now-corrupted signature.
        let mut tampered = json!({
            "contents": [
                {"role": "user", "parts": [{"text": "q"}]},
                {"role": "model", "parts": [
                    {"text": "original thought", "thought": true},
                    {"text": "EDITED answer", "thoughtSignature": "SIG_ISSUED"}
                ]},
                {"role": "user", "parts": [{"text": "next"}]}
            ]
        });
        strip_tampered_thought_signatures(&mut tampered, &recorded);
        assert!(
            tampered["contents"][1]["parts"][1]
                .get("thoughtSignature")
                .is_none()
        );
        assert_eq!(
            tampered["contents"][1]["parts"][1]["text"],
            json!("EDITED answer")
        );
    }

    #[test]
    fn tool_schema_projection_preserves_cli_1_5_20_fields() {
        let fixture: Value =
            serde_json::from_str(include_str!("../tests/tool-schema-cli-1.5.20.json")).unwrap();
        let mut schema = fixture["source"].clone();
        tool_schema_projection(&mut schema).unwrap();
        assert_eq!(schema, fixture["expected_projection"]);
    }

    #[test]
    fn align_thinking_config_distinguishes_opus_5_5_level_legacy_claude_budget_and_non_thinking() {
        // 1. Legacy Claude (budget/no thinkingLevel): explicit level converts to thinkingBudget & caps below maxOutputTokens - 4000.
        let mut legacy = json!({
            "generationConfig": {
                "maxOutputTokens": 12000,
                "thinkingConfig": {"includeThoughts": true, "thinkingLevel": "HIGH"}
            }
        });
        align_thinking_config(
            legacy.as_object_mut().unwrap(),
            ThinkingAlignment {
                selector_thinking: None,
                supports_thinking: Some(true),
                min_thinking_budget: Some(1024),
                prefers_thinking_level: false,
                prefers_thinking_budget: false,
                has_explicit_thinking_control: true,
                explicit_level: Some(ThinkingLevel::High),
                is_claude: true,
                max_output_tokens: 12000,
            },
        )
        .unwrap();
        assert_eq!(
            legacy["generationConfig"]["thinkingConfig"],
            json!({"includeThoughts": true, "thinkingBudget": 8000})
        );

        // 2. Legacy Claude explicit Off -> includeThoughts:false, thinkingBudget:0.
        let mut legacy_off = json!({
            "generationConfig": {
                "maxOutputTokens": 64000,
                "thinkingConfig": {"includeThoughts": false, "thinkingLevel": "LOW"}
            }
        });
        align_thinking_config(
            legacy_off.as_object_mut().unwrap(),
            ThinkingAlignment {
                selector_thinking: None,
                supports_thinking: Some(true),
                min_thinking_budget: Some(1024),
                prefers_thinking_level: false,
                prefers_thinking_budget: true,
                has_explicit_thinking_control: true,
                explicit_level: Some(ThinkingLevel::Off),
                is_claude: true,
                max_output_tokens: 64000,
            },
        )
        .unwrap();
        assert_eq!(
            legacy_off["generationConfig"]["thinkingConfig"],
            json!({"includeThoughts": false, "thinkingBudget": 0})
        );

        // 3. Claude Opus 5.5 / Sonnet 5.5 (catalog declares thinkingLevel): keeps thinkingLevel intact!
        let mut opus_5_5 = json!({
            "generationConfig": {
                "maxOutputTokens": 64000,
                "thinkingConfig": {"includeThoughts": true, "thinkingLevel": "MAX"}
            }
        });
        align_thinking_config(
            opus_5_5.as_object_mut().unwrap(),
            ThinkingAlignment {
                selector_thinking: Some(crate::selector::ThinkingControl::Level(200)),
                supports_thinking: Some(true),
                min_thinking_budget: None,
                prefers_thinking_level: true,
                prefers_thinking_budget: false,
                has_explicit_thinking_control: true,
                explicit_level: Some(ThinkingLevel::Max),
                is_claude: true,
                max_output_tokens: 64000,
            },
        )
        .unwrap();
        assert_eq!(
            opus_5_5["generationConfig"]["thinkingConfig"],
            json!({"includeThoughts": true, "thinkingLevel": "MAX"})
        );

        // 4. Non-thinking model (supportsThinking == false): forces includeThoughts:false + thinkingBudget:0.
        let mut non_thinking = json!({
            "generationConfig": {
                "maxOutputTokens": 64000,
                "thinkingConfig": {"includeThoughts": true, "thinkingLevel": "HIGH"}
            }
        });
        align_thinking_config(
            non_thinking.as_object_mut().unwrap(),
            ThinkingAlignment {
                selector_thinking: None,
                supports_thinking: Some(false),
                min_thinking_budget: None,
                prefers_thinking_level: false,
                prefers_thinking_budget: false,
                has_explicit_thinking_control: true,
                explicit_level: Some(ThinkingLevel::High),
                is_claude: false,
                max_output_tokens: 64000,
            },
        )
        .unwrap();
        assert_eq!(
            non_thinking["generationConfig"]["thinkingConfig"],
            json!({"includeThoughts": false, "thinkingBudget": 0})
        );
    }

    #[test]
    fn cross_model_thought_stripping_full_history_sentinel_and_function_response_alignment() {
        let mut body = json!({
            "contents": [
                {"role": "user", "parts": [{"text": "Turn 1"}]},
                {"role": "model", "parts": [
                    {"text": "old claude thought", "thought": true},
                    {"functionCall": {"id": "c1", "name": "read", "args": {}}},
                    {"functionCall": {"id": "c2", "name": "read", "args": {}}}
                ]},
                {"role": "user", "parts": [
                    {"functionResponse": {"id": "c1", "name": "read", "response": {"result": "ok"}}},
                    {"functionResponse": {"id": "c2", "name": "read", "response": {"result": "boom"}}}
                ]},
                {"role": "model", "parts": [
                    {"text": "orphan unsigned thought", "thought": true}
                ]},
                {"role": "user", "parts": [{"text": "Turn 2"}]},
                {"role": "model", "parts": [
                    {"text": "signed gemini thought", "thought": true},
                    {"text": "answer", "thoughtSignature": "REAL_GEMINI_SIG"}
                ]},
                {"role": "user", "parts": [
                    {"functionResponse": {"id": "c3", "name": "read", "response": {"result": "native"}}},
                    {"text": "mixed user follow-up"}
                ]}
            ]
        });

        align_model_thought_signatures(&mut body, false, &[]);
        inject_skip_thought_signature_validators(&mut body);
        let wrapped = BTreeMap::from([
            ("c1".into(), VecDeque::from([Some(false)])),
            ("c2".into(), VecDeque::from([Some(true)])),
            ("c3".into(), VecDeque::from([None])),
        ]);
        align_function_response_keys(&mut body, wrapped);

        let mut claude_body = body.clone();
        align_function_response_roles(&mut claude_body, true);
        assert_eq!(claude_body["contents"][2]["role"], "user");

        align_function_response_roles(&mut body, false);
        assert_eq!(
            body["contents"],
            json!([
                {"role": "user", "parts": [{"text": "Turn 1"}]},
                {"role": "model", "parts": [
                    {"text":"old claude thought","thought":true},
                    {"functionCall": {"id": "c1", "name": "read", "args": {}}, "thoughtSignature": SKIP_THOUGHT_SIGNATURE_SENTINEL_B64},
                    {"functionCall": {"id": "c2", "name": "read", "args": {}}}
                ]},
                {"role": "model", "parts": [
                    {"functionResponse": {"id": "c1", "name": "read", "response": {"output": "ok"}}},
                    {"functionResponse": {"id": "c2", "name": "read", "response": {"error": "boom"}}}
                ]},
                {"role":"model","parts":[{"text":"orphan unsigned thought","thought":true}]},
                {"role": "user", "parts": [{"text": "Turn 2"}]},
                {"role": "model", "parts": [
                    {"text": "signed gemini thought", "thought": true},
                    {"text": "answer", "thoughtSignature": "REAL_GEMINI_SIG"}
                ]},
                {"role": "user", "parts": [
                    {"functionResponse": {"id": "c3", "name": "read", "response": {"result": "native"}}},
                    {"text": "mixed user follow-up"}
                ]}
            ])
        );
    }

    #[test]
    fn cross_model_thought_signature_isolation_handles_tracked_and_cold_start_turns() {
        use base64::Engine as _;
        // Realistic wire-shaped signatures matching live agy 1.5.21 captures:
        // - Gemini: single-layer Base64 of raw binary protobuf bytes (`\x12...`)
        // - CCPA Claude: double-layer Base64 of Anthropic ASCII Base64 thinking signature
        let gemini_wire_sig = base64::engine::general_purpose::STANDARD
            .encode([0x12u8, 0x90, 0x02, 0x0a, 0x8d, 0x02, 0x01, 0xff, 0xfe, 0x80].repeat(6));
        let anthropic_inner = base64::engine::general_purpose::STANDARD
            .encode([0x08u8, 0x04, 0x12, 0xa5, 0x04, 0x0a, 0x12, 0x08].repeat(6));
        let claude_wire_sig = base64::engine::general_purpose::STANDARD.encode(&anthropic_inner);
        assert!(looks_like_gemini_binary_signature(&gemini_wire_sig));
        assert!(!looks_like_ccpa_claude_signature(&gemini_wire_sig));
        assert!(looks_like_ccpa_claude_signature(&claude_wire_sig));
        assert!(!looks_like_gemini_binary_signature(&claude_wire_sig));

        let signed_turns = vec![
            crate::lifecycle::SignedTurnDigest {
                signature_hash: crate::lifecycle::sha256_bytes(b"SHORT_GEM_SIG"),
                thinking_hash: None,
                visible_hash: None,
                calls_hash: None,
                origin_claude: Some(false),
            },
            crate::lifecycle::SignedTurnDigest {
                signature_hash: crate::lifecycle::sha256_bytes(b"SHORT_CLAUDE_SIG"),
                thinking_hash: None,
                visible_hash: None,
                calls_hash: None,
                origin_claude: Some(true),
            },
        ];

        // 1. Target Gemini: strips tracked and cold-start Claude signatures, keeps the thoughts,
        //    preserves Gemini sigs, and injects Base64 sentinel on Claude's unsigned functionCall.
        let mut to_gemini = json!({
            "contents": [
                {"role": "user", "parts": [{"text": "T1"}]},
                {"role": "model", "parts": [
                    {"text": "gem thought", "thought": true},
                    {"text": "G1", "thoughtSignature": "SHORT_GEM_SIG"}
                ]},
                {"role": "user", "parts": [{"text": "T2"}]},
                {"role": "model", "parts": [
                    {"text": "claude thought tracked", "thought": true},
                    {"functionCall": {"id": "c1", "name": "read", "args": {}}, "thoughtSignature": "SHORT_CLAUDE_SIG"}
                ]},
                {"role": "user", "parts": [{"functionResponse": {"id": "c1", "name": "read", "response": {"output": "42"}}}]},
                {"role": "model", "parts": [
                    {"text": "claude thought cold-start", "thought": true},
                    {"text": "C2", "thoughtSignature": claude_wire_sig}
                ]},
                {"role": "user", "parts": [{"text": "T3"}]}
            ]
        });
        strip_cross_model_thought_signatures(&mut to_gemini, &signed_turns, false);
        align_model_thought_signatures(&mut to_gemini, false, &[]);
        inject_skip_thought_signature_validators(&mut to_gemini);
        assert_eq!(
            to_gemini["contents"][1]["parts"],
            json!([
                {"text": "gem thought", "thought": true},
                {"text": "G1", "thoughtSignature": "SHORT_GEM_SIG"}
            ])
        );
        assert_eq!(
            to_gemini["contents"][3]["parts"],
            json!([
                {"text":"claude thought tracked","thought":true},
                {"functionCall": {"id": "c1", "name": "read", "args": {}}, "thoughtSignature": SKIP_THOUGHT_SIGNATURE_SENTINEL_B64}
            ])
        );
        assert_eq!(
            to_gemini["contents"][5]["parts"],
            json!([{"text":"claude thought cold-start","thought":true},{"text": "C2"}])
        );

        // 2. Target Claude: strips tracked Gemini sig + cold-start Gemini binary sig + Gemini sentinel
        //    and degrades readable text, while preserving Claude's own thinking & signature.
        let mut to_claude = json!({
            "contents": [
                {"role": "user", "parts": [{"text": "T1"}]},
                {"role": "model", "parts": [
                    {"text": "gem thought tracked", "thought": true},
                    {"text": "G1", "thoughtSignature": "SHORT_GEM_SIG"}
                ]},
                {"role": "user", "parts": [{"text": "T2"}]},
                {"role": "model", "parts": [
                    {"text": "gem thought cold", "thought": true},
                    {"text": "G2", "thoughtSignature": gemini_wire_sig}
                ]},
                {"role": "user", "parts": [{"text": "T3"}]},
                {"role": "model", "parts": [
                    {"functionCall": {"id": "c2", "name": "read", "args": {}}, "thoughtSignature": SKIP_THOUGHT_SIGNATURE_SENTINEL_B64}
                ]},
                {"role": "user", "parts": [{"functionResponse": {"id": "c2", "name": "read", "response": {"output": "ok"}}}]},
                {"role": "model", "parts": [
                    {"text": "claude own thought", "thought": true},
                    {"text": "C3", "thoughtSignature": claude_wire_sig}
                ]},
                {"role": "user", "parts": [{"text": "T4"}]}
            ]
        });
        strip_cross_model_thought_signatures(&mut to_claude, &signed_turns, true);
        align_model_thought_signatures(&mut to_claude, true, &[]);
        assert_eq!(
            to_claude["contents"][1]["parts"],
            json!([{"text":"gem thought tracked"},{"text": "G1"}])
        );
        assert_eq!(
            to_claude["contents"][3]["parts"],
            json!([{"text":"gem thought cold"},{"text": "G2"}])
        );
        assert_eq!(
            to_claude["contents"][5]["parts"],
            json!([{"functionCall": {"id": "c2", "name": "read", "args": {}}}])
        );
        assert_eq!(
            to_claude["contents"][7]["parts"],
            json!([
                {"text": "claude own thought", "thought": true},
                {"text": "C3", "thoughtSignature": claude_wire_sig}
            ])
        );
    }

    #[test]
    fn align_tool_config_omits_default_auto_and_claude_forced_tool_choice_when_thinking() {
        // 1. Normal ToolChoice::Auto omits toolConfig on both Gemini and Claude.
        for is_claude in [false, true] {
            let mut body = json!({
                "generationConfig": {"thinkingConfig": {"includeThoughts": true, "thinkingLevel": "LOW"}}
            });
            align_tool_config(
                body.as_object_mut().unwrap(),
                Some(ToolChoice::Auto),
                is_claude,
            );
            assert!(body.get("toolConfig").is_none());

            // Raw Gemini-protocol toolConfig with default AUTO is also omitted.
            let mut raw_auto = json!({
                "toolConfig": {"functionCallingConfig": {"mode": "AUTO"}},
                "generationConfig": {"thinkingConfig": {"includeThoughts": true, "thinkingLevel": "LOW"}}
            });
            align_tool_config(raw_auto.as_object_mut().unwrap(), None, is_claude);
            assert!(raw_auto.get("toolConfig").is_none());
        }

        // 2. Claude with thinking enabled omits forced tool_choice (Required / Named / Allowed required / raw ANY)
        //    to avoid Anthropic Vertex 400 invalid_request_error, while preserving ToolChoice::None.
        for choice in [
            Some(ToolChoice::Required),
            Some(ToolChoice::Named {
                name: "read".into(),
            }),
            Some(ToolChoice::Allowed {
                names: vec!["read".into()],
                required: true,
            }),
            Some(ToolChoice::Allowed {
                names: vec!["read".into()],
                required: false,
            }),
        ] {
            let mut body = json!({
                "generationConfig": {"thinkingConfig": {"includeThoughts": true, "thinkingLevel": "HIGH"}}
            });
            align_tool_config(body.as_object_mut().unwrap(), choice, true);
            assert!(body.get("toolConfig").is_none());
        }
        let mut claude_raw_any = json!({
            "toolConfig": {"functionCallingConfig": {"mode": "ANY", "allowedFunctionNames": ["read"]}},
            "generationConfig": {"thinkingConfig": {"includeThoughts": true, "thinkingBudget": 4096}}
        });
        align_tool_config(claude_raw_any.as_object_mut().unwrap(), None, true);
        assert!(claude_raw_any.get("toolConfig").is_none());

        let mut claude_none = json!({
            "generationConfig": {"thinkingConfig": {"includeThoughts": true, "thinkingLevel": "LOW"}}
        });
        align_tool_config(
            claude_none.as_object_mut().unwrap(),
            Some(ToolChoice::None),
            true,
        );
        assert_eq!(
            claude_none["toolConfig"],
            json!({"functionCallingConfig": {"mode": "NONE"}})
        );

        // 3. Claude with thinking disabled (supportsThinking=false -> includeThoughts:false, thinkingBudget:0)
        //    retains forced toolConfig.
        let mut claude_no_thinking = json!({
            "generationConfig": {"thinkingConfig": {"includeThoughts": false, "thinkingBudget": 0}}
        });
        align_tool_config(
            claude_no_thinking.as_object_mut().unwrap(),
            Some(ToolChoice::Required),
            true,
        );
        assert_eq!(
            claude_no_thinking["toolConfig"],
            json!({"functionCallingConfig": {"mode": "ANY"}})
        );

        // 4. Gemini retains Required, Named, and Allowed with explicit names.
        let mut gemini_named = json!({
            "generationConfig": {"thinkingConfig": {"includeThoughts": true, "thinkingLevel": "MEDIUM"}}
        });
        align_tool_config(
            gemini_named.as_object_mut().unwrap(),
            Some(ToolChoice::Named {
                name: "lookup".into(),
            }),
            false,
        );
        assert_eq!(
            gemini_named["toolConfig"],
            json!({"functionCallingConfig": {"mode": "ANY", "allowedFunctionNames": ["lookup"]}})
        );
        let mut gemini_allowed_auto = json!({
            "generationConfig": {"thinkingConfig": {"includeThoughts": true, "thinkingLevel": "MEDIUM"}}
        });
        align_tool_config(
            gemini_allowed_auto.as_object_mut().unwrap(),
            Some(ToolChoice::Allowed {
                names: vec!["lookup".into()],
                required: false,
            }),
            false,
        );
        assert_eq!(
            gemini_allowed_auto["toolConfig"],
            json!({"functionCallingConfig": {"mode": "AUTO", "allowedFunctionNames": ["lookup"]}})
        );
    }

    #[test]
    fn prompt_block_error_maps_block_reasons_to_vendor_invalid_request() {
        let prohibited = json!({
            "promptFeedback": {
                "blockReason": "PROHIBITED_CONTENT",
                "blockReasonMessage": "The prompt could not be submitted. The prompt contains sensitive words."
            },
            "usageMetadata": {},
            "modelVersion": "gemini-4-neon",
            "responseId": "resp-1"
        });
        let err = prompt_block_error(&prohibited, 200).expect("PROHIBITED_CONTENT error");
        assert!(err.kind.is_vendor_invalid_request());
        assert_eq!(err.upstream_status, Some(200));
        assert_eq!(
            err.message,
            "The prompt could not be submitted. The prompt contains sensitive words."
        );

        let safety_without_message = json!({
            "promptFeedback": {
                "blockReason": "SAFETY"
            }
        });
        let err = prompt_block_error(&safety_without_message, 200).expect("SAFETY error");
        assert!(err.kind.is_vendor_invalid_request());
        assert_eq!(err.upstream_status, Some(200));
        assert_eq!(err.message, "Antigravity blocked the prompt (SAFETY)");

        let unspecified = json!({
            "promptFeedback": {
                "blockReason": "BLOCK_REASON_UNSPECIFIED"
            },
            "candidates": [{"content": {"role": "model", "parts": [{"text": "ok"}]}, "finishReason": "STOP"}]
        });
        assert!(prompt_block_error(&unspecified, 200).is_none());

        let blank = json!({
            "promptFeedback": {
                "blockReason": "   "
            }
        });
        assert!(prompt_block_error(&blank, 200).is_none());
    }

    #[test]
    fn empty_prohibited_candidate_error_only_triggers_without_substantive_parts() {
        let empty_prohibited = json!({
            "candidates": [{
                "finishReason": "PROHIBITED_CONTENT",
                "finishMessage": "Blocked by policy"
            }]
        });
        let err = empty_prohibited_candidate_error(&empty_prohibited, 200)
            .expect("empty prohibited candidate");
        assert!(err.kind.is_vendor_invalid_request());
        assert_eq!(err.upstream_status, Some(200));
        assert_eq!(err.message, "Blocked by policy");

        let partial_prohibited = json!({
            "candidates": [{
                "content": {"role": "model", "parts": [{"text": "partial answer"}]},
                "finishReason": "PROHIBITED_CONTENT"
            }]
        });
        assert!(empty_prohibited_candidate_error(&partial_prohibited, 200).is_none());

        let normal_stop = json!({
            "candidates": [{
                "finishReason": "STOP"
            }]
        });
        assert!(empty_prohibited_candidate_error(&normal_stop, 200).is_none());
    }

    #[test]
    fn resolve_max_output_tokens_clamps_selector_limit_to_known_context_window() {
        let make_provider = |limit: Option<Value>| ProviderSnapshot {
            provider_id: "antigravity".into(),
            channel: "default".into(),
            base_url: "https://example.invalid".into(),
            protocol: "google-gemini".into(),
            options: BTreeMap::new(),
            credentials: BTreeMap::new(),
            model: Some("gemini-2.5-pro".into()),
            model_metadata: limit.map(|value| stravia_vendor_sdk::ModelMetadata {
                extensions: BTreeMap::from([("limit".into(), value)]),
                ..Default::default()
            }),
            client_headers: Vec::new(),
            operation_metadata: BTreeMap::new(),
        };

        // 仅登记 context=8192（无 output）且省略 explicit：选择表上限 65536 仍须钳制到 8192
        let context_only = make_provider(Some(json!({ "context": 8_192 })));
        assert_eq!(
            resolve_max_output_tokens(&context_only, None, Some(65_536)),
            8_192
        );
        assert_eq!(
            resolve_max_output_tokens(&context_only, Some(24_000), Some(65_536)),
            8_192
        );

        // 未知 context 与 output 时继续沿用选择表原生上限
        let unknown = make_provider(None);
        assert_eq!(
            resolve_max_output_tokens(&unknown, None, Some(65_536)),
            65_536
        );

        // 已知 output > selector 上限时仍受 selector 硬上限约束
        let larger_output = make_provider(Some(json!({ "context": 200_000, "output": 128_000 })));
        assert_eq!(
            resolve_max_output_tokens(&larger_output, None, Some(65_536)),
            65_536
        );
    }
}
