use std::collections::BTreeMap;

use serde_json::{Map, Value, json};
use stravia_vendor_common::account::first_account_label;
use stravia_vendor_common::common::plugin_error;
use stravia_vendor_common::plan::display_name;
use stravia_vendor_sdk::{
    AllowanceAmount, AllowanceBilling, AllowanceBillingKind, AllowanceBillingPeriod,
    AllowanceBillingPrice, AllowanceItem, AllowanceResponse, AllowanceVerification, ErrorKind,
    GuestHost, PluginError, ProviderSnapshot,
};

fn verification_response(
    account_label: Option<String>,
    plan_label: Option<String>,
    verification: AllowanceVerification,
) -> AllowanceResponse {
    AllowanceResponse {
        resets: None,
        reset_result: None,
        allowances: Vec::new(),
        models: Vec::new(),
        plan_label,
        account_label,
        billing: None,
        verification: Some(verification),
    }
}

fn require_business_quota(config: &Value) -> Result<(), PluginError> {
    let visible = config
        .pointer("/experimentConfig/experimentFlags")
        .and_then(Value::as_array)
        .is_some_and(|flags| {
            flags.iter().any(|flag| {
                flag.get("name").and_then(Value::as_str) == Some("enable-ge-baic-quota-visibility")
                    && flag.get("boolValue").and_then(Value::as_bool) == Some(true)
            })
        });
    if !visible {
        return Err(plugin_error(
            ErrorKind::Unsupported,
            "Quota visibility is not enabled for this Antigravity Business account",
        ));
    }
    Ok(())
}

/// Read upstream allowance windows. Business requires a live visibility grant;
/// permission errors propagate without personal-account verification or fallback.
pub(crate) fn execute(
    host: &GuestHost,
    provider: &ProviderSnapshot,
) -> Result<AllowanceResponse, PluginError> {
    let stored = |key: &str| provider.credentials.get(key).and_then(Value::as_str);
    if provider.channel == crate::BUSINESS_CHANNEL {
        require_business_quota(&crate::business::fetch_config(host, provider)?)?;
        let payload = crate::business::fetch_quota(host, provider)?;
        let mut response = parse(&payload).ok_or_else(|| {
            plugin_error(
                ErrorKind::upstream_unknown(),
                "Upstream Antigravity Business quota has no valid allowances or an unsupported shape",
            )
        })?;
        response.account_label = first_account_label([
            stored("email"),
            stored("name"),
            stored("organization_display_name"),
        ]);
        response.plan_label = stored("tier_display_name")
            .and_then(display_name)
            .or_else(|| stored("user_tier").and_then(display_name));
        return Ok(response);
    }
    let backend = crate::aicode::ApiBackend::from_provider(provider)?;
    let account_label = first_account_label([stored("email"), stored("name")]);
    if backend == crate::aicode::ApiBackend::Aicode {
        let payload = match crate::aicode::fetch_quota_status(host, provider) {
            Ok(payload) => payload,
            Err(failure) => {
                if failure.status.is_some_and(|status| {
                    crate::aicode::is_insufficient_scope(status, &failure.body)
                }) {
                    crate::aicode::record_scope_cooldown(chrono::Utc::now().timestamp_millis());
                    return Err(plugin_error(
                        ErrorKind::Auth,
                        "Antigravity AICode requires the auth/aicode OAuth scope; re-authorize the account",
                    ));
                }
                if let Some(status) = failure.status
                    && let Some(verification) =
                        crate::client::extract_verification_from_error_body(status, &failure.body)
                {
                    return Ok(verification_response(account_label, None, verification));
                }
                return Err(failure.error);
            }
        };
        let summary = payload.get("quotaSummary").unwrap_or(&payload);
        let mut response = parse(summary).ok_or_else(|| {
            plugin_error(
                ErrorKind::upstream_unknown(),
                "Upstream AICode quota summary has no valid allowances or an unsupported shape",
            )
        })?;
        response.account_label = account_label;
        if let Ok(license) = crate::aicode::fetch_licenses(host, provider) {
            response.plan_label = license.tier_display_name.as_deref().and_then(display_name);
            response.billing = billing_for_plan(response.plan_label.as_deref());
        }
        return Ok(response);
    }
    let project = crate::client::project(host, provider)?;
    let payload = match crate::client::post_json_detailed(
        host,
        provider,
        "retrieveUserQuotaSummary",
        &json!({"project": project}),
    ) {
        Ok(payload) => payload,
        Err(crate::client::DetailedHttpError::Http {
            status,
            body,
            error,
        }) => {
            if let Some(mut verification) =
                crate::client::extract_verification_from_error_body(status, &body)
            {
                let mut plan = None;
                if verification.url.is_none()
                    && let Ok(discovery) = crate::client::post_json(
                        host,
                        provider,
                        "loadCodeAssist",
                        &json!({"metadata":{"ideType":"ANTIGRAVITY"}}),
                    )
                {
                    plan = plan_label(&discovery);
                    if let Some(fallback) =
                        crate::client::extract_verification_from_load_code_assist(&discovery)
                    {
                        if fallback.url.is_some() {
                            verification.kind = fallback.kind;
                            verification.url = fallback.url;
                        }
                        if verification.learn_more_url.is_none() {
                            verification.learn_more_url = fallback.learn_more_url;
                        }
                    }
                }
                return Ok(verification_response(account_label, plan, verification));
            }
            return Err(error);
        }
        Err(crate::client::DetailedHttpError::Other(error)) => return Err(error),
    };
    let mut response = parse(&payload).ok_or_else(|| {
        plugin_error(
            ErrorKind::upstream_unknown(),
            "Upstream quota summary has no valid allowances or an unsupported shape",
        )
    })?;
    // 使用登录时取得的 Google 账号显示信息。
    response.account_label = account_label;
    // 等级只是附加展示信息，与 Command Code 的订阅查询一致：该请求失败时不让额度读取失败。
    let discovery = crate::client::post_json(
        host,
        provider,
        "loadCodeAssist",
        &json!({"metadata":{"ideType":"ANTIGRAVITY"}}),
    )
    .ok();
    if let Some(discovery) = discovery.as_ref() {
        crate::client::record_load_code_assist(discovery, None);
    }
    response.plan_label = discovery.as_ref().and_then(plan_label);
    response.billing = billing_for_plan(response.plan_label.as_deref());
    Ok(response)
}

