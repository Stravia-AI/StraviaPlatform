use std::time::{SystemTime, UNIX_EPOCH};

use serde_json::Value;
use stravia_vendor_common::common;
use stravia_vendor_common::connection_check::invalid_response;
use stravia_vendor_common::plan::display_name;
use stravia_vendor_sdk::{
    AllowanceBilling, AllowanceBillingKind, AllowanceBillingPeriod, AllowanceItem,
    AllowanceRequest, AllowanceResponse, ConnectionCheckResponse, ConnectionCheckVerification,
    ErrorKind, GuestHost, PluginError, ProviderSnapshot, read_http_body,
};

const MAX_RESPONSE_BYTES: usize = 1024 * 1024;
const MAX_USER_BYTES: usize = 64 * 1024;
const ALLOWANCE_URL: &str = "https://grok.com/grok_api_v2.GrokBuildBilling/GetGrokCreditsConfig";
const USER_URL: &str = "https://cli-chat-proxy.grok.com/v1/user?include=subscription";

pub(crate) fn execute(
    host: &GuestHost,
    provider: ProviderSnapshot,
    _request: AllowanceRequest,
) -> Result<AllowanceResponse, PluginError> {
    let credential = access_token(&provider)?;
    let response = host.http_start(usage_request(credential), &crate::net_options())?;
    let status = response.status()?;
    if !(200..300).contains(&status) {
        return Err(status_error(status));
    }
    let headers = response.headers()?;
    check_grpc_status(&headers)?;
    let body = read_http_body(&response, MAX_RESPONSE_BYTES)?;
    let mut parsed =
        parse_xai(&body, current_unix_ms()?).map_err(|()| invalid_allowance_response())?;
    // 额度接口只返回用量百分比与账期，不含订阅等级；官方 grok-build 在额度页
    // 另外请求 cli-chat-proxy 的 `/user?include=subscription` 读取
    // `subscriptionTier`（如 SuperGrokPro、X Premium），这里沿用同一来源。
    // 附加请求失败（例如凭据是 API key）只影响等级展示，不拖垮额度刷新。
    let plan = fetch_plan_label(host, credential);
    parsed.billing = billing_for_plan(plan.as_deref());
    parsed.plan_label = plan;
    // 额度接口不返回身份；`email` 在登录或刷新令牌时从 id_token 保存，旧凭据下次刷新后才有。
    parsed.account_label = stravia_vendor_common::account::first_account_label([provider
        .credentials
        .get("email")
        .and_then(serde_json::Value::as_str)]);
    Ok(parsed)
}

/// 固定 grok.com 账号计费端点只验证凭据；它不请求配置的 Base URL，
/// 因此自定义端点不会被这次检查确认。
pub(crate) fn connection_check(
    host: &GuestHost,
    provider: &ProviderSnapshot,
) -> Result<ConnectionCheckResponse, PluginError> {
    let credential = access_token(provider)?;
    let response = host.http_start(usage_request(credential), &crate::net_options())?;
    let status = response.status()?;
    let headers = response.headers()?;
    let body = read_http_body(&response, MAX_RESPONSE_BYTES)?;
    if !(200..300).contains(&status) {
        return Err(common::upstream_error(status, &headers, &body));
    }
    let header_status = headers
        .get("grpc-status")
        .map(|bytes| {
            std::str::from_utf8(bytes)
                .ok()
                .and_then(|value| value.parse::<u16>().ok())
                .ok_or_else(|| invalid_response("Grok response has an invalid grpc-status header"))
        })
        .transpose()?;
    if let Some(code) = header_status.filter(|code| *code != 0) {
        let mut failure = grpc_status_error(code);
        failure.upstream_status = Some(status);
        return Err(failure);
    }
    let (payloads, trailer_status) = parse_grpc_web(&body)
        .map_err(|()| invalid_response("Grok usage response is not valid gRPC-web"))?;
    if let Some(code) = trailer_status
        && code != 0
    {
        let mut failure = grpc_status_error(code);
        failure.upstream_status = Some(status);
        return Err(failure);
    }
    if payloads.is_empty() {
        return Err(invalid_response(
            "Grok usage response has no message payload",
        ));
    }
    let mut scan = ProtobufScan::default();
    for payload in payloads {
        scan_protobuf(payload, &[], 0, &mut scan)
            .map_err(|()| invalid_response("Grok usage response is not valid protobuf"))?;
    }
    Ok(ConnectionCheckResponse {
        verified: ConnectionCheckVerification::Credentials,
    })
}

