//! Cursor ConnectRPC `InferenceService` inference for Grok Build 2.0.9 unified.
//!
//! Uses Cursor's official HTTP/2 `BidiSSETransport` (`BidiService/BidiAppend` +
//! `InferenceService/RunInferenceSSE`) so the full bidirectional handshake
//! (`run_request` -> `run_ready` -> `invoke_model` -> `invocation_response`* ->
//! `invocation_end` -> `finish_run`) runs over standard Wasm `http_start` streams
//! using the Node.js agent-host OpenSSL TLS/H2 shape.

use std::collections::HashMap;

use serde_json::{Map, Value};
use stravia_protocol_contract::protocol::ir::{
    AiError, AiErrorKind, AiItem, AiRequest, AiStreamDelta, ContentBlock, MediaSource,
    MessageContent, Role, ToolCall, ToolCallId, Usage,
};
use stravia_vendor_common::common;
use stravia_vendor_sdk::{
    ErrorKind, GuestHost, OperationOutput, PluginError, ProviderSnapshot, read_http_body,
};

use crate::discovery::{
    DEFAULT_REASONING_PARAMETER_ID, META_DEFAULT_PARAMETERS, META_MAX_MODE_ONLY,
    META_PARAMETERS_KNOWN, META_REASONING_PARAMETER_ID, META_VARIANTS, StoredModelVariant,
    default_variant,
};
use crate::proto::{
    self, ConnectFrameDecoder, InferenceStreamResponse, ModelParameter, ProtoWriter,
    RoutingMessage, RunInferenceServerMessage,
};
use crate::{
    CURSOR_AGENT_HOST_CLIENT_VERSION, GROK_CLIENT_VERSION, MAX_JSON_BODY, access_token,
    api_base_url, cursor_client_key, grok_net_options, net_fields,
};

const CONNECT_USER_AGENT: &str = "connect-es/1.6.1";

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct ResolvedRequestedModel {
    pub(crate) max_mode: bool,
    pub(crate) parameters: Vec<ModelParameter>,
}

pub(crate) fn resolve_requested_model(
    request: &AiRequest,
    metadata: Option<&stravia_vendor_sdk::ModelMetadata>,
) -> Result<ResolvedRequestedModel, PluginError> {
    use stravia_protocol_contract::thinking::{TargetThinkingControl, ThinkingLevel};

    let (requested_effort, explicit_target_control) = match &request.reasoning.target_control {
        Some(TargetThinkingControl::Hidden) => (None, false),
        Some(TargetThinkingControl::Effort { value }) => {
            let trimmed = value.trim();
            ((!trimmed.is_empty()).then_some(trimmed), true)
        }
        None => match request.reasoning.level {
            Some(ThinkingLevel::Off) => (Some("none"), false),
            Some(level) => (Some(level.as_str()), false),
            None => (None, false),
        },
    };

    let extensions = metadata.map(|m| &m.extensions);
    let max_mode_only = extensions
        .and_then(|ext| ext.get(META_MAX_MODE_ONLY))
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let parameters_known = extensions
        .and_then(|ext| ext.get(META_PARAMETERS_KNOWN))
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let reasoning_param_id = extensions
        .and_then(|ext| ext.get(META_REASONING_PARAMETER_ID))
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty());
    let declared_efforts: Option<Vec<&str>> = extensions
        .and_then(|ext| ext.get("reasoning_efforts"))
        .and_then(Value::as_array)
        .map(|arr| {
            arr.iter()
                .filter_map(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .collect()
        });
    let variants: Vec<StoredModelVariant> = extensions
        .and_then(|ext| ext.get(META_VARIANTS))
        .and_then(|v| serde_json::from_value(v.clone()).ok())
        .unwrap_or_default();
    let default_params: Vec<ModelParameter> = extensions
        .and_then(|ext| ext.get(META_DEFAULT_PARAMETERS))
        .and_then(|v| serde_json::from_value(v.clone()).ok())
        .unwrap_or_default();

    let starting_variant = default_variant(&variants, max_mode_only);
    let starting_params = starting_variant
        .map(|v| v.parameters.as_slice())
        .unwrap_or(&default_params);
    let starting_max_mode = max_mode_only || starting_variant.is_some_and(|v| v.is_max_mode);

    let Some(requested_effort) = requested_effort else {
        return Ok(ResolvedRequestedModel {
            max_mode: starting_max_mode,
            parameters: starting_params.to_vec(),
        });
    };

    // Resolve and validate against declared `reasoning_efforts` when present.
    let resolved_effort = if let Some(efforts) = declared_efforts.as_deref() {
        match efforts
            .iter()
            .find(|candidate| candidate.eq_ignore_ascii_case(requested_effort))
        {
            Some(exact) => *exact,
            None => {
                return Err(common::plugin_error(
                    ErrorKind::Invalid,
                    format!(
                        "Grok model does not declare requested reasoning effort `{requested_effort}`"
                    ),
                ));
            }
        }
    } else {
        requested_effort
    };

    // Discovered model explicitly has no reasoning effort parameter: do not invent
    // unknown parameters that upstream rejects with BAD_MODEL_NAME.
    let param_id = match reasoning_param_id {
        Some(id) => id,
        None if parameters_known && declared_efforts.is_none() => {
            if explicit_target_control {
                return Err(common::plugin_error(
                    ErrorKind::Invalid,
                    "Grok model does not declare a reasoning effort parameter",
                ));
            }
            return Ok(ResolvedRequestedModel {
                max_mode: starting_max_mode,
                parameters: starting_params.to_vec(),
            });
        }
        None => DEFAULT_REASONING_PARAMETER_ID,
    };

    if let Some(solved) = solve_parameter_change(
        &variants,
        starting_params,
        param_id,
        resolved_effort,
        max_mode_only,
    ) {
        return Ok(ResolvedRequestedModel {
            max_mode: max_mode_only || solved.is_max_mode,
            parameters: solved.parameters.clone(),
        });
    }

    let merged = merge_param(
        starting_params,
        ModelParameter {
            id: param_id.to_owned(),
            value: resolved_effort.to_owned(),
        },
    );
    Ok(ResolvedRequestedModel {
        max_mode: starting_max_mode,
        parameters: merged,
    })
}

