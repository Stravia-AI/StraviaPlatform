//! 工厂只导出公开配置；HTTP 和 CLI 都不信任嵌套诊断、凭据字段或 URL。

use serde_json::Value;

fn valid_scheme(s: &str) -> bool {
    s.as_bytes().first().is_some_and(u8::is_ascii_alphabetic)
        && s.bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'+' | b'-' | b'.'))
}

// 首个独立 // 之后的整段包含所有后续候选，标点和路径中的 // 都不是终点。
fn inline_url(raw: &str) -> bool {
    raw.split_whitespace().any(|segment| {
        let mut previous_word = false;
        for (i, ch) in segment.char_indices() {
            if !previous_word && ch == '/' && segment[i + 1..].starts_with('/') {
                return segment[i + 2..].contains(['?', '@', ':', '.', '#']);
            }
            previous_word = ch.is_alphanumeric() || matches!(ch, '_' | '-');
        }
        false
    }) || raw.match_indices(':').any(|(i, _)| {
        raw[i + 1..].starts_with(['/', '\\'])
            && valid_scheme(
                raw[..i]
                    .rsplit(|c: char| !c.is_ascii_alphanumeric() && !matches!(c, '+' | '-' | '.'))
                    .next()
                    .unwrap_or_default(),
            )
    })
}

pub(super) fn text(value: &mut String, redact_url: fn(&str) -> String) {
    // 单个字段不是 Markdown。按完整 URL 处理括号和片段，不把模型 ID 的 # 当作片段。
    let raw = value.trim();
    let absolute = raw.split_once(':').is_some_and(|(scheme, rest)| {
        (valid_scheme(scheme) && rest.starts_with(['/', '\\']))
            || scheme.eq_ignore_ascii_case("https")
            || scheme.eq_ignore_ascii_case("http")
    });
    // 说明文字可能夹带多个链接。不要猜测括号或引号是否结束了敏感部分。
    if !absolute {
        if inline_url(raw) {
            *value = "[redacted]".into();
        }
        return;
    }
    if raw.contains(char::is_whitespace) || raw.matches("//").nth(1).is_some() {
        *value = "[redacted]".into();
        return;
    }
    let Ok(mut url) = url::Url::parse(raw) else {
        *value = "[redacted]".into();
        return;
    };
    if !url.has_host() {
        *value = "[redacted]".into();
        return;
    }
    let _ = url.set_username("");
    let _ = url.set_password(None);
    url.set_query(None);
    url.set_fragment(None);
    *value = redact_url(url.as_str());
}

fn sensitive_key(key: &str) -> bool {
    // 逆向匹配归一化后缀，不为每个字段或内联赋值复制键名。
    let reversed = key
        .bytes()
        .rev()
        .filter(u8::is_ascii_alphanumeric)
        .map(|b| b.to_ascii_lowercase());
    [
        "key",
        "token",
        "password",
        "secret",
        "credential",
        "credentials",
        "authorization",
        "headers",
        "cookie",
        "cookies",
        "signature",
        "diagnostic",
        "diagnostics",
        "passwordhash",
        "proxyauth",
        "auth",
        "apikeyvalue",
        "details",
        "error",
    ]
    .iter()
    .any(|suffix| reversed.clone().take(suffix.len()).eq(suffix.bytes().rev()))
}

// 非标识符字段和数组元素均可能是带说明的认证信息。
fn contains_credentials(raw: &str) -> bool {
    if raw
        .split_inclusive(['=', ':'])
        .any(|part| part.ends_with(['=', ':']) && sensitive_key(part))
    {
        return true;
    }
    let mut words = raw.split_whitespace().peekable();
    while let Some(word) = words.next() {
        if word
            .rsplit(|c: char| !c.is_ascii_alphanumeric())
            .next()
            .is_some_and(|s| s.eq_ignore_ascii_case("basic"))
            && words.peek().is_some()
        {
            return true;
        }
    }
    raw.split(|c: char| !c.is_ascii_alphanumeric() && !matches!(c, '-' | '_'))
        .any(|word| {
            [
                "bearer",
                "password",
                "token",
                "secret",
                "apikey",
                "api_key",
                "api-key",
                "authorization",
                "cookie",
                "access_token",
                "refresh_token",
                "client_secret",
                "x-api-key",
            ]
            .iter()
            .any(|marker| word.eq_ignore_ascii_case(marker))
        })
}

