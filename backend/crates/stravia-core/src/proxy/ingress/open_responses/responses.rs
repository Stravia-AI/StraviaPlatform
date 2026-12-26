//! Thin ingress shell: POST /v1/responses

use axum::Json;
use axum::body::to_bytes;
use axum::extract::{State, rejection::JsonRejection};
use axum::http::{HeaderMap, StatusCode, header};
use axum::response::{IntoResponse, Response};
use serde_json::Value;

use crate::Gateway;
use crate::proxy::context::RequestContext;
use crate::proxy::dispatcher::dispatch_pipeline;
use crate::proxy::ingress::observation;
use crate::proxy::security::{ClientCredential, Security};
use stravia_protocol_codec::transform::ProtocolTransform;
use stravia_runtime_contract::protocol::ids::OPEN_RESPONSES_2026_04_24;
use stravia_runtime_contract::protocol::ir::RawEnvelope;

/// 只决定原始 Wire 能否进入诊断队列。是否允许回放由解码后的 IR 统一裁决。
pub(super) fn observed_input(
    body: Option<&Value>,
    raw: bytes::Bytes,
) -> crate::interaction_observation::WirePayload {
    let Some(body) = body else {
        return serde_json::json!({"original_wire_bytes":false,"content_capture":"omitted","reason":"invalid_json"}).into();
    };
    if body
        .get("input")
        .and_then(Value::as_array)
        .is_some_and(|items| {
            items.iter().any(|item| {
                item["type"] == "agent_message"
                    && item
                        .get("content")
                        .and_then(Value::as_array)
                        .is_some_and(|parts| {
                            parts.iter().any(|part| part["type"] == "encrypted_content")
                        })
            })
        })
    {
        return serde_json::json!({"original_wire_bytes":false,"content_capture":"omitted","reason":"sealed_agent_message_unsupported"}).into();
    }
    crate::interaction_observation::WirePayload::Bytes(raw)
}

pub async fn handler(
    State(gw): State<Gateway>,
    mut ctx: axum::extract::Extension<RequestContext>,
    headers: HeaderMap,
    body: Result<Json<Value>, JsonRejection>,
) -> Response {
    ctx.ingress_protocol = OPEN_RESPONSES_2026_04_24;
    let mut observer = observation::begin(
        &gw,
        &ctx,
        "POST",
        "/v1/responses",
        OPEN_RESPONSES_2026_04_24,
    );
    let raw = ctx
        .extensions
        .take::<crate::proxy::server::ResponsesCapture>();
    if raw.is_some() || body.is_err() {
        observer.record_debug(|| crate::interaction_observation::RunEvent::Wire {
            direction: "client_to_platform".into(),
            transport: "http".into(),
            protocol: OPEN_RESPONSES_2026_04_24.to_string(),
            message_type: "body_chunk".into(),
            model_turn_id: None,
            attempt_id: None,
            status_code: None,
            url: None,
            headers: crate::flight_recorder::WireHeaders::Empty,
            payload: observed_input(
                body.as_ref().ok().map(|json| &json.0),
                raw.map(|capture| capture.0).unwrap_or_default(),
            ),
        });
    }
    let body = match body {
        Ok(Json(body)) => body,
        Err(rejection) => {
            return observation::reject(
                observer,
                "decode",
                "invalid_json",
                json_rejection(rejection),
            );
        }
    };
    observation::record_unknown_fields(&mut observer, OPEN_RESPONSES_2026_04_24, &body);
    if !has_unambiguous_bearer(&headers) {
        return observation::reject(
            observer,
            "authentication",
            "unauthorized",
            authentication_error(),
        );
    }
    if body.get("background").and_then(Value::as_bool) == Some(true) {
        return observation::reject(
            observer,
            "protocol",
            "unsupported_feature",
            protocol_error(
                StatusCode::BAD_REQUEST,
                "unsupported_feature",
                Some("background"),
                "Background responses are not supported.",
            ),
        );
    }
    let flat_headers: std::collections::HashMap<String, String> = headers
        .iter()
        .filter_map(|(k, v)| {
            v.to_str()
                .ok()
                .map(|vs| (k.as_str().to_lowercase(), vs.to_string()))
        })
        .collect();
    let envelope = RawEnvelope::new(None, flat_headers, "POST", "/v1/responses");
    let pair = ProtocolTransform::global()
        .bind(OPEN_RESPONSES_2026_04_24, OPEN_RESPONSES_2026_04_24)
        .expect("registered ingress adapter");
    let request = match pair.decode_request(body) {
        Ok(request) => request,
        Err(error) => {
            return observation::reject(
                observer,
                "decode",
                "invalid_request",
                decode_error_response(&error),
            );
        }
    };
    if let Err((param, message)) =
        classify_standalone_compaction(&mut ctx, &request, OPEN_RESPONSES_2026_04_24)
    {
        return observation::reject(
            observer,
            "protocol",
            "invalid_request",
            protocol_error(
                StatusCode::BAD_REQUEST,
                "invalid_request",
                Some(param),
                message,
            ),
        );
    }
    let response = dispatch_pipeline(
        gw,
        observer,
        headers,
        envelope,
        request,
        OPEN_RESPONSES_2026_04_24,
        ctx.0,
    )
    .await;
    normalize_error_response(response).await
}

