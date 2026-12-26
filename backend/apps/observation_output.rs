//! 观测中的正文、事件和诊断均可包含外部输入。CLI 终端输出与参数校验共用同一递归边界。
use super::credential_text;
use serde_json::Value;

fn key_prefix(word: &str) -> bool {
    [
        "secret", "access", "auth", "private", "api", "session", "signing",
    ]
    .iter()
    .any(|prefix| word.eq_ignore_ascii_case(prefix))
}

fn compound_key(word: &str) -> bool {
    // 只豁免完整自然词，不把任意小写 *key 当作普通名称。
    word.len() > 3
        && word
            .get(word.len() - 3..)
            .is_some_and(|end| end.eq_ignore_ascii_case("key"))
        && !["monkey", "donkey", "hockey", "turkey", "whiskey", "jockey"]
            .iter()
            .any(|plain| word.eq_ignore_ascii_case(plain))
}

// 整键允许大小写和分隔符变体；后缀必须从分隔符开始，不能误伤普通名称。
fn secret_key(key: &str) -> bool {
    // 规范整键最长 18 字节；超长字段只检查末段，不为正文单词分配字符串。
    let mut normalized = [0u8; 24];
    let mut n = 0;
    for b in key.bytes().filter(u8::is_ascii_alphanumeric) {
        if n == normalized.len() {
            break;
        }
        normalized[n] = b.to_ascii_lowercase();
        n += 1;
    }
    let canonical = std::str::from_utf8(&normalized[..n]).expect("ASCII key");
    compound_key(canonical)
        || matches!(
            canonical,
            "authorization"
                | "proxyauthorization"
                | "credential"
                | "credentials"
                | "cookie"
                | "setcookie"
                | "xapikey"
                | "password"
                | "secret"
                | "token"
                | "ticket"
                | "downloadurl"
                | "debugpayload"
                | "debugbundle"
                | "platformerror"
                | "accesstoken"
                | "refreshtoken"
                | "idtoken"
                | "authtoken"
                | "xauthtoken"
                | "key"
                | "baseurl"
                | "proxyurl"
                | "rawkey"
                | "callbackurl"
                | "authorizationcode"
                | "vendoroptions"
                | "adaptercredentials"
                | "baseurloverride"
                | "modelssource"
                | "headers"
                | "errormessage"
                | "err"
                | "clientsecret"
        )
        || key
            .rsplit(|ch: char| !ch.is_alphanumeric())
            .next()
            .is_some_and(|suffix| {
                [
                    "token",
                    "ticket",
                    "secret",
                    "password",
                    "authorization",
                    "cookie",
                    "credentials",
                    "credential",
                    "accesstoken",
                    "refreshtoken",
                    "clientsecret",
                ]
                .iter()
                .any(|name| suffix.eq_ignore_ascii_case(name))
                    || compound_key(suffix)
            })
        || {
            // 只看末尾两段，分隔符不要求相同；单独的 key 后缀不是凭据。
            let mut parts = key
                .rsplit(|ch: char| !ch.is_alphanumeric())
                .filter(|part| !part.is_empty());
            matches!((parts.next(),parts.next()),(Some(last),Some(first)) if last.eq_ignore_ascii_case("key") && key_prefix(first))
        }
}

// flight_recorder 只产生小写 kind、十进制长度和 8 位小写十六进制指纹。
fn recorder_placeholder(value: &str) -> bool {
    let Some((kind, rest)) = value
        .strip_prefix("<REDACTED:")
        .and_then(|v| v.strip_suffix('>'))
        .and_then(|v| v.split_once(":len="))
    else {
        return false;
    };
    let Some((len, fp)) = rest.split_once(":fp=") else {
        return false;
    };
    !kind.is_empty()
        && kind
            .bytes()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'_')
        && !len.is_empty()
        && len.bytes().all(|b| b.is_ascii_digit())
        && fp.len() == 8
        && fp
            .bytes()
            .all(|b| b.is_ascii_digit() || matches!(b, b'a'..=b'f'))
}