fn usage_request(credential: &str) -> stravia_vendor_sdk::net::Request {
    stravia_vendor_sdk::net::Request {
        method: "POST".into(),
        url: ALLOWANCE_URL.into(),
        headers: crate::net_fields(vec![
            ("authorization".into(), format!("Bearer {credential}")),
            ("accept".into(), "*/*".into()),
            ("content-type".into(), "application/grpc-web+proto".into()),
            ("origin".into(), "https://grok.com".into()),
            ("referer".into(), "https://grok.com/?_s=usage".into()),
            ("x-grpc-web".into(), "1".into()),
            ("x-user-agent".into(), "connect-es/2.1.1".into()),
            ("user-agent".into(), "Stravia".into()),
        ]),
        body: vec![0, 0, 0, 0, 0],
    }
}

/// 订阅等级不在 GetGrokCreditsConfig 的响应里：官方客户端把
/// `/user?include=subscription` 的 `subscriptionTier` 作为实时等级。没有有效订阅时
/// 服务端不返回该字段，因此缺省、空值或请求失败都降级为 None。
fn fetch_plan_label(host: &GuestHost, access_token: &str) -> Option<String> {
    let response = host
        .http_start(
            stravia_vendor_sdk::net::Request {
                method: "GET".into(),
                url: USER_URL.into(),
                headers: crate::net_fields(vec![
                    ("accept".into(), "application/json".into()),
                    ("authorization".into(), format!("Bearer {access_token}")),
                    ("x-xai-token-auth".into(), "xai-grok-cli".into()),
                    (
                        "x-grok-client-version".into(),
                        crate::XAI_CLIENT_VERSION.into(),
                    ),
                ]),
                body: Vec::new(),
            },
            &crate::net_options(),
        )
        .ok()?;
    if !(200..300).contains(&response.status().ok()?) {
        return None;
    }
    let body = read_http_body(&response, MAX_USER_BYTES).ok()?;
    plan_label(&serde_json::from_slice(&body).ok()?)
}

/// `/user` 的 `subscriptionTier` 是上游自己的等级串；仅做去空白与机器标识整理。
fn plan_label(user: &Value) -> Option<String> {
    display_name(user.get("subscriptionTier").and_then(Value::as_str)?)
}

/// 订阅价格表。`/user` 返回的是旧 SuperGrok/X Premium 等级
/// （官方客户端列出的 `SuperGrokPro`、`SuperGrokPlus`、`GrokPro`、
/// `SuperGrokLite`、`XPremiumPlus`、`XPremium`、`XBasic`），这些套餐仍然有效，
/// 但 x.ai 现行定价页只公布新的 X Subscription（Plus/Premium/Super/Ultra）：
/// https://x.ai/pricing 与 https://docs.x.ai/x-subscription/pricing（2026-11-02 核对）。
/// 旧套餐的美元标价不再公布，无法把等级名一一对应到新套餐，因此只标记订阅、
/// 不填金额；免费档没有 `subscriptionTier`，不会进入这里。
fn billing_for_plan(plan: Option<&str>) -> Option<AllowanceBilling> {
    match plan? {
        "SuperGrokPro" | "SuperGrokPlus" | "GrokPro" | "SuperGrokLite" | "XPremiumPlus"
        | "XPremium" | "XBasic" => Some(AllowanceBilling {
            kind: AllowanceBillingKind::Subscription,
            period: Some(AllowanceBillingPeriod::Month),
            price: None,
        }),
        _ => None,
    }
}

fn access_token(provider: &ProviderSnapshot) -> Result<&str, PluginError> {
    ["access_token", "api_key", "apiKey", "token"]
        .into_iter()
        .find_map(|key| {
            provider
                .credentials
                .get(key)
                .and_then(serde_json::Value::as_str)
                .map(str::trim)
                .filter(|value| !value.is_empty())
        })
        .ok_or_else(|| error(ErrorKind::Auth, "provider credential is missing", None))
}

