use serde_json::{Map, Value};
use stravia_vendor_common::account::first_account_label;
use stravia_vendor_common::allowance::condition;
use stravia_vendor_common::plan::display_name;
use stravia_vendor_sdk::{AllowanceAmount, AllowanceBilling, AllowanceItem, AllowanceResponse};

use super::billing;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Monitor {
    GitHubCopilot,
    KimiCoding,
    NanoGpt,
    ZaiCodingPlan,
    ZhipuAiCodingPlan,
    MiniMaxCodingPlan,
    MiniMaxCnCodingPlan,
    Wafer,
    OpenCodeGo,
    Crof,
    DeepSeek,
    NeuralWatt,
}

pub(super) fn parse(monitor: Monitor, body: &[u8]) -> Result<AllowanceResponse, ()> {
    let payload: Value = serde_json::from_slice(body).map_err(|_| ())?;
    let parsed = match monitor {
        Monitor::GitHubCopilot => parse_github_copilot(&payload),
        Monitor::KimiCoding => parse_kimi(&payload),
        Monitor::NanoGpt => parse_nano_gpt(&payload),
        Monitor::ZaiCodingPlan => parse_zai(&payload),
        Monitor::ZhipuAiCodingPlan => parse_zhipu(&payload),
        Monitor::MiniMaxCodingPlan | Monitor::MiniMaxCnCodingPlan => {
            parse_minimax(&payload, monitor)
        }
        Monitor::Wafer => parse_wafer(&payload),
        Monitor::OpenCodeGo => parse_opencode_go(&payload),
        Monitor::Crof => parse_crof(&payload),
        Monitor::DeepSeek => parse_deepseek(&payload),
        Monitor::NeuralWatt => parse_neuralwatt(&payload),
    }?;
    require(parsed)
}

fn require(mut response: AllowanceResponse) -> Result<AllowanceResponse, ()> {
    if response.allowances.is_empty()
        && response
            .models
            .iter()
            .all(|model| model.allowances.is_empty())
    {
        return Err(());
    }
    for item in &mut response.allowances {
        item.condition = condition(item);
    }
    Ok(response)
}

pub(super) fn response(
    allowances: Vec<AllowanceItem>,
    billing: Option<AllowanceBilling>,
) -> AllowanceResponse {
    AllowanceResponse {
        resets: None,
        reset_result: None,
        allowances,
        models: Vec::new(),
        plan_label: None,
        account_label: None,
        billing,
        verification: None,
    }
}