// 候选只扫描到第一个尖括号，密集或截断的前缀也保持线性。
fn after_recorder(text: &str) -> Option<&str> {
    let tail = text.strip_prefix("<REDACTED:")?;
    let end = tail.find(['<', '>'])? + "<REDACTED:".len() + 1;
    recorder_placeholder(&text[..end]).then_some(&text[end..])
}

fn status_suffix(text: &str) -> bool {
    let Some(status) = text.strip_prefix(" failed with ") else {
        return false;
    };
    let status = status.strip_prefix("status ").unwrap_or(status);
    status.len() == 3 && status.bytes().all(|b| b.is_ascii_digit())
}

// 仅放行完整的确定性指纹或严格有界的 `***`。
// 永不豁免 `[redacted]`、多值头续接（如 `Cookie: ***; sid=...`）、换行/Unicode 空白或裸尾随 token。
fn strict_masked_value(
    text: &str,
    key_start: usize,
    key_end_ch: char,
    sep: Option<char>,
    after_sep: &str,
    valid_json: &mut Option<bool>,
) -> bool {
    let rest = after_sep.trim_start_matches([' ', '\t']);
    if let Some(after) = after_recorder(rest) {
        let suffix = after.trim_end_matches([' ', '\t']);
        return suffix.is_empty() || suffix == "." || status_suffix(suffix);
    }
    if let Some(after_quote) = rest
        .strip_prefix("\"***\"")
        .or_else(|| after_recorder(rest.strip_prefix('"')?)?.strip_prefix('"'))
    {
        let trimmed = after_quote.trim_start_matches([' ', '\t']);
        if trimmed.is_empty() {
            return true;
        }
        let json_trimmed = after_quote.trim_start_matches([' ', '\t', '\r', '\n']);
        return sep == Some(':')
            && key_end_ch == '"'
            && key_start > 0
            && text.as_bytes()[key_start - 1] == b'"'
            && json_trimmed.starts_with([',', '}', ']'])
            && text.trim_start().starts_with(['{', '['])
            && *valid_json.get_or_insert_with(|| {
                serde_json::from_str::<serde::de::IgnoredAny>(text).is_ok()
            });
    }
    if let Some(after_quote) = rest.strip_prefix("'***'") {
        return after_quote.trim_matches([' ', '\t']).is_empty();
    }
    if let Some(after_stars) = rest.strip_prefix("***") {
        let trimmed = after_stars.trim_matches([' ', '\t']);
        return trimmed.is_empty() || trimmed == ".";
    }
    false
}

pub(super) fn sensitive(text: &str) -> bool {
    sensitive_inner(text, false)
}

fn sensitive_value(text: &str) -> bool {
    sensitive_inner(text, true)
}

