//! 插件目录和组件描述来自外部。CLI 与 HTTP/SSE 共用相同的输出边界。
use super::credential_text;
use super::worker_redaction as links;
use serde_json::Value;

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
    for (i, b) in bytes.iter().copied().enumerate() {
        if report {
            match b {
                b'\\' | b'?' => return true,
                b'/' => {
                    // 只检查连续斜杠的起点；词内命名空间允许 Unicode 和双斜杠。
                    if bytes.get(i.wrapping_sub(1)) != Some(&b'/')
                        && !(bytes
                            .get(i.wrapping_sub(1))
                            .is_some_and(u8::is_ascii_whitespace)
                            && bytes.get(i + 1).is_some_and(u8::is_ascii_whitespace))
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
        if credential_text::credential_at(bytes, i, !report) {
            return true;
        }
        match b {
            b':' => authority = true,
            b'@' if authority => return true,
            b'/' | b'\\' => authority = false,
            b if b.is_ascii_whitespace() => authority = false,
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
            fields.retain(|key, _| !credential_text::sensitive(key));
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
                    _ if credential_text::secret_name(key)
                        || matches!(
                            key.as_str(),
                            "key"
                                | "headers"
                                | "callback_url"
                                | "authorization_code"
                                | "vendor_options"
                                | "proxy_url"
                        ) =>
                    {
                        *v = Value::String("[redacted]".into())
                    }
                    _ => scrub(v, redact_url),
                }
            }
        }
        Value::String(text) => {
            if sensitive(text, false) || credential_text::sensitive(text) {
                *text = "[redacted]".into();
            } else {
                links::scrub(text, redact_url);
            }
        }
        _ => {}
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
            "OpenAI / Prod",
            "Team A / Staging",
            "Worker (GPU / 0)",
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
            "__Bearer private__",
            "__token=private__",
            "usr:private@host/repo",
            "Basic dXNlcjpwYXNz",
            "Basic YTpi",
            // B1：plugin_output 永不豁免 `***` 或 `[redacted]`
            "api_key=***",
            "api_key=*** sk-ant-real-key",
            "password=[redacted];REAL_PASS",
            "token=***;REAL_TOKEN_123",
            // R1：无键前缀密钥
            "sk-ant-api03-REALKEY1234567890",
            "sk-ant-REALKEY",
            "sk-live-REALKEY1234567890",
            "AIzaSyREALGOOGLEKEY123456789",
            "xoxb-123456789012-1234567890123-AbCdEfGhIjKl",
            "AKIAIOSFODNN7EXAMPLE",
            "eyJhbGciOiJIUzI1NiJ9.REAL_PAYLOAD.REAL_SIG",
        ] {
            assert!(!valid_id(sample), "{sample}");
            let mut data = serde_json::json!({"description":sample});
            scrub(&mut data, |_| "[redacted]".into());
            assert_eq!(data["description"], "[redacted]", "{sample}");
        }
        let mut link = serde_json::json!("[link](repo?opaque)");
        scrub(&mut link, str::to_owned);
        assert_eq!(link, "[link](repo?[redacted])");
        let mut docs = serde_json::json!("See https://docs.example.com/setup?lang=en for help");
        scrub(&mut docs, |_| "//[redacted]".into());
        assert!(docs.as_str().unwrap().starts_with("See "));
        assert!(docs.as_str().unwrap().ends_with(" for help"));
        assert!(valid_id("ghp_tools") && valid_id("fixture.lifecycle"));
        for sample in [
            "Basic Models",
            "(?:foo)",
            "a?b:c",
            "支持吗?支持",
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