fn merge_param(params: &[ModelParameter], change: ModelParameter) -> Vec<ModelParameter> {
    let mut next = params.to_vec();
    if let Some(existing) = next.iter_mut().find(|p| p.id == change.id) {
        existing.value = change.value;
    } else {
        next.push(change);
    }
    next
}

fn params_match_exactly(variant: &StoredModelVariant, params: &[ModelParameter]) -> bool {
    variant.parameters.len() == params.len()
        && variant
            .parameters
            .iter()
            .all(|vp| params.iter().any(|p| p.id == vp.id && p.value == vp.value))
}

fn count_matching_params(variant: &StoredModelVariant, params: &[ModelParameter]) -> usize {
    variant
        .parameters
        .iter()
        .filter(|vp| params.iter().any(|p| p.id == vp.id && p.value == vp.value))
        .count()
}

/// Port of `solveParameterChange` from `xai-grok-agent-host.cjs`.
fn solve_parameter_change<'a>(
    variants: &'a [StoredModelVariant],
    current_params: &[ModelParameter],
    param_id: &str,
    param_value: &str,
    want_max: bool,
) -> Option<&'a StoredModelVariant> {
    if variants.is_empty() {
        return None;
    }
    let merged = merge_param(
        current_params,
        ModelParameter {
            id: param_id.to_owned(),
            value: param_value.to_owned(),
        },
    );
    if let Some(exact) = variants.iter().find(|v| params_match_exactly(v, &merged)) {
        return Some(exact);
    }
    let tiebreak_params = default_variant(variants, want_max)
        .map(|v| v.parameters.as_slice())
        .unwrap_or(&[]);
    variants
        .iter()
        .filter(|v| {
            v.parameters
                .iter()
                .any(|p| p.id == param_id && p.value == param_value)
        })
        .max_by_key(|v| {
            (
                count_matching_params(v, &merged),
                count_matching_params(v, tiebreak_params),
            )
        })
}

