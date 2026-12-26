//! 媒体入库、Bridge 与出站物化共用工具结果内容块的解析边界。
use serde::Deserialize;
use serde_json::Value;
use stravia_runtime_contract::protocol::ir::{
    AiItem, ContentBlock, DocumentSource, MessageContent, ToolResultContentKind,
};

use super::MediaBridgeError;

fn invalid_blocks() -> MediaBridgeError {
    MediaBridgeError::new("media_decode_failed", "Invalid tool result content blocks")
}

/// 只解析可能承载媒体的部分。原生扩展没有 IR 等价物，保持原位，不猜测其内部结构。
/// 显式声明为媒体或媒体容器的块必须解析成功，不能因形状错误绕过门控。
pub fn tool_blocks(content: &Value) -> Result<Vec<ContentBlock>, MediaBridgeError> {
    match content {
        Value::String(_) => Ok(Vec::new()),
        Value::Array(parts) => parts
            .iter()
            .map(|part| match ContentBlock::deserialize(part) {
                Ok(block) => Ok(block),
                Err(_)
                    if matches!(
                        part["type"].as_str(),
                        Some(
                            "image"
                                | "audio"
                                | "file"
                                | "video"
                                | "document"
                                | "search_result"
                                | "tool_result"
                                | "server_tool_result"
                        )
                    ) =>
                {
                    Err(invalid_blocks())
                }
                Err(_) => Ok(ContentBlock::Unknown { raw: Value::Null }),
            })
            .collect(),
        _ => Err(invalid_blocks()),
    }
}

/// 媒体处理只原地替换或尾追加块。未知块不从 IR 还原，避免改写原生扩展或展开私有 raw。
pub fn store_tool_blocks(
    content: &mut Value,
    blocks: Vec<ContentBlock>,
) -> Result<(), MediaBridgeError> {
    if let Value::Array(parts) = content {
        for (index, block) in blocks.into_iter().enumerate() {
            if matches!(block, ContentBlock::Unknown { .. }) {
                continue;
            }
            let value = serde_json::to_value(block).map_err(|_| invalid_blocks())?;
            if let Some(part) = parts.get_mut(index) {
                *part = value;
            } else {
                parts.push(value);
            }
        }
    }
    Ok(())
}

// 消息索引和每层的（块索引，块数）。隐藏工具轮次追加消息不改变原有位置。
#[derive(Clone, Default)]
pub struct BridgeLayout {
    item_count: usize,
    positions: Vec<(usize, Vec<(usize, usize)>)>,
}

fn visit_blocks(
    blocks: &[ContentBlock],
    path: &mut Vec<(usize, usize)>,
    visit: &mut impl FnMut(&[(usize, usize)], &ContentBlock),
) -> Result<(), MediaBridgeError> {
    for (index, block) in blocks.iter().enumerate() {
        path.push((index, blocks.len()));
        match block {
            ContentBlock::Document {
                source: DocumentSource::Blocks { content },
                ..
            }
            | ContentBlock::SearchResult { content, .. } => visit_blocks(content, path, visit)?,
            ContentBlock::ToolResult {
                content,
                content_kind: Some(ToolResultContentKind::ContentBlocks),
                ..
            }
            | ContentBlock::ServerToolResult {
                content,
                content_kind: Some(ToolResultContentKind::ContentBlocks),
                ..
            } => visit_blocks(&tool_blocks(content)?, path, visit)?,
            _ => visit(path, block),
        }
        path.pop();
    }
    Ok(())
}

impl BridgeLayout {
    pub fn capture(items: &[AiItem]) -> Result<Self, MediaBridgeError> {
        let mut layout = Self {
            item_count: items.len(),
            positions: Vec::new(),
        };
        let mut path = Vec::new();
        for (index, item) in items.iter().enumerate() {
            if let MessageContent::Blocks(blocks) = &item.content {
                visit_blocks(blocks, &mut path, &mut |path, block| {
                    if matches!(block, ContentBlock::Image { .. }) {
                        layout.positions.push((index, path.to_vec()));
                    }
                })?;
            }
        }
        Ok(layout)
    }

    pub(crate) fn has_images(&self) -> bool {
        !self.positions.is_empty()
    }
    pub(crate) fn before(&self, boundary: usize) -> bool {
        self.positions
            .first()
            .is_some_and(|(index, _)| *index < boundary)
    }
    pub(crate) fn at(&self, index: usize) -> bool {
        self.positions.iter().any(|(pos, _)| *pos == index)
    }

    pub fn matches(&self, rewritten: &[AiItem], ids: &[String]) -> bool {
        if self.positions.len() != ids.len()
            || (!ids.is_empty() && rewritten.len() < self.item_count)
        {
            return false;
        }
        let mut path = Vec::new();
        let mut ordinal = 0;
        for (index, item) in rewritten.iter().enumerate() {
            if ordinal == ids.len() {
                break;
            }
            if let MessageContent::Blocks(blocks) = &item.content
                && visit_blocks(blocks, &mut path, &mut |path, block| {
                    if let Some((expected_index, expected_path)) = self.positions.get(ordinal)
                        && index == *expected_index
                        && path == expected_path
                        && let ContentBlock::Text { text, .. } = block
                        && **text == marker(ordinal + 1, &ids[ordinal])
                    {
                        ordinal += 1;
                    }
                })
                .is_err()
            {
                return false;
            }
        }
        ordinal == ids.len()
    }
}

pub(super) fn marker(ordinal: usize, id: &str) -> String {
    format!("Image {ordinal}: [stravia://artifacts/{id}]")
}
