use aws_lc_rs::digest::{Context as Sha256Context, SHA256};
use serde_json::Value;
use std::collections::{BTreeSet, HashMap, HashSet};
use stravia_runtime_contract::protocol::ir::canonical;
use stravia_runtime_contract::protocol::ir::{AiItem, ContentBlock, MessageContent};

pub(crate) const MAX_CANDIDATES: usize = 128;
const MAX_UNITS: usize = 512;
const MAX_WINDOW_BYTES: usize = 512 * 1024;
const MAX_INDEX_BYTES: usize = 16 * 1024 * 1024;
const MAX_COMPARISONS: usize = 65_536;
const MAX_VERIFIED_BYTES: usize = 8 * 1024 * 1024;
const MIN_MATCH_BYTES: usize = 256;
const MIN_ANSWER_BYTES: usize = 64;

#[derive(Clone)]
pub(crate) struct LastAssistantMarkers {
    pub(crate) references: Vec<String>,
    pub(crate) visible_text_hash: [u8; 32],
    pub(crate) visible_text_bytes: usize,
    pub(crate) input_start: usize,
    pub(crate) matched_units: usize,
    pub(crate) has_user_after: bool,
    pub(crate) has_suffix_after: bool,
}

#[derive(Clone)]
pub(crate) struct Window {
    units: Vec<Unit>,
    bytes: usize,
    complete: bool,
    /// Canonical received-item identity, including the system/developer prefix
    /// and private controls deliberately projected away by tail diagnostics.
    /// Delivery/graph metadata is not client-input content: reconstructed
    /// ancestors retain server-output provenance, not client-replay provenance.
    /// Absent whenever a complete input cannot fit the capture limits.
    received_items: Option<Vec<ReceivedItem>>,
    /// Deduplicated `<!--sh:REF-->` references delivered by this run's output.
    delivered_markers: Vec<String>,
    /// Digest and UTF-8 length of marker-stripped, right-trimmed visible
    /// assistant text delivered by this run's output.
    delivered_visible_text: Option<([u8; 32], usize)>,
    /// Markers and visible-text digest extracted from the last contiguous
    /// `Role::Assistant` turn in this window.
    last_assistant_markers: Option<LastAssistantMarkers>,
}

/// 一条客户端输入项的身份证据。`hash` 覆盖整项规范内容；`input` 只在该项是用户输入
/// （User 角色且不是工具结果载体，含 native compaction 触发）时存在，且忽略图片。
#[derive(Clone, Copy, PartialEq, Eq)]
struct ReceivedItem {
    hash: [u8; 32],
    user_only: bool,
    input: Option<[u8; 32]>,
}

fn user_inputs(items: &[ReceivedItem]) -> impl Iterator<Item = [u8; 32]> + '_ {
    items.iter().filter_map(|item| item.input)
}

/// 缓存到 `TailIndex.received_inputs` 的紧凑输入证明：只保留逐项身份摘要与末尾工具结果标记，
/// 不常驻整份 512 KiB `units` 内容。
#[derive(Clone)]
pub(crate) struct ReceivedProof {
    items: Vec<ReceivedItem>,
    has_tool_result_in_tail: bool,
}

impl ReceivedProof {
    fn from_window(window: &Window) -> Option<Self> {
        let mut items = window.received_items.clone()?;
        if items.is_empty() {
            return None;
        }
        items.shrink_to_fit();
        Some(Self {
            items,
            has_tool_result_in_tail: window.has_tool_result_in_tail(),
        })
    }

    fn retained_bytes(&self) -> usize {
        std::mem::size_of::<Self>() + self.items.capacity() * std::mem::size_of::<ReceivedItem>()
    }

    pub(crate) fn is_received_prefix_with_only_new_users(&self, input: &Window) -> bool {
        let Some(new) = input.received_items.as_deref() else {
            return false;
        };
        received_prefix_with_only_new_users(&self.items, new)
    }

    pub(crate) fn is_received_input_with_edited_user_tail(&self, input: &Window) -> bool {
        let Some(new) = input.received_items.as_deref() else {
            return false;
        };
        self.has_tool_result_in_tail && received_input_with_edited_user_tail(&self.items, new)
    }

    pub(crate) fn is_received_prefix_with_tool_continuation(&self, input: &Window) -> bool {
        let Some(new) = input.received_items.as_deref() else {
            return false;
        };
        received_prefix_with_tool_continuation(&self.items, new, input)
    }
}

fn received_prefix_with_only_new_users(old: &[ReceivedItem], new: &[ReceivedItem]) -> bool {
    !old.is_empty()
        && old.len() < new.len()
        && new.starts_with(old)
        && new[old.len()..].iter().all(|item| item.user_only)
}

fn received_input_with_edited_user_tail(old: &[ReceivedItem], new: &[ReceivedItem]) -> bool {
    let Some(boundary) = old.iter().rposition(|item| !item.user_only).map(|i| i + 1) else {
        return false;
    };
    boundary < old.len()
        && boundary < new.len()
        && new.starts_with(&old[..boundary])
        && new[boundary..].iter().all(|item| item.user_only)
        && old[boundary..] != new[boundary..]
}

fn received_prefix_with_tool_continuation(
    old: &[ReceivedItem],
    new: &[ReceivedItem],
    input: &Window,
) -> bool {
    !old.is_empty()
        && user_inputs(old).eq(user_inputs(new))
        && input.current_tail_tool_ids().is_some()
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum UnitRole {
    User,
    Assistant,
    Tool,
    SystemOrDeveloper,
    Other,
}

#[derive(Clone)]
struct Unit {
    hash: [u8; 32],
    bytes: usize,
    role: UnitRole,
    /// True when projected from a model reasoning/thinking block (never
    /// compaction, text, or tool calls). Lets diagnostic tail matching skip
    /// client-omitted `reasoning_content` on the source side without tolerating
    /// modified or unverified thinking when present on input.
    omittable_thinking: bool,
    is_private_digest: bool,
    has_tool_call: bool,
    is_min_answer_text: bool,
    is_long_assistant_text: bool,
    tool_call_id: Option<Box<str>>,
    tool_result_id: Option<Box<str>>,
    /// 仅保存纯文本 User 单元原文，用于无 Marker 长回复场景的换行前缀上下文剥离匹配；
    /// 存入 `TailIndex` 前会裁剪，仅保留末尾连续 assistant 前紧邻的唯一一条含 `\n` 的记录。
    plain_user_text: Option<Box<str>>,
}

impl Unit {
    fn from_value(value: &Value, hash: [u8; 32], bytes: usize, omittable_thinking: bool) -> Self {
        let is_private_digest = value.get(PRIVATE_DIGEST).is_some();
        let role = match value.get("role").and_then(Value::as_str) {
            Some("user") => UnitRole::User,
            Some("assistant") => UnitRole::Assistant,
            Some("tool") => UnitRole::Tool,
            Some("system" | "developer") => UnitRole::SystemOrDeveloper,
            _ => UnitRole::Other,
        };
        let tool_call = value.get("tool_call");
        let has_tool_call = tool_call.is_some();
        let tool_call_id = tool_call
            .and_then(|call| call.get("id"))
            .and_then(Value::as_str)
            .map(Box::from);
        let tool_result_id = (role == UnitRole::Tool)
            .then(|| value.get("tool_call_id").and_then(Value::as_str))
            .flatten()
            .map(Box::from);
        let assistant_text = (role == UnitRole::Assistant
            && value.pointer("/content/type").and_then(Value::as_str) == Some("text"))
        .then(|| value.pointer("/content/text").and_then(Value::as_str))
        .flatten();
        let is_min_answer_text = assistant_text.is_some_and(|text| text.len() >= MIN_ANSWER_BYTES);
        let is_long_assistant_text = assistant_text.is_some_and(|text| {
            crate::history_marker::strip_markers_text(text)
                .trim_end()
                .len()
                >= MIN_MATCH_BYTES
        });
        let plain_user_text = plain_user_text(value).map(Box::from);
        Self {
            hash,
            bytes,
            role,
            omittable_thinking,
            is_private_digest,
            has_tool_call,
            is_min_answer_text,
            is_long_assistant_text,
            tool_call_id,
            tool_result_id,
            plain_user_text,
        }
    }

    fn heap_bytes(&self) -> usize {
        self.tool_call_id.as_ref().map_or(0, |s| s.len())
            + self.tool_result_id.as_ref().map_or(0, |s| s.len())
            + self.plain_user_text.as_ref().map_or(0, |s| s.len())
    }

    fn non_empty_tool_call_id(&self) -> Option<&str> {
        self.tool_call_id.as_deref().filter(|id| !id.is_empty())
    }

    fn non_empty_tool_result_id(&self) -> Option<&str> {
        self.tool_result_id.as_deref().filter(|id| !id.is_empty())
    }
}

/// Hash the exact JSON bytes without retaining a second serialized copy.
/// `None` means the caller's existing capture budget was exceeded.
pub(crate) fn hash_json(
    value: &Value,
    max_bytes: usize,
) -> serde_json::Result<Option<([u8; 32], usize)>> {
    struct HashWriter {
        digest: Sha256Context,
        bytes: usize,
        remaining: usize,
        overflow: bool,
    }
    impl std::io::Write for HashWriter {
        fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
            if bytes.len() > self.remaining {
                self.overflow = true;
                return Err(std::io::ErrorKind::FileTooLarge.into());
            }
            self.digest.update(bytes);
            self.bytes += bytes.len();
            self.remaining -= bytes.len();
            Ok(bytes.len())
        }

        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }
    let mut writer = HashWriter {
        digest: Sha256Context::new(&SHA256),
        bytes: 0,
        remaining: max_bytes,
        overflow: false,
    };
    let result = serde_json::to_writer(&mut writer, value);
    if writer.overflow {
        return Ok(None);
    }
    result?;
    let digest: [u8; 32] = writer
        .digest
        .finish()
        .as_ref()
        .try_into()
        .expect("SHA-256 digest is 32 bytes");
    Ok(Some((digest, writer.bytes)))
}

/// 用户输入身份忽略图片：客户端超出自身图片数量预算时，会在回放历史前删掉较早的图片、
/// 只留下文字；这不是新的用户输入。含图片时返回删图后的副本，否则返回 `None` 表示原值即可。
/// 删图后的形状与客户端实际发送的一致：只剩文本块时规范投影会把它们合并成一个文本块。
fn without_images(units: &Value) -> Option<Value> {
    let Value::Array(items) = units else {
        return None;
    };
    let has_image = |unit: &Value| matches!(unit.get("content"), Some(Value::Array(blocks)) if blocks.iter().any(is_image_block));
    if !items.iter().any(has_image) {
        return None;
    }
    let mut stripped = units.clone();
    for unit in stripped.as_array_mut()? {
        if let Some(Value::Array(blocks)) = unit.get_mut("content") {
            strip_content_images(blocks);
        }
    }
    stripped.sort_all_objects();
    Some(stripped)
}

