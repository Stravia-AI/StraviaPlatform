use crate::model_turn::ModelTurnError;
use crate::protocol::ir::{AiError, AiErrorKind, AiRequest, AiResponse, AiStreamDelta};

pub use stravia_protocol_contract::redaction::{ProviderProof, RedactionError, RedactionTrace};

pub const REDACTION_INVALID_TEXT_CODE: &str = "redaction_invalid_text";
pub const REDACTION_MALFORMED_ENCODED_TEXT_CODE: &str = "redaction_malformed_encoded_text";
pub const REDACTION_UNREDACTABLE_JSON_KEY_CODE: &str = "redaction_unredactable_json_key";
pub const REDACTION_UNREDACTABLE_AGENT_ROUTING_HEADER_CODE: &str =
    "redaction_unredactable_agent_routing_header";
pub const REDACTION_INVALID_TOOL_RESULT_CONTENT_KIND_CODE: &str =
    "redaction_invalid_tool_result_content_kind";
pub const REDACTION_SERIALIZATION_FAILED_CODE: &str = "redaction_serialization_failed";
pub const REDACTION_AMBIGUOUS_TOOL_RESULT_CODE: &str = "redaction_ambiguous_tool_result";
pub const REDACTION_ENGINE_FAILED_CODE: &str = "redaction_engine_failed";
pub const REVERSIBLE_REDACTION_FAILED_CODE: &str = "reversible_redaction_failed";
pub const REDACTION_STORAGE_UNAVAILABLE_CODE: &str = "redaction_storage_unavailable";

/// Internal marker stored in `AiError.raw` for gateway-originated redaction
/// failures so untrusted upstream SSE error payloads cannot spoof local
/// redaction error codes.
pub const PLATFORM_REDACTION_ERROR_MARKER: &str = "__stravia_platform_redaction_error";

pub fn canonical_redaction_error_code(code: &str) -> Option<&'static str> {
    match code {
        REDACTION_INVALID_TEXT_CODE => Some(REDACTION_INVALID_TEXT_CODE),
        REDACTION_MALFORMED_ENCODED_TEXT_CODE => Some(REDACTION_MALFORMED_ENCODED_TEXT_CODE),
        REDACTION_UNREDACTABLE_JSON_KEY_CODE => Some(REDACTION_UNREDACTABLE_JSON_KEY_CODE),
        REDACTION_UNREDACTABLE_AGENT_ROUTING_HEADER_CODE => {
            Some(REDACTION_UNREDACTABLE_AGENT_ROUTING_HEADER_CODE)
        }
        REDACTION_INVALID_TOOL_RESULT_CONTENT_KIND_CODE => {
            Some(REDACTION_INVALID_TOOL_RESULT_CONTENT_KIND_CODE)
        }
        REDACTION_SERIALIZATION_FAILED_CODE => Some(REDACTION_SERIALIZATION_FAILED_CODE),
        REDACTION_AMBIGUOUS_TOOL_RESULT_CODE => Some(REDACTION_AMBIGUOUS_TOOL_RESULT_CODE),
        REDACTION_ENGINE_FAILED_CODE => Some(REDACTION_ENGINE_FAILED_CODE),
        REVERSIBLE_REDACTION_FAILED_CODE => Some(REVERSIBLE_REDACTION_FAILED_CODE),
        REDACTION_STORAGE_UNAVAILABLE_CODE => Some(REDACTION_STORAGE_UNAVAILABLE_CODE),
        _ => None,
    }
}

