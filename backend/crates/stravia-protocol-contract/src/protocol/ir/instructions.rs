//! 没有对话内指令角色的出口使用的只读消息视图。

use std::borrow::Cow;
use std::collections::HashSet;

use super::{AiItem, ContentBlock, MessageContent, Role, ToolCallId};

pub struct ProjectedItem<'a> {
    /// 原始元数据、工具字段和来源角色。不能根据正文标签推断来源。
    pub source: &'a AiItem,
    pub role: Role,
    pub content: Cow<'a, MessageContent>,
}

fn is_instruction(item: &AiItem) -> bool {
    matches!(item.role, Role::System | Role::Developer)
}

fn track_calls<'a>(pending: &mut HashSet<&'a ToolCallId>, item: &'a AiItem) {
    // Anthropic 同一调用可能同时见于 tool_calls 和内容块，按 ID 只记一次。
    if item.role == Role::Assistant {
        for call in item.tool_calls.iter().flatten() {
            pending.insert(&call.id);
        }
    } else if item.role == Role::Tool
        && let Some(id) = &item.tool_call_id
    {
        pending.remove(id);
    }
    if let MessageContent::Blocks(blocks) = &item.content {
        for block in blocks {
            match block {
                ContentBlock::ToolUse { id, .. } | ContentBlock::ServerToolUse { id, .. } => {
                    pending.insert(id);
                }
                ContentBlock::ToolResult { tool_use_id, .. }
                | ContentBlock::ServerToolResult { tool_use_id, .. } => {
                    pending.remove(tool_use_id);
                }
                _ => {}
            }
        }
    }
}

fn reminder(item: &AiItem) -> Result<MessageContent, &'static str> {
    if item.tool_calls.is_some() || item.tool_call_id.is_some() {
        return Err("Invalid instruction tool fields");
    }
    let mut text = String::from("<system-reminder>");
    match &item.content {
        MessageContent::Text(part) => text.push_str(part),
        MessageContent::Blocks(blocks) => {
            for block in blocks {
                text.push_str(
                    block
                        .as_text()
                        .ok_or("Inline instructions require plain text")?,
                );
            }
        }
    }
    text.push_str("</system-reminder>");
    Ok(MessageContent::Text(text.into()))
}

/// 前导指令独立返回。对话内每条指令在原位降为一条用户输入，不合并轮次，
/// 不允许指令打断工具调用和结果。出口仍须检查原始元数据与工具配对。
pub fn project_instructions(
    items: &[AiItem],
) -> (
    &[AiItem],
    impl Iterator<Item = Result<ProjectedItem<'_>, &'static str>>,
) {
    let count = items.iter().take_while(|item| is_instruction(item)).count();
    let (leading, rest) = items.split_at(count);
    let mut pending = HashSet::new();
    let mut unchecked = 0;
    let messages = rest.iter().enumerate().map(move |(index, source)| {
        if !is_instruction(source) {
            return Ok(ProjectedItem {
                source,
                role: source.role,
                content: Cow::Borrowed(&source.content),
            });
        }
        // 仅在指令边界核对新增消息；没有对话内指令时无需扫描工具块。
        for item in &rest[unchecked..index] {
            track_calls(&mut pending, item);
        }
        unchecked = index + 1;
        if !pending.is_empty() {
            return Err("Instructions cannot interrupt tool calls and results");
        }
        Ok(ProjectedItem {
            source,
            role: Role::User,
            content: Cow::Owned(reminder(source)?),
        })
    });
    (leading, messages)
}
