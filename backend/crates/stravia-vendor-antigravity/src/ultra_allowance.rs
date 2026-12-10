//! Google AI Ultra monthly allowance query (`google-ai-ultra` channel).
//!
//! Queries `GET <origin>/v1alpha/models/{model}:getUsagePerUserQuota` with the
//! `generative-language.peruserquota` OAuth access token, matching oh-my-pi's
//! `packages/ai/src/usage/google-ai-ultra.ts`.
//!
//! Google enforces one shared monthly allowance across all plan models, so
//! responses normally converge on the same remaining percentage and reset time.
//! Top-level `allowances` always carries the conservative (most-spent) account
//! reading so Stravia's allowance guards remain stable across polls; `models`
//! is populated only when responding models diverge.

use std::collections::BTreeMap;

use serde_json::Value;
use stravia_vendor_common::account::first_account_label;
use stravia_vendor_common::common::plugin_error;
use stravia_vendor_sdk::net::{Fields, Request};
use stravia_vendor_sdk::{
    AllowanceBilling, AllowanceBillingKind, AllowanceBillingPeriod, AllowanceItem,
    AllowanceResponse, ErrorKind, GuestHost, ModelAllowance, PluginError, ProviderSnapshot,
    read_http_body,
};
use url::Url;

const MAX_QUOTA_BODY: usize = 256 * 1024;
const MONTHLY_WINDOW_SECONDS: u64 = 30 * 24 * 60 * 60;
const PLAN_LABEL: &str = "Google AI Ultra";

