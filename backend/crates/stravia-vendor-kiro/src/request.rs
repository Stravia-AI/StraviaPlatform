use serde_json::{Map, Value, json};
use stravia_protocol_contract::protocol::ir::{
    AiItem, AiItemAudience, AiRequest, ContentBlock, DocumentSource, MediaSource, MessageContent,
    Role, ToolResultContentKind, instructions::project_instructions,
};
use stravia_vendor_common::common;
use stravia_vendor_sdk::{ErrorKind, PluginError};

fn invalid(message: &str) -> PluginError {
    common::plugin_error(ErrorKind::Invalid, message)
}

fn validate_item_metadata(item: &AiItem) -> Result<(), PluginError> {
    let Some(meta) = &item.meta else {
        return Ok(());
    };
    if meta.reference().is_some() {
        return Err(invalid("Kiro cannot resolve item references"));
    }
    let Some(fields) = meta.object_extensions() else {
        return Err(invalid("Kiro cannot represent opaque message metadata"));
    };
    // Zone 1B (typed platform runtime internal metadata) is excluded from
    // `object_extensions()` by construction; enforce only role/coupling
    // invariants instead of maintaining a per-key string whitelist.
    let internal = meta.internal();
    if internal.inline_instruction == Some(true)
        && !matches!(item.role, Role::System | Role::Developer)
    {
        return Err(invalid("Kiro cannot represent message metadata"));
    }
    if internal.history_marker_restored == Some(true)
        && meta.audience() != Some(AiItemAudience::Internal)
    {
        return Err(invalid("Kiro cannot represent message metadata"));
    }
    if internal.history_marker_reference().is_some()
        && internal.history_marker_restored != Some(true)
    {
        return Err(invalid("Kiro cannot represent message metadata"));
    }
    if internal.anthropic_clear_at().is_some() && item.role != Role::System {
        return Err(invalid("Kiro cannot represent message metadata"));
    }
    if internal.thinking_source().is_some() && item.role != Role::Assistant {
        return Err(invalid("Kiro cannot represent message metadata"));
    }
    // Zone 3: only genuine external wire extensions reach `object_extensions()`.
    // Kiro ignores Anthropic's `reasoning_content` compatibility projection
    // (replaying reasoning from Thinking blocks) and rejects unknown extensions.
    for (key, value) in fields {
        let supported = key == "reasoning_content"
            && item.role == Role::Assistant
            && (value.is_string() || value.is_null());
        if !supported {
            return Err(invalid("Kiro cannot represent message metadata"));
        }
    }
    Ok(())
}

fn append_instructions(target: &mut String, items: &[AiItem]) -> Result<(), PluginError> {
    for item in items {
        validate_item_metadata(item)?;
        if item.tool_calls.is_some() || item.tool_call_id.is_some() {
            return Err(invalid("Invalid instruction tool fields"));
        }
        if !target.is_empty() {
            target.push_str("\n\n");
        }
        append_plain_text(target, &item.content)?;
    }
    Ok(())
}

// Matches KAS 3.4.0 insertMsg0Separator (pV / IKe) in CustomAgentExecutionDefinition.
const SYSTEM_PROMPT_ACK: &str = "I will follow these instructions.";

pub(super) const AGENT_MODE: &str = "default-v2";