pub(crate) fn execute(
    host: &GuestHost,
    provider: &ProviderSnapshot,
    request: AiRequest,
) -> Result<OperationOutput, PluginError> {
    let model = provider
        .model
        .as_deref()
        .map(str::trim)
        .filter(|m| !m.is_empty())
        .or_else(|| (!request.model.trim().is_empty()).then_some(request.model.trim()))
        .ok_or_else(|| common::plugin_error(ErrorKind::Invalid, "inference requires a model"))?
        .to_owned();

    let token = access_token(provider)?;
    let client_key = cursor_client_key(provider);
    let conversation_id = conversation_id_for(provider);
    let request_id = uuid::Uuid::new_v4().to_string();
    let invocation_id = uuid::Uuid::new_v4().to_string();
    let base = api_base_url(provider);

    let resolved_model = resolve_requested_model(&request, provider.model_metadata.as_ref())?;
    let run_request_msg =
        encode_run_request_for(&conversation_id, &model, &resolved_model, &request);
    let stream_request_bytes = encode_inference_stream_request(&request)?;

    host.emit_started()?;

    // 1) Queue seqno=0 (RunInferenceRunRequest) before opening RunInferenceSSE so the
    //    server never blocks waiting for the initial client frame before flushing headers.
    bidi_append(
        host,
        &base,
        token,
        &client_key,
        &request_id,
        0,
        &run_request_msg,
    )?;

    // 2) Open the server-streaming RunInferenceSSE response channel.
    let sse_req = stravia_vendor_sdk::net::Request {
        method: "POST".into(),
        url: format!("{base}/aiserver.v1.InferenceService/RunInferenceSSE"),
        headers: net_fields(streaming_headers(token, &client_key, &request_id)),
        body: proto::encode_connect_frame(&proto::encode_bidi_request_id(&request_id)),
    };
    let sse_resp = host.http_start(sse_req, &grok_net_options())?;
    let status = sse_resp.status()?;
    if !(200..300).contains(&status) {
        let body = read_http_body(&sse_resp, MAX_JSON_BODY)?;
        return Err(http_status_error("RunInferenceSSE", status, &body));
    }

    let mut decoder = ConnectFrameDecoder::new();
    let mut parser = RunInferenceStream::new(&invocation_id, &model);
    let mut output = stravia_vendor_sdk::codec::open_accumulator()
        .map_err(|err| err.into_response_plugin_error())?;

    let mut emit = |delta: AiStreamDelta| -> Result<(), PluginError> {
        host.emit_delta(&delta)?;
        if let AiStreamDelta::StreamError { error } = delta {
            return Err(PluginError {
                kind: ErrorKind::upstream(Some(error.kind), None),
                message: error.message,
                upstream_status: error.status_code,
            });
        }
        output
            .push_deltas(std::slice::from_ref(&delta))
            .map_err(|err| err.into_response_plugin_error())?;
        Ok(())
    };

    let mut invoked = false;
    while let Some(chunk) = sse_resp.read_body()? {
        decoder.push(&chunk);
        while let Some(frame) = decoder
            .next_frame()
            .map_err(|e| common::plugin_error(ErrorKind::InvalidResponse, e))?
        {
            if frame.is_end_stream() {
                check_end_stream_error(&frame.payload)?;
                continue;
            }
            let server_msg = proto::decode_server_message(&frame.payload)
                .map_err(|e| common::plugin_error(ErrorKind::InvalidResponse, e))?;
            match server_msg {
                RunInferenceServerMessage::RunReady {
                    resolved_model,
                    config_fingerprint,
                } => {
                    if let Some(m) = resolved_model {
                        parser.set_resolved_model(m);
                    }
                    if !invoked {
                        let invoke_msg = proto::encode_client_invoke_model(
                            &invocation_id,
                            &stream_request_bytes,
                            &config_fingerprint,
                        );
                        bidi_append(host, &base, token, &client_key, &request_id, 1, &invoke_msg)?;
                        invoked = true;
                    }
                }
                RunInferenceServerMessage::InvocationResponse { stream_response } => {
                    parser.handle_response(*stream_response, &mut emit)?;
                }
                RunInferenceServerMessage::InvocationEnd { error } => {
                    parser.handle_end(error, &mut emit)?;
                    break;
                }
                RunInferenceServerMessage::Heartbeat | RunInferenceServerMessage::Other => {}
            }
            if parser.is_finished() {
                break;
            }
        }
        if parser.is_finished() {
            break;
        }
    }

    if !invoked {
        return Err(common::plugin_error(
            ErrorKind::InvalidResponse,
            "Cursor RunInference stream closed before RunReady handshake",
        ));
    }
    if decoder.has_trailing_bytes() && !parser.is_finished() {
        return Err(common::plugin_error(
            ErrorKind::InvalidResponse,
            "truncated ConnectRPC frame on RunInferenceSSE stream",
        ));
    }

    parser.finish(&mut emit)?;

    // Best-effort FinishRun (seqno=2); ignore transport errors after invocation already completed.
    let finish_msg = proto::encode_client_finish_run(false, true);
    let _ = bidi_append(host, &base, token, &client_key, &request_id, 2, &finish_msg);

    let mut complete = output
        .finish()
        .map_err(|err| err.into_response_plugin_error())?;
    if complete.model.is_empty() {
        complete.model = model;
    }
    host.emit_completed(&complete)?;
    Ok(OperationOutput::Infer(Box::new(complete)))
}

fn bidi_append(
    host: &GuestHost,
    base: &str,
    token: &str,
    client_key: &str,
    request_id: &str,
    seqno: i64,
    payload: &[u8],
) -> Result<(), PluginError> {
    let body = proto::encode_bidi_append_request(request_id, seqno, payload);
    let req = stravia_vendor_sdk::net::Request {
        method: "POST".into(),
        url: format!("{base}/aiserver.v1.BidiService/BidiAppend"),
        headers: net_fields(unary_headers(token, client_key, request_id)),
        body,
    };
    let resp = host.http_start(req, &grok_net_options())?;
    let status = resp.status()?;
    let resp_body = read_http_body(&resp, MAX_JSON_BODY)?;
    if !(200..300).contains(&status) {
        return Err(http_status_error("BidiAppend", status, &resp_body));
    }
    Ok(())
}

