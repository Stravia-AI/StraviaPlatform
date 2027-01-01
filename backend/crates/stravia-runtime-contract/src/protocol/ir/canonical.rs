/// Render only typed native controls/state through the controlled same-protocol bag.
/// Canonical state wins over the stored wire snapshot, preventing stale ciphertext replay.
pub fn native_compaction_item(item: &crate::protocol::ir::AiItem) -> Option<serde_json::Value> {
    use crate::protocol::ir::{ContentBlock, MessageContent};
    let MessageContent::Blocks(blocks) = &item.content else {
        return None;
    };
    let (kind, encrypted_content) = match blocks.as_slice() {
        [ContentBlock::Compaction { encrypted_content }] => ("compaction", Some(encrypted_content)),
        [ContentBlock::CompactionTrigger {}] => ("compaction_trigger", None),
        _ => return None,
    };
    let mut wire = item
        .meta
        .as_ref()
        .and_then(|meta| meta.get("__open_responses_item"))
        .and_then(serde_json::Value::as_object)
        .cloned()
        .unwrap_or_default();
    wire.insert("type".into(), kind.into());
    if let Some(encrypted_content) = encrypted_content {
        wire.insert("encrypted_content".into(), encrypted_content.clone().into());
    }
    if let Some(id) = item.id_ref() {
        wire.insert("id".into(), id.into());
    }
    Some(serde_json::Value::Object(wire))
}

use serde_json::Value;
use sha2::{Digest, Sha256};
use std::borrow::Cow;

use super::{
    AiItem, AiRequest, ContentBlock, DocumentSource, MediaSource, MessageContent, ToolSpec,
};

mod retry;

/// Hash the complete canonical request except its per-attempt correlation ID.
///
/// Object ordering is immaterial; all session identity and future request fields
/// participate. This typed fingerprint is process-local, not a persisted wire format.
pub fn retry_request_hash(request: &AiRequest) -> Result<[u8; 32], serde_json::Error> {
    retry::request_hash(request)
}

type NativeSha256Fn = fn(&[&[u8]]) -> [u8; 32];

static NATIVE_SHA256: std::sync::OnceLock<NativeSha256Fn> = std::sync::OnceLock::new();

/// Registers a host-accelerated FIPS 180-4 SHA-256 implementation (for example
/// `aws-lc-rs`) for canonical hashing without adding host-only crates to the
/// Wasm-compatible contract crate.
pub fn register_native_sha256(f: NativeSha256Fn) {
    let _ = NATIVE_SHA256.set(f);
}

/// 按切片顺序计算拼接字节的 SHA-256；未注册宿主加速实现时使用可移植实现。
#[inline]
pub(crate) fn sha256_slices(chunks: &[&[u8]]) -> [u8; 32] {
    if let Some(f) = NATIVE_SHA256.get() {
        return f(chunks);
    }
    let mut hasher = Sha256::new();
    for chunk in chunks {
        hasher.update(chunk);
    }
    hasher.finalize().into()
}

/// 内部内容身份。外部 SHA-256 校验继续使用 [`hash_bytes`]。
#[inline]
pub fn blake3_digest(bytes: &[u8]) -> [u8; 32] {
    blake3::hash(bytes).into()
}

/// 按序哈希拼接字节，不隐式添加边界；调用者负责领域分隔和可变长字段的长度前缀。
#[inline]
pub fn blake3_slices(chunks: &[&[u8]]) -> [u8; 32] {
    if let [bytes] = chunks {
        return blake3_digest(bytes);
    }
    let mut hasher = blake3::Hasher::new();
    for chunk in chunks {
        hasher.update(chunk);
    }
    hasher.finalize().into()
}

const SCRATCH_MAX_RETAIN: usize = 256 * 1024;

std::thread_local! {
    static CANONICAL_JSON_SCRATCH: std::cell::RefCell<Vec<u8>> =
        const { std::cell::RefCell::new(Vec::new()) };
}

pub(super) fn with_serialized_json<R>(
    value: &(impl serde::Serialize + ?Sized),
    f: impl FnOnce(&[u8]) -> R,
) -> Result<R, serde_json::Error> {
    CANONICAL_JSON_SCRATCH.with(|cell| {
        if let Ok(mut buf) = cell.try_borrow_mut() {
            buf.clear();
            let result = match serde_json::to_writer(&mut *buf, value) {
                Ok(()) => Ok(f(&buf)),
                Err(error) => Err(error),
            };
            if buf.capacity() > SCRATCH_MAX_RETAIN {
                *buf = Vec::new();
            }
            result
        } else {
            let mut buf = Vec::new();
            serde_json::to_writer(&mut buf, value)?;
            Ok(f(&buf))
        }
    })
}

fn json_hash(value: &(impl serde::Serialize + ?Sized)) -> [u8; 32] {
    with_serialized_json(value, blake3_digest).expect("canonical JSON value must serialize")
}

/// Produces the stable Provider prompt material used by cache routing.
///
/// Cache directives and graph metadata are policy and delivery state, not
/// prompt material. Keeping this as a positive projection prevents new IR
/// fields from silently changing cache identity before their Provider
/// semantics are classified.
pub fn item_value(item: &AiItem) -> serde_json::Value {
    serde_json::Value::Array(history_item_values(item))
}

pub fn item_hash(item: &AiItem) -> [u8; 32] {
    json_hash(&history_units(item))
}

/// Compares one item's canonical history units structurally without JSON
/// serialization or hashing. Preserves item boundaries unlike
/// [`history_items_equal`].
pub fn item_equal(left: &AiItem, right: &AiItem) -> bool {
    history_units(left) == history_units(right)
}

pub fn item_hashes(items: &[AiItem]) -> Vec<[u8; 32]> {
    items
        .iter()
        .flat_map(borrowed_history_units)
        .map(|value| history_unit_hash(&value))
        .collect()
}

/// 单遍计算每个 canonical history unit 的摘要，以及每个 `AiItem` 对应的 unit 偏移边界
/// （长度为 `items.len() + 1`）。与 [`item_hashes`] 及 [`history_unit_count`] 共享同一投影。
pub(super) fn item_hashes_and_unit_offsets(items: &[AiItem]) -> (Vec<[u8; 32]>, Vec<usize>) {
    let mut hashes = Vec::with_capacity(items.len());
    let mut offsets = Vec::with_capacity(items.len() + 1);
    offsets.push(0);
    for item in items {
        for unit in borrowed_history_units(item) {
            hashes.push(history_unit_hash(&unit));
        }
        offsets.push(hashes.len());
    }
    (hashes, offsets)
}

pub fn history_unit_count(items: &[AiItem]) -> usize {
    items.iter().map(|item| history_units(item).len()).sum()
}

enum HistoryUnit<'a> {
    Text {
        item: &'a AiItem,
        text: &'a str,
    },
    ToolCall {
        id: &'a str,
        name: &'a str,
        arguments: Cow<'a, Value>,
    },
    ToolOutput {
        id: &'a str,
        output: &'a Value,
        is_error: Option<bool>,
    },
    Owned(serde_json::Value),
}

// serde_json 的特性可能由其他依赖统一开启；沿用 Value 的实际字段顺序。
pub(crate) fn json_insertion_order() -> bool {
    HistoryObject::Text.keys()[0] == "type"
}

// A real JSON Map preserves the established order with or without
// serde_json's preserve_order feature, including feature unification.
enum HistoryObject {
    Text,
    Assistant,
    Tool,
    Message,
}

impl HistoryObject {
    fn keys(&self) -> &'static [String] {
        use std::sync::OnceLock;
        static TEXT: OnceLock<Vec<String>> = OnceLock::new();
        static ASSISTANT: OnceLock<Vec<String>> = OnceLock::new();
        static TOOL: OnceLock<Vec<String>> = OnceLock::new();
        static MESSAGE: OnceLock<Vec<String>> = OnceLock::new();
        let (cache, keys): (_, &[&str]) = match self {
            Self::Text => (&TEXT, &["type", "text"]),
            Self::Assistant => (&ASSISTANT, &["role", "content"]),
            Self::Tool => (&TOOL, &["role", "tool_call_id", "output", "is_error"]),
            Self::Message => (
                &MESSAGE,
                &[
                    "role",
                    "content",
                    "tool_calls",
                    "tool_call_id",
                    "artifact_references",
                ],
            ),
        };
        cache.get_or_init(|| {
            keys.iter()
                .map(|key| ((*key).to_owned(), serde_json::Value::Null))
                .collect::<serde_json::Map<_, _>>()
                .into_iter()
                .map(|(key, _)| key)
                .collect()
        })
    }
}

fn text_unit_kind(item: &AiItem) -> u8 {
    if item.role == super::Role::Assistant {
        0
    } else if item.role == super::Role::Tool && item.tool_call_id.is_some() {
        1
    } else {
        2
    }
}

impl PartialEq for HistoryUnit<'_> {
    fn eq(&self, other: &Self) -> bool {
        match (self, other) {
            (Self::Owned(left), Self::Owned(right)) => left == right,
            (
                Self::Text {
                    item: left,
                    text: a,
                },
                Self::Text {
                    item: right,
                    text: b,
                },
            ) => {
                let kind = text_unit_kind(left);
                a == b
                    && kind == text_unit_kind(right)
                    && match kind {
                        0 => true,
                        1 => left.tool_call_id == right.tool_call_id,
                        _ => {
                            left.role == right.role
                                && match (&left.tool_calls, &right.tool_calls) {
                                    (None, None) => true,
                                    (Some(a), Some(b)) => {
                                        a.len() == b.len()
                                            && a.iter().zip(b).all(|(a, b)| {
                                                a.id == b.id
                                                    && a.name == b.name
                                                    && a.arguments == b.arguments
                                            })
                                    }
                                    _ => false,
                                }
                                && left.tool_call_id == right.tool_call_id
                                && left
                                    .meta
                                    .as_ref()
                                    .and_then(|meta| meta.get("__stravia_artifact_references"))
                                    .filter(|value| !value.is_null())
                                    == right
                                        .meta
                                        .as_ref()
                                        .and_then(|meta| meta.get("__stravia_artifact_references"))
                                        .filter(|value| !value.is_null())
                        }
                    }
            }
            (
                Self::ToolCall {
                    id,
                    name,
                    arguments,
                },
                Self::ToolCall {
                    id: b,
                    name: n,
                    arguments: args,
                },
            ) => id == b && name == n && arguments == args,
            (
                Self::ToolOutput {
                    id,
                    output,
                    is_error,
                },
                Self::ToolOutput {
                    id: b,
                    output: data,
                    is_error: err,
                },
            ) => id == b && output == data && is_error == err,
            (
                Self::ToolOutput {
                    id,
                    output,
                    is_error,
                },
                Self::Text { item, text },
            )
            | (
                Self::Text { item, text },
                Self::ToolOutput {
                    id,
                    output,
                    is_error,
                },
            ) => {
                text_unit_kind(item) == 1
                    && item.tool_call_id.as_deref() == Some(*id)
                    && is_error.is_none()
                    && output.as_str() == Some(*text)
            }
            // Mixed schemas still compare exact semantic values, not digests.
            (Self::Owned(value), borrowed) | (borrowed, Self::Owned(value)) => {
                *value
                    == serde_json::to_value(borrowed)
                        .expect("canonical history unit must serialize")
            }
            _ => false,
        }
    }
}

