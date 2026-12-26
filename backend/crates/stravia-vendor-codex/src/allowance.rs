use std::collections::BTreeMap;

use base64::Engine;
use serde_json::{Map, Value};
use stravia_vendor_common::account::first_account_label;
use stravia_vendor_common::allowance::condition;
use stravia_vendor_common::connection_check::{self, invalid_response};
use stravia_vendor_common::plan::display_name;
use stravia_vendor_sdk::{
    AllowanceAmount, AllowanceBilling, AllowanceBillingKind, AllowanceBillingPeriod,
    AllowanceBillingPrice, AllowanceItem, AllowanceRequest, AllowanceResetGrant,
    AllowanceResetOutcome, AllowanceResetRequest, AllowanceResetResult,
    AllowanceResetUnavailableReason, AllowanceResets, AllowanceResponse, ConnectionCheckResponse,
    ConnectionCheckVerification, ErrorKind, GuestHost, PluginError, ProviderSnapshot, net::Request,
};

const MAX_RESPONSE_BYTES: usize = 1024 * 1024;
const USAGE_URL: &str = "https://chatgpt.com/backend-api/wham/usage";
const RESET_URL: &str = "https://chatgpt.com/backend-api/wham/rate-limit-reset-credits";

pub(super) fn execute(
    host: &GuestHost,
    provider: &ProviderSnapshot,
    request: AllowanceRequest,
) -> Result<AllowanceResponse, PluginError> {
    let access_token = access_token(provider)?;
    if let Some(reset) = request.reset {
        return consume_reset(host, provider, access_token, &reset);
    }
    let response = host.http_start(
        usage_request(provider, access_token),
        &crate::codex::http_options()?,
    )?;
    let status = response.status()?;
    if !(200..300).contains(&status) {
        let error_body =
            stravia_vendor_sdk::read_http_body(&response, MAX_RESPONSE_BYTES).unwrap_or_default();
        if let Some(account_hold) =
            stravia_vendor_common::account_hold::classify_openai_account_hold(status, &error_body)
        {
            return Err(account_hold);
        }
        return Err(PluginError {
            kind: if matches!(status, 401 | 403) {
                ErrorKind::Auth
            } else {
                ErrorKind::upstream_unknown()
            },
            message: "upstream allowance request failed".into(),
            upstream_status: Some(status),
        });
    }
    let body = stravia_vendor_sdk::read_http_body(&response, MAX_RESPONSE_BYTES)?;
    let mut parsed = parse(&body).ok_or_else(|| PluginError {
        kind: ErrorKind::upstream_unknown(),
        message: "upstream allowance response has an unsupported shape".into(),
        upstream_status: None,
    })?;
    parsed.account_label = account_label(&provider.credentials);
    let personal_plan = serde_json::from_slice::<Value>(&body)
        .ok()
        .and_then(|value| {
            value
                .get("plan_type")
                .and_then(Value::as_str)
                .map(str::to_ascii_lowercase)
        })
        .is_some_and(|plan| {
            matches!(
                plan.as_str(),
                "free" | "go" | "plus" | "pro" | "prolite" | "promax"
            )
        });
    parsed.resets = read_resets(host, provider, access_token, personal_plan);
    Ok(parsed)
}

/// 固定账号 usage 端点只证明凭据有效；它不请求配置的 Base URL，
/// 因此不能声称自定义端点已被这次检查确认。
pub(super) fn connection_check(
    host: &GuestHost,
    provider: &ProviderSnapshot,
) -> Result<ConnectionCheckResponse, PluginError> {
    let access_token = access_token(provider)?;
    let response = host.http_start(
        usage_request(provider, access_token),
        &crate::codex::http_options()?,
    )?;
    let value = connection_check::read_json(&response)?;
    validate_usage(&value)?;
    Ok(ConnectionCheckResponse {
        verified: ConnectionCheckVerification::Credentials,
    })
}

fn access_token(provider: &ProviderSnapshot) -> Result<&str, PluginError> {
    ["access_token", "api_key", "apiKey", "token"]
        .into_iter()
        .find_map(|key| provider.credentials.get(key).and_then(non_empty))
        .ok_or_else(|| PluginError {
            kind: ErrorKind::Auth,
            message: "provider credential is missing".into(),
            upstream_status: None,
        })
}

