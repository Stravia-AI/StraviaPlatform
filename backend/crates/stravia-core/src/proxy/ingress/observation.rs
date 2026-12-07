use axum::body::Body;
use axum::response::Response;
use futures::StreamExt;
use parking_lot::Mutex;
use serde_json::Value;
use std::sync::Arc;

use crate::Gateway;
use crate::interaction_observation::{IngressObserver, IngressStart, RejectedOutcome, RunEvent};
use crate::proxy::context::RequestContext;
use stravia_runtime_contract::protocol::ids::ProtocolId;

pub(super) fn begin(
    gateway: &Gateway,
    context: &RequestContext,
    method: &str,
    path: &str,
    protocol: ProtocolId,
) -> IngressObserver {
    context
        .extensions
        .take::<IngressObserver>()
        .unwrap_or_else(|| {
            gateway.observation.observe_ingress(IngressStart {
                id: context.request_id.clone(),
                method: method.to_owned(),
                path: path.to_owned(),
                protocol: protocol.to_string(),
            })
        })
}

pub(crate) fn reject(
    mut observer: IngressObserver,
    stage: &str,
    code: &str,
    mut response: Response,
) -> Response {
    let status_code = response.status().as_u16();
    observer.reject_pending(RejectedOutcome {
        stage: stage.to_owned(),
        code: code.to_owned(),
        status_code,
        failure: response
            .extensions()
            .get::<crate::interaction_observation::FailureDiagnostic>()
            .cloned(),
    });
    if observer.is_websocket() {
        response
            .extensions_mut()
            .insert(Arc::new(Mutex::new(Some(observer))));
        return response;
    }
    observer.record_debug(|| RunEvent::Wire {
        direction: "platform_to_client".into(),
        transport: "http".into(),
        protocol: "error".into(),
        message_type: "response_head".into(),
        model_turn_id: None,
        attempt_id: None,
        status_code: Some(status_code),
        url: None,
        headers: crate::interaction_observation::wire_headers_pairs(response.headers()),
        payload: Value::Null.into(),
    });
    let (parts, body) = response.into_parts();
    // 观察实际发送的错误体；保留 observer 到响应体结束，确保关闭不会越过消息。
    let stream = body.into_data_stream().map(move |result| {
        match &result {
            Ok(bytes) => observer.record_debug(|| RunEvent::Wire {
                direction: "platform_to_client".into(),
                transport: "http".into(),
                protocol: "error".into(),
                message_type: "body_chunk".into(),
                model_turn_id: None,
                attempt_id: None,
                status_code: Some(status_code),
                url: None,
                headers: crate::flight_recorder::WireHeaders::Empty,
                payload: crate::interaction_observation::WirePayload::Bytes(bytes.clone()),
            }),
            Err(_) => observer.record(RunEvent::ObservationGap {
                reason: "rejection_delivery_failed".into(),
            }),
        }
        result
    });
    Response::from_parts(parts, Body::from_stream(stream))
}

/// 检查入站 JSON 顶层未知/扩展字段路径（只记录 JSON Pointer 键名，不复制任何值），供白盒 `IngressParse` 检查点使用。
pub(crate) fn record_unknown_fields(
    observer: &mut IngressObserver,
    endpoint: stravia_runtime_contract::protocol::ids::ProtocolEndpoint,
    body: &Value,
) {
    use stravia_runtime_contract::protocol::ids::Protocol;

    let Some(map) = body.as_object() else {
        return;
    };
    let known: &[&str] = match endpoint.protocol {
        Protocol::OpenAICompatible => &[
            "model",
            "messages",
            "stream",
            "stream_options",
            "temperature",
            "top_p",
            "max_tokens",
            "max_completion_tokens",
            "stop",
            "presence_penalty",
            "frequency_penalty",
            "logit_bias",
            "logprobs",
            "top_logprobs",
            "n",
            "seed",
            "tools",
            "tool_choice",
            "parallel_tool_calls",
            "response_format",
            "reasoning_effort",
            "reasoning",
            "user",
            "metadata",
            "store",
            "service_tier",
            "modalities",
            "audio",
            "prediction",
            "web_search_options",
            "verbosity",
            "prompt_cache_key",
            "prompt_cache_retention",
        ],
        Protocol::AnthropicMessages => &[
            "model",
            "messages",
            "system",
            "max_tokens",
            "stream",
            "temperature",
            "top_p",
            "top_k",
            "stop_sequences",
            "tools",
            "tool_choice",
            "thinking",
            "metadata",
            "service_tier",
            "output_config",
            "context_management",
            "container",
            "mcp_servers",
        ],
        Protocol::GoogleGemini => &[
            "contents",
            "systemInstruction",
            "system_instruction",
            "generationConfig",
            "generation_config",
            "safetySettings",
            "safety_settings",
            "tools",
            "toolConfig",
            "tool_config",
            "cachedContent",
            "cached_content",
            "labels",
        ],
        _ => &[
            // Open Responses
            "model",
            "input",
            "instructions",
            "previous_response_id",
            "conversation",
            "stream",
            "stream_options",
            "temperature",
            "top_p",
            "top_logprobs",
            "max_output_tokens",
            "max_tool_calls",
            "tools",
            "tool_choice",
            "parallel_tool_calls",
            "reasoning",
            "text",
            "truncation",
            "store",
            "background",
            "metadata",
            "include",
            "user",
            "service_tier",
            "prompt_cache_key",
            "prompt_cache_retention",
            "safety_identifier",
            "context_management",
            "client_metadata",
            "generate",
            "prompt",
        ],
    };
    let mut paths = Vec::new();
    for key in map.keys() {
        if !known.contains(&key.as_str()) {
            let escaped = key.replace('~', "~0").replace('/', "~1");
            paths.push(format!("/{escaped}"));
            if paths.len() >= 32 {
                break;
            }
        }
    }
    if !paths.is_empty() {
        observer.set_unknown_field_paths(paths);
    }
}

pub(crate) fn take_rejection_observer(response: &mut Response) -> Option<IngressObserver> {
    let pending = response
        .extensions_mut()
        .remove::<Arc<Mutex<Option<IngressObserver>>>>()?;

    pending.lock().take()
}