pub(crate) fn classify_standalone_compaction(
    ctx: &mut axum::extract::Extension<RequestContext>,
    request: &stravia_runtime_contract::protocol::ir::AiRequest,
    ingress: stravia_runtime_contract::protocol::ids::ProtocolId,
) -> Result<(), (&'static str, String)> {
    if !stravia_protocol_codec::codec::compaction::standalone_compaction_requested(request) {
        return Ok(());
    }
    if ingress == OPEN_RESPONSES_2026_04_24 && !request.stream.enabled {
        return Err((
            "stream",
            "Standalone compaction requires stream: true.".into(),
        ));
    }
    let triggers = request
        .items
        .iter()
        .filter(|item| item.is_compaction_trigger())
        .count();
    if triggers != 1
        || !request
            .items
            .last()
            .is_some_and(stravia_runtime_contract::protocol::ir::AiItem::is_compaction_trigger)
    {
        return Err((
            "input",
            "Standalone compaction requires exactly one trailing compaction_trigger.".into(),
        ));
    }
    ctx.extensions
        .insert(crate::model_turn::ModelTurnPurpose::Compact);
    Ok(())
}

pub(super) fn has_unambiguous_bearer(headers: &HeaderMap) -> bool {
    let mut values = headers.get_all(axum::http::header::AUTHORIZATION).iter();
    let Some(value) = values.next() else {
        return false;
    };
    if values.next().is_some() {
        return false;
    }
    let Ok(value) = value.to_str() else {
        return false;
    };
    let mut parts = value.splitn(2, char::is_whitespace);
    let scheme = parts.next().unwrap_or_default();
    let token = parts.next().unwrap_or_default().trim();
    if !scheme.eq_ignore_ascii_case("bearer") || token.is_empty() {
        return false;
    }
    // 部分客户端（如 WorkBuddy / CodeBuddy）会同时携带 Authorization: Bearer 与
    // X-API-Key；仅当附加凭据头的值全部与 Bearer token 完全一致时才视为无歧义。
    for header_name in ["x-api-key", "x-goog-api-key"] {
        for alt in headers.get_all(header_name) {
            let Ok(alt) = alt.to_str() else {
                return false;
            };
            if alt.trim() != token {
                return false;
            }
        }
    }
    true
}

pub(super) async fn authenticate(
    gateway: &Gateway,
    headers: &HeaderMap,
) -> Result<(), Box<Response>> {
    if !has_unambiguous_bearer(headers) {
        return Err(Box::new(authentication_error()));
    }
    let credential = ClientCredential::from_inference_headers(headers);
    match Security::new(gateway.storage.auth())
        .required_principal(&credential)
        .await
    {
        Ok(_) => Ok(()),
        Err(error) => Err(Box::new(normalize_error_response(error.render(None)).await)),
    }
}