// By default, injects leading instructions as history[0] (userInputMessage) +
// history[1] (assistantResponseMessage) without using the top-level systemPrompt field,
// matching Kiro CLI 3.4.0 Custom Agent behavior when system_field_injection is false.
pub(super) fn encode(
    request: &AiRequest,
    model: &str,
    conversation_id: &str,
    model_metadata: Option<&stravia_vendor_sdk::ModelMetadata>,
    inject_system_prompt_as_user: bool,
) -> Result<Value, PluginError> {
    if model.is_empty() || conversation_id.is_empty() {
        return Err(invalid("Kiro requires a model and conversation ID"));
    }
    // 私有 wire 只编码 Kiro 支持的字段；其余 canonical 控制在此省略，
    // 不因客户端携带 summary、store 或缓存提示而拒绝整个请求。

    let mut instructions = String::new();
    if let Some(text) = &request.instructions {
        instructions.push_str(text);
    }
    let mut turns: Vec<Turn> = Vec::new();
    let (leading, messages) = project_instructions(&request.items);
    append_instructions(&mut instructions, leading)?;
    let mut previous_reminder = false;
    for projected in messages {
        let projected = projected.map_err(invalid)?;
        let item = projected.source;
        validate_item_metadata(item)?;
        let reminder = projected.role != item.role;
        match projected.role {
            Role::User => {
                if item.tool_calls.is_some() || item.tool_call_id.is_some() {
                    return Err(invalid("Invalid user message tool fields"));
                }
                // 只合并与降级指令直接相邻的输入，不放宽原生连续 user 校验。
                if !reminder
                    && !previous_reminder
                    && turns.last().is_some_and(|turn| {
                        turn.user
                            && (!turn.text.is_empty()
                                || !turn.images.is_empty()
                                || !turn.documents.is_empty())
                    })
                {
                    return Err(invalid("Kiro cannot preserve consecutive user messages"));
                }
                let turn = user_turn(&mut turns);
                if !turn.text.is_empty() {
                    turn.text.push_str("\n\n");
                }
                append_user_content(turn, &projected.content)?;
            }
            Role::Tool => {
                if item.tool_calls.is_some() {
                    return Err(invalid("Invalid tool message"));
                }
                let id = item
                    .tool_call_id
                    .as_ref()
                    .ok_or_else(|| invalid("Tool result missing call ID"))?;
                let turn = user_turn(&mut turns);
                match &item.content {
                    MessageContent::Blocks(blocks)
                        if matches!(blocks.as_slice(), [ContentBlock::ToolResult { .. }]) =>
                    {
                        if let ContentBlock::ToolResult { tool_use_id, .. } = &blocks[0]
                            && tool_use_id != id
                        {
                            return Err(invalid("Tool result call IDs do not match"));
                        }
                        append_user_content(turn, &item.content)?;
                    }
                    _ => {
                        let mut text = String::new();
                        append_plain_text(&mut text, &item.content)?;
                        turn.results.push(json!({"toolUseId": id.as_str(), "content": [{"text": text}], "status": "success"}));
                    }
                }
            }
            Role::Assistant => {
                if item.tool_call_id.is_some() {
                    return Err(invalid("Invalid assistant message"));
                }
                let turn = assistant_turn(&mut turns);
                let mut next_block = turn.uses.len();
                append_assistant_content(turn, &item.content)?;
                let block_end = turn.uses.len();
                if let Some(calls) = &item.tool_calls {
                    for call in calls {
                        let input: Value = if call.format.is_plain_text() {
                            json!({ "input": call.arguments })
                        } else {
                            serde_json::from_str(&call.arguments)
                                .map_err(|_| invalid("Tool call arguments must be valid JSON"))?
                        };
                        // 同一条 Anthropic 消息按块顺序在 tool_calls 再投影一次。
                        // 仅消费一次完全一致的镜像；跨项、同侧重复与冲突仍由 ID 校验拒绝。
                        if next_block < block_end {
                            let block = &turn.uses[next_block];
                            if block["toolUseId"] == call.id.as_str()
                                && block["name"] == call.name
                                && block["input"] == input
                            {
                                next_block += 1;
                                continue;
                            }
                        }
                        let mut tool_use =
                            json!({"toolUseId": call.id.as_str(), "name": call.name});
                        tool_use["input"] = input;
                        turn.uses.push(tool_use);
                    }
                }
                if turn.uses.is_empty() && turn.text.is_empty() && turn.reasoning.is_none() {
                    turns.pop();
                }
            }
            _ => unreachable!(),
        }
        previous_reminder = reminder;
    }
    if turns.is_empty() || turns.last().is_some_and(|turn| !turn.user) {
        return Err(invalid("Kiro requires a final user message or tool result"));
    }
    if !turns[0].user {
        return Err(invalid(
            "Kiro conversation history must begin with a user message",
        ));
    }
    for index in 0..turns.len() {
        if !turns[index].user {
            continue;
        }
        let expected = if index == 0 {
            &[][..]
        } else {
            turns[index - 1].uses.as_slice()
        };
        let results = &turns[index].results;
        let expected =
            tool_ids(expected).ok_or_else(|| invalid("Invalid or duplicate Kiro tool use ID"))?;
        let actual =
            tool_ids(results).ok_or_else(|| invalid("Invalid or duplicate Kiro tool result ID"))?;
        if expected != actual {
            return Err(invalid(
                "Kiro tool results must match the preceding assistant tool calls",
            ));
        }
    }
    let mut tools = Vec::new();
    for tool in request.tools.iter().flatten() {
        let mut spec = Map::new();
        spec.insert("name".into(), json!(tool.name));
        spec.insert("inputSchema".into(), json!({"json": tool.parameters}));
        let description = tool
            .description
            .as_deref()
            .filter(|text| !text.trim().is_empty())
            .unwrap_or_else(|| {
                if tool.name.trim().is_empty() {
                    "tool"
                } else {
                    tool.name.as_str()
                }
            });
        spec.insert("description".into(), json!(description));
        let mut wrapper = Map::new();
        wrapper.insert("toolSpecification".into(), Value::Object(spec));
        tools.push(Value::Object(wrapper));
    }
    let last = turns.len() - 1;
    let mut tools = Some(tools);
    let mut messages = Vec::with_capacity(turns.len());
    let mut document_names = std::collections::HashSet::new();
    for (index, mut turn) in turns.into_iter().enumerate() {
        for document in &mut turn.documents {
            let base = document["name"].as_str().expect("document name").to_owned();
            let mut name = base.clone();
            let mut suffix = 2;
            while !document_names.insert(name.clone()) {
                name = format!("{} ({suffix})", base.chars().take(190).collect::<String>());
                suffix += 1;
            }
            document["name"] = Value::String(name);
        }
        if turn.user {
            let mut message = json!({"modelId": model, "origin": "KIRO_CLI"});
            message["content"] = Value::String(turn.text);
            if !turn.images.is_empty() {
                message["images"] = Value::Array(turn.images);
            }
            if !turn.documents.is_empty() {
                message["documents"] = Value::Array(turn.documents);
            }
            let mut context = Map::new();
            if !turn.results.is_empty() {
                context.insert("toolResults".into(), Value::Array(turn.results));
            }
            if index == last {
                let tools = tools.take().expect("last turn appears once");
                if !tools.is_empty() {
                    context.insert("tools".into(), Value::Array(tools));
                }
            }
            if !context.is_empty() {
                message["userInputMessageContext"] = Value::Object(context);
            }
            let mut wrapper = Map::new();
            wrapper.insert("userInputMessage".into(), message);
            messages.push(Value::Object(wrapper));
        } else {
            let mut message = Map::new();
            message.insert("content".into(), Value::String(turn.text));
            if !turn.uses.is_empty() {
                message.insert("toolUses".into(), Value::Array(turn.uses));
            }
            if let Some(reasoning) = turn.reasoning {
                message.insert("reasoningContent".into(), reasoning);
            }
            let mut wrapper = Map::new();
            wrapper.insert("assistantResponseMessage".into(), Value::Object(message));
            messages.push(Value::Object(wrapper));
        }
    }
    let current = messages.pop().expect("nonempty turns");
    let has_instructions = !instructions.trim().is_empty();
    if inject_system_prompt_as_user && has_instructions {
        messages.splice(
            0..0,
            [
                json!({
                    "userInputMessage": {
                        "modelId": model,
                        "origin": "KIRO_CLI",
                        "content": instructions
                    }
                }),
                json!({
                    "assistantResponseMessage": {
                        "content": SYSTEM_PROMPT_ACK
                    }
                }),
            ],
        );
    }
    let mut state = json!({
        "chatTriggerType": "MANUAL",
        "conversationId": conversation_id,
        "rootConversationId": conversation_id,
        "agentTaskType": "vibe"
    });
    state["currentMessage"] = current;
    state["history"] = Value::Array(messages);
    let mut body = Map::new();
    body.insert("agentMode".into(), Value::String(AGENT_MODE.into()));
    body.insert("conversationState".into(), state);
    if let Some(fields) = additional_model_request_fields(request, model_metadata)? {
        body.insert("additionalModelRequestFields".into(), fields);
    }
    if !inject_system_prompt_as_user && has_instructions {
        body.insert("systemPrompt".into(), Value::String(instructions));
    }
    Ok(Value::Object(body))
}

fn additional_model_request_fields(
    request: &AiRequest,
    metadata: Option<&stravia_vendor_sdk::ModelMetadata>,
) -> Result<Option<Value>, PluginError> {
    use stravia_protocol_contract::thinking::{
        TargetThinkingControl, ThinkingLevel, effort_is_off,
    };
    let reasoning = &request.reasoning;
    let requested = match &reasoning.target_control {
        Some(TargetThinkingControl::Hidden) => return Ok(None),
        Some(TargetThinkingControl::Effort { value }) => Some(value.as_str()),
        None => match reasoning.level {
            Some(ThinkingLevel::Off) => Some("none"),
            Some(level) => Some(level.as_str()),
            None => None,
        },
    };
    let Some(requested_effort) = requested else {
        return Ok(None);
    };
    let extensions = &metadata
        .ok_or_else(|| invalid("Kiro reasoning requires model effort metadata"))?
        .extensions;
    let toggleable = extensions
        .get("kiro_thinking_toggleable")
        .and_then(Value::as_bool)
        == Some(true);
    let group = extensions
        .get("kiro_effort_group")
        .and_then(Value::as_str)
        .filter(|group| matches!(*group, "output_config" | "reasoning"));

    let mut fields = Map::new();
    if effort_is_off(requested_effort) && toggleable {
        fields.insert("thinking".into(), json!({"type": "disabled"}));
        return Ok(Some(Value::Object(fields)));
    }
    if group.is_none() && !toggleable {
        return Err(invalid(
            "Kiro reasoning requires a known model effort field",
        ));
    }
    let supported = extensions
        .get("reasoning_efforts")
        .and_then(Value::as_array)
        .ok_or_else(|| invalid("Kiro reasoning requires declared model effort levels"))?;
    if !supported.iter().filter_map(Value::as_str).any(|effort| {
        if group.is_some() {
            effort == requested_effort
        } else {
            effort.eq_ignore_ascii_case(requested_effort)
        }
    }) {
        return Err(invalid(
            "Kiro model does not declare the requested reasoning effort",
        ));
    }
    // Kiro CLI 3.10.2 sends both controls when the catalog declares both capabilities.
    if let Some(group) = group {
        fields.insert(group.into(), json!({"effort": requested_effort}));
    }
    if toggleable {
        fields.insert("thinking".into(), json!({"type": "adaptive"}));
    }
    Ok(Some(Value::Object(fields)))
}

