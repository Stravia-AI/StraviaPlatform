//! Account quota / usage & connection check via Cursor `DashboardService` / `AiService`.

use serde_json::Value;
use stravia_protocol_contract::protocol::ir::AiErrorKind;
use stravia_vendor_sdk::{
    AllowanceAmount, AllowanceBilling, AllowanceBillingKind, AllowanceBillingPeriod,
    AllowanceBillingPrice, AllowanceItem, AllowanceRequest, AllowanceResponse,
    ConnectionCheckResponse, ConnectionCheckVerification, ErrorKind, GuestHost, PluginError,
    ProviderSnapshot, read_http_body,
};

use crate::{
    CURSOR_SHELL_CLIENT_VERSION, access_token, api_base_url, discovery, net_fields, proto,
    shell_net_options,
};

const MAX_PROTO_BODY: usize = 1024 * 1024;
const UNLIMITED_HARD_LIMIT_DOLLARS: i32 = 2_147_483_647;
const WEEKLY_WINDOW_SECONDS: u64 = 7 * 24 * 60 * 60;

pub(crate) fn execute(
    host: &GuestHost,
    provider: ProviderSnapshot,
    _request: AllowanceRequest,
) -> Result<AllowanceResponse, PluginError> {
    let token = access_token(&provider)?;
    let usage_req = dashboard_proto_request(
        &provider,
        token,
        "/aiserver.v1.DashboardService/GetCurrentPeriodUsage",
    );
    let response = host.http_start(usage_req, &dashboard_net_options())?;
    let status = response.status()?;
    let body = read_http_body(&response, MAX_PROTO_BODY)?;
    if !(200..300).contains(&status) {
        return Err(status_error(status, &body));
    }
    let period = proto::decode_current_period_usage(&body).map_err(|e| PluginError {
        kind: ErrorKind::InvalidResponse,
        message: format!("failed to decode Cursor GetCurrentPeriodUsage protobuf: {e}"),
        upstream_status: None,
    })?;
    let plan_info = fetch_plan_info(host, &provider, token);
    let hard_limit = fetch_hard_limit(host, &provider, token);
    let account_label = provider
        .credentials
        .get("email")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(ToOwned::to_owned);

    Ok(build_allowance_response(
        &period,
        plan_info.as_ref(),
        hard_limit.as_ref(),
        account_label,
    ))
}

