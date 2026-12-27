//! Vendor-scoped deterministic detection of upstream account restrictions
//! (verification required, appeal required, account suspended) per ADR-0111.
//!
//! These helpers are intentionally opt-in per vendor plugin or official
//! first-party host so third-party relays passing through upstream error prose
//! never falsely hold a user's relay provider.

use crate::origin::OfficialOriginMatcher;
use serde_json::Value;
use stravia_vendor_sdk::{AccountHoldReason, AccountHoldSignal, ErrorKind, PluginError};

pub fn account_hold_error(
    signal: AccountHoldSignal,
    status: u16,
    message: impl Into<String>,
) -> PluginError {
    PluginError {
        kind: ErrorKind::upstream_account_hold(signal),
        message: message.into(),
        upstream_status: Some(status),
    }
}

/// Official HTTPS endpoints must not carry a query or fragment.
pub fn is_official_host(base_url: &str, allowed_hosts: &[&str]) -> bool {
    url::Url::parse(base_url.trim())
        .is_ok_and(|url| url.query().is_none() && matches_allowed_host(&url, allowed_hosts))
}

fn matches_allowed_host(url: &url::Url, allowed_hosts: &[&str]) -> bool {
    allowed_hosts
        .iter()
        .any(|host| OfficialOriginMatcher(host).matches_https(url))
}

fn extract_error_message(body: &[u8]) -> (Option<Value>, String) {
    if let Ok(value) = serde_json::from_slice::<Value>(body) {
        let message = value
            .pointer("/error/message")
            .or_else(|| value.pointer("/detail/message"))
            .or_else(|| value.get("message"))
            .or_else(|| value.get("detail"))
            .or_else(|| value.get("error"))
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_owned)
            .unwrap_or_else(|| String::from_utf8_lossy(body).trim().to_owned());
        return (Some(value), message);
    }
    (None, String::from_utf8_lossy(body).trim().to_owned())
}

fn extract_https_url_matching(text: &str, allowed_hosts: &[&str]) -> Option<String> {
    let mut rest = text;
    while let Some(pos) = rest.find("https://") {
        let candidate = &rest[pos..];
        let end = candidate
            .find(|c: char| {
                c.is_whitespace() || matches!(c, '"' | '\'' | '<' | '>' | ')' | ']' | '}')
            })
            .unwrap_or(candidate.len());
        let url = candidate[..end].trim_end_matches(['.', ',', ';', ':']);
        // Browser action links may use fragment routing (e.g. AWS Support).
        if url::Url::parse(url).is_ok_and(|mut link| {
            link.set_fragment(None);
            matches_allowed_host(&link, allowed_hosts)
        }) {
            return Some(url.to_owned());
        }
        rest = &candidate[end.max(8)..];
    }
    None
}

/// Detects deterministic Anthropic / Claude Code account hold or disabled
/// organization errors (`400..500`). Must only be called for Claude Code or
/// official `api.anthropic.com` connections.
pub fn detect_anthropic_account_hold(
    status: u16,
    body: &[u8],
) -> Option<(AccountHoldSignal, String)> {
    if !(400..500).contains(&status) {
        return None;
    }
    let (value, message) = extract_error_message(body);
    let lower = message.to_ascii_lowercase();
    let error_code = value
        .as_ref()
        .and_then(|v| {
            v.pointer("/error/code")
                .or_else(|| v.pointer("/error/type"))
                .or_else(|| v.get("code"))
                .and_then(Value::as_str)
        })
        .unwrap_or_default()
        .to_ascii_lowercase();

    // Exclusions: revoked OAuth token belongs to ErrorKind::Auth, not Account Hold.
    if lower.contains("token has been revoked")
        || lower.contains("token revoked")
        || lower.contains("credit balance is too low")
        || error_code == "not_found_error"
    {
        return None;
    }

    let normalized_apostrophe = lower.replace('\u{2019}', "'");
    let is_account_on_hold = error_code == "account_on_hold"
        || normalized_apostrophe.contains("account is on hold and can't use claude")
        || normalized_apostrophe.contains("account is on hold and cannot use claude");
    let is_org_disabled = normalized_apostrophe.contains("this organization has been disabled")
        || error_code == "oauth_org_not_allowed"
        || normalized_apostrophe.contains("organization has disabled claude subscription access")
        || normalized_apostrophe
            .contains("oauth authentication is currently not allowed for this organization")
        || normalized_apostrophe.contains("account can't receive replies from claude")
        || normalized_apostrophe.contains("account cannot receive replies from claude")
        || normalized_apostrophe.contains("account can't receive responses from claude")
        || normalized_apostrophe.contains("account cannot receive responses from claude");

    if !is_account_on_hold && !is_org_disabled {
        return None;
    }

    let action_url = extract_https_url_matching(
        &message,
        &[
            "claude.ai",
            "console.anthropic.com",
            "support.anthropic.com",
        ],
    );
    let reason = if is_account_on_hold || action_url.is_some() || lower.contains("appeal") {
        AccountHoldReason::AppealRequired
    } else {
        AccountHoldReason::AccountSuspended
    };
    let summary = if message.is_empty() {
        format!("Anthropic account restricted (HTTP {status})")
    } else {
        message
    };
    Some((
        AccountHoldSignal::with_urls(reason, action_url, None),
        summary,
    ))
}