fn parse_xai(body: &[u8], now: i64) -> Result<AllowanceResponse, ()> {
    let payloads = grpc_web_payloads(body)?;
    let mut scan = ProtobufScan::default();
    for payload in payloads {
        scan_protobuf(payload, &[], 0, &mut scan)?;
    }
    let mut percentages = scan
        .fixed32
        .iter()
        .filter(|field| {
            matches!(field.path.as_slice(), [1] | [1, 1])
                && field.value.is_finite()
                && (0.0..=100.0).contains(&field.value)
        })
        .collect::<Vec<_>>();
    percentages.sort_by_key(|field| (field.path.len(), field.order));
    let mut resets = scan
        .varints
        .iter()
        .filter(|field| (1_700_000_000..=2_100_000_000).contains(&field.value))
        .map(|field| {
            (
                field.path.as_slice() == [1, 5, 1],
                field.value as i64 * 1000,
            )
        })
        .filter(|(_, reset)| *reset > now)
        .collect::<Vec<_>>();
    resets.sort_by_key(|(preferred, reset)| (!*preferred, *reset));
    let reset = resets.first().map(|(_, reset)| *reset);
    let has_period = scan.varints.iter().any(|field| {
        (field.path.len() >= 2 && field.path[0] == 1 && field.path[1] == 6)
            || (field.path.as_slice() == [1, 8, 1] && matches!(field.value, 1 | 2))
    });
    let percent = percentages
        .first()
        .map(|field| f64::from(field.value))
        .or_else(|| (scan.fixed32.is_empty() && reset.is_some() && has_period).then_some(0.0))
        .ok_or(())?;
    let mut allowance = AllowanceItem {
        key: "billing_cycle".into(),
        label: "Billing cycle".into(),
        kind: "quota_window".into(),
        used: None,
        remaining: None,
        limit: None,
        used_percent: Some(percent.to_string()),
        window_seconds: None,
        resets_at_unix_ms: reset,
        condition: None,
    };
    allowance.condition = if percent >= 100.0 {
        Some("exhausted".into())
    } else if 100.0 - percent < 20.0 {
        Some("tight".into())
    } else {
        Some("normal".into())
    };
    Ok(AllowanceResponse {
        resets: None,
        reset_result: None,
        allowances: vec![allowance],
        models: Vec::new(),
        plan_label: None,
        account_label: None,
        billing: None,
        verification: None,
    })
}

#[derive(Default)]
struct ProtobufScan {
    fixed32: Vec<Fixed32Field>,
    varints: Vec<VarintField>,
    order: usize,
}

struct Fixed32Field {
    path: Vec<u32>,
    value: f32,
    order: usize,
}

struct VarintField {
    path: Vec<u32>,
    value: u64,
}

fn grpc_web_payloads(body: &[u8]) -> Result<Vec<&[u8]>, ()> {
    let (payloads, trailer_status) = parse_grpc_web(body)?;
    if trailer_status.is_some_and(|status| status != 0) {
        return Err(());
    }
    (!payloads.is_empty()).then_some(payloads).ok_or(())
}

/// 同时返回消息帧和 trailer 里的 `grpc-status`，让连接检查能保留上游
/// 逻辑拒绝的 typed 分类，而不是把它降级成解析失败。
fn parse_grpc_web(body: &[u8]) -> Result<(Vec<&[u8]>, Option<u16>), ()> {
    if body.len() < 5 || body[0] & 0x7f != 0 {
        return looks_like_protobuf(body)
            .then_some((vec![body], None))
            .ok_or(());
    }
    let (mut payloads, mut index, mut trailers, mut trailer_status) = (Vec::new(), 0, false, None);
    while index < body.len() {
        if index + 5 > body.len() {
            return Err(());
        }
        let flags = body[index];
        index += 1;
        if flags & 0x7f != 0 {
            return Err(());
        }
        let trailer = flags & 0x80 != 0;
        if trailers && !trailer {
            return Err(());
        }
        let length =
            u32::from_be_bytes(body[index..index + 4].try_into().map_err(|_| ())?) as usize;
        index += 4;
        let end = index
            .checked_add(length)
            .filter(|end| *end <= body.len())
            .ok_or(())?;
        if trailer {
            trailers = true;
            trailer_status = validate_grpc_trailer(&body[index..end])?;
        } else {
            payloads.push(&body[index..end]);
        }
        index = end;
    }
    Ok((payloads, trailer_status))
}

fn validate_grpc_trailer(body: &[u8]) -> Result<Option<u16>, ()> {
    let text = std::str::from_utf8(body).map_err(|_| ())?;
    let mut status = None;
    for line in text.lines().filter(|line| !line.is_empty()) {
        let (key, value) = line.split_once(':').ok_or(())?;
        if key.trim().eq_ignore_ascii_case("grpc-status") {
            status = Some(value.trim().parse::<u16>().map_err(|_| ())?);
        }
    }
    Ok(status)
}