pub(super) fn authentication_error() -> Response {
    (
        StatusCode::UNAUTHORIZED,
        Json(serde_json::json!({
            "error": {
                "type": "authentication_error",
                "code": "invalid_authentication",
                "param": "authorization",
                "message": "Authorization must contain exactly one non-empty Bearer token.",
            }
        })),
    )
        .into_response()
}

fn json_rejection(rejection: JsonRejection) -> Response {
    if rejection.status() == StatusCode::UNSUPPORTED_MEDIA_TYPE {
        return protocol_error(
            StatusCode::UNSUPPORTED_MEDIA_TYPE,
            "unsupported_media_type",
            Some("content_type"),
            "Content-Type must be application/json.",
        );
    }
    if rejection.status() == StatusCode::PAYLOAD_TOO_LARGE {
        return protocol_error(
            StatusCode::PAYLOAD_TOO_LARGE,
            "request_too_large",
            None,
            "Request body exceeds the 140 MiB limit.",
        );
    }
    protocol_error(
        StatusCode::BAD_REQUEST,
        "invalid_request",
        None,
        "Request body must be valid JSON.",
    )
}

pub(crate) fn protocol_error(
    status: StatusCode,
    code: &'static str,
    param: Option<&'static str>,
    message: impl Into<String>,
) -> Response {
    protocol_error_with_retryable(status, code, param, message, false)
}

fn protocol_error_with_retryable(
    status: StatusCode,
    code: &'static str,
    param: Option<&'static str>,
    message: impl Into<String>,
    non_retryable: bool,
) -> Response {
    let message = message.into();
    let error_type = if matches!(
        code,
        "allowance_suspended" | "api_key_spend_limit_reached" | "user_spend_limit_reached"
    ) {
        "insufficient_quota"
    } else if matches!(code, "unsupported_feature" | "input_modality_unsupported") {
        "invalid_request"
    } else {
        code
    };
    let mut error = serde_json::Map::from_iter([
        ("code".into(), Value::String(code.into())),
        ("message".into(), Value::String(message)),
        ("param".into(), param.map(Into::into).unwrap_or(Value::Null)),
        ("type".into(), Value::String(error_type.into())),
    ]);
    if non_retryable {
        error.insert("retryable".into(), Value::Bool(false));
    }
    (status, Json(serde_json::json!({ "error": error }))).into_response()
}

