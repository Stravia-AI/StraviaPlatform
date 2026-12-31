//! 只处理宿主 codec 从已合法化的 AiRequest 编码的紧凑 JSON，绝不接收客户端正文。
//! 用 null 暂占历史数组的位置，使参数修改、键顺序和数字精度仍由原来的 serde 路径决定。

use std::ops::Range;

use jiter::{Jiter, Peek};
use serde_json::{Map, Value};

// next_skip 的深度上限比 serde_json 宽，且跳过字符串时不必验证 UTF-8。
// 对保留的数组逐值检查，保守地把深层输入交回原解析器（包括其精确错误位置）。
fn validate_history(parser: &mut Jiter<'_>, depth: u8) -> Option<()> {
    let remaining = depth.checked_sub(1)?;
    match parser.peek().ok()? {
        Peek::Array => {
            let mut item = parser.known_array().ok()?;
            while item.is_some() {
                validate_history(parser, remaining)?;
                item = parser.array_step().ok()?;
            }
        }
        Peek::Object => {
            let mut key = parser.known_object().ok()?;
            while key.is_some() {
                validate_history(parser, remaining)?;
                key = parser.next_key().ok()?;
            }
        }
        Peek::String => {
            parser.known_str().ok()?;
        }
        other => parser.known_skip(other).ok()?,
    }
    Some(())
}

fn history(bytes: &[u8], expected: Peek) -> Option<Range<usize>> {
    let mut parser = Jiter::new(bytes);
    let mut key = parser.next_object().ok()?;
    let mut found = None;
    while let Some(name) = key {
        if matches!(name, "messages" | "input") {
            if found.is_some() || parser.peek().ok()? != expected {
                return None;
            }
            let start = parser.current_index();
            validate_history(&mut parser, 64)?;
            found = Some(start..parser.current_index());
        } else {
            parser.next_skip().ok()?;
        }
        key = parser.next_key().ok()?;
    }
    parser.finish().ok()?;
    found
}

/// 仅在完整解析、修改和重新定位均成功后修改原缓冲区；否则调用方按原路径处理。
pub(super) fn rewrite(bytes: &mut Vec<u8>, apply: &impl Fn(&mut Map<String, Value>)) -> Option<()> {
    let old = history(bytes, Peek::Array)?;
    let compact = [&bytes[..old.start], b"null", &bytes[old.end..]].concat();
    let mut body: Value = serde_json::from_slice(&compact).ok()?;
    apply(body.as_object_mut()?);
    let updated = serde_json::to_vec(&body).ok()?;
    let slot = history(&updated, Peek::Null)?;
    let end = slot.start + old.len();
    let len = end + (updated.len() - slot.end);
    if len > bytes.len() {
        bytes.resize(len, 0);
    }
    bytes.copy_within(old, slot.start);
    bytes[..slot.start].copy_from_slice(&updated[..slot.start]);
    bytes[end..len].copy_from_slice(&updated[slot.end..]);
    bytes.truncate(len);
    Some(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn matches_full_rewrite_with_media_and_escaped_history() {
        for key in ["messages", "input"] {
            let mut body = json!({
                "model": "例子",
                "temperature": 0.8,
                "max_tokens": 42,
                key: [{"content": [
                    {"text": "🙂\n\"\\\0".repeat(32_768)},
                    {"type": "image_url", "image_url": {"url": "data:image/png;base64,AA=="}},
                    {"nested": [null, false, 1.5, 18446744073709551616_u128]}
                ]}],
                "tool_choice": {"type":"function"}
            });
            let mut bytes = serde_json::to_vec(&body).unwrap();
            for grow in [true, false] {
                let apply = |map: &mut Map<String, Value>| {
                    if grow {
                        map.insert("extra".into(), json!("\"".repeat(2048)));
                    } else {
                        map.remove("extra");
                        map.remove("temperature");
                        let cap = map.remove("max_tokens").unwrap();
                        map.insert("max_completion_tokens".into(), cap);
                    }
                };
                apply(body.as_object_mut().unwrap());
                rewrite(&mut bytes, &apply).unwrap();
                assert_eq!(bytes, serde_json::to_vec(&body).unwrap());
            }
        }
    }

    #[test]
    fn fallback_preserves_original_bytes_and_errors() {
        for input in [
            br#"{"messages":[{"a":}] }"#.as_slice(),
            br#"{"messages":[]} trailing"#,
            br#"{"messages":["\uD800"]}"#,
            b"{\"messages\":[\"\xff\"]}",
            br#"{"messages":[],"messages":[]}"#,
            br#"{"input":"text"}"#,
            br#"{"messages":[],"other":false,}"#,
        ] {
            let mut bytes = input.to_vec();
            assert!(rewrite(&mut bytes, &|_| panic!()).is_none());
            assert_eq!(bytes, input);
        }
        let deep = format!("{{\"input\":{}0{}}}", "[".repeat(128), "]".repeat(128));
        assert!(history(deep.as_bytes(), Peek::Array).is_none());
        assert!(serde_json::from_str::<Value>(&deep).is_err());
    }
}