fn tool_ids(entries: &[Value]) -> Option<std::collections::HashSet<&str>> {
    let mut ids = std::collections::HashSet::with_capacity(entries.len());
    for entry in entries {
        let id = entry.get("toolUseId")?.as_str()?;
        if id.is_empty() || !ids.insert(id) {
            return None;
        }
    }
    Some(ids)
}

#[derive(Default)]
struct Turn {
    user: bool,
    text: String,
    images: Vec<Value>,
    documents: Vec<Value>,
    uses: Vec<Value>,
    results: Vec<Value>,
    reasoning: Option<Value>,
}

fn user_turn(turns: &mut Vec<Turn>) -> &mut Turn {
    if turns.last().is_none_or(|turn| !turn.user) {
        turns.push(Turn {
            user: true,
            ..Default::default()
        });
    }
    turns.last_mut().unwrap()
}
fn assistant_turn(turns: &mut Vec<Turn>) -> &mut Turn {
    if turns.last().is_none_or(|turn| turn.user) {
        turns.push(Turn::default());
    }
    turns.last_mut().unwrap()
}
fn append_plain_text(text: &mut String, content: &MessageContent) -> Result<(), PluginError> {
    match content {
        MessageContent::Text(part) => text.push_str(part),
        MessageContent::Blocks(blocks) => {
            for block in blocks {
                match block {
                    ContentBlock::Text { text: part, .. } => text.push_str(part),
                    _ => return Err(invalid("Kiro supports only plain text in this message")),
                }
            }
        }
    }
    Ok(())
}
fn append_user_content(turn: &mut Turn, content: &MessageContent) -> Result<(), PluginError> {
    match content {
        MessageContent::Text(text) => turn.text.push_str(text),
        MessageContent::Blocks(blocks) => {
            for block in blocks {
                match block {
                    ContentBlock::Text { text, .. } => turn.text.push_str(text),
                    ContentBlock::Image {
                        source: MediaSource::Base64 { media_type, data },
                        detail,
                        cache_control: None,
                    } if detail.as_deref().is_none_or(|detail| detail == "auto") => {
                        let format = match media_type.as_str() {
                            "image/png" => "png",
                            "image/jpeg" => "jpeg",
                            "image/gif" => "gif",
                            "image/webp" => "webp",
                            _ => return Err(invalid("Unsupported Kiro image format")),
                        };
                        validate_media(media_type, data)?;
                        turn.images
                            .push(json!({"format": format, "source": {"bytes": data}}));
                    }
                    ContentBlock::Document {
                        source: DocumentSource::Base64Pdf { data },
                        title,
                        context: None,
                        cache_control: None,
                    } => {
                        append_document(turn, "application/pdf", data, title.as_deref())?;
                    }
                    ContentBlock::Document {
                        source: DocumentSource::PlainText { data },
                        title,
                        context: None,
                        cache_control: None,
                    } => {
                        let reference = stravia_vendor_sdk::MediaReference {
                            media_type: "text/plain".into(),
                            bytes: data.as_bytes().to_vec(),
                        };
                        let encoded = serde_json::to_value(reference)
                            .map_err(|_| invalid("Invalid Kiro text document"))?;
                        let data = encoded["bytes"]
                            .as_str()
                            .ok_or_else(|| invalid("Invalid Kiro text document"))?;
                        append_document(turn, "text/plain", data, title.as_deref())?;
                    }
                    ContentBlock::File {
                        source: MediaSource::Base64 { media_type, data },
                        media_type: declared,
                    } if declared.as_deref().is_none_or(|value| value == media_type) => {
                        append_document(turn, media_type, data, None)?;
                    }
                    ContentBlock::ToolResult {
                        tool_use_id,
                        content,
                        content_kind,
                        is_error,
                        ..
                    } => {
                        let content = result_content(content, *content_kind)?;
                        let mut result = json!({"toolUseId": tool_use_id.as_str()});
                        result["content"] = Value::Array(content);
                        result["status"] = json!(if is_error.unwrap_or(false) {
                            "error"
                        } else {
                            "success"
                        });
                        turn.results.push(result);
                    }
                    _ => return Err(invalid("Unsupported Kiro user content")),
                }
            }
        }
    }
    Ok(())
}
fn validate_media(media_type: &str, data: &str) -> Result<Vec<u8>, PluginError> {
    let reference: stravia_vendor_sdk::MediaReference = serde_json::from_value(json!({
        "media_type": media_type, "bytes": data
    }))
    .map_err(|_| invalid("Kiro media requires valid base64"))?;
    if reference.bytes.is_empty() {
        return Err(invalid("Kiro media must not be empty"));
    }
    Ok(reference.bytes)
}

fn append_document(
    turn: &mut Turn,
    media_type: &str,
    data: &str,
    title: Option<&str>,
) -> Result<(), PluginError> {
    let (format, magic): (&str, Option<&[u8]>) = match media_type {
        "application/pdf" => ("pdf", Some(b"%PDF")),
        "text/csv" => ("csv", None),
        "application/msword" => ("doc", Some(&[0xd0, 0xcf, 0x11, 0xe0])),
        "application/vnd.openxmlformats-officedocument.wordprocessingml.document" => {
            ("docx", Some(b"PK\x03\x04"))
        }
        "application/vnd.ms-excel" => ("xls", Some(&[0xd0, 0xcf, 0x11, 0xe0])),
        "application/vnd.openxmlformats-officedocument.spreadsheetml.sheet" => {
            ("xlsx", Some(b"PK\x03\x04"))
        }
        "text/html" => ("html", None),
        "text/plain" => ("txt", None),
        "text/markdown" => ("md", None),
        _ => return Err(invalid("Unsupported Kiro document format")),
    };
    let bytes = validate_media(media_type, data)?;
    if magic.is_some_and(|prefix| !bytes.starts_with(prefix)) {
        return Err(invalid("Kiro document content does not match its format"));
    }
    if turn.documents.len() >= 5 {
        return Err(invalid("Kiro supports at most five documents per message"));
    }
    let name = title.unwrap_or("document");
    let name = name.rsplit_once('.').map_or(name, |(stem, _)| stem);
    let name: String = name
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || matches!(c, ' ' | '-' | '(' | ')' | '[' | ']') {
                c
            } else {
                '-'
            }
        })
        .take(200)
        .collect();
    let name = name.trim();
    let name = if name.is_empty() { "document" } else { name };
    turn.documents
        .push(json!({"name": name, "format": format, "source": {"bytes": data}}));
    Ok(())
}