fn sensitive_inner(text: &str, allow_masked_placeholder: bool) -> bool {
    // 按 Unicode 空白重置 URL 状态，括号、逗号、路径内的 // 不能截断已有地址。
    // 每个单词只在结束时判断一次，不从每个分隔符反复搜索剩余文本。
    let mut url = false;
    let mut userinfo = false;
    let mut word = None;
    let mut prefix = false;
    let mut in_word = false;
    let mut valid_json: Option<bool> = None;
    // 已完整校验的查询及占位符不能将 kind 再解释成赋值；仍须检查后续正文。
    let mut checked_until = 0;
    for (i, ch) in text.char_indices() {
        if i < checked_until {
            continue;
        }
        if allow_masked_placeholder
            && ch == '<'
            && !in_word
            && word.is_none()
            && let Some(after) = after_recorder(&text[i..])
            && (after.is_empty()
                || after.starts_with(char::is_whitespace)
                || after.starts_with(['.', ',', '"', '\'', ')', ']', '}']))
        {
            checked_until = text.len() - after.len();
            prefix = false;
            in_word = false;
            continue;
        }
        if text[i..].starts_with("/observations/debug-bundles/") {
            return true;
        }
        if credential_text::credential_at(text.as_bytes(), i, !allow_masked_placeholder) {
            return true;
        }
        if ch.is_ascii_alphanumeric() || matches!(ch, '-' | '_' | '.') {
            word.get_or_insert(i);
        } else if let Some(start) = word.take() {
            let name = &text[start..i];
            if (matches!(ch, ':' | '=' | '"' | '\'' | '\\') || ch.is_whitespace())
                && (secret_key(name) || credential_text::compound_label(name))
            {
                let rest = text[i..].trim_start_matches(['"', '\'', '\\']).trim_start();
                if let Some((sep, after_sep)) = rest
                    .strip_prefix(':')
                    .map(|after| (':', after))
                    .or_else(|| rest.strip_prefix('=').map(|after| ('=', after)))
                {
                    if !(allow_masked_placeholder
                        && strict_masked_value(
                            text,
                            start,
                            ch,
                            Some(sep),
                            after_sep,
                            &mut valid_json,
                        ))
                    {
                        return true;
                    }
                } else if ch.is_whitespace()
                    && !rest.is_empty()
                    && !(allow_masked_placeholder
                        && strict_masked_value(text, start, ch, None, rest, &mut valid_json))
                    && (name.contains(['.', '-', '_'])
                        || credential_text::compound_label(name)
                        || (!allow_masked_placeholder
                            && (name.eq_ignore_ascii_case("authorization")
                                || name.eq_ignore_ascii_case("ticket")
                                || compound_key(name)
                                || (prefix && name.eq_ignore_ascii_case("key")))))
                {
                    return true;
                }
            }
            prefix = ch.is_whitespace()
                && key_prefix(name.rsplit(['.', '-', '_']).next().unwrap_or_default());
        } else if !ch.is_whitespace() {
            prefix = false;
        }
        let tail = &text[i..];
        if ch.is_whitespace() {
            url = false;
            userinfo = false;
        } else if ch == '@' && userinfo {
            return true;
        } else if tail.starts_with(":/")
            || tail.starts_with(":\\")
            || (tail.starts_with("//") && !in_word)
        {
            url = true;
        } else if url && matches!(ch, '@' | '?' | '#') {
            let query = tail[1..]
                .split(char::is_whitespace)
                .next()
                .unwrap_or_default();
            if ch != '?'
                || !allow_masked_placeholder
                || credential_text::sensitive_query(query, Some(recorder_placeholder))
            {
                return true;
            }
            checked_until = i + 1 + query.len();
            url = false;
        }
        match ch {
            ':' => userinfo = true,
            '/' | '\\' => userinfo = false,
            _ => {}
        }
        // 组合标记仅延续已有单词，孤立标记不能遮住紧随其后的无协议 URL。
        // U+0345 同时具有 Alphabetic 属性，必须先判断是否为组合标记。
        in_word = match ch {
            '\u{0300}'..='\u{036f}'
            | '\u{1ab0}'..='\u{1aff}'
            | '\u{1dc0}'..='\u{1dff}'
            | '\u{20d0}'..='\u{20ff}'
            | '\u{fe20}'..='\u{fe2f}' => in_word,
            _ => ch.is_alphanumeric(),
        };
    }
    false
}