/// `paidTier` 才是订阅（live 返回 `Google AI Pro`）；`currentTier` 只是产品名
/// `Antigravity`，免费档与付费档都叫它，登录时保存的 `tier` 也取自它，所以
/// 每次读取额度时重新发现；没有 `paidTier` 说明没有订阅，不展示等级。
fn plan_label(discovery: &Value) -> Option<String> {
    display_name(discovery.get("paidTier")?.get("name")?.as_str()?)
}

/// 订阅价格表。Google AI Pro 的月付标价来自 Google One：
/// https://one.google.com/about/plans?hl=en_US（2026-11-02 核对，$19.99/月）。
/// Google AI Ultra 目前有 $100 与 $200 两档，`paidTier.name` 都只写
/// `Google AI Ultra`，无法从等级名唯一确定价格，因此只标记订阅、不填金额：
/// https://antigravity.google/blog/changes-to-antigravity-plans/（2026-11-02 核对）。
/// 免费档没有 `paidTier`，不会进入这里。
fn billing_for_plan(plan: Option<&str>) -> Option<AllowanceBilling> {
    fn subscription(price: Option<(&str, &str)>) -> AllowanceBilling {
        AllowanceBilling {
            kind: AllowanceBillingKind::Subscription,
            period: Some(AllowanceBillingPeriod::Month),
            price: price.map(|(amount, currency)| AllowanceBillingPrice {
                amount: amount.into(),
                currency: currency.into(),
            }),
        }
    }
    match plan? {
        "Google AI Pro" => Some(subscription(Some(("19.99", "USD")))),
        "Google AI Ultra" => Some(subscription(None)),
        _ => None,
    }
}

fn text<'a>(object: &'a Map<String, Value>, key: &str) -> Option<Option<&'a str>> {
    match object.get(key) {
        None => Some(None),
        Some(value) => Some(Some(value.as_str()?.trim()).filter(|value| !value.is_empty())),
    }
}