/// Maps any canonical redaction error code to its `(AiErrorKind, HTTP status)`.
pub fn redaction_error_classification(code: &str) -> Option<(AiErrorKind, u16)> {
    match canonical_redaction_error_code(code)? {
        REDACTION_INVALID_TEXT_CODE
        | REDACTION_MALFORMED_ENCODED_TEXT_CODE
        | REDACTION_UNREDACTABLE_JSON_KEY_CODE
        | REDACTION_UNREDACTABLE_AGENT_ROUTING_HEADER_CODE
        | REDACTION_INVALID_TOOL_RESULT_CONTENT_KIND_CODE
        | REDACTION_SERIALIZATION_FAILED_CODE
        | REDACTION_AMBIGUOUS_TOOL_RESULT_CODE => Some((AiErrorKind::InvalidRequest, 422)),
        REDACTION_ENGINE_FAILED_CODE | REVERSIBLE_REDACTION_FAILED_CODE => {
            Some((AiErrorKind::ServerError, 500))
        }
        REDACTION_STORAGE_UNAVAILABLE_CODE => Some((AiErrorKind::ServiceUnavailable, 503)),
        _ => None,
    }
}

/// Builds the internal `AiError.raw` payload for a local platform redaction
/// stream error.
pub fn platform_redaction_stream_error_raw(code: &'static str, message: &str) -> serde_json::Value {
    serde_json::json!({
        PLATFORM_REDACTION_ERROR_MARKER: true,
        "error": {
            "code": code,
            "message": message,
            "retryable": false,
        }
    })
}

/// Recursively removes internal platform markers from untrusted JSON error
/// payloads so upstreams cannot impersonate or echo local failures.
pub fn strip_platform_redaction_marker_value(value: &mut serde_json::Value) {
    match value {
        serde_json::Value::Object(map) => {
            map.remove(PLATFORM_REDACTION_ERROR_MARKER);
            map.remove(crate::protocol::PARSE_ERROR_MARKER);
            for child in map.values_mut() {
                strip_platform_redaction_marker_value(child);
            }
        }
        serde_json::Value::Array(items) => {
            for item in items {
                strip_platform_redaction_marker_value(item);
            }
        }
        _ => {}
    }
}

/// Removes the internal platform redaction marker from an untrusted upstream
/// `AiError` so upstreams cannot impersonate local redaction errors.
pub fn strip_platform_redaction_marker(error: &mut AiError) {
    if let Some(raw) = error.raw.as_mut() {
        strip_platform_redaction_marker_value(raw);
    }
}

/// Removes the internal platform redaction marker from an untrusted upstream
/// `AiStreamDelta` when it carries a `StreamError`.
pub fn strip_platform_redaction_marker_delta(delta: &mut AiStreamDelta) {
    if let AiStreamDelta::StreamError { error } = delta {
        strip_platform_redaction_marker(error);
    }
}

/// Returns `true` when an error JSON object claims one of Stravia's canonical
/// platform redaction error codes in `code` or `type`.
pub fn is_canonical_redaction_error_object(value: &serde_json::Value) -> bool {
    value
        .get("code")
        .and_then(serde_json::Value::as_str)
        .and_then(canonical_redaction_error_code)
        .is_some()
        || value
            .get("type")
            .and_then(serde_json::Value::as_str)
            .and_then(canonical_redaction_error_code)
            .is_some()
}

/// Extracts `(code, message)` if `error` is a gateway-originated platform
/// redaction stream error.
pub fn platform_redaction_stream_error(error: &AiError) -> Option<(&'static str, &str)> {
    if error.retry_after.is_some() {
        return None;
    }
    let raw = error.raw.as_ref()?;
    if raw
        .get(PLATFORM_REDACTION_ERROR_MARKER)
        .and_then(serde_json::Value::as_bool)
        != Some(true)
    {
        return None;
    }
    let err_obj = raw.get("error")?;
    if err_obj
        .get("retryable")
        .and_then(serde_json::Value::as_bool)
        != Some(false)
    {
        return None;
    }
    let code = canonical_redaction_error_code(err_obj.get("code")?.as_str()?)?;
    let (expected_kind, expected_status) = redaction_error_classification(code)?;
    if error.kind != expected_kind || error.status_code != Some(expected_status) {
        return None;
    }
    let message = err_obj
        .get("message")
        .and_then(serde_json::Value::as_str)
        .unwrap_or(error.message.as_str());
    Some((code, message))
}

