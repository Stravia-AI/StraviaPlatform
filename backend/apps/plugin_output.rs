//! 插件目录和组件描述来自外部。CLI 与 HTTP/SSE 共用相同的输出边界。
#[path = "worker_redaction.rs"]
mod links;
use serde_json::Value;

// 固定长度前缀检查；不能对每个候选反复搜索剩余的全文。
fn github_token(bytes: &[u8]) -> bool {
    let (prefix, length) = if bytes.starts_with(b"github_pat_") {
        (11, 82)
    } else if [b"ghp_", b"gho_", b"ghu_", b"ghs_", b"ghr_"]
        .iter()
        .any(|p| bytes.starts_with(*p))
    {
        (4, 36)
    } else {
        return false;
    };
    bytes.get(prefix..prefix + length).is_some_and(|s| {
        s.iter()
            .all(|b| b.is_ascii_alphanumeric() || (prefix == 11 && *b == b'_'))
    })
}

// Basic 的 Base64 载荷必须含 user:password 分隔符；不解出或保存凭据。
fn basic_credentials(input: &[u8]) -> bool {
    let mut bits = 0;
    let mut chunk = 0u16;
    for &byte in input.iter().skip_while(|b| b.is_ascii_whitespace()) {
        let sextet = match byte {
            b'A'..=b'Z' => byte - b'A',
            b'a'..=b'z' => byte - b'a' + 26,
            b'0'..=b'9' => byte - b'0' + 52,
            b'+' => 62,
            b'/' => 63,
            _ => break,
        };
        chunk = (chunk << 6) | u16::from(sextet);
        bits += 6;
        if bits >= 8 {
            bits -= 8;
            if (chunk >> bits) as u8 == b':' {
                return true;
            }
        }
    }
    false
}

pub(super) fn valid_id(value: &str) -> bool {
    !matches!(value, "" | "." | "..")
        && value
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b"-_.".contains(&b))
        && !sensitive(value, false)
        && !links::contains_hf_token(value)
}

// 报表的 JSON 键与标签内的赋值共用同一边界，不为每个键分配小写副本。
pub(super) fn report_secret(key: &str) -> bool {
    let mut normalized = [0u8; 24];
    // 从右向左只读一次。每个分隔符只比较固定长度的后缀，长前缀也不会截掉敏感字段。
    let mut start = normalized.len();
    for byte in key.bytes().rev() {
        if matches!(byte, b'-' | b'_') {
            if matches!(
                &normalized[start..],
                b"token"
                    | b"accesstoken"
                    | b"refreshtoken"
                    | b"secret"
                    | b"clientsecret"
                    | b"password"
                    | b"apikey"
                    | b"cookie"
                    | b"setcookie"
                    | b"authorization"
                    | b"credentials"
                    | b"credential"
            ) {
                return true;
            }
            continue;
        }
        if start == 0 {
            return normalized.ends_with(b"apikey");
        }
        start -= 1;
        normalized[start] = byte.to_ascii_lowercase();
    }
    let name = &normalized[start..];
    matches!(
        name,
        b"key"
            | b"rawkey"
            | b"callbackurl"
            | b"authorizationcode"
            | b"token"
            | b"accesstoken"
            | b"refreshtoken"
            | b"idtoken"
            | b"password"
            | b"secret"
            | b"clientsecret"
            | b"credential"
            | b"credentials"
            | b"authorization"
            | b"headers"
            | b"cookie"
            | b"setcookie"
            | b"vendoroptions"
            | b"baseurl"
            | b"proxyurl"
            | b"proxyoverride"
            | b"adaptercredentials"
            | b"baseurloverride"
            | b"modelssource"
            | b"errormessage"
            | b"details"
    ) || name.ends_with(b"apikey")
}