/// Official 0.172.0 backend-client usage read. The TUI also sends
/// `x-openai-codex-luna-reserve`, which backend-client reserves for clients
/// that can switch to the Reserve model; a passive usage reader must not.
fn usage_request(provider: &ProviderSnapshot, access_token: &str) -> Request {
    let mut headers = vec![
        ("user-agent".into(), crate::codex::user_agent()),
        ("authorization".into(), format!("Bearer {access_token}")),
    ];
    if let Some(account_id) = account_id(provider, access_token) {
        headers.push(("chatgpt-account-id".into(), account_id));
    }
    headers.push(("accept".into(), "*/*".into()));
    Request {
        method: "GET".into(),
        url: USAGE_URL.into(),
        headers: crate::codex::http_fields(headers),
        body: Vec::new(),
    }
}

fn reset_request(
    provider: &ProviderSnapshot,
    token: &str,
    reset: Option<&AllowanceResetRequest>,
) -> Request {
    let mut request = usage_request(provider, token);
    request.url = RESET_URL.into();
    if let Some(reset) = reset {
        request.method = "POST".into();
        request.url.push_str("/consume");
        let mut headers = vec![
            ("user-agent".into(), crate::codex::user_agent()),
            ("authorization".into(), format!("Bearer {token}")),
            ("accept".into(), "*/*".into()),
            ("content-type".into(), "application/json".into()),
        ];
        if let Some(id) = account_id(provider, token) {
            headers.push(("chatgpt-account-id".into(), id));
        }
        request.headers = crate::codex::http_fields(headers);
        request.body = serde_json::to_vec(&serde_json::json!({
            "redeem_request_id": reset.request_id,
            "credit_id": reset.grant_id,
        }))
        .expect("reset request is serializable");
    }
    request
}

fn read_resets(
    host: &GuestHost,
    provider: &ProviderSnapshot,
    token: &str,
    personal_plan: bool,
) -> Option<AllowanceResets> {
    let response = host
        .http_start(
            reset_request(provider, token, None),
            &crate::codex::http_options().ok()?,
        )
        .ok()?;
    if !(200..300).contains(&response.status().ok()?) {
        return None;
    }
    let body = stravia_vendor_sdk::read_http_body(&response, MAX_RESPONSE_BYTES).ok()?;
    parse_resets(&body, personal_plan, chrono::Utc::now().timestamp_millis())
}

fn parse_resets(body: &[u8], personal_plan: bool, now: i64) -> Option<AllowanceResets> {
    let value: Value = serde_json::from_slice(body).ok()?;
    let object = value.as_object()?;
    let remaining = u32::try_from(object.get("available_count")?.as_u64()?).ok()?;
    let credits = object.get("credits")?.as_array()?;
    let mut grants = Vec::with_capacity(credits.len());
    for credit in credits {
        let credit = credit.as_object()?;
        let id = credit
            .get("id")?
            .as_str()
            .filter(|id| !id.is_empty())?
            .to_owned();
        let status = credit.get("status").and_then(Value::as_str);
        let expiry = credit.get("expires_at");
        let expires_at_unix_ms = field_timestamp(credit, "expires_at");
        let reason = if status == Some("expired")
            || expires_at_unix_ms.is_some_and(|expires| expires <= now)
        {
            Some(AllowanceResetUnavailableReason::Expired)
        } else if status != Some("available")
            || credit.get("reset_type").and_then(Value::as_str) != Some("codex_rate_limits")
            || expiry.is_none()
            || expiry.is_some_and(|value| !value.is_null() && expires_at_unix_ms.is_none())
        {
            Some(AllowanceResetUnavailableReason::Unavailable)
        } else if !personal_plan {
            Some(AllowanceResetUnavailableReason::Ineligible)
        } else if remaining == 0 {
            Some(AllowanceResetUnavailableReason::Exhausted)
        } else {
            None
        };
        grants.push(AllowanceResetGrant {
            id,
            label: credit.get("title").and_then(non_empty).map(str::to_owned),
            remaining: u32::from(status == Some("available")),
            expires_at_unix_ms,
            usable: reason.is_none(),
            unavailable_reason: reason,
        });
    }
    Some(AllowanceResets { remaining, grants })
}

fn reset_outcome(body: &[u8]) -> Result<AllowanceResetOutcome, PluginError> {
    let value: Value = serde_json::from_slice(body)
        .map_err(|_| invalid_response("Codex reset response is not JSON"))?;
    match value.get("code").and_then(Value::as_str) {
        Some("reset") => Ok(AllowanceResetOutcome::Reset),
        Some("nothing_to_reset") => Ok(AllowanceResetOutcome::NotLimited),
        Some("no_credit") => Ok(AllowanceResetOutcome::Unavailable),
        Some("already_redeemed") => Ok(AllowanceResetOutcome::AlreadyUsed),
        _ => Err(invalid_response("Codex reset response has an unknown code")),
    }
}