fn parse(payload: &Value) -> Option<AllowanceResponse> {
    let object = payload.as_object()?;
    let mut items = BTreeMap::new();
    // 先读分组，重复的顶层 bucket 不会抹掉账号共享池的显示标签。
    if let Some(groups) = object.get("groups") {
        for group in groups.as_array()? {
            let group = group.as_object()?;
            let label = text(group, "displayName")?;
            if let Some(buckets) = group.get("buckets") {
                for bucket in buckets.as_array()? {
                    insert(&mut items, bucket, label)?;
                }
            }
        }
    }
    if let Some(buckets) = object.get("buckets") {
        for bucket in buckets.as_array()? {
            insert(&mut items, bucket, None)?;
        }
    }
    if !items
        .values()
        .any(|item: &AllowanceItem| item.used_percent.is_some() || item.remaining.is_some())
    {
        return None;
    }
    Some(AllowanceResponse {
        resets: None,
        reset_result: None,
        allowances: items.into_values().collect(),
        models: Vec::new(),
        plan_label: None,
        account_label: None,
        billing: None,
        verification: None,
    })
}

fn insert(
    items: &mut BTreeMap<String, AllowanceItem>,
    bucket: &Value,
    group: Option<&str>,
) -> Option<()> {
    let object = bucket.as_object()?;
    let id = text(object, "bucketId")?;
    let window = match text(object, "window")? {
        Some(window) => Some(window),
        None => text(object, "refreshWindowLabel")?,
    };
    let display = text(object, "displayName")?;
    let disabled = match object.get("disabled") {
        None => false,
        Some(value) => value.as_bool()?,
    };
    let fraction = match object.get("remainingFraction") {
        None => None,
        Some(value) => {
            let number = value.as_f64()?;
            if !number.is_finite() || !(0.0..=1.0).contains(&number) {
                return None;
            }
            Some(number)
        }
    };
    let amount = match object.get("remainingAmount") {
        None => None,
        Some(value) => {
            let number = if let Some(value) = value.as_str() {
                value.parse::<i64>().ok()?
            } else {
                value.as_i64()?
            };
            if number < 0 {
                return None;
            }
            Some(number)
        }
    };
    let reset = match object.get("resetTime") {
        None => None,
        Some(value) => Some(
            chrono::DateTime::parse_from_rfc3339(value.as_str()?)
                .ok()?
                .timestamp_millis(),
        ),
    };
    // 没有 fraction 不等于额度为零；仅 reset/window 也不是可用额度快照。
    if fraction.is_none() && amount.is_none() && !disabled {
        return Some(());
    }
    let key = match id {
        Some(id) => format!("bucket:{id}"),
        None => format!(
            "window:{}",
            serde_json::to_string(&(group.unwrap_or(""), window?)).ok()?
        ),
    };
    let name = display.or(window).or(id)?;
    let mut label = match group {
        Some(group) => format!("{group} / {name}"),
        None => name.to_owned(),
    };
    if let Some(window) = window
        && name != window
    {
        label.push_str(&format!(" ({window})"));
    }
    if disabled {
        label.push_str(" (disabled)");
    }
    // 百分比仅表示共享池使用率，不伪造 token 上限或货币单位。
    let used_percent = fraction.map(|fraction| decimal((1.0 - fraction) * 100.0));
    let condition = if disabled {
        None
    } else if fraction == Some(0.0) || (fraction.is_none() && amount == Some(0)) {
        Some("exhausted".into())
    } else {
        fraction.map(|fraction| {
            if fraction < 0.2 {
                "tight".into()
            } else {
                "normal".into()
            }
        })
    };
    let item = AllowanceItem {
        key: key.clone(),
        label,
        kind: "quota_window".into(),
        used: None,
        remaining: amount.map(|value| AllowanceAmount {
            value: value.to_string(),
            unit: "unknown".into(),
            currency: None,
        }),
        limit: None,
        used_percent,
        window_seconds: match window {
            Some("5h") => Some(5 * 60 * 60),
            Some("weekly") => Some(7 * 24 * 60 * 60),
            _ => None,
        },
        resets_at_unix_ms: reset,
        condition,
    };
    if let Some(existing) = items.get_mut(&key) {
        // 两处允许补齐省略值，但冲突不是可安全覆盖的成功快照。
        if existing.label.ends_with(" (disabled)") != disabled {
            return None;
        }
        merge(&mut existing.used_percent, item.used_percent, |a, b| a == b)?;
        merge(&mut existing.remaining, item.remaining, |a, b| {
            a.value == b.value && a.unit == b.unit && a.currency == b.currency
        })?;
        merge(
            &mut existing.resets_at_unix_ms,
            item.resets_at_unix_ms,
            |a, b| a == b,
        )?;
        merge(&mut existing.window_seconds, item.window_seconds, |a, b| {
            a == b
        })?;
        if !disabled {
            let used = existing
                .used_percent
                .as_deref()
                .and_then(|value| value.parse::<f64>().ok());
            let zero = existing
                .remaining
                .as_ref()
                .is_some_and(|value| value.value == "0");
            existing.condition = if used == Some(100.0) || (used.is_none() && zero) {
                Some("exhausted".into())
            } else {
                used.map(|used| {
                    if used > 80.0 {
                        "tight".into()
                    } else {
                        "normal".into()
                    }
                })
            };
        }
    } else {
        items.insert(key, item);
    }
    Some(())
}