struct HistoryText<'a>(&'a str);

impl serde::Serialize for HistoryText<'_> {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        use serde::ser::SerializeMap;
        let mut map = serializer.serialize_map(Some(2))?;
        for key in HistoryObject::Text.keys() {
            match key.as_str() {
                "type" => map.serialize_entry(key, "text")?,
                "text" => map.serialize_entry(key, self.0)?,
                _ => unreachable!(),
            }
        }
        map.end()
    }
}

impl serde::Serialize for HistoryUnit<'_> {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        use serde::ser::SerializeMap;
        let (item, text) = match self {
            Self::Text { item, text } => (item, text),
            Self::Owned(value) => return serde::Serialize::serialize(value, serializer),
            Self::ToolCall {
                id,
                name,
                arguments,
            } => {
                #[derive(serde::Serialize)]
                struct Call<'a> {
                    arguments: &'a Value,
                    id: &'a str,
                    name: &'a str,
                }
                #[derive(serde::Serialize)]
                struct OrderedCall<'a> {
                    id: &'a str,
                    name: &'a str,
                    arguments: &'a Value,
                }
                let mut map = serializer.serialize_map(Some(2))?;
                map.serialize_entry("role", "assistant")?;
                if json_insertion_order() {
                    map.serialize_entry(
                        "tool_call",
                        &OrderedCall {
                            id,
                            name,
                            arguments,
                        },
                    )?;
                } else {
                    map.serialize_entry(
                        "tool_call",
                        &Call {
                            id,
                            name,
                            arguments,
                        },
                    )?;
                }
                return map.end();
            }
            Self::ToolOutput {
                id,
                output,
                is_error,
            } => {
                let mut map = serializer.serialize_map(Some(4))?;
                for key in HistoryObject::Tool.keys() {
                    match key.as_str() {
                        "role" => map.serialize_entry(key, "tool")?,
                        "tool_call_id" => map.serialize_entry(key, id)?,
                        "output" => map.serialize_entry(key, output)?,
                        "is_error" => map.serialize_entry(key, is_error)?,
                        _ => unreachable!(),
                    }
                }
                return map.end();
            }
        };
        let assistant = item.role == super::Role::Assistant;
        let tool = item.role == super::Role::Tool && item.tool_call_id.is_some();
        let keys = if assistant {
            HistoryObject::Assistant.keys()
        } else if tool {
            HistoryObject::Tool.keys()
        } else {
            HistoryObject::Message.keys()
        };
        let mut map = serializer.serialize_map(Some(keys.len()))?;
        for key in keys {
            match key.as_str() {
                "role" => map.serialize_entry(key, &item.role)?,
                "content" if assistant => map.serialize_entry(key, &HistoryText(text))?,
                "content" => map.serialize_entry(key, &[HistoryText(text)])?,
                // Struct serializers emit declaration order, whereas the old
                // Value projection uses JSON Map order for each tool call.
                "tool_calls" => map.serialize_entry(
                    key,
                    &serde_json::to_value(&item.tool_calls)
                        .expect("canonical tool calls must serialize"),
                )?,
                "tool_call_id" => map.serialize_entry(key, &item.tool_call_id)?,
                "artifact_references" => map.serialize_entry(
                    key,
                    &item
                        .meta
                        .as_ref()
                        .and_then(|meta| meta.get("__stravia_artifact_references")),
                )?,
                "output" => map.serialize_entry(key, text)?,
                "is_error" => map.serialize_entry(key, &Option::<bool>::None)?,
                _ => unreachable!(),
            }
        }
        map.end()
    }
}

// 与比较路径共用单元边界。纯文本（含带调用 ID 的工具输出）无需分配单元素 Vec。
fn borrowed_history_units(item: &AiItem) -> impl Iterator<Item = HistoryUnit<'_>> {
    let (single, many) = match &item.content {
        MessageContent::Text(text) if item.tool_calls.is_none() && item.meta.is_none() => {
            (Some(HistoryUnit::Text { item, text }), Vec::new())
        }
        _ => (None, history_units(item)),
    };
    single.into_iter().chain(many)
}

fn history_units(item: &AiItem) -> Vec<HistoryUnit<'_>> {
    if history_native_item_fields(item).is_none() {
        if let MessageContent::Text(text) = &item.content {
            let mut units = Vec::with_capacity(1 + item.tool_calls.as_ref().map_or(0, Vec::len));
            if !text.is_empty() || item.role != super::Role::Assistant {
                units.push(HistoryUnit::Text { item, text });
            }
            if item.role == super::Role::Assistant {
                assistant_history_tail(item, &mut units, &[]);
                if units.is_empty() {
                    units.push(HistoryUnit::Text { item, text });
                }
            }
            return units;
        }
        if item.role == super::Role::Assistant
            && !item.is_compaction_trigger()
            && !item.is_compaction()
        {
            return assistant_history_units(item);
        }
        if let MessageContent::Blocks(blocks) = &item.content
            && !blocks.is_empty()
            && blocks
                .iter()
                .all(|b| matches!(b, ContentBlock::ToolResult { .. }))
        {
            return blocks
                .iter()
                .map(|block| {
                    let ContentBlock::ToolResult {
                        tool_use_id,
                        content,
                        is_error,
                        ..
                    } = block
                    else {
                        unreachable!()
                    };
                    HistoryUnit::ToolOutput {
                        id: tool_use_id,
                        output: content,
                        is_error: *is_error,
                    }
                })
                .collect();
        }
    }
    history_item_values(item)
        .into_iter()
        .map(HistoryUnit::Owned)
        .collect()
}

// 原始块和规范化单元共享白名单。Thinking 投影后也可能是 reasoning；
// 直接匹配变体，避免为分类复制长摘要或密文。
macro_rules! thinking_kinds {
    ($($variant:ident => $tag:literal),+ $(,)?) => {
        /// 仅分类；调用方仍须核对助手角色、附加语义和保留的密文。
        pub fn is_thinking_block(block: &ContentBlock) -> bool {
            matches!(block, $(ContentBlock::$variant { .. })|+)
        }

        /// 仅允许独立的助手思考单元，不穿透原生扩展字段包装。
        pub fn is_assistant_thinking_unit(unit: &serde_json::Value) -> bool {
            unit.get("role").and_then(serde_json::Value::as_str) == Some("assistant")
                && matches!(unit.pointer("/content/type").and_then(serde_json::Value::as_str), Some($($tag)|+))
        }
    };
}

thinking_kinds! {
    Thinking => "thinking",
    Reasoning => "reasoning",
    RedactedThinking => "redacted_thinking",
}

/// Canonical semantic units of one history item, in emission order. Callers
/// that only need a digest and count should use
/// [`append_history_context_hash_with_count`] to avoid owned text copies.
pub fn history_item_values(item: &AiItem) -> Vec<serde_json::Value> {
    let values = if let Some(mut native) = native_compaction_item(item) {
        if let Some(fields) = native.as_object_mut() {
            for key in [
                "id",
                "status",
                "metadata",
                "internal_chat_message_metadata_passthrough",
            ] {
                fields.remove(key);
            }
        }
        vec![serde_json::Value::Object(serde_json::Map::from_iter([
            ("role".into(), serde_json::json!(item.role)),
            ("native_compaction".into(), native),
        ]))]
    } else if item.role == super::Role::Assistant {
        assistant_history_units(item)
            .into_iter()
            .map(|unit| match unit {
                HistoryUnit::Owned(value) => value,
                other => {
                    serde_json::to_value(other).expect("canonical assistant unit must serialize")
                }
            })
            .collect()
    } else if let Some(values) = tool_output_history_values(item) {
        values
    } else {
        vec![history_item_value(item)]
    };
    if let Some(fields) = history_native_item_fields(item) {
        return vec![serde_json::Value::Object(serde_json::Map::from_iter([
            ("items".into(), serde_json::Value::Array(values)),
            ("native_item_fields".into(), fields),
        ]))];
    }
    values
}

// This bag contains additive wire fields, not just metadata. Preserve every
// unclassified extension conservatively: it may carry model content. Only the
// protocol's application metadata and internal tracking carrier are non-semantic.
fn history_native_item_fields(item: &AiItem) -> Option<serde_json::Value> {
    let fields = item.meta.as_ref()?.get("__open_responses_item_fields")?;
    let Some(object) = fields.as_object() else {
        return Some(fields.clone());
    };
    let semantic = object
        .iter()
        .filter(|(key, _)| {
            !matches!(
                key.as_str(),
                "metadata" | "internal_chat_message_metadata_passthrough"
            )
        })
        .map(|(key, value)| (key.clone(), value.clone()))
        .collect::<serde_json::Map<_, _>>();
    (!semantic.is_empty()).then_some(serde_json::Value::Object(semantic))
}

fn history_item_value(item: &AiItem) -> serde_json::Value {
    // Move projected JSON into its parent: json! serializes Value expressions
    // again, recursively copying already-owned text and nested payloads.
    let content = match &item.content {
        MessageContent::Text(text) => {
            serde_json::json!([{ "type": "text", "text": text }])
        }
        MessageContent::Blocks(blocks)
            if blocks
                .iter()
                .all(|block| matches!(block, ContentBlock::Text { .. })) =>
        {
            serde_json::Value::Array(vec![serde_json::Value::Object(serde_json::Map::from_iter(
                [
                    ("type".into(), serde_json::json!("text")),
                    (
                        "text".into(),
                        serde_json::Value::String(
                            blocks.iter().filter_map(ContentBlock::as_text).collect(),
                        ),
                    ),
                ],
            ))])
        }
        MessageContent::Blocks(blocks) => {
            serde_json::Value::Array(blocks.iter().map(history_content_block_value).collect())
        }
    };
    let artifact_references = item
        .meta
        .as_ref()
        .and_then(|meta| meta.get("__stravia_artifact_references"));
    serde_json::Value::Object(serde_json::Map::from_iter([
        ("role".into(), serde_json::json!(&item.role)),
        ("content".into(), content),
        ("tool_calls".into(), serde_json::json!(&item.tool_calls)),
        ("tool_call_id".into(), serde_json::json!(&item.tool_call_id)),
        (
            "artifact_references".into(),
            serde_json::json!(artifact_references),
        ),
    ]))
}

