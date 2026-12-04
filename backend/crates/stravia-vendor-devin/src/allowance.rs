use serde_json::Value;
use stravia_vendor_common::account::first_account_label;
use stravia_vendor_common::connection_check;
use stravia_vendor_sdk::{
    AllowanceAmount, AllowanceBilling, AllowanceBillingKind, AllowanceBillingPeriod,
    AllowanceBillingPrice, AllowanceItem, AllowanceRequest, AllowanceResponse,
    ConnectionCheckResponse, ConnectionCheckVerification, ErrorKind, GuestHost, PluginError,
    ProviderSnapshot, read_http_body,
};

use crate::codec::devin_connect::proto::{ProtoField, parse_fields};
use crate::codec::devin_connect::{
    DevinClientPlatform, encode_client_metadata_request_with_platform,
};

const GET_USER_STATUS_PATH: &str = "/exa.seat_management_pb.SeatManagementService/GetUserStatus";
const MAX_RESPONSE_BYTES: usize = 1024 * 1024;

pub(crate) fn execute(
    host: &GuestHost,
    provider: ProviderSnapshot,
    _request: AllowanceRequest,
) -> Result<AllowanceResponse, PluginError> {
    let body = fetch_user_status(host, &provider)?;
    parse_response(&body).map_err(|()| {
        error(
            ErrorKind::upstream_unknown(),
            "Devin GetUserStatus returned invalid protobuf",
        )
    })
}

/// An authenticated read of the current seat/user. The connection check only
/// validates its protobuf envelope; it must not materialize quota or account UI.
pub(crate) fn check(
    host: &GuestHost,
    provider: &ProviderSnapshot,
) -> Result<ConnectionCheckResponse, PluginError> {
    let body = fetch_user_status(host, provider)?;
    let top = parse_fields(&body).map_err(|_| {
        connection_check::invalid_response("Devin GetUserStatus returned invalid protobuf")
    })?;
    let user = top
        .iter()
        .find(|field| field.number == 1 && field.wire_type == 2)
        .ok_or_else(|| {
            connection_check::invalid_response("Devin GetUserStatus response omitted user status")
        })?;
    parse_fields(user.bytes).map_err(|_| {
        connection_check::invalid_response("Devin GetUserStatus user status is malformed")
    })?;
    Ok(ConnectionCheckResponse {
        verified: ConnectionCheckVerification::Credentials,
    })
}

fn fetch_user_status(
    host: &GuestHost,
    provider: &ProviderSnapshot,
) -> Result<Vec<u8>, PluginError> {
    let credential = session_token(provider)?;
    let platform = client_platform(provider)?;
    let response = host.http_start(
        stravia_vendor_sdk::net::Request {
            method: "POST".into(),
            url: endpoint(provider, GET_USER_STATUS_PATH),
            headers: crate::net_fields(vec![
                (
                    "authorization".into(),
                    format!("Basic {credential}-{credential}"),
                ),
                ("content-type".into(), "application/proto".into()),
                ("connect-protocol-version".into(), "1".into()),
                ("accept".into(), "*/*".into()),
                ("accept-encoding".into(), "gzip".into()),
            ]),
            body: encode_client_metadata_request_with_platform(
                credential,
                false,
                platform,
                &crate::fingerprint(provider, credential)?,
            ),
        },
        &crate::net_options(),
    )?;
    let status = response.status()?;
    if !(200..300).contains(&status) {
        return Err(PluginError {
            kind: match status {
                401 | 403 => ErrorKind::Auth,
                _ => ErrorKind::upstream_unknown(),
            },
            message: format!("Devin GetUserStatus returned HTTP {status}"),
            upstream_status: Some(status),
        });
    }
    read_http_body(&response, MAX_RESPONSE_BYTES)
}