fn merge<T>(
    target: &mut Option<T>,
    source: Option<T>,
    equal: impl FnOnce(&T, &T) -> bool,
) -> Option<()> {
    match (target.as_ref(), source) {
        (Some(existing), Some(source)) => {
            if !equal(existing, &source) {
                return None;
            }
        }
        (None, Some(source)) => *target = Some(source),
        _ => {}
    }
    Some(())
}

pub(crate) fn decimal(value: f64) -> String {
    // 上游 proto float 的百分比保留六位小数，避免 30.000000000000004 一类展示噪声。
    let formatted = format!("{value:.6}");
    // 极小的真实剩余额度不能因展示舍入变成耗尽，极小使用量也不能变成零。
    if (formatted == "100.000000" && value < 100.0) || (formatted == "0.000000" && value > 0.0) {
        return value.to_string();
    }
    formatted
        .trim_end_matches('0')
        .trim_end_matches('.')
        .to_owned()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn business_quota_requires_explicit_visibility_not_dark_launch() {
        let visibility = "enable-ge-baic-quota-visibility";
        for config in [
            json!({}),
            json!({"experimentConfig":{"experimentFlags":[
                {"name":"dark-launch-aicode-quota-status","boolValue":true},
                {"name":visibility,"boolValue":false}
            ]}}),
            json!({"experimentConfig":{"experimentFlags":[{"name":visibility,"boolValue":"true"}]}}),
        ] {
            assert!(matches!(
                require_business_quota(&config).unwrap_err().kind,
                ErrorKind::Unsupported
            ));
        }
        let config = json!({"experimentConfig":{"experimentFlags":[
            {"name":"unrelated","boolValue":false},
            {"name":visibility,"boolValue":true}
        ]}});
        require_business_quota(&config).unwrap();
    }

    #[test]
    fn plan_label_comes_from_paid_tier_not_the_product_named_current_tier() {
        let subscribed = json!({
            "currentTier": {"id": "free-tier", "name": "Antigravity"},
            "paidTier": {"id": "g1-pro-tier", "name": "Google AI Pro"}
        });
        assert_eq!(plan_label(&subscribed).as_deref(), Some("Google AI Pro"));
        let free = json!({"currentTier": {"id": "free-tier", "name": "Antigravity"}});
        assert_eq!(plan_label(&free), None);
        assert_eq!(plan_label(&json!({"paidTier": {"name": " "}})), None);
    }

    #[test]
    fn billing_prices_only_the_unambiguous_google_ai_plan() {
        let pro = billing_for_plan(Some("Google AI Pro")).unwrap();
        assert_eq!(pro.kind, AllowanceBillingKind::Subscription);
        assert_eq!(pro.period, Some(AllowanceBillingPeriod::Month));
        assert_eq!(
            pro.price,
            Some(AllowanceBillingPrice {
                amount: "19.99".into(),
                currency: "USD".into(),
            })
        );

        // 两档 Ultra 同名，等级名无法区分 $100 与 $200。
        let ultra = billing_for_plan(Some("Google AI Ultra")).unwrap();
        assert_eq!(ultra.kind, AllowanceBillingKind::Subscription);
        assert_eq!(ultra.period, Some(AllowanceBillingPeriod::Month));
        assert_eq!(ultra.price, None);

        assert_eq!(billing_for_plan(None), None);
        assert_eq!(billing_for_plan(Some("Antigravity")), None);
        assert_eq!(billing_for_plan(Some("Google AI Pro (student)")), None);
    }

    #[test]
    fn distinguishes_missing_zero_disabled_and_unknown_windows() {
        let result = parse(&json!({"groups": [{"displayName": "Shared pool", "buckets": [
            {"bucketId": "missing", "window": "5h"},
            {"bucketId": "zero", "window": "weekly", "remainingFraction": 0},
            {"bucketId": "disabled", "window": "5h", "remainingFraction": 0, "disabled": true},
            {"bucketId": "future", "window": "quarterly", "remainingAmount": "9223372036854775807"}
        ]}]})).unwrap();
        assert_eq!(result.allowances.len(), 3);
        assert!(
            !result
                .allowances
                .iter()
                .any(|item| item.key == "bucket:missing")
        );
        let zero = result
            .allowances
            .iter()
            .find(|item| item.key == "bucket:zero")
            .unwrap();
        assert_eq!(zero.used_percent.as_deref(), Some("100"));
        assert_eq!(zero.condition.as_deref(), Some("exhausted"));
        let disabled = result
            .allowances
            .iter()
            .find(|item| item.key == "bucket:disabled")
            .unwrap();
        assert_eq!(disabled.condition, None);
        let future = result
            .allowances
            .iter()
            .find(|item| item.key == "bucket:future")
            .unwrap();
        assert!(future.label.contains("Shared pool / quarterly"));
        assert_eq!(future.window_seconds, None);
        assert_eq!(future.used_percent, None);
        assert_eq!(
            future.remaining.as_ref().unwrap().value,
            "9223372036854775807"
        );
        assert_eq!(future.remaining.as_ref().unwrap().unit, "unknown");
        assert!(future.limit.is_none());
    }

    #[test]
    fn deduplicates_shared_buckets_and_preserves_precision_and_reset() {
        let bucket = json!({"bucketId": "gemini-5h", "window": "5h", "remainingFraction": 0.7, "resetTime": "2026-01-01T01:00:00+01:00"});
        let result = parse(&json!({"groups": [{"displayName": "Gemini", "buckets": [bucket.clone()]}], "buckets": [bucket]})).unwrap();
        assert_eq!(result.allowances.len(), 1);
        let item = &result.allowances[0];
        assert_eq!(item.label, "Gemini / 5h");
        assert_eq!(item.used_percent.as_deref(), Some("30"));
        assert_eq!(item.resets_at_unix_ms, Some(1767225600000));
        assert!(item.limit.is_none());
    }

    #[test]
    fn rejects_invalid_values_instead_of_clamping_or_empty_success() {
        for field in [
            json!({"remainingFraction": -0.1}),
            json!({"remainingFraction": 1.1}),
            json!({"remainingFraction": "NaN"}),
            json!({"remainingFraction": "Infinity"}),
            json!({"remainingFraction": null}),
            json!({"remainingFraction": 0.5, "resetTime": "invalid"}),
            json!({"remainingAmount": "9223372036854775808"}),
            json!({"remainingAmount": -1}),
        ] {
            let mut bucket = field.as_object().unwrap().clone();
            bucket.insert("bucketId".into(), json!("bad"));
            assert!(parse(&json!({"buckets": [bucket]})).is_none());
        }
        for payload in [
            json!({}),
            json!({"groups": {}}),
            json!({"buckets": []}),
            json!({"buckets": [{"bucketId": "x", "window": "weekly"}]}),
        ] {
            assert!(parse(&payload).is_none());
        }
        assert!(parse(&json!({"buckets": [{"bucketId": "same", "remainingFraction": 0.5}, {"bucketId": "same", "remainingFraction": 0.6}]})).is_none());
    }

    #[test]
    fn fraction_precedes_opaque_amount_and_rounding_does_not_exhaust() {
        let result = parse(&json!({"buckets": [
            {"bucketId": "fraction", "remainingFraction": 0.5, "remainingAmount": "0"},
            {"bucketId": "tiny", "remainingFraction": 0.000000001},
            {"bucketId": "tiny", "remainingFraction": 0.000000001}
        ]}))
        .unwrap();
        let fraction = result
            .allowances
            .iter()
            .find(|item| item.key == "bucket:fraction")
            .unwrap();
        assert_eq!(fraction.condition.as_deref(), Some("normal"));
        let tiny = result
            .allowances
            .iter()
            .find(|item| item.key == "bucket:tiny")
            .unwrap();
        assert_eq!(tiny.condition.as_deref(), Some("tight"));
        assert_ne!(tiny.used_percent.as_deref(), Some("100"));
    }
}
