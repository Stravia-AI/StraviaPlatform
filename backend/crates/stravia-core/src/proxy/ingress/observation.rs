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
    let Some(map) = body.as_object() else {
        return;
    };
    let mut paths = Vec::new();
    for key in map.keys() {
        if !known_top_level_key(endpoint, key) {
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

fn known_top_level_key(endpoint: ProtocolId, key: &str) -> bool {
    use stravia_protocol_codec::codec::{anthropic, google, open_responses, openai};
    use stravia_runtime_contract::protocol::ids::Protocol;

    let known = match endpoint.protocol {
        Protocol::OpenAICompatible => openai::compatible::decoder::KNOWN_TOP_LEVEL_KEYS,
        Protocol::AnthropicMessages => anthropic::messages::decoder::KNOWN_TOP_LEVEL_KEYS,
        // 图像路由与文本解码共用入口；仅图像请求解析器还接受此别名。
        Protocol::GoogleGemini if key == "generation_config" => return true,
        Protocol::GoogleGemini => google::gemini::decoder::KNOWN_TOP_LEVEL_KEYS,
        Protocol::OpenResponses => open_responses::decoder::KNOWN_TOP_LEVEL_KEYS,
        _ => return false,
    };
    known.contains(&key)
}

#[test]
fn gemini_ingress_recognizes_image_config_alias_but_not_unread_snake_case_keys() {
    use stravia_runtime_contract::protocol::ids::GOOGLE_GEMINI_GENERATE_CONTENT_V1BETA as GEMINI;

    assert!(known_top_level_key(GEMINI, "generationConfig"));
    assert!(known_top_level_key(GEMINI, "generation_config"));
    assert!(!known_top_level_key(GEMINI, "system_instruction"));
    assert!(!known_top_level_key(GEMINI, "tool_config"));
}

pub(crate) fn take_rejection_observer(response: &mut Response) -> Option<IngressObserver> {
    let pending = response
        .extensions_mut()
        .remove::<Arc<Mutex<Option<IngressObserver>>>>()?;

    pending.lock().take()
}
