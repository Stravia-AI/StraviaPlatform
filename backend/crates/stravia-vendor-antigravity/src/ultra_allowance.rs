//! Google AI Ultra account-level monthly allowance query (`google-ai-ultra` channel).
//!
//! Queries `GET <origin>/v1alpha:getUsagePerUserQuota` with the
//! `generative-language.peruserquota` OAuth access token (no DPoP header),
//! matching OpenCode's `google-ai-plan` quota endpoint.
//!
//! Upstream returns an account-wide `remainingPercentage` (`0..=100`), a
//! `resetTime` RFC 3339 timestamp, and optional `modelUsages` showing each
//! model's share of already-consumed quota. `modelUsages[].usedPercentage` is
//! not an independent per-model quota limit, so `models` is left empty.

use serde_json::Value;
use stravia_vendor_common::account::first_account_label;
use stravia_vendor_common::common::plugin_error;
use stravia_vendor_sdk::net::{Fields, Request};
use stravia_vendor_sdk::{
    AllowanceBilling, AllowanceBillingKind, AllowanceBillingPeriod, AllowanceItem,
    AllowanceResponse, ErrorKind, GuestHost, PluginError, ProviderSnapshot, read_http_body,
};
use url::Url;

const MAX_QUOTA_BODY: usize = 256 * 1024;
const MONTHLY_WINDOW_SECONDS: u64 = 30 * 24 * 60 * 60;
const PLAN_LABEL: &str = "Google AI Ultra";

#[derive(Debug, Clone, PartialEq)]
struct AccountQuota {
    remaining_percentage: f64,
    reset_at_unix_ms: Option<i64>,
}

pub(crate) fn execute(
    host: &GuestHost,
    provider: &ProviderSnapshot,
) -> Result<AllowanceResponse, PluginError> {
    let token = crate::ultra_catalog::access_token(provider)?;
    let origin = origin_from_base_url(&provider.base_url)?;
    let stored = |key: &str| provider.credentials.get(key).and_then(Value::as_str);
    let account_label = first_account_label([stored("email"), stored("name")]);

    let url = format!("{origin}/v1alpha:getUsagePerUserQuota");
    let mut headers = Fields::new();
    headers.append("Authorization", format!("Bearer {token}").into_bytes());
    headers.append(
        "User-Agent",
        crate::ultra_auth::OPENCODE_USER_AGENT.as_bytes(),
    );
    headers.append("Connection", b"keep-alive".as_slice());
    headers.append("Accept", b"application/json".as_slice());
    headers.slot("Host");
    headers.append("Accept-Encoding", b"gzip, deflate, br, zstd".as_slice());

    let response = crate::ultra_auth::http_start(
        host,
        Request {
            method: "GET".into(),
            url,
            headers,
            body: Vec::new(),
        },
    )?;

    let status = response.status()?;
    let resp_headers = response.headers()?;
    let bytes = read_http_body(&response, MAX_QUOTA_BODY)?;

    if !(200..300).contains(&status) {
        return Err(crate::ultra_wire::classify_http_error(
            status,
            &resp_headers,
            &bytes,
        ));
    }

    let payload: Value = serde_json::from_slice(&bytes).map_err(|_| {
        plugin_error(
            ErrorKind::InvalidResponse,
            "Google AI Ultra quota endpoint returned invalid JSON",
        )
    })?;

    let quota = parse_account_quota(&payload).ok_or_else(|| {
        plugin_error(
            ErrorKind::upstream_unknown(),
            "Upstream Google AI Ultra quota endpoint returned no valid allowances",
        )
    })?;

    Ok(build_response(&quota, account_label))
}

fn origin_from_base_url(base_url: &str) -> Result<String, PluginError> {
    let trimmed = base_url.trim();
    let effective = if trimmed.is_empty() {
        crate::ULTRA_BASE_URL
    } else {
        trimmed
    };
    let parsed = Url::parse(effective)
        .map_err(|_| plugin_error(ErrorKind::Invalid, "Google AI Ultra base URL is invalid"))?;
    let origin = parsed.origin().ascii_serialization();
    if origin == "null" {
        return Err(plugin_error(
            ErrorKind::Invalid,
            "Google AI Ultra base URL must have an HTTP(S) origin",
        ));
    }
    Ok(origin)
}

fn parse_account_quota(payload: &Value) -> Option<AccountQuota> {
    let object = payload.as_object()?;
    let reset_at_unix_ms = object
        .get("resetTime")
        .and_then(Value::as_str)
        .and_then(|value| chrono::DateTime::parse_from_rfc3339(value.trim()).ok())
        .map(|ts| ts.timestamp_millis());

    let remaining_percentage = match object.get("remainingPercentage") {
        // Empty `{}` (both `remainingPercentage` and `resetTime` missing) means quota
        // data is unavailable; only treat omitted `remainingPercentage` as proto3 zero
        // when `resetTime` is explicitly present.
        None | Some(Value::Null) => {
            if reset_at_unix_ms.is_some() {
                0.0
            } else {
                return None;
            }
        }
        Some(value) => {
            let number = value.as_f64()?;
            if !number.is_finite() || !(0.0..=100.0).contains(&number) {
                return None;
            }
            number
        }
    };

    Some(AccountQuota {
        remaining_percentage,
        reset_at_unix_ms,
    })
}

fn condition_for_remaining(remaining_percentage: f64) -> &'static str {
    if remaining_percentage == 0.0 {
        "exhausted"
    } else if remaining_percentage < 20.0 {
        "tight"
    } else {
        "normal"
    }
}