fn consume_reset(
    host: &GuestHost,
    provider: &ProviderSnapshot,
    token: &str,
    reset: &AllowanceResetRequest,
) -> Result<AllowanceResponse, PluginError> {
    if uuid::Uuid::parse_str(&reset.request_id).is_err() || reset.grant_id.is_empty() {
        return Err(invalid_response(
            "Codex reset request has an invalid identifier",
        ));
    }
    let response = host.http_start(
        reset_request(provider, token, Some(reset)),
        &crate::codex::http_options()?,
    )?;
    let status = response.status()?;
    if !(200..300).contains(&status) {
        let error_body =
            stravia_vendor_sdk::read_http_body(&response, MAX_RESPONSE_BYTES).unwrap_or_default();
        if let Some(account_hold) =
            stravia_vendor_common::account_hold::classify_openai_account_hold(status, &error_body)
        {
            return Err(account_hold);
        }
        return Err(PluginError {
            kind: if matches!(status, 401 | 403) {
                ErrorKind::Auth
            } else {
                ErrorKind::upstream_unknown()
            },
            message: "upstream reset request failed".into(),
            upstream_status: Some(status),
        });
    }
    let body = stravia_vendor_sdk::read_http_body(&response, MAX_RESPONSE_BYTES)?;
    Ok(AllowanceResponse {
        allowances: Vec::new(),
        models: Vec::new(),
        plan_label: None,
        account_label: None,
        billing: None,
        resets: None,
        reset_result: Some(AllowanceResetResult {
            request_id: reset.request_id.clone(),
            outcome: reset_outcome(&body)?,
        }),
        verification: None,
    })
}

/// 只接受 wham/usage 已知字段的实际类型；窗口为空或整个字段缺省仍是合法
/// 用量状态，不能用任意 2xx JSON 冒充检查通过。
fn validate_usage(value: &Value) -> Result<(), PluginError> {
    let object = value
        .as_object()
        .ok_or_else(|| invalid_response("Codex usage response must be a JSON object"))?;
    let mut recognized = false;
    if let Some(rate_limit) = object.get("rate_limit").filter(|value| !value.is_null()) {
        recognized = true;
        let rate_limit = rate_limit
            .as_object()
            .ok_or_else(|| invalid_response("Codex usage `rate_limit` must be an object"))?;
        for field in ["primary_window", "secondary_window"] {
            if let Some(window) = rate_limit.get(field).filter(|value| !value.is_null())
                && !window.is_object()
            {
                return Err(invalid_response(format!(
                    "Codex usage `{field}` must be an object"
                )));
            }
        }
    }
    for field in ["credits", "spend_control"] {
        if let Some(value) = object.get(field).filter(|value| !value.is_null()) {
            recognized = true;
            if !value.is_object() {
                return Err(invalid_response(format!(
                    "Codex usage `{field}` must be an object"
                )));
            }
        }
    }
    if let Some(plan) = object.get("plan_type").filter(|value| !value.is_null()) {
        recognized = true;
        if !plan.is_string() {
            return Err(invalid_response("Codex usage `plan_type` must be a string"));
        }
    }
    if !recognized {
        return Err(invalid_response(
            "Codex usage response has no recognized fields",
        ));
    }
    Ok(())
}

/// usage 接口不返回身份；登录时保存的 OIDC `id_token` 带有 `email`、`name` 声明。
fn account_label(credentials: &BTreeMap<String, Value>) -> Option<String> {
    let id_token = credentials.get("raw")?.get("id_token")?.as_str()?;
    let payload = id_token.split('.').nth(1)?;
    let decoded = base64::engine::general_purpose::URL_SAFE_NO_PAD
        .decode(payload)
        .ok()?;
    let claims: Value = serde_json::from_slice(&decoded).ok()?;
    first_account_label(["email", "name"].map(|claim| claims.get(claim).and_then(Value::as_str)))
}

fn account_id(provider: &ProviderSnapshot, access_token: &str) -> Option<String> {
    if let Some(value) = ["account_id", "chatgpt_account_id", "chatgpt-account-id"]
        .into_iter()
        .find_map(|key| provider.credentials.get(key).and_then(non_empty))
    {
        return Some(value.to_owned());
    }
    let payload = access_token.split('.').nth(1)?;
    let decoded = base64::engine::general_purpose::URL_SAFE_NO_PAD
        .decode(payload)
        .ok()?;
    let claims: Value = serde_json::from_slice(&decoded).ok()?;
    claims
        .get("https://api.openai.com/auth")
        .and_then(Value::as_object)
        .and_then(|auth| auth.get("chatgpt_account_id"))
        .and_then(non_empty)
        .or_else(|| {
            claims
                .get("https://api.openai.com/auth.chatgpt_account_id")
                .and_then(non_empty)
        })
        .map(str::to_owned)
}

