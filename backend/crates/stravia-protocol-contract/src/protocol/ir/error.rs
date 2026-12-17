//! `AiError` / `AiErrorKind` — unified cross-protocol error IR.
//!
//! All codec parsers and the dispatcher normalize upstream errors to `AiError`.
//! The `AiErrorKind::is_retryable()` method drives retry and circuit-breaker
//! decisions in the dispatcher (PR-5).

use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::fmt;

/// Normalized error classification across all supported LLM protocols.
///
/// Use `is_retryable()` to determine whether the gateway may automatically
/// retry a request after receiving this error.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AiErrorKind {
    /// 401 — invalid API key or expired token.
    AuthenticationError,
    /// 403 — account lacks permission for the requested operation.
    AuthorizationError,
    /// 404 — model or resource not found.
    NotFoundError,
    /// 429 (rate-limit) — requests-per-minute or tokens-per-minute exceeded.
    RateLimitError,
    /// Explicit spend or usage quota exhaustion; not retryable.
    QuotaExceeded,
    /// 400 — malformed request body, unsupported parameters, or schema error.
    InvalidRequest,
    /// 500 — provider-side internal error.
    ServerError,
    /// 503 — provider temporarily unavailable.
    ServiceUnavailable,
    /// 408 / 504 — upstream timed out.
    Timeout,
    /// 200 — response was blocked by content filtering
    /// (`promptFeedback.blockReason` for Google, `content_filter` for OpenAI).
    ContentFiltered,
    /// 400 — request exceeds the model's context window.
    ContextLengthExceeded,
    /// 404 / 503 — model is temporarily unavailable; may be retried.
    ModelNotAvailable,
    /// Mid-stream SSE error detected by the stream parser.
    StreamMidError,
    /// Stream was truncated (no `[DONE]` sentinel received).
    UnexpectedEof,
    /// Any other error that could not be classified.
    Unknown,
}

impl AiErrorKind {
    /// Returns `true` if the gateway *may* automatically retry after this error.
    ///
    /// Retryable errors are transient by nature; non-retryable errors indicate
    /// a permanent failure for this particular request.
    pub fn is_retryable(&self) -> bool {
        matches!(
            self,
            Self::RateLimitError
                | Self::ServerError
                | Self::ServiceUnavailable
                | Self::Timeout
                | Self::ModelNotAvailable
                | Self::UnexpectedEof
                | Self::StreamMidError
        )
    }
}

impl fmt::Display for AiErrorKind {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let s = match self {
            Self::AuthenticationError => "authentication_error",
            Self::AuthorizationError => "authorization_error",
            Self::NotFoundError => "not_found_error",
            Self::RateLimitError => "rate_limit_error",
            Self::QuotaExceeded => "quota_exceeded",
            Self::InvalidRequest => "invalid_request",
            Self::ServerError => "server_error",
            Self::ServiceUnavailable => "service_unavailable",
            Self::Timeout => "timeout",
            Self::ContentFiltered => "content_filtered",
            Self::ContextLengthExceeded => "context_length_exceeded",
            Self::ModelNotAvailable => "model_not_available",
            Self::StreamMidError => "stream_mid_error",
            Self::UnexpectedEof => "unexpected_eof",
            Self::Unknown => "unknown",
        };
        f.write_str(s)
    }
}

/// Cross-protocol normalized AI error.
///
/// Produced by codec parsers and the dispatcher when an upstream call fails.
/// Always carries a `kind` for retry / circuit-breaker decisions.  The `raw`
/// field preserves the original vendor error body for logging and passthrough.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AiError {
    pub kind: AiErrorKind,
    pub message: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub status_code: Option<u16>,
    /// Upstream raw Retry-After control fact, separate from the `raw` error body.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub retry_after: Option<String>,
    /// Original vendor error body, preserved verbatim.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub raw: Option<Value>,
}

impl AiError {
    pub fn new(kind: AiErrorKind, message: impl Into<String>) -> Self {
        Self {
            kind,
            message: message.into(),
            status_code: None,
            retry_after: None,
            raw: None,
        }
    }

    pub fn with_status(mut self, status: u16) -> Self {
        self.status_code = Some(status);
        self
    }

    pub fn with_raw(mut self, raw: Value) -> Self {
        self.raw = Some(raw);
        self
    }

    pub fn is_retryable(&self) -> bool {
        self.kind.is_retryable()
    }