pub fn classify_anthropic_account_hold(status: u16, body: &[u8]) -> Option<PluginError> {
    let (signal, message) = detect_anthropic_account_hold(status, body)?;
    Some(account_hold_error(signal, status, message))
}

/// Detects deterministic OpenAI / ChatGPT Codex account deactivation or
/// suspension (`401`/`403` structured JSON only — never Cloudflare HTML 403).
/// Must only be called for Codex or official `api.openai.com` connections.
pub fn detect_openai_account_hold(status: u16, body: &[u8]) -> Option<(AccountHoldSignal, String)> {
    if !matches!(status, 401 | 403) {
        return None;
    }
    let (Some(value), message) = extract_error_message(body) else {
        return None;
    };
    let code = value
        .pointer("/error/code")
        .or_else(|| value.pointer("/detail/code"))
        .or_else(|| value.get("code"))
        .and_then(Value::as_str)
        .unwrap_or_default()
        .trim()
        .to_ascii_lowercase();

    if !matches!(
        code.as_str(),
        "account_deactivated"
            | "account_suspended"
            | "workspace_deactivated"
            | "organization_deactivated"
    ) {
        return None;
    }

    let summary = if message.is_empty() {
        format!("OpenAI account deactivated ({code})")
    } else {
        message
    };
    Some((
        AccountHoldSignal::new(AccountHoldReason::AccountSuspended),
        summary,
    ))
}

pub fn classify_openai_account_hold(status: u16, body: &[u8]) -> Option<PluginError> {
    let (signal, message) = detect_openai_account_hold(status, body)?;
    Some(account_hold_error(signal, status, message))
}

/// Detects deterministic AWS / Kiro account suspension (`403 TEMPORARILY_SUSPENDED`
/// or `423 AccountSuspendedException`). Explicitly excludes Kiro's invalid
/// bearer token 403 and Builder ID / model opt-in errors.
pub fn detect_kiro_account_hold(status: u16, body: &[u8]) -> Option<(AccountHoldSignal, String)> {
    if !matches!(status, 403 | 423) {
        return None;
    }
    let (value, message) = extract_error_message(body);
    let lower = message.to_ascii_lowercase();

    // Explicit Kiro non-ban 403 exclusions.
    if lower.contains("bearer token included in the request is invalid")
        || lower.contains("builder id is not supported")
        || lower.contains("model_requires_user_opt_in")
    {
        return None;
    }

    let reason_field = value
        .as_ref()
        .and_then(|v| {
            v.get("reason")
                .or_else(|| v.pointer("/error/reason"))
                .and_then(Value::as_str)
        })
        .unwrap_or_default()
        .trim()
        .to_ascii_uppercase();
    let type_field = value
        .as_ref()
        .and_then(|v| {
            v.get("__type")
                .or_else(|| v.pointer("/error/__type"))
                .or_else(|| v.get("code"))
                .and_then(Value::as_str)
        })
        .unwrap_or_default();

    let is_suspended = reason_field == "TEMPORARILY_SUSPENDED"
        || type_field.contains("AccountSuspendedException")
        || lower.contains("account has been temporarily suspended")
        || lower.contains("temporarily is suspended")
        || (status == 423 && lower.contains("suspended"));

    if !is_suspended {
        return None;
    }

    let learn_more_url =
        extract_https_url_matching(&message, &["support.aws.amazon.com", "kiro.dev"]);
    let summary = if message.is_empty() {
        format!("Kiro account suspended (HTTP {status})")
    } else {
        message
    };
    Some((
        AccountHoldSignal::with_urls(AccountHoldReason::AccountSuspended, None, learn_more_url),
        summary,
    ))
}