/// Headers matching the captured `connect-es/1.6.1` H2 `RunInference` stream in exact wire order.
pub(crate) fn streaming_headers(
    token: &str,
    client_key: &str,
    request_id: &str,
) -> Vec<(String, String)> {
    let trace = traceparent();
    vec![
        ("authorization".into(), format!("Bearer {token}")),
        ("backend-traceparent".into(), trace.clone()),
        ("connect-accept-encoding".into(), "gzip".into()),
        ("connect-content-encoding".into(), "gzip".into()),
        ("connect-protocol-version".into(), "1".into()),
        ("content-type".into(), "application/connect+proto".into()),
        ("traceparent".into(), trace),
        ("user-agent".into(), CONNECT_USER_AGENT.into()),
        ("x-cursor-client-arch".into(), "x64".into()),
        ("x-cursor-client-key".into(), client_key.into()),
        ("x-cursor-client-os".into(), "linux".into()),
        ("x-cursor-client-type".into(), "cli".into()),
        (
            "x-cursor-client-version".into(),
            CURSOR_AGENT_HOST_CLIENT_VERSION.into(),
        ),
        (
            "x-cursor-host-app-name".into(),
            "grok-build-headless".into(),
        ),
        (
            "x-cursor-host-app-version".into(),
            GROK_CLIENT_VERSION.into(),
        ),
        ("x-cursor-streaming".into(), "true".into()),
        ("x-original-request-id".into(), request_id.into()),
        ("x-request-id".into(), request_id.into()),
        ("cookie".into(), String::new()),
    ]
}

fn unary_headers(token: &str, client_key: &str, request_id: &str) -> Vec<(String, String)> {
    let trace = traceparent();
    vec![
        ("authorization".into(), format!("Bearer {token}")),
        ("backend-traceparent".into(), trace.clone()),
        ("connect-protocol-version".into(), "1".into()),
        ("content-type".into(), "application/proto".into()),
        ("traceparent".into(), trace),
        ("user-agent".into(), CONNECT_USER_AGENT.into()),
        ("x-cursor-client-arch".into(), "x64".into()),
        ("x-cursor-client-key".into(), client_key.into()),
        ("x-cursor-client-os".into(), "linux".into()),
        ("x-cursor-client-type".into(), "cli".into()),
        (
            "x-cursor-client-version".into(),
            CURSOR_AGENT_HOST_CLIENT_VERSION.into(),
        ),
        (
            "x-cursor-host-app-name".into(),
            "grok-build-headless".into(),
        ),
        (
            "x-cursor-host-app-version".into(),
            GROK_CLIENT_VERSION.into(),
        ),
        ("x-original-request-id".into(), request_id.into()),
        ("x-request-id".into(), request_id.into()),
        ("cookie".into(), String::new()),
    ]
}

fn traceparent() -> String {
    let trace = uuid::Uuid::new_v4().simple().to_string();
    let span = uuid::Uuid::new_v4().simple().to_string();
    format!("00-{trace}-{}-01", &span[..16])
}

fn conversation_id_for(provider: &ProviderSnapshot) -> String {
    if let Some(raw) = provider
        .operation_metadata
        .get("client_conversation_id")
        .and_then(Value::as_str)
        .or_else(|| common::session_affinity(provider))
    {
        if let Ok(parsed) = uuid::Uuid::parse_str(raw.trim()) {
            return parsed.to_string();
        }
        return uuid::Uuid::new_v5(&uuid::Uuid::NAMESPACE_OID, raw.as_bytes()).to_string();
    }
    uuid::Uuid::new_v4().to_string()
}

pub(crate) fn encode_run_request_for(
    conversation_id: &str,
    model: &str,
    resolved: &ResolvedRequestedModel,
    request: &AiRequest,
) -> Vec<u8> {
    let mut routing_texts: Vec<(i32, String)> = Vec::new();
    for item in &request.items {
        let role = match item.role {
            Role::User => 1,
            Role::Assistant => 2,
            _ => continue,
        };
        let text = collect_plain_text(&item.content);
        if !text.is_empty() {
            routing_texts.push((role, text));
        }
    }
    let refs: Vec<RoutingMessage<'_>> = routing_texts
        .iter()
        .map(|(role, text)| RoutingMessage {
            role: *role,
            text: text.as_str(),
        })
        .collect();
    let run_req = proto::encode_run_request(
        conversation_id,
        model,
        resolved.max_mode,
        &resolved.parameters,
        &refs,
    );
    proto::encode_client_run_request(&run_req)
}

const ROLE_USER: i32 = 1;
const ROLE_ASSISTANT: i32 = 2;
const ROLE_TOOL: i32 = 3;
const ROLE_SYSTEM: i32 = 4;