fn is_image_block(value: &Value) -> bool {
    matches!(
        value.get("type").and_then(Value::as_str),
        Some("image" | "input_image" | "output_image" | "image_url")
    )
}

fn strip_content_images(blocks: &mut Vec<Value>) {
    blocks.retain(|block| !is_image_block(block));
    let texts: Option<Vec<&str>> = blocks
        .iter()
        .map(|block| match block.get("type").and_then(Value::as_str) {
            Some("text") => block.get("text").and_then(Value::as_str),
            _ => None,
        })
        .collect();
    if let Some(texts) = texts
        && !texts.is_empty()
    {
        let text = texts.concat();
        *blocks = vec![serde_json::json!({ "type": "text", "text": text })];
    }
}

fn unadorned_text_exceeds_budget(item: &AiItem, budget: usize) -> bool {
    // 交付/图谱元数据（如 __stravia_graph）不进入规范投影，也不触发 private_control；
    // 只有可能影响规范投影或包含私有控制字段的元数据才需要回退到完整投影。
    let has_canonical_meta = item.meta.as_ref().is_some_and(|meta| {
        meta.get("__open_responses_item_fields").is_some()
            || meta.get("__open_responses_item").is_some()
            || meta.get("__stravia_artifact_references").is_some()
    });
    if has_canonical_meta || item.tool_calls.is_some() {
        return false;
    }
    match &item.content {
        MessageContent::Text(text) => text.len() > budget,
        MessageContent::Blocks(blocks) => {
            let mut bytes = 0usize;
            for block in blocks {
                let ContentBlock::Text { text, .. } = block else {
                    return false;
                };
                bytes = bytes.saturating_add(text.len());
            }
            bytes > budget
        }
    }
}

fn is_thinking_unit(value: &Value) -> bool {
    value.get("role").and_then(Value::as_str) == Some("assistant")
        && matches!(
            value.pointer("/content/type").and_then(Value::as_str),
            Some("reasoning" | "thinking" | "redacted_thinking")
        )
}

/// 仅用于尾部诊断匹配：忽略文本单元末尾空白，避免客户端 `.trim()` / `.trimEnd()`
/// 裁掉换行后破坏 `last_unit_hash`；不影响 `GenerationChain` 精确哈希与 `received_items`。
fn normalize_diagnostic_text_unit(value: &mut Value) {
    match value.get("role").and_then(Value::as_str) {
        Some("assistant") => {
            if value.pointer("/content/type").and_then(Value::as_str) == Some("text")
                && let Some(text) = value
                    .get("content")
                    .and_then(|content| content.get("text"))
                    .and_then(Value::as_str)
            {
                let trimmed = text.trim_end();
                if trimmed.len() != text.len() {
                    let trimmed = trimmed.to_owned();
                    value["content"]["text"] = Value::String(trimmed);
                }
            }
        }
        Some("user") => {
            if let Some(blocks) = value.get_mut("content").and_then(Value::as_array_mut)
                && let Some(last) = blocks.last_mut()
                && last.get("type").and_then(Value::as_str) == Some("text")
                && let Some(text) = last.get("text").and_then(Value::as_str)
            {
                let trimmed = text.trim_end();
                if trimmed.len() != text.len() {
                    let trimmed = trimmed.to_owned();
                    last["text"] = Value::String(trimmed);
                }
            }
        }
        _ => {}
    }
}

fn dedup_preserve_order(items: Vec<String>) -> Vec<String> {
    let mut seen = HashSet::new();
    let mut out = Vec::new();
    for item in items {
        if seen.insert(item.clone()) {
            out.push(item);
        }
    }
    out
}

fn assistant_visible_text_digest<T: std::borrow::Borrow<AiItem>>(
    items: &[T],
) -> Option<([u8; 32], usize)> {
    let mut joined = String::new();
    for item in items {
        let item: &AiItem = item.borrow();
        if item.role != stravia_runtime_contract::protocol::ir::Role::Assistant {
            continue;
        }
        match &item.content {
            MessageContent::Text(text) => {
                if joined.len().saturating_add(text.len()) > MAX_WINDOW_BYTES {
                    return None;
                }
                joined.push_str(text);
            }
            MessageContent::Blocks(blocks) => {
                for block in blocks {
                    if let ContentBlock::Text { text, .. } = block {
                        if joined.len().saturating_add(text.len()) > MAX_WINDOW_BYTES {
                            return None;
                        }
                        joined.push_str(text);
                    }
                }
            }
        }
    }
    let stripped = crate::history_marker::strip_markers_text(&joined);
    let trimmed = stripped.trim_end();
    let mut digest = Sha256Context::new(&SHA256);
    digest.update(b"stravia.delivered-marker-text.v1");
    digest.update(trimmed.as_bytes());
    let final_digest: [u8; 32] = digest
        .finish()
        .as_ref()
        .try_into()
        .expect("SHA-256 digest is 32 bytes");
    Some((final_digest, trimmed.len()))
}

fn capture_last_assistant_markers<T: std::borrow::Borrow<AiItem>>(
    items: &[T],
    units: &[Unit],
) -> Option<LastAssistantMarkers> {
    let last_item_end = items.iter().rposition(|item| {
        item.borrow().role == stravia_runtime_contract::protocol::ir::Role::Assistant
    })?;
    let mut last_item_start = last_item_end;
    while last_item_start > 0
        && items[last_item_start - 1].borrow().role
            == stravia_runtime_contract::protocol::ir::Role::Assistant
    {
        last_item_start -= 1;
    }
    let assistant_slice = &items[last_item_start..=last_item_end];
    let references = dedup_preserve_order(crate::history_marker::history_marker_references_iter(
        assistant_slice.iter().map(std::borrow::Borrow::borrow),
    ));
    if references.is_empty() {
        return None;
    }
    let (visible_text_hash, visible_text_bytes) = assistant_visible_text_digest(assistant_slice)?;
    let tail_start = units
        .iter()
        .rposition(|unit| unit.role == UnitRole::Assistant)
        .map_or(units.len(), |index| index + 1);
    let mut unit_start = tail_start;
    while unit_start > 0 && units[unit_start - 1].role == UnitRole::Assistant {
        unit_start -= 1;
    }
    let has_user_after = units
        .get(tail_start..)
        .into_iter()
        .flatten()
        .any(|unit| unit.role == UnitRole::User);
    let has_suffix_after = tail_start < units.len();
    Some(LastAssistantMarkers {
        references,
        visible_text_hash,
        visible_text_bytes,
        input_start: unit_start,
        matched_units: tail_start.saturating_sub(unit_start),
        has_user_after,
        has_suffix_after,
    })
}

impl Window {
    /// Existing bounded capture length, not an allocation/heap measurement.
    pub(crate) fn logical_bytes(&self) -> usize {
        self.bytes
    }

    pub(crate) fn capture<T: std::borrow::Borrow<AiItem>>(items: &[T]) -> Option<Self> {
        let start = items
            .iter()
            .position(|item| {
                let item: &AiItem = item.borrow();
                !matches!(
                    item.role,
                    stravia_runtime_contract::protocol::ir::Role::System
                        | stravia_runtime_contract::protocol::ir::Role::Developer
                )
            })
            .unwrap_or(items.len());
        // Keep the newest suffix that fits. Clients that replay a rewritten full
        // history after local compaction exceed 512 KiB; dropping the whole
        // window leaves no last_unit_hash, so the follow-up cannot find a source.
        // A single unit over the budget still fails closed.
        let mut units = Vec::new();
        let mut bytes = 0;
        for item in items[start..].iter().rev() {
            let item: &AiItem = item.borrow();
            // An unadorned text item projects to one unit whose encoded size
            // cannot be smaller than its text. Decide the existing suffix
            // limit before copying it; private controls still use projection.
            if unadorned_text_exceeds_budget(item, MAX_WINDOW_BYTES - bytes) {
                return Self::overflow_window(items, units, bytes);
            }
            let Value::Array(values) = canonical::item_value(item) else {
                return None;
            };
            for mut value in values.into_iter().rev() {
                if units.len() == MAX_UNITS {
                    return Self::overflow_window(items, units, bytes);
                }
                let omittable_thinking = is_thinking_unit(&value);
                if private_control(&value) && !public_thinking_projection(&value) {
                    value = private_unit(&value);
                } else {
                    normalize_diagnostic_text_unit(&mut value);
                }
                let Some((hash, unit_bytes)) = hash_json(&value, MAX_WINDOW_BYTES - bytes).ok()?
                else {
                    return Self::overflow_window(items, units, bytes);
                };
                bytes += unit_bytes;
                units.push(Unit::from_value(
                    &value,
                    hash,
                    unit_bytes,
                    omittable_thinking,
                ));
            }
        }
        units.reverse();
        let last_assistant_markers = capture_last_assistant_markers(items, &units);
        Some(Self {
            units,
            bytes,
            complete: true,
            received_items: None,
            delivered_markers: Vec::new(),
            delivered_visible_text: None,
            last_assistant_markers,
        })
    }

    pub(crate) fn bytes(&self) -> usize {
        self.bytes
    }

    pub(crate) fn capture_delivered<I, O>(input: &[I], output: &[O]) -> Option<Self>
    where
        I: std::borrow::Borrow<AiItem>,
        O: std::borrow::Borrow<AiItem>,
    {
        let out = Self::capture(output)?;
        let mut window = if let Some(mut window) = Self::capture(input) {
            if window.append(out.clone()) {
                window
            } else {
                out
            }
        } else {
            out
        };
        window.delivered_markers =
            dedup_preserve_order(crate::history_marker::history_marker_references_iter(
                output.iter().map(std::borrow::Borrow::borrow),
            ));
        window.delivered_visible_text = assistant_visible_text_digest(output);
        Some(window)
    }

    fn overflow_window<T: std::borrow::Borrow<AiItem>>(
        items: &[T],
        mut units: Vec<Unit>,
        bytes: usize,
    ) -> Option<Self> {
        if units.is_empty() {
            return None;
        }
        units.reverse();
        let last_assistant_markers = capture_last_assistant_markers(items, &units);
        Some(Self {
            units,
            bytes,
            complete: false,
            received_items: None,
            delivered_markers: Vec::new(),
            delivered_visible_text: None,
            last_assistant_markers,
        })
    }