fn assistant_history_units(item: &AiItem) -> Vec<HistoryUnit<'_>> {
    let mut values = Vec::with_capacity(1 + item.tool_calls.as_ref().map_or(0, Vec::len));
    let mut text = String::new();
    let mut represented_tool_calls = Vec::new();

    let flush_text = |values: &mut Vec<HistoryUnit<'_>>, text: &mut String| {
        if !text.is_empty() {
            values.push(HistoryUnit::Owned(assistant_content_value(
                serde_json::Value::Object(serde_json::Map::from_iter([
                    ("type".into(), serde_json::json!("text")),
                    (
                        "text".into(),
                        serde_json::Value::String(std::mem::take(text)),
                    ),
                ])),
            )));
        }
    };

    match &item.content {
        MessageContent::Text(value) => text.push_str(value),
        MessageContent::Blocks(blocks) => {
            for block in blocks {
                match block {
                    ContentBlock::Text { text: value, .. } => text.push_str(value),
                    ContentBlock::Thinking {
                        thinking,
                        signature,
                    } => {
                        flush_text(&mut values, &mut text);
                        values.push(HistoryUnit::Owned(reasoning_value(
                            thinking.clone(),
                            signature.as_deref(),
                        )));
                    }
                    ContentBlock::Reasoning {
                        summary,
                        content,
                        encrypted_content,
                    } => {
                        flush_text(&mut values, &mut text);
                        values.push(HistoryUnit::Owned(assistant_content_value(
                            serde_json::json!({
                                "type": "reasoning",
                                "summary": summary,
                                "content": content,
                                "encrypted_content": encrypted_content,
                            }),
                        )));
                    }
                    ContentBlock::ToolUse {
                        id, name, input, ..
                    } => {
                        flush_text(&mut values, &mut text);
                        represented_tool_calls.push(id.as_str());
                        values.push(HistoryUnit::ToolCall {
                            id,
                            name,
                            arguments: Cow::Borrowed(input),
                        });
                    }
                    other => {
                        flush_text(&mut values, &mut text);
                        values.push(HistoryUnit::Owned(assistant_content_value(
                            history_content_block_value(other),
                        )));
                    }
                }
            }
        }
    }
    flush_text(&mut values, &mut text);

    assistant_history_tail(item, &mut values, &represented_tool_calls);

    if values.is_empty() {
        values.push(HistoryUnit::Text { item, text: "" });
    }
    values
}

fn assistant_history_tail<'a>(
    item: &'a AiItem,
    values: &mut Vec<HistoryUnit<'a>>,
    represented_tool_calls: &[&str],
) {
    for call in item.tool_calls.iter().flatten() {
        if represented_tool_calls.contains(&call.id.as_str()) {
            continue;
        }
        let arguments = if call.format.is_plain_text() {
            serde_json::Value::String(call.arguments.clone())
        } else {
            serde_json::from_str(&call.arguments)
                .unwrap_or_else(|_| serde_json::Value::String(call.arguments.clone()))
        };
        values.push(HistoryUnit::ToolCall {
            id: &call.id,
            name: &call.name,
            arguments: Cow::Owned(arguments),
        });
    }

    if let Some(artifact_references) = item
        .meta
        .as_ref()
        .and_then(|meta| meta.get("__stravia_artifact_references"))
    {
        values.push(HistoryUnit::Owned(serde_json::json!({
            "role": "assistant",
            "artifact_references": artifact_references,
        })));
    }
}

fn tool_output_history_values(item: &AiItem) -> Option<Vec<serde_json::Value>> {
    if let MessageContent::Blocks(blocks) = &item.content
        && !blocks.is_empty()
        && blocks
            .iter()
            .all(|block| matches!(block, ContentBlock::ToolResult { .. }))
    {
        return Some(
            blocks
                .iter()
                .filter_map(|block| match block {
                    ContentBlock::ToolResult {
                        tool_use_id,
                        content,
                        is_error,
                        ..
                    } => Some(tool_output_value(tool_use_id, content.clone(), *is_error)),
                    _ => None,
                })
                .collect(),
        );
    }
    if item.role != super::Role::Tool {
        return None;
    }
    let call_id = item.tool_call_id.as_deref()?;
    let output = match &item.content {
        MessageContent::Text(text) => serde_json::Value::String(text.as_ref().clone()),
        MessageContent::Blocks(blocks) => {
            let mut values = blocks
                .iter()
                .map(|block| match block {
                    ContentBlock::Unknown { raw } => raw.clone(),
                    other => history_content_block_value(other),
                })
                .collect::<Vec<_>>();
            if values.len() == 1 {
                values.pop().expect("one projected tool output block")
            } else {
                serde_json::Value::Array(values)
            }
        }
    };
    Some(vec![tool_output_value(call_id, output, None)])
}

fn tool_output_value(
    call_id: &str,
    output: serde_json::Value,
    is_error: Option<bool>,
) -> serde_json::Value {
    serde_json::Value::Object(serde_json::Map::from_iter([
        ("role".into(), serde_json::json!("tool")),
        ("tool_call_id".into(), serde_json::json!(call_id)),
        ("output".into(), output),
        ("is_error".into(), serde_json::json!(is_error)),
    ]))
}

fn assistant_content_value(content: serde_json::Value) -> serde_json::Value {
    serde_json::Value::Object(serde_json::Map::from_iter([
        ("role".into(), serde_json::json!("assistant")),
        ("content".into(), content),
    ]))
}

fn reasoning_value(text: String, encrypted_content: Option<&str>) -> serde_json::Value {
    assistant_content_value(serde_json::Value::Object(serde_json::Map::from_iter([
        ("type".into(), serde_json::json!("reasoning")),
        (
            "summary".into(),
            serde_json::Value::Array(vec![serde_json::Value::String(text)]),
        ),
        ("content".into(), serde_json::Value::Array(Vec::new())),
        (
            "encrypted_content".into(),
            serde_json::json!(encrypted_content),
        ),
    ])))
}

#[cfg(test)]
fn tool_call_value(id: &str, name: &str, arguments: serde_json::Value) -> serde_json::Value {
    serde_json::Value::Object(serde_json::Map::from_iter([
        ("role".into(), serde_json::json!("assistant")),
        (
            "tool_call".into(),
            serde_json::Value::Object(serde_json::Map::from_iter([
                ("id".into(), serde_json::json!(id)),
                ("name".into(), serde_json::json!(name)),
                ("arguments".into(), arguments),
            ])),
        ),
    ]))
}

/// Compares the same semantic projection used by history fingerprints.
///
/// Typed content, role order, media identity and native state are retained;
/// delivery metadata and cache policy are not. Unclassified additive wire
/// fields remain significant until explicitly classified as non-semantic.
pub fn history_items_equal(left: &[AiItem], right: &[AiItem]) -> bool {
    history_item_refs_equal(left, right)
}

/// Compare borrowed sequences with the same canonical units as the slice entry
/// point. Shared histories need not clone items into a contiguous owned slice.
pub fn history_item_refs_equal<'a>(
    left: impl IntoIterator<Item = &'a AiItem>,
    right: impl IntoIterator<Item = &'a AiItem>,
) -> bool {
    left.into_iter()
        .flat_map(borrowed_history_units)
        .eq(right.into_iter().flat_map(borrowed_history_units))
}

pub fn append_history_context_hash(previous: &[u8; 32], item: &AiItem) -> [u8; 32] {
    append_history_context_hash_with_count(previous, item).0
}

/// Internal workspace projection: count and digest share the same borrowed units.
pub fn append_history_context_hash_with_count(
    previous: &[u8; 32],
    item: &AiItem,
) -> ([u8; 32], usize) {
    let mut count = 0;
    let hash = borrowed_history_units(item).fold(*previous, |previous, value| {
        count += 1;
        append_history_unit_hash(previous, &value)
    });
    (hash, count)
}

pub fn history_context_hash(items: &[AiItem]) -> [u8; 32] {
    history_context_hash_with_count(items).0
}

/// Internal workspace projection for immutable history snapshots.
pub fn history_context_hash_with_count(items: &[AiItem]) -> ([u8; 32], usize) {
    let mut digest = blake3_digest(b"stravia-generation-chain-history-v1");
    let mut count = 0;
    for item in items {
        let (next, units) = append_history_context_hash_with_count(&digest, item);
        digest = next;
        count += units;
    }
    (digest, count)
}

/// Folds one already-owned canonical unit value into a running context hash.
/// For typed items, prefer [`append_history_context_hash_with_count`].
pub fn append_history_value_hash(previous: [u8; 32], value: serde_json::Value) -> [u8; 32] {
    append_history_serialized_hash(previous, &value)
}

fn assistant_text_json_envelope() -> (&'static str, &'static str) {
    use std::sync::OnceLock;
    static ENVELOPE: OnceLock<(String, String)> = OnceLock::new();
    let (prefix, suffix) = ENVELOPE.get_or_init(|| {
        let sentinel = AiItem::output_text("");
        let rendered = serde_json::to_string(&HistoryUnit::Text {
            item: &sentinel,
            text: "\0",
        })
        .expect("assistant text unit must serialize");
        let (prefix, suffix) = rendered
            .split_once(r"\u0000")
            .expect("sentinel JSON escape must appear verbatim");
        (prefix.to_owned(), suffix.to_owned())
    });
    (prefix.as_str(), suffix.as_str())
}