fn parse(body: &[u8]) -> Option<AllowanceResponse> {
    let payload: Value = serde_json::from_slice(body).ok()?;
    let object = payload.as_object()?;
    let mut allowances = Vec::new();
    if let Some(rate_limit) = object.get("rate_limit").and_then(Value::as_object) {
        for field in ["primary_window", "secondary_window"] {
            let Some(window) = rate_limit.get(field).and_then(Value::as_object) else {
                continue;
            };
            let seconds = field_number(window, "limit_window_seconds")
                .filter(|value| *value >= 0.0 && *value <= u64::MAX as f64)
                .map(|value| value.round() as u64);
            let key = window_key(seconds);
            let mut allowance = item(&key, window_label(&key), "quota_window");
            set_percent(&mut allowance, field_number(window, "used_percent"));
            allowance.condition = condition(&allowance);
            allowance.window_seconds = seconds;
            allowance.resets_at_unix_ms = field_timestamp(window, "reset_at");
            if allowance.used_percent.is_some()
                || allowance.resets_at_unix_ms.is_some()
                || seconds.is_some()
            {
                allowances.push(allowance);
            }
        }
        let allowed = if rate_limit.get("limit_reached").and_then(Value::as_bool) == Some(true) {
            Some(false)
        } else {
            rate_limit.get("allowed").and_then(Value::as_bool)
        };
        // 账户拒绝不能把仍有余量的更长窗口标为耗尽。无法定位满窗时才保留全局拒绝。
        let longest_full = allowances
            .iter()
            .filter(|item| item.condition.as_deref() == Some("exhausted"))
            .max_by_key(|item| item.window_seconds);
        let cutoff = longest_full.map(|item| item.window_seconds);
        for item in &mut allowances {
            if allowed != Some(false)
                || cutoff.is_none()
                || item.condition.as_deref() == Some("exhausted")
                || item
                    .window_seconds
                    .zip(cutoff.flatten())
                    .is_some_and(|(seconds, limit)| seconds <= limit)
            {
                item.upstream_allowed = allowed;
            }
        }
    }
    if let Some(credits) = object.get("credits").and_then(Value::as_object) {
        let unlimited = credits.get("unlimited").and_then(Value::as_bool) == Some(true);
        let balance = field_number(credits, "balance");
        if unlimited || balance.is_some() {
            let key = if unlimited {
                "credits_unlimited"
            } else {
                "credits_balance"
            };
            let mut allowance = item(key, window_label(key), "balance");
            if !unlimited
                && !allowances.is_empty()
                && balance.is_some_and(|n| n <= 0.0)
                && credits.get("has_credits").and_then(Value::as_bool) == Some(false)
            {
                allowance.condition = Some("unknown".into());
            }
            allowance.remaining = balance.map(|value| amount(value, "credits", None));
            allowances.push(allowance);
        }
    }
    if let Some(spend) = payload
        .pointer("/spend_control/individual_limit")
        .and_then(Value::as_object)
    {
        let used = field_number(spend, "used");
        let limit = field_number(spend, "limit");
        let remaining = used.zip(limit).map(|(used, limit)| limit - used);
        let mut allowance = item("credits", "Credit limit", "balance");
        amount_fields(&mut allowance, used, remaining, limit, "credits", None);
        set_percent(
            &mut allowance,
            field_number(spend, "used_percent").or_else(|| percent_from(used, remaining, limit)),
        );
        if allowance.used.is_some() || allowance.limit.is_some() || allowance.used_percent.is_some()
        {
            allowances.push(allowance);
        }
    }
    if allowances.is_empty() {
        return None;
    }
    for allowance in &mut allowances {
        if allowance.condition.is_none() {
            allowance.condition = condition(allowance);
        }
    }
    let plan = plan_type(object);
    Some(AllowanceResponse {
        allowances,
        models: Vec::new(),
        // live wham/usage 响应顶层带 `plan_type`（如 `pro`）；`plus`、`team` 等同为机器小写值。
        plan_label: plan.as_deref().and_then(display_name),
        account_label: None,
        billing: plan.as_deref().and_then(billing_for_plan),
        resets: None,
        reset_result: None,
        verification: None,
    })
}

/// `plan_type` 是机器标识（官方 Codex 客户端也先转小写再匹配）；展示名与计费表
/// 都从这一个规范化标识派生。
fn plan_type(object: &Map<String, Value>) -> Option<String> {
    object
        .get("plan_type")
        .and_then(Value::as_str)
        .map(|plan| plan.trim().to_ascii_lowercase())
        .filter(|plan| !plan.is_empty())
}