    /// 只根据上游结构化错误码判定内容策略拒绝，不匹配用户文本或诊断消息。
    pub fn is_content_filter_code(code: &str) -> bool {
        matches!(
            code,
            "cyber_policy" | "content_policy_violation" | "content_filter" | "content_filtered"
        )
    }

    /// 只有明确的参数、上下文或内容证据才能隔离共享健康计数。
    pub fn is_request_error(&self) -> bool {
        Self::is_request_error_evidence(&self.kind, self.raw.as_ref())
    }

    pub fn is_request_error_evidence(kind: &AiErrorKind, raw: Option<&Value>) -> bool {
        if matches!(
            kind,
            AiErrorKind::ContextLengthExceeded | AiErrorKind::ContentFiltered
        ) {
            return true;
        }
        if *kind != AiErrorKind::InvalidRequest {
            return false;
        }
        let Some(raw) = raw else { return false };
        let error = raw.get("error").unwrap_or(raw);
        let code = error
            .get("code")
            .and_then(Value::as_str)
            .unwrap_or_default();
        let message = error
            .get("message")
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_ascii_lowercase();
        matches!(
            code,
            "invalid_parameter"
                | "unsupported_parameter"
                | "invalid_value"
                | "invalid_argument"
                | "context_length_exceeded"
                | "invalid_encrypted_content"
        ) || Self::is_content_filter_code(code)
            || message.contains("unsupported parameter")
            || message.contains("invalid parameter")
            || message.contains("context length")
            || message.contains("context window")
            || message.contains("content filter")
            || message.contains("content policy")
    }

    /// Construct an `AiError` from an HTTP status code.
    ///
    pub fn from_status(status: u16, message: impl Into<String>) -> Self {
        Self::new(Self::kind_from_status(status, None), message).with_status(status)
    }

    /// 从 HTTP 错误体或流内信封定位嵌套的上游错误对象。
    pub fn upstream_error_object(payload: &Value) -> Option<&Value> {
        payload
            .get("response")
            .and_then(|response| response.get("error"))
            .or_else(|| payload.get("error"))
    }

    /// 上游结构化分类字段；文案不能当作精确错误码。
    pub fn upstream_error_discriminators(error: &Value) -> impl Iterator<Item = &str> {
        ["type", "code"]
            .into_iter()
            .filter_map(|key| error.get(key)?.as_str())
    }

    /// 流内的 HTTP 状态优先取信封，其次取错误对象；跳过非 HTTP 错误状态。
    pub fn upstream_error_status(payload: &Value, error: &Value) -> Option<u16> {
        [
            payload.get("status"),
            payload.get("status_code"),
            error.get("status"),
            error.get("status_code"),
        ]
        .into_iter()
        .find_map(|candidate| {
            let status = u16::try_from(candidate?.as_u64()?).ok()?;
            (400..600).contains(&status).then_some(status)
        })
    }

    /// 按 HTTP 状态分类；错误状态下明确的结构化额度耗尽标记优先。
    pub fn kind_from_status(status: u16, raw: Option<&Value>) -> AiErrorKind {
        if (400..600).contains(&status)
            && let Some(payload) = raw
        {
            let error = Self::upstream_error_object(payload).unwrap_or(payload);
            if Self::upstream_error_discriminators(error)
                .any(|value| value == "usage_limit_reached")
            {
                return AiErrorKind::QuotaExceeded;
            }
            if status != 401
                && error
                    .get("code")
                    .and_then(Value::as_str)
                    .is_some_and(Self::is_content_filter_code)
            {
                return AiErrorKind::ContentFiltered;
            }
        }
        if matches!(status, 400 | 429) {
            let body = raw
                .map(Value::to_string)
                .unwrap_or_default()
                .to_ascii_lowercase();
            if ["insufficient_quota", "quota_exceeded", "billing_hard_limit"]
                .iter()
                .any(|marker| body.contains(marker))
            {
                return AiErrorKind::QuotaExceeded;
            }
            if body.contains("overloaded_error") || body.contains("overloaded") {
                return AiErrorKind::ServiceUnavailable;
            }
            if status == 429 {
                return AiErrorKind::RateLimitError;
            }
        }

        match status {
            400 => AiErrorKind::InvalidRequest,
            401 => AiErrorKind::AuthenticationError,
            403 => AiErrorKind::AuthorizationError,
            404 => AiErrorKind::ModelNotAvailable,
            408 | 504 => AiErrorKind::Timeout,
            500 => AiErrorKind::ServerError,
            501..=529 => AiErrorKind::ServiceUnavailable,
            _ => AiErrorKind::Unknown,
        }
    }
}