fn needs_json_escape(bytes: &[u8]) -> bool {
    const LO: u64 = 0x0101_0101_0101_0101;
    const HI: u64 = 0x8080_8080_8080_8080;
    const CTRL: u64 = 0x2020_2020_2020_2020;
    const QUOTE: u64 = u64::from_ne_bytes([b'"'; 8]);
    const SLASH: u64 = u64::from_ne_bytes([b'\\'; 8]);
    let (chunks, remainder) = bytes.as_chunks::<8>();
    for &chunk in chunks {
        let word = u64::from_ne_bytes(chunk);
        // 任意字节 < 0x20 时，无符号减 0x20 产生高位 1 且原字节最高位为 0；>= 0x20 绝不借位。
        let has_ctrl = word.wrapping_sub(CTRL) & !word & HI;
        let q = word ^ QUOTE;
        let has_quote = q.wrapping_sub(LO) & !q & HI;
        let s = word ^ SLASH;
        let has_slash = s.wrapping_sub(LO) & !s & HI;
        if (has_ctrl | has_quote | has_slash) != 0 {
            return true;
        }
    }
    remainder
        .iter()
        .any(|&b| b < 0x20 || b == b'"' || b == b'\\')
}

// 将 JSON 标点等碎片合并成连续块，长字符串直接交给 BLAKE3。
pub(crate) struct Blake3Writer<'a> {
    hasher: &'a mut blake3::Hasher,
    buffer: [u8; 512],
    used: usize,
}

impl<'a> Blake3Writer<'a> {
    pub(crate) fn new(hasher: &'a mut blake3::Hasher) -> Self {
        Self {
            hasher,
            buffer: [0; 512],
            used: 0,
        }
    }
    fn drain(&mut self) {
        self.hasher.update(&self.buffer[..self.used]);
        self.used = 0;
    }
    fn update(&mut self, bytes: &[u8]) {
        if bytes.len() > self.buffer.len() - self.used {
            self.drain();
        }
        if bytes.len() >= self.buffer.len() {
            self.hasher.update(bytes);
        } else {
            self.buffer[self.used..self.used + bytes.len()].copy_from_slice(bytes);
            self.used += bytes.len();
        }
    }
}

impl std::io::Write for Blake3Writer<'_> {
    fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
        self.update(bytes);
        Ok(bytes.len())
    }
    fn flush(&mut self) -> std::io::Result<()> {
        self.drain();
        Ok(())
    }
}

impl Drop for Blake3Writer<'_> {
    fn drop(&mut self) {
        self.drain();
    }
}

fn history_unit_hash(unit: &HistoryUnit<'_>) -> [u8; 32] {
    if let HistoryUnit::Text { item, text } = unit
        && item.role == super::Role::Assistant
        && !needs_json_escape(text.as_bytes())
    {
        let (prefix, suffix) = assistant_text_json_envelope();
        return blake3_slices(&[prefix.as_bytes(), text.as_bytes(), suffix.as_bytes()]);
    }
    let mut hasher = blake3::Hasher::new();
    serde_json::to_writer(Blake3Writer::new(&mut hasher), unit)
        .expect("canonical history unit must serialize");
    hasher.finalize().into()
}

fn append_history_unit_hash(previous: [u8; 32], unit: &HistoryUnit<'_>) -> [u8; 32] {
    if let HistoryUnit::Text { item, text } = unit
        && item.role == super::Role::Assistant
        && !needs_json_escape(text.as_bytes())
    {
        let (prefix, suffix) = assistant_text_json_envelope();
        let total_len = prefix.len() + text.len() + suffix.len();
        let len = (total_len as u64).to_be_bytes();
        return blake3_slices(&[
            b"stravia-generation-chain-history-v1\0",
            &previous,
            &len,
            prefix.as_bytes(),
            text.as_bytes(),
            suffix.as_bytes(),
        ]);
    }
    append_history_serialized_hash(previous, unit)
}

fn append_history_serialized_hash(
    previous: [u8; 32],
    value: &(impl serde::Serialize + ?Sized),
) -> [u8; 32] {
    // 长度前缀属于既有持久化指纹契约；单次序列化到复用缓冲后直接给出长度并整块散列。
    with_serialized_json(value, |bytes| {
        let len = (bytes.len() as u64).to_be_bytes();
        blake3_slices(&[
            b"stravia-generation-chain-history-v1\0",
            &previous,
            &len,
            bytes,
        ])
    })
    .expect("model-visible provider-context unit must serialize as JSON")
}

/// Fingerprints material and controls that can change Provider prompt-cache
/// matching. The projection is intentionally positive: new request fields do
/// not become cache identity until their Provider semantics are classified.
pub fn cache_controls_hash(request: &AiRequest) -> [u8; 32] {
    request_controls_hash(request, ControlPurpose::Cache)
}

/// 持久历史只能使用从客户端请求重建的控制，不含本次规划临时追加的系统块。
pub fn history_request_controls_hash(request: &AiRequest) -> [u8; 32] {
    request_controls_hash(request, ControlPurpose::History)
}

/// 上游续接必须与原请求实际发送的控制一致，包括本次规划追加的系统块。
pub fn provider_request_controls_hash(request: &AiRequest) -> [u8; 32] {
    request_controls_hash(request, ControlPurpose::Provider)
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum ControlPurpose {
    Cache,
    History,
    Provider,
}

fn request_controls_hash(request: &AiRequest, purpose: ControlPurpose) -> [u8; 32] {
    // 存量节点只保存客户端控制摘要，不保存完整控制参数；重建历史时无法重算。
    // 历史控制身份固定为原 SHA-256，独立于可从消息重建的 BLAKE3 上下文。
    with_serialized_json(
        &RequestControls { request, purpose },
        if purpose == ControlPurpose::Cache {
            blake3_digest
        } else {
            hash_bytes
        },
    )
    .expect("request controls must serialize as JSON")
}

struct RequestControls<'a> {
    request: &'a AiRequest,
    purpose: ControlPurpose,
}

impl serde::Serialize for RequestControls<'_> {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        use serde::ser::SerializeMap;
        let r = self.request;
        let p = &r.parameters;
        let mut map = serializer.serialize_map(None)?;
        map.serialize_entry("model", &r.model)?;
        map.serialize_entry("instructions", &r.instructions)?;
        let cache = self.purpose == ControlPurpose::Cache;
        if self.purpose != ControlPurpose::History && !r.meta.system_blocks.is_empty() {
            map.serialize_entry("system_blocks", &r.meta.system_blocks)?;
        }
        map.serialize_entry(
            "tools",
            &r.tools
                .as_deref()
                .filter(|tools| cache || !tools.is_empty())
                .map(ControlTools),
        )?;
        map.serialize_entry("tool_choice", &r.tool_choice)?;
        map.serialize_entry("parallel_tool_calls", &r.parallel_tool_calls)?;
        map.serialize_entry("reasoning", &r.reasoning)?;
        map.serialize_entry("response_format", &r.response_format)?;
        macro_rules! optional {
            ($name:literal, $value:expr) => {
                if let Some(value) = $value {
                    map.serialize_entry($name, value)?;
                }
            };
        }
        if !cache {
            optional!("temperature", &r.generation.temperature);
            optional!("top_p", &r.generation.top_p);
            optional!("seed", &r.generation.seed);
            optional!("stop", &r.generation.stop);
            optional!("presence_penalty", &r.generation.presence_penalty);
            optional!("frequency_penalty", &r.generation.frequency_penalty);
            // Sampling and output scores affect history identity, not the
            // prompt prefix eligible for reuse on the same Target.
            optional!("top_k", &p.top_k);
            optional!("min_p", &p.min_p);
            optional!("repetition_penalty", &p.repetition_penalty);
            optional!("candidate_count", &p.candidate_count);
            if let Some(bias) = &p.logit_bias {
                // HashMap 的顺序不是契约；只排序借用，不复制参数正文。
                let sorted: std::collections::BTreeMap<_, _> = bias.iter().collect();
                map.serialize_entry("logit_bias", &sorted)?;
            }
            optional!("logprobs", &p.logprobs);
        }
        optional!("modalities", &p.modalities);
        optional!("audio", &p.audio);
        optional!("verbosity", &p.verbosity);
        optional!("max_tool_calls", &p.max_tool_calls);
        optional!("truncation", &p.truncation);
        optional!("service_tier", &p.service_tier);
        optional!("generate", &p.generate);
        if !p.native_tools.is_empty() {
            map.serialize_entry("native_tools", &p.native_tools)?;
        }
        optional!("compaction", &p.compaction);
        if cache {
            optional!("cache_key", &p.cache.key);
            optional!("cache_retention", &p.cache.retention);
        }
        map.end()
    }
}

struct ControlTools<'a>(&'a [ToolSpec]);

impl serde::Serialize for ControlTools<'_> {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        use serde::ser::SerializeSeq;
        #[derive(serde::Serialize)]
        struct Tool<'a> {
            name: &'a str,
            description: &'a Option<String>,
            parameters: &'a serde_json::Value,
            strict: Option<bool>,
            #[serde(skip_serializing_if = "Option::is_none")]
            defer_loading: Option<bool>,
        }
        let mut sequence = serializer.serialize_seq(Some(self.0.len()))?;
        for tool in self.0 {
            sequence.serialize_element(&Tool {
                name: &tool.name,
                description: &tool.description,
                parameters: &tool.parameters,
                strict: tool.strict,
                defer_loading: tool.defer_loading,
            })?;
        }
        sequence.end()
    }
}

pub fn hash_bytes(bytes: &[u8]) -> [u8; 32] {
    sha256_slices(&[bytes])
}

pub fn hash_hex(hash: &[u8; 32]) -> String {
    const HEX: &[u8; 16] = b"0123456789abcdef";
    let mut out = [0u8; 64];
    for (i, &byte) in hash.iter().enumerate() {
        out[i * 2] = HEX[(byte >> 4) as usize];
        out[i * 2 + 1] = HEX[(byte & 0x0f) as usize];
    }
    String::from_utf8(out.to_vec()).expect("hex encoding is valid ASCII")
}

