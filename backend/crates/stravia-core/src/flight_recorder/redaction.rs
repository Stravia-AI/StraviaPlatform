//! 入队前确定性脱敏：
//! - 全域 HTTP 凭据头（`Authorization`、`X-API-Key`、`X-Goog-API-Key`，不区分大小写）
//! - OAuth / 鉴权域（`oauth_refresh`、`oauth_session`）的 Body（JSON 与 form-urlencoded）及 URL Query 字段级脱敏。
//!
//! 脱敏占位符采用 `<REDACTED:{kind}:len={n}:fp={8位进程盐短哈希}>`：
//! 盐为每进程随机生成且绝不落盘，确保零明文落盘与跨进程不可逆，同时在同一进程周期内保留等值关系。

use std::sync::LazyLock;

use aws_lc_rs::digest::{Context as Sha256Context, SHA256};
use serde_json::Value;

/// 每进程随机盐，仅驻留内存，重启即轮换，绝不写入磁盘或日志。
static PROCESS_REDACTION_SALT: LazyLock<[u8; 32]> = LazyLock::new(|| {
    let mut salt = [0u8; 32];
    rand::fill(&mut salt);
    salt
});

/// 脱敏策略模式。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum RedactionMode {
    /// 普通域：仅遮盖 HTTP 凭据头。
    Standard,
    /// OAuth / 鉴权域：入队前强制执行 Header + URL Query + Body（JSON/form-urlencoded）敏感字段确定性脱敏。
    OAuthAuth,
}

/// 生成带长度与进程盐短指纹的确定性脱敏占位符。
pub(crate) fn deterministic_placeholder(kind: &str, secret_bytes: &[u8]) -> String {
    let mut ctx = Sha256Context::new(&SHA256);
    ctx.update(&*PROCESS_REDACTION_SALT);
    ctx.update(b":");
    ctx.update(kind.as_bytes());
    ctx.update(b":");
    ctx.update(secret_bytes);
    let digest = ctx.finish();
    let fp = crate::interaction_observation::hex(&digest.as_ref()[..4]);
    format!("<REDACTED:{kind}:len={}:fp={fp}>", secret_bytes.len())
}

/// 判断是否为全域需脱敏的 HTTP 凭据头（名称不区分大小写）。
#[inline]
pub(crate) fn is_credential_header(name: &str) -> bool {
    name.eq_ignore_ascii_case("authorization")
        || name.eq_ignore_ascii_case("x-api-key")
        || name.eq_ignore_ascii_case("x-goog-api-key")
}

/// 将凭据头名称归一为固定 kind 标签。
fn header_kind(name: &str) -> &'static str {
    if name.eq_ignore_ascii_case("authorization") {
        "authorization"
    } else if name.eq_ignore_ascii_case("x-api-key") {
        "x_api_key"
    } else if name.eq_ignore_ascii_case("x-goog-api-key") {
        "x_goog_api_key"
    } else {
        "credential_header"
    }
}

/// 判断是否为 OAuth / 鉴权域需要入队前强制脱敏的字段键名。
pub(crate) fn oauth_sensitive_kind(key: &str) -> Option<&'static str> {
    if key.eq_ignore_ascii_case("access_token") {
        Some("access_token")
    } else if key.eq_ignore_ascii_case("refresh_token") {
        Some("refresh_token")
    } else if key.eq_ignore_ascii_case("client_secret") {
        Some("client_secret")
    } else if key.eq_ignore_ascii_case("id_token") {
        Some("id_token")
    } else if key.eq_ignore_ascii_case("code") {
        Some("code")
    } else if key.eq_ignore_ascii_case("code_verifier") {
        Some("code_verifier")
    } else {
        None
    }
}

/// 对紧凑字节对形式的 HTTP Header 原地执行凭据头脱敏。
/// `Standard` 模式统一遮蔽为 `***`（保持既有观测与导出契约）；
/// `OAuthAuth` 模式使用确定性指纹占位符以诊断令牌一致性与轮换。
pub(crate) fn redact_header_pairs_with_mode(
    headers: &mut [(String, Vec<u8>)],
    mode: RedactionMode,
) -> bool {
    let mut redacted = false;
    for (name, value) in headers.iter_mut() {
        if is_credential_header(name) {
            let replacement = match mode {
                RedactionMode::Standard => "***".to_owned(),
                RedactionMode::OAuthAuth => deterministic_placeholder(header_kind(name), value),
            };
            value.clear();
            value.extend_from_slice(replacement.as_bytes());
            redacted = true;
        }
    }
    redacted
}

