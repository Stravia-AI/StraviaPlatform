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
        account_label,
    ))
}

pub(crate) fn build_allowance_response(
    period: &proto::PeriodUsage,
    plan_info: Option<&proto::PlanInfo>,
    account_label: Option<String>,
) -> AllowanceResponse {
    let plan_label = plan_info
        .and_then(|info| info.plan_name.as_deref())
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(ToOwned::to_owned);
    let billing = billing_from_plan_info(plan_label.as_deref(), plan_info);
    let resets_at_unix_ms = period
        .billing_cycle_end_ms
        .or_else(|| plan_info.and_then(|p| p.included_usage_resets_at_ms))
        .or_else(|| plan_info.and_then(|p| p.billing_cycle_end_ms))
        .filter(|ms| *ms > 0);
    let window_seconds = period
        .billing_cycle_start_ms
        .zip(period.billing_cycle_end_ms)
        .and_then(|(start, end)| end.checked_sub(start))
        .filter(|diff_ms| *diff_ms > 0)
        .and_then(|diff_ms| u64::try_from(diff_ms / 1000).ok())
        .filter(|secs| *secs > 0);

    let mut allowances = Vec::new();
    if let Some(pu) = &period.plan_usage {
        let (used, remaining, limit) = if pu.limit > 0 {
            let used_cents = pu.included_spend.max(0);
            let rem_cents = if pu.remaining > 0 {
                pu.remaining
            } else {
                (pu.limit - used_cents).max(0)
            };
            (
                Some(usd_amount(used_cents)),
                Some(usd_amount(rem_cents)),
                Some(usd_amount(pu.limit)),
            )
        } else {
            (None, None, None)
        };
        let used_percent = pu
            .total_percent_used
            .filter(|pct| pct.is_finite())
            .map(|pct| format!("{:.2}", pct.clamp(0.0, 100.0)));
        allowances.push(AllowanceItem {
            key: "billing_cycle".into(),
            label: "Billing cycle".into(),
            kind: "quota_window".into(),
            used,
            remaining,
            limit,
            used_percent,
            window_seconds,
            resets_at_unix_ms,
            condition: None,
        });
    }
    if let Some(su) = &period.spend_limit_usage
        && let Some(limit_cents) = su.individual_limit.filter(|v| *v > 0)
    {
        let used_cents = su.individual_used.unwrap_or(0).max(0);
        let rem_cents = su
            .individual_remaining
            .unwrap_or_else(|| (limit_cents - used_cents).max(0))
            .max(0);
        let pct = (f64::from(used_cents) / f64::from(limit_cents) * 100.0).clamp(0.0, 100.0);
        allowances.push(AllowanceItem {
            key: "extra_usage".into(),
            label: "Extra usage".into(),
            kind: "balance".into(),
            used: Some(usd_amount(used_cents)),
            remaining: Some(usd_amount(rem_cents)),
            limit: Some(usd_amount(limit_cents)),
            used_percent: Some(format!("{pct:.2}")),
            window_seconds: None,
            resets_at_unix_ms,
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

fn usd_amount(cents: i32) -> AllowanceAmount {
    AllowanceAmount {
        value: format!("{:.2}", f64::from(cents) / 100.0),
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
                individual_used: None,
                individual_remaining: None,
            }),
        };
        let plan_info = proto::PlanInfo {
            plan_name: Some("Free".into()),
            included_amount_cents: None,
            price: Some("Free".into()),
            billing_cycle_end_ms: Some(1_799_146_410_497),
            included_usage_resets_at_ms: None,
        };

        let response = build_allowance_response(&period, Some(&plan_info), None);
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
        assert_eq!(item.used_percent.as_deref(), Some("0.50"));
        assert_eq!(item.window_seconds, Some(2_678_400));
        assert_eq!(item.resets_at_unix_ms, Some(1_799_146_410_497));
    }

    #[test]
    fn maps_pro_plan_and_spend_limit_to_canonical_allowance_kinds() {
        let period = proto::PeriodUsage {
            billing_cycle_start_ms: Some(1_796_468_010_497),
            billing_cycle_end_ms: Some(1_799_146_410_497),
            enabled: true,
            plan_usage: Some(proto::PlanUsage {
                total_spend: 500,
                included_spend: 500,
                bonus_spend: 0,
                remaining: 1500,
                limit: 2000,
                total_percent_used: Some(25.0),
            }),
            spend_limit_usage: Some(proto::SpendLimitUsage {
                individual_limit: Some(5000),
                individual_used: Some(1250),
                individual_remaining: Some(3750),
            }),
        };
        let plan_info = proto::PlanInfo {
            plan_name: Some("Pro".into()),
            included_amount_cents: Some(2000),
            price: Some("$20/mo".into()),
            billing_cycle_end_ms: Some(1_799_146_410_497),
            included_usage_resets_at_ms: None,
        };

        let response = build_allowance_response(&period, Some(&plan_info), None);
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

        let cycle = &response.allowances[0];
        assert_eq!(cycle.key, "billing_cycle");
        assert_eq!(cycle.kind, "quota_window");
        assert_eq!(cycle.used.as_ref().map(|a| a.value.as_str()), Some("5.00"));
        assert_eq!(
            cycle.remaining.as_ref().map(|a| a.value.as_str()),
            Some("15.00")
        );
        assert_eq!(
            cycle.limit.as_ref().map(|a| a.value.as_str()),
            Some("20.00")
        );
        assert_eq!(cycle.used_percent.as_deref(), Some("25.00"));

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
        assert_eq!(extra.used_percent.as_deref(), Some("25.00"));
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
            included_usage_resets_at_ms: None,
        };

        let response = build_allowance_response(&period, Some(&plan_info), None);
        assert_eq!(response.allowances[0].used_percent, None);
        let billing = response.billing.expect("Enterprise subscription");
        assert_eq!(billing.kind, AllowanceBillingKind::Subscription);
        assert_eq!(billing.price, None);
    }
}
