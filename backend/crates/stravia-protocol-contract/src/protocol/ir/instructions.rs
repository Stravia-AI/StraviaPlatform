//! 没有对话内指令角色的出口使用的只读消息视图。

use std::borrow::Cow;
use std::collections::HashSet;

use super::super::ids::MidConversationSystem;
use super::{AiItem, ContentBlock, MessageContent, Role, ToolCall, ToolCallId};

/// 在出口副本上消费一次，不增加输入间隙，也不移动对话内的指令。
pub fn append_system_blocks(request: &mut super::AiRequest) {
    use super::vendor_ext::IngressCarrier;
    use serde_json::{Value, json};
    if request.meta.system_blocks.is_empty() {
        return;
    }
    let mut blocks: Vec<_> = std::mem::take(&mut request.meta.system_blocks)
        .into_iter()
        .collect();
    blocks.sort_by_key(|(_, (priority, _))| *priority); // 稳定排序保留 BTreeMap 的 id 顺序。
    let text = blocks
        .into_iter()
        .map(|(_, (_, text))| text)
        .collect::<Vec<_>>()
        .join("\n\n");
    // 同协议重放优先使用原始快照，保留已有块的缓存标记。
    let ingress = &mut request.meta.vendor.ingress;
    if let Some(raw) = ingress.get_mut(IngressCarrier::AnthropicSystem.key()) {
        match raw {
            Value::Array(parts) => parts.push(json!({"type":"text", "text":text})),
            Value::String(original) => original.push_str(&format!("\n\n{text}")),
            _ => {
                IngressCarrier::AnthropicSystem.take(ingress);
            }
        }
    }
    if let Some(raw) = ingress.get_mut(IngressCarrier::GoogleSystemInstruction.key()) {
        if let Some(parts) = raw.get_mut("parts").and_then(Value::as_array_mut) {
            parts.push(json!({"text":text}));
        } else {
            IngressCarrier::GoogleSystemInstruction.take(ingress);
        }
    }
    let leading = leading_count(&request.items);
    if let Some(last) = request.items[..leading].last_mut() {
        let suffix = format!("\n\n{text}");
        match &mut last.content {
            MessageContent::Text(value) => std::sync::Arc::make_mut(value).push_str(&suffix),
            MessageContent::Blocks(parts) => parts.push(ContentBlock::Text {
                text: suffix.into(),
                cache_control: None,
            }),
        }
    } else {
        let original = request.instructions.get_or_insert_default();
        if !original.is_empty() {
            original.push_str("\n\n");
        }
        original.push_str(&text);
    }
}

pub struct ProjectedItem<'a> {
    /// 原始元数据、工具字段和来源角色。不能根据正文标签推断来源。
    pub source: &'a AiItem,
    pub role: Role,
    pub content: Cow<'a, MessageContent>,
}

fn is_instruction(item: &AiItem) -> bool {
    matches!(item.role, Role::System | Role::Developer)
}

/// 只在出站副本记录。续接、剥签、裁剪都可能移除原本分隔前导区和内联指令的消息。
pub const INLINE_BOUNDARY: &str = "__stravia_inline_instruction";

pub fn leading_count(items: &[AiItem]) -> usize {
    items
        .iter()
        .take_while(|item| {
            is_instruction(item)
                && !item.meta.as_ref().is_some_and(|meta| {
                    meta.get(INLINE_BOUNDARY) == Some(&serde_json::Value::Bool(true))
                })
        })
        .count()
}

/// 在原非前导区逐条标记真实指令，不依赖前面的消息能否在目标协议上保留。
pub fn preserve_inline_boundary(items: &mut [AiItem]) -> Result<(), &'static str> {
    preserve_inline_boundary_count(items).map(|_| ())
}

/// 在原非前导区逐条标记真实指令，并返回实际被锚定 `INLINE_BOUNDARY` 的指令条数。
pub fn preserve_inline_boundary_count(items: &mut [AiItem]) -> Result<usize, &'static str> {
    let mut anchored = 0usize;
    for item in items {
        if !is_instruction(item) || item.is_configuration_update() {
            continue;
        }
        item.meta
            .get_or_insert_with(Default::default)
            .insert_extension(INLINE_BOUNDARY, serde_json::Value::Bool(true))?;
        anchored += 1;
    }
    Ok(anchored)
}