fn build_response(quota: &AccountQuota, account_label: Option<String>) -> AllowanceResponse {
    let used = (100.0 - quota.remaining_percentage).clamp(0.0, 100.0);
    let item = AllowanceItem {
        key: "allowance:tokens".into(),
        label: "Monthly allowance".into(),
        kind: "quota_window".into(),
        used: None,
        remaining: None,
        limit: None,
        used_percent: Some(crate::allowance::decimal(used)),
        window_seconds: Some(MONTHLY_WINDOW_SECONDS),
        upstream_allowed: None,
        resets_at_unix_ms: quota.reset_at_unix_ms,
        condition: Some(condition_for_remaining(quota.remaining_percentage).into()),
    };

    AllowanceResponse {
        resets: None,
        reset_result: None,
        allowances: vec![item],
        models: Vec::new(),
        plan_label: Some(PLAN_LABEL.into()),
        account_label,
        billing: Some(AllowanceBilling {
            kind: AllowanceBillingKind::Subscription,
            period: Some(AllowanceBillingPeriod::Month),
            price: None,
        }),
        verification: None,
    }
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    const RESET: &str = "2027-01-01T08:00:00Z";

    #[test]
    fn account_quota_maps_remaining_percentage_and_ignores_model_usage_shares() {
        let payload = json!({
            "remainingPercentage": 100,
            "resetTime": RESET,
            "modelUsages": [
                { "modelId": "gemini-4-hydrogen", "usedPercentage": 6.3 },
                { "modelId": "gemini-4-neon", "usedPercentage": 93.7 }
            ]
        });
        let quota = parse_account_quota(&payload).expect("valid quota");
        let response = build_response(&quota, Some("user@example.com".into()));

        assert!(response.models.is_empty());
        assert_eq!(response.plan_label.as_deref(), Some("Google AI Ultra"));
        assert_eq!(response.account_label.as_deref(), Some("user@example.com"));
        let billing = response.billing.expect("subscription billing");
        assert_eq!(billing.kind, AllowanceBillingKind::Subscription);
        assert_eq!(billing.period, Some(AllowanceBillingPeriod::Month));
        assert!(billing.price.is_none());

        assert_eq!(response.allowances.len(), 1);
        let item = &response.allowances[0];
        assert_eq!(item.key, "allowance:tokens");
        assert_eq!(item.label, "Monthly allowance");
        assert_eq!(item.kind, "quota_window");
        assert_eq!(item.used_percent.as_deref(), Some("0"));
        assert_eq!(item.window_seconds, Some(MONTHLY_WINDOW_SECONDS));
        assert_eq!(item.condition.as_deref(), Some("normal"));
        assert_eq!(
            item.resets_at_unix_ms,
            Some(
                chrono::DateTime::parse_from_rfc3339(RESET)
                    .unwrap()
                    .timestamp_millis()
            )
        );
    }

    #[test]
    fn fractional_remaining_percentage_formats_without_float_noise() {
        let payload = json!({
            "remainingPercentage": 99.9,
            "resetTime": RESET
        });
        let quota = parse_account_quota(&payload).expect("valid quota");
        let response = build_response(&quota, None);
        assert_eq!(response.allowances[0].used_percent.as_deref(), Some("0.1"));
        assert_eq!(response.allowances[0].condition.as_deref(), Some("normal"));
    }

    #[test]
    fn empty_object_is_unavailable_not_exhausted() {
        assert_eq!(parse_account_quota(&json!({})), None);
        assert_eq!(parse_account_quota(&json!({ "modelUsages": [] })), None);
        assert_eq!(
            parse_account_quota(&json!({ "resetTime": "not-a-timestamp" })),
            None
        );
    }

    #[test]
    fn proto3_omitted_remaining_percentage_with_reset_time_means_exhausted() {
        let payload = json!({
            "resetTime": RESET
        });
        let quota = parse_account_quota(&payload).expect("proto3 zero remaining");
        assert_eq!(quota.remaining_percentage, 0.0);

        let response = build_response(&quota, None);
        let item = &response.allowances[0];
        assert_eq!(item.used_percent.as_deref(), Some("100"));
        assert_eq!(item.condition.as_deref(), Some("exhausted"));
    }

    #[test]
    fn tight_threshold_marks_below_twenty_percent_remaining() {
        let payload = json!({
            "remainingPercentage": 15.0,
            "resetTime": RESET
        });
        let quota = parse_account_quota(&payload).expect("valid quota");
        let response = build_response(&quota, None);
        assert_eq!(response.allowances[0].used_percent.as_deref(), Some("85"));
        assert_eq!(response.allowances[0].condition.as_deref(), Some("tight"));
    }

    #[test]
    fn invalid_percentages_are_rejected() {
        assert_eq!(
            parse_account_quota(&json!({ "remainingPercentage": -1, "resetTime": RESET })),
            None
        );
        assert_eq!(
            parse_account_quota(&json!({ "remainingPercentage": 101, "resetTime": RESET })),
            None
        );
        assert_eq!(
            parse_account_quota(&json!({ "remainingPercentage": "50", "resetTime": RESET })),
            None
        );
    }

    #[test]
    fn origin_strips_version_path_and_falls_back_when_empty() {
        assert_eq!(
            origin_from_base_url("https://generativelanguage.googleapis.com/v1beta").unwrap(),
            "https://generativelanguage.googleapis.com"
        );
        assert_eq!(
            origin_from_base_url("").unwrap(),
            "https://generativelanguage.googleapis.com"
        );
        assert_eq!(
            origin_from_base_url("http://127.0.0.1:8080/v1beta/").unwrap(),
            "http://127.0.0.1:8080"
        );
    }
}