fn sensitive(text: &str, report: bool) -> bool {
    let bytes = text.as_bytes();
    let mut authority = false;
    let mut query = false;
    let mut target_query = false;
    for (i, b) in bytes.iter().copied().enumerate() {
        let rest = &bytes[i..];
        if report {
            match b {
                b'\\' | b'?' => return true,
                b'/' => {
                    // 只检查连续斜杠的起点；词内命名空间允许 Unicode 和双斜杠。
                    if bytes.get(i.wrapping_sub(1)) != Some(&b'/')
                        && text[..i]
                            .chars()
                            .next_back()
                            .is_none_or(|c| !c.is_alphanumeric() && !matches!(c, '-' | '_' | '.'))
                    {
                        return true;
                    }
                }
                b':' | b'=' => {
                    let prefix = text[..i]
                        .trim_end_matches(|c: char| c.is_whitespace() || matches!(c, '\'' | '"'));
                    let key = prefix
                        .rsplit(|c: char| !c.is_ascii_alphanumeric() && !matches!(c, '_' | '-'))
                        .next()
                        .unwrap_or_default();
                    if report_secret(key) {
                        return true;
                    }
                }
                _ => {}
            }
        }
        if b == b'g' && github_token(rest) {
            return true;
        }
        if rest.starts_with(b"sk-proj-") && rest.len() >= 28 {
            return true;
        }
        if i == 0 || !bytes[i - 1].is_ascii_alphanumeric() {
            if !report
                && [
                    "password=",
                    "token=",
                    "access_token=",
                    "api_key=",
                    "refresh_token=",
                ]
                .iter()
                .any(|key| {
                    rest.get(..key.len())
                        .is_some_and(|head| head.eq_ignore_ascii_case(key.as_bytes()))
                })
            {
                return true;
            }
            if rest
                .get(..6)
                .is_some_and(|prefix| prefix.eq_ignore_ascii_case(b"bearer"))
                && rest.get(6).is_some_and(u8::is_ascii_whitespace)
            {
                return true;
            }
            if rest
                .get(..5)
                .is_some_and(|prefix| prefix.eq_ignore_ascii_case(b"basic"))
                && rest.get(5).is_some_and(u8::is_ascii_whitespace)
            {
                if basic_credentials(&rest[6..]) {
                    return true;
                }
            }
        }
        match b {
            b':' => authority = true,
            b'@' if authority => return true,
            b'/' | b'\\' => authority = false,
            // 单遍等待查询正文，跳过纯尾标点和 Markdown 强调符。
            b'?' => {
                query = true;
                target_query |= i > 0
                    && (bytes[i - 1].is_ascii_alphanumeric() || b"-._~/".contains(&bytes[i - 1]));
            }
            b if target_query && (b.is_ascii_alphanumeric() || !b.is_ascii()) => return true,
            b'=' if query => return true,
            b if b.is_ascii_whitespace() => {
                authority = false;
                query = false;
                target_query = false;
            }
            _ => {}
        }
    }
    false
}

/// 统计标签不是 Markdown 链接。保留命名空间、版本片段，整段隐藏凭据和本地路径。
pub(super) fn scrub_report(text: &mut String) {
    if text.starts_with("./")
        || text.starts_with("../")
        || sensitive(text, true)
        || links::contains_hf_token(text)
    {
        text.clear();
        text.push_str("[redacted]");
    }
}