impl fmt::Display for AiError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "[{}] {}", self.kind, self.message)
    }
}

impl std::error::Error for AiError {}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn retry_after_roundtrip_preserves_control_fact_separately_from_raw() {
        let body = serde_json::json!({"error": {"code": "usage_limit_reached"}});
        let mut error = AiError::new(AiErrorKind::QuotaExceeded, "quota exhausted")
            .with_status(503)
            .with_raw(body.clone());
        error.retry_after = Some("Wed, 21 Oct 2015 07:28:00 GMT".to_owned());

        let encoded = serde_json::to_value(&error).unwrap();
        assert_eq!(encoded["retry_after"], "Wed, 21 Oct 2015 07:28:00 GMT");
        assert_eq!(encoded["raw"], body);
        let decoded: AiError = serde_json::from_value(encoded).unwrap();
        assert_eq!(decoded.retry_after, error.retry_after);
        assert_eq!(decoded.status_code, Some(503));
        assert_eq!(decoded.raw, Some(body));
    }

    #[test]
    fn legacy_error_without_retry_after_remains_compatible() {
        let payload = serde_json::json!({
            "kind": "rate_limit_error",
            "message": "rate limited",
            "status_code": 429
        });
        let error: AiError = serde_json::from_value(payload.clone()).unwrap();
        assert_eq!(error.retry_after, None);
        assert_eq!(serde_json::to_value(&error).unwrap(), payload);
    }

    #[test]
    fn content_policy_codes_are_request_errors_but_do_not_override_authentication() {
        let raw = serde_json::json!({"error": {"code": "cyber_policy", "type": "invalid_request"}});
        assert_eq!(
            AiError::kind_from_status(400, Some(&raw)),
            AiErrorKind::ContentFiltered
        );
        assert_eq!(
            AiError::kind_from_status(401, Some(&raw)),
            AiErrorKind::AuthenticationError
        );
        let other = serde_json::json!({"error": {"message": "cyber_policy"}});
        assert_eq!(
            AiError::kind_from_status(503, Some(&other)),
            AiErrorKind::ServiceUnavailable
        );
    }

    #[test]
    fn http_529_is_provider_overload() {
        assert_eq!(
            AiError::from_status(529, "overloaded").kind,
            AiErrorKind::ServiceUnavailable
        );
    }

    #[test]
    fn http_429_quota_marker_is_quota_exhaustion() {
        assert_eq!(
            AiError::kind_from_status(
                429,
                Some(&serde_json::json!({"error": {"type": "insufficient_quota"}})),
            ),
            AiErrorKind::QuotaExceeded
        );
        assert_eq!(
            AiError::kind_from_status(429, None),
            AiErrorKind::RateLimitError
        );
    }

    #[test]
    fn http_errors_usage_limit_reached_is_quota_exhaustion() {
        for status in [400, 429, 503] {
            for field in ["type", "code"] {
                let error = serde_json::json!({(field): "usage_limit_reached"});
                for body in [
                    serde_json::json!({"response": {"error": error}}),
                    serde_json::json!({"error": error}),
                    error,
                ] {
                    assert_eq!(
                        AiError::kind_from_status(status, Some(&body)),
                        AiErrorKind::QuotaExceeded
                    );
                }
            }
        }
    }

    #[test]
    fn http_503_without_quota_evidence_is_service_unavailable() {
        let body = serde_json::json!({"error": {"type": "server_error"}});
        for raw in [None, Some(&body)] {
            assert_eq!(
                AiError::kind_from_status(503, raw),
                AiErrorKind::ServiceUnavailable
            );
        }
    }

    #[test]
    fn usage_limit_reached_requires_http_error_status() {
        let body = serde_json::json!({"error": {"code": "usage_limit_reached"}});
        for status in [200, 302, 600] {
            assert_eq!(
                AiError::kind_from_status(status, Some(&body)),
                AiErrorKind::Unknown
            );
        }
    }

    #[test]
    fn usage_limit_mentioned_in_message_is_not_quota_exhaustion() {
        let body = serde_json::json!({"error": {
            "type": "invalid_request_error",
            "message": "unsupported parameter: usage_limit_reached"
        }});
        assert_eq!(
            AiError::kind_from_status(400, Some(&body)),
            AiErrorKind::InvalidRequest
        );
        assert_eq!(
            AiError::kind_from_status(429, Some(&body)),
            AiErrorKind::RateLimitError
        );
        assert_eq!(
            AiError::kind_from_status(503, Some(&body)),
            AiErrorKind::ServiceUnavailable
        );
    }
}