    pub(crate) fn capture_received_input<T: std::borrow::Borrow<AiItem>>(
        items: &[T],
    ) -> Option<Self> {
        let mut window = Self::capture(items)?;
        // Delivered outputs and ordinary retained tails never compute this.
        if window.complete {
            window.received_items = Self::capture_received_items(items);
        }
        Some(window)
    }
    fn capture_received_items<T: std::borrow::Borrow<AiItem>>(
        items: &[T],
    ) -> Option<Vec<ReceivedItem>> {
        if items.len() > MAX_UNITS {
            return None;
        }
        let mut received = Vec::with_capacity(items.len());
        let mut bytes = 0usize;
        for item in items {
            let item: &AiItem = item.borrow();
            if unadorned_text_exceeds_budget(item, MAX_WINDOW_BYTES - bytes) {
                return None;
            }
            let mut value = canonical::item_value(item);
            value.sort_all_objects();
            let (hash, unit_bytes) = hash_json(&value, MAX_WINDOW_BYTES - bytes).ok()??;
            bytes += unit_bytes;
            let user_only = item.role == stravia_runtime_contract::protocol::ir::Role::User
                && value.as_array().is_some_and(|units| {
                    units.iter().all(|unit| {
                        unit.get("role").and_then(Value::as_str) == Some("user")
                            && unit.get("native_compaction").is_none()
                    })
                });
            // A User-role tool-result block is canonical Tool content, not input.
            let continuation_only = value.as_array().is_some_and(|units| {
                !units.is_empty()
                    && units.iter().all(|unit| {
                        matches!(
                            unit.get("role").and_then(Value::as_str),
                            Some("assistant" | "tool")
                        )
                    })
            });
            let input = if item.role == stravia_runtime_contract::protocol::ir::Role::User
                && !continuation_only
            {
                Some(match without_images(&value) {
                    Some(stripped) => hash_json(&stripped, MAX_WINDOW_BYTES).ok()??.0,
                    None => hash,
                })
            } else {
                None
            };
            received.push(ReceivedItem {
                hash,
                user_only,
                input,
            });
        }
        Some(received)
    }

    pub(crate) fn is_received_prefix_with_only_new_users(&self, input: &Self) -> bool {
        let (Some(old), Some(new)) = (&self.received_items, &input.received_items) else {
            return false;
        };
        received_prefix_with_only_new_users(old, new)
    }

    /// 工具结果之前的完整输入必须不变，只允许编辑其后的普通 User 尾段。
    /// 不能仅凭已见过工具 ID 判断分支，否则会吞掉合法 sibling 的独立结果。
    pub(crate) fn is_received_input_with_edited_user_tail(&self, input: &Self) -> bool {
        let (Some(old), Some(new)) = (&self.received_items, &input.received_items) else {
            return false;
        };
        self.has_tool_result_in_tail() && received_input_with_edited_user_tail(old, new)
    }

    /// 判断当前请求没有相对来源 Run 新增任何用户输入，只是沿着当前工具结果继续。
    ///
    /// 只比较用户输入的有序身份：客户端可以在回放时改写其余历史（删除旧图片、裁剪或
    /// 移除旧工具结果、变更 system 指令），这些都不是新的用户输入。输入被改、新增、
    /// 删除或重排，或请求末尾不是当前工具结果，都不构成证明。
    pub(crate) fn is_received_prefix_with_tool_continuation(&self, input: &Self) -> bool {
        let (Some(old), Some(new)) = (&self.received_items, &input.received_items) else {
            return false;
        };
        received_prefix_with_tool_continuation(old, new, input)
    }

    fn has_tool_result_in_tail(&self) -> bool {
        self.units
            .iter()
            .rev()
            .take_while(|unit| unit.role != UnitRole::Assistant)
            .any(|unit| unit.non_empty_tool_result_id().is_some())
    }

    /// 入库 `TailIndex` 前裁剪不再需要的临时字段：
    /// - 释放 `received_items` 与 `last_assistant_markers`（仅输入侧或 `ReceivedProof` 需要）；
    /// - `plain_user_text` 仅保留紧邻末尾连续 assistant（含可省略思考）之前那唯一一条
    ///   包含 `'\n'` 的纯文本 user（其余 unit 永远不可能进入 `user_stripped_appended_context`）；
    /// - `shrink_to_fit` 回收 Vec 扩容冗余容量。
    fn compact_for_index(&mut self) {
        self.received_items = None;
        self.last_assistant_markers = None;
        let mut assistant_start = self.units.len();
        while assistant_start > 0 {
            let unit = &self.units[assistant_start - 1];
            if unit.role == UnitRole::Assistant || unit.omittable_thinking {
                assistant_start -= 1;
            } else {
                break;
            }
        }
        let keep_user_index = (assistant_start > 0 && assistant_start < self.units.len())
            .then(|| assistant_start - 1)
            .filter(|&idx| {
                self.units[idx]
                    .plain_user_text
                    .as_deref()
                    .is_some_and(|text| text.contains('\n'))
            });
        for (idx, unit) in self.units.iter_mut().enumerate() {
            if Some(idx) != keep_user_index {
                unit.plain_user_text = None;
            }
        }
        self.units.shrink_to_fit();
        self.delivered_markers.shrink_to_fit();
    }

    fn retained_bytes(&self) -> usize {
        std::mem::size_of::<Self>()
            + self.units.capacity() * std::mem::size_of::<Unit>()
            + self.units.iter().map(Unit::heap_bytes).sum::<usize>()
            + self.received_items.as_ref().map_or(0, |items| {
                items.capacity() * std::mem::size_of::<ReceivedItem>()
            })
            + self
                .delivered_markers
                .iter()
                .map(|m| std::mem::size_of::<String>() + m.capacity())
                .sum::<usize>()
            + self.last_assistant_markers.as_ref().map_or(0, |markers| {
                std::mem::size_of::<LastAssistantMarkers>()
                    + markers
                        .references
                        .iter()
                        .map(|m| std::mem::size_of::<String>() + m.capacity())
                        .sum::<usize>()
            })
    }

    pub(crate) fn delivered_markers(&self) -> &[String] {
        &self.delivered_markers
    }

    pub(crate) fn delivered_visible_text_hash(&self) -> Option<[u8; 32]> {
        self.delivered_visible_text
            .map(|(hash, _)| hash)
            .or_else(|| {
                self.last_assistant_markers
                    .as_ref()
                    .map(|markers| markers.visible_text_hash)
            })
    }

    pub(crate) fn last_assistant_markers(&self) -> Option<&LastAssistantMarkers> {
        self.last_assistant_markers.as_ref()
    }

    pub(crate) fn append(&mut self, mut output: Self) -> bool {
        // A delivered input+output tail is never a received-input proof.
        self.received_items = None;
        self.complete = false;
        self.last_assistant_markers = output.last_assistant_markers.take();
        output.received_items = None;
        output.complete = false;
        while !self.units.is_empty()
            && (self.bytes + output.bytes > MAX_WINDOW_BYTES
                || self.units.len() + output.units.len() > MAX_UNITS)
        {
            let dropped = self.units.remove(0);
            self.bytes = self.bytes.saturating_sub(dropped.bytes);
        }
        if self.bytes + output.bytes > MAX_WINDOW_BYTES
            || self.units.len() + output.units.len() > MAX_UNITS
        {
            if output.bytes > MAX_WINDOW_BYTES || output.units.len() > MAX_UNITS {
                return false;
            }
            *self = output;
            return true;
        }
        self.bytes += output.bytes;
        self.units.append(&mut output.units);
        true
    }
}

fn hash_hex(hash: &[u8; 32]) -> String {
    hash.iter()
        .fold(String::with_capacity(64), |mut out, byte| {
            use std::fmt::Write as _;
            let _ = write!(out, "{byte:02x}");
            out
        })
}

impl Window {
    fn last_hash(&self) -> Option<[u8; 32]> {
        self.units.last().map(|unit| unit.hash)
    }

    pub(crate) fn last_hash_hex(&self) -> Option<String> {
        self.last_hash().map(|hash| hash_hex(&hash))
    }

    pub(crate) fn unit_hash_hexes(&self) -> Vec<String> {
        self.units.iter().map(|unit| hash_hex(&unit.hash)).collect()
    }

    pub(crate) fn pending_tool_ids(&self) -> Option<Vec<String>> {
        let mut pending = Vec::new();
        let mut seen = HashSet::new();
        for unit in &self.units {
            if let Some(id) = unit.non_empty_tool_call_id() {
                if !seen.insert(id) {
                    return None;
                }
                pending.push(id.to_owned());
            } else if let Some(id) = unit.non_empty_tool_result_id() {
                pending.retain(|pending_id| pending_id != id);
            }
        }
        Some(pending)
    }

    pub(crate) fn current_tail_tool_ids(&self) -> Option<Vec<String>> {
        let tail_start = self
            .units
            .iter()
            .rposition(|unit| unit.role == UnitRole::Assistant)
            .map_or(0, |index| index + 1);
        let tail = &self.units[tail_start..];
        if !tail
            .iter()
            .any(|unit| unit.non_empty_tool_result_id().is_some())
        {
            return None;
        }
        let mut ids = Vec::new();
        let mut seen = HashSet::new();
        for unit in tail {
            if let Some(id) = unit.non_empty_tool_result_id() {
                if !seen.insert(id) {
                    return None;
                }
                ids.push(id.to_owned());
            }
        }
        Some(ids)
    }

    pub(crate) fn user_after_match(&self, start: usize, units: usize) -> bool {
        let end = start.saturating_add(units);
        self.units
            .get(end..)
            .into_iter()
            .flatten()
            .any(|unit| unit.role == UnitRole::User)
    }

    pub(crate) fn user_in_tail(&self) -> bool {
        let tail_start = self
            .units
            .iter()
            .rposition(|unit| unit.role == UnitRole::Assistant)
            .map_or(0, |index| index + 1);
        self.units[tail_start..]
            .iter()
            .any(|unit| unit.role == UnitRole::User)
    }

    pub(crate) fn has_suffix_after(&self, start: usize, units: usize) -> bool {
        start.saturating_add(units) < self.units.len()
    }
}

struct IndexedTail {
    window: Window,
    expires_at: i64,
    principal: String,
    interaction_id: String,
    last_hash: Option<[u8; 32]>,
    pending_tools: Vec<String>,
    retained_bytes: usize,
}

struct IndexedReceived {
    proof: ReceivedProof,
    expires_at: i64,
    retained_bytes: usize,
}

fn remove_run_from_bucket<K: Eq + std::hash::Hash>(
    map: &mut HashMap<K, Vec<String>>,
    key: &K,
    run: &str,
) {
    if let Some(runs) = map.get_mut(key) {
        if let Some(pos) = runs.iter().position(|id| id == run) {
            runs.swap_remove(pos);
        }
        if runs.is_empty() {
            map.remove(key);
        }
    }
}

pub(crate) struct TailIndex {
    windows: HashMap<String, IndexedTail>,
    received_inputs: HashMap<String, IndexedReceived>,
    /// `(expires_at, insertion_seq, is_received, run_id)`：
    /// 保证 `sweep(now)` 无过期时 O(1)，容量淘汰按最早过期 + FIFO O(log N) 弹出。
    expiry_order: BTreeSet<(i64, u64, bool, String)>,
    next_seq: u64,
    last_hashes: HashMap<[u8; 32], Vec<String>>,
    pending_tools: HashMap<String, Vec<String>>,
    delivered_markers: HashMap<String, Vec<String>>,
    bytes: usize,
    max_bytes: usize,
}

