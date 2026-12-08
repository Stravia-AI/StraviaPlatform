//! Vendor-agnostic host-native upstream HTTP error classification, Retry-After
//! parsing, and OAuth token error classification.

use std::time::Duration;

use chrono::{DateTime, Utc};
use serde_json::Value;
use stravia_protocol_contract::protocol::ir::{AiError, AiErrorKind};
use stravia_vendor_sdk::{ErrorKind, PluginError, net::Fields};

fn model_error_with_facts(
    kind: AiErrorKind,
    status: Option<u16>,
    retry_after: Option<Duration>,
    message: impl Into<String>,
) -> PluginError {
    PluginError {
        kind: ErrorKind::upstream(Some(kind), retry_after),
        message: message.into(),
        upstream_status: status,
    }
}

/// Token endpoints only prove revoked authorization with an explicit OAuth
/// rejection or HTTP 401. Transient statuses always retain their upstream facts.
pub fn oauth_token_error(status: u16, headers: &Fields, body: &[u8]) -> PluginError {
    let mut error = upstream_error(status, headers, body);
    let value = serde_json::from_slice::<Value>(body).unwrap_or_default();
    let permanent = (400..500).contains(&status)
        && !matches!(status, 408 | 425 | 429)
        && matches!(
            value.get("error").and_then(Value::as_str),
            Some(
                "invalid_grant"
                    | "invalid_client"
                    | "unauthorized_client"
                    | "access_denied"
                    | "invalid_scope"
            )
        );
    if status == 401 || permanent {
        error.kind = ErrorKind::Auth;
    }
    error
}

pub fn upstream_error(status: u16, headers: &Fields, body: &[u8]) -> PluginError {
    let value = serde_json::from_slice::<Value>(body).unwrap_or_default();
    let message = value
        .pointer("/error/message")
        .or_else(|| value.get("message"))
        .or_else(|| value.get("error"))
        .and_then(Value::as_str)
        .map(str::to_owned)
        .unwrap_or_else(|| format!("upstream HTTP {status}"));
    let continuation_missing = (matches!(status, 400 | 404)
        && value
            .pointer("/error/code")
            .or_else(|| value.get("code"))
            .and_then(Value::as_str)
            == Some("previous_response_not_found"))
        || (status == 404
            && value.get("code").and_then(Value::as_str) == Some("not-found")
            && value
                .get("error")
                .and_then(Value::as_str)
                .is_some_and(|message| {
                    message.starts_with("Previous response cannot be used")
                        && message.contains("due to Zero Data Retention")
                }));
    if continuation_missing {
        return PluginError {
            kind: ErrorKind::ContinuationNotFound,
            message,
            upstream_status: Some(status),
        };
    }

    let kind = AiError::kind_from_status(status, Some(&value));
    let message = if AiError::is_request_error_evidence(&kind, Some(&value)) {
        value.to_string()
    } else {
        message
    };
    model_error_with_facts(kind, Some(status), retry_after(headers), message)
}

fn retry_after(headers: &Fields) -> Option<Duration> {
    headers
        .iter()
        .find(|field| field.name.eq_ignore_ascii_case("retry-after"))
        .and_then(|field| std::str::from_utf8(&field.bytes).ok())
        .and_then(|value| parse_retry_after(value, Utc::now()))
}