/// 对紧凑字节对形式的 HTTP Header 原地执行标准凭据头脱敏。
#[cfg(test)]
pub(crate) fn redact_header_pairs(headers: &mut [(String, Vec<u8>)]) -> bool {
    redact_header_pairs_with_mode(headers, RedactionMode::Standard)
}

/// 对 JSON 形态的 HTTP Header 原地执行凭据头脱敏。
pub(crate) fn redact_headers_json_with_mode(headers: &mut Value, mode: RedactionMode) -> bool {
    let mut redacted = false;
    match headers {
        Value::Object(map) => {
            for (name, value) in map {
                if is_credential_header(name) {
                    let kind = header_kind(name);
                    redact_header_json_value(kind, value, mode);
                    redacted = true;
                }
            }
        }
        Value::Array(fields) => {
            for field in fields {
                let Value::Object(obj) = field else {
                    continue;
                };
                let Some(kind) = obj
                    .get("name")
                    .and_then(Value::as_str)
                    .filter(|name| is_credential_header(name))
                    .map(header_kind)
                else {
                    continue;
                };
                let raw_bytes: Vec<u8> = obj
                    .get("bytes")
                    .and_then(Value::as_array)
                    .map(|arr| {
                        arr.iter()
                            .filter_map(|v| v.as_u64().and_then(|n| u8::try_from(n).ok()))
                            .collect()
                    })
                    .unwrap_or_default();
                let placeholder = match mode {
                    RedactionMode::Standard => "***".to_owned(),
                    RedactionMode::OAuthAuth => deterministic_placeholder(kind, &raw_bytes),
                };
                obj.insert(
                    "bytes".into(),
                    Value::Array(
                        placeholder
                            .as_bytes()
                            .iter()
                            .map(|&b| Value::from(b))
                            .collect(),
                    ),
                );
                redacted = true;
            }
        }
        _ => {}
    }
    redacted
}

/// 对 JSON 形态的 HTTP Header 原地执行标准凭据头脱敏（统一遮蔽为 `***`）。
pub(crate) fn redact_headers_json(headers: &mut Value) -> bool {
    redact_headers_json_with_mode(headers, RedactionMode::Standard)
}

fn redact_header_json_value(kind: &str, value: &mut Value, mode: RedactionMode) {
    match value {
        Value::Array(items) => {
            for item in items {
                redact_header_json_value(kind, item, mode);
            }
        }
        Value::String(text) => {
            *text = match mode {
                RedactionMode::Standard => "***".to_owned(),
                RedactionMode::OAuthAuth => deterministic_placeholder(kind, text.as_bytes()),
            };
        }
        other => {
            let encoded = other.to_string();
            *other = Value::String(match mode {
                RedactionMode::Standard => "***".to_owned(),
                RedactionMode::OAuthAuth => deterministic_placeholder(kind, encoded.as_bytes()),
            });
        }
    }
}

/// 对 OAuth URL 的 Query 参数执行确定性脱敏。
pub(crate) fn redact_oauth_url(raw_url: &str) -> (String, bool) {
    let Ok(mut parsed) = url::Url::parse(raw_url) else {
        return (raw_url.to_owned(), false);
    };
    let pairs: Vec<(String, String)> = parsed
        .query_pairs()
        .map(|(k, v)| (k.into_owned(), v.into_owned()))
        .collect();
    if pairs.is_empty() {
        return (raw_url.to_owned(), false);
    }
    let mut changed = false;
    let mut next = Vec::with_capacity(pairs.len());
    for (k, v) in pairs {
        if let Some(kind) = oauth_sensitive_kind(&k) {
            next.push((k, deterministic_placeholder(kind, v.as_bytes())));
            changed = true;
        } else {
            next.push((k, v));
        }
    }
    if !changed {
        return (raw_url.to_owned(), false);
    }
    {
        let mut serializer = parsed.query_pairs_mut();
        serializer.clear();
        for (k, v) in next {
            serializer.append_pair(&k, &v);
        }
    }
    (parsed.into(), true)
}

