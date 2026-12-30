pub use stravia_protocol_contract::protocol::ids;
pub mod ir;

use ir::{AiError, AiErrorKind};

pub const STREAM_PARSE_ERROR: &str = "STRAVIA_STREAM_PARSE_ERROR";
pub(crate) const PARSE_ERROR_MARKER: &str = "__stravia_platform_parse_error";

/// Only local delivery may mark a deterministic stream decode failure.
pub fn platform_stream_parse_error() -> AiError {
    AiError::new(AiErrorKind::Unknown, "Invalid upstream response")
        .with_status(502)
        .with_raw(serde_json::json!({(PARSE_ERROR_MARKER):true,"code":STREAM_PARSE_ERROR}))
}

pub fn is_platform_stream_parse_error(error: &AiError) -> bool {
    error.kind == AiErrorKind::Unknown
        && error.status_code == Some(502)
        && error.retry_after.is_none()
        && error
            .raw
            .as_ref()
            .is_some_and(|raw| raw[PARSE_ERROR_MARKER] == true && raw["code"] == STREAM_PARSE_ERROR)
}