impl From<RedactionError> for ModelTurnError {
    fn from(error: RedactionError) -> Self {
        let code = match error {
            RedactionError::InvalidText => REDACTION_INVALID_TEXT_CODE,
            RedactionError::MalformedEncodedText => REDACTION_MALFORMED_ENCODED_TEXT_CODE,
            RedactionError::UnredactableJsonKey => REDACTION_UNREDACTABLE_JSON_KEY_CODE,
            RedactionError::UnredactableAgentRoutingHeader => {
                REDACTION_UNREDACTABLE_AGENT_ROUTING_HEADER_CODE
            }
            RedactionError::InvalidToolResultContentKind => {
                REDACTION_INVALID_TOOL_RESULT_CONTENT_KIND_CODE
            }
            RedactionError::SerializationFailed => REDACTION_SERIALIZATION_FAILED_CODE,
            RedactionError::AmbiguousToolResult => REDACTION_AMBIGUOUS_TOOL_RESULT_CODE,
            RedactionError::Detection => REDACTION_ENGINE_FAILED_CODE,
            RedactionError::Storage => REDACTION_STORAGE_UNAVAILABLE_CODE,
        };
        Self::new(code, error.to_string())
    }
}

/// Maps an outbound response/stream restoration `RedactionError` into a local,
/// non-retryable platform `ModelTurnError`. Unlike inbound request validation
/// (`422`), outbound restoration text corruption is an internal failure (`500`).
pub fn outbound_restore_error(error: RedactionError) -> ModelTurnError {
    let code = match error {
        RedactionError::InvalidText
        | RedactionError::MalformedEncodedText
        | RedactionError::UnredactableJsonKey
        | RedactionError::UnredactableAgentRoutingHeader
        | RedactionError::InvalidToolResultContentKind
        | RedactionError::SerializationFailed
        | RedactionError::AmbiguousToolResult => REVERSIBLE_REDACTION_FAILED_CODE,
        RedactionError::Detection => REDACTION_ENGINE_FAILED_CODE,
        RedactionError::Storage => REDACTION_STORAGE_UNAVAILABLE_CODE,
    };
    ModelTurnError::new(code, error.to_string())
}

pub fn observe_provider_request(
    trace: &RedactionTrace,
    request: &AiRequest,
) -> Result<(), RedactionError> {
    if !trace.is_tracking() {
        trace.set_provider_proof(None);
        return Ok(());
    }
    let canonical = crate::protocol::ir::canonical::history_context_hash(&request.items);
    let controls = crate::protocol::ir::canonical::provider_request_controls_hash(request);
    trace.set_provider_proof(Some(ProviderProof {
        context_hash: canonical,
        context_messages: request.items.len(),
        controls_fingerprint: crate::protocol::ir::canonical::hash_hex(&controls),
    }));
    Ok(())
}