fn parse_retry_after(value: &str, now: DateTime<Utc>) -> Option<Duration> {
    let value = value.trim();
    if let Ok(seconds) = value.parse::<u64>() {
        return Some(Duration::from_secs(seconds));
    }
    let deadline = DateTime::parse_from_rfc2822(value)
        .ok()?
        .with_timezone(&Utc);
    let milliseconds = deadline
        .signed_duration_since(now)
        .num_milliseconds()
        .max(0);
    Some(Duration::from_millis(milliseconds as u64))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn fields(headers: &[(String, String)]) -> Fields {
        let mut fields = Fields::new();
        for (name, value) in headers {
            fields.append(name.as_str(), value.as_bytes());
        }
        fields
    }

    fn err(status: u16, headers: &[(String, String)], body: &[u8]) -> PluginError {
        upstream_error(status, &fields(headers), body)
    }

    fn oauth_err(status: u16, headers: &[(String, String)], body: &[u8]) -> PluginError {
        oauth_token_error(status, &fields(headers), body)
    }

    #[test]
    fn oauth_rejection_requires_permanent_evidence() {
        for (status, body, auth) in [
            (400, r#"{"error":"invalid_grant"}"#, true),
            (400, r#"{"error":"invalid_client"}"#, true),
            (400, r#"{"error":"unauthorized_client"}"#, true),
            (400, r#"{"error":"access_denied"}"#, true),
            (400, r#"{"error":"invalid_scope"}"#, true),
            (400, r#"{"error":"invalid_request"}"#, false),
            (400, r#"{"message":"authentication failed"}"#, false),
            (401, r#"{}"#, true),
            (403, r#"{"error":"insufficient_permissions"}"#, false),
            (408, r#"{"error":"invalid_grant"}"#, false),
            (425, r#"{"error":"invalid_grant"}"#, false),
            (429, r#"{"error":"invalid_grant"}"#, false),
            (503, r#"{"error":"invalid_grant"}"#, false),
            (500, r#"{"error":"invalid_grant"}"#, false),
        ] {
            let error = oauth_err(status, &[], body.as_bytes());
            assert_eq!(
                matches!(error.kind, ErrorKind::Auth),
                auth,
                "{status} {body}"
            );
            assert_eq!(error.upstream_status, Some(status));
        }
        let error = oauth_err(
            429,
            &[("retry-after".into(), "17".into())],
            br#"{"error":"invalid_grant"}"#,
        );
        assert_eq!(error.kind.retry_after(), Some(Duration::from_secs(17)));
        assert_eq!(
            error.kind.model_error_kind(),
            Some(AiErrorKind::RateLimitError)
        );
        let error = oauth_err(403, &[], br#"{"error":"insufficient_permissions"}"#);
        assert_eq!(
            error.kind.model_error_kind(),
            Some(AiErrorKind::AuthorizationError)
        );
    }

    #[test]
    fn quota_and_rate_limit_remain_distinct() {
        let quota = err(
            429,
            &[],
            br#"{"error":{"type":"insufficient_quota","message":"limit"}}"#,
        );
        assert_eq!(
            quota.kind.model_error_kind(),
            Some(AiErrorKind::QuotaExceeded)
        );
        assert_eq!(quota.kind.retry_after(), None);

        let rate_limit = err(
            429,
            &[("Retry-After".into(), "7".into())],
            br#"{"error":{"type":"rate_limit_error","message":"slow down"}}"#,
        );
        assert_eq!(
            rate_limit.kind.model_error_kind(),
            Some(AiErrorKind::RateLimitError)
        );
        assert_eq!(rate_limit.kind.retry_after(), Some(Duration::from_secs(7)));
    }

    #[test]
    fn retry_after_accepts_http_date() {
        let now = DateTime::parse_from_rfc2822("Sun, 06 Nov 1994 08:49:00 GMT")
            .unwrap()
            .with_timezone(&Utc);
        assert_eq!(
            parse_retry_after("Sun, 06 Nov 1994 08:49:37 GMT", now),
            Some(Duration::from_secs(37))
        );
    }

    #[test]
    fn generic_not_found_is_not_continuation_evidence() {
        let missing = err(
            404,
            &[],
            br#"{"error":{"code":"not_found","message":"model unavailable"}}"#,
        );
        assert!(!matches!(&missing.kind, ErrorKind::ContinuationNotFound));
        assert_eq!(
            missing.kind.model_error_kind(),
            Some(AiErrorKind::ModelNotAvailable)
        );

        let expired = err(
            404,
            &[],
            br#"{"error":{"code":"previous_response_not_found","message":"expired"}}"#,
        );
        assert!(matches!(expired.kind, ErrorKind::ContinuationNotFound));
    }
}
