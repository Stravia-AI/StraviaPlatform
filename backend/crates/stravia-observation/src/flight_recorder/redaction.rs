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
pub enum RedactionMode {
    /// 普通域：仅遮盖 HTTP 凭据头。
    Standard,
    /// OAuth / 鉴权域：入队前强制执行 Header + URL Query + Body（JSON/form-urlencoded）敏感字段确定性脱敏。
    OAuthAuth,
}

/// 生成带长度与进程盐短指纹的确定性脱敏占位符。
pub fn deterministic_placeholder(kind: &str, secret_bytes: &[u8]) -> String {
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
pub fn is_credential_header(name: &str) -> bool {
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
pub fn oauth_sensitive_kind(key: &str) -> Option<&'static str> {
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

/// 对紧凑字节对形式的 HTTP Header 原地执行确定性凭据头脱敏。
/// 所有协议域统一输出带长度与进程盐短指纹的确定性占位符 `<REDACTED:{kind}:len=N:fp=XXXXXXXX>`。
pub fn redact_header_pairs(headers: &mut [(String, Vec<u8>)]) -> bool {
    let mut redacted = false;
    for (name, value) in headers.iter_mut() {
        if is_credential_header(name) {
            let replacement = deterministic_placeholder(header_kind(name), value);
            value.clear();
            value.extend_from_slice(replacement.as_bytes());
            redacted = true;
        }
    }
    redacted
}

/// 对 OAuth URL 的 Query 参数执行确定性脱敏。
pub fn redact_oauth_url(raw_url: &str) -> (String, bool) {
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
pub fn redact_oauth_body_bytes(raw: &[u8]) -> (Vec<u8>, bool) {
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
pub fn redact_oauth_json_value(value: &mut Value) -> bool {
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

/// 对日志、崩溃消息、错误链与检查点诊断文本执行完整脱敏。
/// 优先复用 `interaction_observation::redact_text` 单一事实源（覆盖 Bearer/Basic、
/// 常见凭据键值对、URL userinfo 及无键前缀密钥），再补充脱敏诊断 URL 中的全部查询参数
/// 与 OAuth `code=` / `code_verifier=` 载荷，确保不因首处匹配提前终止而漏脱后续凭据。
pub fn scrub_diagnostic_text(input: &str) -> String {
    let urls_scrubbed = scrub_diagnostic_url_queries(input);
    let redacted = crate::interaction_observation::redact_text(&urls_scrubbed);
    scrub_oauth_code_assignments(&redacted)
}

fn scrub_diagnostic_url_queries(input: &str) -> String {
    let mut output = String::with_capacity(input.len());
    let mut cursor = 0usize;
    while let Some(rel) = input[cursor..].find("://") {
        let marker = cursor + rel;
        let url_start = input[cursor..marker]
            .char_indices()
            .rev()
            .find(|(_, c)| !(c.is_ascii_alphanumeric() || matches!(c, '+' | '-' | '.')))
            .map_or(cursor, |(idx, c)| cursor + idx + c.len_utf8());
        let url_end = input[marker + 3..]
            .find(|c: char| {
                c.is_whitespace()
                    || matches!(c, '"' | '\'' | ',' | ';' | ')' | ']' | '}' | '>' | '`')
            })
            .map_or(input.len(), |offset| marker + 3 + offset);
        let candidate = &input[url_start..url_end];
        if candidate.contains(['?', '#'])
            && let Ok(mut parsed) = url::Url::parse(candidate)
        {
            if let Some(raw_query) = parsed.query().map(str::to_owned) {
                let scrubbed_query = if raw_query.is_empty() {
                    "***".to_owned()
                } else {
                    raw_query
                        .split('&')
                        .map(|segment| match segment.split_once('=') {
                            Some((key, _))
                                if !key.is_empty()
                                    && key.len() <= 64
                                    && key.bytes().all(|b| {
                                        b.is_ascii_alphanumeric() || matches!(b, b'_' | b'-' | b'.')
                                    }) =>
                            {
                                format!("{key}=***")
                            }
                            _ => "***".to_owned(),
                        })
                        .collect::<Vec<_>>()
                        .join("&")
                };
                parsed.set_query(Some(&scrubbed_query));
            }
            if parsed.fragment().is_some() {
                parsed.set_fragment(Some("***"));
            }
            output.push_str(&input[cursor..url_start]);
            output.push_str(parsed.as_str());
            cursor = url_end;
        } else {
            output.push_str(&input[cursor..url_end]);
            cursor = url_end;
        }
    }
    output.push_str(&input[cursor..]);
    output
}

fn numeric_code(value: &str) -> bool {
    (1..=3).contains(&value.len()) && value.bytes().all(|b| b.is_ascii_digit())
}

fn error_code(value: &str) -> bool {
    value.len() <= 32
        && value.contains('_')
        && value
            .split('_')
            .all(|word| !word.is_empty() && word.bytes().all(|b| b.is_ascii_lowercase()))
}

fn diagnostic_code(prefix: &str, value: &str) -> bool {
    let Some(word) = prefix.split_whitespace().next_back() else {
        return false;
    };
    if word.eq_ignore_ascii_case("error") {
        error_code(value)
    } else {
        (word.eq_ignore_ascii_case("exit") || word.eq_ignore_ascii_case("status"))
            && numeric_code(value)
    }
}

fn masked(value: &str) -> bool {
    value == "***" || value.starts_with("<REDACTED:")
}

fn scrub_oauth_code_assignments(input: &str) -> String {
    // 支持普通及嵌套一层的 JSON；转义层中连续四个反斜杠或三个反斜杠加引号属于值。
    // 没有右引号时一直匹配到输入末尾，包括孤立的转义符。
    static JSON_CODE: LazyLock<regex::Regex> = LazyLock::new(|| {
        regex::Regex::new(concat!(
            r#"(?is)("code(?:_verifier)?"\s*:\s*")((?:[^"\\]|\\.)*)("|\\?\z)"#,
            r#"|(\\"code(?:_verifier)?\\"\s*:\s*\\")((?:[^\\]|\\{4}|\\{3}"|\\{2}|\\[^"\\])*)(\\"|\\?\z)"#,
        )).expect("OAuth JSON field pattern")
    });
    static ASSIGNMENT: LazyLock<regex::Regex> = LazyLock::new(|| {
        regex::Regex::new(r#"(?i)(?:^|[&?;,(\[{'"\s]|%3f|%26|%3b)(code(?:_verifier)?)(=|%3d)"#)
            .expect("OAuth assignment pattern")
    });
    static SEPARATOR: LazyLock<regex::Regex> = LazyLock::new(|| {
        regex::Regex::new(r#"(?i)[\s&;,'")\]}#]|%26|%3b"#).expect("OAuth value separator")
    });
    static OAUTH_CONTEXT: LazyLock<regex::Regex> = LazyLock::new(|| {
        regex::Regex::new(
            r"(?i)\b(?:oauth2?|authorization_code|grant_type|redirect_uri|code_verifier)\b",
        )
        .expect("OAuth context pattern")
    });
    let oauth = OAUTH_CONTEXT.is_match(input);
    let json = JSON_CODE.replace_all(input, |caps: &regex::Captures<'_>| {
        let (field, [prefix, value, suffix]) = caps.extract::<3>();
        let closed = suffix.ends_with('"');
        let diagnostic = !oauth && (numeric_code(value) || error_code(value));
        if closed && (masked(value) || diagnostic) {
            field.to_owned()
        } else {
            format!("{prefix}***{}", if closed { suffix } else { "" })
        }
    });
    let input = json.as_ref();
    let bytes = input.as_bytes();
    let mut output = String::with_capacity(input.len());
    let mut copied_through = 0usize;
    let mut i = 0usize;
    while let Some(caps) = ASSIGNMENT.captures_at(input, i) {
        let field = caps.get(0).unwrap();
        let start = field.end();
        let quoted = matches!(bytes.get(start), Some(b'"' | b'\''));
        let (value_start, value_end) = if quoted {
            let end = crate::interaction_observation::quoted_value_end(bytes, start, bytes[start]);
            (start + 1, end.map_or(input.len(), |index| index - 1))
        } else {
            (
                start,
                SEPARATOR
                    .find_at(input, start)
                    .map_or(input.len(), |m| m.start()),
            )
        };
        let value = &input[value_start..value_end];
        let tail = &input[value_end..];
        let diagnostic = !oauth
            && !quoted
            && caps[1].eq_ignore_ascii_case("code")
            && &caps[2] == "="
            && field.as_str().starts_with(char::is_whitespace)
            && !tail.starts_with(['&', ';', '#', '%'])
            && diagnostic_code(&input[..field.start()], value);
        let already_masked = (!quoted || !tail.is_empty()) && masked(value);
        if !value.is_empty() && !already_masked && !diagnostic {
            output.push_str(&input[copied_through..value_start]);
            output.push_str("***");
            copied_through = value_end;
        }
        i = value_end;
    }
    output.push_str(&input[copied_through..]);
    output
}

/// 对结构化错误因果节点执行诊断脱敏。
pub fn scrub_error_cause(
    mut cause: super::checkpoints::ErrorCause,
) -> super::checkpoints::ErrorCause {
    cause.message = scrub_diagnostic_text(&cause.message);
    cause.upstream_code = cause.upstream_code.map(|code| scrub_diagnostic_text(&code));
    cause
}

/// 对检查点中的全部诊断文本字段执行脱敏。
pub fn scrub_checkpoint(checkpoint: &mut super::checkpoints::DecisionCheckpoint) {
    use super::checkpoints::DecisionCheckpoint;
    match checkpoint {
        DecisionCheckpoint::PlatformStep {
            outcome, details, ..
        } => {
            *outcome = scrub_diagnostic_text(outcome);
            for (key, value) in details.iter_mut() {
                if oauth_sensitive_kind(key).is_some()
                    || is_credential_header(key)
                    || crate::interaction_observation::is_credential_key(key)
                {
                    *value = "***".to_owned();
                } else {
                    *value = scrub_diagnostic_text(value);
                }
            }
        }
        DecisionCheckpoint::ProtocolAndProjection { lossy_warnings, .. } => {
            for warning in lossy_warnings {
                warning.reason = scrub_diagnostic_text(&warning.reason);
            }
        }
        DecisionCheckpoint::RoutingSelection {
            candidates,
            failover_reason,
            ..
        } => {
            if let Some(reason) = failover_reason {
                *reason = scrub_diagnostic_text(reason);
            }
            for candidate in candidates {
                if let Some(reason) = &mut candidate.exclusion_reason {
                    *reason = scrub_diagnostic_text(reason);
                }
            }
        }
        DecisionCheckpoint::Attribution {
            rejected_candidates,
            ..
        } => {
            for candidate in rejected_candidates {
                candidate.reason = scrub_diagnostic_text(&candidate.reason);
            }
        }
        DecisionCheckpoint::TimingAndHeaders {
            troubleshooting_headers,
            ..
        } => {
            for (_, value) in troubleshooting_headers {
                *value = scrub_diagnostic_text(value);
            }
        }
        DecisionCheckpoint::LinkedPlatformOp(linked) => {
            linked.reason = scrub_diagnostic_text(&linked.reason);
        }
        DecisionCheckpoint::RuntimeSnapshot { .. }
        | DecisionCheckpoint::IngressParse { .. }
        | DecisionCheckpoint::HookAndRedaction { .. }
        | DecisionCheckpoint::PrefixDiagnostics { .. } => {}
    }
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

    #[test]
    fn encoded_quoted_and_truncated_oauth_fields_are_scrubbed() {
        for input in [
            "redirect failed: %3Fcode=4/fixturePRIVATE",
            "query=%26code=4/fixturePRIVATE&state=ok",
            "https://auth.example.test/callback%3Fcode=4/fixturePRIVATE",
            "/login?next=%2Fcallback%3Fcode%3D4%2FfixturePRIVATE",
            "payload %26code_verifier=fixturePRIVATE",
            r#"oauth callback code="4/fixturePRIVATE""#,
            "received code='4/fixturePRIVATE'",
            r#"pkce code_verifier="fixturePRIVATE""#,
            r#"upstream body="{\"code\":\"4/fixturePRIVATE\",\"grant_type\":\"authorization_code\"}""#,
            r#"{"grant_type":"authorization_code","code":"4/fixturePRIVATE"#,
            r#"{\"code\":\"a\\\"PRIVATE\"}"#,
            r#"{\"code_verifier\":\"fixturePRIVATE"#,
            r#"code_verifier='unclosed\' PRIVATE"#,
            r#"code="unclosed\" PRIVATE"#,
            "%3bCoDe_VeRiFiEr%3dPRIVATE",
        ] {
            let output = scrub_diagnostic_text(input);
            assert!(!output.contains("PRIVATE"), "{output}");
        }
        for (input, expected) in [
            (
                "%3fcode%3dabc%26state=ok%3Bcode=abc%3bnext",
                "%3fcode%3d***%26state=ok%3Bcode=***%3bnext",
            ),
            (
                r#"code="a\"b c" code_verifier='x\'y'"#,
                r#"code="***" code_verifier='***'"#,
            ),
            (r#"code='truncated tail"#, "code='***"),
            (r#"{"code":"rate_limit_exceeded"#, r#"{"code":"***"#),
            (r#"{\"code\":\"429"#, r#"{\"code\":\"***"#),
            (r#"oauth {"code":"429"}"#, r#"oauth {"code":"***"}"#),
            (
                r#"{"code_verifier":"rate_limit_exceeded"}"#,
                r#"{"code_verifier":"***"}"#,
            ),
            (r#"{"code":"AbCd1234_mixed"}"#, r#"{"code":"***"}"#),
        ] {
            assert_eq!(scrub_diagnostic_text(input), expected);
        }
    }

    #[test]
    fn preserves_closed_diagnostic_codes_and_redaction_markers() {
        for input in [
            r#"{"error":{"message":"Rate limit reached","type":"rate_limit_error","code":"rate_limit_exceeded"}}"#,
            r#"{"code":"context_length_exceeded"}"#,
            r#"{"code":"invalid_api_key"}"#,
            r#"{"code":"429"}"#,
            r#"{\"code\":\"invalid_request_error\"}"#,
            r#"{"code":"<REDACTED:code:len=13:fp=abcd1234>"}"#,
            r#"{"code_verifier":"<REDACTED:code_verifier:len=13:fp=abcd1234>"}"#,
            "Status\tcode=429 Error\ncode=context_length_exceeded ERROR code=invalid_request_error",
        ] {
            assert_eq!(scrub_diagnostic_text(input), input);
        }
    }

    #[test]
    fn diagnostic_codes_are_not_oauth_credentials() {
        let diagnostic = "exit code=1 status code=429 error code=rate_limit_exceeded";
        assert_eq!(scrub_diagnostic_text(diagnostic), diagnostic);
        for input in [
            "?code=sample",
            "&code=sample",
            ";code=sample",
            "code=sample",
            "request code=sample",
            "error code=sampleX2398oauthLongValue",
            "OAuth error code=sample_value",
            "error code=sample_value&state=ok",
            "status code_verifier=sample",
            r#"callback {"code":"sample"}"#,
        ] {
            assert!(!scrub_diagnostic_text(input).contains("sample"), "{input}");
        }
    }

    #[test]
    fn scrub_diagnostic_text_redacts_multiple_occurrences_and_all_b2_vectors() {
        let ghp = format!("ghp_{}", "a1".repeat(18));
        let fine = format!("github_pat_{}_{}", "X".repeat(22), "B".repeat(59));
        let input = format!(
            "first Bearer <REDACTED:secret:len=5:fp=12345678> then Bearer real_second_token \
             Basic dXNlcjpwYXNz \
             grant_type=refresh_token&refresh_token=rt_secret_123&client_secret=cs_secret_456&access_token=at_secret_789&api_key=ak_secret_000&code=auth_code_999&code_verifier=ver_secret_111 \
             x-api-key: raw_header_key_222 \
             https://alice:hunter2@auth.example.com/token?code=url_code_333&sig=url_sig_444#frag_secret_555 \
             {ghp} {fine} sk-ant-api03-REALKEY1234567890 AIzaSyREALGOOGLEKEY123456789 \
             status_code=503 error_code=upstream_failed"
        );
        let scrubbed = scrub_diagnostic_text(&input);
        for leaked in [
            "real_second_token",
            "dXNlcjpwYXNz",
            "rt_secret_123",
            "cs_secret_456",
            "at_secret_789",
            "ak_secret_000",
            "auth_code_999",
            "ver_secret_111",
            "raw_header_key_222",
            "alice",
            "hunter2",
            "url_code_333",
            "url_sig_444",
            "frag_secret_555",
            ghp.as_str(),
            fine.as_str(),
            "sk-ant-api03-REALKEY1234567890",
            "AIzaSyREALGOOGLEKEY123456789",
        ] {
            assert!(!scrubbed.contains(leaked), "leaked {leaked} in: {scrubbed}");
        }
        assert!(scrubbed.contains("status_code=503"), "{scrubbed}");
        assert!(
            scrubbed.contains("error_code=upstream_failed"),
            "{scrubbed}"
        );
    }

    #[test]
    fn scrub_diagnostic_text_redacts_opaque_valueless_url_queries() {
        for (input, secret) in [
            (
                "callback failed: https://auth.example.com/cb?OPAQUE_SECRET_999",
                "OPAQUE_SECRET_999",
            ),
            (
                "callback failed: https://auth.example.com/cb?state=ok&OPAQUE_SECRET_999",
                "OPAQUE_SECRET_999",
            ),
            (
                "callback failed: https://auth.example.com/cb?=RAW_SECRET_888",
                "RAW_SECRET_888",
            ),
        ] {
            let scrubbed = scrub_diagnostic_text(input);
            assert!(
                !scrubbed.contains(secret),
                "opaque query leaked {secret} in: {scrubbed}"
            );
            assert!(scrubbed.contains("?"), "{scrubbed}");
            assert!(scrubbed.contains("***"), "{scrubbed}");
        }
    }
}