pub(crate) fn encode_inference_stream_request(request: &AiRequest) -> Result<Vec<u8>, PluginError> {
    let mut w = ProtoWriter::new();

    // field 1: messages (repeated InferenceCoreMessage)
    if let Some(instructions) = request
        .instructions
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        w.write_message(1, &encode_text_message(ROLE_SYSTEM, instructions));
    }
    for item in &request.items {
        let msg = encode_item_message(item)?;
        w.write_message(1, &msg);
    }

    // field 2: tools (repeated InferenceAgentTool)
    if let Some(tools) = &request.tools {
        for tool in tools {
            let mut tw = ProtoWriter::new();
            tw.write_string(1, &tool.name);
            if let Some(desc) = &tool.description {
                tw.write_string(2, desc);
            }
            let params_obj = match &tool.parameters {
                Value::Object(map) => map.clone(),
                _ => Map::new(),
            };
            tw.write_message(3, &proto::encode_struct(&params_obj));
            w.write_message(2, &tw.into_bytes());
        }
    }

    // field 4: model_config (InferenceModelConfig: 1 max_tokens, 2 temperature, 3 top_p, 4 stop_sequences)
    let mut cfg = ProtoWriter::new();
    if let Some(max_tokens) = request.generation.max_tokens {
        cfg.write_i32(1, max_tokens as i32);
    }
    if let Some(temp) = request.generation.temperature {
        cfg.write_f32(2, temp as f32);
    }
    if let Some(top_p) = request.generation.top_p {
        cfg.write_f32(3, top_p as f32);
    }
    if let Some(stops) = &request.generation.stop {
        for stop in stops {
            cfg.write_string(4, stop);
        }
    }
    let cfg_bytes = cfg.into_bytes();
    if !cfg_bytes.is_empty() {
        w.write_message(4, &cfg_bytes);
    }

    // Run-scoped fields 5 (model_id), 6 (invocation_id), 7 (requested_model), and
    // 8 (conversation_id) must NOT be set here: api2.cursor.sh rejects them on
    // `invoke_model.request` with `invalid_argument` because they are fixed by
    // `run_request` for the whole attempt (verified against live Grok Build 2.0.13).

    Ok(w.into_bytes())
}

fn encode_text_message(role: i32, text: &str) -> Vec<u8> {
    let mut w = ProtoWriter::new();
    w.write_enum(1, role);
    w.write_string(2, text);
    w.into_bytes()
}

fn encode_item_message(item: &AiItem) -> Result<Vec<u8>, PluginError> {
    let role = match item.role {
        Role::System | Role::Developer => ROLE_SYSTEM,
        Role::User => ROLE_USER,
        Role::Assistant => ROLE_ASSISTANT,
        Role::Tool => ROLE_TOOL,
    };

    if matches!(item.role, Role::System | Role::Developer) {
        return Ok(encode_text_message(
            role,
            &collect_plain_text(&item.content),
        ));
    }

    if item.role == Role::Tool {
        let call_id = item
            .tool_call_id
            .as_ref()
            .map(ToolCallId::as_str)
            .unwrap_or("");
        let mut tool_content = ProtoWriter::new();
        match &item.content {
            MessageContent::Blocks(blocks)
                if blocks
                    .iter()
                    .any(|b| matches!(b, ContentBlock::ToolResult { .. })) =>
            {
                for block in blocks {
                    if let ContentBlock::ToolResult {
                        tool_use_id,
                        content,
                        is_error,
                        ..
                    } = block
                    {
                        let part = encode_tool_result_part(
                            tool_use_id.as_str(),
                            "",
                            content,
                            is_error.unwrap_or(false),
                        );
                        tool_content.write_message(1, &part);
                    }
                }
            }
            other => {
                let text = collect_plain_text(other);
                let part = encode_tool_result_part(call_id, "", &Value::String(text), false);
                tool_content.write_message(1, &part);
            }
        }
        let mut w = ProtoWriter::new();
        w.write_enum(1, role);
        w.write_message(6, &tool_content.into_bytes());
        return Ok(w.into_bytes());
    }

    let has_tool_calls = item
        .tool_calls
        .as_ref()
        .is_some_and(|calls| !calls.is_empty());
    if let MessageContent::Text(text) = &item.content
        && !has_tool_calls
    {
        return Ok(encode_text_message(role, text));
    }

    let mut content_parts = ProtoWriter::new();
    let mut has_content_parts = false;
    let mut tool_calls_encoded: Vec<Vec<u8>> = Vec::new();
    let mut tool_results_encoded: Vec<Vec<u8>> = Vec::new();
    let mut reasoning_encoded: Vec<Vec<u8>> = Vec::new();

    match &item.content {
        MessageContent::Text(text) => {
            if !text.is_empty() {
                content_parts.write_message(1, &encode_text_part(text));
                has_content_parts = true;
            }
        }
        MessageContent::Blocks(blocks) => {
            for block in blocks {
                match block {
                    ContentBlock::Text { text, .. } => {
                        content_parts.write_message(1, &encode_text_part(text));
                        has_content_parts = true;
                    }
                    ContentBlock::Image { source, .. } => {
                        if let Some(img_part) = encode_image_part(source) {
                            content_parts.write_message(1, &img_part);
                            has_content_parts = true;
                        }
                    }
                    ContentBlock::Thinking {
                        thinking,
                        signature,
                    } => {
                        reasoning_encoded.push(encode_reasoning_part(
                            thinking,
                            signature.as_deref(),
                            None,
                        ));
                    }
                    ContentBlock::RedactedThinking { data } => {
                        reasoning_encoded.push(encode_reasoning_part("", None, Some(data)));
                    }
                    ContentBlock::Reasoning {
                        summary, content, ..
                    } => {
                        let text = if !content.is_empty() {
                            content.join("\n")
                        } else {
                            summary.join("\n")
                        };
                        if !text.is_empty() {
                            reasoning_encoded.push(encode_reasoning_part(&text, None, None));
                        }
                    }
                    ContentBlock::ToolUse {
                        id, name, input, ..
                    } => {
                        tool_calls_encoded.push(encode_tool_call(id.as_str(), name, input));
                    }
                    ContentBlock::ToolResult {
                        tool_use_id,
                        content,
                        is_error,
                        ..
                    } => {
                        tool_results_encoded.push(encode_tool_result_part(
                            tool_use_id.as_str(),
                            "",
                            content,
                            is_error.unwrap_or(false),
                        ));
                    }
                    _ => {}
                }
            }
        }
    }
    if let Some(calls) = &item.tool_calls {
        for call in calls {
            let args: Value =
                serde_json::from_str(&call.arguments).unwrap_or_else(|_| Value::Object(Map::new()));
            tool_calls_encoded.push(encode_tool_call(call.id.as_str(), &call.name, &args));
        }
    }

    let mut w = ProtoWriter::new();
    w.write_enum(1, role);
    if !tool_results_encoded.is_empty() && !has_content_parts {
        let mut tc = ProtoWriter::new();
        for tr in &tool_results_encoded {
            tc.write_message(1, tr);
        }
        w.write_message(6, &tc.into_bytes());
    } else if has_content_parts {
        w.write_message(3, &content_parts.into_bytes());
    }
    for call in &tool_calls_encoded {
        w.write_message(4, call);
    }
    for reasoning in &reasoning_encoded {
        w.write_message(7, reasoning);
    }
    Ok(w.into_bytes())
}