pub(super) fn item(key: impl Into<String>, label: impl Into<String>, kind: &str) -> AllowanceItem {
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

pub(super) fn decimal(value: f64) -> String {
    value.to_string()
}

fn amount(value: f64, unit: &str, currency: Option<&str>) -> AllowanceAmount {
    AllowanceAmount {
        value: decimal(value),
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

pub(super) fn number(value: &Value) -> Option<f64> {
    value
        .as_f64()
        .or_else(|| value.as_str()?.trim().parse().ok())
        .filter(|value: &f64| value.is_finite())
}

fn field_number(object: &Map<String, Value>, key: &str) -> Option<f64> {
    object.get(key).and_then(number)
}

pub(super) fn non_empty(value: &Value) -> Option<&str> {
    value
        .as_str()
        .map(str::trim)
        .filter(|value| !value.is_empty())
}

pub(super) fn timestamp_millis(value: &Value) -> Option<i64> {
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

fn field_timestamp(object: &Map<String, Value>, key: &str) -> Option<i64> {
    object.get(key).and_then(timestamp_millis)
}

fn set_percent(item: &mut AllowanceItem, value: Option<f64>) {
    item.used_percent = value.map(decimal);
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
        "daily" => "Daily window".into(),
        "monthly" => "Monthly window".into(),
        "billing_cycle" => "Billing cycle".into(),
        "credits_balance" => "Credit balance".into(),
        "premium_interactions" => "Premium interactions".into(),
        "mcp_tools" => "MCP tools".into(),
        "tokens" => "Tokens".into(),
        other => other.into(),
    }
}

fn parse_github_copilot(payload: &Value) -> Result<AllowanceResponse, ()> {
    let snapshot = payload
        .pointer("/quota_snapshots/premium_interactions")
        .and_then(Value::as_object)
        .ok_or(())?;
    let mut allowance = item(
        "premium_interactions",
        window_label("premium_interactions"),
        "request_allowance",
    );
    if snapshot.get("unlimited").and_then(Value::as_bool) != Some(true) {
        let limit = field_number(snapshot, "entitlement");
        let remaining = field_number(snapshot, "remaining");
        let used = limit
            .zip(remaining)
            .map(|(limit, remaining)| limit - remaining);
        amount_fields(&mut allowance, used, remaining, limit, "requests", None);
        set_percent(
            &mut allowance,
            percent_from(used, remaining, limit)
                .or_else(|| field_number(snapshot, "percent_remaining").map(|value| 100.0 - value)),
        );
    }
    allowance.resets_at_unix_ms = payload.get("quota_reset_date").and_then(timestamp_millis);
    let mut parsed = response(
        vec![allowance],
        // 计费档位优先看 `access_type_sku`：`copilot_plan: individual` 同时覆盖 Pro 与 Pro+。
        billing::copilot(
            payload.get("access_type_sku").and_then(non_empty),
            payload.get("copilot_plan").and_then(non_empty),
        ),
    );
    // GitHub 在该响应里只给用户名 `login`，没有邮箱。
    parsed.account_label = first_account_label([payload.get("login").and_then(Value::as_str)]);
    // `copilot_plan`（free/individual/business/enterprise/pro）是响应里唯一的订阅等级；
    // `access_type_sku` 只是计费 SKU，不能当展示名。
    parsed.plan_label = payload
        .get("copilot_plan")
        .and_then(non_empty)
        .and_then(display_name);
    Ok(parsed)
}

fn parse_kimi(payload: &Value) -> Result<AllowanceResponse, ()> {
    let object = payload.as_object().ok_or(())?;
    let mut allowances = Vec::new();
    if let Some(usage) = object.get("usage").and_then(Value::as_object) {
        let limit = field_number(usage, "limit");
        let used = field_number(usage, "used");
        let remaining =
            field_number(usage, "remaining").or_else(|| used.zip(limit).map(|(u, l)| l - u));
        let mut allowance = item("weekly", window_label("weekly"), "quota_window");
        amount_fields(&mut allowance, used, remaining, limit, "units", None);
        set_percent(&mut allowance, percent_from(used, remaining, limit));
        allowance.resets_at_unix_ms = field_timestamp(usage, "resetTime");
        if allowance.used.is_some()
            || allowance.remaining.is_some()
            || allowance.resets_at_unix_ms.is_some()
        {
            allowances.push(allowance);
        }
    }
    if let Some(limits) = object.get("limits").and_then(Value::as_array) {
        for entry in limits {
            let (Some(window), Some(detail)) = (
                entry.get("window").and_then(Value::as_object),
                entry.get("detail").and_then(Value::as_object),
            ) else {
                continue;
            };
            let seconds = duration_seconds(
                field_number(window, "duration"),
                window.get("timeUnit").and_then(non_empty),
            );
            let key = window_key(seconds);
            let limit = field_number(detail, "limit");
            let used = field_number(detail, "used");
            let remaining =
                field_number(detail, "remaining").or_else(|| used.zip(limit).map(|(u, l)| l - u));
            let mut allowance = item(&key, window_label(&key), "quota_window");
            amount_fields(&mut allowance, used, remaining, limit, "units", None);
            set_percent(&mut allowance, percent_from(used, remaining, limit));
            allowance.window_seconds = seconds;
            allowance.resets_at_unix_ms = field_timestamp(detail, "resetTime");
            if allowance.used.is_some()
                || allowance.remaining.is_some()
                || allowance.resets_at_unix_ms.is_some()
            {
                allowances.push(allowance);
            }
        }
    }
    // 上游只在 `user/membership/level` 给 LEVEL_* 枚举；公开客户端对营销套餐名的映射
    // 互相冲突，因此这里只去掉枚举前缀整理成可读等级，不杜撰套餐名。
    let plan = payload
        .pointer("/user/membership/level")
        .and_then(non_empty)
        .filter(|level| !level.eq_ignore_ascii_case("LEVEL_UNSPECIFIED"))
        .and_then(kimi_level_name);
    let mut parsed = response(allowances, billing::kimi(plan.as_deref()));
    parsed.plan_label = plan;
    Ok(parsed)
}

fn kimi_level_name(level: &str) -> Option<String> {
    match level.strip_prefix("LEVEL_") {
        Some(token) => display_name(&token.to_ascii_lowercase()),
        None => display_name(level),
    }
}

fn duration_seconds(duration: Option<f64>, unit: Option<&str>) -> Option<u64> {
    let multiplier = match unit?.to_ascii_lowercase().as_str() {
        "second" | "seconds" => 1.0,
        "minute" | "minutes" => 60.0,
        "hour" | "hours" => 3_600.0,
        "day" | "days" => 86_400.0,
        "week" | "weeks" => 604_800.0,
        _ => return None,
    };
    let seconds = duration? * multiplier;
    (seconds.is_finite() && seconds >= 0.0 && seconds <= u64::MAX as f64)
        .then_some(seconds.round() as u64)
}

fn parse_nano_gpt(payload: &Value) -> Result<AllowanceResponse, ()> {
    let object = payload.as_object().ok_or(())?;
    let mut allowances = Vec::new();
    for (field, key, seconds) in [
        ("daily", "daily", Some(86_400)),
        ("monthly", "monthly", None),
    ] {
        let Some(window) = object.get(field).and_then(Value::as_object) else {
            continue;
        };
        let used = field_number(window, "used");
        let limit = field_number(window, "limit").or_else(|| {
            window
                .get("limits")
                .and_then(Value::as_object)?
                .get(field)
                .and_then(number)
        });
        let remaining = used.zip(limit).map(|(u, l)| l - u);
        let mut allowance = item(key, window_label(key), "quota_window");
        amount_fields(&mut allowance, used, remaining, limit, "units", None);
        set_percent(
            &mut allowance,
            field_number(window, "percentUsed")
                .map(|v| v * 100.0)
                .or_else(|| percent_from(used, remaining, limit)),
        );
        allowance.window_seconds = seconds;
        allowance.resets_at_unix_ms = field_timestamp(window, "resetAt").or_else(|| {
            (field == "monthly")
                .then(|| {
                    payload
                        .pointer("/period/currentPeriodEnd")
                        .and_then(timestamp_millis)
                })
                .flatten()
        });
        if allowance.used_percent.is_some()
            || allowance.used.is_some()
            || allowance.resets_at_unix_ms.is_some()
        {
            allowances.push(allowance);
        }
    }
    let billing = billing::nano_gpt(!allowances.is_empty());
    Ok(response(allowances, billing))
}

fn parse_zai(payload: &Value) -> Result<AllowanceResponse, ()> {
    let data = payload.get("data").and_then(Value::as_object).ok_or(())?;
    let limits = data.get("limits").and_then(Value::as_array).ok_or(())?;
    let mut allowances = Vec::new();
    for value in limits {
        let Some(limit) = value.as_object() else {
            continue;
        };
        match limit.get("type").and_then(non_empty) {
            Some("TOKENS_LIMIT" | "CREDIT_LIMIT") => {
                let seconds = zai_window_seconds(limit);
                let key = window_key(seconds);
                let used = field_number(limit, "currentValue");
                let total = field_number(limit, "usage");
                let remaining = field_number(limit, "remaining")
                    .or_else(|| used.zip(total).map(|(u, t)| t - u));
                let unit = if limit.get("type").and_then(non_empty) == Some("CREDIT_LIMIT") {
                    "credits"
                } else {
                    "units"
                };
                let mut allowance = item(&key, window_label(&key), "quota_window");
                amount_fields(&mut allowance, used, remaining, total, unit, None);
                set_percent(
                    &mut allowance,
                    field_number(limit, "percentage")
                        .or_else(|| percent_from(used, remaining, total)),
                );
                allowance.window_seconds = seconds;
                allowance.resets_at_unix_ms = field_timestamp(limit, "nextResetTime");
                allowances.push(allowance);
            }
            Some("TIME_LIMIT") => {
                let mut allowance =
                    item("mcp_tools", window_label("mcp_tools"), "request_allowance");
                set_percent(&mut allowance, field_number(limit, "percentage"));
                allowance.window_seconds = Some(30 * 86_400);
                allowance.resets_at_unix_ms = field_timestamp(limit, "nextResetTime");
                allowances.push(allowance);
            }
            _ => {}
        }
    }
    let plan = data.get("level").and_then(non_empty).and_then(display_name);
    let billing = billing::zai(plan.as_deref());
    Ok(AllowanceResponse {
        resets: None,
        reset_result: None,
        allowances,
        models: Vec::new(),
        plan_label: plan,
        account_label: None,
        billing,
        verification: None,
    })
}

fn zai_window_seconds(limit: &Map<String, Value>) -> Option<u64> {
    let base = match field_number(limit, "unit")? as i64 {
        3 => 3_600.0,
        6 => 604_800.0,
        _ => return None,
    };
    let seconds = field_number(limit, "number")? * base;
    (seconds.is_finite() && seconds > 0.0 && seconds <= u64::MAX as f64)
        .then_some(seconds.round() as u64)
}

fn parse_zhipu(payload: &Value) -> Result<AllowanceResponse, ()> {
    let limits = payload
        .pointer("/data/limits")
        .and_then(Value::as_array)
        .ok_or(())?;
    let mut allowances = Vec::new();
    for value in limits {
        let Some(limit) = value.as_object() else {
            continue;
        };
        match limit.get("type").and_then(non_empty) {
            Some("TOKENS_LIMIT") => {
                let seconds = zai_window_seconds(limit);
                let key = window_key(seconds);
                let mut allowance = item(&key, window_label(&key), "quota_window");
                set_percent(&mut allowance, field_number(limit, "percentage"));
                allowance.window_seconds = seconds;
                allowance.resets_at_unix_ms = field_timestamp(limit, "nextResetTime");
                allowances.push(allowance);
            }
            Some("TIME_LIMIT") => {
                let mut allowance =
                    item("mcp_tools", window_label("mcp_tools"), "request_allowance");
                set_percent(&mut allowance, field_number(limit, "percentage"));
                allowance.window_seconds = Some(30 * 86_400);
                allowance.resets_at_unix_ms = field_timestamp(limit, "nextResetTime");
                allowances.push(allowance);
            }
            _ => {}
        }
    }
    // 实测 open.bigmodel.cn 的 quota/limit 响应带 `data.level`（如 pro），与 Z.ai 同源。
    let plan = payload
        .pointer("/data/level")
        .and_then(non_empty)
        .and_then(display_name);
    let mut parsed = response(allowances, billing::zhipu(plan.as_deref()));
    parsed.plan_label = plan;
    Ok(parsed)
}

fn parse_minimax(payload: &Value, monitor: Monitor) -> Result<AllowanceResponse, ()> {
    let object = payload.as_object().ok_or(())?;
    if let Some(base) = object.get("base_resp").and_then(Value::as_object)
        && field_number(base, "status_code") != Some(0.0)
    {
        return Err(());
    }
    let models = object
        .get("model_remains")
        .and_then(Value::as_array)
        .ok_or(())?;
    // 官方 M Plan / Token Plan 的账户共享额度池固定为 general。
    let model = models
        .iter()
        .filter_map(Value::as_object)
        .find(|model| model.get("model_name").and_then(non_empty) == Some("general"))
        .ok_or(())?;
    let now = chrono::Utc::now().timestamp_millis();
    let mut allowances = Vec::new();
    for weekly in [false, true] {
        if let Some(window) = minimax_window(model, weekly, now)? {
            allowances.push(window);
        }
    }
    let plan = minimax_plan(object);
    // 国际站（minimax.io）用美元标价，国内站（minimaxi.com）只有人民币价。
    let billing = billing::minimax(
        plan.as_deref(),
        matches!(monitor, Monitor::MiniMaxCodingPlan),
    );
    let mut parsed = response(allowances, billing);
    parsed.plan_label = plan;
    Ok(parsed)
}

fn minimax_window(
    model: &Map<String, Value>,
    weekly: bool,
    now: i64,
) -> Result<Option<AllowanceItem>, ()> {
    let (key, fields, seconds) = if weekly {
        (
            "weekly",
            [
                "current_weekly_status",
                "current_weekly_used_percent",
                "current_weekly_total_percent",
                "current_weekly_remaining_percent",
                "current_weekly_total_count",
                "current_weekly_usage_count",
                "weekly_end_time",
                "weekly_remains_time",
            ],
            604800,
        )
    } else {
        (
            "5h",
            [
                "current_interval_status",
                "current_interval_used_percent",
                "current_interval_total_percent",
                "current_interval_remaining_percent",
                "current_interval_total_count",
                "current_interval_usage_count",
                "end_time",
                "remains_time",
            ],
            18000,
        )
    };
    let [
        status_key,
        used_key,
        total_key,
        remaining_key,
        total_count_key,
        usage_count_key,
        end_key,
        remains_key,
    ] = fields;
    let status = field_number(model, status_key);
    if status == Some(3.0) {
        return Ok(None);
    }
    let percent = if status == Some(2.0) {
        Some(100.0)
    } else if let Some(used) = minimax_percent(model, used_key)? {
        let total = minimax_percent(model, total_key)?.unwrap_or(100.0);
        if total <= 0.0 {
            return Err(());
        }
        let percent = used / total * 100.0;
        if !percent.is_finite() {
            return Err(());
        }
        Some(percent)
    } else {
        let remaining = minimax_percent(model, remaining_key)?;
        if remaining.is_some_and(|value| value > 100.0) {
            return Err(());
        }
        remaining.map(|value| 100.0 - value)
    };
    let (used, remaining, total) = minimax_counts(
        field_number(model, total_count_key),
        field_number(model, usage_count_key),
        percent,
    );
    let Some(percent) = percent.or_else(|| percent_from(used, remaining, total)) else {
        return Ok(None);
    };
    let mut window = item(key, window_label(key), "quota_window");
    amount_fields(&mut window, used, remaining, total, "units", None);
    set_percent(&mut window, Some(percent));
    window.window_seconds = Some(seconds);
    window.resets_at_unix_ms = field_timestamp(model, end_key)
        .filter(|reset| *reset > 0)
        .or_else(|| {
            // remains_time 是重置倒计时，不是窗口长度。
            let remains = field_number(model, remains_key)?;
            (remains >= 0.0 && remains < i64::MAX as f64)
                .then(|| remains.round() as i64)
                .and_then(|remains| now.checked_add(remains))
        });
    Ok(Some(window))
}

fn minimax_percent(model: &Map<String, Value>, key: &str) -> Result<Option<f64>, ()> {
    let Some(value) = model.get(key).filter(|value| !value.is_null()) else {
        return Ok(None);
    };
    number(value)
        .or_else(|| {
            value
                .as_str()?
                .trim()
                .strip_suffix('%')?
                .trim()
                .parse::<f64>()
                .ok()
        })
        .filter(|value| value.is_finite() && *value >= 0.0)
        .map(Some)
        .ok_or(())
}

fn minimax_counts(
    total: Option<f64>,
    raw: Option<f64>,
    used_percent: Option<f64>,
) -> (Option<f64>, Option<f64>, Option<f64>) {
    let Some((total, raw)) = total
        .zip(raw)
        .filter(|(total, raw)| *total > 0.0 && *raw >= 0.0 && *raw <= *total)
    else {
        return (None, None, None);
    };
    // usage_count 的历史响应表示剩余，新响应也可能表示已用；以显式百分比消歧。
    // 与两种解释都不符时丢弃计数，不能让不可信的零值覆盖百分比并误触额度守护。
    let mut remaining = raw;
    if let Some(percent) = used_percent {
        let as_remaining = (100.0 - raw / total * 100.0 - percent).abs();
        let as_used = (raw / total * 100.0 - percent).abs();
        if as_remaining.min(as_used) > 1.0 {
            return (None, None, None);
        }
        if as_used < as_remaining {
            remaining = total - raw;
        }
        // 百分比允许四舍五入误差，但计数不能据此翻转“是否耗尽”的结论。
        if (percent >= 100.0) != (remaining <= 0.0) {
            return (None, None, None);
        }
    }
    (Some(total - remaining), Some(remaining), Some(total))
}

// 按上游订阅名称字段存在性取第一个非空值。
fn minimax_plan(object: &Map<String, Value>) -> Option<String> {
    [
        "current_subscribe_title",
        "plan_name",
        "combo_title",
        "current_plan_title",
    ]
    .into_iter()
    .find_map(|key| object.get(key).and_then(non_empty))
    .or_else(|| {
        object
            .get("current_combo_card")
            .and_then(Value::as_object)
            .and_then(|card| card.get("title"))
            .and_then(non_empty)
    })
    .and_then(display_name)
}

fn parse_wafer(payload: &Value) -> Result<AllowanceResponse, ()> {
    let object = payload.as_object().ok_or(())?;
    let remaining = field_number(object, "remaining_included_requests");
    let limit = field_number(object, "included_request_limit");
    let overage = field_number(object, "overage_request_count");
    let reported = field_number(object, "current_period_used_percent");
    if remaining.is_none() && limit.is_none() && overage.is_none() && reported.is_none() {
        return Err(());
    }
    let used = limit
        .zip(remaining)
        .map(|(l, r)| l - r + overage.unwrap_or(0.0).max(0.0));
    let start = field_timestamp(object, "window_start");
    let reset = field_timestamp(object, "window_end");
    let seconds = start
        .zip(reset)
        .filter(|(s, e)| e > s)
        .and_then(|(s, e)| u64::try_from((e - s) / 1000).ok())
        .or(Some(18_000));
    let key = window_key(seconds);
    let mut allowance = item(&key, window_label(&key), "request_allowance");
    amount_fields(&mut allowance, used, remaining, limit, "requests", None);
    set_percent(
        &mut allowance,
        reported.or_else(|| percent_from(used, remaining, limit)),
    );
    allowance.window_seconds = seconds;
    allowance.resets_at_unix_ms = reset;
    let plan = object
        .get("plan_tier")
        .and_then(non_empty)
        .map(str::to_owned);
    let billing = billing::wafer(plan.as_deref());
    Ok(AllowanceResponse {
        resets: None,
        reset_result: None,
        allowances: vec![allowance],
        models: Vec::new(),
        plan_label: plan,
        account_label: None,
        billing,
        verification: None,
    })
}

fn parse_opencode_go(payload: &Value) -> Result<AllowanceResponse, ()> {
    let usage = payload.get("usage").and_then(Value::as_object).ok_or(())?;
    let mut allowances = Vec::new();
    for (field, key) in [
        ("rolling", "5h"),
        ("weekly", "weekly"),
        ("monthly", "monthly"),
    ] {
        let Some(window) = usage.get(field).and_then(Value::as_object) else {
            continue;
        };
        let Some(percent) = field_number(window, "percent") else {
            continue;
        };
        let Some(reset) = field_timestamp(window, "resetsAt") else {
            continue;
        };
        let mut allowance = item(key, window_label(key), "quota_window");
        set_percent(&mut allowance, Some(percent));
        allowance.resets_at_unix_ms = Some(reset);
        allowances.push(allowance);
    }
    let billing = billing::opencode_go(!allowances.is_empty());
    Ok(response(allowances, billing))
}

fn parse_crof(payload: &Value) -> Result<AllowanceResponse, ()> {
    let credits = payload.get("credits").and_then(number).ok_or(())?;
    let mut allowance = item("credits", "Credits", "balance");
    allowance.remaining = Some(amount(credits, "currency", Some("USD")));
    // Crof 只按 token 扣余额，没有订阅：官方定价页 https://crof.ai/pricing
    // （2026-11-02 直连不可达，按 2026-09-14 官方页面归档内容核对）。
    Ok(response(vec![allowance], Some(billing::usage())))
}

fn parse_deepseek(payload: &Value) -> Result<AllowanceResponse, ()> {
    let balances = payload
        .get("balance_infos")
        .and_then(Value::as_array)
        .ok_or(())?;
    let entries = balances
        .iter()
        .filter_map(|value| {
            let object = value.as_object()?;
            Some((
                field_number(object, "total_balance")?,
                object.get("currency").and_then(non_empty),
            ))
        })
        .collect::<Vec<_>>();
    if entries.is_empty() {
        return Err(());
    }
    let mut allowances = entries
        .iter()
        .filter(|(balance, _)| *balance > 0.0)
        .map(|(balance, currency)| deepseek_balance_item(*balance, *currency))
        .collect::<Vec<_>>();
    if allowances.is_empty() {
        let (balance, currency) = entries
            .iter()
            .find(|(_, c)| *c == Some("USD"))
            .unwrap_or(&entries[0]);
        allowances.push(deepseek_balance_item(*balance, *currency));
    }
    // DeepSeek 只按 token 从充值余额扣费，没有订阅
    // （https://api-docs.deepseek.com/quick_start/pricing ，2026-11-02 核对）。
    Ok(response(allowances, Some(billing::usage())))
}

fn deepseek_balance_item(balance: f64, currency: Option<&str>) -> AllowanceItem {
    let key = currency
        .map(|c| slug_key(&format!("credits_balance_{c}")))
        .unwrap_or_else(|| "credits_balance".into());
    let mut allowance = item(key, window_label("credits_balance"), "balance");
    allowance.remaining = Some(amount(balance, "currency", currency));
    allowance
}

fn parse_neuralwatt(payload: &Value) -> Result<AllowanceResponse, ()> {
    let object = payload.as_object().ok_or(())?;
    let mut allowances = Vec::new();
    let credits = payload
        .pointer("/balance/credits_remaining_usd")
        .and_then(number);
    if let Some(subscription) = object.get("subscription").and_then(Value::as_object) {
        let included = field_number(subscription, "kwh_included");
        let used = field_number(subscription, "kwh_used");
        let remaining = included.zip(used).map(|(i, u)| i - u);
        let plan = subscription
            .get("plan")
            .and_then(non_empty)
            .unwrap_or("plan_limit");
        let mut allowance = item(slug_key(plan), plan, "quota_window");
        amount_fields(&mut allowance, used, remaining, included, "kWh", None);
        set_percent(
            &mut allowance,
            percent_from(used, remaining, included).or_else(|| {
                (subscription.get("in_overage").and_then(Value::as_bool) == Some(true))
                    .then_some(100.0)
            }),
        );
        allowance.resets_at_unix_ms = field_timestamp(subscription, "kwh_reset_date")
            .or_else(|| field_timestamp(subscription, "current_period_end"));
        if allowance.used.is_some()
            || allowance.used_percent.is_some()
            || allowance.resets_at_unix_ms.is_some()
        {
            allowances.push(allowance);
        }
    }
    if let Some(key_allowance) = payload.pointer("/key/allowance").and_then(Value::as_object) {
        let spent = field_number(key_allowance, "spent_usd");
        let configured = field_number(key_allowance, "limit_usd");
        let limit = match (configured, credits, spent) {
            (Some(l), Some(c), Some(s)) => Some(l.min(c + s)),
            (Some(l), _, _) => Some(l),
            (None, Some(c), _) => Some(c + spent.unwrap_or(0.0)),
            _ => None,
        };
        let remaining = spent.zip(limit).map(|(s, l)| l - s);
        let period = key_allowance
            .get("period")
            .and_then(non_empty)
            .unwrap_or("billing_cycle");
        let key = match period {
            "month" => "monthly",
            "daily" | "weekly" | "monthly" => period,
            _ => "billing_cycle",
        };
        let label = payload
            .pointer("/key/name")
            .and_then(non_empty)
            .map(str::to_owned)
            .unwrap_or_else(|| window_label(key));
        let mut allowance = item(key, label, "balance");
        amount_fields(
            &mut allowance,
            spent,
            remaining,
            limit,
            "currency",
            Some("USD"),
        );
        set_percent(
            &mut allowance,
            if key_allowance.get("blocked").and_then(Value::as_bool) == Some(true) {
                Some(100.0)
            } else {
                percent_from(spent, remaining, limit)
            },
        );
        allowance.window_seconds = period_window_seconds(period);
        allowance.resets_at_unix_ms = field_timestamp(key_allowance, "reset_at");
        if allowance.used.is_some()
            || allowance.used_percent.is_some()
            || allowance.resets_at_unix_ms.is_some()
        {
            allowances.push(allowance);
        }
    } else if let Some(balance) = credits {
        let mut allowance = item(
            "credits_balance",
            window_label("credits_balance"),
            "balance",
        );
        allowance.remaining = Some(amount(balance, "currency", Some("USD")));
        allowances.push(allowance);
    }
    // quota 响应里的 `subscription.plan` 就是订阅计划名；余额型账户没有 subscription。
    let plan = payload
        .pointer("/subscription/plan")
        .and_then(non_empty)
        .and_then(display_name);
    let billing = if object
        .get("subscription")
        .and_then(Value::as_object)
        .is_some()
    {
        billing::neuralwatt(plan.as_deref())
    } else if credits.is_some() {
        // 没有订阅、只有余额：按量计费。
        Some(billing::usage())
    } else {
        None
    };
    let mut parsed = response(allowances, billing);
    parsed.plan_label = plan;
    Ok(parsed)
}

fn slug_key(value: &str) -> String {
    let mut key = String::with_capacity(value.len());
    let mut separator = false;
    for ch in value.chars().flat_map(char::to_lowercase) {
        if ch.is_ascii_alphanumeric() {
            key.push(ch);
            separator = false
        } else if !separator && !key.is_empty() {
            key.push('_');
            separator = true
        }
    }
    while key.ends_with('_') {
        key.pop();
    }
    if key.is_empty() {
        "plan_limit".into()
    } else {
        key
    }
}
fn period_window_seconds(period: &str) -> Option<u64> {
    match period {
        "daily" => Some(86_400),
        "weekly" => Some(604_800),
        "monthly" | "month" => Some(30 * 86_400),
        "yearly" | "year" => Some(365 * 86_400),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use serde_json::json;
    use stravia_vendor_sdk::{AllowanceBillingKind, AllowanceBillingPeriod};

    use super::{Monitor, parse};

    #[test]
    fn copilot_reports_the_github_login_as_the_account() {
        let body = br#"{"login":" octocat ","quota_snapshots":{"premium_interactions":{"entitlement":300,"remaining":120}}}"#;
        let response = parse(Monitor::GitHubCopilot, body).unwrap();
        assert_eq!(response.account_label.as_deref(), Some("octocat"));
        let anonymous =
            br#"{"quota_snapshots":{"premium_interactions":{"entitlement":300,"remaining":120}}}"#;
        assert_eq!(
            parse(Monitor::GitHubCopilot, anonymous)
                .unwrap()
                .account_label,
            None
        );
    }

    #[test]
    fn copilot_reports_the_copilot_plan() {
        let body = br#"{
            "login": "octocat",
            "copilot_plan": "individual",
            "access_type_sku": "copilot_individual",
            "quota_snapshots": {"premium_interactions": {"entitlement": 300, "remaining": 120}},
            "quota_reset_date": "2026-11-01"
        }"#;
        let response = parse(Monitor::GitHubCopilot, body).unwrap();
        assert_eq!(response.plan_label.as_deref(), Some("Individual"));
    }

    #[test]
    fn kimi_reports_the_membership_level() {
        let body = br#"{
            "user": {"membership": {"level": "LEVEL_INTERMEDIATE"}},
            "usage": {
                "limit": "2048",
                "used": "214",
                "remaining": "1834",
                "resetTime": "2026-01-09T15:23:13.716839300Z"
            },
            "limits": [{
                "window": {"duration": 300, "timeUnit": "TIME_UNIT_MINUTE"},
                "detail": {
                    "limit": "200",
                    "used": "139",
                    "remaining": "61",
                    "resetTime": "2026-01-06T13:33:02.717479433Z"
                }
            }]
        }"#;
        let response = parse(Monitor::KimiCoding, body).unwrap();
        assert_eq!(response.plan_label.as_deref(), Some("Intermediate"));
    }

    #[test]
    fn kimi_unspecified_membership_has_no_plan() {
        let body = br#"{
            "user": {"membership": {"level": "LEVEL_UNSPECIFIED"}},
            "usage": {"limit": "2048", "used": "214"}
        }"#;
        let response = parse(Monitor::KimiCoding, body).unwrap();
        assert_eq!(response.plan_label, None);
    }

    #[test]
    fn zhipu_reports_the_subscription_level() {
        let body = br#"{
            "code": 200,
            "msg": "success",
            "data": {
                "level": "pro",
                "limits": [{
                    "type": "TOKENS_LIMIT",
                    "unit": 3,
                    "number": 5,
                    "percentage": 42,
                    "nextResetTime": 1760000000000
                }]
            },
            "success": true
        }"#;
        let response = parse(Monitor::ZhipuAiCodingPlan, body).unwrap();
        assert_eq!(response.plan_label.as_deref(), Some("Pro"));
    }

    #[test]
    fn minimax_reports_the_subscription_title() {
        let body = br#"{
            "base_resp": {"status_code": 0, "status_msg": "success"},
            "current_subscribe_title": "Token Plan Plus",
            "model_remains": [{
                "model_name": "general",
                "current_interval_total_count": 100,
                "current_interval_usage_count": 96,
                "current_interval_remaining_percent": 96,
                "start_time": 1780279200000,
                "end_time": 1780297200000,
                "current_weekly_remaining_percent": 99
            }]
        }"#;
        let response = parse(Monitor::MiniMaxCodingPlan, body).unwrap();
        assert_eq!(response.plan_label.as_deref(), Some("Token Plan Plus"));
    }

    #[test]
    fn minimax_zero_count_placeholders_preserve_percentage_conditions() {
        for monitor in [Monitor::MiniMaxCodingPlan, Monitor::MiniMaxCnCodingPlan] {
            for (five_hour, weekly, conditions) in [
                (99, 90, ["normal", "normal"]),
                (19, 10, ["tight", "tight"]),
                (0, 90, ["exhausted", "normal"]),
                (99, 0, ["normal", "exhausted"]),
                (0, 0, ["exhausted", "exhausted"]),
            ] {
                let body = serde_json::to_vec(&json!({
                    "base_resp": {"status_code": 0},
                    "model_remains": [{
                        "model_name": "general",
                        "current_interval_total_count": 0,
                        "current_interval_usage_count": 0,
                        "current_interval_remaining_percent": five_hour,
                        "end_time": 1780297200000_i64,
                        "current_weekly_total_count": 0,
                        "current_weekly_usage_count": 0,
                        "current_weekly_remaining_percent": weekly,
                        "weekly_end_time": 1780884000000_i64
                    }]
                }))
                .unwrap();
                let response = parse(monitor, &body).unwrap();
                for (key, remaining, condition, reset) in [
                    ("5h", five_hour, conditions[0], 1780297200000),
                    ("weekly", weekly, conditions[1], 1780884000000),
                ] {
                    let item = response
                        .allowances
                        .iter()
                        .find(|item| item.key == key)
                        .unwrap();
                    assert_eq!(item.condition.as_deref(), Some(condition));
                    assert_eq!(item.used_percent, Some((100 - remaining).to_string()));
                    assert_eq!(item.resets_at_unix_ms, Some(reset));
                    assert!(item.used.is_none());
                    assert!(item.remaining.is_none());
                    assert!(item.limit.is_none());
                }
            }
        }
    }

    #[test]
    fn minimax_counts_follow_explicit_percent_in_both_usage_count_conventions() {
        for monitor in [Monitor::MiniMaxCodingPlan, Monitor::MiniMaxCnCodingPlan] {
            for remaining in [100, 99, 50, 0] {
                for raw in [remaining, 100 - remaining] {
                    let body = serde_json::to_vec(&json!({
                        "model_remains": [{
                            "model_name": "general",
                            "current_interval_total_count": 100,
                            "current_interval_usage_count": raw,
                            "current_interval_remaining_percent": remaining,
                            "current_weekly_total_count": 100,
                            "current_weekly_usage_count": raw,
                            "current_weekly_remaining_percent": remaining
                        }]
                    }))
                    .unwrap();
                    let response = parse(monitor, &body).unwrap();
                    for key in ["5h", "weekly"] {
                        let item = response
                            .allowances
                            .iter()
                            .find(|item| item.key == key)
                            .unwrap();
                        assert_eq!(
                            item.condition.as_deref(),
                            Some(if remaining == 0 {
                                "exhausted"
                            } else {
                                "normal"
                            })
                        );
                        assert_eq!(item.used_percent, Some((100 - remaining).to_string()));
                        assert_eq!(
                            item.used.as_ref().unwrap().value,
                            (100 - remaining).to_string()
                        );
                        assert_eq!(
                            item.remaining.as_ref().unwrap().value,
                            remaining.to_string()
                        );
                        assert_eq!(item.limit.as_ref().unwrap().value, "100");
                    }
                }
            }
        }
    }

    #[test]
    fn minimax_counts_without_percent_are_remaining_and_zero_totals_are_unknown() {
        for (total, raw, expected) in [
            (100, 100, Some("normal")),
            (100, 0, Some("exhausted")),
            (0, 0, None),
        ] {
            let body = serde_json::to_vec(&json!({"model_remains": [{
                "model_name": "general", "current_interval_total_count": total,
                "current_interval_usage_count": raw
            }]}))
            .unwrap();
            let response = parse(Monitor::MiniMaxCodingPlan, &body);
            if let Some(condition) = expected {
                let response = response.unwrap();
                let item = &response.allowances[0];
                assert_eq!(item.condition.as_deref(), Some(condition));
                assert_eq!(item.remaining.as_ref().unwrap().value, raw.to_string());
            } else {
                assert!(response.is_err());
            }
        }
    }

    #[test]
    fn minimax_percent_schema_selects_shared_pool_and_preserves_window_lengths() {
        for monitor in [Monitor::MiniMaxCodingPlan, Monitor::MiniMaxCnCodingPlan] {
            let body = br#"{"base_resp":{"status_code":0},"model_remains":[
                {"model_name":"MiniMax-M4","current_interval_total_count":100,"current_interval_usage_count":0},
                {"model_name":"general","current_interval_used_percent":"8%",
                 "current_interval_total_percent":"100%","current_interval_status":1,
                 "end_time":1796731215319,"remains_time":1553506,
                 "current_weekly_used_percent":"19%","current_weekly_total_percent":"100%",
                 "current_weekly_status":1,"weekly_end_time":1797274352477,"weekly_remains_time":544690664}
            ]}"#;
            let response = parse(monitor, body).unwrap();
            for (key, percent, seconds, reset) in [
                ("5h", "8", 18000, 1796731215319),
                ("weekly", "19", 604800, 1797274352477),
            ] {
                let item = response
                    .allowances
                    .iter()
                    .find(|item| item.key == key)
                    .unwrap();
                assert_eq!(item.used_percent.as_deref(), Some(percent));
                assert_eq!(item.condition.as_deref(), Some("normal"));
                assert_eq!(item.window_seconds, Some(seconds));
                assert_eq!(item.resets_at_unix_ms, Some(reset));
                assert!(item.used.is_none() && item.remaining.is_none() && item.limit.is_none());
            }
        }
    }

    #[test]
    fn minimax_no_limit_windows_are_absent_and_status_two_is_exhausted() {
        for (interval_status, weekly_status, expected_key) in [(3, 2, "weekly"), (2, 3, "5h")] {
            let body = serde_json::to_vec(&json!({"model_remains": [{
                "model_name":"general", "current_interval_status":interval_status,
                "current_interval_total_count":0,"current_interval_usage_count":0,
                "current_weekly_status":weekly_status,"current_weekly_total_count":0,"current_weekly_usage_count":0
            }]})).unwrap();
            let response = parse(Monitor::MiniMaxCodingPlan, &body).unwrap();
            assert_eq!(
                response
                    .allowances
                    .iter()
                    .map(|item| item.key.as_str())
                    .collect::<Vec<_>>(),
                [expected_key]
            );
            assert_eq!(response.allowances[0].used_percent.as_deref(), Some("100"));
            assert_eq!(
                response.allowances[0].condition.as_deref(),
                Some("exhausted")
            );
        }
    }

    #[test]
    fn minimax_conflicting_or_invalid_counts_cannot_override_explicit_percent() {
        for (total, raw, percent, condition) in [
            (100, 0, 8, "normal"),
            (100, 100, 8, "normal"),
            (100, -1, 8, "normal"),
            (100, 101, 8, "normal"),
            (0, 0, 8, "normal"),
            (100, 100, 99, "tight"),
            (100, 0, 99, "tight"),
            (100, 1, 100, "exhausted"),
            (100, 99, 100, "exhausted"),
        ] {
            let body = serde_json::to_vec(&json!({"model_remains": [{
                "model_name":"general", "current_interval_total_count":total,
                "current_interval_usage_count":raw,"current_interval_used_percent":percent
            }]}))
            .unwrap();
            let response = parse(Monitor::MiniMaxCodingPlan, &body).unwrap();
            let item = &response.allowances[0];
            assert_eq!(item.condition.as_deref(), Some(condition));
            assert_eq!(item.used_percent, Some(percent.to_string()));
            assert!(item.used.is_none() && item.remaining.is_none() && item.limit.is_none());
        }
    }

    #[test]
    fn minimax_percent_values_normalize_boost_and_reject_invalid_values() {
        for (used, total, expected) in [
            (json!("40%"), json!("200%"), Some("20")),
            (json!(8), json!(100), Some("8")),
            (json!("8"), json!("100"), Some("8")),
            (json!("0%"), json!("100%"), Some("0")),
            (json!("100%"), json!("100%"), Some("100")),
            (json!("8%"), json!("0%"), None),
            (json!("-1%"), json!("100%"), None),
            (json!("NaN%"), json!("100%"), None),
            (json!("inf%"), json!("100%"), None),
            (json!("bad"), json!("100%"), None),
        ] {
            let body = serde_json::to_vec(&json!({"model_remains": [{
                "model_name":"general", "current_interval_used_percent":used,"current_interval_total_percent":total
            }]})).unwrap();
            let response = parse(Monitor::MiniMaxCodingPlan, &body);
            if let Some(percent) = expected {
                assert_eq!(
                    response.unwrap().allowances[0].used_percent.as_deref(),
                    Some(percent)
                );
            } else {
                assert!(response.is_err());
            }
        }
    }

    #[test]
    fn minimax_remaining_millis_are_reset_countdowns_not_window_lengths() {
        for end in [json!(null), json!(0), json!(-1)] {
            let model = json!({"current_interval_used_percent":"8%", "end_time":end, "remains_time":1500,
                "current_weekly_used_percent":"19%", "weekly_end_time":end, "weekly_remains_time":2500});
            let model = model.as_object().unwrap();
            for (weekly, seconds, reset) in [(false, 18000, 11500), (true, 604800, 12500)] {
                let window = super::minimax_window(model, weekly, 10000)
                    .unwrap()
                    .unwrap();
                assert_eq!(window.window_seconds, Some(seconds));
                assert_eq!(window.resets_at_unix_ms, Some(reset));
            }
        }
    }

    #[test]
    fn neuralwatt_reports_the_subscription_plan() {
        let body = br#"{
            "balance": {"credits_remaining_usd": 12.5},
            "subscription": {
                "plan": "pro",
                "kwh_included": 100,
                "kwh_used": 25,
                "current_period_end": "2026-11-01T00:00:00Z"
            },
            "key": null
        }"#;
        let response = parse(Monitor::NeuralWatt, body).unwrap();
        assert_eq!(response.plan_label.as_deref(), Some("Pro"));
    }

    #[test]
    fn priced_plans_attach_the_published_monthly_price() {
        let copilot = br#"{
            "login": "octocat",
            "copilot_plan": "individual",
            "access_type_sku": "monthly_subscriber_quota",
            "quota_snapshots": {"premium_interactions": {"entitlement": 300, "remaining": 120}}
        }"#;
        let billing = parse(Monitor::GitHubCopilot, copilot)
            .unwrap()
            .billing
            .expect("Pro is a priced plan");
        assert_eq!(billing.kind, AllowanceBillingKind::Subscription);
        assert_eq!(billing.period, Some(AllowanceBillingPeriod::Month));
        let price = billing.price.expect("Pro price");
        assert_eq!(price.amount, "10");
        assert_eq!(price.currency, "USD");

        let zai = br#"{
            "data": {
                "level": "pro",
                "limits": [{
                    "type": "TOKENS_LIMIT",
                    "unit": 3,
                    "number": 5,
                    "percentage": 42,
                    "nextResetTime": 1760000000000
                }]
            }
        }"#;
        let billing = parse(Monitor::ZaiCodingPlan, zai)
            .unwrap()
            .billing
            .expect("GLM Coding Plan Pro is a priced plan");
        assert_eq!(billing.price.expect("Pro price").amount, "80");
    }

    #[test]
    fn identified_subscriptions_without_a_usd_price_keep_kind_and_period() {
        // 智谱（BigModel）只有人民币价格。
        let zhipu = br#"{
            "data": {
                "level": "pro",
                "limits": [{"type": "TOKENS_LIMIT", "unit": 3, "number": 5, "percentage": 42}]
            }
        }"#;
        let billing = parse(Monitor::ZhipuAiCodingPlan, zhipu)
            .unwrap()
            .billing
            .expect("paid subscription");
        assert_eq!(billing.kind, AllowanceBillingKind::Subscription);
        assert_eq!(billing.period, Some(AllowanceBillingPeriod::Month));
        assert_eq!(billing.price, None);
    }

    #[test]
    fn balance_only_accounts_are_usage_based() {
        for (monitor, body) in [
            (Monitor::Crof, br#"{"credits": 12.5}"#.as_slice()),
            (
                Monitor::DeepSeek,
                br#"{"balance_infos": [{"currency": "USD", "total_balance": "10.00"}]}"#.as_slice(),
            ),
        ] {
            let billing = parse(monitor, body)
                .unwrap()
                .billing
                .expect("credit-only account");
            assert_eq!(billing.kind, AllowanceBillingKind::Usage);
            assert_eq!(billing.period, None);
            assert_eq!(billing.price, None);
        }
    }

    #[test]
    fn unknown_plans_leave_billing_unknown() {
        let zai = br#"{
            "data": {
                "level": "team",
                "limits": [{"type": "TOKENS_LIMIT", "unit": 3, "number": 5, "percentage": 42}]
            }
        }"#;
        assert_eq!(parse(Monitor::ZaiCodingPlan, zai).unwrap().billing, None);

        let copilot = br#"{
            "copilot_plan": "free",
            "access_type_sku": "free_limited_copilot",
            "quota_snapshots": {"premium_interactions": {"entitlement": 50, "remaining": 20}}
        }"#;
        assert_eq!(
            parse(Monitor::GitHubCopilot, copilot).unwrap().billing,
            None
        );
    }

    #[test]
    fn minimax_only_prices_the_usd_region() {
        let body = br#"{
            "base_resp": {"status_code": 0},
            "current_subscribe_title": "Go",
            "model_remains": [{
                "model_name": "general",
                "current_interval_total_count": 100,
                "current_interval_usage_count": 96,
                "current_interval_remaining_percent": 96,
                "start_time": 1780279200000,
                "end_time": 1780297200000,
                "current_weekly_remaining_percent": 99
            }]
        }"#;
        let global = parse(Monitor::MiniMaxCodingPlan, body).unwrap().billing;
        assert_eq!(global.expect("M Plan Go price").price.unwrap().amount, "22");
        // 国内站只有人民币价，同一份响应不写美元价格。
        let cn = parse(Monitor::MiniMaxCnCodingPlan, body)
            .unwrap()
            .billing
            .expect("paid subscription");
        assert_eq!(cn.kind, AllowanceBillingKind::Subscription);
        assert_eq!(cn.price, None);
    }
}