pub(super) async fn normalize_error_response(response: Response) -> Response {
    let status = response.status();
    if status.is_success()
        || response
            .extensions()
            .get::<crate::instance_window::WindowError>()
            .is_some()
        || response
            .extensions()
            .get::<crate::model_turn::UpstreamErrorResponse>()
            .is_some()
    {
        return response;
    }
    let (parts, body) = response.into_parts();
    let body = to_bytes(body, 1024 * 1024).await.unwrap_or_default();
    let decoded = serde_json::from_slice::<Value>(&body).ok();
    let message = decoded
        .as_ref()
        .and_then(|body| body.pointer("/error/message"))
        .and_then(Value::as_str)
        .map(str::to_owned)
        .unwrap_or_else(|| {
            status
                .canonical_reason()
                .unwrap_or("Request failed")
                .to_owned()
        });
    let existing_code = decoded
        .as_ref()
        .and_then(|body| body.pointer("/error/code"))
        .and_then(Value::as_str)
        .and_then(|code| match code {
            "allowance_suspended" => Some("allowance_suspended"),
            "api_key_spend_limit_reached" => Some("api_key_spend_limit_reached"),
            "user_spend_limit_reached" => Some("user_spend_limit_reached"),
            "sealed_agent_message_unsupported" => Some("sealed_agent_message_unsupported"),
            "invalid_request" => Some("invalid_request"),
            "invalid_skip_injection" => Some("invalid_skip_injection"),
            "input_modality_unsupported" => Some("input_modality_unsupported"),
            "native_image_generation_unsupported" => Some("native_image_generation_unsupported"),
            "unsupported_feature" => Some("unsupported_feature"),
            "previous_response_not_found" => Some("previous_response_not_found"),
            "item_reference_not_found" => Some("item_reference_not_found"),
            "item_reference_ambiguous" => Some("item_reference_ambiguous"),
            "web_search_unavailable" => Some("web_search_unavailable"),
            "response_in_progress" => Some("response_in_progress"),
            "compaction_unsupported" => Some("compaction_unsupported"),
            "compaction_target_mismatch" => Some("compaction_target_mismatch"),
            "compaction_conflict" => Some("compaction_conflict"),
            "compaction_unavailable" => Some("compaction_unavailable"),
            "compaction_storage_failed" => Some("compaction_storage_failed"),
            "invalid_compaction_state" => Some("invalid_compaction_state"),
            "invalid_compaction_response" => Some("invalid_compaction_response"),
            other => stravia_runtime_contract::redaction::canonical_redaction_error_code(other),
        });
    let code = existing_code.unwrap_or(match status {
        StatusCode::BAD_REQUEST => "invalid_request",
        StatusCode::UNAUTHORIZED => "authentication_error",
        StatusCode::FORBIDDEN => "permission_denied",
        StatusCode::NOT_FOUND => "not_found",
        StatusCode::CONFLICT => "response_in_progress",
        StatusCode::PAYLOAD_TOO_LARGE => "request_too_large",
        StatusCode::UNSUPPORTED_MEDIA_TYPE => "unsupported_media_type",
        StatusCode::UNPROCESSABLE_ENTITY => "unsupported_feature",
        StatusCode::TOO_MANY_REQUESTS => "rate_limit_exceeded",
        StatusCode::BAD_GATEWAY => "invalid_upstream_response",
        StatusCode::SERVICE_UNAVAILABLE => "provider_unavailable",
        _ => "internal_error",
    });
    let param = existing_code.and_then(|_| {
        decoded
            .as_ref()
            .and_then(|body| body.pointer("/error/param"))
            .and_then(Value::as_str)
            .and_then(|param| match param {
                "background" => Some("background"),
                "content_type" => Some("content_type"),
                "input" => Some("input"),
                "previous_response_id" => Some("previous_response_id"),
                "stream" => Some("stream"),
                _ => None,
            })
    });
    let non_retryable = decoded
        .as_ref()
        .and_then(|body| body.pointer("/error/retryable"))
        .and_then(Value::as_bool)
        == Some(false);
    let mut normalized = protocol_error_with_retryable(status, code, param, message, non_retryable);
    for name in [
        header::RETRY_AFTER,
        header::HeaderName::from_static("x-request-id"),
    ] {
        if let Some(value) = parts.headers.get(&name) {
            normalized.headers_mut().insert(name, value.clone());
        }
    }
    normalized
}

