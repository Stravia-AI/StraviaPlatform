//! HTTP 解码器仍消费拥有所有权的 Value；仅投影不需要解码的 WS 事件。
use serde::de::DeserializeOwned;
use serde_json::Value;
use std::any::{Any, TypeId};

// serde_json 默认最多允许 127 层，sonic 的上限更高。保守计入字符串中的括号，
// 宽对象和深输入直接走原解析器，不能等到消除重复键后才检查深度。
fn shallow(bytes: &[u8]) -> bool {
    memchr::memchr2_iter(b'{', b'[', bytes).nth(127).is_none()
}

// sonic 的 serde 接口会将小数、指数和溢出整数转换成 f64；不能拿它们
// 替代 arbitrary_precision 的词法表示（尤其是后续哈希、签名和工具参数）。
fn exact_numbers(value: &Value) -> bool {
    match value {
        Value::Number(number) => number.is_u64() || number.is_i64(),
        Value::Array(items) => items.iter().all(exact_numbers),
        Value::Object(fields) => fields.values().all(exact_numbers),
        _ => true,
    }
}

pub(super) fn parse<T: DeserializeOwned + 'static>(bytes: &[u8]) -> Option<T> {
    if TypeId::of::<T>() != TypeId::of::<Value>() {
        return None;
    }
    if shallow(bytes) {
        let value = sonic_rs::from_slice::<T>(bytes).ok()?;
        if exact_numbers((&value as &dyn Any).downcast_ref::<Value>()?) {
            return Some(value);
        }
    }
    // 宽对象和任意精度数字仍由 serde_json 处理；仅失败时才需要 axum 的路径诊断。
    serde_json::from_slice(bytes).ok()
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
    if !shallow(text.as_bytes()) {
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