pub(super) fn scrub(value: &mut Value) {
    match value {
        Value::Object(fields) => {
            fields.retain(|key, v| {
                if sensitive(key) {
                    return false;
                }
                if v.is_null() || v.as_str().is_some_and(recorder_placeholder) {
                    return true;
                }
                if secret_key(key) || (key == "error" && v.is_string()) {
                    *v = Value::String("[redacted]".into());
                } else {
                    scrub(v);
                }
                true
            });
        }
        Value::Array(items) => items.iter_mut().for_each(scrub),
        Value::String(text) if sensitive_value(text) => *text = "[redacted]".into(),
        _ => {}
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn nested_queries_and_ambiguous_separators_never_reach_output() {
        let urls = [
            "next=https%3A%2F%2Fuser%3Aplaceholder%40app.test%2Fpath",
            "next=https%3A%2F%2Fapp.test%2Fcb%3Fcode%3Dplaceholder",
            "next=%252F%252Ftest%253Aplaceholder%2540app.test",
            "next=%23placeholder",
            "next=secret%3Dplaceholder",
            "v=1;X-Amz-Signature=placeholder",
            "v=1;sig=placeholder",
            "v=1&amp;sig=placeholder",
            "page=2?code=placeholder",
            r"page=2\u0026code=placeholder",
        ];
        let check = |query: &str| {
            let text = format!("GET https://auth.example.test/login?{query}");
            assert!(credential_text::sensitive(&text), "{query}");
            assert!(sensitive_value(&text), "{query}");
            let mut value = serde_json::json!({"default_prompt":text});
            super::super::web_output::scrub_public(&mut value);
            assert_eq!(value["default_prompt"], "[redacted]");
        };
        for query in urls {
            check(query);
        }
        for key in [
            "code",
            "code_verifier",
            "session",
            "pwd",
            "pass",
            "sas",
            "jwt",
            "sid",
            "session_id",
            "auth_code",
            "oauth_code",
            "hmac",
            "sig",
            "X-Amz-Signature",
            "client_secret",
        ] {
            for sep in ["&", "&amp;", ";"] {
                check(&format!("page=2{sep}{key}=placeholder"));
            }
            check(&format!(
                "next=https%3A%2F%2Fapp.test%2Fcb%3F{key}%3Dplaceholder"
            ));
        }
        for opaque in [
            "a:b",
            "a/b",
            "a?b",
            "a#b",
            "a@b",
            "a=b",
            "a;b",
            "非标量",
            "abc0123456789aBcDeFgHiJkLmNopQrStUvXyZ123",
        ] {
            assert!(sensitive_value(&format!(
                "https://example.test/?page={opaque}"
            )));
        }
        assert!(!sensitive_value(
            "GET https://example.test/?page=2&limit=20&lang=en failed"
        ));
    }

    #[test]
    fn diagnostic_labels_reject_compound_credentials_in_values() {
        for label in [
            "apiKey",
            "secretKey",
            "privateKey",
            "accessKey",
            "authKey",
            "sessionKey",
            "signingKey",
            "accessToken",
            "refreshToken",
        ] {
            assert!(
                sensitive_value(&format!("{label} PLACEHOLDER_SECRET")),
                "{label}"
            );
        }
        for text in [
            "hotkey disabled",
            "Invalid API key provided",
            "Authorization failed with status 403",
            "ticket expired",
        ] {
            assert!(!sensitive_value(text));
        }
    }

    #[test]
    fn recorder_boundary_does_not_hide_relative_urls() {
        for tail in [
            "?sig=PLACEHOLDER_SIG",
            "?code=PLACEHOLDER_CODE",
            "#PLACEHOLDER_SECRET",
        ] {
            let text = format!("a<REDACTED:x:len=1:fp=00000000>//host.test/path{tail}");
            assert!(sensitive_value(&text));
            let mut value = serde_json::json!(text);
            scrub(&mut value);
            assert_eq!(value, "[redacted]");
        }
    }

    #[test]
    fn natural_token_suffixes_are_not_credentials() {
        for text in ["notoken fallback", "subtoken count", "multitoken prompt"] {
            assert!(!sensitive_value(text), "{text}");
            let mut value = serde_json::json!(text);
            super::super::web_output::scrub_public(&mut value);
            assert_eq!(value, text);
        }
    }

    #[test]
    fn bounded_recorder_placeholders_survive_in_diagnostics() {
        for text in [
            "Authorization: <REDACTED:authorization:len=32:fp=12ab34cd> failed with 401",
            r#"{"access_token":"<REDACTED:access_token:len=32:fp=12ab34cd>","error":"invalid_grant"}"#,
            "https://oauth.example.test/token?code=<REDACTED:code:len=32:fp=12ab34cd>",
            "https://oauth.example.test/token?code=%3CREDACTED%3Acode%3Alen%3D32%3Afp%3D12ab34cd%3E&page=2",
            "https://oauth.example.test/token?access_token=<REDACTED:access_token:len=32:fp=12ab34cd>&lang=en",
        ] {
            assert!(!sensitive_value(text), "{text}");
        }
        for text in [
            "Authorization: <REDACTED:authorization:len=32:fp=12ab34cd> failed with 401 sk-test-placeholder",
            "Authorization: <REDACTED:authorization:len=32:fp=12ab34cd> placeholder",
            r#"{"access_token":"<REDACTED:access_token:len=32:fp=12ab34cd>tail"}"#,
            r#"{"access_token":"<REDACTED:access_token:len=32:fp=12ab34cd>","password":"placeholder"}"#,
            "https://oauth.example.test/token?code=<REDACTED:code:len=32:fp=12ab34cd>tail",
            "https://oauth.example.test/token?code=%3CREDACTED%3Acode%3Alen%3D32%3Afp%3D12ab34cd%3E&sid=placeholder",
        ] {
            assert!(sensitive_value(text), "{text}");
        }
    }

    #[test]
    fn public_diagnostic_text_and_bounded_fingerprints() {
        for message in [
            "ticket=<REDACTED:a:len=1:fp=12345678> placeholder",
            "Authorization: <REDACTED:authorization:len=1:fp=12345678>\nplaceholder",
            "ticket=<REDACTED:a:len=1:fp=12345678>\u{00a0}placeholder",
            "token=placeholder <REDACTED:a:len=1:fp=12345678>",
        ] {
            assert!(sensitive_value(message));
        }
        for message in [
            "Invalid API key provided",
            "Authorization failed with status 403",
            "ticket expired",
            "hotkey disabled",
            "GET https://api.example.test/models?page=2 failed",
            "access_token=<REDACTED:access_token:len=32:fp=12ab34cd>",
            "Authorization: <REDACTED:authorization:len=0:fp=abcdef01>",
        ] {
            let mut value = serde_json::json!({"message":message});
            scrub(&mut value);
            assert_eq!(value["message"], message);
        }
        for message in [
            "access_token=<REDACTED:access_token:len=32:fp=12ab34cd> sk-test-placeholder",
            "ticket=<REDACTED:a:len=1:fp=12345678>tail",
            "ticket=<REDACTED:A:len=1:fp=12345678>",
            "ticket=<REDACTED:a:len=:fp=12345678>",
            "ticket=<REDACTED:a:len=1:fp=1234567>",
            "ticket=<REDACTED:a:len=1:fp=1234567G>",
            "GET https://api.example.test/models?page=2&sig=placeholder",
            "https://example.test/?%74oken=placeholder",
        ] {
            assert!(sensitive_value(message), "{message}");
        }
    }
    #[test]
    fn text_and_key_boundaries_are_shared_by_body_stream_and_preview() {
        for stem in [
            "secret", "access", "auth", "private", "api", "session", "signing",
        ] {
            for sep in ["", " ", "\t\u{3000}", ".", "-", "_"] {
                let key = format!("{stem}{sep}Key");
                assert!(sensitive(&format!("{key} MARK")));
                assert!(secret_key(&key));
            }
        }
        for text in [
            "customkey MARK",
            "vendorsecretkey MARK",
            "X-Auth-Token private",
            "vendor.token private",
            "ticket=private",
            "ticket private",
            "vendor..api--key private",
            "/api/v1/observations/debug-bundles/private",
            "vendor.api.key private",
            "vendor_api-key private",
            "vendor-PRIVATE.key: private",
            "accessToken: private",
            "(//host/a)b?private)",
            "说明，//user:private@host",
            "a,//host/a//b#private",
            "https:/host/x?private",
            "//host/x)@private",
            "\u{0345}//host/x?private",
            "(\u{0345}\u{0301}//host/x#private)",
            "\u{0301}//host/x?private",
            "cafe\u{0301}，//host/x#private",
        ] {
            assert!(sensitive(text));
        }
        for text in [
            "basic",
            "monkey MARK",
            "donkey MARK",
            "hockey MARK",
            "turkey MARK",
            "key MARK",
            "foo key MARK",
            "auth : key MARK",
            "vendor.token",
            "vendor.api.key   ",
            "vendor_api-key",
            "Bearer",
            "org//model#v1",
            "组织//model#v1",
            "café//model#v1",
            "α\u{0345}//model#v1",
            "cafe\u{0301}//model#v1",
            "cafe\u{0301}\u{0327}//model#v1",
            "Search // Docs",
            "org//model#v2",
            r#"{"id":"工具/一"}"#,
            "https://host/path\u{3000}#v1",
        ] {
            assert!(!sensitive(text), "{text}");
        }
        let mut composite = serde_json::json!({"vendor.api.key":"private","vendor_api-key":"private","vendor-PRIVATE.key":"private","rule":"vendor.token","example":"vendor.token private"});
        scrub(&mut composite);
        assert!(!composite.to_string().contains("private"));
        assert_eq!(composite["rule"], "vendor.token");
        let mut value = serde_json::json!({"error":null,"next_cursor":"工具/一","other":[{"Set-Cookie":"private","accessToken":"private","vendor.token":"private","X-Auth-Token":"private","prefix_api_key":"private"},"X-Auth-Token private"]});
        scrub(&mut value);
        assert!(!value.to_string().contains("private"));
        assert_eq!(value["next_cursor"], "工具/一");
        assert_eq!(value.get("error"), Some(&Value::Null));
    }

    #[test]
    fn nested_external_text_does_not_leak_or_corrupt_identity() {
        let mut value = serde_json::json!({"id":"Bearer", "name":"Name#v1/#v2", "base_url":null,"error":null,"token":null,"unknown":["prefix https:/user:private@host/path", "https://host/a)b#private", "https://host/path?private", "Bearer private", "token: private", {"access_token":"private"}, {"error":{"source":"upstream","message":"Bearer private"}}, {"error":{"source":"upstream","message":"retry"}}]});
        scrub(&mut value);
        assert!(!value.to_string().contains("private"));
        assert_eq!(value["id"], "Bearer");
        assert_eq!(value["name"], "Name#v1/#v2");
        assert_eq!(value["unknown"][6]["error"]["message"], "[redacted]");
        assert_eq!(value["unknown"][7]["error"]["message"], "retry");
        for key in ["error", "token", "base_url"] {
            assert_eq!(value.get(key), Some(&Value::Null));
        }
    }

    #[test]
    fn masked_placeholders_are_strictly_bounded_and_reject_all_bypass_pocs() {
        for safe in [
            "token: ***",
            "token=***",
            "token=***.",
            "github_token=***",
            "X-Auth-Token ***",
            "Authorization: ***",
            "Cookie: ***",
            r#"{"api_key":"***"}"#,
            r#"{"api_key": "***", "ok": true}"#,
            r#"[{"api_key":"***"}]"#,
            "api_key=\"***\"",
            "api_key='***'",
            "retry",
            "vision upstream down",
            "Compaction capacity is exhausted.",
        ] {
            assert!(!sensitive_value(safe), "expected safe value: {safe}");
        }
        // 严格边界：CLI 参数和 JSON 对象键永不豁免 `***` 或 `[redacted]`。
        for strict_blocked in [
            "api_key=***",
            "api_key=*** sk-ant-real-key",
            "access_token=[redacted]",
            "Authorization: [redacted] REAL_TOKEN_123",
        ] {
            assert!(
                sensitive(strict_blocked),
                "expected strict block: {strict_blocked}"
            );
        }
        // B1 / R1 全部 PoC 反例：值路径也必须严格拦截。
        for unsafe_text in [
            "api_key=*** sk-ant-api03-REALKEY1234567890",
            "Authorization: *** eyJhbGciOiJIUzI1NiJ9.REAL_PAYLOAD.REAL_SIG",
            "Cookie: ***; sid=REAL_SESSION_COOKIE_9f8e7d6c",
            "Set-Cookie: ***; session=REAL_COOKIE_VALUE",
            "api_key=\"***\" REAL_SECRET_12345",
            "X-Auth-Token \"***\" REAL_TOKEN_123",
            "password=***\nREAL_PASSWORD_123",
            "api_key=***\u{00A0}REAL_SECRET_123",
            "token=***;REAL_TOKEN_123",
            "token=***,REAL_TOKEN_123",
            "token=***)REAL_TOKEN_123",
            "token=***. REAL_TOKEN_123",
            "Authorization: [redacted] REAL_TOKEN_123",
            "access_token=[redacted]",
            "token=[redacted]extra",
            r#"{"api_key":"***"} REAL_SECRET"#,
            r#"{"api_key":"***" REAL_SECRET}"#,
            r#"{"Cookie":"***; sid=REAL"}"#,
            r#"{"Authorization":"*** eyJhbGciOiJIUzI1NiJ9.REAL_PAYLOAD.REAL_SIG"}"#,
            r#"{"api_key":"***","next":"sk-ant-api03-REALKEY1234567890"}"#,
            "github_token=***secret",
            "github_token=***-real",
            "github_token=***_real",
            "github_token=****",
            "github_token=***.secret",
            r#"{"api_key":"***secret"}"#,
            "github_token=***; api_key=real_secret",
            "github_token=*** Bearer real_secret",
            "github_token=ghp_123456789012345678901234567890123456",
            // R1 无键前缀密钥
            "Invalid API key: sk-ant-api03-REALKEY1234567890",
            "Invalid API key: *** sk-ant-REALKEY",
            "Upstream rejected sk-live-REALKEY1234567890",
            "Upstream rejected sk-1234567890abcdef1234",
            "Google error for AIzaSyREALGOOGLEKEY123456789",
            "Slack failure xoxb-123456789012-1234567890123-AbCdEfGhIjKl",
            "AWS key AKIAIOSFODNN7EXAMPLE failed",
            "JWT eyJhbGciOiJIUzI1NiJ9.REAL_PAYLOAD.REAL_SIG rejected",
        ] {
            assert!(
                sensitive_value(unsafe_text),
                "expected unsafe value: {unsafe_text}"
            );
            assert!(
                sensitive(unsafe_text),
                "expected strict sensitive: {unsafe_text}"
            );
        }
        // PoC 5：JSON 键名绕过必须直接丢弃该键。
        let mut key_bypass = serde_json::json!({
            "api_key=*** sk-ant-real-12345": "val",
            "api_key=***": "val2",
            "safe": "token: ***"
        });
        scrub(&mut key_bypass);
        assert!(key_bypass.get("api_key=*** sk-ant-real-12345").is_none());
        assert!(key_bypass.get("api_key=***").is_none());
        assert_eq!(key_bypass["safe"], "token: ***");
    }

    #[test]
    fn jwt_and_large_masked_json_stay_linear_time() {
        let jwt_dos = "eyJ_".repeat(50_000);
        let started = std::time::Instant::now();
        assert!(!sensitive(&jwt_dos));
        assert!(!sensitive_value(&jwt_dos));
        assert!(
            started.elapsed() < std::time::Duration::from_secs(1),
            "jwt scan took too long: {:?}",
            started.elapsed()
        );
        assert!(sensitive(
            "prefix eyJhbGciOiJIUzI1NiJ9.REAL_PAYLOAD.REAL_SIG suffix"
        ));

        let mut large_json = String::from("{");
        for i in 0..2_000 {
            if i > 0 {
                large_json.push(',');
            }
            use std::fmt::Write as _;
            let _ = write!(&mut large_json, "\"k{i}_token\":\"***\"");
        }
        large_json.push('}');
        let started = std::time::Instant::now();
        assert!(!sensitive_value(&large_json));
        assert!(
            started.elapsed() < std::time::Duration::from_secs(1),
            "large masked json scan took too long: {:?}",
            started.elapsed()
        );
        let mut with_trailing = large_json.clone();
        with_trailing.push_str(" REAL_SECRET");
        assert!(sensitive_value(&with_trailing));
    }
}