fn looks_like_protobuf(body: &[u8]) -> bool {
    body.first().is_some_and(|byte| {
        let field = byte >> 3;
        let wire = byte & 7;
        field > 0 && matches!(wire, 0 | 1 | 2 | 5)
    })
}

fn scan_protobuf(
    body: &[u8],
    path: &[u32],
    depth: usize,
    scan: &mut ProtobufScan,
) -> Result<(), ()> {
    let mut index = 0;
    while index < body.len() {
        let key = read_varint(body, &mut index)?;
        let field = u32::try_from(key >> 3).map_err(|_| ())?;
        let wire = u8::try_from(key & 7).map_err(|_| ())?;
        if field == 0 || field > 0x1fff_ffff {
            return Err(());
        }
        let mut field_path = path.to_vec();
        field_path.push(field);
        match wire {
            0 => {
                let value = read_varint(body, &mut index)?;
                scan.varints.push(VarintField {
                    path: field_path,
                    value,
                });
            }
            1 => {
                index = index
                    .checked_add(8)
                    .filter(|end| *end <= body.len())
                    .ok_or(())?;
            }
            2 => {
                let length = usize::try_from(read_varint(body, &mut index)?).map_err(|_| ())?;
                let end = index
                    .checked_add(length)
                    .filter(|end| *end <= body.len())
                    .ok_or(())?;
                if depth >= 4 && length != 0 {
                    return Err(());
                }
                if depth < 4 && length != 0 {
                    scan_protobuf(&body[index..end], &field_path, depth + 1, scan)?;
                }
                index = end;
            }
            5 => {
                let end = index
                    .checked_add(4)
                    .filter(|end| *end <= body.len())
                    .ok_or(())?;
                let bytes: [u8; 4] = body[index..end].try_into().map_err(|_| ())?;
                scan.fixed32.push(Fixed32Field {
                    path: field_path,
                    value: f32::from_le_bytes(bytes),
                    order: scan.order,
                });
                scan.order += 1;
                index = end;
            }
            _ => return Err(()),
        }
    }
    Ok(())
}

fn read_varint(body: &[u8], index: &mut usize) -> Result<u64, ()> {
    let mut value = 0;
    for shift in (0..64).step_by(7) {
        let byte = *body.get(*index).ok_or(())?;
        *index += 1;
        if shift == 63 && byte & 0x7e != 0 {
            return Err(());
        }
        value |= u64::from(byte & 0x7f) << shift;
        if byte & 0x80 == 0 {
            return Ok(value);
        }
    }
    Err(())
}

fn check_grpc_status(headers: &stravia_vendor_sdk::net::Fields) -> Result<(), PluginError> {
    let Some(status) = headers
        .get("grpc-status")
        .and_then(|bytes| std::str::from_utf8(bytes).ok())
        .and_then(|value| value.parse::<u16>().ok())
    else {
        return Ok(());
    };
    if status == 0 {
        return Ok(());
    }
    Err(grpc_status_error(status))
}

fn grpc_status_error(status: u16) -> PluginError {
    match status {
        16 => error(ErrorKind::Auth, "upstream authentication failed", None),
        4 => error(
            ErrorKind::upstream(
                Some(stravia_protocol_contract::protocol::ir::AiErrorKind::Timeout),
                None,
            ),
            "upstream allowance request timed out",
            None,
        ),
        13 => error(
            ErrorKind::upstream(
                Some(stravia_protocol_contract::protocol::ir::AiErrorKind::ServerError),
                None,
            ),
            "upstream allowance request failed",
            None,
        ),
        14 => error(
            ErrorKind::upstream(
                Some(stravia_protocol_contract::protocol::ir::AiErrorKind::ServiceUnavailable),
                None,
            ),
            "upstream allowance request failed",
            None,
        ),
        _ => error(
            ErrorKind::upstream_unknown(),
            "upstream allowance request failed",
            None,
        ),
    }
}

fn current_unix_ms() -> Result<i64, PluginError> {
    let duration = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_err(|_| error(ErrorKind::Trapped, "system clock precedes Unix epoch", None))?;
    i64::try_from(duration.as_millis()).map_err(|_| {
        error(
            ErrorKind::Trapped,
            "system clock is outside supported range",
            None,
        )
    })
}