/// 按规范化 `plan_type` 给出计费建议。
///
/// OpenAI 官方 ChatGPT 价格（美元、按月）：Plus $20/月；Go 公布的美元价为 $8/月
/// （部分市场按地区定价，这里一律按美元标价给出）；Pro 分三档用量等级（$100 起），
/// `plan_type` 不区分档位；Business 按席位（Standard $25/席/月、Premium $125/席/月），
/// Enterprise 定制，Edu 按机构计价。
/// 来源：https://chatgpt.com/pricing/ 与 https://openai.com/index/introducing-chatgpt-go/，
/// 2026-11-02 核对。
fn billing_for_plan(plan: &str) -> Option<AllowanceBilling> {
    match plan {
        "plus" => Some(subscription(Some("20.00"))),
        "go" => Some(subscription(Some("8.00"))),
        // `plan_type` 不区分 Pro 的三档用量等级，价格无法唯一确定。
        "pro" | "prolite" | "promax" => Some(subscription(None)),
        // 工作区与教育方案按席位或定制计价，没有单一账号价格。
        "team"
        | "self_serve_business_prolite"
        | "self_serve_business_usage_based"
        | "business"
        | "ent26"
        | "enterprise_cbp_automation"
        | "enterprise_cbp_usage_based"
        | "enterprise"
        | "edu"
        | "edu_plus"
        | "edu_pro" => Some(subscription(None)),
        // Free、学术研究者方案（sci/sci_plus，未公布价格）与未知标识都不下结论。
        _ => None,
    }
}