fn parse_response(body: &[u8]) -> Result<AllowanceResponse, ()> {
    fn message<'a>(fields: &'a [ProtoField<'a>], number: u32) -> Option<Vec<ProtoField<'a>>> {
        let field = fields
            .iter()
            .find(|field| field.number == number && field.wire_type == 2)?;
        parse_fields(field.bytes).ok()
    }
    fn varint(fields: &[ProtoField<'_>], number: u32) -> Option<u64> {
        fields
            .iter()
            .find(|field| field.number == number && field.wire_type == 0)
            .map(|field| field.scalar)
    }
    fn string(fields: &[ProtoField<'_>], number: u32) -> Option<String> {
        let field = fields
            .iter()
            .find(|field| field.number == number && field.wire_type == 2)?;
        let value = std::str::from_utf8(field.bytes).ok()?.trim();
        (!value.is_empty()).then(|| value.to_owned())
    }

    let top = parse_fields(body).map_err(|_| ())?;
    let mut plan_label = message(&top, 2).and_then(|inner| string(&inner, 2));
    let user_status = message(&top, 1);
    // UserStatus #7 是登录邮箱（live GetUserStatus 验证）；#5 是令牌类字符串，
    // #33.#8 是组织名，二者都不能当账号标识。
    let account_label = first_account_label([user_status
        .as_ref()
        .and_then(|user| string(user, 7))
        .as_deref()]);
    let user = user_status.unwrap_or_else(|| top.clone());
    let used_prompt = varint(&user, 28);
    let used_flow = varint(&user, 29);
    let mut allowances = Vec::new();
    if let Some(status) = message(&user, 13) {
        for (key, percent_field, reset_field, seconds) in
            [("daily", 14, 17, 86_400), ("weekly", 15, 18, 604_800)]
        {
            let reset = varint(&status, reset_field);
            // Proto3 omits zero remaining percentages. A nonzero reset confirms
            // the window exists; without either field, do not invent a quota.
            let remaining = varint(&status, percent_field)
                .or_else(|| reset.filter(|value| *value > 0).map(|_| 0));
            if let Some(remaining) = remaining {
                let mut allowance = item(key, window_label(key), "quota_window");
                set_percent(&mut allowance, Some((100.0 - remaining as f64).max(0.0)));
                allowance.window_seconds = Some(seconds);
                allowance.resets_at_unix_ms = reset
                    .and_then(|value| value.checked_mul(1000))
                    .and_then(|value| i64::try_from(value).ok());
                allowances.push(allowance);
            }
        }
        if let Some(info) = message(&status, 1) {
            if let Some(name) = string(&info, 2) {
                plan_label = Some(name);
            } else if let Some(tier) = varint(&info, 1) {
                plan_label = Some(tier_label(tier).into());
            }
            let finite = |value: Option<u64>| value.filter(|value| *value != u64::MAX);
            if let Some(allowance) = credit_window(
                "prompt_credits",
                "Prompt credits",
                used_prompt,
                finite(varint(&info, 12)),
            ) {
                allowances.push(allowance);
            }
            if let Some(allowance) = credit_window(
                "flow_credits",
                "Flow credits",
                used_flow,
                finite(varint(&info, 13)),
            ) {
                allowances.push(allowance);
            }
        }
        // PlanStatus #16 is a signed int64 micro-dollar balance. Protobuf
        // exposes its two's-complement varint as u64, so reinterpret it before
        // conversion or an overdrawn account becomes a phantom ~1.8e13 USD.
        if let Some(balance_micro) = varint(&status, 16) {
            let mut allowance = item("balance_usd", "Balance", "balance");
            allowance.remaining = Some(amount(
                balance_micro as i64 as f64 / 1e6,
                "currency",
                Some("USD"),
            ));
            allowances.push(allowance);
        }
    } else {
        for (key, label, used) in [
            ("prompt_credits", "Prompt credits", used_prompt),
            ("flow_credits", "Flow credits", used_flow),
        ] {
            if let Some(used) = used {
                let mut allowance = item(key, label, "quota_window");
                allowance.used = Some(amount(used as f64, "credits", None));
                allowances.push(allowance);
            }
        }
    }
    if plan_label.is_none() && allowances.is_empty() {
        return Err(());
    }
    for allowance in &mut allowances {
        allowance.condition = condition(allowance);
    }
    let billing = billing_for_plan(plan_label.as_deref());
    Ok(AllowanceResponse {
        resets: None,
        reset_result: None,
        allowances,
        models: Vec::new(),
        plan_label,
        account_label,
        billing,
        verification: None,
    })
}

fn credit_window(
    key: &str,
    label: &str,
    used: Option<u64>,
    limit: Option<u64>,
) -> Option<AllowanceItem> {
    if used.is_none() && limit.is_none() {
        return None;
    }
    let mut allowance = item(key, label, "quota_window");
    allowance.used = used.map(|value| amount(value as f64, "credits", None));
    allowance.limit = limit.map(|value| amount(value as f64, "credits", None));
    if let (Some(used), Some(limit)) = (used, limit) {
        allowance.remaining = Some(amount(limit.saturating_sub(used) as f64, "credits", None));
        if limit > 0 {
            set_percent(&mut allowance, Some(used as f64 / limit as f64 * 100.0));
        }
    }
    Some(allowance)
}

fn item(key: impl Into<String>, label: impl Into<String>, kind: &str) -> AllowanceItem {
    AllowanceItem {
        key: key.into(),
        label: label.into(),
        kind: kind.into(),
        used: None,
        remaining: None,
        limit: None,
        used_percent: None,
        window_seconds: None,
        resets_at_unix_ms: None,
        condition: None,
    }
}

fn amount(value: f64, unit: &str, currency: Option<&str>) -> AllowanceAmount {
    AllowanceAmount {
        value: value.to_string(),
        unit: unit.into(),
        currency: currency.map(str::to_owned),
    }
}

fn set_percent(item: &mut AllowanceItem, value: Option<f64>) {
    item.used_percent = value.map(|value| value.to_string());
}

fn condition(item: &AllowanceItem) -> Option<String> {
    let used = item
        .used_percent
        .as_deref()
        .and_then(|value| value.parse::<f64>().ok());
    let remaining = item
        .remaining
        .as_ref()
        .and_then(|value| value.value.parse::<f64>().ok());
    if used.is_some_and(|value| value.is_finite() && value >= 100.0)
        || remaining.is_some_and(|value| value.is_finite() && value <= 0.0)
    {
        return Some("exhausted".into());
    }
    let remaining_percent = used
        .filter(|value| value.is_finite())
        .map(|value| 100.0 - value)
        .or_else(|| {
            let limit = item.limit.as_ref()?.value.parse::<f64>().ok()?;
            let remaining = remaining?;
            (limit.is_finite() && remaining.is_finite() && limit > 0.0)
                .then_some(remaining / limit * 100.0)
        })?;
    Some(
        if remaining_percent < 20.0 {
            "tight"
        } else {
            "normal"
        }
        .into(),
    )
}

fn window_label(key: &str) -> &'static str {
    match key {
        "daily" => "Daily window",
        "weekly" => "Weekly window",
        _ => "Quota window",
    }
}

/// Devin/Windsurf 订阅价格表。官方定价页 https://devin.ai/pricing
/// （windsurf.com/pricing 现跳转到这里，2026-11-02 核对）列出 Pro $20/月、
/// Max $200/月；Teams 是 $80/月团队费加 $40/月每个完整开发者席位，Enterprise
/// 需联系销售，都没有单一账号价格。`Pro Ultimate`/`Teams Ultimate` 已不在
/// 当前定价页，也不填金额。
fn billing_for_plan(plan: Option<&str>) -> Option<AllowanceBilling> {
    fn subscription(price: Option<&str>) -> AllowanceBilling {
        AllowanceBilling {
            kind: AllowanceBillingKind::Subscription,
            period: Some(AllowanceBillingPeriod::Month),
            price: price.map(|amount| AllowanceBillingPrice {
                amount: amount.into(),
                currency: "USD".into(),
            }),
        }
    }
    match plan? {
        "Pro" | "Devin Pro" => Some(subscription(Some("20"))),
        "Max" | "Devin Max" => Some(subscription(Some("200"))),
        // 按席位/团队的方案、已下架的旧等级与定制企业方案没有单一账号价格。
        "Pro Ultimate"
        | "Teams"
        | "Teams Ultimate"
        | "Devin Teams"
        | "Devin Teams V2"
        | "Enterprise (SaaS)"
        | "Enterprise (Self-Serve)"
        | "Enterprise (SaaS Pooled)"
        | "Devin Enterprise"
        | "Hybrid"
        | "Enterprise (Self-Hosted)" => Some(subscription(None)),
        // 免费、试用与未知等级不下结论。
        _ => None,
    }
}

fn tier_label(tier: u64) -> &'static str {
    match tier {
        1 => "Teams",
        2 => "Pro",
        3 => "Enterprise (SaaS)",
        4 => "Hybrid",
        5 => "Enterprise (Self-Hosted)",
        7 => "Teams Ultimate",
        8 => "Pro Ultimate",
        9 => "Trial",
        10 => "Enterprise (Self-Serve)",
        11 => "Enterprise (SaaS Pooled)",
        12 => "Devin Enterprise",
        14 => "Devin Teams",
        15 => "Devin Teams V2",
        16 => "Devin Pro",
        17 => "Devin Max",
        18 => "Max",
        19 => "Devin Free",
        20 => "Devin Trial",
        _ => "Unknown",
    }
}

fn client_platform(provider: &ProviderSnapshot) -> Result<DevinClientPlatform, PluginError> {
    match provider
        .operation_metadata
        .get("host_platform")
        .and_then(Value::as_str)
    {
        Some("windows") => Ok(DevinClientPlatform::Windows),
        Some("macos") => Ok(DevinClientPlatform::Mac),
        Some("linux") => Ok(DevinClientPlatform::Linux),
        Some(_) => Err(error(
            ErrorKind::Invalid,
            "operation metadata contains an unsupported host_platform",
        )),
        None => Err(error(
            ErrorKind::Invalid,
            "operation metadata is missing host_platform",
        )),
    }
}

fn session_token(provider: &ProviderSnapshot) -> Result<&str, PluginError> {
    [
        "session_token",
        "sessionToken",
        "access_token",
        "accessToken",
        "api_key",
        "apiKey",
        "windsurf_api_key",
        "windsurfApiKey",
        "token",
    ]
    .into_iter()
    .find_map(|key| provider.credentials.get(key).and_then(Value::as_str))
    .map(str::trim)
    .filter(|value| !value.is_empty())
    .ok_or_else(|| error(ErrorKind::Auth, "Devin session token is missing"))
}

fn endpoint(provider: &ProviderSnapshot, path: &str) -> String {
    let base = provider.base_url.trim();
    let base = if base.is_empty() {
        "https://server.codeium.com"
    } else {
        base
    };
    format!("{}{path}", base.trim_end_matches('/'))
}

fn error(kind: ErrorKind, message: impl Into<String>) -> PluginError {
    PluginError {
        kind,
        message: message.into(),
        upstream_status: None,
    }
}

#[cfg(test)]
mod tests {
    use super::{billing_for_plan, parse_response};
    use crate::codec::devin_connect::proto::{
        write_message_field, write_string_field, write_varint_field,
    };
    use stravia_vendor_sdk::{
        AllowanceBilling, AllowanceBillingKind, AllowanceBillingPeriod, AllowanceBillingPrice,
        AllowanceResponse,
    };

    fn response_with_plan(plan: Option<&str>, tier: Option<u64>) -> AllowanceResponse {
        let mut plan_info = Vec::new();
        if let Some(plan) = plan {
            write_string_field(&mut plan_info, 2, plan);
        }
        if let Some(tier) = tier {
            write_varint_field(&mut plan_info, 1, tier);
        }
        let mut plan_status = Vec::new();
        write_message_field(&mut plan_status, 1, &plan_info);
        let mut user_status = Vec::new();
        write_message_field(&mut user_status, 13, &plan_status);
        let mut body = Vec::new();
        write_message_field(&mut body, 1, &user_status);
        parse_response(&body).expect("plan label should be enough to parse")
    }

    #[test]
    fn billing_prices_only_the_plans_with_one_published_usd_price() {
        for (plan, amount) in [
            ("Pro", "20"),
            ("Devin Pro", "20"),
            ("Max", "200"),
            ("Devin Max", "200"),
        ] {
            let parsed = response_with_plan(Some(plan), None);
            assert_eq!(parsed.plan_label.as_deref(), Some(plan));
            assert_eq!(
                parsed.billing,
                Some(AllowanceBilling {
                    kind: AllowanceBillingKind::Subscription,
                    period: Some(AllowanceBillingPeriod::Month),
                    price: Some(AllowanceBillingPrice {
                        amount: amount.into(),
                        currency: "USD".into(),
                    }),
                })
            );
        }
        // 只有等级枚举、没有 plan_name 时，tier_label 产出的标识同样命中价格表。
        let parsed = response_with_plan(None, Some(16));
        assert_eq!(parsed.plan_label.as_deref(), Some("Devin Pro"));
        assert_eq!(
            parsed
                .billing
                .and_then(|billing| billing.price)
                .map(|price| price.amount),
            Some("20".into())
        );
    }

    #[test]
    fn team_and_legacy_plans_are_subscriptions_without_a_price() {
        for plan in [
            "Pro Ultimate",
            "Teams",
            "Teams Ultimate",
            "Devin Teams",
            "Devin Teams V2",
            "Devin Enterprise",
            "Enterprise (SaaS)",
            "Enterprise (Self-Serve)",
            "Enterprise (SaaS Pooled)",
            "Hybrid",
            "Enterprise (Self-Hosted)",
        ] {
            let billing = response_with_plan(Some(plan), None).billing.unwrap();
            assert_eq!(billing.kind, AllowanceBillingKind::Subscription, "{plan}");
            assert_eq!(
                billing.period,
                Some(AllowanceBillingPeriod::Month),
                "{plan}"
            );
            assert_eq!(billing.price, None, "{plan}");
        }
    }

    #[test]
    fn free_trial_and_unknown_plans_have_no_billing() {
        for plan in ["Devin Free", "Devin Trial", "Trial", "Unknown"] {
            assert_eq!(response_with_plan(Some(plan), None).billing, None, "{plan}");
        }
        assert_eq!(billing_for_plan(None), None);
    }

    #[test]
    fn reports_exhausted_windows_when_zero_remaining_percent_is_omitted() {
        for (key, reset_field, window_seconds, other_percent_field) in
            [("daily", 17, 86_400, 15), ("weekly", 18, 604_800, 14)]
        {
            let mut plan_status = Vec::new();
            write_varint_field(&mut plan_status, reset_field, 2_000_000_000);
            write_varint_field(&mut plan_status, other_percent_field, 33);
            let mut user_status = Vec::new();
            write_message_field(&mut user_status, 13, &plan_status);
            let mut body = Vec::new();
            write_message_field(&mut body, 1, &user_status);

            let parsed = parse_response(&body).expect("exhausted quota should parse");
            let allowance = parsed
                .allowances
                .iter()
                .find(|allowance| allowance.key == key)
                .expect("exhausted quota window should remain visible");
            assert_eq!(allowance.used_percent.as_deref(), Some("100"));
            assert_eq!(allowance.condition.as_deref(), Some("exhausted"));
            assert_eq!(allowance.window_seconds, Some(window_seconds));
            assert_eq!(allowance.resets_at_unix_ms, Some(2_000_000_000_000));
        }
    }

    #[test]
    fn reports_explicit_zero_remaining_without_a_reset() {
        for (key, percent_field) in [("daily", 14), ("weekly", 15)] {
            let mut plan_status = Vec::new();
            write_varint_field(&mut plan_status, percent_field, 0);
            let mut user_status = Vec::new();
            write_message_field(&mut user_status, 13, &plan_status);
            let mut body = Vec::new();
            write_message_field(&mut body, 1, &user_status);

            let parsed = parse_response(&body).expect("explicit zero quota should parse");
            let allowance = parsed
                .allowances
                .iter()
                .find(|allowance| allowance.key == key)
                .expect("explicit zero quota window");
            assert_eq!(allowance.used_percent.as_deref(), Some("100"));
            assert_eq!(allowance.condition.as_deref(), Some("exhausted"));
            assert_eq!(allowance.resets_at_unix_ms, None);
        }
    }

    #[test]
    fn does_not_invent_windows_without_percent_or_nonzero_reset() {
        for reset in [None, Some(0)] {
            let mut plan_status = Vec::new();
            write_varint_field(&mut plan_status, 16, 1_000_000);
            if let Some(reset) = reset {
                write_varint_field(&mut plan_status, 17, reset);
                write_varint_field(&mut plan_status, 18, reset);
            }
            let mut user_status = Vec::new();
            write_message_field(&mut user_status, 13, &plan_status);
            let mut body = Vec::new();
            write_message_field(&mut body, 1, &user_status);

            let parsed = parse_response(&body).expect("balance-only status should parse");
            assert!(
                !parsed
                    .allowances
                    .iter()
                    .any(|allowance| matches!(allowance.key.as_str(), "daily" | "weekly")),
                "an unreported quota window must not be treated as exhausted"
            );
        }
    }

    #[test]
    fn reports_login_email_as_account_label_only() {
        // live GetUserStatus：#5 是令牌类字符串，#7 是邮箱，组织名在 #13.#1.#33.#8。
        let mut user_status = Vec::new();
        write_string_field(&mut user_status, 5, "devin-session$not-an-identity");
        write_string_field(&mut user_status, 7, " user@example.test ");
        let mut plan_status = Vec::new();
        write_varint_field(&mut plan_status, 16, 1_000_000);
        write_message_field(&mut user_status, 13, &plan_status);
        let mut body = Vec::new();
        write_message_field(&mut body, 1, &user_status);

        let parsed = parse_response(&body).expect("Devin user status should parse");
        assert_eq!(parsed.account_label.as_deref(), Some("user@example.test"));

        let mut anonymous = Vec::new();
        write_message_field(&mut anonymous, 13, &plan_status);
        let mut body = Vec::new();
        write_message_field(&mut body, 1, &anonymous);
        let parsed = parse_response(&body).expect("status without email should parse");
        assert_eq!(parsed.account_label, None);
    }

    #[test]
    fn reports_negative_overage_balance() {
        // PlanStatus #16 is int64 -730000 micro-dollars (-$0.73). Treating
        // the decoded varint as unsigned produced a huge phantom balance.
        let mut plan_status = Vec::new();
        write_varint_field(&mut plan_status, 16, (-730_000i64) as u64);
        let mut user_status = Vec::new();
        write_message_field(&mut user_status, 13, &plan_status);
        let mut body = Vec::new();
        write_message_field(&mut body, 1, &user_status);

        let parsed = parse_response(&body).expect("Devin user status should parse");
        let balance = parsed
            .allowances
            .iter()
            .find(|allowance| allowance.key == "balance_usd")
            .expect("balance allowance");
        assert_eq!(
            balance
                .remaining
                .as_ref()
                .map(|amount| amount.value.as_str()),
            Some("-0.73")
        );
    }
}