/// 将 Cursor `DashboardService` 响应映射为 Stravia 额度快照，语义对齐官方 `grok 2.0.15`
/// (`toAccountUsageSummary`):
/// - 套餐内置额度只上报综合使用率 `used_percent`（优先 `total_percent_used`，缺失时回退
///   `included_spend / limit * 100`），不上报基础美元桶的 `used/remaining/limit`，避免 Pro
///   账户基础美元耗尽但赠送/弹性池仍有余量时被误判为耗尽。
/// - 周期与重置时间按 `PlanInfo.included_usage_period` 区分 `weekly` / `monthly` / `billing_cycle`。
/// - 额外用量（Pay-as-you-go）结合 `GetHardLimit` 与 `SpendLimitUsage` 判定，仅在开启且存在
///   固定个人上限时上报 `extra_usage`。
pub(crate) fn build_allowance_response(
    period: &proto::PeriodUsage,
    plan_info: Option<&proto::PlanInfo>,
    hard_limit: Option<&proto::HardLimit>,
    account_label: Option<String>,
) -> AllowanceResponse {
    let plan_label = plan_info
        .and_then(|info| info.plan_name.as_deref())
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(ToOwned::to_owned);
    let billing = billing_from_plan_info(plan_label.as_deref(), plan_info);
    let billing_cycle_end_ms = positive_ms(period.billing_cycle_end_ms);
    let billing_cycle_resets_at_ms = billing_cycle_end_ms
        .or_else(|| positive_ms(plan_info.and_then(|p| p.billing_cycle_end_ms)));
    let billing_cycle_window_seconds = period
        .billing_cycle_start_ms
        .zip(period.billing_cycle_end_ms)
        .and_then(|(start, end)| end.checked_sub(start))
        .filter(|diff_ms| *diff_ms > 0)
        .and_then(|diff_ms| u64::try_from(diff_ms / 1000).ok())
        .filter(|secs| *secs > 0);

    let mut allowances = Vec::new();
    if let Some(pu) = &period.plan_usage {
        let usage_period = plan_info
            .map(|p| p.included_usage_period)
            .unwrap_or(proto::IncludedUsagePeriod::Unspecified);
        let (key, label, window_seconds, resets_at_unix_ms) = match usage_period {
            proto::IncludedUsagePeriod::Weekly => (
                "weekly",
                "Weekly window",
                Some(WEEKLY_WINDOW_SECONDS),
                positive_ms(plan_info.and_then(|p| p.included_usage_resets_at_ms))
                    .or(billing_cycle_end_ms),
            ),
            proto::IncludedUsagePeriod::Monthly => (
                "monthly",
                "Monthly window",
                billing_cycle_window_seconds,
                billing_cycle_resets_at_ms,
            ),
            proto::IncludedUsagePeriod::Unspecified => (
                "billing_cycle",
                "Billing cycle",
                billing_cycle_window_seconds,
                billing_cycle_resets_at_ms,
            ),
        };
        let used_percent = included_used_percent(pu).map(format_used_percent);
        allowances.push(AllowanceItem {
            key: key.into(),
            label: label.into(),
            kind: "quota_window".into(),
            used: None,
            remaining: None,
            limit: None,
            used_percent,
            window_seconds,
            upstream_allowed: None,
            resets_at_unix_ms,
            condition: None,
        });
    }
    if let OnDemandMode::Fixed(limit_cents) =
        on_demand_limit(period.spend_limit_usage.as_ref(), hard_limit)
    {
        let used_cents = period
            .spend_limit_usage
            .as_ref()
            .and_then(|su| su.individual_used)
            .map(|v| i64::from(v.max(0)))
            .unwrap_or(0);
        let rem_cents = (limit_cents - used_cents).max(0);
        let pct = (used_cents as f64 / limit_cents as f64) * 100.0;
        allowances.push(AllowanceItem {
            key: "extra_usage".into(),
            label: "Extra usage".into(),
            kind: "balance".into(),
            used: Some(usd_amount_cents(used_cents)),
            remaining: Some(usd_amount_cents(rem_cents)),
            limit: Some(usd_amount_cents(limit_cents)),
            used_percent: Some(format_used_percent(pct)),
            window_seconds: None,
            upstream_allowed: None,
            resets_at_unix_ms: billing_cycle_resets_at_ms,
            condition: None,
        });
    }

    AllowanceResponse {
        resets: None,
        reset_result: None,
        allowances,
        models: Vec::new(),
        plan_label,
        account_label,
        billing,
        verification: None,
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum OnDemandMode {
    Disabled,
    Unavailable,
    Unlimited,
    NoPersonalLimit,
    Fixed(i64),
}

fn on_demand_limit(
    spend: Option<&proto::SpendLimitUsage>,
    hard_limit: Option<&proto::HardLimit>,
) -> OnDemandMode {
    let individual = spend.and_then(|s| s.individual_limit).map(|limit_cents| {
        if limit_cents > 0 {
            OnDemandMode::Fixed(i64::from(limit_cents))
        } else {
            OnDemandMode::Disabled
        }
    });
    if spend.and_then(|s| s.limit_type.as_deref()) == Some("team") {
        if let Some(mode) = individual {
            return mode;
        }
        if let Some(hl) = hard_limit {
            return if hl.no_usage_based_allowed || hl.hard_limit <= 0 {
                OnDemandMode::Disabled
            } else {
                OnDemandMode::NoPersonalLimit
            };
        }
        return if spend.and_then(|s| s.pooled_limit).unwrap_or(0) > 0 {
            OnDemandMode::NoPersonalLimit
        } else {
            OnDemandMode::Unavailable
        };
    }
    let Some(hl) = hard_limit else {
        return individual.unwrap_or(OnDemandMode::Unavailable);
    };
    if hl.no_usage_based_allowed {
        return OnDemandMode::Disabled;
    }
    if hl.hard_limit == UNLIMITED_HARD_LIMIT_DOLLARS {
        return OnDemandMode::Unlimited;
    }
    if hl.hard_limit > 0 {
        return OnDemandMode::Fixed(i64::from(hl.hard_limit).saturating_mul(100));
    }
    OnDemandMode::Disabled
}

fn included_used_percent(pu: &proto::PlanUsage) -> Option<f64> {
    if let Some(pct) = pu.total_percent_used {
        return pct.is_finite().then_some(pct);
    }
    if pu.limit > 0 {
        let pct = f64::from(pu.included_spend.max(0)) / f64::from(pu.limit) * 100.0;
        return pct.is_finite().then_some(pct);
    }
    None
}

fn format_used_percent(pct: f64) -> String {
    let clamped = pct.clamp(0.0, 100.0);
    let formatted = format!("{clamped:.6}");
    if clamped < 100.0 && formatted == "100.000000" {
        clamped.to_string()
    } else {
        formatted
            .trim_end_matches('0')
            .trim_end_matches('.')
            .to_owned()
    }
}

fn positive_ms(value: Option<i64>) -> Option<i64> {
    value.filter(|ms| *ms > 0)
}

pub(crate) fn connection_check(
    host: &GuestHost,
    provider: &ProviderSnapshot,
) -> Result<ConnectionCheckResponse, PluginError> {
    let req = discovery::available_models_request(provider)?;
    let response = host.http_start(req, &shell_net_options())?;
    let status = response.status()?;
    let body = read_http_body(&response, MAX_PROTO_BODY)?;
    if !(200..300).contains(&status) {
        return Err(status_error(status, &body));
    }
    let parsed: serde_json::Value = serde_json::from_slice(&body).map_err(|e| PluginError {
        kind: ErrorKind::InvalidResponse,
        message: format!("invalid Cursor connection check response: {e}"),
        upstream_status: None,
    })?;
    if !parsed.is_object() {
        return Err(PluginError {
            kind: ErrorKind::InvalidResponse,
            message: "invalid Cursor connection check payload".into(),
            upstream_status: None,
        });
    }
    Ok(ConnectionCheckResponse {
        verified: ConnectionCheckVerification::EndpointAndCredentials,
    })
}

fn usd_amount_cents(cents: i64) -> AllowanceAmount {
    let whole = cents / 100;
    let frac = (cents % 100).abs();
    AllowanceAmount {
        value: format!("{whole}.{frac:02}"),
        unit: "currency".into(),
        currency: Some("USD".into()),
    }
}

fn dashboard_net_options() -> stravia_vendor_sdk::net::Options {
    use stravia_vendor_sdk::net::Coding;

    crate::decoded_http_options(&[Coding::Gzip, Coding::Br])
}

fn dashboard_proto_request(
    provider: &ProviderSnapshot,
    token: &str,
    path: &str,
) -> stravia_vendor_sdk::net::Request {
    let url = format!("{}{path}", api_base_url(provider));
    let headers = vec![
        ("accept-encoding".into(), "gzip,br".into()),
        ("authorization".into(), format!("Bearer {token}")),
        ("connect-protocol-version".into(), "1".into()),
        ("connect-timeout-ms".into(), "10000".into()),
        ("content-type".into(), "application/proto".into()),
        ("user-agent".into(), "connect-es/1.6.1".into()),
        ("x-cursor-client-type".into(), "cli".into()),
        (
            "x-cursor-client-version".into(),
            CURSOR_SHELL_CLIENT_VERSION.into(),
        ),
    ];
    stravia_vendor_sdk::net::Request {
        method: "POST".into(),
        url,
        headers: net_fields(headers),
        body: Vec::new(),
    }
}

fn fetch_plan_info(
    host: &GuestHost,
    provider: &ProviderSnapshot,
    token: &str,
) -> Option<proto::PlanInfo> {
    let req = dashboard_proto_request(provider, token, "/aiserver.v1.DashboardService/GetPlanInfo");
    let response = host.http_start(req, &dashboard_net_options()).ok()?;
    let status = response.status().ok()?;
    if !(200..300).contains(&status) {
        return None;
    }
    let body = read_http_body(&response, MAX_PROTO_BODY).ok()?;
    proto::decode_plan_info(&body).ok()
}

fn fetch_hard_limit(
    host: &GuestHost,
    provider: &ProviderSnapshot,
    token: &str,
) -> Option<proto::HardLimit> {
    let req = dashboard_proto_request(
        provider,
        token,
        "/aiserver.v1.DashboardService/GetHardLimit",
    );
    let response = host.http_start(req, &dashboard_net_options()).ok()?;
    let status = response.status().ok()?;
    if !(200..300).contains(&status) {
        return None;
    }
    let body = read_http_body(&response, MAX_PROTO_BODY).ok()?;
    proto::decode_hard_limit(&body).ok()
}

fn billing_from_plan_info(
    plan: Option<&str>,
    info: Option<&proto::PlanInfo>,
) -> Option<AllowanceBilling> {
    let plan = plan?.trim();
    if plan.is_empty() {
        return None;
    }
    let price = info
        .and_then(|p| p.included_amount_cents)
        .filter(|v| *v > 0)
        .map(|cents| AllowanceBillingPrice {
            amount: format!("{:.2}", f64::from(cents) / 100.0),
            currency: "USD".into(),
        });
    if price.is_none() {
        let plan_lower = plan.to_ascii_lowercase();
        if plan_lower == "free"
            || plan_lower.starts_with("free ")
            || plan_lower.contains("trial")
            || info
                .and_then(|p| p.price.as_deref())
                .map(str::trim)
                .is_some_and(|p| p.eq_ignore_ascii_case("free"))
        {
            return None;
        }
    }
    Some(AllowanceBilling {
        kind: AllowanceBillingKind::Subscription,
        period: Some(AllowanceBillingPeriod::Month),
        price,
    })
}

fn status_error(status: u16, body: &[u8]) -> PluginError {
    let kind = match status {
        401 | 403 => ErrorKind::Auth,
        429 => ErrorKind::upstream(Some(AiErrorKind::RateLimitError), None),
        _ => ErrorKind::upstream(None, None),
    };
    PluginError {
        kind,
        message: format!(
            "Cursor usage request failed with status {status}: {}",
            String::from_utf8_lossy(body)
        ),
        upstream_status: Some(status),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn maps_free_plan_usage_to_quota_window_without_subscription_billing() {
        let period = proto::PeriodUsage {
            billing_cycle_start_ms: Some(1_796_468_010_497),
            billing_cycle_end_ms: Some(1_799_146_410_497),
            enabled: false,
            plan_usage: Some(proto::PlanUsage {
                total_spend: 1,
                included_spend: 0,
                bonus_spend: 1,
                remaining: 0,
                limit: 0,
                total_percent_used: Some(0.5),
            }),
            spend_limit_usage: Some(proto::SpendLimitUsage {
                individual_limit: Some(0),
                ..Default::default()
            }),
        };
        let plan_info = proto::PlanInfo {
            plan_name: Some("Free".into()),
            included_amount_cents: None,
            price: Some("Free".into()),
            billing_cycle_end_ms: Some(1_799_146_410_497),
            included_usage_period: proto::IncludedUsagePeriod::Unspecified,
            included_usage_resets_at_ms: None,
        };

        let response = build_allowance_response(&period, Some(&plan_info), None, None);
        assert_eq!(response.plan_label.as_deref(), Some("Free"));
        assert_eq!(response.billing, None);
        assert_eq!(response.allowances.len(), 1);
        let item = &response.allowances[0];
        assert_eq!(item.key, "billing_cycle");
        assert_eq!(item.label, "Billing cycle");
        assert_eq!(item.kind, "quota_window");
        assert!(item.used.is_none());
        assert!(item.remaining.is_none());
        assert!(item.limit.is_none());
        assert_eq!(item.used_percent.as_deref(), Some("0.5"));
        assert_eq!(item.window_seconds, Some(2_678_400));
        assert_eq!(item.resets_at_unix_ms, Some(1_799_146_410_497));
    }

    #[test]
    fn maps_pro_monthly_bonus_usage_without_base_dollar_exhaustion_and_with_hard_limit() {
        // 复现 Pro 真实场景：基础 $20 池 remaining=0，但含赠送池后综合 total_percent_used=95.03%
        let period = proto::PeriodUsage {
            billing_cycle_start_ms: Some(1_796_468_010_497),
            billing_cycle_end_ms: Some(1_799_146_410_497),
            enabled: true,
            plan_usage: Some(proto::PlanUsage {
                total_spend: 2500,
                included_spend: 2000,
                bonus_spend: 500,
                remaining: 0,
                limit: 2000,
                total_percent_used: Some(95.03),
            }),
            spend_limit_usage: Some(proto::SpendLimitUsage {
                individual_limit: Some(5000),
                individual_used: Some(1250),
                individual_remaining: Some(3750),
                ..Default::default()
            }),
        };
        let plan_info = proto::PlanInfo {
            plan_name: Some("Pro".into()),
            included_amount_cents: Some(2000),
            price: Some("$20/mo".into()),
            billing_cycle_end_ms: Some(1_799_146_410_497),
            included_usage_period: proto::IncludedUsagePeriod::Monthly,
            included_usage_resets_at_ms: None,
        };
        let hard_limit = proto::HardLimit {
            hard_limit: 50,
            no_usage_based_allowed: false,
        };

        let response = build_allowance_response(&period, Some(&plan_info), Some(&hard_limit), None);
        assert_eq!(response.plan_label.as_deref(), Some("Pro"));
        let billing = response.billing.expect("Pro subscription billing");
        assert_eq!(billing.kind, AllowanceBillingKind::Subscription);
        assert_eq!(billing.period, Some(AllowanceBillingPeriod::Month));
        assert_eq!(
            billing
                .price
                .as_ref()
                .map(|p| (p.amount.as_str(), p.currency.as_str())),
            Some(("20.00", "USD"))
        );
        assert_eq!(response.allowances.len(), 2);

        let monthly = &response.allowances[0];
        assert_eq!(monthly.key, "monthly");
        assert_eq!(monthly.label, "Monthly window");
        assert_eq!(monthly.kind, "quota_window");
        assert!(monthly.used.is_none());
        assert!(monthly.remaining.is_none());
        assert!(monthly.limit.is_none());
        assert_eq!(monthly.used_percent.as_deref(), Some("95.03"));
        assert_eq!(monthly.window_seconds, Some(2_678_400));
        assert_eq!(monthly.resets_at_unix_ms, Some(1_799_146_410_497));

        let extra = &response.allowances[1];
        assert_eq!(extra.key, "extra_usage");
        assert_eq!(extra.label, "Extra usage");
        assert_eq!(extra.kind, "balance");
        assert_eq!(extra.used.as_ref().map(|a| a.value.as_str()), Some("12.50"));
        assert_eq!(
            extra.remaining.as_ref().map(|a| a.value.as_str()),
            Some("37.50")
        );
        assert_eq!(
            extra.limit.as_ref().map(|a| a.value.as_str()),
            Some("50.00")
        );
        assert_eq!(extra.used_percent.as_deref(), Some("25"));
    }

    #[test]
    fn suppresses_extra_usage_when_hard_limit_disables_or_is_unlimited() {
        let period = proto::PeriodUsage {
            billing_cycle_start_ms: Some(1_796_468_010_497),
            billing_cycle_end_ms: Some(1_799_146_410_497),
            enabled: true,
            plan_usage: Some(proto::PlanUsage {
                included_spend: 2000,
                remaining: 0,
                limit: 2000,
                total_percent_used: Some(4.97),
                ..Default::default()
            }),
            // 即使 spend_limit_usage 残留历史 individual_limit，GetHardLimit 禁用后也不上报 extra_usage
            spend_limit_usage: Some(proto::SpendLimitUsage {
                individual_limit: Some(5000),
                individual_used: Some(5000),
                individual_remaining: Some(0),
                ..Default::default()
            }),
        };
        let plan_info = proto::PlanInfo {
            plan_name: Some("Pro".into()),
            included_amount_cents: Some(2000),
            included_usage_period: proto::IncludedUsagePeriod::Monthly,
            ..Default::default()
        };

        let disabled = proto::HardLimit {
            hard_limit: 50,
            no_usage_based_allowed: true,
        };
        let resp = build_allowance_response(&period, Some(&plan_info), Some(&disabled), None);
        assert_eq!(resp.allowances.len(), 1);
        assert_eq!(resp.allowances[0].key, "monthly");
        assert_eq!(resp.allowances[0].used_percent.as_deref(), Some("4.97"));

        let unlimited = proto::HardLimit {
            hard_limit: UNLIMITED_HARD_LIMIT_DOLLARS,
            no_usage_based_allowed: false,
        };
        let resp = build_allowance_response(&period, Some(&plan_info), Some(&unlimited), None);
        assert_eq!(resp.allowances.len(), 1);
    }

    #[test]
    fn maps_weekly_period_reset_and_preserves_sub_100_percent_without_rounding_to_100() {
        let weekly_reset = 1_797_072_810_497;
        let cycle_end = 1_799_146_410_497;
        let period = proto::PeriodUsage {
            billing_cycle_start_ms: Some(1_796_468_010_497),
            billing_cycle_end_ms: Some(cycle_end),
            enabled: true,
            plan_usage: Some(proto::PlanUsage {
                included_spend: 2000,
                remaining: 0,
                limit: 2000,
                total_percent_used: Some(99.996),
                ..Default::default()
            }),
            spend_limit_usage: None,
        };
        let plan_info = proto::PlanInfo {
            plan_name: Some("Pro".into()),
            included_amount_cents: Some(2000),
            billing_cycle_end_ms: Some(cycle_end),
            included_usage_period: proto::IncludedUsagePeriod::Weekly,
            included_usage_resets_at_ms: Some(weekly_reset),
            ..Default::default()
        };

        let response = build_allowance_response(&period, Some(&plan_info), None, None);
        assert_eq!(response.allowances.len(), 1);
        let weekly = &response.allowances[0];
        assert_eq!(weekly.key, "weekly");
        assert_eq!(weekly.label, "Weekly window");
        assert_eq!(weekly.window_seconds, Some(WEEKLY_WINDOW_SECONDS));
        assert_eq!(weekly.resets_at_unix_ms, Some(weekly_reset));
        assert_eq!(weekly.used_percent.as_deref(), Some("99.996"));
        // 极端接近 100% 时仍保留 < 100 的精确串，避免 Core 误判 Exhausted
        let near_100 = format_used_percent(99.9999999);
        assert!(near_100.parse::<f64>().unwrap() < 100.0);
    }

    #[test]
    fn falls_back_to_included_spend_ratio_and_positive_reset_candidate() {
        let period = proto::PeriodUsage {
            billing_cycle_start_ms: Some(1_796_468_010_497),
            billing_cycle_end_ms: Some(0),
            enabled: true,
            plan_usage: Some(proto::PlanUsage {
                included_spend: 1500,
                remaining: 500,
                limit: 2000,
                total_percent_used: None,
                ..Default::default()
            }),
            spend_limit_usage: Some(proto::SpendLimitUsage {
                pooled_limit: Some(100_000),
                limit_type: Some("team".into()),
                ..Default::default()
            }),
        };
        let plan_info = proto::PlanInfo {
            plan_name: Some("Pro".into()),
            billing_cycle_end_ms: Some(1_799_146_410_497),
            included_usage_period: proto::IncludedUsagePeriod::Monthly,
            ..Default::default()
        };

        let response = build_allowance_response(&period, Some(&plan_info), None, None);
        // team 共享池无个人限额时不造出空上限的 extra_usage
        assert_eq!(response.allowances.len(), 1);
        let monthly = &response.allowances[0];
        assert_eq!(monthly.used_percent.as_deref(), Some("75"));
        assert_eq!(monthly.resets_at_unix_ms, Some(1_799_146_410_497));
    }

    #[test]
    fn filters_non_finite_percent_and_keeps_enterprise_subscription_without_price() {
        let period = proto::PeriodUsage {
            billing_cycle_start_ms: None,
            billing_cycle_end_ms: None,
            enabled: true,
            plan_usage: Some(proto::PlanUsage {
                total_percent_used: Some(f64::NAN),
                ..Default::default()
            }),
            spend_limit_usage: None,
        };
        let plan_info = proto::PlanInfo {
            plan_name: Some("Enterprise".into()),
            included_amount_cents: None,
            price: None,
            billing_cycle_end_ms: None,
            included_usage_period: proto::IncludedUsagePeriod::Unspecified,
            included_usage_resets_at_ms: None,
        };

        let response = build_allowance_response(&period, Some(&plan_info), None, None);
        assert_eq!(response.allowances[0].used_percent, None);
        let billing = response.billing.expect("Enterprise subscription");
        assert_eq!(billing.kind, AllowanceBillingKind::Subscription);
        assert_eq!(billing.price, None);
    }
}