fn status_error(status: u16) -> PluginError {
    let kind = match status {
        401 | 403 => ErrorKind::Auth,
        _ => ErrorKind::upstream_unknown(),
    };
    error(kind, "upstream allowance request failed", Some(status))
}

fn invalid_allowance_response() -> PluginError {
    error(
        ErrorKind::upstream_unknown(),
        "upstream allowance response has an unsupported shape",
        None,
    )
}

fn error(kind: ErrorKind, message: &str, upstream_status: Option<u16>) -> PluginError {
    PluginError {
        kind,
        message: message.into(),
        upstream_status,
    }
}

#[cfg(test)]
mod tests {
    use super::{
        ProtobufScan, billing_for_plan, grpc_status_error, parse_grpc_web, plan_label,
        scan_protobuf,
    };
    use serde_json::json;
    use stravia_vendor_sdk::{AllowanceBillingKind, AllowanceBillingPeriod, ErrorKind};

    /// 形状取自官方 grok-build 的 `UserInfo`：`/v1/user?include=subscription`
    /// 在有有效订阅时返回 `subscriptionTier`，无订阅时整个字段缺省。
    #[test]
    fn plan_label_comes_from_the_user_subscription_tier() {
        let subscribed = json!({
            "userId": "u-1",
            "email": "a@example.test",
            "subscriptionTier": "SuperGrokPro"
        });
        assert_eq!(plan_label(&subscribed).as_deref(), Some("SuperGrokPro"));
        assert_eq!(
            plan_label(&json!({"userId": "u-2", "subscriptionTier": "X Premium+"})).as_deref(),
            Some("X Premium+")
        );
    }

    #[test]
    fn machine_subscription_tier_becomes_readable() {
        assert_eq!(
            plan_label(&json!({"subscriptionTier": " grok_pro "})).as_deref(),
            Some("Grok Pro")
        );
    }

    #[test]
    fn missing_or_blank_subscription_tier_has_no_plan() {
        assert_eq!(plan_label(&json!({"userId": "u-3"})), None);
        assert_eq!(plan_label(&json!({"subscriptionTier": null})), None);
        assert_eq!(plan_label(&json!({"subscriptionTier": "  "})), None);
    }

    #[test]
    fn paid_subscription_tiers_are_subscriptions_without_a_published_price() {
        for tier in [
            "SuperGrokPro",
            "SuperGrokPlus",
            "GrokPro",
            "SuperGrokLite",
            "XPremiumPlus",
            "XPremium",
            "XBasic",
        ] {
            let billing = billing_for_plan(Some(tier)).unwrap();
            assert_eq!(billing.kind, AllowanceBillingKind::Subscription);
            assert_eq!(billing.period, Some(AllowanceBillingPeriod::Month));
            assert_eq!(billing.price, None);
        }
        assert_eq!(billing_for_plan(Some("Free")), None);
        assert_eq!(billing_for_plan(Some("Unknown")), None);
        assert_eq!(billing_for_plan(None), None);
    }

    #[test]
    fn connection_check_parses_grpc_web_frames_and_preserves_trailer_status() {
        // 0x08 0x01 is field 1, varint 1.
        let mut body = vec![0, 0, 0, 0, 2, 0x08, 0x01];
        let (payloads, trailer) = parse_grpc_web(&body).unwrap();
        assert_eq!(payloads, vec![&body[5..]]);
        assert_eq!(trailer, None);
        let mut scan = ProtobufScan::default();
        scan_protobuf(payloads[0], &[], 0, &mut scan).unwrap();
        assert_eq!(scan.varints.len(), 1);

        let trailer = b"grpc-status: 16\r\n";
        body.push(0x80);
        body.extend_from_slice(&(trailer.len() as u32).to_be_bytes());
        body.extend_from_slice(trailer);
        let (_, status) = parse_grpc_web(&body).unwrap();
        assert_eq!(status, Some(16));
        assert!(matches!(grpc_status_error(16).kind, ErrorKind::Auth));
    }

    #[test]
    fn connection_check_rejects_non_protobuf_and_truncated_frames() {
        assert!(parse_grpc_web(b"{}").is_err());
        assert!(parse_grpc_web(&[]).is_err());
        assert!(parse_grpc_web(&[0, 0, 0, 0, 4, 0x08]).is_err());
    }
}
