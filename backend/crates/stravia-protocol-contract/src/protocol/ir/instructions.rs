//! 没有对话内指令角色的出口使用的只读消息视图。

use std::borrow::Cow;
use std::collections::HashSet;

use super::{AiItem, ContentBlock, MessageContent, Role, ToolCall, ToolCallId};

pub struct ProjectedItem<'a> {
    /// 原始元数据、工具字段和来源角色。不能根据正文标签推断来源。
    pub source: &'a AiItem,
    pub role: Role,
    pub content: Cow<'a, MessageContent>,
}

fn is_instruction(item: &AiItem) -> bool {
    matches!(item.role, Role::System | Role::Developer)
}

/// Anthropic 的 tool_calls 按块顺序镜像同一条消息内的 ToolUse。
/// 只跳过完全相同的前缀，返回仍需独立编码的调用。不能按 ID 吞掉冲突或重复调用。
pub fn additional_tool_calls(item: &AiItem) -> Result<&[ToolCall], &'static str> {
    let calls = item.tool_calls.as_deref().unwrap_or_default();
    if matches!(item.content, MessageContent::Text(_)) && calls.len() <= 1 {
        return Ok(calls);
    }
    let mut ids = HashSet::new();
    let mut mirrored = 0;
    if let MessageContent::Blocks(blocks) = &item.content {
        for block in blocks {
            let ContentBlock::ToolUse {
                id, name, input, ..
            } = block
            else {
                continue;
            };
            let index = ids.len();
            if !ids.insert(id) {
                return Err("Duplicate tool use ID");
            }
            if index == mirrored
                && let Some(call) = calls.get(index)
                && &call.id == id
            {
                if call.name != *name
                    || !serde_json::from_str::<serde_json::Value>(&call.arguments)
                        .is_ok_and(|args| &args == input)
                {
                    return Err("Conflicting tool call mirror");
                }
                mirrored += 1;
            }
        }
    }
    let additional = &calls[mirrored..];
    for call in additional {
        if !ids.insert(&call.id) {
            return Err("Duplicate or out-of-order tool call ID");
        }
    }
    Ok(additional)
}

fn track_calls<'a>(
    pending: &mut HashSet<&'a ToolCallId>,
    item: &'a AiItem,
) -> Result<(), &'static str> {
    if item.role == Role::Assistant {
        for call in additional_tool_calls(item)? {
            if !pending.insert(&call.id) {
                return Err("Duplicate pending tool call ID");
            }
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
                    if !pending.insert(id) {
                        return Err("Duplicate pending tool call ID");
                    }
                }
                ContentBlock::ToolResult { tool_use_id, .. }
                | ContentBlock::ServerToolResult { tool_use_id, .. } => {
                    if item.role == Role::Tool
                        && item
                            .tool_call_id
                            .as_ref()
                            .is_some_and(|id| id != tool_use_id)
                    {
                        return Err("Tool result call IDs do not match");
                    }
                    pending.remove(tool_use_id);
                }
                _ => {}
            }
        }
    }
    Ok(())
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

/// 只用于按所有权消费的出站副本。先验证完整原始历史，再替换内联指令，
/// 避免后续裁剪改变前导区边界。返回原始前导指令数。
pub fn materialize_inline_instructions(items: &mut [AiItem]) -> Result<usize, &'static str> {
    let (leading, projected) = project_instructions(items);
    let count = leading.len();
    let mut reminders = Vec::new();
    for (index, item) in projected.enumerate() {
        let item = item?;
        if item.role != item.source.role {
            reminders.push((count + index, item.content.into_owned()));
        }
    }
    for (index, content) in reminders {
        items[index].role = Role::User;
        items[index].content = content;
    }
    Ok(count)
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
            track_calls(&mut pending, item)?;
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

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn only_ordered_matching_calls_are_mirrors() {
        let call = |id: &str| ToolCall {
            id: id.into(),
            name: "read".into(),
            arguments: r#"{ "x": 1 }"#.into(),
        };
        let block = |id: &str| ContentBlock::ToolUse {
            id: id.into(),
            name: "read".into(),
            input: json!({"x":1}),
            cache_control: None,
        };
        let mut assistant = AiItem::function_call(call("a"));
        assistant.content = MessageContent::Blocks(vec![block("a"), block("b")]);
        assistant.tool_calls = Some(vec![call("a"), call("b"), call("c")]);
        let extra = additional_tool_calls(&assistant).unwrap();
        assert_eq!(extra.len(), 1);
        assert_eq!(extra[0].id.as_str(), "c");
        let mut reminder = AiItem::output_text("review");
        reminder.role = Role::Developer;
        for conflict in ["duplicate", "name", "arguments", "order", "block"] {
            let mut item = assistant.clone();
            let calls = item.tool_calls.as_mut().unwrap();
            match conflict {
                "duplicate" => calls.push(call("a")),
                "name" => calls[0].name = "other".into(),
                "arguments" => calls[0].arguments = "{}".into(),
                "order" => calls.swap(0, 1),
                _ => item.content = MessageContent::Blocks(vec![block("a"), block("a")]),
            }
            let items = [
                item,
                AiItem::function_call_output("a", json!("")),
                AiItem::function_call_output("b", json!("")),
                AiItem::function_call_output("c", json!("")),
                reminder.clone(),
            ];
            assert!(
                project_instructions(&items).1.last().unwrap().is_err(),
                "{conflict}"
            );
        }
    }
}