fn encode_text_part(text: &str) -> Vec<u8> {
    let mut inner = ProtoWriter::new();
    inner.write_string(1, text);
    let mut part = ProtoWriter::new();
    part.write_message(1, &inner.into_bytes());
    part.into_bytes()
}

fn encode_image_part(source: &MediaSource) -> Option<Vec<u8>> {
    let mut inner = ProtoWriter::new();
    match source {
        MediaSource::Base64 { media_type, data } => {
            inner.write_string(1, &format!("data:{media_type};base64,{data}"));
            inner.write_string(2, media_type);
        }
        MediaSource::Url(url) => {
            inner.write_string(1, url);
        }
        MediaSource::FileId { .. } => return None,
    }
    let mut part = ProtoWriter::new();
    part.write_message(2, &inner.into_bytes());
    part.into_bytes().into()
}

fn encode_tool_call(id: &str, name: &str, args: &Value) -> Vec<u8> {
    let mut inner = ProtoWriter::new();
    inner.write_string(1, id);
    inner.write_string(2, name);
    let obj = match args {
        Value::Object(map) => map.clone(),
        other => {
            let mut m = Map::new();
            m.insert("input".into(), other.clone());
            m
        }
    };
    inner.write_message(3, &proto::encode_struct(&obj));
    inner.into_bytes()
}

fn encode_tool_result_part(id: &str, name: &str, result: &Value, is_error: bool) -> Vec<u8> {
    let mut inner = ProtoWriter::new();
    inner.write_string(1, id);
    inner.write_string(2, name);
    inner.write_message(3, &proto::encode_proto_value(result));
    inner.write_bool(4, is_error);
    inner.into_bytes()
}

fn encode_reasoning_part(text: &str, signature: Option<&str>, redacted: Option<&str>) -> Vec<u8> {
    let mut inner = ProtoWriter::new();
    inner.write_bool(1, redacted.is_some());
    inner.write_string(2, text);
    if let Some(sig) = signature {
        inner.write_string(3, sig);
    }
    if let Some(red) = redacted {
        inner.write_string(4, red);
    }
    inner.into_bytes()
}

fn collect_plain_text(content: &MessageContent) -> String {
    match content {
        MessageContent::Text(t) => t.as_str().to_owned(),
        MessageContent::Blocks(blocks) => {
            let mut out = String::new();
            for block in blocks {
                if let ContentBlock::Text { text, .. } = block {
                    if !out.is_empty() {
                        out.push('\n');
                    }
                    out.push_str(text);
                }
            }
            out
        }
    }
}

// ── Streaming decoder ─────────────────────────────────────────────────────────

struct ActiveTool {
    index: usize,
    id: String,
    name: String,
    arguments: String,
    completed: bool,
}

pub(crate) struct RunInferenceStream {
    response_id: String,
    model: String,
    started: bool,
    tools: Vec<ActiveTool>,
    tool_by_id: HashMap<String, usize>,
    finished: bool,
}