impl Default for TailIndex {
    fn default() -> Self {
        Self {
            windows: HashMap::new(),
            received_inputs: HashMap::new(),
            expiry_order: BTreeSet::new(),
            next_seq: 0,
            last_hashes: HashMap::new(),
            pending_tools: HashMap::new(),
            delivered_markers: HashMap::new(),
            bytes: 0,
            max_bytes: MAX_INDEX_BYTES,
        }
    }
}

impl TailIndex {
    #[cfg(test)]
    fn with_max_bytes(max_bytes: usize) -> Self {
        Self {
            max_bytes,
            ..Self::default()
        }
    }

    fn remove_received(&mut self, run: &str) {
        if let Some(entry) = self.received_inputs.remove(run) {
            self.bytes = self.bytes.saturating_sub(entry.retained_bytes);
        }
    }

    fn remove_tail(&mut self, run: &str) {
        let Some(entry) = self.windows.remove(run) else {
            return;
        };
        self.bytes = self.bytes.saturating_sub(entry.retained_bytes);
        if let Some(hash) = entry.last_hash {
            remove_run_from_bucket(&mut self.last_hashes, &hash, run);
        }
        for id in &entry.pending_tools {
            remove_run_from_bucket(&mut self.pending_tools, id, run);
        }
        for reference in entry.window.delivered_markers() {
            remove_run_from_bucket(&mut self.delivered_markers, reference, run);
        }
    }

    pub(crate) fn sweep(&mut self, now: i64) {
        while let Some(&(expiry, _, _, _)) = self.expiry_order.first() {
            if expiry > now {
                break;
            }
            let Some((_, _, received, run)) = self.expiry_order.pop_first() else {
                break;
            };
            if received {
                self.remove_received(&run);
            } else {
                self.remove_tail(&run);
            }
        }
    }

    fn evict_for_capacity(&mut self, incoming_bytes: usize) -> bool {
        if incoming_bytes > self.max_bytes {
            return false;
        }
        while self.bytes.saturating_add(incoming_bytes) > self.max_bytes {
            let Some((_, _, received, oldest)) = self.expiry_order.pop_first() else {
                return false;
            };
            if received {
                self.remove_received(&oldest);
            } else {
                self.remove_tail(&oldest);
            }
        }
        true
    }

    pub(crate) fn cache_received_input(&mut self, run: String, window: Window, expires_at: i64) {
        if self.received_inputs.contains_key(&run) {
            return;
        }
        let Some(proof) = ReceivedProof::from_window(&window) else {
            return;
        };
        let retained_bytes = proof.retained_bytes() + run.len();
        // New receipts must not lose their proof merely because old delivered
        // tails filled the cache. Persisted sources remain reconstructible.
        if !self.evict_for_capacity(retained_bytes) {
            return;
        }
        let seq = self.next_seq;
        self.next_seq = self.next_seq.wrapping_add(1);
        self.bytes += retained_bytes;
        self.expiry_order
            .insert((expires_at, seq, true, run.clone()));
        self.received_inputs.insert(
            run,
            IndexedReceived {
                proof,
                expires_at,
                retained_bytes,
            },
        );
    }

    pub(crate) fn received_input(&self, run: &str, now: i64) -> Option<&ReceivedProof> {
        self.received_inputs
            .get(run)
            .filter(|entry| entry.expires_at > now)
            .map(|entry| &entry.proof)
    }

    pub(crate) fn insert(
        &mut self,
        run: String,
        mut window: Window,
        expires_at: i64,
        principal: impl Into<String>,
        interaction_id: impl Into<String>,
    ) {
        if self.windows.contains_key(&run) {
            return;
        }
        window.compact_for_index();
        let principal = principal.into();
        let interaction_id = interaction_id.into();
        let last_hash = window.last_hash();
        let pending_tools = window.pending_tool_ids().unwrap_or_default();
        let retained_bytes = window.retained_bytes()
            + run.len()
            + principal.len()
            + interaction_id.len()
            + pending_tools
                .iter()
                .map(|id| std::mem::size_of::<String>() + id.capacity())
                .sum::<usize>();
        if !self.evict_for_capacity(retained_bytes) {
            return;
        }
        let seq = self.next_seq;
        self.next_seq = self.next_seq.wrapping_add(1);
        self.bytes += retained_bytes;
        self.expiry_order
            .insert((expires_at, seq, false, run.clone()));
        if let Some(hash) = last_hash {
            let runs = self.last_hashes.entry(hash).or_default();
            if !runs.iter().any(|id| id == &run) {
                runs.push(run.clone());
            }
        }
        for id in &pending_tools {
            let runs = self.pending_tools.entry(id.clone()).or_default();
            if !runs.iter().any(|existing| existing == &run) {
                runs.push(run.clone());
            }
        }
        for reference in window.delivered_markers() {
            let runs = self.delivered_markers.entry(reference.clone()).or_default();
            if !runs.iter().any(|existing| existing == &run) {
                runs.push(run.clone());
            }
        }
        self.windows.insert(
            run,
            IndexedTail {
                window,
                expires_at,
                principal,
                interaction_id,
                last_hash,
                pending_tools,
                retained_bytes,
            },
        );
    }

    pub(crate) fn window(&self, run: &str) -> Option<&Window> {
        self.windows.get(run).map(|entry| &entry.window)
    }

    pub(crate) fn fingerprint_runs(&self, input: &Window, principal: &str) -> Vec<String> {
        let mut runs = Vec::new();
        let mut seen = HashSet::new();
        for unit in &input.units {
            for run in self.last_hashes.get(&unit.hash).into_iter().flatten() {
                if self
                    .windows
                    .get(run)
                    .is_some_and(|entry| entry.principal == principal)
                    && seen.insert(run.clone())
                {
                    runs.push(run.clone());
                }
            }
        }
        runs
    }

    pub(crate) fn interaction(&self, run: &str) -> Option<&str> {
        self.windows
            .get(run)
            .map(|entry| entry.interaction_id.as_str())
    }

    pub(crate) fn pending_runs(
        &self,
        tool_id: &str,
        principal: &str,
        now: i64,
    ) -> Vec<(String, String)> {
        self.pending_tools
            .get(tool_id)
            .into_iter()
            .flatten()
            .filter_map(|run| {
                let entry = self.windows.get(run)?;
                (entry.expires_at > now && entry.principal == principal)
                    .then(|| (run.clone(), entry.interaction_id.clone()))
            })
            .collect()
    }