#[derive(Debug, Clone, PartialEq)]
struct QuotaItem {
    item_type: Option<String>,
    reset_at_unix_ms: Option<i64>,
    remaining_percentage: f64,
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct NormalizedEntry {
    key: String,
    label: String,
    used_percent: String,
    reset_at_unix_ms: Option<i64>,
    condition: String,
}

pub(crate) fn execute(
    host: &GuestHost,
    provider: &ProviderSnapshot,
) -> Result<AllowanceResponse, PluginError> {
    let token = crate::ultra_catalog::access_token(provider)?;
    let origin = origin_from_base_url(&provider.base_url)?;
    let stored = |key: &str| provider.credentials.get(key).and_then(Value::as_str);
    let account_label = first_account_label([stored("email"), stored("name")]);

    let models = crate::ultra_catalog::static_models();
    let mut per_model: Vec<(String, Vec<QuotaItem>)> = Vec::new();
    let mut last_error: Option<PluginError> = None;

    for model in models {
        let url = format!("{origin}/v1alpha/models/{}:getUsagePerUserQuota", model.id);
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

        let response = match crate::ultra_auth::http_start(
            host,
            Request {
                method: "GET".into(),
                url,
                headers,
                body: Vec::new(),
            },
        ) {
            Ok(response) => response,
            Err(error) => {
                if per_model.is_empty() {
                    return Err(error);
                }
                last_error = Some(error);
                continue;
            }
        };

        let status = response.status()?;
        let resp_headers = response.headers()?;
        let bytes = read_http_body(&response, MAX_QUOTA_BODY)?;

        if (200..300).contains(&status) {
            if let Ok(payload) = serde_json::from_slice::<Value>(&bytes) {
                let items = parse_quota_items(&payload);
                if !items.is_empty() {
                    per_model.push((model.id, items));
                }
            }
            continue;
        }

        // Auth or scope failures apply to the whole token: fail fast so core can refresh.
        if status == 401 || status == 403 {
            return Err(crate::ultra_wire::classify_http_error(
                status,
                &resp_headers,
                &bytes,
            ));
        }

        // Individual models may return 400 ("not supported for per-user quota") or 404.
        if status == 400 || status == 404 {
            continue;
        }

        last_error = Some(crate::ultra_wire::classify_http_error(
            status,
            &resp_headers,
            &bytes,
        ));
    }

    if per_model.is_empty() {
        return Err(last_error.unwrap_or_else(|| {
            plugin_error(
                ErrorKind::upstream_unknown(),
                "Upstream Google AI Ultra quota endpoint returned no valid allowances",
            )
        }));
    }

    Ok(build_response(per_model, account_label))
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

fn parse_quota_items(payload: &Value) -> Vec<QuotaItem> {
    let Some(items) = payload.get("quotaItems").and_then(Value::as_array) else {
        return Vec::new();
    };
    let mut parsed = Vec::new();
    for entry in items {
        let Some(object) = entry.as_object() else {
            continue;
        };
        let item_type = object
            .get("type")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|value| !value.is_empty())
            .map(str::to_owned);
        let reset_at_unix_ms = object
            .get("resetTime")
            .and_then(Value::as_str)
            .and_then(|value| chrono::DateTime::parse_from_rfc3339(value.trim()).ok())
            .map(|ts| ts.timestamp_millis());
        // Proto3 JSON omits zero values: an absent `remainingPercentage` means 0% remaining.
        let remaining_percentage = match object.get("remainingPercentage") {
            None | Some(Value::Null) => 0.0,
            Some(value) => match value.as_f64() {
                Some(number) if number.is_finite() && (0.0..=100.0).contains(&number) => number,
                _ => continue,
            },
        };
        parsed.push(QuotaItem {
            item_type,
            reset_at_unix_ms,
            remaining_percentage,
        });
    }
    parsed
}

fn item_key_and_label(item_type: Option<&str>) -> (String, String) {
    match item_type.map(str::to_ascii_lowercase) {
        Some(kind) if kind == "tokens" => ("allowance:tokens".into(), "Monthly allowance".into()),
        Some(kind) => (
            format!("allowance:{kind}"),
            format!("Monthly allowance ({kind})"),
        ),
        None => ("allowance".into(), "Monthly allowance".into()),
    }
}

fn condition_for_remaining(remaining_percentage: f64) -> String {
    if remaining_percentage == 0.0 {
        "exhausted".into()
    } else if remaining_percentage < 20.0 {
        "tight".into()
    } else {
        "normal".into()
    }
}

fn normalize_item(item: &QuotaItem) -> NormalizedEntry {
    let (key, label) = item_key_and_label(item.item_type.as_deref());
    let used = (100.0 - item.remaining_percentage).clamp(0.0, 100.0);
    NormalizedEntry {
        key,
        label,
        used_percent: crate::allowance::decimal(used),
        reset_at_unix_ms: item.reset_at_unix_ms,
        condition: condition_for_remaining(item.remaining_percentage),
    }
}

fn to_allowance_item(entry: NormalizedEntry) -> AllowanceItem {
    AllowanceItem {
        key: entry.key,
        label: entry.label,
        kind: "quota_window".into(),
        used: None,
        remaining: None,
        limit: None,
        used_percent: Some(entry.used_percent),
        window_seconds: Some(MONTHLY_WINDOW_SECONDS),
        resets_at_unix_ms: entry.reset_at_unix_ms,
        condition: Some(entry.condition),
    }
}

fn build_response(
    per_model: Vec<(String, Vec<QuotaItem>)>,
    account_label: Option<String>,
) -> AllowanceResponse {
    let mut shared: BTreeMap<String, (String, f64, Option<i64>)> = BTreeMap::new();
    let mut normalized_by_model: BTreeMap<String, Vec<NormalizedEntry>> = BTreeMap::new();

    for (model_id, items) in per_model {
        let mut model_entries = Vec::with_capacity(items.len());
        for item in &items {
            let (key, label) = item_key_and_label(item.item_type.as_deref());
            shared
                .entry(key)
                .and_modify(|(_, min_remaining, earliest_reset)| {
                    if item.remaining_percentage < *min_remaining {
                        *min_remaining = item.remaining_percentage;
                    }
                    if let Some(reset) = item.reset_at_unix_ms {
                        *earliest_reset = Some(match *earliest_reset {
                            Some(existing) => existing.min(reset),
                            None => reset,
                        });
                    }
                })
                .or_insert((label, item.remaining_percentage, item.reset_at_unix_ms));
            model_entries.push(normalize_item(item));
        }
        model_entries.sort_by(|a, b| a.key.cmp(&b.key));
        normalized_by_model.insert(model_id, model_entries);
    }

    let allowances: Vec<AllowanceItem> = shared
        .into_iter()
        .map(|(key, (label, min_remaining, reset_at_unix_ms))| {
            let used = (100.0 - min_remaining).clamp(0.0, 100.0);
            to_allowance_item(NormalizedEntry {
                key,
                label,
                used_percent: crate::allowance::decimal(used),
                reset_at_unix_ms,
                condition: condition_for_remaining(min_remaining),
            })
        })
        .collect();

    let first_entries = normalized_by_model.values().next();
    let models_diverge = normalized_by_model.len() > 1
        && normalized_by_model
            .values()
            .any(|entries| Some(entries) != first_entries);

    let models = if models_diverge {
        normalized_by_model
            .into_iter()
            .map(|(model, entries)| ModelAllowance {
                model,
                allowances: entries.into_iter().map(to_allowance_item).collect(),
            })
            .collect()
    } else {
        Vec::new()
    };

    AllowanceResponse {
        resets: None,
        reset_result: None,
        allowances,
        models,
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

    const RESET: &str = "2026-12-09T08:00:00Z";

    #[test]
    fn shared_monthly_pool_collapses_identical_models_into_account_allowance() {
        let payload = json!({
            "quotaItems": [{
                "type": "TOKENS",
                "resetTime": RESET,
                "remainingPercentage": 99.9
            }]
        });
        let items = parse_quota_items(&payload);
        let response = build_response(
            vec![
                ("gemini-4-neon".into(), items.clone()),
                ("gemini-4-hydrogen".into(), items),
            ],
            Some("user@example.com".into()),
        );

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
        assert_eq!(item.used_percent.as_deref(), Some("0.1"));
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
    fn proto3_omitted_remaining_percentage_means_exhausted() {
        let payload = json!({
            "quotaItems": [{
                "type": "TOKENS",
                "resetTime": RESET
            }]
        });
        let items = parse_quota_items(&payload);
        assert_eq!(items.len(), 1);
        assert_eq!(items[0].remaining_percentage, 0.0);

        let response = build_response(vec![("gemini-4-hydrogen".into(), items)], None);
        let item = &response.allowances[0];
        assert_eq!(item.used_percent.as_deref(), Some("100"));
        assert_eq!(item.condition.as_deref(), Some("exhausted"));
    }

    #[test]
    fn tight_threshold_marks_below_twenty_percent_remaining() {
        let payload = json!({
            "quotaItems": [{
                "type": "TOKENS",
                "resetTime": RESET,
                "remainingPercentage": 15.0
            }]
        });
        let response = build_response(
            vec![("gemini-4-neon".into(), parse_quota_items(&payload))],
            None,
        );
        assert_eq!(response.allowances[0].used_percent.as_deref(), Some("85"));
        assert_eq!(response.allowances[0].condition.as_deref(), Some("tight"));
    }

    #[test]
    fn divergent_models_keep_conservative_summary_and_per_model_breakdown() {
        let neon = parse_quota_items(&json!({
            "quotaItems": [{ "type": "TOKENS", "resetTime": RESET, "remainingPercentage": 99.9 }]
        }));
        let hydrogen = parse_quota_items(&json!({
            "quotaItems": [{ "type": "TOKENS", "resetTime": RESET }]
        }));
        let response = build_response(
            vec![
                ("gemini-4-neon".into(), neon),
                ("gemini-4-hydrogen".into(), hydrogen),
            ],
            None,
        );

        assert_eq!(response.allowances.len(), 1);
        assert_eq!(response.allowances[0].used_percent.as_deref(), Some("100"));
        assert_eq!(
            response.allowances[0].condition.as_deref(),
            Some("exhausted")
        );

        assert_eq!(response.models.len(), 2);
        assert_eq!(response.models[0].model, "gemini-4-hydrogen");
        assert_eq!(
            response.models[0].allowances[0].used_percent.as_deref(),
            Some("100")
        );
        assert_eq!(response.models[1].model, "gemini-4-neon");
        assert_eq!(
            response.models[1].allowances[0].used_percent.as_deref(),
            Some("0.1")
        );
    }

    #[test]
    fn non_token_type_and_invalid_percentages_handled_cleanly() {
        let payload = json!({
            "quotaItems": [
                { "type": "REQUESTS", "resetTime": RESET, "remainingPercentage": 60 },
                { "type": "TOKENS", "remainingPercentage": -1 },
                { "type": "TOKENS", "remainingPercentage": 101 }
            ]
        });
        let items = parse_quota_items(&payload);
        assert_eq!(items.len(), 1);
        let response = build_response(vec![("gemini-4-neon".into(), items)], None);
        assert_eq!(response.allowances[0].key, "allowance:requests");
        assert_eq!(response.allowances[0].label, "Monthly allowance (requests)");
        assert_eq!(response.allowances[0].used_percent.as_deref(), Some("40"));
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