fn result_content(
    value: &Value,
    kind: Option<ToolResultContentKind>,
) -> Result<Vec<Value>, PluginError> {
    match kind {
        Some(ToolResultContentKind::ContentBlocks) => {
            let blocks = value
                .as_array()
                .ok_or_else(|| invalid("Invalid tool result content blocks"))?;
            blocks
                .iter()
                .map(|block| {
                    let fields = block
                        .as_object()
                        .ok_or_else(|| invalid("Invalid tool result content block"))?;
                    if fields.get("type").and_then(Value::as_str) != Some("text")
                        || fields
                            .keys()
                            .any(|key| !matches!(key.as_str(), "type" | "text" | "cache_control"))
                    {
                        return Err(invalid("Unsupported Kiro tool result content"));
                    }
                    let text = fields
                        .get("text")
                        .and_then(Value::as_str)
                        .ok_or_else(|| invalid("Invalid tool result text"))?;
                    Ok(json!({"text": text}))
                })
                .collect()
        }
        _ => Ok(vec![match value {
            Value::String(text) => json!({"text": text}),
            _ => json!({"json": value}),
        }]),
    }
}
fn append_assistant_text(turn: &mut Turn, text: &str) -> Result<(), PluginError> {
    if !turn.uses.is_empty() && !text.is_empty() {
        return Err(invalid(
            "Kiro cannot preserve interleaved assistant tool calls",
        ));
    }
    turn.text.push_str(text);
    Ok(())
}