fn history_content_block_value(block: &ContentBlock) -> serde_json::Value {
    match block {
        ContentBlock::Text { text, .. } => {
            serde_json::json!({ "type": "text", "text": text })
        }
        ContentBlock::Image { source, detail, .. } => {
            serde_json::Value::Object(serde_json::Map::from_iter([
                ("type".into(), serde_json::json!("image")),
                ("source".into(), media_source_value(source)),
                ("detail".into(), serde_json::json!(detail)),
            ]))
        }
        ContentBlock::Audio { source } => serde_json::Value::Object(serde_json::Map::from_iter([
            ("type".into(), serde_json::json!("audio")),
            ("source".into(), media_source_value(source)),
        ])),
        ContentBlock::File { source, media_type } => {
            serde_json::Value::Object(serde_json::Map::from_iter([
                ("type".into(), serde_json::json!("file")),
                ("source".into(), media_source_value(source)),
                ("media_type".into(), serde_json::json!(media_type)),
            ]))
        }
        ContentBlock::Video { source, media_type } => {
            serde_json::Value::Object(serde_json::Map::from_iter([
                ("type".into(), serde_json::json!("video")),
                ("source".into(), media_source_value(source)),
                ("media_type".into(), serde_json::json!(media_type)),
            ]))
        }
        ContentBlock::Thinking {
            thinking,
            signature,
        } => serde_json::json!({
            "type": "thinking",
            "thinking": thinking,
            "signature": signature,
        }),
        ContentBlock::Reasoning {
            summary,
            content,
            encrypted_content,
        } => serde_json::json!({
            "type": "reasoning",
            "summary": summary,
            "content": content,
            "encrypted_content": encrypted_content,
        }),
        ContentBlock::Compaction { encrypted_content } => serde_json::json!({
            "type": "compaction", "encrypted_content": encrypted_content,
        }),
        ContentBlock::CompactionTrigger {} => serde_json::json!({"type": "compaction_trigger"}),
        ContentBlock::AgentMessage(_) => {
            serde_json::to_value(block).expect("agent message contains only strings")
        }
        ContentBlock::ToolSearchCall { raw } | ContentBlock::ToolSearchOutput { raw } => {
            raw.clone()
        }
        ContentBlock::ConfigurationUpdate(update) => {
            let mut obj = serde_json::Map::new();
            obj.insert("type".into(), "configuration_update".into());
            if let Some(reasoning) = &update.reasoning {
                let mut r = serde_json::Map::new();
                if let Some(level) = reasoning.level {
                    r.insert("level".into(), serde_json::json!(level));
                }
                if let Some(summary) = reasoning.summary {
                    r.insert("summary".into(), serde_json::json!(summary));
                }
                if !r.is_empty() {
                    obj.insert("reasoning".into(), serde_json::Value::Object(r));
                }
            }
            if let Some(format) = &update.response_format
                && let Ok(value) = serde_json::to_value(format)
            {
                obj.insert("response_format".into(), value);
            }
            if let Some(verbosity) = update.verbosity
                && let Ok(value) = serde_json::to_value(verbosity)
            {
                obj.insert("verbosity".into(), value);
            }
            serde_json::Value::Object(obj)
        }
        ContentBlock::RedactedThinking { data } => serde_json::json!({
            "type": "redacted_thinking",
            "data": data,
        }),
        ContentBlock::ToolUse {
            id, name, input, ..
        } => serde_json::json!({
            "type": "tool_use",
            "id": id,
            "name": name,
            "input": input,
        }),
        ContentBlock::ToolResult {
            tool_use_id,
            content,
            is_error,
            ..
        } => serde_json::json!({
            "type": "tool_result",
            "tool_use_id": tool_use_id,
            "content": content,
            "is_error": is_error,
        }),
        ContentBlock::ServerToolUse {
            id,
            name,
            input,
            server_type,
            ..
        } => serde_json::json!({
            "type": "server_tool_use",
            "id": id,
            "name": name,
            "input": input,
            "server_type": server_type,
        }),
        ContentBlock::ServerToolResult {
            tool_use_id,
            content,
            server_type,
            ..
        } => serde_json::json!({
            "type": "server_tool_result",
            "tool_use_id": tool_use_id,
            "content": content,
            "server_type": server_type,
        }),
        ContentBlock::Document {
            source,
            title,
            context,
            ..
        } => serde_json::Value::Object(serde_json::Map::from_iter([
            ("type".into(), serde_json::json!("document")),
            ("source".into(), history_document_source_value(source)),
            ("title".into(), serde_json::json!(title)),
            ("context".into(), serde_json::json!(context)),
        ])),
        ContentBlock::SearchResult {
            content,
            source,
            title,
            ..
        } => serde_json::Value::Object(serde_json::Map::from_iter([
            ("type".into(), serde_json::json!("search_result")),
            (
                "content".into(),
                serde_json::Value::Array(content.iter().map(history_content_block_value).collect()),
            ),
            ("source".into(), serde_json::json!(source)),
            ("title".into(), serde_json::json!(title)),
        ])),
        ContentBlock::ContainerUpload { file_id, .. } => serde_json::json!({
            "type": "container_upload",
            "file_id": file_id,
        }),
        ContentBlock::Citation { cited_text, source } => serde_json::json!({
            "type": "citation",
            "cited_text": cited_text,
            "source": source,
        }),
        ContentBlock::ExecutableCode { code, language, id } => serde_json::json!({
            "type": "executable_code",
            "code": code,
            "language": language,
            "id": id,
        }),
        ContentBlock::CodeExecutionResult {
            return_code,
            stdout,
            stderr,
            id,
        } => serde_json::json!({
            "type": "code_execution_result",
            "return_code": return_code,
            "stdout": stdout,
            "stderr": stderr,
            "id": id,
        }),
        ContentBlock::Refusal { refusal } => serde_json::json!({
            "type": "refusal",
            "refusal": refusal,
        }),
        ContentBlock::PlatformToolActivity(activity) => serde_json::json!({
            "type": "platform_tool_activity",
            "activity": activity,
        }),
        ContentBlock::Unknown { raw } => serde_json::json!({
            "type": "unknown",
            "raw": raw,
        }),
    }
}

fn history_document_source_value(source: &DocumentSource) -> serde_json::Value {
    match source {
        DocumentSource::Base64Pdf { data } => {
            serde_json::json!({ "type": "base64_pdf", "data": data })
        }
        DocumentSource::PlainText { data } => {
            serde_json::json!({ "type": "plain_text", "data": data })
        }
        DocumentSource::Url(url) => serde_json::json!({ "type": "url", "url": url }),
        DocumentSource::Blocks { content } => {
            serde_json::Value::Object(serde_json::Map::from_iter([
                ("type".into(), serde_json::json!("blocks")),
                (
                    "content".into(),
                    serde_json::Value::Array(
                        content.iter().map(history_content_block_value).collect(),
                    ),
                ),
            ]))
        }
    }
}

