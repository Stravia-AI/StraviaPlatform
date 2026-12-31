//! HTTP 解码器仍消费拥有所有权的 Value；仅投影不需要解码的 WS 事件。
use serde_json::Value;
use sonic_rs::{JsonContainerTrait, JsonType, JsonValueTrait};

// serde_json 从 128 开始递减，到 0 即报错。必须在重复键覆盖之前检查。
const MAX_DEPTH: u8 = 127;

fn within_nesting_depth(mut bytes: &[u8], max_depth: u8) -> bool {
    let mut depth = 0;
    while let Some((&byte, rest)) = bytes.split_first() {
        bytes = rest;
        match byte {
            b'"' => loop {
                let Some(i) = memchr::memchr2(b'"', b'\\', bytes) else {
                    return false;
                };
                if bytes[i] == b'"' {
                    bytes = &bytes[i + 1..];
                    break;
                }
                let Some(rest) = bytes.get(i + 2..) else {
                    return false;
                };
                bytes = rest;
            },
            b'{' | b'[' if depth == max_depth => return false,
            b'{' | b'[' => depth += 1,
            b'}' | b']' if depth == 0 => return false,
            b'}' | b']' => depth -= 1,
            _ => {}
        }
    }
    depth == 0
}

pub(super) fn parse_value(bytes: &[u8]) -> serde_json::Result<Value> {
    match try_parse_value_sonic(bytes) {
        Some(value) => Ok(value),
        None => serde_json::from_slice(bytes),
    }
}

fn try_parse_value_sonic(bytes: &[u8]) -> Option<Value> {
    if !within_nesting_depth(bytes, MAX_DEPTH) {
        return None;
    }
    let text = std::str::from_utf8(bytes).ok()?;
    let mut de = sonic_rs::Deserializer::from_str(text).use_rawnumber();
    let root: sonic_rs::Value = de.deserialize().ok()?;
    de.end().ok()?;
    sonic_to_serde_value(&root)
}

fn sonic_to_serde_value(value: &sonic_rs::Value) -> Option<Value> {
    Some(match value.get_type() {
        JsonType::Null => Value::Null,
        JsonType::Boolean => Value::Bool(value.as_bool()?),
        // 不经 f64，沿用 arbitrary_precision 对数字词法的处理。
        JsonType::Number => Value::Number(value.as_raw_number()?.as_str().parse().ok()?),
        JsonType::String => Value::String(value.as_str()?.to_owned()),
        JsonType::Array => {
            let array = value.as_array()?;
            let mut items = Vec::with_capacity(array.len());
            for item in array.iter() {
                items.push(sonic_to_serde_value(item)?);
            }
            Value::Array(items)
        }
        JsonType::Object => {
            let mut map = serde_json::Map::new();
            // 按源顺序插入，重复键由末项覆盖；保留键交回 serde_json 自行解释。
            for (key, item) in value.as_object()?.iter() {
                if key.starts_with("$serde_json::private::") {
                    return None;
                }
                map.insert(key.to_owned(), sonic_to_serde_value(item)?);
            }
            Value::Object(map)
        }
    })
}

// 仅解析平台生成的 SSE 帧头；跳过 delta 等原样转发的字段。重复字段由
// derive 拒绝后交回 Value 解析，保持末键胜出。序号按原解析器读取。
#[derive(serde::Deserialize)]
struct Event<'a> {
    #[serde(rename = "type", borrow)]
    kind: &'a str,
    #[serde(borrow)]
    sequence_number: Option<sonic_rs::LazyValue<'a>>,
}

pub(super) fn event(text: &str) -> Option<(&str, Option<u64>)> {
    if !within_nesting_depth(text.as_bytes(), MAX_DEPTH) {
        return None;
    }
    let event = sonic_rs::from_str::<Event<'_>>(text).ok()?;
    let sequence = event
        .sequence_number
        .map(|n| serde_json::from_str(n.as_raw_str()))
        .transpose()
        .ok()?;
    Some((event.kind, sequence))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn assert_fast(bytes: &[u8]) {
        let expected: Value = serde_json::from_slice(bytes).unwrap();
        let actual = try_parse_value_sonic(bytes).expect("sonic fast path");
        assert_eq!(actual, expected);
        assert_eq!(actual.to_string(), expected.to_string());
    }

    fn assert_rejected(bytes: &[u8]) {
        assert!(try_parse_value_sonic(bytes).is_none());
        assert_eq!(
            parse_value(bytes).unwrap_err().to_string(),
            serde_json::from_slice::<Value>(bytes)
                .unwrap_err()
                .to_string()
        );
    }

    #[test]
    fn wide_history_and_raw_numbers_take_fast_path() {
        let message = serde_json::json!({"role":"user", "content":"hello"});
        let body =
            serde_json::json!({"messages": vec![message; 1000], "temperature":0.7, "top_p":0.9});
        assert_fast(body.to_string().as_bytes());
        assert_fast(b"[0,-0,1.0,1e-5,1e309,123456789012345678901234567890]");
    }

    #[test]
    fn depth_counts_containers_before_duplicate_keys_collapse() {
        let nested = |n| format!("{}0{}", "[".repeat(n), "]".repeat(n));
        assert_fast(nested(127).as_bytes());
        assert_rejected(nested(128).as_bytes());
        let deep = format!(r#"{{"type":"delta","a":{},"a":1}}"#, nested(128));
        assert_rejected(deep.as_bytes());
        assert!(event(&deep).is_none());
        let text =
            serde_json::json!({"type":"delta", "content":format!("\"{}\\", "[".repeat(200))})
                .to_string();
        assert_fast(text.as_bytes());
        assert_eq!(event(&text), Some(("delta", None)));
    }

    #[test]
    fn duplicate_keys_and_invalid_input_match_serde_json() {
        assert_fast(br#"{"a":1,"b":true,"\u0061":null}"#);
        for bytes in [
            b"{} true".as_slice(),
            b"\"\xff\"",
            b"\"unfinished",
            b"\"escape\\",
        ] {
            assert_rejected(bytes);
        }
    }
}
