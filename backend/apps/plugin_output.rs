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
        && !sensitive(value)
        && !links::contains_hf_token(value)
}

fn sensitive(text: &str) -> bool {
    let bytes = text.as_bytes();
    let mut authority = false;
    let mut query = false;
    let mut target_query = false;
    for (i, b) in bytes.iter().copied().enumerate() {
        let rest = &bytes[i..];
        if b == b'g' && github_token(rest) {
            return true;
        }
        if rest.starts_with(b"sk-proj-") && rest.len() >= 28 {
            return true;
        }
        if i == 0 || !bytes[i - 1].is_ascii_alphanumeric() {
            if [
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
            }) {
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
            if sensitive(text) {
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