pub(super) fn scrub(value: &mut Value, redact_url: fn(&str) -> String) {
    match value {
        Value::Array(values) => values.iter_mut().for_each(|v| scrub(v, redact_url)),
        Value::Object(fields) => {
            for (key, v) in fields {
                if v.is_null() {
                    continue;
                }
                match key.as_str() {
                    "source_id" | "vendor_id" if v.is_string() => {
                        if !v.as_str().is_some_and(valid_id) {
                            *v = Value::String("[redacted]".into());
                        }
                    }
                    "error" | "reason" if v.is_object() => {
                        let code = v["code"]
                            .as_str()
                            .filter(|code| PUBLIC_CODES.contains(code))
                            .unwrap_or("install_failed");
                        *v = serde_json::json!({"code":code,"message":"Plugin operation failed."});
                    }
                    "error" | "authorization" | "password" | "api_key" | "token"
                    | "access_token" | "refresh_token" | "secret" | "credential"
                    | "credentials" => *v = Value::String("[redacted]".into()),
                    _ => scrub(v, redact_url),
                }
            }
        }
        Value::String(text) => {
            if sensitive(text, false) {
                *text = "[redacted]".into();
            } else {
                links::scrub(text, redact_url);
            }
        }
        _ => {}
    }
}
#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn report_assignments_and_object_keys_share_secret_boundaries() {
        for key in [
            "X-Auth-Token",
            "Set-Cookie",
            "accessToken",
            "x_auth_SECRET",
            "service-password",
            "service_api-key",
            "vendor_cookie",
            "very-long-prefix-before-the-header-X-Auth-Token",
        ] {
            assert!(report_secret(key), "{key}");
            let mut label = format!("label {key}=MARK");
            scrub_report(&mut label);
            assert_eq!(label, "[redacted]", "{key}");
        }
        for key in [
            "notoken",
            "token_count",
            "api_key_id",
            "model-cookie-count",
            "public_key",
        ] {
            assert!(!report_secret(key), "{key}");
            let mut label = format!("{key}=public");
            scrub_report(&mut label);
            assert_eq!(label, format!("{key}=public"));
        }
    }

    #[test]
    fn report_metadata_preserves_model_versions_but_not_credentials_or_paths() {
        for input in [
            "Bearer fixture",
            "Basic YTpi",
            "Set-Cookie: fixture",
            "label accessToken = fixture",
            r#"{"refresh-token":"fixture"}"#,
            "API-Key=fixture",
            "session set_cookie=fixture",
            "auth=bEaReR fixture",
            "host: /home/example/private",
            r"C:\private\file",
            "https://example.invalid/private",
            "`//example.invalid/private`",
            "link(//example.invalid/private)",
            "label,//example.invalid/private",
        ] {
            let mut label = input.to_string();
            scrub_report(&mut label);
            assert_eq!(label, "[redacted]");
        }
        for input in [
            "org/model#v1",
            "org//model#v1",
            "组织//model#v1",
            "Basic Models",
            "notoken=public",
        ] {
            let mut id = input.to_string();
            scrub_report(&mut id);
            assert_eq!(id, input);
        }
    }
    #[test]
    fn plugin_secrets_and_ordinary_names() {
        let pat = format!("ghp_{}", "a1".repeat(18));
        let fine = format!("github_pat_{}_{}", "X".repeat(22), "B".repeat(59));
        for sample in [
            &*pat,
            &*fine,
            "Bearer private",
            "token=private",
            "repo?sig=private",
            "repo?opaque",
            "repo?*opaque",
            "[link](repo?opaque)",
            "__Bearer private__",
            "__token=private__",
            "usr:private@host/repo",
            "Basic dXNlcjpwYXNz",
            "Basic YTpi",
        ] {
            assert!(!valid_id(sample));
            let mut data = serde_json::json!({"description":sample});
            scrub(&mut data, |_| "[redacted]".into());
            assert_eq!(data["description"], "[redacted]");
        }
        assert!(valid_id("ghp_tools") && valid_id("fixture.lifecycle"));
        for sample in [
            "Basic Models",
            "Why?",
            "Really?",
            "Really?!",
            "**Why?**",
            "Why?*",
            "Really?! Why?",
            "Why? / Really?",
            "fixture.lifecycle-1",
            "Basic Test",
            "ghp_tools",
            "github_pat_notes",
            "notoken=public",
            "Model release notes",
        ] {
            let mut data = serde_json::json!({"name":sample});
            scrub(&mut data, |_| "[redacted]".into());
            assert_eq!(data["name"], sample);
        }
    }
}
pub(super) const PUBLIC_CODES: &[&str] = &[
    "artifact_corrupt",
    "artifact_unavailable",
    "host_incompatible",
    "incompatible",
    "invalid_request",
    "key_changed",
    "network",
    "not_cataloged",
    "policy_changed",
    "preview_expired",
    "resource_limit",
    "signature_invalid",
    "source_changed",
    "source_disabled",
    "source_identity_changed",
    "source_not_configured",
    "version_conflict",
    "install_failed",
    "rate_limited",
    "retired_channel_in_use",
    "data_reset_required",
    "network_permission_expansion",
    "newer_host",
    "upstream_unavailable",
];