fn decode_error_response(error: &impl std::fmt::Display) -> Response {
    let diagnostic = crate::interaction_observation::redact_text(&error.to_string());
    tracing::debug!(error = %diagnostic, "rejected incompatible Open Responses request");
    let mut response = protocol_error(
        StatusCode::BAD_REQUEST,
        "invalid_request",
        None,
        "Request body is not a compatible Responses request.",
    );
    response
        .extensions_mut()
        .insert(crate::interaction_observation::FailureDiagnostic::platform(
            "invalid_request",
            diagnostic,
            StatusCode::BAD_REQUEST.as_u16(),
        ));
    response
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn agent_message_trace_omits_sealed_input_only() {
        let raw = bytes::Bytes::from_static(b"synthetic-opaque-part");
        let body = serde_json::json!({"input":[{"type":"agent_message","content":[{"type":"encrypted_content","encrypted_content":"synthetic-opaque-part"}]}]});
        let crate::interaction_observation::WirePayload::Json(observed) =
            observed_input(Some(&body), raw.clone())
        else {
            panic!("sealed input bytes must not enter the trace")
        };
        assert_eq!(observed["reason"], "sealed_agent_message_unsupported");
        assert!(!observed.to_string().contains("synthetic-opaque-part"));
        let crate::interaction_observation::WirePayload::Json(invalid) =
            observed_input(None, raw.clone())
        else {
            panic!("malformed input must not enter the trace")
        };
        assert_eq!(
            invalid,
            serde_json::json!({"original_wire_bytes":false,"content_capture":"omitted","reason":"invalid_json"})
        );
        assert!(
            matches!(observed_input(Some(&serde_json::json!({"input":"gAAAAABsynthetic"})), raw.clone()), crate::interaction_observation::WirePayload::Bytes(bytes) if bytes == raw)
        );
    }

    #[test]
    fn decode_error_response_redacts_echoed_credentials_in_failure_diagnostic() {
        let pair = ProtocolTransform::global()
            .bind(OPEN_RESPONSES_2026_04_24, OPEN_RESPONSES_2026_04_24)
            .expect("registered ingress adapter");
        let malformed = serde_json::json!({
            "model": "gpt-5",
            "input": [{
                "type": "Bearer secret_tok_123 api_key=raw_key_456 sk-ant-api03-REALKEY1234567890"
            }]
        });
        let err = pair
            .decode_request(malformed)
            .expect_err("malformed item type must fail decoding");
        let raw_err = err.to_string();
        assert!(
            raw_err.contains("secret_tok_123")
                && raw_err.contains("raw_key_456")
                && raw_err.contains("sk-ant-api03-REALKEY1234567890"),
            "expected decoder error to echo invalid type: {raw_err}"
        );

        let response = decode_error_response(&err);
        assert_eq!(response.status(), StatusCode::BAD_REQUEST);
        let diagnostic = response
            .extensions()
            .get::<crate::interaction_observation::FailureDiagnostic>()
            .expect("failure diagnostic attached");
        let message = diagnostic.message.as_deref().expect("diagnostic message");
        for leaked in [
            "secret_tok_123",
            "raw_key_456",
            "sk-ant-api03-REALKEY1234567890",
        ] {
            assert!(!message.contains(leaked), "leaked {leaked} in: {message}");
        }
        assert!(message.contains("***"), "{message}");
    }

    #[tokio::test]
    async fn upstream_failures_are_normalized_to_dated_error_envelopes() {
        let response = crate::error::GatewayError::upstream_status(
            "provider",
            502,
            Some("malformed response".into()),
        )
        .render(None);
        let response = normalize_error_response(response).await;
        assert_eq!(response.status(), StatusCode::BAD_GATEWAY);
        let body = to_bytes(response.into_body(), 1024 * 1024)
            .await
            .expect("error body");
        let body: Value = serde_json::from_slice(&body).expect("JSON error");
        assert_eq!(body["error"]["code"], "invalid_upstream_response");
        assert_eq!(body["error"]["type"], "invalid_upstream_response");
        assert!(body["error"]["message"].as_str().is_some());
        assert!(body["error"].get("retryable").is_none());
    }

    #[tokio::test]
    async fn redaction_errors_preserve_status_code_and_non_retryable_flag() {
        let cases = [
            (StatusCode::UNPROCESSABLE_ENTITY, "redaction_invalid_text"),
            (
                StatusCode::UNPROCESSABLE_ENTITY,
                "redaction_ambiguous_tool_result",
            ),
            (StatusCode::INTERNAL_SERVER_ERROR, "redaction_engine_failed"),
            (
                StatusCode::INTERNAL_SERVER_ERROR,
                "reversible_redaction_failed",
            ),
            (
                StatusCode::SERVICE_UNAVAILABLE,
                "redaction_storage_unavailable",
            ),
        ];

        for (expected_status, expected_code) in cases {
            let raw = (
                expected_status,
                Json(serde_json::json!({
                    "error": {
                        "code": expected_code,
                        "message": format!("local {expected_code}"),
                        "retryable": false,
                    }
                })),
            )
                .into_response();
            let normalized = normalize_error_response(raw).await;
            assert_eq!(normalized.status(), expected_status, "{expected_code}");
            let body = to_bytes(normalized.into_body(), 1024 * 1024)
                .await
                .expect("normalized body");
            let body: Value = serde_json::from_slice(&body).expect("JSON error");
            assert_eq!(body["error"]["code"], expected_code);
            assert_eq!(body["error"]["type"], expected_code);
            assert_eq!(body["error"]["retryable"], false);
            assert_ne!(
                body["error"]["code"], "provider_unavailable",
                "redaction error must never be rewritten to provider_unavailable"
            );
        }
    }
}
