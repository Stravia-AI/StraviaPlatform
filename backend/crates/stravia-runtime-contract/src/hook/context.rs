use std::collections::{HashMap, HashSet};

use crate::protocol::ir::canonical::{Blake3Writer, blake3_slices, hash_hex, json_insertion_order};
const ITEM_DOMAIN: &[u8] = b"stravia-context-item-v1\0";
use crate::protocol::ir::{
    AiItem, AiRequest, CacheControl, ContentBlock, MessageContent, Role, ToolCall,
    ToolResultContentKind,
};
use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct ContextItemId(String);

impl ContextItemId {
    pub fn new() -> Self {
        Self(crate::identifier::new_id())
    }

    pub fn as_str(&self) -> &str {
        &self.0
    }

    // 只在 normalized_context_items 内部使用；index_items 会在发布前分配稳定 ID。
    fn pending() -> Self {
        Self(String::new())
    }

    fn original_digest(canonical: &[u8], occurrence: usize) -> [u8; 32] {
        blake3_slices(&[ITEM_DOMAIN, canonical, &(occurrence as u64).to_be_bytes()])
    }
}

impl Default for ContextItemId {
    fn default() -> Self {
        Self::new()
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum ContextCompleteness {
    Full,
    Partial { opaque_refs: Vec<OpaqueContextRef> },
}

impl ContextCompleteness {
    pub fn from_request(request: &AiRequest) -> Self {
        let mut opaque_refs = Vec::new();
        for tool in &request.parameters.native_tools {
            if let crate::protocol::ir::NativeTool::CodeExecution(tool) = tool
                && let Some(container) = &tool.container
            {
                opaque_refs.push(OpaqueContextRef {
                    namespace: "code_execution.container".into(),
                    value: container.clone(),
                });
            }
        }
        if opaque_refs.is_empty() {
            Self::Full
        } else {
            Self::Partial { opaque_refs }
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct OpaqueContextRef {
    pub namespace: String,
    pub value: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub enum ContextItem {
    Message {
        id: ContextItemId,
        message: AiItem,
    },
    Reasoning {
        id: ContextItemId,
        role: Role,
        text: String,
        signature: Option<String>,
        meta: Option<Box<crate::protocol::ir::AiItemMetadata>>,
    },
    ToolCall {
        id: ContextItemId,
        role: Role,
        call: ToolCall,
        cache_control: Option<CacheControl>,
        meta: Option<Box<crate::protocol::ir::AiItemMetadata>>,
    },
    ToolResult {
        id: ContextItemId,
        role: Role,
        tool_use_id: crate::protocol::ir::ToolCallId,
        content: serde_json::Value,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        content_kind: Option<ToolResultContentKind>,
        is_error: Option<bool>,
        cache_control: Option<CacheControl>,
        meta: Option<Box<crate::protocol::ir::AiItemMetadata>>,
    },
}

impl ContextItem {
    pub fn message(message: AiItem) -> Self {
        Self::Message {
            id: ContextItemId::new(),
            message,
        }
    }
    pub fn id(&self) -> &ContextItemId {
        match self {
            Self::Message { id, .. }
            | Self::Reasoning { id, .. }
            | Self::ToolCall { id, .. }
            | Self::ToolResult { id, .. } => id,
        }
    }

    fn id_mut(&mut self) -> &mut ContextItemId {
        match self {
            Self::Message { id, .. }
            | Self::Reasoning { id, .. }
            | Self::ToolCall { id, .. }
            | Self::ToolResult { id, .. } => id,
        }
    }

    // 只对完整匹配的纯文本走快捷路径；新增字段会迫使这里重新审查。
    fn plain_text(&self) -> Option<(Role, &str)> {
        match self {
            Self::Message {
                message:
                    AiItem {
                        role,
                        content: MessageContent::Text(text),
                        tool_calls: None,
                        tool_call_id: None,
                        meta: None,
                    },
                ..
            } => Some((*role, text)),
            _ => None,
        }
    }

    fn write_canonical(&self, bytes: &mut Vec<u8>) {
        // checkpoint 和 span 在正文前写长度，复用同一份序列化结果计算 ID 与重复项。
        bytes.clear();
        self.serialize_canonical(bytes);
    }

    fn first_digest(&self) -> [u8; 32] {
        let mut hasher = blake3::Hasher::new();
        hasher.update(ITEM_DOMAIN);
        self.serialize_canonical(Blake3Writer::new(&mut hasher));
        hasher.update(&0u64.to_be_bytes());
        hasher.finalize().into()
    }

    fn serialize_canonical(&self, writer: impl std::io::Write) {
        // Value 会递归排序对象。常见形状按键序借用；复杂消息、缓存指令和元数据
        // 的嵌套对象不能直接按 IR 声明顺序写出，保留原投影。
        #[derive(Serialize)]
        struct Text<'a> {
            content: &'a str,
            role: Role,
        }
        #[derive(Serialize)]
        struct Call<'a> {
            arguments: &'a str,
            #[serde(skip_serializing_if = "Option::is_none")]
            format: Option<&'a crate::protocol::ir::ToolArgumentsFormat>,
            id: &'a str,
            name: &'a str,
        }
        #[derive(Serialize)]
        #[serde(untagged)]
        enum Canonical<'a> {
            Message {
                message: Text<'a>,
                r#type: &'static str,
            },
            Reasoning {
                meta: (),
                role: Role,
                signature: &'a Option<String>,
                text: &'a str,
                r#type: &'static str,
            },
            ToolCall {
                cache_control: (),
                call: Call<'a>,
                meta: (),
                role: Role,
                r#type: &'static str,
            },
            ToolResult {
                cache_control: (),
                content: &'a serde_json::Value,
                is_error: Option<bool>,
                meta: (),
                role: Role,
                tool_use_id: &'a str,
                r#type: &'static str,
            },
        }
        let borrowed = match self {
            Self::Message { .. } => self.plain_text().map(|(role, content)| Canonical::Message {
                message: Text { content, role },
                r#type: "message",
            }),
            Self::Reasoning {
                role,
                text,
                signature,
                meta: None,
                ..
            } => Some(Canonical::Reasoning {
                meta: (),
                role: *role,
                signature,
                text,
                r#type: "reasoning",
            }),
            Self::ToolCall {
                role,
                call,
                cache_control: None,
                meta: None,
                ..
            } => Some(Canonical::ToolCall {
                cache_control: (),
                call: Call {
                    arguments: &call.arguments,
                    format: (!call.format.is_json()).then_some(&call.format),
                    id: &call.id,
                    name: &call.name,
                },
                meta: (),
                role: *role,
                r#type: "tool_call",
            }),
            Self::ToolResult {
                role,
                tool_use_id,
                content,
                is_error,
                cache_control: None,
                meta: None,
                ..
            } => Some(Canonical::ToolResult {
                cache_control: (),
                content,
                is_error: *is_error,
                meta: (),
                role: *role,
                tool_use_id,
                r#type: "tool_result",
            }),
            _ => None,
        };
        if let Some(value) = borrowed
            && !json_insertion_order()
        {
            serde_json::to_writer(writer, &value)
        } else {
            serde_json::to_writer(writer, &self.canonical_value())
        }
        .expect("ContextItem serialization is infallible")
    }

    fn canonical_value(&self) -> serde_json::Value {
        match self {
            Self::Message { message, .. } => serde_json::json!({
                "type": "message",
                "message": message,
            }),
            Self::Reasoning {
                role,
                text,
                signature,
                meta,
                ..
            } => serde_json::json!({
                "type": "reasoning",
                "role": role,
                "text": text,
                "signature": signature,
                "meta": meta,
            }),
            Self::ToolCall {
                role,
                call,
                cache_control,
                meta,
                ..
            } => serde_json::json!({
                "type": "tool_call",
                "role": role,
                "call": call,
                "cache_control": cache_control,
                "meta": meta,
            }),
            Self::ToolResult {
                role,
                tool_use_id,
                content,
                is_error,
                cache_control,
                meta,
                ..
            } => serde_json::json!({
                "type": "tool_result",
                "role": role,
                "tool_use_id": tool_use_id,
                "content": content,
                "is_error": is_error,
                "cache_control": cache_control,
                "meta": meta,
            }),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ContextCheckpoint {
    pub after: Option<ContextItemId>,
    pub digest: String,
}

#[derive(Debug, Clone)]
pub struct ContextSnapshot {
    pub system: Option<String>,
    pub items: Vec<ContextItem>,
    pub completeness: ContextCompleteness,
    pub checkpoints: Vec<ContextCheckpoint>,
}

#[derive(Debug, Clone)]
pub struct ReplaceContextSpan {
    pub start: ContextItemId,
    pub end: ContextItemId,
    pub replacement: Vec<ContextItem>,
}

#[derive(Debug, thiserror::Error, PartialEq, Eq)]
pub enum ContextPatchError {
    #[error("context item not found: {0}")]
    ItemNotFound(String),
    #[error("context span start follows end")]
    ReversedSpan,
    #[error("context replacement spans overlap")]
    OverlappingSpans,
    #[error("replacement contains duplicate context item id")]
    DuplicateReplacementId,
}

fn normalized_context_items(messages: &[AiItem]) -> Vec<ContextItem> {
    let mut items = Vec::with_capacity(messages.len());
    for message in messages {
        if message.role == Role::Tool
            && message.tool_call_id.is_some()
            && let MessageContent::Blocks(blocks) = &message.content
            && blocks.iter().any(|block| !block.is_tool_result())
        {
            // 绑定同一次调用的业务 JSON 和附件必须一起重写，不能拆成重复工具结果。
            items.push(ContextItem::Message {
                id: ContextItemId::pending(),
                message: message.clone(),
            });
            continue;
        }
        let first_item = items.len();
        let mut message_meta = message.meta.clone();
        let mut seen_tool_calls = HashSet::new();
        match &message.content {
            MessageContent::Text(text)
                if message.role == Role::Tool && message.tool_call_id.is_some() =>
            {
                items.push(ContextItem::ToolResult {
                    id: ContextItemId::pending(),
                    role: message.role,
                    tool_use_id: message.tool_call_id.clone().unwrap_or_default(),
                    content: serde_json::Value::String(text.as_ref().clone()),
                    content_kind: message
                        .meta
                        .as_ref()
                        .and_then(|meta| {
                            meta.get(crate::protocol::ir::TOOL_RESULT_CONTENT_KIND_META)
                        })
                        .and_then(serde_json::Value::as_str)
                        .and_then(|kind| match kind {
                            "json" => Some(ToolResultContentKind::Json),
                            "content_blocks" => Some(ToolResultContentKind::ContentBlocks),
                            _ => None,
                        }),
                    is_error: None,
                    cache_control: None,
                    meta: message_meta.take(),
                });
            }
            MessageContent::Text(text) => {
                if !text.is_empty() || message.tool_calls.as_ref().is_none_or(Vec::is_empty) {
                    let mut plain = message.clone();
                    plain.tool_calls = None;
                    plain.meta = message_meta.take();
                    items.push(ContextItem::Message {
                        id: ContextItemId::pending(),
                        message: plain,
                    });
                }
            }
            MessageContent::Blocks(blocks) => {
                let mut residual = Vec::new();
                for block in blocks {
                    let semantic = match block {
                        ContentBlock::Thinking {
                            thinking,
                            signature,
                        } => Some(ContextItem::Reasoning {
                            id: ContextItemId::pending(),
                            role: message.role,
                            text: thinking.clone(),
                            signature: signature.clone(),
                            meta: None,
                        }),
                        ContentBlock::ToolUse {
                            id,
                            name,
                            input,
                            cache_control,
                        } => {
                            seen_tool_calls.insert(id.clone());
                            Some(ContextItem::ToolCall {
                                id: ContextItemId::pending(),
                                role: message.role,
                                call: ToolCall::json(
                                    id.clone(),
                                    name.clone(),
                                    serde_json::to_string(input)
                                        .expect("JSON value serialization is infallible"),
                                ),
                                cache_control: cache_control.clone(),
                                meta: None,
                            })
                        }
                        ContentBlock::ToolResult {
                            tool_use_id,
                            content,
                            content_kind,
                            is_error,
                            cache_control,
                        } => Some(ContextItem::ToolResult {
                            id: ContextItemId::pending(),
                            role: message.role,
                            tool_use_id: tool_use_id.clone(),
                            content: content.clone(),
                            content_kind: *content_kind,
                            is_error: *is_error,
                            cache_control: cache_control.clone(),
                            meta: None,
                        }),
                        _ => None,
                    };
                    if let Some(mut semantic) = semantic {
                        push_message_segment(
                            &mut items,
                            message,
                            std::mem::take(&mut residual),
                            &mut message_meta,
                        );
                        match &mut semantic {
                            ContextItem::Reasoning { meta, .. }
                            | ContextItem::ToolCall { meta, .. }
                            | ContextItem::ToolResult { meta, .. } => {
                                *meta = message_meta.take();
                            }
                            ContextItem::Message { .. } => unreachable!(),
                        }
                        items.push(semantic);
                    } else {
                        residual.push(block.clone());
                    }
                }
                push_message_segment(&mut items, message, residual, &mut message_meta);
            }
        }
        for call in message.tool_calls.iter().flatten() {
            if seen_tool_calls.insert(call.id.clone()) {
                items.push(ContextItem::ToolCall {
                    id: ContextItemId::pending(),
                    role: message.role,
                    call: call.clone(),
                    cache_control: None,
                    meta: message_meta.take(),
                });
            }
        }
        if items.len() == first_item {
            items.push(ContextItem::Message {
                id: ContextItemId::pending(),
                message: message.clone(),
            });
        }
    }
    items
}

fn push_message_segment(
    items: &mut Vec<ContextItem>,
    source: &AiItem,
    blocks: Vec<ContentBlock>,
    message_meta: &mut Option<Box<crate::protocol::ir::AiItemMetadata>>,
) {
    if blocks.is_empty() {
        return;
    }
    let mut message = source.clone();
    message.content = MessageContent::Blocks(blocks);
    message.tool_calls = None;
    message.meta = message_meta.take();
    items.push(ContextItem::Message {
        id: ContextItemId::pending(),
        message,
    });
}

#[derive(Default)]
struct Occurrences<'a> {
    previous: Vec<&'a ContextItemId>,
    seen: usize,
}

impl ContextSnapshot {
    /// 按规范内容和出现次序生成稳定条目 ID，并为每个前缀生成检查点。
    pub fn from_request(request: &AiRequest, completeness: ContextCompleteness) -> Self {
        let mut snapshot = Self {
            system: request.instructions.clone(),
            items: normalized_context_items(&request.items),
            completeness,
            checkpoints: Vec::new(),
        };
        snapshot.index_items(Some(&[]));
        snapshot
    }

    pub fn checkpoint_after(&self, id: &ContextItemId) -> Option<&ContextCheckpoint> {
        self.checkpoints
            .iter()
            .find(|checkpoint| checkpoint.after.as_ref() == Some(id))
    }

    pub fn fingerprint(&self) -> String {
        self.checkpoints
            .last()
            .map(|checkpoint| checkpoint.digest.clone())
            .unwrap_or_else(|| initial_digest(self.system.as_deref()))
    }

    /// 返回含两端的有序内容指纹；任一 ID 不存在或顺序颠倒时返回定位错误。
    pub fn span_fingerprint(
        &self,
        start: &ContextItemId,
        end: &ContextItemId,
    ) -> Result<String, ContextPatchError> {
        let (start, end) = self.resolve_span(start, end)?;
        let mut hasher = blake3::Hasher::new();
        hasher.update(b"stravia-context-span-v1\0");
        let mut canonical = Vec::new();
        for item in &self.items[start..=end] {
            item.write_canonical(&mut canonical);
            hasher.update(&(canonical.len() as u64).to_be_bytes());
            hasher.update(&canonical);
        }
        Ok(hash_hex(&hasher.finalize().into()))
    }

    /// 原子替换不重叠的区间并保留替换项 ID。位置无效、区间重叠或 ID 重复时不修改快照。
    pub fn apply_rewrites(
        &mut self,
        rewrites: &[ReplaceContextSpan],
    ) -> Result<(), ContextPatchError> {
        if rewrites.is_empty() {
            return Ok(());
        }

        let mut resolved = Vec::with_capacity(rewrites.len());
        for rewrite in rewrites {
            let (start, end) = self.resolve_span(&rewrite.start, &rewrite.end)?;
            resolved.push((start, end, rewrite));
        }
        resolved.sort_by_key(|(start, _, _)| *start);
        if resolved.windows(2).any(|pair| pair[1].0 <= pair[0].1) {
            return Err(ContextPatchError::OverlappingSpans);
        }

        let original_ids: HashSet<ContextItemId> =
            self.items.iter().map(|item| item.id().clone()).collect();
        let mut replacement_ids = HashSet::new();
        for (_, _, rewrite) in &resolved {
            for item in &rewrite.replacement {
                if original_ids.contains(item.id()) || !replacement_ids.insert(item.id().clone()) {
                    return Err(ContextPatchError::DuplicateReplacementId);
                }
            }
        }

        let mut next = self.items.clone();
        for (start, end, rewrite) in resolved.into_iter().rev() {
            next.splice(start..=end, rewrite.replacement.clone());
        }
        self.items = next;
        self.index_items(None);
        Ok(())
    }

    /// 用请求重建快照；相同规范内容的第 n 次出现沿用原先第 n 个 ID，包括 Hook 指定的 ID。
    pub fn update_from_request(&mut self, request: &AiRequest, completeness: ContextCompleteness) {
        let previous = std::mem::replace(&mut self.items, normalized_context_items(&request.items));
        self.system.clone_from(&request.instructions);
        self.completeness = completeness;
        self.index_items(Some(&previous));
    }

    pub fn write_to_request(&self, request: &mut AiRequest) {
        request.instructions = self.system.clone();
        request.items = self
            .items
            .iter()
            .map(|item| match item {
                ContextItem::Message { message, .. } => message.clone(),
                ContextItem::Reasoning {
                    role,
                    text,
                    signature,
                    meta,
                    ..
                } => AiItem {
                    role: *role,
                    content: MessageContent::Blocks(vec![ContentBlock::Thinking {
                        thinking: text.clone(),
                        signature: signature.clone(),
                    }]),
                    tool_calls: None,
                    tool_call_id: None,
                    meta: meta.clone(),
                },
                ContextItem::ToolCall {
                    role,
                    call,
                    cache_control,
                    meta,
                    ..
                } => AiItem {
                    role: *role,
                    content: MessageContent::Blocks(vec![ContentBlock::ToolUse {
                        id: call.id.clone(),
                        name: call.name.clone(),
                        input: if call.format.is_plain_text() {
                            serde_json::Value::String(call.arguments.clone())
                        } else {
                            serde_json::from_str(&call.arguments).unwrap_or_else(|_| {
                                serde_json::Value::String(call.arguments.clone())
                            })
                        },
                        cache_control: cache_control.clone(),
                    }]),
                    tool_calls: Some(vec![call.clone()]),
                    tool_call_id: None,
                    meta: meta.clone(),
                },
                ContextItem::ToolResult {
                    role,
                    tool_use_id,
                    content,
                    content_kind,
                    is_error,
                    cache_control,
                    meta,
                    ..
                } => AiItem {
                    role: *role,
                    content: MessageContent::Blocks(vec![ContentBlock::ToolResult {
                        tool_use_id: tool_use_id.clone(),
                        content: content.clone(),
                        content_kind: *content_kind,
                        is_error: *is_error,
                        cache_control: cache_control.clone(),
                    }]),
                    tool_calls: None,
                    tool_call_id: Some(tool_use_id.clone()),
                    meta: meta.clone(),
                },
            })
            .collect();
    }

    fn resolve_span(
        &self,
        start: &ContextItemId,
        end: &ContextItemId,
    ) -> Result<(usize, usize), ContextPatchError> {
        let start_index = self
            .items
            .iter()
            .position(|item| item.id() == start)
            .ok_or_else(|| ContextPatchError::ItemNotFound(start.as_str().to_string()))?;
        let end_index = self
            .items
            .iter()
            .position(|item| item.id() == end)
            .ok_or_else(|| ContextPatchError::ItemNotFound(end.as_str().to_string()))?;
        if start_index > end_index {
            return Err(ContextPatchError::ReversedSpan);
        }
        Ok((start_index, end_index))
    }

    // 来自请求的条目按出现次序分配 ID；应用改写后（None）必须保留调用方指定的 ID。
    fn index_items(&mut self, previous: Option<&[ContextItem]>) {
        let mut canonical = Vec::new();
        let old = previous.unwrap_or_default();
        let common = self
            .items
            .iter()
            .zip(old)
            .take_while(|(item, prior)| {
                item.plain_text()
                    .is_some_and(|text| Some(text) == prior.plain_text())
            })
            .count();
        // 只索引分叉点后的旧条目。倒序压栈，正序消费；前缀仍计入新增重复项的序号。
        let mut occurrences = HashMap::<[u8; 32], Occurrences<'_>>::new();
        if common < self.items.len() {
            for item in old[common..].iter().rev() {
                let key = item.first_digest();
                occurrences.entry(key).or_default().previous.push(item.id());
            }
        }
        let common_prefix = &old[..common];
        let needs_occurrences = previous.is_some() && common < self.items.len();
        self.checkpoints.clear();
        self.checkpoints.reserve(self.items.len());
        let initial = initial_digest(self.system.as_deref());
        // 工具轮之间常重复相同的短回复。只保留一个条目的规范帧和首次摘要，
        // 逐字节核对完整纯文本投影；序号与 checkpoint 仍按各自的域重新计算。
        let mut reply = Vec::new();
        let mut recent: Option<(usize, [u8; 32])> = None;
        for index in 0..self.items.len() {
            let (prior, rest) = self.items.split_at_mut(index);
            let item = &mut rest[0];
            let plain = item.plain_text();
            let (bytes, first) = if needs_occurrences
                && matches!(plain, Some((Role::Assistant, text)) if text.len() <= 512)
            {
                let digest = match recent {
                    Some((i, digest)) if prior[i].plain_text() == plain => digest,
                    _ => {
                        item.write_canonical(&mut reply);
                        ContextItemId::original_digest(&reply, 0)
                    }
                };
                recent = Some((index, digest));
                (&reply, Some(digest))
            } else {
                item.write_canonical(&mut canonical);
                (
                    &canonical,
                    needs_occurrences.then(|| ContextItemId::original_digest(&canonical, 0)),
                )
            };
            if let Some(previous_item) = common_prefix.get(index) {
                *item.id_mut() = previous_item.id().clone();
            }
            if let Some(first) = first {
                let group = occurrences.entry(first).or_default();
                if index >= common {
                    *item.id_mut() = if let Some(id) = group.previous.pop() {
                        id.clone()
                    } else {
                        let digest = if group.seen == 0 {
                            first
                        } else {
                            ContextItemId::original_digest(bytes, group.seen)
                        };
                        ContextItemId(crate::identifier::encode_digest(&digest))
                    };
                }
                group.seen += 1;
            }
            let prefix = self
                .checkpoints
                .last()
                .map_or(&initial, |last| &last.digest);
            let digest = blake3_slices(&[
                CHECKPOINT_DOMAIN,
                prefix.as_bytes(),
                &(bytes.len() as u64).to_be_bytes(),
                bytes,
            ]);
            self.checkpoints.push(ContextCheckpoint {
                after: Some(item.id().clone()),
                digest: hash_hex(&digest),
            });
        }
    }
}

const CHECKPOINT_DOMAIN: &[u8] = b"stravia-context-checkpoint-v1\0";

fn initial_digest(system: Option<&str>) -> String {
    hash_hex(&match system {
        None => blake3_slices(&[CHECKPOINT_DOMAIN, &[0]]),
        Some(system) => blake3_slices(&[
            CHECKPOINT_DOMAIN,
            &[1],
            &(system.len() as u64).to_be_bytes(),
            system.as_bytes(),
        ]),
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::protocol::ir::{MessageContent, Role};

    fn message(text: &str) -> AiItem {
        AiItem {
            role: Role::User,
            content: MessageContent::Text(std::sync::Arc::new(text.to_string())),
            tool_calls: None,
            tool_call_id: None,
            meta: None,
        }
    }

    fn request(count: usize) -> AiRequest {
        AiRequest::new(
            "model",
            (1..=count)
                .map(|index| message(&format!("m{index}")))
                .collect(),
        )
    }

    #[test]
    fn borrowed_context_bytes_and_occurrence_digests_match_value_projection() {
        let mut call = AiItem::output_text("a\n中");
        call.tool_calls = Some(vec![
            ToolCall::json("a", "lookup", "{}"),
            ToolCall::plain_text("b", "edit", "\"x\""),
        ]);
        let mut tagged = message("tagged");
        tagged.meta = Some(crate::protocol::ir::AiItemMetadata::boxed(
            serde_json::json!({"z":1,"id":"a"}),
        ));
        let items = normalized_context_items(&[
            call,
            AiItem::thinking("thought", Some("sig".into())),
            AiItem::function_call_output("a", serde_json::json!("answer")),
            tagged,
        ]);
        assert_eq!(items.len(), 6);
        for item in items {
            let expected = serde_json::to_vec(&item.canonical_value()).unwrap();
            let mut bytes = Vec::new();
            item.write_canonical(&mut bytes);
            assert_eq!(bytes, expected);
            assert_eq!(
                item.first_digest(),
                ContextItemId::original_digest(&expected, 0)
            );
        }
    }

    #[test]
    fn repeated_replies_keep_exact_occurrence_and_checkpoint_bytes() {
        let mut tagged = AiItem::output_text("a\n中");
        tagged.meta = Some(crate::protocol::ir::AiItemMetadata::boxed(
            serde_json::json!({"id":"x"}),
        ));
        let request = AiRequest::new(
            "model",
            vec![
                AiItem::output_text("a\n中"),
                message("a\n中"),
                tagged,
                AiItem::output_text("a\n中"),
                AiItem::output_text("b\n中"),
                AiItem::output_text("a\n中"),
                AiItem::output_text("x".repeat(513)),
            ],
        );
        let snapshot = ContextSnapshot::from_request(&request, ContextCompleteness::Full);
        let mut prefix = initial_digest(None);
        let mut seen = HashMap::new();
        for (item, checkpoint) in snapshot.items.iter().zip(&snapshot.checkpoints) {
            let bytes = serde_json::to_vec(&item.canonical_value()).unwrap();
            let occurrence = seen.entry(bytes.clone()).or_insert(0);
            let digest = ContextItemId::original_digest(&bytes, *occurrence);
            assert_eq!(
                item.id().as_str(),
                crate::identifier::encode_digest(&digest)
            );
            *occurrence += 1;
            prefix = hash_hex(&blake3_slices(&[
                CHECKPOINT_DOMAIN,
                prefix.as_bytes(),
                &(bytes.len() as u64).to_be_bytes(),
                &bytes,
            ]));
            assert_eq!(checkpoint.digest, prefix);
        }
    }

    #[test]
    fn matched_text_prefix_counts_duplicates_and_recomputes_checkpoints() {
        let mut request =
            AiRequest::new("model", vec![message(""), message("same"), message("tail")]);
        let mut snapshot = ContextSnapshot::from_request(&request, ContextCompleteness::Full);
        let initial = snapshot.fingerprint();
        request.instructions = Some("new system".into());
        snapshot.update_from_request(&request, ContextCompleteness::Full);
        assert_ne!(initial, snapshot.fingerprint());
        request.items.insert(2, message("same"));
        snapshot.update_from_request(&request, ContextCompleteness::Full);
        assert_ne!(snapshot.items[1].id(), snapshot.items[2].id());
        let fresh = ContextSnapshot::from_request(&request, ContextCompleteness::Full);
        assert_eq!(snapshot.checkpoints, fresh.checkpoints);
        request.items.truncate(1);
        snapshot.update_from_request(&request, ContextCompleteness::Full);
        assert_eq!(snapshot.checkpoints, fresh.checkpoints[..1]);
    }

    #[test]
    fn repeated_items_keep_occurrence_identity_across_request_updates() {
        let request = AiRequest::new("model", vec![message("same"), message("same")]);
        let mut snapshot = ContextSnapshot::from_request(&request, ContextCompleteness::Full);
        let first = snapshot.items[0].id().clone();
        let second = snapshot.items[1].id().clone();
        assert_ne!(first, second);
        let span = snapshot.span_fingerprint(&first, &second).unwrap();
        let updated = AiRequest::new(
            "model",
            vec![
                message("prefix"),
                message("same"),
                message("same"),
                message("same"),
            ],
        );

        snapshot.update_from_request(&updated, ContextCompleteness::Full);

        assert_eq!(snapshot.items[1].id(), &first);
        assert_eq!(snapshot.items[2].id(), &second);
        assert_ne!(snapshot.items[3].id(), &first);
        assert_ne!(snapshot.items[3].id(), &second);
        assert_eq!(snapshot.span_fingerprint(&first, &second).unwrap(), span);
    }

    #[test]
    fn repeated_replacements_keep_custom_ids_and_original_checkpoints() {
        let mut snapshot = ContextSnapshot::from_request(&request(1), ContextCompleteness::Full);
        let start = snapshot.items[0].id().clone();
        let replacement = ContextItem::message(message("相同\n输入"));
        let custom_id = replacement.id().clone();
        snapshot
            .apply_rewrites(&[ReplaceContextSpan {
                start: start.clone(),
                end: start,
                replacement: vec![replacement],
            }])
            .unwrap();
        let mut updated = AiRequest::new("model", vec![message("相同\n输入"); 2]);
        updated.instructions = Some("系统".into());
        snapshot.update_from_request(&updated, ContextCompleteness::Full);
        assert_eq!(snapshot.items[0].id(), &custom_id);
        let mut bytes = Vec::new();
        snapshot.items[0].write_canonical(&mut bytes);
        let mut prefix = blake3::Hasher::new();
        prefix.update(b"stravia-context-checkpoint-v1\0\x01");
        prefix.update(&6u64.to_be_bytes());
        prefix.update("系统".as_bytes());
        let mut prefix = hash_hex(&prefix.finalize().into());
        for (i, item) in snapshot.items.iter().enumerate() {
            let mut next = blake3::Hasher::new();
            next.update(b"stravia-context-checkpoint-v1\0");
            next.update(prefix.as_bytes());
            next.update(&(bytes.len() as u64).to_be_bytes());
            next.update(&bytes);
            prefix = hash_hex(&next.finalize().into());
            assert_eq!(snapshot.checkpoints[i].after.as_ref(), Some(item.id()));
            assert_eq!(snapshot.checkpoints[i].digest, prefix);
        }
        let mut second = blake3::Hasher::new();
        second.update(b"stravia-context-item-v1\0");
        second.update(&bytes);
        second.update(&1u64.to_be_bytes());
        assert_eq!(
            snapshot.items[1].id().as_str(),
            crate::identifier::encode_digest(&second.finalize().into())
        );
    }

    #[test]
    fn checkpoint_is_stable_when_only_the_suffix_grows() {
        let short = ContextSnapshot::from_request(&request(8), ContextCompleteness::Full);
        let long = ContextSnapshot::from_request(&request(10), ContextCompleteness::Full);

        let short_m7 = short.items[6].id();
        let long_m7 = long.items[6].id();
        assert!(crate::identifier::valid_digest_id(short_m7.as_str()));
        assert_eq!(short_m7, long_m7);
        assert_eq!(
            short.checkpoint_after(short_m7).unwrap().digest,
            long.checkpoint_after(long_m7).unwrap().digest
        );
    }

    #[test]
    fn replacement_is_atomic_and_rejects_overlapping_spans() {
        let mut snapshot = ContextSnapshot::from_request(&request(10), ContextCompleteness::Full);
        let original_ids: Vec<_> = snapshot
            .items
            .iter()
            .map(|item| item.id().clone())
            .collect();
        let replacement = ContextSnapshot::from_request(
            &AiRequest::new("model", vec![message("summary")]),
            ContextCompleteness::Full,
        )
        .items;

        let result = snapshot.apply_rewrites(&[
            ReplaceContextSpan {
                start: original_ids[2].clone(),
                end: original_ids[6].clone(),
                replacement: replacement.clone(),
            },
            ReplaceContextSpan {
                start: original_ids[5].clone(),
                end: original_ids[7].clone(),
                replacement,
            },
        ]);

        assert_eq!(result, Err(ContextPatchError::OverlappingSpans));
        assert_eq!(
            snapshot
                .items
                .iter()
                .map(|item| item.id())
                .collect::<Vec<_>>(),
            original_ids.iter().collect::<Vec<_>>()
        );
    }

    #[test]
    fn replacement_requires_the_complete_span() {
        let mut short = ContextSnapshot::from_request(&request(6), ContextCompleteness::Full);
        let long = ContextSnapshot::from_request(&request(10), ContextCompleteness::Full);
        let result = short.apply_rewrites(&[ReplaceContextSpan {
            start: long.items[2].id().clone(),
            end: long.items[6].id().clone(),
            replacement: Vec::new(),
        }]);

        assert_eq!(
            result,
            Err(ContextPatchError::ItemNotFound(
                long.items[6].id().as_str().to_string()
            ))
        );
    }

    #[test]
    fn replacement_cannot_reuse_an_existing_item_id() {
        let mut snapshot = ContextSnapshot::from_request(&request(2), ContextCompleteness::Full);
        let old_id = snapshot.items[0].id().clone();
        let replacement = snapshot.items[1].clone();
        let result = snapshot.apply_rewrites(&[ReplaceContextSpan {
            start: old_id.clone(),
            end: old_id,
            replacement: vec![replacement],
        }]);

        assert_eq!(result, Err(ContextPatchError::DuplicateReplacementId));
    }

    #[test]
    fn empty_and_missing_system_have_distinct_fingerprints() {
        let mut empty = request(1);
        empty.instructions = Some(String::new());
        let missing = request(1);

        assert_ne!(
            ContextSnapshot::from_request(&empty, ContextCompleteness::Full).fingerprint(),
            ContextSnapshot::from_request(&missing, ContextCompleteness::Full).fingerprint()
        );
    }
    #[test]
    fn update_reuses_ids_by_canonical_occurrence_after_insertion() {
        let original_request = request(3);
        let mut snapshot =
            ContextSnapshot::from_request(&original_request, ContextCompleteness::Full);
        let original_ids: Vec<_> = snapshot
            .items
            .iter()
            .map(|item| item.id().clone())
            .collect();

        let mut inserted_messages = vec![message("inserted")];
        inserted_messages.extend(original_request.items.clone());
        let updated = AiRequest::new("model", inserted_messages);
        snapshot.update_from_request(&updated, ContextCompleteness::Full);

        assert_eq!(snapshot.items[1].id(), &original_ids[0]);
        assert_eq!(snapshot.items[2].id(), &original_ids[1]);
        assert_eq!(snapshot.items[3].id(), &original_ids[2]);
    }
    #[test]
    fn tool_result_attachments_stay_bound_after_context_rewrite() {
        let result: AiItem = serde_json::from_value(serde_json::json!({
            "role":"tool", "tool_call_id":"read-1", "content":[
                {"type":"tool_result","tool_use_id":"read-1","content":{"receipt":"42"},"content_kind":"json"},
                {"type":"file","source":{"type":"base64","media_type":"application/pdf","data":"JVBERg=="},"media_type":"application/pdf"}
            ]
        })).unwrap();
        let original = AiRequest::new("model", vec![message("old prompt"), result.clone()]);
        let mut snapshot = ContextSnapshot::from_request(&original, ContextCompleteness::Full);
        let replacement = ContextSnapshot::from_request(
            &AiRequest::new("model", vec![message("new prompt")]),
            ContextCompleteness::Full,
        );
        snapshot
            .apply_rewrites(&[ReplaceContextSpan {
                start: snapshot.items[0].id().clone(),
                end: snapshot.items[0].id().clone(),
                replacement: replacement.items,
            }])
            .unwrap();
        let mut rebuilt = AiRequest::new("model", Vec::new());
        snapshot.write_to_request(&mut rebuilt);
        let tool_results: Vec<_> = rebuilt
            .items
            .iter()
            .filter(|item| item.role == Role::Tool)
            .collect();
        assert_eq!(tool_results.len(), 1);
        assert_eq!(
            serde_json::to_value(tool_results[0]).unwrap(),
            serde_json::to_value(result).unwrap()
        );
    }

    #[test]
    fn semantic_history_uses_typed_items_and_round_trips() {
        let call = ToolCall {
            id: "call-1".into(),
            name: "lookup".into(),
            arguments: r#"{"q":"rust"}"#.into(),
            format: Default::default(),
        };
        let assistant = AiItem {
            role: Role::Assistant,
            content: MessageContent::Blocks(vec![
                ContentBlock::Thinking {
                    thinking: "plan".into(),
                    signature: Some("sig".into()),
                },
                ContentBlock::Text {
                    text: "checking".to_owned().into(),
                    cache_control: None,
                },
                ContentBlock::ToolUse {
                    id: call.id.clone(),
                    name: call.name.clone(),
                    input: serde_json::json!({"q": "rust"}),
                    cache_control: None,
                },
            ]),
            tool_calls: Some(vec![call]),
            tool_call_id: None,
            meta: Some(crate::protocol::ir::AiItemMetadata::boxed(
                serde_json::json!({"source": "provider"}),
            )),
        };
        let tool_result = AiItem {
            role: Role::Tool,
            content: MessageContent::Blocks(vec![ContentBlock::ToolResult {
                tool_use_id: "call-1".into(),
                content: serde_json::json!({"answer": 42}),
                content_kind: Some(ToolResultContentKind::Json),
                is_error: Some(false),
                cache_control: None,
            }]),
            tool_calls: None,
            tool_call_id: Some("call-1".into()),
            meta: None,
        };
        let request = AiRequest::new("model", vec![assistant, tool_result]);
        let snapshot = ContextSnapshot::from_request(&request, ContextCompleteness::Full);

        assert!(matches!(snapshot.items[0], ContextItem::Reasoning { .. }));
        assert!(matches!(snapshot.items[1], ContextItem::Message { .. }));
        assert!(matches!(snapshot.items[2], ContextItem::ToolCall { .. }));
        assert!(matches!(snapshot.items[3], ContextItem::ToolResult { .. }));

        let mut rebuilt = AiRequest::new("model", Vec::new());
        snapshot.write_to_request(&mut rebuilt);
        let rebuilt_snapshot = ContextSnapshot::from_request(&rebuilt, ContextCompleteness::Full);
        assert_eq!(snapshot.items.len(), rebuilt_snapshot.items.len());
        let (mut original, mut round_trip) = (Vec::new(), Vec::new());
        for (before, after) in snapshot.items.iter().zip(&rebuilt_snapshot.items) {
            before.write_canonical(&mut original);
            after.write_canonical(&mut round_trip);
            assert_eq!(original, round_trip);
        }
    }
}