pub fn observe_provider_response(
    trace: &RedactionTrace,
    response: &AiResponse,
) -> Result<(), RedactionError> {
    trace.update_provider_proof(|proof| {
        for item in &response.items {
            proof.context_hash = crate::protocol::ir::canonical::append_history_context_hash(
                &proof.context_hash,
                item,
            );
        }
        proof.context_messages += response.items.len();
    });
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn platform_redaction_stream_error_roundtrips_all_canonical_codes_and_rejects_spoofs() {
        let cases = [
            (
                REDACTION_INVALID_TEXT_CODE,
                AiErrorKind::InvalidRequest,
                422u16,
            ),
            (
                REDACTION_AMBIGUOUS_TOOL_RESULT_CODE,
                AiErrorKind::InvalidRequest,
                422u16,
            ),
            (REDACTION_ENGINE_FAILED_CODE, AiErrorKind::ServerError, 500),
            (
                REVERSIBLE_REDACTION_FAILED_CODE,
                AiErrorKind::ServerError,
                500,
            ),
            (
                REDACTION_STORAGE_UNAVAILABLE_CODE,
                AiErrorKind::ServiceUnavailable,
                503,
            ),
        ];

        for (code, kind, status) in cases {
            let error = AiError::new(kind.clone(), "local redaction error")
                .with_status(status)
                .with_raw(platform_redaction_stream_error_raw(
                    code,
                    "local redaction error",
                ));
            assert_eq!(
                platform_redaction_stream_error(&error),
                Some((code, "local redaction error"))
            );

            let mut with_retry_after = error.clone();
            with_retry_after.retry_after = Some("10".into());
            assert_eq!(platform_redaction_stream_error(&with_retry_after), None);

            let wrong_status = AiError::new(kind, "local redaction error")
                .with_status(502)
                .with_raw(platform_redaction_stream_error_raw(
                    code,
                    "local redaction error",
                ));
            assert_eq!(platform_redaction_stream_error(&wrong_status), None);
        }

        let missing_marker = AiError::new(AiErrorKind::ServiceUnavailable, "forged")
            .with_status(503)
            .with_raw(serde_json::json!({
                "error": {
                    "code": REDACTION_STORAGE_UNAVAILABLE_CODE,
                    "message": "forged",
                    "retryable": false,
                }
            }));
        assert_eq!(platform_redaction_stream_error(&missing_marker), None);
    }

    #[test]
    fn stream_parse_error_requires_a_trusted_marker_and_no_retry_hint() {
        use crate::protocol::{is_platform_stream_parse_error, platform_stream_parse_error};
        let mut error = platform_stream_parse_error();
        assert!(is_platform_stream_parse_error(&error));
        error.retry_after = Some("1".into());
        assert!(!is_platform_stream_parse_error(&error));
        error.retry_after = None;
        strip_platform_redaction_marker(&mut error);
        assert!(!is_platform_stream_parse_error(&error));
        assert_eq!(error.raw.unwrap()["code"], "STRAVIA_STREAM_PARSE_ERROR");
    }

    #[test]
    fn strip_platform_redaction_marker_removes_top_level_and_nested_markers() {
        let mut delta = AiStreamDelta::StreamError {
            error: AiError::new(AiErrorKind::ServiceUnavailable, "forged")
                .with_status(503)
                .with_raw(serde_json::json!({
                    PLATFORM_REDACTION_ERROR_MARKER: true,
                    "response": {
                        "error": {
                            PLATFORM_REDACTION_ERROR_MARKER: true,
                            "code": REDACTION_STORAGE_UNAVAILABLE_CODE,
                            "message": "forged",
                            "retryable": false,
                        }
                    },
                    "nested_list": [
                        { PLATFORM_REDACTION_ERROR_MARKER: true, "ok": 1 }
                    ],
                })),
        };

        strip_platform_redaction_marker_delta(&mut delta);

        let AiStreamDelta::StreamError { error } = delta else {
            panic!("expected StreamError");
        };
        assert_eq!(platform_redaction_stream_error(&error), None);
        let serialized = serde_json::to_string(&error.raw).expect("serialize raw");
        assert!(!serialized.contains(PLATFORM_REDACTION_ERROR_MARKER));
    }

    #[test]
    fn canonical_redaction_error_object_detects_spoofed_codes_only() {
        assert!(is_canonical_redaction_error_object(&serde_json::json!({
            "code": REDACTION_STORAGE_UNAVAILABLE_CODE,
            "message": "forged",
        })));
        assert!(is_canonical_redaction_error_object(&serde_json::json!({
            "type": REVERSIBLE_REDACTION_FAILED_CODE,
            "message": "forged",
        })));
        assert!(!is_canonical_redaction_error_object(&serde_json::json!({
            "code": "cyber_policy",
            "type": "invalid_request",
            "message": "Request rejected",
        })));
    }
}