fn subscription(amount: Option<&str>) -> AllowanceBilling {
    AllowanceBilling {
        kind: AllowanceBillingKind::Subscription,
        period: Some(AllowanceBillingPeriod::Month),
        price: amount.map(|amount| AllowanceBillingPrice {
            amount: amount.into(),
            currency: "USD".into(),
        }),
    }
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
        upstream_allowed: None,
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

fn amount_fields(
    item: &mut AllowanceItem,
    used: Option<f64>,
    remaining: Option<f64>,
    limit: Option<f64>,
    unit: &str,
    currency: Option<&str>,
) {
    item.used = used.map(|value| amount(value, unit, currency));
    item.remaining = remaining.map(|value| amount(value, unit, currency));
    item.limit = limit.map(|value| amount(value, unit, currency));
}

fn non_empty(value: &Value) -> Option<&str> {
    value
        .as_str()
        .map(str::trim)
        .filter(|value| !value.is_empty())
}

fn number(value: &Value) -> Option<f64> {
    value
        .as_f64()
        .or_else(|| value.as_str()?.trim().parse().ok())
        .filter(|value: &f64| value.is_finite())
}

fn field_number(object: &Map<String, Value>, key: &str) -> Option<f64> {
    object.get(key).and_then(number)
}

fn field_timestamp(object: &Map<String, Value>, key: &str) -> Option<i64> {
    let value = object.get(key)?;
    if let Some(value) = number(value) {
        let millis = if value.abs() < 1_000_000_000_000.0 {
            value * 1000.0
        } else {
            value
        };
        return (millis >= i64::MIN as f64 && millis <= i64::MAX as f64)
            .then_some(millis.round() as i64);
    }
    chrono::DateTime::parse_from_rfc3339(value.as_str()?)
        .ok()
        .map(|value| value.timestamp_millis())
}

fn set_percent(item: &mut AllowanceItem, value: Option<f64>) {
    item.used_percent = value.map(|value| value.to_string());
}

fn percent_from(used: Option<f64>, remaining: Option<f64>, limit: Option<f64>) -> Option<f64> {
    limit.filter(|limit| *limit > 0.0).and_then(|limit| {
        used.map(|used| used / limit * 100.0)
            .or_else(|| remaining.map(|remaining| (1.0 - remaining / limit) * 100.0))
    })
}

fn window_key(window_seconds: Option<u64>) -> String {
    match window_seconds {
        Some(604_800) => "weekly".into(),
        Some(seconds) if seconds % 86_400 == 0 => format!("{}d", seconds / 86_400),
        Some(seconds) if seconds % 3_600 == 0 => format!("{}h", seconds / 3_600),
        Some(seconds) => format!("{seconds}s"),
        None => "tokens".into(),
    }
}

fn window_label(key: &str) -> String {
    match key {
        "5h" => "5-hour window".into(),
        "7d" | "weekly" => "Weekly window".into(),
        "credits_balance" => "Credit balance".into(),
        "tokens" => "Tokens".into(),
        other => other.into(),
    }
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;

    use base64::Engine;
    use serde_json::{Value, json};
    use stravia_vendor_sdk::{AllowanceAmount, AllowanceBillingKind, AllowanceBillingPeriod};

    use super::{
        RESET_URL, USAGE_URL, account_label, billing_for_plan, parse, parse_resets, reset_outcome,
        reset_request, validate_usage,
    };
    use stravia_vendor_sdk::{AllowanceResetOutcome, AllowanceResetRequest, ProviderSnapshot};

    #[test]
    fn reset_status_uses_authoritative_balance_and_independent_expiries() {
        let body = br#"{"available_count":5,"credits":[
            {"id":"a","status":"available","reset_type":"codex_rate_limits","expires_at":"2030-01-01T00:00:00Z"},
            {"id":"b","status":"available","reset_type":"codex_rate_limits","expires_at":null},
            {"id":"c","status":"available","reset_type":"codex_rate_limits","expires_at":"2020-01-01T00:00:00Z"},
            {"id":"d","status":"available","reset_type":"codex_rate_limits"}
        ]}"#;
        let state = parse_resets(body, true, 1_700_000_000_000).unwrap();
        assert_eq!(state.remaining, 5);
        assert_eq!(state.grants[0].expires_at_unix_ms, Some(1_893_456_000_000));
        assert!(state.grants[0].usable);
        assert_eq!(state.grants[1].expires_at_unix_ms, None);
        assert!(state.grants[1].usable);
        assert!(!state.grants[2].usable);
        assert!(!state.grants[3].usable);
        assert!(!parse_resets(body, false, 1_700_000_000_000).unwrap().grants[0].usable);
        assert!(parse_resets(br#"{"credits":[]}"#, true, 0).is_none());
        assert_eq!(
            parse_resets(br#"{"available_count":0,"credits":[]}"#, true, 0)
                .unwrap()
                .remaining,
            0
        );
        let zero = parse_resets(br#"{"available_count":0,"credits":[{"id":"a","status":"available","reset_type":"codex_rate_limits","expires_at":null}]}"#, true, 0).unwrap();
        assert!(!zero.grants[0].usable);
    }

    #[test]
    fn reset_business_codes_are_not_http_success() {
        for (code, expected) in [
            ("reset", AllowanceResetOutcome::Reset),
            ("nothing_to_reset", AllowanceResetOutcome::NotLimited),
            ("no_credit", AllowanceResetOutcome::Unavailable),
            ("already_redeemed", AllowanceResetOutcome::AlreadyUsed),
        ] {
            assert_eq!(
                reset_outcome(serde_json::json!({"code":code}).to_string().as_bytes()).unwrap(),
                expected
            );
        }
        assert!(reset_outcome(br#"{"code":"future"}"#).is_err());
        assert!(reset_outcome(br#"{}"#).is_err());
    }

    #[test]
    fn reads_never_build_a_consume_request() {
        let provider: ProviderSnapshot = serde_json::from_value(
            json!({"provider_id":"p","channel":"codex","base_url":"","protocol":""}),
        )
        .unwrap();
        let usage = super::usage_request(&provider, "test");
        assert_eq!(
            (usage.method.as_str(), usage.url.as_str()),
            ("GET", USAGE_URL)
        );
        let read = reset_request(&provider, "test", None);
        assert_eq!(
            (read.method.as_str(), read.url.as_str()),
            ("GET", RESET_URL)
        );
        assert!(read.body.is_empty());
        let reset = AllowanceResetRequest {
            grant_id: "credit-1".into(),
            request_id: "123e4567-e89b-12d3-a456-426614174000".into(),
        };
        let post = reset_request(&provider, "test", Some(&reset));
        assert_eq!(post.method, "POST");
        assert_eq!(post.url, format!("{RESET_URL}/consume"));
        assert_eq!(
            serde_json::from_slice::<Value>(&post.body).unwrap(),
            json!({"credit_id":"credit-1","redeem_request_id":"123e4567-e89b-12d3-a456-426614174000"})
        );
    }

    fn credentials_with_id_token(claims: Value) -> BTreeMap<String, Value> {
        let payload = base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(claims.to_string());
        BTreeMap::from([(
            "raw".to_owned(),
            json!({"id_token": format!("header.{payload}.signature")}),
        )])
    }

    #[test]
    fn account_label_prefers_email_then_name_from_the_stored_id_token() {
        let both = credentials_with_id_token(json!({"email": " a@example.test ", "name": "Alice"}));
        assert_eq!(account_label(&both).as_deref(), Some("a@example.test"));
        let name_only = credentials_with_id_token(json!({"email": " ", "name": "Alice"}));
        assert_eq!(account_label(&name_only).as_deref(), Some("Alice"));
    }

    #[test]
    fn account_label_is_absent_without_a_readable_id_token_identity() {
        assert_eq!(account_label(&BTreeMap::new()), None);
        // 只有不透明的账户 ID 声明时不得退化成展示 ID。
        let opaque = credentials_with_id_token(json!({"sub": "user-opaque-id"}));
        assert_eq!(account_label(&opaque), None);
        let broken = BTreeMap::from([("raw".to_owned(), json!({"id_token": "not-a-jwt"}))]);
        assert_eq!(account_label(&broken), None);
    }

    #[test]
    fn plan_label_comes_from_the_usage_plan_type() {
        let with_plan = parse(
            br#"{"plan_type":"pro","rate_limit":{"primary_window":{"limit_window_seconds":18000,"used_percent":3}}}"#,
        )
        .unwrap();
        assert_eq!(with_plan.plan_label.as_deref(), Some("Pro"));
        let without_plan = parse(
            br#"{"rate_limit":{"primary_window":{"limit_window_seconds":18000,"used_percent":3}}}"#,
        )
        .unwrap();
        assert_eq!(without_plan.plan_label, None);
    }

    #[test]
    fn plus_billing_carries_the_published_monthly_usd_price() {
        let billing = billing_for_plan("plus").unwrap();
        assert_eq!(billing.kind, AllowanceBillingKind::Subscription);
        assert_eq!(billing.period, Some(AllowanceBillingPeriod::Month));
        let price = billing.price.unwrap();
        assert_eq!(
            (price.amount.as_str(), price.currency.as_str()),
            ("20.00", "USD")
        );
    }

    #[test]
    fn go_billing_carries_the_published_usd_price() {
        let price = billing_for_plan("go").unwrap().price.unwrap();
        assert_eq!(
            (price.amount.as_str(), price.currency.as_str()),
            ("8.00", "USD")
        );
    }

    #[test]
    fn tiered_and_seat_priced_plans_are_subscriptions_without_a_price() {
        // Pro 有三档用量等级且 `plan_type` 不区分；工作区与教育方案按席位或定制计价。
        for plan in [
            "pro",
            "prolite",
            "promax",
            "team",
            "business",
            "self_serve_business_prolite",
            "self_serve_business_usage_based",
            "ent26",
            "enterprise_cbp_automation",
            "enterprise_cbp_usage_based",
            "enterprise",
            "edu",
            "edu_plus",
            "edu_pro",
        ] {
            let billing = billing_for_plan(plan).unwrap();
            assert_eq!(billing.kind, AllowanceBillingKind::Subscription);
            assert_eq!(billing.period, Some(AllowanceBillingPeriod::Month));
            assert!(billing.price.is_none(), "{plan}");
        }
    }

    #[test]
    fn free_scientific_and_unknown_plans_have_no_billing() {
        for plan in ["free", "sci", "sci_plus", "", "teams", "Plus"] {
            assert!(billing_for_plan(plan).is_none(), "{plan}");
        }
    }

    #[test]
    fn parse_derives_billing_from_the_same_plan_type_as_the_label() {
        let parse_plan = |body: &str| {
            let response = parse(body.as_bytes()).unwrap();
            (response.plan_label, response.billing)
        };
        let (label, billing) = parse_plan(
            r#"{"plan_type":"plus","rate_limit":{"primary_window":{"limit_window_seconds":18000,"used_percent":3}}}"#,
        );
        assert_eq!(label.as_deref(), Some("Plus"));
        assert_eq!(billing.unwrap().price.unwrap().amount, "20.00");
        let (label, billing) = parse_plan(
            r#"{"plan_type":"PRO","rate_limit":{"primary_window":{"limit_window_seconds":18000,"used_percent":3}}}"#,
        );
        assert_eq!(label.as_deref(), Some("Pro"));
        assert!(billing.unwrap().price.is_none());
        let (label, billing) = parse_plan(
            r#"{"rate_limit":{"primary_window":{"limit_window_seconds":18000,"used_percent":3}}}"#,
        );
        assert_eq!(label, None);
        assert!(billing.is_none());
    }

    fn assert_credits(amount: &AllowanceAmount, value: &str) {
        assert_eq!(amount.value, value);
        assert_eq!(amount.unit, "credits");
        assert_eq!(amount.currency, None);
    }

    #[test]
    fn credit_balances_preserve_decimal_values_without_currency_or_scaling() {
        for (balance, expected) in [
            (serde_json::json!("12345.67"), "12345.67"),
            (serde_json::json!(12345.67), "12345.67"),
            (serde_json::json!("0.25"), "0.25"),
            (serde_json::json!(0.25), "0.25"),
        ] {
            let body = serde_json::to_vec(&serde_json::json!({
                "credits": {"has_credits": true, "unlimited": false, "balance": balance}
            }))
            .unwrap();
            let response = parse(&body).unwrap();
            let allowance = &response.allowances[0];
            assert_eq!(allowance.key, "credits_balance");
            assert_credits(allowance.remaining.as_ref().unwrap(), expected);
            assert_eq!(allowance.condition, None);
        }
    }

    #[test]
    fn account_denial_only_applies_to_exhausted_and_shorter_windows() {
        for (short, weekly, allowed, reached, expected) in [
            (100, 30, false, true, [Some(false), None]),
            (30, 100, false, false, [Some(false), Some(false)]),
            (30, 30, false, false, [Some(false), Some(false)]),
            (100, 30, true, false, [Some(true), Some(true)]),
        ] {
            let usage = json!({"rate_limit":{"allowed":allowed,"limit_reached":reached,
                "primary_window":{"used_percent":short,"limit_window_seconds":18000},
                "secondary_window":{"used_percent":weekly,"limit_window_seconds":604800}}});
            let items = parse(usage.to_string().as_bytes()).unwrap().allowances;
            assert_eq!(
                [items[0].upstream_allowed, items[1].upstream_allowed],
                expected
            );
        }
    }

    #[test]
    fn denied_windows_keep_auxiliary_zero_without_exhaustion() {
        let response = parse(br#"{"rate_limit":{"allowed":true,"limit_reached":true,"primary_window":{"used_percent":5}},"credits":{"has_credits":false,"balance":0}}"#).unwrap();
        let items = response.allowances;
        assert_eq!(items[1].condition.as_deref(), Some("unknown"));
        assert_credits(items[1].remaining.as_ref().unwrap(), "0");
        assert_eq!(
            serde_json::to_value(&items[0]).unwrap()["upstream_allowed"],
            false
        );
    }

    #[test]
    fn zero_credit_balance_is_exhausted_not_missing() {
        for balance in [serde_json::json!("0"), serde_json::json!(0)] {
            let body = serde_json::to_vec(&serde_json::json!({
                "credits": {"has_credits": false, "unlimited": false, "balance": balance}
            }))
            .unwrap();
            let response = parse(&body).unwrap();
            let allowance = &response.allowances[0];
            assert_eq!(allowance.key, "credits_balance");
            assert_credits(allowance.remaining.as_ref().unwrap(), "0");
            assert_eq!(allowance.condition.as_deref(), Some("exhausted"));
        }
    }

    #[test]
    fn spend_limit_amounts_are_credits_without_currency_or_scaling() {
        let response =
            parse(br#"{"spend_control":{"individual_limit":{"used":"1.25","limit":"9.5"}}}"#)
                .unwrap();
        let allowance = &response.allowances[0];
        assert_credits(allowance.used.as_ref().unwrap(), "1.25");
        assert_credits(allowance.remaining.as_ref().unwrap(), "8.25");
        assert_credits(allowance.limit.as_ref().unwrap(), "9.5");
    }

    #[test]
    fn unlimited_credits_do_not_invent_a_numeric_balance() {
        let response =
            parse(br#"{"credits":{"has_credits":true,"unlimited":true,"balance":null}}"#).unwrap();
        let allowance = &response.allowances[0];
        assert_eq!(allowance.key, "credits_unlimited");
        assert!(allowance.remaining.is_none());
        assert!(allowance.limit.is_none());
        assert_eq!(allowance.condition, None);
    }

    #[test]
    fn connection_check_accepts_empty_usage_windows_and_rejects_unknown_shapes() {
        assert!(
            validate_usage(&json!({
                "rate_limit": {"primary_window": null, "secondary_window": null}
            }))
            .is_ok()
        );
        assert!(validate_usage(&json!({"rate_limit": {}, "plan_type": "pro"})).is_ok());
        assert!(validate_usage(&json!({"credits": {"unlimited": true}})).is_ok());
        assert!(validate_usage(&json!({"spend_control": {"individual_limit": {}}})).is_ok());
        assert!(validate_usage(&json!({})).is_err());
        assert!(validate_usage(&json!([])).is_err());
        assert!(validate_usage(&json!({"rate_limit": []})).is_err());
        assert!(validate_usage(&json!({"rate_limit": {"primary_window": 1}})).is_err());
        assert!(validate_usage(&json!({"credits": 1})).is_err());
        assert!(validate_usage(&json!({"plan_type": 1})).is_err());
    }
}
