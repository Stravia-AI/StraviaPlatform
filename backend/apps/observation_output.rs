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

pub(super) fn sensitive(text: &str) -> bool {
    // 按 Unicode 空白重置 URL 状态，括号、逗号、路径内的 // 不能截断已有地址。
    // 每个单词只在结束时判断一次，不从每个分隔符反复搜索剩余文本。
    let mut url = false;
    let mut userinfo = false;
    let mut word = None;
    let mut prefix = false;
    let mut in_word = false;
    for (i, ch) in text.char_indices() {
        if text[i..].starts_with("/observations/debug-bundles/") {
            return true;
        }
        if credential_text::credential_at(text.as_bytes(), i, true) {
            return true;
        }
        if ch.is_ascii_alphanumeric() || matches!(ch, '-' | '_' | '.') {
            word.get_or_insert(i);
        } else if let Some(start) = word.take() {
            let name = &text[start..i];
            if (matches!(ch, ':' | '=' | '"' | '\'') || ch.is_whitespace()) && secret_key(name) {
                let rest = text[i..].trim_start_matches(['"', '\'']).trim_start();
                if let Some(after_sep) = rest.strip_prefix([':', '=']) {
                    if !credential_text::masked_value(after_sep) {
                        return true;
                    }
                } else if ch.is_whitespace()
                    && !rest.is_empty()
                    && !credential_text::masked_value(rest)
                    && (name.contains(['.', '-', '_'])
                        || name.eq_ignore_ascii_case("authorization")
                        || name.eq_ignore_ascii_case("ticket")
                        || compound_key(name)
                        || (prefix && name.eq_ignore_ascii_case("key")))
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
            return true;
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
                if v.is_null() {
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
        Value::String(text) if sensitive(text) => *text = "[redacted]".into(),
        _ => {}
    }
}

#[cfg(test)]
mod tests {
    use super::*;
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
    fn masked_placeholders_are_preserved_without_weakening_real_secret_detection() {
        for safe in [
            "Keep this configuration unchanged: github_token=***; end.",
            "token: ***",
            r#"{"api_key":"***"}"#,
            "X-Auth-Token ***",
            "access_token=[redacted]",
            "token=***.",
        ] {
            assert!(!sensitive(safe), "{safe}");
        }
        for unsafe_text in [
            "github_token=***secret",
            "github_token=***-real",
            "github_token=***_real",
            "github_token=****",
            "github_token=***.secret",
            r#"{"api_key":"***secret"}"#,
            "github_token=***; api_key=real_secret",
            "github_token=*** Bearer real_secret",
            "token=[redacted]extra",
            "github_token=ghp_123456789012345678901234567890123456",
        ] {
            assert!(sensitive(unsafe_text), "{unsafe_text}");
        }
    }
}