fn media_source_value(source: &MediaSource) -> serde_json::Value {
    match source {
        MediaSource::Base64 { media_type, data } => serde_json::json!({
            "type": "base64",
            "media_type": media_type,
            "data": data,
        }),
        MediaSource::Url(url) => serde_json::json!({
            "type": "url",
            "url": url,
        }),
        MediaSource::FileId { file_id, detail } => serde_json::json!({
            "type": "file_id",
            "file_id": file_id,
            "detail": detail,
        }),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::protocol::ir::{
        AiItem, AiItemAudience, AiItemProvenance, AiItemStatus, ContentBlock, MessageContent, Role,
        ToolCall,
    };

    #[test]
    fn agent_message_prefix_binds_route_and_part_kind() {
        use crate::protocol::ir::{AgentMessageBlock, AgentMessagePart};
        let item = |recipient: &str, part| AiItem {
            role: Role::User,
            content: MessageContent::Blocks(vec![ContentBlock::AgentMessage(Box::new(
                AgentMessageBlock {
                    id: Some("amsg_case".into()),
                    author: Some("a".into()),
                    recipient: Some(recipient.into()),
                    content: vec![part],
                },
            ))]),
            tool_calls: None,
            tool_call_id: None,
            meta: None,
        };
        let plain = item("b", AgentMessagePart::Text("sample".into()));
        let restored: AiItem =
            serde_json::from_value(serde_json::to_value(&plain).unwrap()).unwrap();
        assert_borrowed_history_matches_owned(std::slice::from_ref(&plain));
        let digest = history_context_hash(&[plain]);
        assert_eq!(digest, history_context_hash(&[restored]));
        assert_ne!(
            digest,
            history_context_hash(&[item("c", AgentMessagePart::Text("sample".into()))])
        );
        assert_ne!(
            digest,
            history_context_hash(&[item(
                "b",
                AgentMessagePart::EncryptedContent("sample".into())
            )])
        );
    }

    #[test]
    fn legacy_activation_hint_is_not_an_independent_request_control() {
        let mut canonical = AiRequest::new("model", Vec::new());
        canonical.reasoning.level = Some(crate::thinking::ThinkingLevel::High);
        let mut legacy = canonical.clone();
        legacy.reasoning = serde_json::from_value(serde_json::json!({
            "level": "high", "enabled": true, "effort": "low"
        }))
        .unwrap();
        assert_eq!(
            cache_controls_hash(&canonical),
            cache_controls_hash(&legacy)
        );
        assert_eq!(
            history_request_controls_hash(&canonical),
            history_request_controls_hash(&legacy)
        );
        legacy.reasoning.level = Some(crate::thinking::ThinkingLevel::Off);
        assert_ne!(
            cache_controls_hash(&canonical),
            cache_controls_hash(&legacy)
        );
    }

    fn assert_borrowed_history_matches_owned(items: &[AiItem]) {
        let mut expected = blake3_digest(b"stravia-generation-chain-history-v1");
        let mut count = 0;
        let mut hashes = Vec::new();
        for item in items {
            let owned = history_item_values(item);
            assert_eq!(
                serde_json::to_vec(&history_units(item)).unwrap(),
                serde_json::to_vec(&owned).unwrap(),
            );
            assert_eq!(
                item_hash(item),
                json_hash(&serde_json::Value::Array(owned.clone()))
            );
            for value in owned {
                // 用独立的完整 JSON 字节验证流式投影、长度与顺序。
                let bytes = serde_json::to_vec(&value).unwrap();
                let mut hasher = blake3::Hasher::new();
                hasher.update(b"stravia-generation-chain-history-v1\0");
                hasher.update(&expected);
                hasher.update(&(bytes.len() as u64).to_be_bytes());
                hasher.update(&bytes);
                expected = hasher.finalize().into();
                hashes.push(json_hash(&value));
                count += 1;
            }
        }
        assert_eq!(history_context_hash(items), expected);
        assert_eq!(history_context_hash_with_count(items), (expected, count));
        let mut incremental = blake3_digest(b"stravia-generation-chain-history-v1");
        let mut incremental_count = 0;
        for item in items {
            let (next, units) = append_history_context_hash_with_count(&incremental, item);
            incremental = next;
            incremental_count += units;
        }
        assert_eq!((incremental, incremental_count), (expected, count));
        assert_eq!(history_unit_count(items), count);
        assert_eq!(item_hashes(items), hashes);
    }

    #[test]
    fn borrowed_units_match_legacy_value_bytes() {
        use crate::protocol::ir::{AiItemMetadata, Role, ToolCall};
        use serde_json::json;
        let mut item = AiItem::output_text("");
        item.content = MessageContent::Blocks(vec![
            ContentBlock::ToolUse {
                id: "a".into(),
                name: "use".into(),
                input: json!({"z":1,"a":["中\n"]}),
                cache_control: None,
            },
            ContentBlock::Reasoning {
                summary: vec!["summary".into()],
                content: vec![],
                encrypted_content: Some("cipher".into()),
            },
        ]);
        item.tool_calls = Some(vec![
            ToolCall::json("a", "use", "{}"),
            ToolCall::json("b", "json", r#"{"y":2,"x":1}"#),
            ToolCall::plain_text("c", "text", "[1]"),
            ToolCall::json("d", "bad", "{"),
        ]);
        item.meta = Some(AiItemMetadata::boxed(
            json!({"__stravia_artifact_references":["file"]}),
        ));
        let expected = [
            tool_call_value("a", "use", json!({"z":1,"a":["中\n"]})),
            assistant_content_value(
                json!({"type":"reasoning","summary":["summary"],"content":[],"encrypted_content":"cipher"}),
            ),
            tool_call_value("b", "json", json!({"x":1,"y":2})),
            tool_call_value("c", "text", json!("[1]")),
            tool_call_value("d", "bad", json!("{")),
            json!({"role":"assistant","artifact_references":["file"]}),
        ];
        let units = history_units(&item);
        assert_eq!(units.len(), expected.len());
        for (unit, value) in units.iter().zip(expected) {
            assert_eq!(
                serde_json::to_vec(unit).unwrap(),
                serde_json::to_vec(&value).unwrap()
            );
        }
        let result = AiItem {
            role: Role::User,
            content: MessageContent::Blocks(vec![ContentBlock::ToolResult {
                tool_use_id: "a".into(),
                content: json!(["x", false]),
                content_kind: None,
                is_error: Some(false),
                cache_control: None,
            }]),
            tool_call_id: None,
            tool_calls: None,
            meta: None,
        };
        assert_eq!(
            serde_json::to_vec(&history_units(&result)[0]).unwrap(),
            serde_json::to_vec(&tool_output_value("a", json!(["x", false]), Some(false))).unwrap()
        );
        assert_borrowed_history_matches_owned(&[item, result]);
    }

    #[test]
    fn counted_history_matches_owned_bytes_for_empty_and_large_snapshots() {
        assert_borrowed_history_matches_owned(&[]);
        for length in [0, 255, 256, 65_536] {
            let item = AiItem::output_text("\"\\\n中文🙂".repeat(length));
            assert_borrowed_history_matches_owned(std::slice::from_ref(&item));
            let mut changed = item.clone();
            changed.content = MessageContent::Text("rewritten".to_owned().into());
            assert_borrowed_history_matches_owned(std::slice::from_ref(&changed));
            if length != 0 {
                assert_ne!(
                    history_context_hash_with_count(std::slice::from_ref(&item)).0,
                    history_context_hash_with_count(std::slice::from_ref(&changed)).0,
                );
            }
        }
    }

    #[test]
    fn borrowed_text_history_matches_owned_bytes_for_roles_and_metadata() {
        for role in [
            Role::System,
            Role::Developer,
            Role::User,
            Role::Assistant,
            Role::Tool,
        ] {
            for text in [
                "",
                " \t\r\n ",
                "中文🙂 quote:\" slash:\\ controls:\0\u{8}\u{c}",
            ] {
                for meta in [
                    None,
                    Some(serde_json::json!({"metadata": {"ignored": true}})),
                    Some(serde_json::json!({"__stravia_artifact_references": [{"id": "a"}]})),
                    Some(
                        serde_json::json!({"__open_responses_item_fields": {"metadata": {"ignored": true}}}),
                    ),
                    Some(
                        serde_json::json!({"__open_responses_item_fields": {"z": "native", "a": [1, null]}}),
                    ),
                    Some(serde_json::json!({"__open_responses_item_fields": "opaque"})),
                ] {
                    let plain = AiItem {
                        role,
                        content: MessageContent::Text(text.to_owned().into()),
                        tool_calls: None,
                        tool_call_id: None,
                        meta: meta.map(|value| Box::new(value.into())),
                    };
                    let mut calls = plain.clone();
                    calls.tool_calls = Some(vec![
                        ToolCall {
                            id: "call_z".into(),
                            name: "z".into(),
                            arguments: "{\"z\":1,\"a\":2}".into(),
                            format: Default::default(),
                        },
                        ToolCall {
                            id: "call_a".into(),
                            name: "a".into(),
                            arguments: "invalid\n🙂".into(),
                            format: Default::default(),
                        },
                    ]);
                    calls.tool_call_id = Some("output".into());
                    let mut blocks = plain.clone();
                    blocks.content = MessageContent::Blocks(vec![
                        ContentBlock::Text {
                            text: "".to_owned().into(),
                            cache_control: None,
                        },
                        ContentBlock::Text {
                            text: text.to_owned().into(),
                            cache_control: None,
                        },
                    ]);
                    assert_borrowed_history_matches_owned(&[plain.clone(), calls, blocks.clone()]);
                    assert_eq!(
                        history_items_equal(
                            std::slice::from_ref(&plain),
                            std::slice::from_ref(&blocks)
                        ),
                        history_item_values(&plain) == history_item_values(&blocks),
                    );
                    let mut changed = plain.clone();
                    changed.content = MessageContent::Text(format!("{text}!").into());
                    assert!(!history_items_equal(
                        std::slice::from_ref(&plain),
                        std::slice::from_ref(&changed)
                    ));
                    assert!(history_items_equal(
                        std::slice::from_ref(&plain),
                        std::slice::from_ref(&plain)
                    ));
                }
            }
        }
    }

    #[test]
    fn history_equality_normalizes_missing_and_null_artifact_references() {
        for role in [Role::System, Role::Developer, Role::User, Role::Tool] {
            let absent = AiItem {
                role,
                content: MessageContent::Text("text🙂\n\"".to_owned().into()),
                tool_calls: None,
                tool_call_id: None,
                meta: None,
            };
            let mut null = absent.clone();
            null.meta = Some(Box::new(
                serde_json::json!({"__stravia_artifact_references": null}).into(),
            ));
            let mut blocks = null.clone();
            blocks.content = MessageContent::Blocks(vec![ContentBlock::Text {
                text: "text🙂\n\"".to_owned().into(),
                cache_control: None,
            }]);
            assert_eq!(item_hash(&absent), item_hash(&null));
            assert!(history_items_equal(
                std::slice::from_ref(&absent),
                std::slice::from_ref(&null),
            ));
            assert!(history_items_equal(
                std::slice::from_ref(&absent),
                std::slice::from_ref(&blocks),
            ));
            let mut referenced = null.clone();
            referenced.meta = Some(Box::new(
                serde_json::json!({"__stravia_artifact_references": ["artifact"]}).into(),
            ));
            assert!(!history_items_equal(&[absent], &[referenced]));
        }
    }

    #[test]
    fn thinking_blocks_and_projected_units_agree_only_for_assistants() {
        for block in [
            ContentBlock::Thinking {
                thinking: String::new(),
                signature: None,
            },
            ContentBlock::Reasoning {
                summary: vec![],
                content: vec![],
                encrypted_content: None,
            },
            ContentBlock::RedactedThinking {
                data: String::new(),
            },
        ] {
            assert!(is_thinking_block(&block));
            let mut item = AiItem {
                content: MessageContent::Blocks(vec![block]),
                ..AiItem::output_text("")
            };
            assert!(is_assistant_thinking_unit(&history_item_values(&item)[0]));
            item.role = crate::protocol::ir::Role::User;
            assert!(!is_assistant_thinking_unit(&history_item_values(&item)[0]));
        }
        assert!(!is_assistant_thinking_unit(
            &history_item_values(&AiItem::output_text(""))[0]
        ));
    }

    #[test]
    fn borrowed_history_retains_complex_fallback_and_unit_order() {
        let mut assistant = item(ContentBlock::Thinking {
            thinking: "thought🙂".to_owned(),
            signature: Some("signed".into()),
        });
        assistant.role = Role::Assistant;
        assistant.content = MessageContent::Blocks(vec![
            ContentBlock::Text {
                text: "before ".to_owned().into(),
                cache_control: None,
            },
            ContentBlock::Thinking {
                thinking: "thought🙂".to_owned(),
                signature: Some("signed".into()),
            },
            ContentBlock::Text {
                text: " after".to_owned().into(),
                cache_control: None,
            },
        ]);
        let media = item(ContentBlock::Image {
            source: MediaSource::Base64 {
                media_type: "image/png".into(),
                data: "payload".into(),
            },
            detail: Some("high".into()),
            cache_control: None,
        });
        let native = item(ContentBlock::Compaction {
            encrypted_content: "opaque-state".into(),
        });
        let tool =
            AiItem::function_call_output("call", serde_json::json!({"nested": ["🙂", null]}));
        assert_borrowed_history_matches_owned(&[assistant, media, native, tool]);
    }

    #[test]
    fn internal_digest_and_external_checksum_are_separate() {
        assert_eq!(
            hash_hex(&hash_bytes(b"abc")),
            "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad"
        );
        assert_eq!(
            hash_hex(&blake3_slices(&[b"a", b"", b"bc"])),
            "6437b3ac38465133ffb63b75273a8db548c558465d79db03fd359c6cd5bd9d85"
        );
        assert_eq!(blake3_slices(&[]), blake3_digest(b""));
    }

    #[test]
    fn persisted_history_hash_preserves_json_byte_contract() {
        let previous = history_context_hash(&[]);
        for (value, expected) in [
            (
                serde_json::Value::Null,
                "1821367f948dde33200e5bf95aabd503a9d6e8baad4e9a85be9b917d63ae6bc4",
            ),
            (
                serde_json::Value::String("\n🙂".repeat(16_384)),
                "451c83632371cc95fcb1fd7dc93073bea16d2eebb30ffb67a3514d6be5e08f1e",
            ),
            (
                serde_json::Value::String(
                    "quote:\" slash:\\ controls:\u{8}\u{c}\r\t\0 中文".into(),
                ),
                "e84bda3a74b3589a7fab5118732dbc61e2b68afad41d3df4185f9b043f556493",
            ),
        ] {
            assert_eq!(
                hash_hex(&append_history_value_hash(previous, value)),
                expected
            );
        }
    }

    fn item(content: ContentBlock) -> AiItem {
        AiItem {
            role: Role::User,
            content: MessageContent::Blocks(vec![content]),
            tool_calls: None,
            tool_call_id: None,
            meta: None,
        }
    }

    #[test]
    fn nested_projection_preserves_native_fields_and_json_bytes() {
        let mut item = item(ContentBlock::Document {
            source: DocumentSource::Blocks {
                content: vec![ContentBlock::Image {
                    source: MediaSource::Base64 {
                        media_type: "image/png".into(),
                        data: "payload\n🙂".into(),
                    },
                    detail: Some("high".into()),
                    cache_control: None,
                }],
            },
            title: Some("title".into()),
            context: Some("context".into()),
            cache_control: None,
        });
        item.meta = Some(Box::new(
            serde_json::json!({
                "__open_responses_item_fields": {
                    "metadata": {"ignored": true},
                    "internal_chat_message_metadata_passthrough": {"ignored": true},
                    "extension": {"z": [null, "opaque"], "a": 1},
                },
                "__stravia_artifact_references": [{"id": "artifact"}],
            })
            .into(),
        ));
        let expected = serde_json::json!([{
            "items": [{
                "role": "user",
                "content": [{
                    "type": "document",
                    "source": {
                        "type": "blocks",
                        "content": [{
                            "type": "image",
                            "source": {
                                "type": "base64",
                                "media_type": "image/png",
                                "data": "payload\n🙂",
                            },
                            "detail": "high",
                        }],
                    },
                    "title": "title",
                    "context": "context",
                }],
                "tool_calls": null,
                "tool_call_id": null,
                "artifact_references": [{"id": "artifact"}],
            }],
            "native_item_fields": {"extension": {"z": [null, "opaque"], "a": 1}},
        }]);
        assert_eq!(item_value(&item), expected);
        assert_eq!(item_hash(&item), json_hash(&expected));
        assert_eq!(
            history_context_hash(std::slice::from_ref(&item)),
            append_history_value_hash(history_context_hash(&[]), expected[0].clone()),
        );
    }

    #[test]
    fn text_projection_preserves_empty_blocks_role_and_escaping() {
        for role in [Role::User, Role::Assistant] {
            for text in ["", "quote:\" slash:\\\n🙂"] {
                let plain = AiItem {
                    role,
                    content: MessageContent::Text(text.to_owned().into()),
                    tool_calls: None,
                    tool_call_id: None,
                    meta: None,
                };
                let mut blocks = plain.clone();
                blocks.content = MessageContent::Blocks(vec![
                    ContentBlock::Text {
                        text: "".to_owned().into(),
                        cache_control: None,
                    },
                    ContentBlock::Text {
                        text: text.to_owned().into(),
                        cache_control: None,
                    },
                ]);
                assert_eq!(item_value(&plain), item_value(&blocks));
                assert_eq!(item_hash(&plain), item_hash(&blocks));
                assert_eq!(
                    history_context_hash(std::slice::from_ref(&plain)),
                    history_context_hash(std::slice::from_ref(&blocks)),
                );
                if text.is_empty() {
                    blocks.content = MessageContent::Blocks(Vec::new());
                    assert_eq!(item_value(&plain), item_value(&blocks));
                }
            }
        }
    }

    #[test]
    fn tool_projection_preserves_single_multiple_and_invalid_arguments() {
        let output = serde_json::json!({"z": ["nested", null], "a": {"escaped": "\n🙂"}});
        let single = AiItem::function_call_output("call_1", output.clone());
        assert_eq!(
            history_item_values(&single),
            vec![serde_json::json!({
                "role": "tool", "tool_call_id": "call_1", "output": output, "is_error": null,
            })],
        );
        let mut unknown = single.clone();
        unknown.content = MessageContent::Blocks(vec![ContentBlock::Unknown {
            raw: output.clone(),
        }]);
        assert_eq!(history_item_values(&single), history_item_values(&unknown));
        let mut multiple = single.clone();
        multiple.content = MessageContent::Blocks(vec![
            ContentBlock::Unknown {
                raw: serde_json::json!({"a": 1}),
            },
            ContentBlock::Unknown {
                raw: serde_json::json!({"b": 2}),
            },
        ]);
        assert_eq!(
            history_item_values(&multiple),
            vec![serde_json::json!({
                "role": "tool", "tool_call_id": "call_1",
                "output": [{"a": 1}, {"b": 2}], "is_error": null,
            })],
        );
        let call = AiItem::function_call(ToolCall {
            id: "call_1".into(),
            name: "lookup".into(),
            arguments: "{not-json\n🙂".into(),
            format: Default::default(),
        });
        assert_eq!(
            history_item_values(&call),
            vec![serde_json::json!({
                "role": "assistant",
                "tool_call": {"id": "call_1", "name": "lookup", "arguments": "{not-json\n🙂"},
            })],
        );
    }

    #[test]
    fn media_identity_changes_item_hash() {
        let left = item(ContentBlock::Image {
            source: MediaSource::Url("https://example.test/a.png".into()),
            detail: None,
            cache_control: None,
        });
        let right = item(ContentBlock::Image {
            source: MediaSource::Url("https://example.test/b.png".into()),
            detail: None,
            cache_control: None,
        });
        assert_ne!(item_hash(&left), item_hash(&right));
    }

    #[test]
    fn url_media_variants_have_stable_history_hashes() {
        for block in [
            ContentBlock::Audio {
                source: MediaSource::Url("https://example.test/audio.mp3".into()),
            },
            ContentBlock::File {
                source: MediaSource::Url("https://example.test/document.txt".into()),
                media_type: Some("text/plain".into()),
            },
            ContentBlock::Video {
                source: MediaSource::Url("https://example.test/video.mp4".into()),
                media_type: Some("video/mp4".into()),
            },
        ] {
            let value = history_item_value(&item(block));
            assert!(value["content"][0]["source"]["url"].is_string());
        }
    }

    #[test]
    fn canonical_sampling_controls_change_history_but_not_cache_identity() {
        let baseline = AiRequest::new("model", Vec::new());
        let mutations: [fn(&mut crate::protocol::ir::RequestParameters); 6] = [
            |p| p.top_k = Some(8),
            |p| p.min_p = Some(0.1),
            |p| p.repetition_penalty = Some(1.2),
            |p| p.candidate_count = Some(2),
            |p| p.logit_bias = Some([("token".into(), 0.5)].into_iter().collect()),
            |p| p.logprobs = Some(3),
        ];
        for mutate in mutations {
            let mut changed = baseline.clone();
            mutate(&mut changed.parameters);
            assert_eq!(
                cache_controls_hash(&baseline),
                cache_controls_hash(&changed)
            );
            assert_ne!(
                history_request_controls_hash(&baseline),
                history_request_controls_hash(&changed)
            );
        }
    }

    #[test]
    fn cache_key_is_cache_policy_not_history_identity() {
        let request_with = |key: Option<&str>| {
            let mut request = AiRequest::new("model", Vec::new());
            request.parameters.cache.key = key.map(str::to_owned);
            request
        };
        let without_cache = request_with(None);
        let with_cache = request_with(Some("cache-bucket"));

        assert_eq!(
            history_request_controls_hash(&without_cache),
            history_request_controls_hash(&with_cache)
        );
        assert_ne!(
            cache_controls_hash(&without_cache),
            cache_controls_hash(&with_cache)
        );
    }

    #[test]
    fn unified_native_and_output_controls_change_canonical_identity() {
        use crate::protocol::ir::{
            AudioOutput, CodeExecutionTool, CompactionControl, Modality, NativeTool, ServiceTier,
            Truncation, Verbosity,
        };

        let baseline = AiRequest::new("model", Vec::new());
        let mutations: [fn(&mut crate::protocol::ir::RequestParameters); 9] = [
            |p| p.modalities = Some(vec![Modality::Audio]),
            |p| {
                p.audio = Some(AudioOutput {
                    voice: Some("voice".into()),
                    format: Some("pcm".into()),
                })
            },
            |p| p.verbosity = Some(Verbosity::High),
            |p| p.max_tool_calls = Some(2),
            |p| p.truncation = Some(Truncation::Auto),
            |p| p.service_tier = Some(ServiceTier::Priority),
            |p| p.generate = Some(false),
            |p| {
                p.native_tools = vec![NativeTool::CodeExecution(CodeExecutionTool {
                    container: Some("container".into()),
                })]
            },
            |p| {
                p.compaction = Some(CompactionControl {
                    threshold_tokens: Some(1_000),
                })
            },
        ];
        for mutate in mutations {
            let mut changed = baseline.clone();
            mutate(&mut changed.parameters);
            assert_ne!(
                cache_controls_hash(&baseline),
                cache_controls_hash(&changed)
            );
            assert_ne!(
                history_request_controls_hash(&baseline),
                history_request_controls_hash(&changed)
            );
        }
    }

    #[test]
    fn unified_reasoning_summary_and_schema_description_change_identity() {
        use crate::protocol::ir::{ReasoningConfig, ReasoningSummary, ResponseFormat};

        let mut baseline = AiRequest::new("model", Vec::new());
        baseline.reasoning = ReasoningConfig {
            summary: Some(ReasoningSummary::Auto),
            level: Some(crate::thinking::ThinkingLevel::High),
            target_control: None,
        };
        baseline.response_format = Some(ResponseFormat::JsonSchema {
            name: "answer".into(),
            description: Some("Original description".into()),
            schema: serde_json::json!({"type": "object"}),
            strict: Some(true),
        });
        let mut changed_summary = baseline.clone();
        changed_summary.reasoning.summary = Some(ReasoningSummary::None);
        let mut changed_description = baseline.clone();
        if let Some(ResponseFormat::JsonSchema { description, .. }) =
            &mut changed_description.response_format
        {
            *description = Some("Different description".into());
        }
        for changed in [&changed_summary, &changed_description] {
            assert_ne!(cache_controls_hash(&baseline), cache_controls_hash(changed));
            assert_ne!(
                history_request_controls_hash(&baseline),
                history_request_controls_hash(changed)
            );
        }
    }

    #[test]
    fn appended_context_hash_matches_the_complete_prefix() {
        let items = [
            item(ContentBlock::Text {
                text: std::sync::Arc::new("first".into()),
                cache_control: None,
            }),
            item(ContentBlock::Text {
                text: std::sync::Arc::new("second".into()),
                cache_control: None,
            }),
        ];

        assert_eq!(
            append_history_context_hash(&history_context_hash(&items[..1]), &items[1]),
            history_context_hash(&items),
        );
    }

    #[test]
    fn provider_context_projection_whitelists_only_model_semantics() {
        let response_items = vec![
            AiItem::reasoning(vec!["summary".into()], Vec::new(), Some("encrypted".into()))
                .with_graph_metadata(
                    Some("rs_provider".into()),
                    Some(AiItemStatus::Completed),
                    AiItemProvenance::Provider,
                    AiItemAudience::Client,
                ),
            AiItem::output_text("answer").with_graph_metadata(
                Some("msg_provider".into()),
                Some(AiItemStatus::Completed),
                AiItemProvenance::Provider,
                AiItemAudience::Client,
            ),
            AiItem::function_call(ToolCall {
                id: "call_1".into(),
                name: "lookup".into(),
                arguments: "{\"value\":1}".into(),
                format: Default::default(),
            })
            .with_graph_metadata(
                Some("fc_provider".into()),
                Some(AiItemStatus::Completed),
                AiItemProvenance::Provider,
                AiItemAudience::Client,
            ),
            AiItem::function_call_output("call_1", serde_json::Value::String("result".into()))
                .with_graph_metadata(
                    Some("fco_provider".into()),
                    Some(AiItemStatus::Completed),
                    AiItemProvenance::Client,
                    AiItemAudience::Provider,
                ),
        ];
        let replay_items = vec![
            AiItem::reasoning(vec!["summary".into()], Vec::new(), Some("encrypted".into())),
            AiItem::output_text("answer"),
            AiItem::function_call(ToolCall {
                id: "call_1".into(),
                name: "lookup".into(),
                arguments: "{\"value\":1}".into(),
                format: Default::default(),
            }),
            AiItem::function_call_output("call_1", serde_json::Value::String("result".into())),
        ];

        assert!(history_items_equal(&response_items, &replay_items));

        for changed in [
            vec![
                AiItem::reasoning(vec!["summary".into()], Vec::new(), Some("different".into())),
                replay_items[1].clone(),
                replay_items[2].clone(),
                replay_items[3].clone(),
            ],
            vec![
                replay_items[0].clone(),
                AiItem::output_text("different"),
                replay_items[2].clone(),
                replay_items[3].clone(),
            ],
            vec![
                replay_items[0].clone(),
                replay_items[1].clone(),
                AiItem::function_call(ToolCall {
                    id: "call_2".into(),
                    name: "lookup".into(),
                    arguments: "{\"value\":1}".into(),
                    format: Default::default(),
                }),
                replay_items[3].clone(),
            ],
            vec![
                replay_items[0].clone(),
                replay_items[1].clone(),
                AiItem::function_call(ToolCall {
                    id: "call_1".into(),
                    name: "lookup".into(),
                    arguments: "{\"value\":2}".into(),
                    format: Default::default(),
                }),
                replay_items[3].clone(),
            ],
            vec![
                replay_items[0].clone(),
                replay_items[1].clone(),
                replay_items[2].clone(),
                AiItem::function_call_output("call_2", serde_json::Value::String("result".into())),
            ],
            vec![
                replay_items[0].clone(),
                replay_items[1].clone(),
                replay_items[2].clone(),
                AiItem::function_call_output(
                    "call_1",
                    serde_json::Value::String("different".into()),
                ),
            ],
        ] {
            assert!(!history_items_equal(&response_items, &changed));
        }

        assert!(!history_items_equal(
            &[item(ContentBlock::Text {
                text: "question".to_owned().into(),
                cache_control: None,
            })],
            &[item(ContentBlock::Text {
                text: "different".to_owned().into(),
                cache_control: None,
            })]
        ));
        assert!(history_items_equal(
            &[item(ContentBlock::Text {
                text: "question".to_owned().into(),
                cache_control: Some(crate::protocol::ir::CacheControl::ephemeral()),
            })],
            &[item(ContentBlock::Text {
                text: "question".to_owned().into(),
                cache_control: None,
            })]
        ));
    }

    #[test]
    fn anthropic_and_responses_outputs_share_history_and_cache_identity() {
        let anthropic_output =
            |reasoning: &str, signature: &str, text: &str, call_id: &str, input| {
                vec![AiItem {
                    role: Role::Assistant,
                    content: MessageContent::Blocks(vec![
                        ContentBlock::Thinking {
                            thinking: reasoning.into(),
                            signature: Some(signature.into()),
                        },
                        ContentBlock::Text {
                            text: text.to_owned().into(),
                            cache_control: None,
                        },
                        ContentBlock::ToolUse {
                            id: call_id.into(),
                            name: "lookup".into(),
                            input,
                            cache_control: None,
                        },
                    ]),
                    tool_calls: Some(vec![ToolCall {
                        id: call_id.into(),
                        name: "lookup".into(),
                        arguments: "{\"value\":1}".into(),
                        format: Default::default(),
                    }]),
                    tool_call_id: None,
                    meta: None,
                }]
            };
        let responses = vec![
            AiItem::thinking("summaryreasoning", Some("opaque".into())),
            AiItem::output_text("answer"),
            AiItem::function_call(ToolCall {
                id: "call_1".into(),
                name: "lookup".into(),
                arguments: "{\"value\":1}".into(),
                format: Default::default(),
            }),
        ];
        let anthropic = anthropic_output(
            "summaryreasoning",
            "opaque",
            "answer",
            "call_1",
            serde_json::json!({"value": 1}),
        );

        assert!(history_items_equal(&responses, &anthropic));
        assert_eq!(item_hashes(&responses), item_hashes(&anthropic));

        for changed in [
            anthropic_output(
                "different",
                "opaque",
                "answer",
                "call_1",
                serde_json::json!({"value": 1}),
            ),
            anthropic_output(
                "summaryreasoning",
                "different",
                "answer",
                "call_1",
                serde_json::json!({"value": 1}),
            ),
            anthropic_output(
                "summaryreasoning",
                "opaque",
                "different",
                "call_1",
                serde_json::json!({"value": 1}),
            ),
            anthropic_output(
                "summaryreasoning",
                "opaque",
                "answer",
                "call_2",
                serde_json::json!({"value": 1}),
            ),
            anthropic_output(
                "summaryreasoning",
                "opaque",
                "answer",
                "call_1",
                serde_json::json!({"value": 2}),
            ),
        ] {
            assert!(!history_items_equal(&responses, &changed));
            assert_ne!(item_hashes(&responses), item_hashes(&changed));
        }

        let responses_output = vec![AiItem::function_call_output(
            "call_1",
            serde_json::json!("result"),
        )];
        let anthropic_output = vec![AiItem {
            role: Role::User,
            content: MessageContent::Blocks(vec![ContentBlock::ToolResult {
                tool_use_id: "call_1".into(),
                content: serde_json::json!("result"),
                content_kind: Some(crate::protocol::ir::ToolResultContentKind::ContentBlocks),
                is_error: None,
                cache_control: None,
            }]),
            tool_calls: None,
            tool_call_id: Some("call_1".into()),
            meta: None,
        }];
        assert!(history_items_equal(&responses_output, &anthropic_output));
        assert_eq!(
            item_hashes(&responses_output),
            item_hashes(&anthropic_output)
        );

        for changed in [
            AiItem::function_call_output("call_2", serde_json::json!("result")),
            AiItem::function_call_output("call_1", serde_json::json!("different")),
        ] {
            assert!(!history_items_equal(
                &anthropic_output,
                std::slice::from_ref(&changed)
            ));
        }
    }

    #[test]
    fn ignored_legacy_controls_do_not_change_canonical_history_identity() {
        let baseline = AiRequest::new("model", Vec::new());
        let mut legacy = serde_json::to_value(&baseline).unwrap();
        legacy["parameters"]["extensions"] = serde_json::json!({"openai-chat": {"unknown": true}});
        legacy["meta"]["vendor"] = serde_json::json!({
            "ingress": {"unknown": {"nested": true}},
            "egress": {},
            "passthrough_safe": {}
        });
        let ignored: AiRequest = serde_json::from_value(legacy).unwrap();
        assert_eq!(
            history_request_controls_hash(&baseline),
            history_request_controls_hash(&ignored),
        );
    }

    #[test]
    fn assistant_text_streaming_hash_and_item_equal_match_serialized_json() {
        for byte in 0u8..=255 {
            let expected = byte < 0x20 || byte == b'"' || byte == b'\\';
            assert_eq!(
                needs_json_escape(&[byte]),
                expected,
                "single byte {byte:#x}"
            );
            let mut block = [b'a'; 16];
            block[7] = byte;
            assert_eq!(
                needs_json_escape(&block),
                expected,
                "offset 7 byte {byte:#x}"
            );
            block[7] = b'a';
            block[8] = byte;
            assert_eq!(
                needs_json_escape(&block),
                expected,
                "offset 8 byte {byte:#x}"
            );
        }

        let seed = blake3_digest(b"stravia-generation-chain-history-v1");
        for sample in [
            "",
            "plain ascii 0123456789 !#$%&'()*+,-./:;<=>?@[]^_`{|}~",
            "中文与 emoji 🚀 与多字节 UTF-8 混合文本",
            "line1\nline2\t\"quoted\"\\backslash\x00\x1f",
            &"e".repeat(4099),
        ] {
            let mut item = AiItem::output_text(sample);
            let mut decorated = item.clone();
            decorated.set_graph_metadata(
                Some("msg_1".into()),
                Some(AiItemStatus::Completed),
                AiItemProvenance::Provider,
                AiItemAudience::Client,
            );
            assert!(item_equal(&item, &decorated));
            assert_eq!(item_hash(&item), item_hash(&decorated));
            let units = history_units(&item);
            assert_eq!(units.len(), 1);
            assert_eq!(history_unit_hash(&units[0]), json_hash(&units[0]));
            assert_eq!(
                append_history_unit_hash(seed, &units[0]),
                append_history_serialized_hash(seed, &units[0]),
            );
            item.content = MessageContent::Text(format!("{sample}!").into());
            assert!(!item_equal(&item, &decorated));
        }
    }
}