impl RunInferenceStream {
    pub(crate) fn new(invocation_id: &str, model: &str) -> Self {
        Self {
            response_id: format!("resp_{invocation_id}"),
            model: model.to_owned(),
            started: false,
            tools: Vec::new(),
            tool_by_id: HashMap::new(),
            finished: false,
        }
    }

    pub(crate) fn set_resolved_model(&mut self, model: String) {
        if !model.is_empty() {
            self.model = model;
        }
    }

    pub(crate) fn is_finished(&self) -> bool {
        self.finished
    }

    fn ensure_started(
        &mut self,
        emit: &mut impl FnMut(AiStreamDelta) -> Result<(), PluginError>,
    ) -> Result<(), PluginError> {
        if !self.started {
            self.started = true;
            emit(AiStreamDelta::MessageStart {
                id: self.response_id.clone(),
                model: self.model.clone(),
            })?;
        }
        Ok(())
    }

    pub(crate) fn handle_response(
        &mut self,
        resp: InferenceStreamResponse,
        emit: &mut impl FnMut(AiStreamDelta) -> Result<(), PluginError>,
    ) -> Result<(), PluginError> {
        if let Some(id) = resp.response_id {
            self.response_id = id;
        }
        if let Some(model) = resp.response_model {
            self.model = model;
        }
        if let Some(err) = resp.error {
            self.finished = true;
            let kind = classify_error_code(&err.code);
            let msg = if err.message.is_empty() {
                err.code
            } else {
                err.message
            };
            emit(AiStreamDelta::StreamError {
                error: AiError::new(kind, msg),
            })?;
            return Ok(());
        }
        if let Some(text) = resp.text_delta
            && !text.is_empty()
        {
            self.ensure_started(emit)?;
            emit(AiStreamDelta::TextDelta(text))?;
        }
        if let Some(thinking) = resp.thinking {
            self.ensure_started(emit)?;
            if !thinking.text.is_empty() {
                emit(AiStreamDelta::ThinkingDelta(thinking.text))?;
            }
            if let Some(sig) = thinking.signature {
                emit(AiStreamDelta::ThinkingSignature(sig))?;
            }
            if let Some(redacted) = thinking.redacted_thinking {
                emit(AiStreamDelta::ItemDone {
                    index: 0,
                    item: AiItem {
                        role: Role::Assistant,
                        content: MessageContent::Blocks(vec![ContentBlock::RedactedThinking {
                            data: redacted,
                        }]),
                        tool_calls: None,
                        tool_call_id: None,
                        meta: None,
                    },
                })?;
            }
        }
        if let Some(tc) = resp.tool_call {
            self.ensure_started(emit)?;
            let idx = if let Some(&existing) = self.tool_by_id.get(&tc.tool_call_id) {
                existing
            } else {
                let id = if tc.tool_call_id.is_empty() {
                    format!("call_{}", self.tools.len())
                } else {
                    tc.tool_call_id.clone()
                };
                let index = self.tools.len();
                self.tools.push(ActiveTool {
                    index,
                    id: id.clone(),
                    name: tc.tool_name.clone(),
                    arguments: String::new(),
                    completed: false,
                });
                self.tool_by_id.insert(id.clone(), index);
                emit(AiStreamDelta::ToolCallStart {
                    index,
                    id,
                    name: tc.tool_name.clone(),
                })?;
                index
            };
            if let Some(delta) = tc.args_delta
                && !delta.is_empty()
            {
                self.tools[idx].arguments.push_str(&delta);
                emit(AiStreamDelta::ToolCallDelta {
                    index: idx,
                    arguments: delta,
                })?;
            }
            if tc.is_complete && !self.tools[idx].completed {
                self.tools[idx].completed = true;
                let tool = &self.tools[idx];
                emit(AiStreamDelta::ToolCallComplete {
                    index: tool.index,
                    tool_call: ToolCall {
                        id: ToolCallId::from(tool.id.clone()),
                        name: tool.name.clone(),
                        arguments: if tool.arguments.is_empty() {
                            "{}".into()
                        } else {
                            tool.arguments.clone()
                        },
                    },
                })?;
            }
        }
        if let Some(u) = resp.usage {
            self.ensure_started(emit)?;
            let total = u.input_tokens.saturating_add(u.output_tokens);
            emit(AiStreamDelta::Usage(Usage {
                prompt_tokens: u.input_tokens,
                completion_tokens: u.output_tokens,
                total_tokens: total,
                required_components_known: true,
                cache_read_tokens: u.cache_read_tokens,
                reasoning_tokens: u.reasoning_tokens,
                cache_creation_tokens: u.cache_write_tokens,
                server_tool_use: None,
            }))?;
        }
        Ok(())
    }