pub(super) fn scrub(value: &mut Value, redact_url: fn(&str) -> String) {
    match value {
        Value::Object(fields) => fields.retain(|key, child| {
            if key == "requires_api_key" && child.is_boolean() {
                return true;
            }
            if key == "error" && child.is_null() {
                return true;
            }
            if key == "error"
                && let Value::String(message) = child
            {
                if !message.is_empty() {
                    *message = "[redacted]".into();
                }
                return true;
            }
            if sensitive_key(key) || key.contains(['?', '#', '@']) {
                return false;
            }
            if let Value::String(label) = child
                && matches!(
                    key.as_str(),
                    "name" | "display_name" | "id" | "model_id" | "route_id"
                )
            {
                text(label, redact_url);
            } else {
                scrub(child, redact_url);
            }
            true
        }),
        Value::Array(items) => items.iter_mut().for_each(|v| scrub(v, redact_url)),
        Value::String(s) if contains_credentials(s) => *s = "[redacted]".into(),
        Value::String(s) => text(s, redact_url),
        _ => {}
    }
}
#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn web_protocol_relative_links_are_hidden_across_text_boundaries() {
        for (before, after) in [
            ("see `", "`"),
            ("see '", "'"),
            ("see \"", "\""),
            ("见“", "”"),
            ("见‘", "’"),
            ("地址：", ""),
            ("see [", "]"),
            ("see (", ")"),
            ("see ", ""),
            ("", ""),
        ] {
            for link in [
                "//host.test/path?sig=MARK",
                "//u:MARK@host.test/path",
                "//localhost:8080/path#MARK",
                "//localhost/a//b?sig=MARK",
                "//localhost/a(b)?sig=MARK",
                "//a,//u:MARK@host.test/p",
                "org/a,//u:MARK@host.test/p",
            ] {
                let note = format!("{before}{link}{after}");
                let mut data = serde_json::json!({"display_name":note, "notes":[note]});
                scrub(&mut data, str::to_owned);
                assert!(
                    !data.to_string().contains("MARK"),
                    "wrapper: {before:?}, {after:?}"
                );
            }
        }
        let plain = serde_json::json!([
            "Search // Docs",
            "Search //Docs",
            "org//search#v1",
            "org//search#v2",
            "组织//search#v1",
            "组织//search#v2",
            "foo,bar//baz#v1"
        ]);
        let mut data = plain.clone();
        scrub(&mut data, str::to_owned);
        assert_eq!(data, plain);
    }

    #[test]
    fn web_many_relative_candidates_keep_the_last_sensitive_component_in_scope() {
        let mut note = "//a,".repeat(20_000);
        assert!(!inline_url(&note));
        note.push_str("//u:MARK@host.test/p");
        text(&mut note, str::to_owned);
        assert_eq!(note, "[redacted]");
    }

    #[test]
    fn web_inline_assignments_and_basic_auth_do_not_change_public_values() {
        let mut data = serde_json::json!({
            "kind":"basic", "display_name":"Search // Docs",
            "models":["org//search#v1", "org//search#v2"],
            "notes":["Set-Cookie=MARK", "accessToken=MARK", "access-token: MARK", "prefix: access_token = MARK", "Basic dXNlcjpwYXNz", "see https:/user:MARK@host.test", "see (//user:MARK@host.test)"]
        });
        scrub(&mut data, str::to_owned);
        assert_eq!(data["kind"], "basic");
        assert_eq!(data["display_name"], "Search // Docs");
        assert_eq!(
            data["models"],
            serde_json::json!(["org//search#v1", "org//search#v2"])
        );
        for note in data["notes"].as_array().unwrap() {
            assert_eq!(note, "[redacted]");
        }
    }
    #[test]
    fn web_structured_fields_preserve_names_and_remove_full_url_secrets() {
        let mut data = serde_json::json!({"display_name":"Bearer Search", "name":"Bearer", "models":["org/search#v1","org/search#v2"],"endpoint":"https://host.test/?x=)&sig=MARK", "url":"https://u:)MARK@host.test/path#MARK", "https://u:MARK@host.test":null,"nested":["https:/u:MARK@host.test"]});
        scrub(&mut data, str::to_owned);
        assert_eq!(
            data["models"],
            serde_json::json!(["org/search#v1", "org/search#v2"])
        );
        assert_eq!(data["display_name"], "Bearer Search");
        assert_eq!(data["name"], "Bearer");
        assert_eq!(data["endpoint"], "https://host.test/");
        assert_eq!(data["url"], "https://host.test/path");
        assert!(!data.to_string().contains("MARK"));
    }
    #[test]
    fn web_arrays_hide_inline_secrets_and_preserve_test_shape() {
        let mut data = serde_json::json!({"success":true,"model":null,"error":null,"config":{"notes":[
            "check: https://u:)MARK@host.test/path", "see (https://host.test/?x=)&sig=MARK)",
            "prefix //user:MARK@host.test", "Bearer MARK", "debug: password=MARK", ["Authorization: Basic MARK"],
            {"error":"MARK"}, "ordinary note"
        ]}});
        scrub(&mut data, str::to_owned);
        assert_eq!(data.get("error"), Some(&Value::Null));
        assert_eq!(data["config"]["notes"][6]["error"], "[redacted]");
        assert_eq!(data["config"]["notes"][7], "ordinary note");
        assert!(!data.to_string().contains("MARK"));
    }
    #[test]
    fn web_public_fields_and_nested_credentials() {
        let mut data = serde_json::json!({"id":"wprv_123","name":"Token Search #1","api_key_configured":true,"config":{"apiKey":"private","credentials":{"value":"private"},"nested":[{"endpoint":"https://user:private@example.test/x?q=private#private"}]}});
        scrub(&mut data, |_| "//[redacted]".into());
        assert_eq!(data["id"], "wprv_123");
        assert_eq!(data["name"], "Token Search #1");
        assert_eq!(data["api_key_configured"], true);
        assert!(!data.to_string().contains("private"));
    }
}