    pub(crate) fn marker_runs(
        &self,
        reference: &str,
        principal: &str,
        now: i64,
    ) -> Vec<(String, String)> {
        self.delivered_markers
            .get(reference)
            .into_iter()
            .flatten()
            .filter_map(|run| {
                let entry = self.windows.get(run)?;
                (entry.expires_at > now && entry.principal == principal)
                    .then(|| (run.clone(), entry.interaction_id.clone()))
            })
            .collect()
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct TailAssociation {
    pub(crate) source_run_id: Option<String>,
    pub(crate) source_interaction_id: Option<String>,
    pub(crate) status: String,
    pub(crate) candidate_count: usize,
    pub(crate) matched_units: usize,
    pub(crate) matched_bytes: usize,
    pub(crate) input_start: Option<usize>,
}

impl TailIndex {
    pub(crate) fn has_run(&self, run: &str) -> bool {
        self.windows.contains_key(run)
    }

    pub(crate) fn associate_tail(
        input: Option<&Window>,
        candidates: &[(String, String, &Window)],
    ) -> TailAssociation {
        let result =
            |status: &str, source: Option<&(String, String)>, count, units, bytes, start| {
                TailAssociation {
                    source_run_id: source.map(|s| s.0.clone()),
                    source_interaction_id: source.map(|s| s.1.clone()),
                    status: status.into(),
                    candidate_count: count,
                    matched_units: units,
                    matched_bytes: bytes,
                    input_start: start,
                }
            };
        let Some(input) = input else {
            return result("resource_limit", None, 0, 0, 0, None);
        };
        if candidates.len() > MAX_CANDIDATES {
            return result("resource_limit", None, 0, 0, 0, None);
        }
        let mut positions: HashMap<[u8; 32], Vec<usize>> = HashMap::new();
        for (index, unit) in input.units.iter().enumerate() {
            positions.entry(unit.hash).or_default().push(index);
        }
        let mut accepted = Vec::new();
        let mut comparisons = 0;
        let mut verified_bytes = 0;
        for source in candidates {
            let old = source.2;
            let Some(last) = old.units.last() else {
                continue;
            };
            let mut best = None;
            // 压缩后的回放是一条线性历史：同一来源只取输入中最晚结束的强匹配，
            // 该位置之后才是本次续接；同一结束位置内精确匹配优先，其次取最长匹配。
            for &end in positions.get(&last.hash).into_iter().flatten().rev() {
                let mut left_idx = old.units.len();
                let mut right_idx = end + 1;
                let mut matched_input_len = 0usize;
                while left_idx > 0 && right_idx > 0 {
                    comparisons += 1;
                    if comparisons > MAX_COMPARISONS {
                        return result("resource_limit", None, 0, 0, 0, None);
                    }
                    let left = &old.units[left_idx - 1];
                    let right = &input.units[right_idx - 1];
                    if left.hash == right.hash {
                        verified_bytes += left.bytes;
                        if verified_bytes > MAX_VERIFIED_BYTES {
                            return result("resource_limit", None, 0, 0, 0, None);
                        }
                        left_idx -= 1;
                        right_idx -= 1;
                        matched_input_len += 1;
                        continue;
                    }
                    // Chat 客户端常省略 `reasoning_content`：仅当来源侧是思考投影单元且
                    // 输入对应位置未携带思考单元时跳过；输入携带了思考但被改写仍中断匹配。
                    if matched_input_len > 0 && left.omittable_thinking && !right.omittable_thinking
                    {
                        left_idx -= 1;
                        continue;
                    }
                    break;
                }
                if matched_input_len == 0 {
                    continue;
                }
                let start = end + 1 - matched_input_len;
                let mut bytes: usize = input.units[start..=end]
                    .iter()
                    .filter(|unit| evidence(unit))
                    .map(|unit| unit.bytes)
                    .sum();
                for begin in start..=end {
                    let units = end + 1 - begin;
                    if bytes < MIN_MATCH_BYTES {
                        break;
                    }
                    comparisons += units;
                    if comparisons > MAX_COMPARISONS {
                        return result("resource_limit", None, 0, 0, 0, None);
                    }
                    if strong(&input.units[begin..=end], bytes) {
                        best = Some((end, true, units, bytes, begin));
                        break;
                    }
                    if evidence(&input.units[begin]) {
                        bytes -= input.units[begin].bytes;
                    }
                }
                if best.is_some() {
                    break;
                }
                // 无 Marker 模型的长回复（>= 256 B）：客户端回放历史时若仅剥离了紧邻
                // 前一条 user 末尾附加的换行上下文块（如每轮注入的 `<studio_*_context>`），
                // 允许用该严格行前缀 user 补齐 `user + answer` 证据；仍要求跨候选唯一。
                if left_idx > 0
                    && right_idx > 0
                    && has_long_assistant_answer(&input.units[start..=end])
                    && user_stripped_appended_context(
                        &old.units[left_idx - 1],
                        &input.units[right_idx - 1],
                    )
                {
                    let begin = right_idx - 1;
                    let units = end + 1 - begin;
                    let total_bytes: usize = input.units[begin..=end]
                        .iter()
                        .filter(|unit| evidence(unit))
                        .map(|unit| unit.bytes)
                        .sum();
                    comparisons += units;
                    if comparisons > MAX_COMPARISONS {
                        return result("resource_limit", None, 0, 0, 0, None);
                    }
                    if strong(&input.units[begin..=end], total_bytes) {
                        best = Some((end, false, units, total_bytes, begin));
                        break;
                    }
                }
            }
            if let Some(best) = best {
                accepted.push((source, best));
            }
        }
        // matched_units 是输入中的连续跨度（含私有摘要），供 user_after_match 定位匹配之后的内容；
        // matched_bytes 只计可比对的公开证据。
        match accepted.as_slice() {
            [] => result("no_match", None, 0, 0, 0, None),
            [(source, (_, _, units, bytes, start))] => {
                let pair = (source.0.clone(), source.1.clone());
                result("inferred", Some(&pair), 1, *units, *bytes, Some(*start))
            }
            _ => {
                // 结束位置更晚的来源是线性回放中更近的祖先；同位置精确匹配优先于行前缀补齐。
                let Some((source, (end, exact, units, bytes, start))) =
                    accepted
                        .iter()
                        .max_by_key(|(_, (end, exact, units, bytes, _))| {
                            (*end, *exact, *units, *bytes)
                        })
                else {
                    return result("ambiguous", None, accepted.len(), 0, 0, None);
                };
                if accepted
                    .iter()
                    .filter(
                        |(_, (match_end, match_exact, match_units, match_bytes, _))| {
                            *match_end == *end
                                && *match_exact == *exact
                                && *match_units == *units
                                && *match_bytes == *bytes
                        },
                    )
                    .count()
                    == 1
                {
                    let pair = (source.0.clone(), source.1.clone());
                    result("inferred", Some(&pair), 1, *units, *bytes, Some(*start))
                } else {
                    result("ambiguous", None, accepted.len(), 0, 0, None)
                }
            }
        }
    }
}

fn public_thinking_projection(value: &Value) -> bool {
    if value.get("role").and_then(Value::as_str) != Some("assistant")
        || value.pointer("/content/type").and_then(Value::as_str) != Some("reasoning")
        || !value
            .pointer("/content/encrypted_content")
            .is_some_and(Value::is_null)
    {
        return false;
    }
    // Marker carrier 是已交付的公开投影，不是隐藏 reasoning；仍精确比较全部预览与标记字节，
    // 不解析隐藏内容，也不允许仅凭 Marker 绕过完整交互、唯一候选及 Principal 隔离。
    ["/content/summary", "/content/content"]
        .into_iter()
        .filter_map(|path| value.pointer(path).and_then(Value::as_array))
        .flatten()
        .filter_map(Value::as_str)
        .any(|text| {
            text.contains(crate::history_marker::HISTORY_MARKER_PREFIX)
                && !crate::history_marker::history_marker_references(&[AiItem::thinking(
                    text, None,
                )])
                .is_empty()
        })
}

fn private_control(value: &Value) -> bool {
    match value {
        Value::Object(object) => {
            object
                .get("type")
                .and_then(Value::as_str)
                .is_some_and(|kind| {
                    matches!(
                        kind,
                        "reasoning"
                            | "thinking"
                            | "redacted_thinking"
                            | "compaction"
                            | "compaction_trigger"
                    )
                })
                || object
                    .keys()
                    .any(|key| matches!(key.as_str(), "encrypted_content" | "signature"))
                || object.values().any(private_control)
        }
        Value::Array(values) => values.iter().any(private_control),
        _ => false,
    }
}

const PRIVATE_DIGEST: &str = "private_digest";

/// 私有控制单元只保留不透明字段（密文、签名、redacted data）的 SHA-256 摘要：客户端原样回放
/// 同一份不透明状态时可证明连续，内容不进入索引。没有不透明字段的原始思考或控制标记无法证明
/// 回放身份，仍使用随机边界阻断匹配。
fn private_unit(value: &Value) -> Value {
    fn collect<'a>(value: &'a Value, parent_kind: Option<&str>, out: &mut Vec<(&'a str, &'a str)>) {
        match value {
            Value::Object(object) => {
                let kind = object.get("type").and_then(Value::as_str).or(parent_kind);
                for (key, child) in object {
                    let opaque = matches!(key.as_str(), "encrypted_content" | "signature")
                        || (key == "data" && kind == Some("redacted_thinking"));
                    match child {
                        Value::String(text) if opaque && !text.is_empty() => out.push((key, text)),
                        _ => collect(child, kind, out),
                    }
                }
            }
            Value::Array(values) => values
                .iter()
                .for_each(|child| collect(child, parent_kind, out)),
            _ => {}
        }
    }
    let mut opaque = Vec::new();
    collect(value, None, &mut opaque);
    if opaque.is_empty() {
        return serde_json::json!({"diagnostic_boundary": stravia_runtime_contract::identifier::new_id()});
    }
    // 排序使摘要不依赖 JSON Map 的遍历顺序；长度前缀避免字段拼接歧义。
    opaque.sort_unstable();
    let mut digest = Sha256Context::new(&SHA256);
    digest.update(b"stravia.retained-tail.private.v1");
    for (key, text) in opaque {
        for part in [key, text] {
            digest.update(&(part.len() as u64).to_le_bytes());
            digest.update(part.as_bytes());
        }
    }
    let final_digest: [u8; 32] = digest
        .finish()
        .as_ref()
        .try_into()
        .expect("SHA-256 digest is 32 bytes");
    serde_json::json!({PRIVATE_DIGEST: hash_hex(&final_digest)})
}

/// 私有摘要只证明连续，不计入匹配强度、语义单元数或字节数。
fn evidence(unit: &Unit) -> bool {
    !unit.is_private_digest
}

fn has_long_assistant_answer(units: &[Unit]) -> bool {
    units.iter().any(|unit| unit.is_long_assistant_text)
}

fn plain_user_text(value: &Value) -> Option<&str> {
    if value.get("role").and_then(Value::as_str) != Some("user")
        || !value.get("tool_calls").is_some_and(Value::is_null)
        || !value.get("tool_call_id").is_some_and(Value::is_null)
        || !value.get("artifact_references").is_some_and(Value::is_null)
    {
        return None;
    }
    let blocks = value.get("content")?.as_array()?;
    if blocks.len() != 1 {
        return None;
    }
    let block = &blocks[0];
    (block.get("type").and_then(Value::as_str) == Some("text"))
        .then(|| block.get("text").and_then(Value::as_str))
        .flatten()
        .filter(|text| !text.is_empty())
}

fn user_stripped_appended_context(old_unit: &Unit, input_unit: &Unit) -> bool {
    let (Some(old_text), Some(input_text)) = (
        old_unit.plain_user_text.as_deref(),
        input_unit.plain_user_text.as_deref(),
    ) else {
        return false;
    };
    old_text
        .strip_prefix(input_text)
        .is_some_and(|rest| rest.starts_with('\n'))
}

fn strong(units: &[Unit], bytes: usize) -> bool {
    if units.iter().filter(|unit| evidence(unit)).count() < 2 || bytes < MIN_MATCH_BYTES {
        return false;
    }
    let mut user = false;
    let mut answer = false;
    let mut calls = HashSet::new();
    let mut resolved = HashSet::new();
    for unit in units.iter().filter(|unit| evidence(unit)) {
        match unit.role {
            UnitRole::User => user = true,
            UnitRole::Assistant => {
                if unit.has_tool_call {
                    let Some(id) = unit.tool_call_id.as_deref() else {
                        return false;
                    };
                    if !calls.insert(id) {
                        return false;
                    }
                } else if unit.is_min_answer_text {
                    answer |= user || !resolved.is_empty();
                }
            }
            UnitRole::Tool => {
                let Some(id) = unit.tool_result_id.as_deref() else {
                    return false;
                };
                if !calls.contains(id) || !resolved.insert(id) {
                    return false;
                }
            }
            // Leading instructions may differ, but never erase internal control units.
            UnitRole::SystemOrDeveloper | UnitRole::Other => return false,
        }
    }
    calls == resolved && ((user && answer) || (!calls.is_empty() && answer))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn user(text: &str) -> AiItem {
        AiItem {
            role: stravia_runtime_contract::protocol::ir::Role::User,
            content: stravia_runtime_contract::protocol::ir::MessageContent::Text(
                std::sync::Arc::new(text.into()),
            ),
            tool_calls: None,
            tool_call_id: None,
            meta: None,
        }
    }

    #[test]
    fn received_prefix_proof_is_exact_and_requires_only_new_users() {
        let mut system = user("instructions");
        system.role = stravia_runtime_contract::protocol::ir::Role::System;
        let old_items = vec![
            system,
            user("task"),
            AiItem::thinking("private", None),
            AiItem::function_call_output("call", serde_json::json!("result")),
        ];
        let old = Window::capture_received_input(&old_items).unwrap();
        let mut replay = old_items.clone();
        replay.push(user("reminder"));
        assert!(old.is_received_prefix_with_only_new_users(
            &Window::capture_received_input(&replay).unwrap()
        ));
        assert!(!old.is_received_prefix_with_only_new_users(&old));
        for index in 0..old_items.len() {
            let mut changed = replay.clone();
            changed[index].content = stravia_runtime_contract::protocol::ir::MessageContent::Text(
                std::sync::Arc::new("changed".into()),
            );
            assert!(!old.is_received_prefix_with_only_new_users(
                &Window::capture_received_input(&changed).unwrap()
            ));
        }
        replay.push(AiItem::output_text("new output"));
        assert!(!old.is_received_prefix_with_only_new_users(
            &Window::capture_received_input(&replay).unwrap()
        ));
    }

    #[test]
    fn tool_continuation_proof_compares_user_inputs_not_the_rewritten_history() {
        use stravia_runtime_contract::protocol::ir::{ContentBlock, MediaSource, Role, ToolCall};
        let image = || ContentBlock::Image {
            source: MediaSource::Base64 {
                media_type: "image/png".into(),
                data: "AAAA".into(),
            },
            detail: None,
            cache_control: None,
        };
        let text = |text: &str| ContentBlock::Text {
            text: std::sync::Arc::new(text.into()),
            cache_control: None,
        };
        let mut pasted = user("");
        pasted.content = MessageContent::Blocks(vec![text("look"), image(), text(" here")]);
        let call = |id: &str| {
            AiItem::function_call(ToolCall {
                id: id.into(),
                name: "probe".into(),
                arguments: "{}".into(),
            })
        };
        let mut system = user("rules");
        system.role = Role::System;
        let received = vec![
            system.clone(),
            pasted,
            call("call-1"),
            AiItem::function_call_output(
                "call-1",
                serde_json::json!([
                    {"type": "input_text", "text": "first"},
                    {"type": "input_image", "image_url": "data:image/png;base64,AAAA"},
                ]),
            ),
            user("reminder"),
            call("call-2"),
            AiItem::function_call_output("call-2", serde_json::json!("old output")),
        ];
        let old = Window::capture_received_input(&received).unwrap();
        let proves = |items: &[AiItem]| {
            old.is_received_prefix_with_tool_continuation(
                &Window::capture_received_input(items).unwrap(),
            )
        };
        let continued = |mut items: Vec<AiItem>| {
            items.extend([
                call("call-3"),
                AiItem::function_call_output("call-3", serde_json::json!("done")),
            ]);
            items
        };

        // 客户端删图、裁剪并移除旧工具结果、改写 system 指令：用户输入没有变化。
        let mut rewritten = received.clone();
        rewritten[0] = user("new rules");
        rewritten[0].role = Role::System;
        rewritten[1].content = MessageContent::Text(std::sync::Arc::new("look here".into()));
        rewritten[3] = AiItem::function_call_output("call-1", serde_json::json!("[truncated]"));
        rewritten.remove(6);
        assert!(proves(&continued(rewritten.clone())));

        // 任何用户输入的新增、改动、删除或重排都不是同一段输入。
        let mut edited = rewritten.clone();
        edited[4] = user("another reminder");
        let mut appended = rewritten.clone();
        appended.push(user("reminder"));
        let mut removed = rewritten.clone();
        removed.remove(4);
        let mut reordered = rewritten.clone();
        reordered.swap(1, 4);
        for items in [edited, appended, removed, reordered] {
            assert!(!proves(&continued(items)));
        }

        // 请求末尾不是当前工具结果时，不能证明是工具续接。
        let mut answered = rewritten.clone();
        answered.push(AiItem::output_text("answer"));
        assert!(!proves(&answered));
    }

    #[test]
    fn received_prefix_proof_declines_truncation_and_instruction_overflow() {
        let mut items = vec![user("bounded"); MAX_UNITS - 1];
        items.push(AiItem::function_call_output(
            "call",
            serde_json::json!("result"),
        ));
        let old = Window::capture_received_input(&items).unwrap();
        let mut overflow = items.clone();
        overflow.push(user("reminder"));
        let truncated = Window::capture_received_input(&overflow).unwrap();
        assert!(!old.is_received_prefix_with_only_new_users(&truncated));
        assert!(truncated.received_items.is_none());

        let mut instructions = user(&"s".repeat(MAX_WINDOW_BYTES));
        instructions.role = stravia_runtime_contract::protocol::ir::Role::System;
        let result = AiItem::function_call_output("call", serde_json::json!("result"));
        let old =
            Window::capture_received_input(&[instructions.clone(), user("task"), result.clone()])
                .unwrap();
        let new =
            Window::capture_received_input(&[instructions, user("task"), result, user("reminder")])
                .unwrap();
        assert!(!old.is_received_prefix_with_only_new_users(&new));
    }

    #[test]
    fn received_inputs_share_tail_budget_and_expire_without_indexing_tool_sources() {
        let window = Window::capture_received_input(&[
            user(&"x".repeat(400 * 1024)),
            AiItem::function_call_output("call", serde_json::json!("result")),
        ])
        .unwrap();
        let mut index = TailIndex::default();
        index.cache_received_input("received".into(), window.clone(), 10);
        assert!(index.received_input("received", 9).is_some());
        assert!(index.received_input("received", 10).is_none());
        assert!(index.fingerprint_runs(&window, "owner").is_empty());
        assert!(index.bytes > 0 && index.bytes < 1024);
        index.sweep(10);
        assert_eq!(index.bytes, 0);
    }

    #[test]
    fn new_received_input_evicts_oldest_equal_expiry_tail_under_shared_budget() {
        let window = Window::capture_received_input(&[
            user("task"),
            AiItem::function_call_output("call", serde_json::json!("result")),
        ])
        .unwrap();
        let mut probe = TailIndex::default();
        probe.insert("tail-0".into(), window.clone(), 20, "owner", "interaction");
        let per_tail_bytes = probe.bytes;
        assert!(per_tail_bytes > 0);

        let capacity = 4;
        let mut index = TailIndex::with_max_bytes(per_tail_bytes * capacity);
        for entry in 0..capacity {
            index.insert(
                format!("tail-{entry}"),
                window.clone(),
                20,
                "owner",
                "interaction",
            );
        }
        assert!(index.window("tail-0").is_some());
        index.cache_received_input("new-receipt".into(), window.clone(), 20);
        assert!(index.received_input("new-receipt", 11).is_some());
        assert!(index.window("tail-0").is_none());
        assert!(index.window("tail-1").is_some());
        assert!(
            !index
                .fingerprint_runs(&window, "owner")
                .contains(&"tail-0".into())
        );
        assert!(index.bytes <= index.max_bytes);
    }

    #[test]
    fn new_tail_insert_evicts_oldest_and_cleans_secondary_indexes_under_budget() {
        let pad = "x".repeat(400 * 1024);
        let make_window = |marker_ref: &str, tool_id: &str| {
            let output = vec![
                AiItem::output_text(format!(
                    "reply payload {}",
                    crate::history_marker::render_history_marker_reference(marker_ref)
                )),
                AiItem {
                    role: stravia_runtime_contract::protocol::ir::Role::Assistant,
                    content: MessageContent::Blocks(vec![ContentBlock::ToolUse {
                        id: tool_id.into(),
                        name: "read_file".into(),
                        input: serde_json::json!({"path": "Cargo.toml"}),
                        cache_control: None,
                    }]),
                    tool_calls: Some(vec![stravia_runtime_contract::protocol::ir::ToolCall {
                        id: tool_id.into(),
                        name: "read_file".into(),
                        arguments: "{\"path\":\"Cargo.toml\"}".into(),
                    }]),
                    tool_call_id: None,
                    meta: None,
                },
            ];
            Window::capture_delivered(&[user(&pad)], &output).unwrap()
        };

        let ref_oldest = "aaaaaaaaaaaaaaaaaaaaaaaaaaaa";
        let ref_soonest = "bbbbbbbbbbbbbbbbbbbbbbbbbbbb";
        let ref_new = "cccccccccccccccccccccccccccc";
        let w_oldest = make_window(ref_oldest, "call-oldest");
        let w_soonest = make_window(ref_soonest, "call-soonest");
        let w_new = make_window(ref_new, "call-new");

        let mut probe = TailIndex::default();
        probe.insert("tail-0".into(), w_oldest.clone(), 200, "owner", "int-0");
        let per_entry = probe.bytes;
        // 400 KiB 逻辑正文压缩后单条仅占不到 2 KiB 实际内存。
        assert!(per_entry < 2048);

        let count = 5;
        let mut index = TailIndex::with_max_bytes(per_entry * count + 16);

        // tail-0 has expiry 200; tail-1 has earliest expiry 100; remaining entries have expiry 200.
        index.insert("tail-0".into(), w_oldest.clone(), 200, "owner", "int-0");
        index.insert("tail-1".into(), w_soonest.clone(), 100, "owner", "int-1");
        for entry in 2..count {
            index.insert(
                format!("tail-{entry}"),
                w_oldest.clone(),
                200,
                "owner",
                format!("int-{entry}"),
            );
        }
        assert!(index.has_run("tail-0"));
        assert!(index.has_run("tail-1"));

        // Duplicate run insertion must be a no-op and must not evict existing entries.
        index.insert("tail-0".into(), w_new.clone(), 300, "owner", "int-dup");
        assert!(index.has_run("tail-1"));

        // Inserting a new tail evicts the soonest-expiring entry (tail-1) first.
        index.insert(
            "tail-new-1".into(),
            w_new.clone(),
            300,
            "owner",
            "int-new-1",
        );
        assert!(index.has_run("tail-new-1"));
        assert!(!index.has_run("tail-1"));
        assert!(index.window("tail-1").is_none());
        assert!(index.interaction("tail-1").is_none());
        assert!(index.pending_runs("call-soonest", "owner", 0).is_empty());
        assert!(index.marker_runs(ref_soonest, "owner", 0).is_empty());
        assert!(
            !index
                .fingerprint_runs(&w_soonest, "owner")
                .contains(&"tail-1".into())
        );
        assert!(index.has_run("tail-0"));
        assert!(index.bytes <= index.max_bytes);

        // Next insertion breaks equal-expiry (200) ties by FIFO order, evicting tail-0.
        index.insert(
            "tail-new-2".into(),
            w_new.clone(),
            300,
            "owner",
            "int-new-2",
        );
        assert!(index.has_run("tail-new-2"));
        assert!(!index.has_run("tail-0"));
        assert!(index.has_run("tail-2"));
        assert_eq!(index.marker_runs(ref_new, "owner", 0).len(), 2);
        assert_eq!(index.pending_runs("call-new", "owner", 0).len(), 2);
        assert!(index.bytes <= index.max_bytes);
    }

    #[test]
    fn compact_tail_index_holds_hundreds_of_heavy_tool_windows_within_16mib() {
        let mut index = TailIndex::default();
        let tool_blob = serde_json::json!({ "content": "t".repeat(120 * 1024) });
        let sample_in = vec![
            user(&"u".repeat(120 * 1024)),
            AiItem::function_call(stravia_runtime_contract::protocol::ir::ToolCall {
                id: "call-1".into(),
                name: "read_file".into(),
                arguments: r#"{"path":"huge.rs"}"#.into(),
            }),
            AiItem::function_call_output("call-1", tool_blob),
        ];
        let sample_out = vec![AiItem::output_text("a".repeat(120 * 1024))];
        let template = Window::capture_delivered(&sample_in, &sample_out).unwrap();
        assert!(template.logical_bytes() > 350 * 1024);

        for i in 0..500usize {
            index.insert(
                format!("heavy-{i}"),
                template.clone(),
                10_000 + i as i64,
                "owner",
                format!("int-{i}"),
            );
        }
        assert!(index.has_run("heavy-0"));
        assert!(index.has_run("heavy-499"));
        assert!(index.bytes < MAX_INDEX_BYTES / 10);
    }

    /// Loads candidate windows through the index exactly as Run Attribution's
    /// discover step does, then runs the production matcher.
    fn associate(
        index: &TailIndex,
        input: Option<&Window>,
        candidates: &[(String, String)],
    ) -> TailAssociation {
        let loaded: Vec<(String, String, &Window)> = candidates
            .iter()
            .filter_map(|(run, interaction)| {
                index
                    .window(run)
                    .map(|window| (run.clone(), interaction.clone(), window))
            })
            .collect();
        TailIndex::associate_tail(input, &loaded)
    }

    fn association(thinking: AiItem, replayed_thinking: AiItem) -> TailAssociation {
        let question = user("你好，你是什么模型");
        let answer = AiItem::output_text(
            "我是编程助手，可以帮助你阅读代码、运行命令、定位错误、处理文档，以及执行浏览器自动化和桌面操作。",
        );
        let mut old = Window::capture(std::slice::from_ref(&question)).unwrap();
        assert!(old.append(Window::capture(&[thinking, answer.clone()]).unwrap()));
        let input = Window::capture(&[
            question,
            replayed_thinking,
            answer,
            user("我当前是什么电脑"),
        ])
        .unwrap();
        let mut index = TailIndex::default();
        index.insert(
            "previous-run".into(),
            old,
            i64::MAX,
            "principal",
            "previous-interaction",
        );
        associate(
            &index,
            Some(&input),
            &[("previous-run".into(), "previous-interaction".into())],
        )
    }

    #[test]
    fn projected_thinking_preserves_complete_interaction_tail() {
        let reference = "abcdefghijklmnopqrstuvwxyzab";
        let projected = format!(
            "{}{}",
            crate::history_marker::render_preview_projection_span(reference, 0, "公开思考预览"),
            crate::history_marker::render_history_marker_reference(reference),
        );
        let thinking = AiItem::thinking(projected.clone(), None);
        assert!(matches!(
            association(thinking.clone(), thinking.clone()),
            TailAssociation {
                status,
                source_interaction_id: Some(source),
                ..
            } if status == "inferred" && source == "previous-interaction"
        ));
        for replay in [
            AiItem::thinking(projected.replace("公开思考预览", "修改后的预览"), None),
            AiItem::thinking(
                projected.replace(reference, "abcdefghijklmnopqrstuvwxyzac"),
                None,
            ),
        ] {
            assert!(matches!(
                association(thinking.clone(), replay),
                TailAssociation { status, .. } if status == "no_match"
            ));
        }
    }

    fn long_user(tag: &str) -> AiItem {
        user(&format!("{tag} {}", "用户问题内容。".repeat(8)))
    }

    fn long_answer(tag: &str) -> AiItem {
        AiItem::output_text(format!("{tag} {}", "助手回答内容。".repeat(8)))
    }

    fn nested_sources() -> (TailIndex, Window, Window) {
        let first_user = long_user("first");
        let first_answer = long_answer("glm");
        let switch_user = long_user("switch");
        let switch_answer = long_answer("gpt");
        let resume_user = long_user("resume");
        let mut first = Window::capture(std::slice::from_ref(&first_user)).unwrap();
        assert!(first.append(Window::capture(std::slice::from_ref(&first_answer)).unwrap()));
        let mut switched = Window::capture(&[
            first_user.clone(),
            first_answer.clone(),
            switch_user.clone(),
        ])
        .unwrap();
        assert!(switched.append(Window::capture(std::slice::from_ref(&switch_answer)).unwrap()));
        let with_gpt = Window::capture(&[
            first_user.clone(),
            first_answer.clone(),
            switch_user,
            switch_answer,
            resume_user.clone(),
        ])
        .unwrap();
        let without_gpt = Window::capture(&[first_user, first_answer, resume_user]).unwrap();
        let mut index = TailIndex::default();
        index.insert(
            "run-first".into(),
            first,
            i64::MAX,
            "principal",
            "glm-first",
        );
        index.insert(
            "run-switch".into(),
            switched,
            i64::MAX,
            "principal",
            "gpt-switch",
        );
        (index, with_gpt, without_gpt)
    }

    fn candidates() -> Vec<(String, String)> {
        vec![
            ("run-first".into(), "glm-first".into()),
            ("run-switch".into(), "gpt-switch".into()),
        ]
    }

    #[test]
    fn nested_source_ending_later_is_the_later_turn() {
        let (index, with_gpt, _) = nested_sources();
        assert!(matches!(
            associate(&index, Some(&with_gpt), &candidates()),
            TailAssociation {
                status,
                source_interaction_id: Some(source),
                ..
            } if status == "inferred" && source == "gpt-switch"
        ));
    }

    #[test]
    fn omitting_the_switched_turn_keeps_the_earlier_source() {
        let (index, _, without_gpt) = nested_sources();
        assert!(matches!(
            associate(&index, Some(&without_gpt), &candidates()),
            TailAssociation {
                status,
                source_interaction_id: Some(source),
                ..
            } if status == "inferred" && source == "glm-first"
        ));
    }

    #[test]
    fn equal_length_independent_sources_stay_ambiguous() {
        let first_user = long_user("first");
        let first_answer = long_answer("glm");
        let resume_user = long_user("resume");
        let mut first = Window::capture(std::slice::from_ref(&first_user)).unwrap();
        assert!(first.append(Window::capture(std::slice::from_ref(&first_answer)).unwrap()));
        let duplicate = Window::capture(&[first_user.clone(), first_answer.clone()]).unwrap();
        let input = Window::capture(&[first_user, first_answer, resume_user]).unwrap();
        let mut index = TailIndex::default();
        index.insert(
            "run-a".into(),
            first,
            i64::MAX,
            "principal",
            "interaction-a",
        );
        index.insert(
            "run-b".into(),
            duplicate,
            i64::MAX,
            "principal",
            "interaction-b",
        );
        assert!(matches!(
            associate(
                &index,
                Some(&input),
                &[
                    ("run-a".into(), "interaction-a".into()),
                    ("run-b".into(), "interaction-b".into()),
                ]
            ),
            TailAssociation { status, candidate_count: 2, .. }
                if status == "ambiguous"
        ));
    }

    #[test]
    fn thinking_without_opaque_state_remains_an_unmatchable_boundary() {
        for thinking in [
            AiItem::thinking("未投影的原始思考", None),
            AiItem::thinking("<!--sh:invalid-->", None),
        ] {
            assert!(matches!(
                association(thinking.clone(), thinking),
                TailAssociation { status, .. } if status == "no_match"
            ));
        }
    }

    /// Source delivered `[reasoning, answer]` for `question`; input replays
    /// `question, replayed, answer` and then a new User turn.
    fn private_replay(replayed: AiItem) -> (Window, TailAssociation) {
        let question = long_user("confirm");
        let answer = long_answer("final");
        let mut old = Window::capture(std::slice::from_ref(&question)).unwrap();
        assert!(
            old.append(
                Window::capture(&[
                    AiItem::thinking("隐藏思考", Some("opaque-state-a".into())),
                    answer.clone(),
                ])
                .unwrap()
            )
        );
        let input = Window::capture(&[question, replayed, answer, long_user("next")]).unwrap();
        let mut index = TailIndex::default();
        index.insert(
            "final-run".into(),
            old.clone(),
            i64::MAX,
            "principal",
            "final-turn",
        );
        let event = associate(
            &index,
            Some(&input),
            &[("final-run".into(), "final-turn".into())],
        );
        (old, event)
    }

    #[test]
    fn replayed_opaque_reasoning_links_the_final_turn_without_retaining_it() {
        let (old, event) =
            private_replay(AiItem::thinking("隐藏思考", Some("opaque-state-a".into())));
        assert!(matches!(
            event,
            TailAssociation {
                status,
                source_interaction_id: Some(source),
                matched_units: 3,
                input_start: Some(0),
                ..
            } if status == "inferred" && source == "final-turn"
        ));
        assert!(old.units.iter().all(|unit| {
            unit.plain_user_text
                .as_deref()
                .is_none_or(|text| !text.contains("opaque-state-a") && !text.contains("隐藏思考"))
        }));
    }

    #[test]
    fn changed_opaque_reasoning_breaks_the_match() {
        let (_, event) =
            private_replay(AiItem::thinking("隐藏思考", Some("opaque-state-b".into())));
        assert!(matches!(
            event,
            TailAssociation { status, .. } if status == "no_match"
        ));
    }

    #[test]
    fn latest_ending_source_beats_a_longer_earlier_source() {
        // 压缩后旧来源仍完整保留且回答更长，但最近一轮在输入中结束得更晚。
        let old_user = long_user("old");
        let old_answer = AiItem::output_text(format!("old {}", "很长的旧回答。".repeat(80)));
        let recent_user = long_user("recent");
        let recent_answer = long_answer("recent");
        let mut old = Window::capture(std::slice::from_ref(&old_user)).unwrap();
        assert!(old.append(Window::capture(std::slice::from_ref(&old_answer)).unwrap()));
        let mut recent = Window::capture(std::slice::from_ref(&recent_user)).unwrap();
        assert!(recent.append(Window::capture(std::slice::from_ref(&recent_answer)).unwrap()));
        let input = Window::capture(&[
            long_user("compaction summary"),
            old_user,
            old_answer,
            recent_user,
            recent_answer,
            long_user("next"),
        ])
        .unwrap();
        let mut index = TailIndex::default();
        index.insert("run-old".into(), old, i64::MAX, "principal", "old-turn");
        index.insert(
            "run-recent".into(),
            recent,
            i64::MAX,
            "principal",
            "recent-turn",
        );
        assert!(matches!(
            associate(
                &index,
                Some(&input),
                &[
                    ("run-old".into(), "old-turn".into()),
                    ("run-recent".into(), "recent-turn".into()),
                ]
            ),
            TailAssociation {
                status,
                source_interaction_id: Some(source),
                input_start: Some(3),
                ..
            } if status == "inferred" && source == "recent-turn"
        ));
    }

    fn bulky(tag: &str, bytes: usize) -> AiItem {
        user(&format!("{tag} {}", "a".repeat(bytes)))
    }

    #[test]
    fn oversized_received_history_keeps_newest_suffix() {
        let prefix = bulky("old", 280_000);
        let question = long_user("keep");
        let answer = long_answer("keep");
        let captured = Window::capture(&[
            prefix.clone(),
            bulky("older", 280_000),
            question.clone(),
            answer.clone(),
        ])
        .unwrap();
        let expected = Window::capture(&[question, answer]).unwrap();
        assert_eq!(captured.last_hash_hex(), expected.last_hash_hex());
        assert!(captured.units.len() < 4);
        assert!(captured.units.len() >= expected.units.len());
        assert!(Window::capture(&[bulky("too-big", MAX_WINDOW_BYTES)]).is_none());
    }

    #[test]
    fn joined_text_overflow_keeps_newest_suffix_without_prefix_proof() {
        let mut oversized = user("");
        oversized.content = MessageContent::Blocks(vec![
            ContentBlock::Text {
                text: "a".repeat(MAX_WINDOW_BYTES / 2).into(),
                cache_control: None,
            },
            ContentBlock::Text {
                text: "b".repeat(MAX_WINDOW_BYTES / 2 + 1).into(),
                cache_control: None,
            },
        ]);
        let newest = long_user("newest");
        let suffix = Window::capture_received_input(std::slice::from_ref(&newest)).unwrap();
        let captured = Window::capture_received_input(&[oversized, newest]).unwrap();
        assert_eq!(captured.unit_hash_hexes(), suffix.unit_hash_hexes());
        assert!(!captured.complete);
        assert!(!suffix.is_received_prefix_with_only_new_users(&captured));
    }

    #[test]
    fn oversized_text_with_private_controls_preserves_boundary_and_budget() {
        let mut hidden = user(&"secret".repeat(MAX_WINDOW_BYTES / 6 + 1));
        hidden.meta = Some(Box::new(
            serde_json::json!({
                "__open_responses_item_fields": {"signature": "protected"},
            })
            .into(),
        ));
        let metadata_boundary =
            Window::capture_received_input(std::slice::from_ref(&hidden)).unwrap();
        assert!(metadata_boundary.complete);
        assert!(metadata_boundary.retained_bytes() <= MAX_WINDOW_BYTES);
        assert!(metadata_boundary.received_items.is_none());

        let mut mixed = AiItem::thinking("private reasoning", Some("protected".into()));
        let MessageContent::Blocks(blocks) = &mut mixed.content else {
            unreachable!("thinking is a block");
        };
        blocks.insert(
            0,
            ContentBlock::Text {
                text: "a".repeat(MAX_WINDOW_BYTES + 1).into(),
                cache_control: None,
            },
        );
        let mixed_boundary = Window::capture(&[mixed]).unwrap();
        assert!(!mixed_boundary.complete);
        assert!(mixed_boundary.retained_bytes() <= MAX_WINDOW_BYTES);
        assert!(mixed_boundary.units.iter().all(|unit| {
            unit.plain_user_text
                .as_deref()
                .is_none_or(|text| !text.contains("private reasoning"))
        }));
    }

    #[test]
    fn unit_count_overflow_keeps_the_last_max_units() {
        let items: Vec<_> = (0..=MAX_UNITS)
            .map(|index| user(&format!("turn-{index}")))
            .collect();
        let captured = Window::capture(&items).unwrap();
        assert_eq!(captured.units.len(), MAX_UNITS);
        assert_eq!(
            captured.last_hash_hex(),
            Window::capture(std::slice::from_ref(items.last().unwrap()))
                .unwrap()
                .last_hash_hex()
        );
    }

    #[test]
    fn append_drops_oldest_units_to_keep_delivered_output() {
        let items: Vec<_> = (0..MAX_UNITS)
            .map(|index| user(&format!("prefix-{index}")))
            .collect();
        let mut window = Window::capture(&items).unwrap();
        assert_eq!(window.units.len(), MAX_UNITS);
        let output = Window::capture(&[long_answer("out")]).unwrap();
        let out_hash = output.last_hash_hex();
        assert!(window.append(output));
        assert_eq!(window.last_hash_hex(), out_hash);
        assert_eq!(window.units.len(), MAX_UNITS);
    }

    #[test]
    fn compacted_resume_matches_source_indexed_from_oversized_history() {
        let prefix = bulky("dropped", 280_000);
        let question = long_user("retained");
        let answer = long_answer("retained");
        let mut source = Window::capture(&[
            prefix,
            bulky("also-dropped", 280_000),
            question.clone(),
            answer.clone(),
        ])
        .unwrap();
        assert!(source.append(Window::capture(&[long_answer("final")]).unwrap()));
        let input = Window::capture(&[
            long_user("summary of earlier turns"),
            question,
            answer,
            long_answer("final"),
            long_user("resume after compaction"),
        ])
        .unwrap();
        let mut index = TailIndex::default();
        index.insert(
            "source-run".into(),
            source,
            i64::MAX,
            "principal",
            "source-interaction",
        );
        assert!(matches!(
            associate(
                &index,
                Some(&input),
                &[("source-run".into(), "source-interaction".into())]
            ),
            TailAssociation {
                status,
                source_interaction_id: Some(source),
                ..
            } if status == "inferred" && source == "source-interaction"
        ));
    }

    #[test]
    fn pending_tools_survive_suffix_capture() {
        let call = AiItem::function_call(stravia_runtime_contract::protocol::ir::ToolCall {
            id: "call-tail".into(),
            name: "probe".into(),
            arguments: "{}".into(),
        });
        let window = Window::capture(&[
            bulky("old", 280_000),
            bulky("older", 280_000),
            long_user("tool"),
            call,
        ])
        .unwrap();
        assert_eq!(
            window.pending_tool_ids().as_deref(),
            Some(["call-tail".to_owned()].as_slice())
        );
    }

    #[test]
    fn diagnostic_tail_tolerates_trimmed_trailing_whitespace_without_weakening_received_proof() {
        let question = long_user("trim");
        let delivered = AiItem::output_text(format!("{}\n\n", "助手回复内容。".repeat(16)));
        let trimmed = AiItem::output_text("助手回复内容。".repeat(16));
        let source = Window::capture_delivered(
            std::slice::from_ref(&question),
            std::slice::from_ref(&delivered),
        )
        .unwrap();
        let input =
            Window::capture(&[question.clone(), trimmed.clone(), long_user("next")]).unwrap();
        let mut index = TailIndex::default();
        index.insert("run-1".into(), source, i64::MAX, "principal", "int-1");
        assert!(matches!(
            associate(&index, Some(&input), &[("run-1".into(), "int-1".into())]),
            TailAssociation {
                status,
                source_interaction_id: Some(source),
                ..
            } if status == "inferred" && source == "int-1"
        ));

        // Strict received-item prefix proof remains byte-exact.
        let old_received =
            Window::capture_received_input(&[AiItem::output_text("exact\n")]).unwrap();
        let new_received =
            Window::capture_received_input(&[AiItem::output_text("exact"), user("next")]).unwrap();
        assert!(!old_received.is_received_prefix_with_only_new_users(&new_received));
    }

    #[test]
    fn omitted_reasoning_in_client_replay_links_regular_and_tool_turns() {
        let reference = "abcdefghijklmnopqrstuvwxyzab";
        let projected = format!(
            "{}{}",
            crate::history_marker::render_preview_projection_span(reference, 0, "隐藏思维"),
            crate::history_marker::render_history_marker_reference(reference),
        );
        let question = long_user("tool-turn");
        let call = AiItem::function_call(stravia_runtime_contract::protocol::ir::ToolCall {
            id: "call-1".into(),
            name: "search".into(),
            arguments: r#"{"q":"vultr dmit"}"#.into(),
        });
        let result = AiItem::function_call_output("call-1", serde_json::json!({"ok": true}));
        let answer = long_answer("final-after-tool");
        let source = Window::capture_delivered(
            &[question.clone(), call.clone(), result.clone()],
            &[
                AiItem::thinking(projected, None),
                AiItem::thinking("隐藏思考", Some("opaque-sig".into())),
                answer.clone(),
            ],
        )
        .unwrap();
        // Client replays tool history and final answer but drops `reasoning_content`.
        let input =
            Window::capture(&[question, call, result, answer, long_user("follow-up")]).unwrap();
        let mut index = TailIndex::default();
        index.insert("run-tool".into(), source, i64::MAX, "principal", "int-tool");
        assert!(matches!(
            associate(
                &index,
                Some(&input),
                &[("run-tool".into(), "int-tool".into())]
            ),
            TailAssociation {
                status,
                source_interaction_id: Some(source),
                ..
            } if status == "inferred" && source == "int-tool"
        ));
    }

    #[test]
    fn stripped_per_turn_user_context_matches_only_unique_long_answers() {
        let injected_user = user(
            "介绍一下 Vultr 和 DMIT\n\n<studio_task_plan_context>\nCurrent turn context_id=\"abc\"\n</studio_task_plan_context>",
        );
        let stripped_user = user("介绍一下 Vultr 和 DMIT");
        let long_reply = AiItem::output_text(
            "Vultr 节点覆盖广、按小时计费灵活；DMIT 专注 CN2 GIA 等高质量回程线路。".repeat(6),
        );
        assert!(long_reply.output_text_ref().unwrap().len() >= MIN_MATCH_BYTES);

        let source = Window::capture_delivered(
            std::slice::from_ref(&injected_user),
            std::slice::from_ref(&long_reply),
        )
        .unwrap();
        let input = Window::capture(&[
            stripped_user.clone(),
            long_reply.clone(),
            user("哪家更适合建站？\n\n<studio_task_plan_context>"),
        ])
        .unwrap();
        let mut index = TailIndex::default();
        index.insert("run-long".into(), source, i64::MAX, "principal", "int-long");
        assert!(matches!(
            associate(
                &index,
                Some(&input),
                &[("run-long".into(), "int-long".into())]
            ),
            TailAssociation {
                status,
                source_interaction_id: Some(source),
                matched_units: 2,
                input_start: Some(0),
                ..
            } if status == "inferred" && source == "int-long"
        ));

        // Short answer without marker MUST NOT match when user context was stripped.
        let short_reply = AiItem::output_text("你好！有什么我可以帮你的？");
        let short_source = Window::capture_delivered(
            &[user(
                "你好\n\n<studio_task_plan_context>\nctx\n</studio_task_plan_context>",
            )],
            std::slice::from_ref(&short_reply),
        )
        .unwrap();
        let short_input = Window::capture(&[user("你好"), short_reply, user("hello")]).unwrap();
        let mut short_index = TailIndex::default();
        short_index.insert(
            "run-short".into(),
            short_source,
            i64::MAX,
            "principal",
            "int-short",
        );
        assert!(matches!(
            associate(
                &short_index,
                Some(&short_input),
                &[("run-short".into(), "int-short".into())]
            ),
            TailAssociation { status, .. } if status == "no_match"
        ));

        // Exact user match at the same end beats a prefix-stripped user fallback.
        let exact_source = Window::capture_delivered(
            std::slice::from_ref(&stripped_user),
            std::slice::from_ref(&long_reply),
        )
        .unwrap();
        index.insert(
            "run-exact".into(),
            exact_source,
            i64::MAX,
            "principal",
            "int-exact",
        );
        assert!(matches!(
            associate(
                &index,
                Some(&input),
                &[
                    ("run-long".into(), "int-long".into()),
                    ("run-exact".into(), "int-exact".into()),
                ]
            ),
            TailAssociation {
                status,
                source_interaction_id: Some(source),
                ..
            } if status == "inferred" && source == "int-exact"
        ));
    }

    #[test]
    fn assistant_only_window_inserts_into_tail_index_without_underflow() {
        let reply = long_answer("assistant-only-window");
        let source =
            Window::capture_delivered::<AiItem, AiItem>(&[], std::slice::from_ref(&reply)).unwrap();
        let mut index = TailIndex::default();
        index.insert(
            "run-assistant-only".into(),
            source,
            i64::MAX,
            "principal",
            "int-assistant-only",
        );

        assert!(index.window("run-assistant-only").is_some());
        let input = Window::capture(&[reply, long_user("follow-up")]).unwrap();
        assert_eq!(
            index.fingerprint_runs(&input, "principal"),
            vec!["run-assistant-only".to_owned()]
        );
    }
}