/// 对 OAuth Body（支持 JSON 与 `application/x-www-form-urlencoded`）执行入队前确定性字段脱敏。
/// 若既不是合法 JSON 也不是 form-urlencoded，且包含敏感键名，兜底整段替换为不透明脱敏占位符，绝不泄露明文。
pub(crate) fn redact_oauth_body_bytes(raw: &[u8]) -> (Vec<u8>, bool) {
    if raw.is_empty() {
        return (Vec::new(), false);
    }
    // 1. 尝试 JSON 递归脱敏
    if let Ok(mut value) = serde_json::from_slice::<Value>(raw) {
        let changed = redact_oauth_json_value(&mut value);
        if changed {
            if let Ok(encoded) = serde_json::to_vec(&value) {
                return (encoded, true);
            }
            return (
                deterministic_placeholder("oauth_body", raw).into_bytes(),
                true,
            );
        }
        return (raw.to_vec(), false);
    }
    // 2. 尝试 form-urlencoded 字段级脱敏
    if let Ok(text) = std::str::from_utf8(raw)
        && text.contains('=')
        && !text.contains('\n')
    {
        let mut changed = false;
        let mut serializer = url::form_urlencoded::Serializer::new(String::new());
        for (k, v) in url::form_urlencoded::parse(raw) {
            if let Some(kind) = oauth_sensitive_kind(&k) {
                serializer.append_pair(&k, &deterministic_placeholder(kind, v.as_bytes()));
                changed = true;
            } else {
                serializer.append_pair(&k, &v);
            }
        }
        if changed {
            return (serializer.finish().into_bytes(), true);
        }
        return (raw.to_vec(), false);
    }
    // 3. 未知/截断格式若疑似包含任一 OAuth 敏感键名，兜底整段脱敏（fail-closed）
    if let Ok(text) = std::str::from_utf8(raw) {
        let lower = text.to_ascii_lowercase();
        for key in [
            "access_token",
            "refresh_token",
            "client_secret",
            "id_token",
            "code_verifier",
            "code=",
            "\"code\"",
        ] {
            if lower.contains(key) {
                return (
                    deterministic_placeholder("oauth_body", raw).into_bytes(),
                    true,
                );
            }
        }
    }
    (raw.to_vec(), false)
}

/// 对 JSON 树递归执行 OAuth 敏感字段确定性脱敏。
pub(crate) fn redact_oauth_json_value(value: &mut Value) -> bool {
    let mut changed = false;
    match value {
        Value::Object(map) => {
            for (k, v) in map.iter_mut() {
                if let Some(kind) = oauth_sensitive_kind(k) {
                    match v {
                        Value::Null => {}
                        Value::String(s) => {
                            *s = deterministic_placeholder(kind, s.as_bytes());
                            changed = true;
                        }
                        other => {
                            let raw = other.to_string();
                            *other = Value::String(deterministic_placeholder(kind, raw.as_bytes()));
                            changed = true;
                        }
                    }
                } else if redact_oauth_json_value(v) {
                    changed = true;
                }
            }
        }
        Value::Array(items) => {
            for item in items {
                if redact_oauth_json_value(item) {
                    changed = true;
                }
            }
        }
        _ => {}
    }
    changed
}