fn append_assistant_content(turn: &mut Turn, content: &MessageContent) -> Result<(), PluginError> {
    match content {
        MessageContent::Text(text) => append_assistant_text(turn, text)?,
        MessageContent::Blocks(blocks) => {
            for block in blocks {
                match block {
                    ContentBlock::Text { text, .. } => append_assistant_text(turn, text)?,
                    ContentBlock::Thinking {
                        thinking,
                        signature,
                    } => {
                        // Kiro 只有一个原生推理槽；其余可见内容按原顺序写入正文。
                        if !thinking.is_empty()
                            && let Some(sig) = signature.as_deref().filter(|s| !s.is_empty())
                            && turn.reasoning.is_none()
                            && turn.text.is_empty()
                            && turn.uses.is_empty()
                        {
                            turn.reasoning = Some(json!({
                                "reasoningText": { "text": thinking, "signature": sig }
                            }));
                        } else {
                            append_assistant_text(turn, thinking)?;
                        }
                    }
                    ContentBlock::Reasoning {
                        summary, content, ..
                    } => {
                        for text in summary.iter().chain(content) {
                            append_assistant_text(turn, text)?;
                        }
                    }
                    ContentBlock::RedactedThinking { data } => {
                        if !data.is_empty() && turn.reasoning.is_none() {
                            turn.reasoning = Some(json!({ "redactedContent": data }));
                        }
                    }
                    ContentBlock::ToolUse {
                        id, name, input, ..
                    } => turn
                        .uses
                        .push(json!({"toolUseId": id.as_str(), "name": name, "input": input})),
                    _ => return Err(invalid("Unsupported or interleaved Kiro assistant content")),
                }
            }
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    use stravia_protocol_contract::protocol::ir::ResponseFormat;

    fn encode(request: &AiRequest, model: &str, id: &str) -> Result<Value, PluginError> {
        super::encode(request, model, id, None, true)
    }

    fn request(items: Value) -> AiRequest {
        serde_json::from_value(json!({"model":"source", "items": items})).unwrap()
    }

    #[test]
    fn projects_inline_instructions_without_changing_turns_or_tool_results() {
        use stravia_protocol_codec::registry::ProtocolRegistry;

        let registry = ProtocolRegistry::global();
        let endpoint = registry
            .resolve_ingress_route("POST", "/v1/messages")
            .unwrap();
        let adapter = registry.adapter(&endpoint).unwrap();
        let fixtures: Value = serde_json::from_str(include_str!(
            "../../stravia-protocol-codec/tests/fixtures/inline-instructions.json"
        ))
        .unwrap();
        let decode = |name: &str| adapter.decode_request(fixtures[name].clone()).unwrap();
        let tail = decode("tail");
        let history = decode("history");
        let result = decode("result");
        for inject in [true, false] {
            let encode = |req: &AiRequest| super::encode(req, "model", "id", None, inject);
            let mut scoped = decode("turn_scoped");
            let body = encode(&scoped).unwrap();
            assert_eq!(
                body["conversationState"]["currentMessage"]["userInputMessage"]["content"],
                "question\n\n<system-reminder>hook</system-reminder>"
            );
            scoped.items[1]
                .meta
                .as_mut()
                .unwrap()
                .insert_extension("anthropic_unknown", json!(true))
                .unwrap();
            assert_eq!(
                encode(&scoped).unwrap_err().message,
                "Kiro cannot represent message metadata"
            );
            let body = encode(&tail).unwrap();
            let state = &body["conversationState"];
            assert_eq!(
                state["currentMessage"]["userInputMessage"]["content"],
                "question\n\n<system-reminder>hook</system-reminder>\n\n<system-reminder>skill</system-reminder>"
            );
            if inject {
                assert!(body.get("systemPrompt").is_none());
                assert_eq!(state["history"].as_array().unwrap().len(), 2);
                assert_eq!(
                    state["history"][0]["userInputMessage"]["content"],
                    "base\npolicy"
                );
                assert_eq!(
                    state["history"][1]["assistantResponseMessage"]["content"],
                    SYSTEM_PROMPT_ACK
                );
            } else {
                assert_eq!(body["systemPrompt"], "base\npolicy");
                assert_eq!(state["history"], json!([]));
            }

            let state = &encode(&history).unwrap()["conversationState"];
            assert_eq!(
                state["history"][0]["userInputMessage"]["content"],
                "first\n\n<system-reminder>history context</system-reminder>"
            );
            assert_eq!(
                state["history"][1]["assistantResponseMessage"]["content"],
                "reply"
            );
            assert_eq!(
                state["currentMessage"]["userInputMessage"]["content"],
                "<system-reminder>new context</system-reminder>\n\nnext"
            );

            let state = &encode(&result).unwrap()["conversationState"];
            assert_eq!(
                state["history"][1]["assistantResponseMessage"]["toolUses"],
                json!([{"toolUseId":"a","name":"read","input":{}}])
            );
            let current = &state["currentMessage"]["userInputMessage"];
            assert_eq!(
                current["content"],
                "<system-reminder>review</system-reminder>"
            );
            assert_eq!(
                current["userInputMessageContext"]["toolResults"],
                json!([{"toolUseId":"a","status":"success","content":[{"text":"ok"}]}])
            );

            let state = &encode(&decode("parallel_complete")).unwrap()["conversationState"];
            let current = &state["currentMessage"]["userInputMessage"];
            assert_eq!(
                current["content"],
                "summarize\n\n<system-reminder>review</system-reminder>"
            );
            assert_eq!(
                current["userInputMessageContext"]["toolResults"],
                json!([
                    {"toolUseId":"a","status":"success","content":[{"text":"first"}]},
                    {"toolUseId":"b","status":"success","content":[{"text":"second"}]}
                ])
            );

            let state = &encode(&decode("consecutive")).unwrap()["conversationState"];
            assert_eq!(state["history"], json!([]));
            assert_eq!(
                state["currentMessage"]["userInputMessage"]["content"],
                "first\n\n<system-reminder>context</system-reminder>\n\nsecond"
            );
            let state = &encode(&decode("after_assistant")).unwrap()["conversationState"];
            assert_eq!(
                state["currentMessage"]["userInputMessage"]["content"],
                "<system-reminder>continue</system-reminder>"
            );

            for (name, expected) in [
                ("bare", "Kiro cannot preserve consecutive user messages"),
                (
                    "bare_after_reminder",
                    "Kiro cannot preserve consecutive user messages",
                ),
                (
                    "interrupted",
                    "Instructions cannot interrupt tool calls and results",
                ),
                (
                    "parallel_interrupted",
                    "Instructions cannot interrupt tool calls and results",
                ),
                ("mixed", "Inline instructions require plain text"),
            ] {
                let error = encode(&decode(name)).unwrap_err();
                assert!(matches!(error.kind, ErrorKind::Invalid));
                assert_eq!(error.message, expected);
            }
        }
    }

    #[test]
    fn wraps_instruction_text_verbatim_without_interpreting_tags() {
        let req = request(json!([
            {"role":"user","content":"question"},
            {"role":"system","content":" \n "},
            {"role":"developer","content":"<system-reminder>literal</system-reminder>"}
        ]));
        let body = encode(&req, "model", "id").unwrap();
        assert_eq!(
            body["conversationState"]["currentMessage"]["userInputMessage"]["content"],
            concat!(
                "question\n\n<system-reminder> \n </system-reminder>\n\n",
                "<system-reminder><system-reminder>literal</system-reminder></system-reminder>"
            )
        );
    }

    #[test]
    fn developer_after_result_keeps_following_input_in_the_same_turn() {
        let req = request(json!([
            {"role":"user","content":"check"},
            {"role":"assistant","content":"","tool_calls":[{"id":"a","name":"read","arguments":"{}"}]},
            {"role":"tool","tool_call_id":"a","content":"ok"},
            {"role":"developer","content":"context"},
            {"role":"user","content":"review"}
        ]));
        let body = encode(&req, "model", "id").unwrap();
        let current = &body["conversationState"]["currentMessage"]["userInputMessage"];
        assert_eq!(
            current["content"],
            "<system-reminder>context</system-reminder>\n\nreview"
        );
        assert_eq!(
            current["userInputMessageContext"]["toolResults"][0]["toolUseId"],
            "a"
        );
    }

    #[test]
    fn projects_responses_client_options_to_kiro_fields() {
        use stravia_protocol_codec::registry::ProtocolRegistry;

        let registry = ProtocolRegistry::global();
        let endpoint = registry
            .resolve_ingress_route("POST", "/v1/responses")
            .unwrap();
        let adapter = registry.adapter(&endpoint).unwrap();
        let mut metadata = stravia_vendor_sdk::ModelMetadata::default();
        metadata
            .extensions
            .insert("kiro_effort_group".into(), json!("output_config"));
        metadata
            .extensions
            .insert("reasoning_efforts".into(), json!(["high", "xhigh"]));
        let tool = json!({
            "type": "function", "name": "read_file", "strict": true,
            "parameters": {
                "type": "object", "properties": {"path": {"type": "string"}},
                "required": ["path"], "additionalProperties": false
            }
        });
        for options in [
            json!({"reasoning": {"effort": "xhigh", "summary": "auto"}}),
            json!({"store": false}),
            json!({"prompt_cache_key": "synthetic-cache"}),
            json!({"tools": [tool.clone()]}),
            json!({
                "temperature": 0.2, "max_output_tokens": 100,
                "tool_choice": "required", "parallel_tool_calls": false,
                "text": {"format": {
                    "type": "json_schema", "name": "answer", "strict": true,
                    "schema": {"type": "object", "properties": {"answer": {"type": "string"}}, "required": ["answer"], "additionalProperties": false}
                }},
                "tools": [{"type": "function", "name": "read_file", "defer_loading": true, "parameters": tool["parameters"]}]
            }),
            json!({
                "reasoning": {"effort": "xhigh", "summary": "auto"},
                "store": false, "prompt_cache_key": "synthetic-cache", "tools": [tool.clone()]
            }),
        ] {
            let mut source = json!({
                "model": "default", "input": "Hello", "instructions": "Be concise.",
                "stream": true, "include": ["reasoning.encrypted_content"]
            });
            source
                .as_object_mut()
                .unwrap()
                .extend(options.as_object().unwrap().clone());
            let request = adapter.decode_request(source).unwrap();
            let body = super::encode(
                &request,
                "claude-sonnet-5.5",
                "scoped-id",
                Some(&metadata),
                true,
            )
            .unwrap_or_else(|error| panic!("options {options}: {error:?}"));
            let state = &body["conversationState"];
            assert_eq!(
                state["history"][0]["userInputMessage"]["content"],
                "Be concise."
            );
            assert_eq!(
                state["currentMessage"]["userInputMessage"]["content"],
                "Hello"
            );
            if options.get("reasoning").is_some() {
                assert_eq!(
                    body["additionalModelRequestFields"],
                    json!({"output_config": {"effort": "xhigh"}})
                );
            }
            if options.get("tools").is_some() {
                let context =
                    &state["currentMessage"]["userInputMessage"]["userInputMessageContext"];
                assert_eq!(
                    context["tools"],
                    json!([{
                        "toolSpecification": {
                            "name": "read_file", "description": "read_file",
                            "inputSchema": {"json": tool["parameters"]}
                        }
                    }])
                );
            }
            for field in [
                "store",
                "prompt_cache_key",
                "reasoning",
                "temperature",
                "max_output_tokens",
                "tool_choice",
                "parallel_tool_calls",
                "text",
            ] {
                assert!(body.get(field).is_none(), "unexpected Kiro field {field}");
            }
        }
    }

    #[test]
    fn constructs_conversation_and_preserves_model_and_scoped_id() {
        let mut req = request(json!([
            {"role":"system","content":"System"},
            {"role":"user","content":"Hello"},
            {"role":"assistant","content":"Hi"},
            {"role":"user","content":"Next"}
        ]));
        req.instructions = Some("Instruction".into());
        let body = encode(&req, "qwen3-coder-next", "scoped-id").unwrap();
        assert!(body.get("systemPrompt").is_none());
        let state = &body["conversationState"];
        assert_eq!(
            state["history"][0]["userInputMessage"]["content"],
            "Instruction\n\nSystem"
        );
        assert_eq!(
            state["history"][0]["userInputMessage"]["modelId"],
            "qwen3-coder-next"
        );
        assert_eq!(
            state["history"][0]["userInputMessage"]["origin"],
            "KIRO_CLI"
        );
        assert_eq!(
            state["history"][1]["assistantResponseMessage"]["content"],
            "I will follow these instructions."
        );
        assert_eq!(state["history"][2]["userInputMessage"]["content"], "Hello");
        assert_eq!(
            state["history"][2]["userInputMessage"]["origin"],
            "KIRO_CLI"
        );
        let tui: Value =
            serde_json::from_str(include_str!("../kiro-cli-http-contract.json")).unwrap();
        assert_eq!(body["agentMode"], tui["agentMode"]);
        assert_eq!(state["agentTaskType"], tui["agentTaskType"]);
        assert_eq!(
            state["history"][3]["assistantResponseMessage"]["content"],
            "Hi"
        );
        assert_eq!(
            state["currentMessage"]["userInputMessage"]["modelId"],
            "qwen3-coder-next"
        );
        assert_eq!(state["conversationId"], "scoped-id");
        assert_eq!(state["rootConversationId"], "scoped-id");

        // When user injection is disabled, instructions stay in top-level systemPrompt.
        let legacy = super::encode(&req, "qwen3-coder-next", "scoped-id", None, false).unwrap();
        assert_eq!(legacy["systemPrompt"], "Instruction\n\nSystem");
        assert_eq!(
            legacy["conversationState"]["history"][0]["userInputMessage"]["content"],
            "Hello"
        );
    }

    #[test]
    fn continues_anthropic_agent_with_thinking_and_parallel_tool_results() {
        use stravia_protocol_codec::registry::ProtocolRegistry;

        let registry = ProtocolRegistry::global();
        let endpoint = registry
            .resolve_ingress_route("POST", "/v1/messages")
            .unwrap();
        let request = registry
            .adapter(&endpoint)
            .unwrap()
            .decode_request(json!({
                "model":"source", "max_tokens":256,
                "messages":[
                    {"role":"user","content":"Investigate"},
                    {"role":"assistant","content":[
                        {"type":"thinking","thinking":"plan","signature":"signed"},
                        {"type":"text","text":"Checking"},
                        {"type":"tool_use","id":"a","name":"Agent","input":{"prompt":"read"},"cache_control":{"type":"ephemeral"}},
                        {"type":"tool_use","id":"b","name":"Agent","input":{"prompt":"search"}}
                    ]},
                    {"role":"user","content":[
                        {"type":"tool_result","tool_use_id":"b","is_error":true,"content":"failed"},
                        {"type":"tool_result","tool_use_id":"a","content":[
                            {"type":"text","text":"first"},{"type":"text","text":"second","cache_control":{"type":"ephemeral"}}
                        ]},
                        {"type":"text","text":"Summarize"}
                    ]}
                ]
            }))
            .unwrap();
        let body = encode(&request, "model", "session").unwrap();
        let state = &body["conversationState"];
        assert_eq!(
            state["history"][1]["assistantResponseMessage"],
            json!({
                "content":"Checking",
                "reasoningContent":{"reasoningText":{"text":"plan","signature":"signed"}},
                "toolUses":[
                    {"toolUseId":"a","name":"Agent","input":{"prompt":"read"}},
                    {"toolUseId":"b","name":"Agent","input":{"prompt":"search"}}
                ]
            })
        );
        let current = &state["currentMessage"]["userInputMessage"];
        assert_eq!(current["content"], "Summarize");
        assert_eq!(
            current["userInputMessageContext"]["toolResults"],
            json!([
                {"toolUseId":"b","status":"error","content":[{"text":"failed"}]},
                {"toolUseId":"a","status":"success","content":[{"text":"first"},{"text":"second"}]}
            ])
        );
    }

    #[test]
    fn rejects_ambiguous_calls_missing_results_and_unresolved_metadata() {
        let call = json!({"id":"a","name":"Agent","arguments":"{}"});
        let block = json!({"type":"tool_use","id":"a","name":"Agent","input":{}});
        let result = json!({"role":"tool","tool_call_id":"a","content":"ok"});
        let duplicate = "Invalid or duplicate Kiro tool use ID";
        let mismatch = "Kiro tool results must match the preceding assistant tool calls";
        for (blocks, calls, reply, expected) in [
            (
                json!([block, block]),
                json!([call, call]),
                result.clone(),
                duplicate,
            ),
            (
                json!([block]),
                json!([call, call]),
                result.clone(),
                duplicate,
            ),
            (
                json!([block]),
                json!([{"id":"a","name":"Agent","arguments":"{\"other\":1}"}]),
                result.clone(),
                duplicate,
            ),
            (
                json!([block]),
                json!([call]),
                json!({"role":"user","content":"next"}),
                mismatch,
            ),
            (
                json!([block]),
                json!([call]),
                json!({"role":"tool","tool_call_id":"wrong","content":"ok"}),
                mismatch,
            ),
        ] {
            let req = request(json!([
                {"role":"user","content":"q"},
                {"role":"assistant","content":blocks,"tool_calls":calls},
                reply
            ]));
            assert_eq!(encode(&req, "model", "id").unwrap_err().message, expected);
        }
        for meta in [
            json!({"future":true}),
            json!({"__stravia_history_marker_reference":"unrestored"}),
            json!({"reasoning_content":[]}),
        ] {
            let req = request(json!([
                {"role":"user","content":"q"},
                {"role":"assistant","content":"a","meta":meta},
                {"role":"user","content":"next"}
            ]));
            assert_eq!(
                encode(&req, "model", "id").unwrap_err().message,
                "Kiro cannot represent message metadata"
            );
        }
    }

    #[test]
    fn replays_grouped_history_but_rejects_an_unresolved_reference() {
        use stravia_protocol_contract::protocol::ir::response::mark_response_history;
        let mut req = request(json!([
            {"role":"user","content":"q"},
            {"role":"assistant","content":"answer"},
            {"role":"user","content":"next"}
        ]));
        req.items[1].meta =
            Some(stravia_protocol_contract::protocol::ir::AiItemMetadata::boxed(json!("opaque")));
        assert_eq!(
            encode(&req, "model", "id").unwrap_err().message,
            "Kiro cannot represent opaque message metadata"
        );
        req.items[1].meta = None;
        mark_response_history(&mut req.items[1..2], "group");
        let wire = encode(&req, "model", "id").unwrap();
        assert_eq!(
            wire["conversationState"]["history"][1],
            json!({"assistantResponseMessage":{"content":"answer"}})
        );
        let req = request(
            json!([{"role":"user","content":"next","meta":{"__open_responses_item_reference":"missing"}}]),
        );
        assert_eq!(
            encode(&req, "model", "id").unwrap_err().message,
            "Kiro cannot resolve item references"
        );
    }

    #[test]
    fn maps_tool_calls_results_and_definitions() {
        let mut req = request(json!([
            {"role":"user","content":"Find it"},
            {"role":"assistant","content":"", "tool_calls":[{"id":"call-1","name":"lookup","arguments":"{\"q\":1}"}]},
            {"role":"tool","tool_call_id":"call-1","content":"found"}
        ]));
        req.tools = Some(
            serde_json::from_value(
                json!([{"name":"lookup","description":"Find","parameters":{"type":"object"}}]),
            )
            .unwrap(),
        );
        let state = encode(&req, "model", "id").unwrap()["conversationState"].clone();
        assert_eq!(
            state["history"][1]["assistantResponseMessage"]["toolUses"][0],
            json!({"toolUseId":"call-1","name":"lookup","input":{"q":1}})
        );
        let context = &state["currentMessage"]["userInputMessage"]["userInputMessageContext"];
        assert_eq!(context["toolResults"][0]["content"][0]["text"], "found");
        assert_eq!(
            context["tools"][0]["toolSpecification"]["inputSchema"]["json"]["type"],
            "object"
        );
    }

    #[test]
    fn successive_reads_move_parallel_results_into_history() {
        let turns: Value = serde_json::from_str(include_str!("../kiro-cli-turns.json")).unwrap();
        let req = request(json!([
            {"role":"user","content":"Read"},
            {"role":"assistant","content":"First","tool_calls":[
                {"id":"call1","name":"read_file","arguments":"{\"path\":\"f1.txt\"}"},
                {"id":"call2","name":"read_file","arguments":"{\"path\":\"f2.txt\"}"}
            ]},
            {"role":"tool","tool_call_id":"call1","content":"fixture1"},
            {"role":"tool","tool_call_id":"call2","content":"fixture2"},
            {"role":"assistant","content":"Second","tool_calls":[
                {"id":"call3","name":"read_file","arguments":"{\"path\":\"f3.txt\"}"}
            ]},
            {"role":"tool","tool_call_id":"call3","content":"fixture3"}
        ]));
        let body = encode(&req, "model", "session").unwrap();
        let state = &body["conversationState"];
        for (index, message) in [&state["history"][2], &state["currentMessage"]]
            .iter()
            .enumerate()
        {
            let results = &message["userInputMessage"]["userInputMessageContext"]["toolResults"];
            assert_eq!(results, &turns["toolResults"][index]);
            let calls = &state["history"][index * 2 + 1]["assistantResponseMessage"]["toolUses"];
            for (i, result) in results.as_array().unwrap().iter().enumerate() {
                assert_eq!(calls[i]["toolUseId"], result["toolUseId"]);
            }
        }
    }

    #[test]
    fn preserves_tool_result_in_history_on_next_user_turn() {
        let req = request(json!([
            {"role":"user","content":"Read the synthetic input file."},
            {"role":"assistant","content":"Checking the file.","tool_calls":[{"id":"synthetic-tool-1","name":"read_file","arguments":"{\"path\":\"/workspace/input.txt\"}"}]},
            {"role":"tool","tool_call_id":"synthetic-tool-1","content":"synthetic file contents"},
            {"role":"assistant","content":"Synthetic file answer."},
            {"role":"user","content":"Next synthetic turn."}
        ]));
        let state = encode(&req, "model", "session-id").unwrap()["conversationState"].clone();
        assert_eq!(
            state["history"][1]["assistantResponseMessage"],
            json!({
                "content":"Checking the file.",
                "toolUses":[{"toolUseId":"synthetic-tool-1","name":"read_file","input":{"path":"/workspace/input.txt"}}]
            })
        );
        assert_eq!(
            state["history"][2]["userInputMessage"],
            json!({
                "content":"", "origin":"KIRO_CLI", "modelId":"model",
                "userInputMessageContext":{"toolResults":[{"toolUseId":"synthetic-tool-1","content":[{"text":"synthetic file contents"}],"status":"success"}]}
            })
        );
        assert_eq!(
            state["history"][3]["assistantResponseMessage"]["content"],
            "Synthetic file answer."
        );
        assert_eq!(
            state["currentMessage"]["userInputMessage"]["content"],
            "Next synthetic turn."
        );
    }

    #[test]
    fn maps_anthropic_tool_result_blocks_and_default_options() {
        let mut req = request(json!([
            {"role":"user","content":"Find it"},
            {"role":"assistant","content":[{"type":"tool_use","id":"call-1","name":"lookup","input":{}}]},
            {"role":"tool","tool_call_id":"call-1","content":[{"type":"tool_result","tool_use_id":"call-1","content":[{"type":"text","text":"failed"}],"content_kind":"content_blocks","is_error":true}],
             "meta":{"__stravia_tool_result_content_kind":"content_blocks"}}
        ]));
        req.tools = Some(serde_json::from_value(json!([{"name":"lookup","parameters":{"type":"object"},"strict":false,"defer_loading":false}])).unwrap());
        req.response_format = Some(ResponseFormat::Text);
        req.parameters.session.id = Some("host-local".into());
        let state = encode(&req, "model", "scoped-id").unwrap()["conversationState"].clone();
        let result = &state["currentMessage"]["userInputMessage"]["userInputMessageContext"]["toolResults"]
            [0];
        assert_eq!(result["content"], json!([{"text":"failed"}]));
        assert_eq!(result["status"], "error");
        assert_eq!(state["conversationId"], "scoped-id");
    }

    #[test]
    fn maps_user_media_in_current_and_history() {
        let req = request(json!([
            {"role":"user","content":[
                {"type":"image","source":{"type":"base64","media_type":"image/png","data":"aGk="},"detail":"auto"},
                {"type":"document","source":{"type":"base64_pdf","data":"JVBERi0x"},"title":"report.pdf"}
            ]},
            {"role":"assistant","content":"OK"},
            {"role":"user","content":[
                {"type":"file","source":{"type":"base64","media_type":"text/plain","data":"aGk="}},
                {"type":"file","source":{"type":"base64","media_type":"text/plain","data":"Ynll"}},
                {"type":"document","source":{"type":"plain_text","data":"hi"},"title":"notes.txt"}
            ]}
        ]));
        let body = encode(&req, "model", "id").unwrap();
        let state = &body["conversationState"];
        assert_eq!(
            state["history"][0]["userInputMessage"]["images"],
            json!([{"format":"png","source":{"bytes":"aGk="}}])
        );
        assert_eq!(
            state["history"][0]["userInputMessage"]["documents"],
            json!([{"name":"report","format":"pdf","source":{"bytes":"JVBERi0x"}}])
        );
        assert_eq!(
            state["currentMessage"]["userInputMessage"]["documents"],
            json!([
                {"name":"document","format":"txt","source":{"bytes":"aGk="}},
                {"name":"document (2)","format":"txt","source":{"bytes":"Ynll"}},
                {"name":"notes","format":"txt","source":{"bytes":"aGk="}}
            ])
        );
    }

    #[test]
    fn rejects_unrepresentable_media() {
        for block in [
            json!({"type":"image","source":{"type":"url","url":"https://example.test/image.png"}}),
            json!({"type":"image","source":{"type":"base64","media_type":"image/png","data":"not base64"}}),
            json!({"type":"document","source":{"type":"base64_pdf","data":"aGk="}}),
            json!({"type":"document","source":{"type":"base64_pdf","data":"JVBERi0x"},"context":"context"}),
        ] {
            assert!(
                encode(
                    &request(json!([{"role":"user","content":[block]}])),
                    "model",
                    "id"
                )
                .is_err()
            );
        }
    }

    #[test]
    fn maps_only_declared_effort_to_catalog_field() {
        use stravia_protocol_contract::thinking::{TargetThinkingControl, ThinkingLevel};
        let mut req = request(json!([{"role":"user","content":"hello"}]));
        req.reasoning.level = Some(ThinkingLevel::Low);
        let mut meta = stravia_vendor_sdk::ModelMetadata::default();
        meta.extensions
            .insert("reasoning_efforts".into(), json!(["low", "high"]));
        for group in ["output_config", "reasoning"] {
            meta.extensions
                .insert("kiro_effort_group".into(), json!(group));
            let body = super::encode(&req, "model", "id", Some(&meta), true).unwrap();
            assert_eq!(body["additionalModelRequestFields"][group]["effort"], "low");
            req.reasoning.target_control = Some(TargetThinkingControl::Effort {
                value: "high".into(),
            });
            let body = super::encode(&req, "model", "id", Some(&meta), true).unwrap();
            assert_eq!(
                body["additionalModelRequestFields"][group]["effort"],
                "high"
            );
            req.reasoning.target_control = None;
        }
        assert!(super::encode(&req, "model", "id", None, true).is_err());
        meta.extensions
            .insert("kiro_effort_group".into(), json!("thinking"));
        assert!(super::encode(&req, "model", "id", Some(&meta), true).is_err());
        meta.extensions
            .insert("kiro_effort_group".into(), json!("reasoning"));
        req.reasoning.level = Some(ThinkingLevel::Medium);
        assert!(super::encode(&req, "model", "id", Some(&meta), true).is_err());
        req.reasoning.level = Some(ThinkingLevel::Off);
        assert!(super::encode(&req, "model", "id", Some(&meta), true).is_err());
        meta.extensions
            .insert("reasoning_efforts".into(), json!(["none", "low", "high"]));
        let body = super::encode(&req, "model", "id", Some(&meta), true).unwrap();
        assert_eq!(
            body["additionalModelRequestFields"],
            json!({"reasoning": {"effort": "none"}})
        );
        req.reasoning.target_control = Some(TargetThinkingControl::Hidden);
        let body = super::encode(&req, "model", "id", Some(&meta), true).unwrap();
        assert!(body.get("additionalModelRequestFields").is_none());
    }

    #[test]
    fn maps_thinking_toggle_and_pure_toggle_models() {
        use stravia_protocol_contract::thinking::{TargetThinkingControl, ThinkingLevel};
        let mut req = request(json!([{"role":"user","content":"hello"}]));
        let mut meta = stravia_vendor_sdk::ModelMetadata::default();
        meta.extensions
            .insert("kiro_effort_group".into(), json!("output_config"));
        meta.extensions.insert(
            "reasoning_efforts".into(),
            json!(["none", "low", "medium", "high", "max"]),
        );
        meta.extensions
            .insert("kiro_thinking_toggleable".into(), json!(true));

        // Route 的 off 等级使用 canonical effort none；不能把 none 发进 output_config。
        req.reasoning.target_control = Some(TargetThinkingControl::Effort {
            value: "none".into(),
        });
        let body = super::encode(&req, "model", "id", Some(&meta), true).unwrap();
        assert_eq!(
            body["additionalModelRequestFields"],
            json!({"thinking": {"type": "disabled"}})
        );

        req.reasoning.target_control = None;
        req.reasoning.level = Some(ThinkingLevel::High);
        for group in ["output_config", "reasoning"] {
            meta.extensions
                .insert("kiro_effort_group".into(), json!(group));
            let body = super::encode(&req, "model", "id", Some(&meta), true).unwrap();
            assert_eq!(
                body["additionalModelRequestFields"],
                json!({(group): {"effort": "high"}, "thinking": {"type": "adaptive"}})
            );
        }

        // Pure toggle Kiro model without kiro_effort_group: off -> disabled, high -> adaptive.
        meta.extensions.remove("kiro_effort_group");
        meta.extensions
            .insert("reasoning_efforts".into(), json!(["none", "high"]));
        req.reasoning.level = Some(ThinkingLevel::Off);
        let body = super::encode(&req, "model", "id", Some(&meta), true).unwrap();
        assert_eq!(
            body["additionalModelRequestFields"],
            json!({"thinking": {"type": "disabled"}})
        );
        req.reasoning.target_control = Some(TargetThinkingControl::Effort {
            value: "high".into(),
        });
        let body = super::encode(&req, "model", "id", Some(&meta), true).unwrap();
        assert_eq!(
            body["additionalModelRequestFields"],
            json!({"thinking": {"type": "adaptive"}})
        );
    }

    #[test]
    fn replays_signed_and_redacted_reasoning_and_preserves_public_text() {
        let req = request(json!([
            {"role":"user","content":"q1"},
            {"role":"assistant","content":[
                {"type":"thinking","thinking":"step 1","signature":"sig-1"},
                {"type":"text","text":"a1"}
            ]},
            {"role":"user","content":"q2"},
            {"role":"assistant","content":[
                {"type":"thinking","thinking":"unsigned step"},
                {"type":"reasoning","summary":[" summary"],"content":[" detail"],"encrypted_content":"opaque"},
                {"type":"reasoning","summary":[],"content":[],"encrypted_content":"secret"},
                {"type":"text","text":"a2"}
            ]},
            {"role":"user","content":"q3"},
            {"role":"assistant","content":[
                {"type":"redacted_thinking","data":"c2VjcmV0"},
                {"type":"text","text":"a3"}
            ]},
            {"role":"user","content":"q4"}
        ]));
        let body = encode(&req, "model", "id").unwrap();
        let history = body["conversationState"]["history"].as_array().unwrap();
        assert_eq!(
            history[1]["assistantResponseMessage"]["reasoningContent"],
            json!({"reasoningText": {"text": "step 1", "signature": "sig-1"}})
        );
        assert_eq!(
            history[3]["assistantResponseMessage"],
            json!({"content":"unsigned step summary detaila2"})
        );
        assert_eq!(
            history[5]["assistantResponseMessage"]["reasoningContent"],
            json!({"redactedContent": "c2VjcmV0"})
        );
    }

    #[test]
    fn duplicate_calls_within_one_projection_are_still_invalid() {
        let req = request(json!([
            {"role":"user","content":"q"},
            {"role":"assistant","content":"","tool_calls":[
                {"id":"a","name":"lookup","arguments":"{}"},
                {"id":"a","name":"lookup","arguments":"{}"}
            ]},
            {"role":"tool","tool_call_id":"a","content":"result"}
        ]));
        assert_eq!(
            encode(&req, "model", "id").unwrap_err().message,
            "Invalid or duplicate Kiro tool use ID"
        );
    }

    #[test]
    fn rejects_unsupported_media_and_bad_tool_arguments() {
        let req = request(
            json!([{"role":"user","content":[{"type":"audio","source":{"type":"url","url":"https://example.test"}}]}]),
        );
        assert!(encode(&req, "model", "id").is_err());
        let req = request(json!([
            {"role":"user","content":"hello"},
            {"role":"assistant","content":"", "tool_calls":[{"id":"x","name":"f","arguments":"bad"}]},
            {"role":"user","content":"next"}
        ]));
        assert!(encode(&req, "model", "id").is_err());
    }

    #[test]
    fn kiro_egress_wraps_plain_text_tool_calls_and_isolates_internal_and_protocol_native_meta() {
        use stravia_protocol_contract::protocol::ir::{
            AiItem, AiItemMetadata, MessageContent, Role, ToolCall,
        };

        let mut call_item = AiItem::function_call(ToolCall::plain_text(
            "call_kiro_1",
            "exec",
            "node \"\\${p}view.cjs\"",
        ));
        let mut meta = AiItemMetadata::default();
        meta.insert_extension("__stravia_response_history_group", json!("g1"))
            .unwrap();
        meta.insert_extension("__stravia_tool_result_content_kind", json!("json"))
            .unwrap();
        meta.insert_extension("__open_responses_item_fields", json!({"note": "private"}))
            .unwrap();
        call_item.meta = Some(Box::new(meta));

        let user = |text: &str| AiItem {
            role: Role::User,
            content: MessageContent::Text(text.to_owned().into()),
            tool_calls: None,
            tool_call_id: None,
            meta: None,
        };
        let req = AiRequest::new(
            "model",
            vec![
                user("hello"),
                call_item,
                AiItem::function_call_output("call_kiro_1", json!("done")),
                user("next"),
            ],
        );
        let body = encode(&req, "model", "id").expect("kiro encode with PlainText + 3-zone meta");
        let serialized = serde_json::to_string(&body).unwrap();
        assert!(serialized.contains("view.cjs"));
        assert!(!serialized.contains("__stravia_"));
        assert!(!serialized.contains("__open_responses_"));
        assert!(!serialized.contains("__devin_"));
    }
}
