//! 工厂只导出公开配置；HTTP 和 CLI 都不信任嵌套诊断、凭据字段或 URL。

use super::credential_text;
use serde_json::Value;

fn valid_scheme(s: &str) -> bool {
    s.as_bytes().first().is_some_and(u8::is_ascii_alphabetic)
        && s.bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'+' | b'-' | b'.'))
}

fn inline_url(raw: &str) -> bool {
    raw.split_whitespace().any(credential_text::relative_url)
        || raw.match_indices(':').any(|(i, _)| {
            raw[i + 1..].starts_with(['/', '\\'])
                && valid_scheme(
                    raw[..i]
                        .rsplit(|c: char| {
                            !c.is_ascii_alphanumeric() && !matches!(c, '+' | '-' | '.')
                        })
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
        if inline_url(raw) || contains_credentials(raw) {
            *value = "[redacted]".into();
        }
        return;
    }
    if raw.contains(char::is_whitespace) || raw.matches("//").nth(1).is_some() {
        *value = "[redacted]".into();
        return;
    }
    *value = public_url(raw).map_or_else(|| "[redacted]".into(), |url| redact_url(url.as_str()));
}

/// 仅用于单个公开地址，不把说明文本的内联链接边界套到 URL 路径上。
pub(super) fn public_url(raw: &str) -> Option<url::Url> {
    let raw = raw.trim();
    let mut url = url::Url::parse(raw).ok()?;
    if !url.has_host() || raw.contains(char::is_whitespace) {
        return None;
    }
    let _ = url.set_username("");
    let _ = url.set_password(None);
    url.set_query(None);
    url.set_fragment(None);
    (!credential_text::contains_credential(url.path())).then_some(url)
}

pub(super) fn project_url(text: &mut String) {
    if !text.is_empty() {
        // 裸 origin 不补斜杠，显式路径（包括根路径）原样保留。
        let bare = text.trim().split_once("://").is_some_and(|(_, rest)| {
            !rest
                .split(['?', '#'])
                .next()
                .unwrap_or_default()
                .contains('/')
        });
        *text = public_url(text).map_or_else(|| "[redacted]".into(), Into::into);
        if bare && text.ends_with('/') {
            text.pop();
        }
    }
}

pub(super) fn sensitive_key(key: &str) -> bool {
    // 逆向匹配归一化后缀，不为每个字段或内联赋值复制键名。
    let reversed = key
        .bytes()
        .rev()
        .filter(u8::is_ascii_alphanumeric)
        .map(|b| b.to_ascii_lowercase());
    credential_text::protected_field(key)
        || [
            "key",
            "headers",
            "diagnostic",
            "diagnostics",
            "passwordhash",
            "username",
            "auth",
            "details",
            "error",
        ]
        .iter()
        .any(|suffix| reversed.clone().take(suffix.len()).eq(suffix.bytes().rev()))
}

// 非标识符字段和数组元素均可能是带说明的认证信息。
fn contains_credentials(raw: &str) -> bool {
    if credential_text::public_text(raw) {
        return true;
    }
    // 保留明确复合凭据标签的空格形式，不再匹配普通 key、error、basic 等单词。
    let mut words = raw.split_whitespace().peekable();
    while let Some(word) = words.next() {
        let label = word.trim_matches(|c: char| !c.is_ascii_alphanumeric());
        if words.peek().is_some() && credential_text::compound_label(label) {
            return true;
        }
    }
    false
}

/// 媒体与平台生成结果保留字段身份；受控结构之外的凭据字段只遮值，不删除键。
pub(super) fn scrub_public(value: &mut Value) {
    match value {
        Value::Object(fields) if fields.keys().any(|name| credential_text::sensitive(name)) => {
            // 键本身夹带凭据时不能原样回传，也不能改名造成覆盖。
            *value = Value::String("[redacted]".into());
        }
        Value::Object(fields) => {
            for (name, child) in fields {
                if child.is_boolean()
                    && matches!(name.as_str(), "has_credentials" | "requires_api_key")
                {
                    continue;
                }
                if !child.is_null() && credential_text::protected_field(name) {
                    *child = Value::String("[redacted]".into());
                } else {
                    scrub_public(child);
                }
            }
        }
        Value::Array(items) => items.iter_mut().for_each(scrub_public),
        Value::String(text) if contains_credentials(text) => *text = "[redacted]".into(),
        _ => {}
    }
}

pub(super) fn scrub(value: &mut Value, redact_url: fn(&str) -> String) {
    match value {
        Value::Object(fields) => fields.retain(|key, child| {
            if matches!(key.as_str(), "requires_api_key" | "has_credentials") && child.is_boolean()
            {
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
            if sensitive_key(key)
                || key.contains(['?', '#', '@'])
                || credential_text::sensitive(key)
            {
                return false;
            }
            scrub(child, redact_url);
            true
        }),
        Value::Array(items) => items.iter_mut().for_each(|v| scrub(v, redact_url)),
        Value::String(s) => text(s, redact_url),
        _ => {}
    }
}
#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn wrapped_fragments_and_escaped_json_are_sensitive_even_as_keys() {
        for input in [
            "see (//host.test/path#PLACEHOLDER)",
            "[doc](//host.test/path#PLACEHOLDER)",
            "\"//host.test/path#PLACEHOLDER\"",
            "\u{345}//host.test/path#PLACEHOLDER",
            r#"body={\"api_key\": \"PLACEHOLDER\"}"#,
            r#"body={\"secret\": \"PLACEHOLDER\"}"#,
        ] {
            assert!(credential_text::sensitive(input), "{input}");
            let mut data = serde_json::json!({(input): "ok"});
            scrub_public(&mut data);
            assert!(!data.to_string().contains("PLACEHOLDER"));
        }
        for input in ["org//model#v1", "cafe\u{301}//model#v1", "组织//model#v1"] {
            assert!(!credential_text::sensitive(input));
        }
    }
    #[test]
    fn domain_fields_are_case_insensitive_and_keys_checked() {
        let raw = serde_json::json!({"Headers":{"X-Custom":"PLACEHOLDER"},"KEY":"PLACEHOLDER","Authorization_Code":"PLACEHOLDER","Callback_Url":"PLACEHOLDER","Vendor_Options":"PLACEHOLDER","Proxy_Url":"PLACEHOLDER","Error":"PLACEHOLDER","Error_Message":"PLACEHOLDER","Details":"PLACEHOLDER"});
        let mut media = raw.clone();
        scrub_public(&mut media);
        assert!(!media.to_string().contains("PLACEHOLDER"));
        let mut web = raw.clone();
        web["secret=PLACEHOLDER"] = Value::Null;
        web["Authorization: PLACEHOLDER"] = Value::Null;
        scrub(&mut web, str::to_owned);
        assert!(!web.to_string().contains("PLACEHOLDER"));
        let mut plugin = raw;
        super::super::plugin_output::scrub(&mut plugin, str::to_owned);
        assert!(!plugin.to_string().contains("PLACEHOLDER"));
    }
    #[test]
    fn public_terms_reject_opaque_continuations() {
        for text in [
            "Bearer token header: PLACEHOLDER_OPAQUE_SECRET_99887766",
            "Bearer auth header PLACEHOLDER_OPAQUE_SECRET_99887766",
            "Bearer token mysecrettokenval",
            "Bearer auth mysecretpassword",
            "Bearer token header. PLACEHOLDER_123",
            "Bearer token header. See https://docs.example.test/#usage PLACEHOLDER_123",
            "Key: use this <OPAQUE_SECRET>",
            "Key: use this longopaqueplaceholder",
            "Key: use this. See https://docs.example.test/#usage?code=PLACEHOLDER",
            "Auth: use basic settings value=placeholder",
        ] {
            let mut data = serde_json::json!(text);
            scrub_public(&mut data);
            assert_eq!(data, "[redacted]", "{text}");
        }
    }

    #[test]
    fn anchors_only_allowed_in_public_absolute_links() {
        for text in [
            "(//evil.test/http://x#my-secret)",
            "ftp://host/https://x#my-secret",
            "nothttps://x#secret",
            "https://docs.example.test/#",
        ] {
            assert!(credential_text::sensitive(text));
            assert!(credential_text::public_text(text));
        }
        let mut object = serde_json::json!({"https://host.test/cb#my-secret-passphrase":"ok"});
        scrub_public(&mut object);
        assert_eq!(object, "[redacted]");
    }

    #[test]
    fn public_text_distinguishes_auth_terms_and_document_anchors() {
        for text in [
            "Bearer Search",
            "Fix Bearer auth header",
            "Support Bearer token forwarding",
            "Discuss Bearer authentication",
            "Discuss Bearer authentication.",
            "Discuss Bearer authentication,",
            "Key: transcribe verbatim",
            "Auth: use basic settings",
            "See https://docs.example.test/glossary#audio",
            "https://github.com/org/repo/pull/123#discussion",
        ] {
            let mut data = serde_json::json!({"default_prompt":text});
            scrub_public(&mut data);
            assert_eq!(data["default_prompt"], text);
        }
        for text in [
            "Bearer tok_placeholder",
            "Bearer eyJplaceholder",
            "Bearer abcdefghijklmnopqrstuvwxyz0123456",
            "Bearer short",
            "Authorization: Bearer Search",
            "key=placeholder",
            "api_key: placeholder",
            "Auth: tok_placeholder",
            "https://docs.test/#token=placeholder",
            "https://docs.test/#0123Abcd456789abcdefghij",
            "https://user:placeholder@docs.test/#audio",
        ] {
            let mut data = serde_json::json!(text);
            scrub_public(&mut data);
            assert_eq!(data, "[redacted]", "{text}");
        }
    }
    #[test]
    fn public_url_projection_accepts_proxy_hostnames_and_normalizes_origins() {
        let url = public_url("  http://sk-test-proxy1.internal:8080  ").unwrap();
        assert_eq!(url.as_str(), "http://sk-test-proxy1.internal:8080/");
        for (raw, safe) in [
            ("https://app.example.test", "https://app.example.test"),
            ("https://app.example.test/", "https://app.example.test/"),
            ("https://app.example.test/sk-test-placeholder", "[redacted]"),
        ] {
            let mut text = raw.to_owned();
            project_url(&mut text);
            assert_eq!(text, safe);
        }
    }
    #[test]
    fn public_url_projection_is_idempotent_even_with_double_slashes() {
        let mut url =
            "socks5://test:placeholder@example.test:8080//pool?sig=placeholder#fragment".to_owned();
        for _ in 0..2 {
            project_url(&mut url);
            assert_eq!(url, "socks5://example.test:8080//pool");
        }
    }

    #[test]
    fn public_media_and_web_text_survives_projection() {
        let prompt = "Use basic punctuation, highlight key points, preserve details and ignore error chimes. See https://docs.example.test/terms?lang=en";
        let expected = serde_json::json!({"values":{"preset_key":"Use file:// links and respect token limits", "prompt_details":"Basic rules"},"title":"OAuth callback error handling", "default_prompt":prompt,"routes":[{"model_id":"org/token"},{"model_id":"team.token"}], "display_name":"Basic Vision", "validation":{"image":{"message":"Invalid API key provided"}}});
        let mut value = expected.clone();
        scrub_public(&mut value);
        assert_eq!(value, expected);
        let mut tags = serde_json::json!([
            "key node",
            "error fallback",
            "details and headers included",
            "Basic auth setup",
            "token count"
        ]);
        let original = tags.clone();
        scrub(&mut tags, str::to_owned);
        assert_eq!(tags, original);
    }

    #[test]
    fn public_media_rejects_credential_material() {
        for text in [
            "sk-test-placeholder-123",
            "Bearer placeholder",
            "Basic dTpw",
            "https://test:placeholder@example.test",
            "//test:placeholder@example.test",
            "https://example.test/?sig=placeholder",
            "https://example.test/#access_token=placeholder",
            &format!("ghp_{}", "Z".repeat(36)),
        ] {
            let mut value = serde_json::json!({"values":{"append_prompt":text}});
            scrub_public(&mut value);
            assert_eq!(value["values"]["append_prompt"], "[redacted]");
        }
    }

    #[test]
    fn media_credential_values_and_combining_mark_boundaries() {
        for text in [
            "accessToken MARK",
            "apiKey MARK",
            "secretkey MARK",
            "accesskey MARK",
            "authkey MARK",
            "privatekey MARK",
            "apikey MARK",
            "sessionkey MARK",
            "signingkey MARK",
            "privatekey=MARK",
            "token=MARK",
            "x.api.key MARK",
            "Set-Cookie MARK",
            "ticket=MARK",
            "\u{345}//host/a?MARK",
            "see (\u{345}//host/a,b//c#MARK)",
        ] {
            let mut value = serde_json::json!({"default_prompt":text,"id":text});
            scrub_public(&mut value);
            assert!(!value.to_string().contains("MARK"));
        }
        for text in [
            "café//model#v1",
            "cafe\u{301}//model#v1",
            "组织//model#v1",
            "explain the token count",
            "Explain token, then continue",
            "customkey MARK",
            "monkey=MARK",
            "Monkey King",
            "turkey dinner",
            "donkey ride",
            "hockey game",
            "jockey club",
            "whiskey tasting",
            "basic",
        ] {
            let mut value = serde_json::json!({"default_prompt":text});
            scrub_public(&mut value);
            assert_eq!(value["default_prompt"], text);
        }
    }
    #[test]
    fn media_labels_reject_credentials_and_preserve_model_ids() {
        let mut data = serde_json::json!({"name":"Set-Cookie: MARK", "display_name":"accessToken=MARK", "ticket":"MARK", "auth-token":"MARK", "error":null,"id":"组织//model#v1", "model_id":"org//model#v1", "kind":"basic", "labels":["see (//host/a,//b?MARK)", "https:/u:MARK@host"]});
        scrub_public(&mut data);
        assert!(!data.to_string().contains("MARK"));
        assert_eq!(data["id"], "组织//model#v1");
        assert_eq!(data["model_id"], "org//model#v1");
        assert_eq!(data["kind"], "basic");
        assert_eq!(data.get("error"), Some(&Value::Null));
    }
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