/// 对日志或崩溃消息中的常见凭据头模式做轻量脱敏，防止 panic 遗言或环形日志带出明文。
pub(crate) fn scrub_diagnostic_text(input: &str) -> String {
    let mut out = input.to_owned();
    for prefix in ["Bearer ", "bearer ", "sk-", "AIza"] {
        while let Some(idx) = out.find(prefix) {
            let start = idx + prefix.len();
            let end = out[start..]
                .find(|c: char| {
                    c.is_whitespace() || matches!(c, '"' | '\'' | ',' | ';' | ')' | ']' | '}')
                })
                .map_or(out.len(), |offset| start + offset);
            if end > start {
                let secret = &out[start..end];
                if secret.starts_with("<REDACTED:") {
                    break;
                }
                let replacement = deterministic_placeholder("secret", secret.as_bytes());
                out.replace_range(start..end, &replacement);
            } else {
                break;
            }
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn deterministic_redaction_preserves_equality_and_hides_plaintext() {
        let a1 = deterministic_placeholder("access_token", b"tok-alpha-123");
        let a2 = deterministic_placeholder("access_token", b"tok-alpha-123");
        let b1 = deterministic_placeholder("access_token", b"tok-beta-456");

        assert_eq!(a1, a2);
        assert_ne!(a1, b1);
        assert!(a1.starts_with("<REDACTED:access_token:len=13:fp="));
        assert!(a1.ends_with('>'));
        assert!(!a1.contains("tok-alpha"));
        assert!(!b1.contains("tok-beta"));
    }

    #[test]
    fn oauth_body_redacts_json_and_form_fields_deterministically() {
        let json_body = serde_json::json!({
            "access_token": "secret-access-1",
            "refresh_token": "secret-refresh-1",
            "client_secret": "secret-client-1",
            "id_token": "secret-id-1",
            "code": "secret-code-1",
            "code_verifier": "secret-verifier-1",
            "token_type": "Bearer",
            "expires_in": 3600
        });
        let raw = serde_json::to_vec(&json_body).unwrap();
        let (redacted_bytes, changed) = redact_oauth_body_bytes(&raw);
        assert!(changed);
        let text = String::from_utf8(redacted_bytes).unwrap();
        for secret in [
            "secret-access-1",
            "secret-refresh-1",
            "secret-client-1",
            "secret-id-1",
            "secret-code-1",
            "secret-verifier-1",
        ] {
            assert!(!text.contains(secret), "plaintext leaked: {secret}");
        }
        let parsed: Value = serde_json::from_str(&text).unwrap();
        assert_eq!(parsed["token_type"], "Bearer");
        assert_eq!(parsed["expires_in"], 3600);
        assert!(
            parsed["access_token"]
                .as_str()
                .unwrap()
                .starts_with("<REDACTED:access_token:len=15:fp=")
        );

        // Form-urlencoded body
        let form = b"grant_type=refresh_token&refresh_token=secret-refresh-1&client_secret=secret-client-1";
        let (redacted_form, form_changed) = redact_oauth_body_bytes(form);
        assert!(form_changed);
        let form_text = String::from_utf8(redacted_form).unwrap();
        assert!(!form_text.contains("secret-refresh-1"));
        assert!(!form_text.contains("secret-client-1"));
        // Same refresh_token value yields identical fingerprint across JSON and form!
        let parsed_form: std::collections::HashMap<_, _> =
            url::form_urlencoded::parse(form_text.as_bytes()).collect();
        assert_eq!(
            parsed_form.get("refresh_token").map(|s| s.as_ref()),
            parsed["refresh_token"].as_str()
        );
    }

    #[test]
    fn oauth_url_query_redacts_code_and_tokens() {
        let (url, changed) = redact_oauth_url(
            "https://auth.example.com/callback?code=auth-code-999&state=ok-state&code_verifier=ver-123",
        );
        assert!(changed);
        assert!(!url.contains("auth-code-999"));
        assert!(!url.contains("ver-123"));
        assert!(url.contains("state=ok-state"));
    }

    #[test]
    fn credential_headers_are_redacted_case_insensitively() {
        let mut pairs = vec![
            ("Authorization".to_owned(), b"Bearer top-secret".to_vec()),
            ("x-api-key".to_owned(), b"key-123".to_vec()),
            ("X-Goog-Api-Key".to_owned(), b"goog-456".to_vec()),
            ("Content-Type".to_owned(), b"application/json".to_vec()),
        ];
        assert!(redact_header_pairs(&mut pairs));
        assert!(!String::from_utf8_lossy(&pairs[0].1).contains("top-secret"));
        assert!(!String::from_utf8_lossy(&pairs[1].1).contains("key-123"));
        assert!(!String::from_utf8_lossy(&pairs[2].1).contains("goog-456"));
        assert_eq!(pairs[3].1, b"application/json");
    }
}