/// 切掉已存前缀后无法再校验跨边界的工具配对。校验失败时保留完整历史交给出口拒绝。
pub fn validate_before_split(items: &[AiItem]) -> Result<usize, &'static str> {
    let (leading, mut projected) = project(items, Some(MidConversationSystem::Native));
    projected.try_for_each(|item| item.map(|_| ()))?;
    Ok(leading.len())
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
                let args_match = if call.format.is_plain_text() {
                    input.as_str() == Some(call.arguments.as_str())
                } else {
                    serde_json::from_str::<serde_json::Value>(&call.arguments)
                        .is_ok_and(|args| &args == input)
                };
                if call.name != *name || !args_match {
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

fn instruction_text(item: &AiItem, mut append: impl FnMut(&str)) -> Result<(), &'static str> {
    if item.tool_calls.is_some() || item.tool_call_id.is_some() {
        return Err("Invalid instruction tool fields");
    }
    match &item.content {
        MessageContent::Text(part) => append(part),
        MessageContent::Blocks(blocks) => {
            for block in blocks {
                append(
                    block
                        .as_text()
                        .ok_or("Inline instructions require plain text")?,
                );
            }
        }
    }
    Ok(())
}

fn reminder(item: &AiItem) -> Result<MessageContent, &'static str> {
    let mut text = String::from("<system-reminder>");
    instruction_text(item, |part| text.push_str(part))?;
    text.push_str("</system-reminder>");
    Ok(MessageContent::Text(text.into()))
}

/// 只用于按所有权消费的出站副本。先验证完整原始历史，再替换内联指令，
/// 避免后续裁剪改变前导区边界。返回原始前导指令数。
pub fn materialize_inline_instructions(items: &mut [AiItem]) -> Result<usize, &'static str> {
    apply_instruction_capability(items, MidConversationSystem::UserReminder)
}

/// 原生与降级路径共同校验原始历史。配置更新借用 System 角色，不是对话消息。
pub fn apply_instruction_capability(
    items: &mut [AiItem],
    capability: MidConversationSystem,
) -> Result<usize, &'static str> {
    apply_instruction_capability_with_downgraded_count(items, capability)
        .map(|(leading, _)| leading)
}

/// 与 [`apply_instruction_capability`] 等价，同时返回实际被原位降级为
/// `<system-reminder>` 用户消息的对话内指令条数。
pub fn apply_instruction_capability_with_downgraded_count(
    items: &mut [AiItem],
    capability: MidConversationSystem,
) -> Result<(usize, usize), &'static str> {
    let (leading, projected) = project(items, Some(capability));
    let count = leading.len();
    let mut reminders = Vec::new();
    for (index, item) in projected.enumerate() {
        let item = item?;
        if item.role != item.source.role {
            reminders.push((count + index, item.content.into_owned()));
        }
    }
    let downgraded = reminders.len();
    for (index, content) in reminders {
        items[index].role = Role::User;
        items[index].content = content;
    }
    Ok((count, downgraded))
}

/// 前导指令独立返回。对话内每条指令在原位降为一条用户输入，不合并轮次，
/// 不允许指令打断工具调用和结果。出口仍须检查原始元数据与工具配对。
pub fn project_instructions(
    items: &[AiItem],
) -> (
    &[AiItem],
    impl Iterator<Item = Result<ProjectedItem<'_>, &'static str>>,
) {
    project(items, None)
}

fn project(
    items: &[AiItem],
    capability: Option<MidConversationSystem>,
) -> (
    &[AiItem],
    impl Iterator<Item = Result<ProjectedItem<'_>, &'static str>>,
) {
    let count = leading_count(items);
    let (leading, rest) = items.split_at(count);
    let mut pending = HashSet::new();
    let mut unchecked = 0;
    let messages = rest.iter().enumerate().map(move |(index, source)| {
        if !is_instruction(source) || (capability.is_some() && source.is_configuration_update()) {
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
        if capability.is_some_and(|mode| mode != MidConversationSystem::UserReminder) {
            instruction_text(source, |_| {})?;
            return Ok(ProjectedItem {
                source,
                role: source.role,
                content: Cow::Borrowed(&source.content),
            });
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
            format: Default::default(),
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

    #[test]
    fn plain_text_tool_call_mirror_matches_raw_string_and_never_parses_json() {
        use crate::protocol::ir::AiResponse;

        for raw in ["node \"\\${p}view.cjs\"", "42", "{\"raw\": true}"] {
            let call = ToolCall::plain_text("c_plain", "exec", raw);
            let mut resp = AiResponse::new("r1", "m1");
            resp.items.push(AiItem::function_call(call));
            let assistant = resp.to_assistant_item();
            // ContentBlock::ToolUse.input must stay Value::String(raw) for PlainText.
            match &assistant.content {
                MessageContent::Blocks(blocks) => match &blocks[0] {
                    ContentBlock::ToolUse { input, .. } => {
                        assert_eq!(input, &serde_json::Value::String(raw.into()));
                    }
                    other => panic!("expected ToolUse block, got {other:?}"),
                },
                other => panic!("expected Blocks content, got {other:?}"),
            }
            // additional_tool_calls must accept the mirrored PlainText call without conflict.
            let extra = additional_tool_calls(&assistant)
                .expect("PlainText mirror must not report Conflicting tool call mirror");
            assert!(extra.is_empty());
        }
    }
}