    pub(crate) fn handle_end(
        &mut self,
        error: Option<proto::RunInferenceError>,
        emit: &mut impl FnMut(AiStreamDelta) -> Result<(), PluginError>,
    ) -> Result<(), PluginError> {
        if let Some(err) = error
            && (!err.message.is_empty() || !err.code.is_empty())
        {
            self.finished = true;
            let kind = classify_error_code(&err.code);
            let msg = if err.message.is_empty() {
                err.code
            } else {
                err.message
            };
            emit(AiStreamDelta::StreamError {
                error: AiError::new(kind, msg),
            })?;
            return Ok(());
        }
        self.emit_completion(emit)
    }

    pub(crate) fn finish(
        &mut self,
        emit: &mut impl FnMut(AiStreamDelta) -> Result<(), PluginError>,
    ) -> Result<(), PluginError> {
        if self.finished {
            return Ok(());
        }
        if !self.started {
            return Err(common::plugin_error(
                ErrorKind::InvalidResponse,
                "Cursor RunInference stream ended without any model output",
            ));
        }
        self.emit_completion(emit)
    }

    fn emit_completion(
        &mut self,
        emit: &mut impl FnMut(AiStreamDelta) -> Result<(), PluginError>,
    ) -> Result<(), PluginError> {
        self.ensure_started(emit)?;
        for tool in &mut self.tools {
            if !tool.completed {
                tool.completed = true;
                emit(AiStreamDelta::ToolCallComplete {
                    index: tool.index,
                    tool_call: ToolCall {
                        id: ToolCallId::from(tool.id.clone()),
                        name: tool.name.clone(),
                        arguments: if tool.arguments.is_empty() {
                            "{}".into()
                        } else {
                            tool.arguments.clone()
                        },
                    },
                })?;
            }
        }
        let reason = if self.tools.is_empty() {
            "stop".into()
        } else {
            "tool_calls".into()
        };
        emit(AiStreamDelta::Done {
            stop_reason: reason,
        })?;
        self.finished = true;
        Ok(())
    }
}

fn classify_error_code(code: &str) -> AiErrorKind {
    match code.to_ascii_lowercase().as_str() {
        "unauthenticated" | "permission_denied" => AiErrorKind::AuthorizationError,
        "resource_exhausted" | "rate_limited" => AiErrorKind::RateLimitError,
        "invalid_argument" | "failed_precondition" => AiErrorKind::InvalidRequest,
        "unavailable" => AiErrorKind::ServiceUnavailable,
        "internal" => AiErrorKind::ServerError,
        _ => AiErrorKind::StreamMidError,
    }
}

fn check_end_stream_error(payload: &[u8]) -> Result<(), PluginError> {
    if payload.is_empty() {
        return Ok(());
    }
    let Ok(val) = serde_json::from_slice::<Value>(payload) else {
        return Ok(());
    };
    if let Some(err) = val.get("error").filter(|v| !v.is_null()) {
        let code = err.get("code").and_then(Value::as_str).unwrap_or("unknown");
        let message = err.get("message").and_then(Value::as_str).unwrap_or(code);
        let kind = match code {
            "unauthenticated" | "permission_denied" => ErrorKind::Auth,
            "resource_exhausted" => ErrorKind::upstream(Some(AiErrorKind::RateLimitError), None),
            "invalid_argument" | "failed_precondition" => ErrorKind::Invalid,
            _ => ErrorKind::upstream(Some(classify_error_code(code)), None),
        };
        return Err(PluginError {
            kind,
            message: format!("Cursor ConnectRPC error ({code}): {message}"),
            upstream_status: None,
        });
    }
    Ok(())
}

fn http_status_error(endpoint: &str, status: u16, body: &[u8]) -> PluginError {
    let text = String::from_utf8_lossy(body);
    let parsed_json = serde_json::from_slice::<Value>(body).ok();
    let connect_code = parsed_json
        .as_ref()
        .and_then(|v| v.get("code").or_else(|| v.get("error")?.get("code")))
        .and_then(Value::as_str);
    let kind = match connect_code {
        Some("unauthenticated" | "permission_denied") => ErrorKind::Auth,
        Some("resource_exhausted") => ErrorKind::upstream(Some(AiErrorKind::RateLimitError), None),
        Some("invalid_argument" | "failed_precondition" | "out_of_range") => {
            ErrorKind::upstream(Some(AiErrorKind::InvalidRequest), None)
        }
        Some(code) => ErrorKind::upstream(Some(classify_error_code(code)), None),
        None => match status {
            400 => ErrorKind::upstream(Some(AiErrorKind::InvalidRequest), None),
            401 | 403 => ErrorKind::Auth,
            429 => ErrorKind::upstream(Some(AiErrorKind::RateLimitError), None),
            _ => ErrorKind::upstream(None, None),
        },
    };
    let message = if parsed_json.is_some() {
        text.trim().to_owned()
    } else {
        format!("Cursor {endpoint} failed with status {status}: {text}")
    };
    PluginError {
        kind,
        message,
        upstream_status: Some(status),
    }
}
