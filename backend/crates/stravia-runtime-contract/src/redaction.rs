use crate::model_turn::ModelTurnError;
use crate::protocol::ir::{AiError, AiErrorKind, AiRequest, AiResponse};

pub use stravia_protocol_contract::redaction::{ProviderProof, RedactionError, RedactionTrace};

pub const REDACTION_INVALID_TEXT_CODE: &str = "redaction_invalid_text";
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
        REDACTION_INVALID_TEXT_CODE | REDACTION_AMBIGUOUS_TOOL_RESULT_CODE => {
            Some((AiErrorKind::InvalidRequest, 422))
        }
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

/// Removes the internal platform redaction marker from an untrusted upstream
/// `AiError` so upstreams cannot impersonate local redaction errors.
pub fn strip_platform_redaction_marker(error: &mut AiError) {
    if let Some(obj) = error
        .raw
        .as_mut()
        .and_then(serde_json::Value::as_object_mut)
    {
        obj.remove(PLATFORM_REDACTION_ERROR_MARKER);
    }
}

/// Extracts `(code, message)` if `error` is a gateway-originated platform
/// redaction stream error.
pub fn platform_redaction_stream_error(error: &AiError) -> Option<(&'static str, &str)> {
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
        RedactionError::InvalidText | RedactionError::AmbiguousToolResult => {
            REVERSIBLE_REDACTION_FAILED_CODE
        }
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
    let controls = crate::protocol::ir::canonical::history_request_controls_hash(request);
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