pub fn classify_kiro_account_hold(status: u16, body: &[u8]) -> Option<PluginError> {
    let (signal, message) = detect_kiro_account_hold(status, body)?;
    Some(account_hold_error(signal, status, message))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn official_host_requires_https_and_default_port() {
        for url in [
            "http://api.anthropic.com",
            "https://api.anthropic.com:444",
            "https://user@api.anthropic.com",
            "https://api.anthropic.com/?query",
            "https://api.anthropic.com/#fragment",
        ] {
            assert!(!is_official_host(url, &["api.anthropic.com"]), "{url}");
        }
        assert!(is_official_host(
            "https://api.anthropic.com/v1",
            &["api.anthropic.com"]
        ));
        assert!(is_official_host(
            "https://API.OPENAI.COM:443/v1",
            &["api.openai.com"]
        ));
        assert!(!is_official_host(
            "https://relay.example.com/api.anthropic.com/v1",
            &["api.anthropic.com"]
        ));
        assert!(!is_official_host(
            "https://api.anthropic.com.evil.example/v1",
            &["api.anthropic.com"]
        ));
    }

    #[test]
    fn anthropic_detects_holds_and_excludes_revoked_and_billing() {
        let on_hold = br#"{"type":"error","error":{"type":"permission_error","code":"account_on_hold","message":"Your account is on hold and can't use Claude Code. View details or appeal: https://claude.ai/restricted"}}"#;
        let (signal, _) = detect_anthropic_account_hold(403, on_hold).expect("on hold");
        assert_eq!(signal.reason, AccountHoldReason::AppealRequired);
        assert_eq!(
            signal.action_url.as_deref(),
            Some("https://claude.ai/restricted")
        );

        let disabled = br#"{"type":"error","error":{"type":"invalid_request_error","message":"This organization has been disabled."}}"#;
        let (signal, _) = detect_anthropic_account_hold(400, disabled).expect("disabled org");
        assert_eq!(signal.reason, AccountHoldReason::AccountSuspended);

        let curly = br#"{"type":"error","error":{"type":"permission_error","message":"Your account can\u2019t receive replies from Claude right now."}}"#;
        assert!(detect_anthropic_account_hold(403, curly).is_some());

        let revoked = br#"{"type":"error","error":{"type":"authentication_error","message":"OAuth access token has been revoked."}}"#;
        assert!(detect_anthropic_account_hold(401, revoked).is_none());

        let billing = br#"{"type":"error","error":{"type":"invalid_request_error","message":"Your credit balance is too low to access the Anthropic API."}}"#;
        assert!(detect_anthropic_account_hold(400, billing).is_none());
    }

    #[test]
    fn openai_detects_deactivated_and_excludes_waf_and_token_revoked() {
        let deactivated = br#"{"error":{"code":"account_deactivated","message":"Your account has been deactivated."}}"#;
        let (signal, _) = detect_openai_account_hold(401, deactivated).expect("deactivated");
        assert_eq!(signal.reason, AccountHoldReason::AccountSuspended);

        let token_revoked = br#"{"error":{"code":"token_revoked","message":"Encountered invalidated oauth token"}}"#;
        assert!(detect_openai_account_hold(401, token_revoked).is_none());

        let cloudflare = b"<html><body>Attention Required! Cloudflare</body></html>";
        assert!(detect_openai_account_hold(403, cloudflare).is_none());
    }

    #[test]
    fn kiro_detects_suspended_and_excludes_invalid_bearer() {
        let suspended = br#"{"reason":"TEMPORARILY_SUSPENDED","message":"Your account has been temporarily suspended"}"#;
        let (signal, _) = detect_kiro_account_hold(403, suspended).expect("kiro suspended");
        assert_eq!(signal.reason, AccountHoldReason::AccountSuspended);

        let locked = br#"{"__type":"com.amazon.kirowebportalservice#AccountSuspendedException","message":"Your User ID temporarily is suspended. Contact https://support.aws.amazon.com/#/contacts/kiro"}"#;
        let (signal, _) = detect_kiro_account_hold(423, locked).expect("kiro locked");
        assert_eq!(signal.reason, AccountHoldReason::AccountSuspended);
        assert_eq!(
            signal.learn_more_url.as_deref(),
            Some("https://support.aws.amazon.com/#/contacts/kiro")
        );

        let bad_token = br#"{"message":"The bearer token included in the request is invalid."}"#;
        assert!(detect_kiro_account_hold(403, bad_token).is_none());
    }
}
