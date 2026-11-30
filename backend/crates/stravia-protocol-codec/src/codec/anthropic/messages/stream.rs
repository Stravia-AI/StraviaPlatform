use anyhow::Result;
use serde_json::Value;

use crate::SseEvent;
use stravia_runtime_contract::protocol::ir::AiItem;
use stravia_runtime_contract::protocol::ir::AiResponse;
use stravia_runtime_contract::protocol::ir::AiStreamDelta;
use stravia_runtime_contract::protocol::ir::ContentBlock;
use stravia_runtime_contract::protocol::ir::MessageContent;
use stravia_runtime_contract::protocol::ir::request::ToolCall;
use stravia_runtime_contract::protocol::ir::usage::ServerToolUsage;
use stravia_runtime_contract::protocol::ir::usage::Usage;

// ── Non-streaming response parser ──

/// Shown when an upstream refusal carries no usable explanation.
const DEFAULT_REFUSAL_MESSAGE: &str = "The model refused to respond to this request.";

/// Client-visible text for a `stop_reason = "refusal"` terminal.
///
/// Only `explanation` is read: the rest of `stop_details` (notably
/// `fallback_credit_token`) is account-side state and must not reach clients.
fn refusal_explanation(stop_details: Option<&Value>) -> String {
    stop_details
        .and_then(|details| details.get("explanation"))
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|explanation| !explanation.is_empty())
        .unwrap_or(DEFAULT_REFUSAL_MESSAGE)
        .to_owned()
}

pub struct AnthropicResponseParser;

impl AnthropicResponseParser {
    pub(crate) fn parse_response(&self, resp: Value) -> Result<AiResponse> {
        anyhow::ensure!(
            resp.get("stop_reason").and_then(Value::as_str) != Some("compaction")
                && !resp
                    .get("content")
                    .and_then(Value::as_array)
                    .is_some_and(|blocks| blocks
                        .iter()
                        .any(
                            |block| block.get("type").and_then(Value::as_str) == Some("compaction")
                        )),
            "Anthropic compaction is unsupported"
        );
        let id = resp
            .get("id")
            .and_then(|v| v.as_str())
            .unwrap_or("")
            .to_string();
        let model = resp
            .get("model")
            .and_then(|v| v.as_str())
            .unwrap_or("")
            .to_string();

        let mut items = Vec::new();
        if let Some(blocks) = resp.get("content").and_then(|c| c.as_array()) {
            for block in blocks {
                match block.get("type").and_then(|t| t.as_str()) {
                    Some("text") => {
                        if let Some(text) = block.get("text").and_then(|t| t.as_str()) {
                            items.push(AiItem::output_text(text));
                        }
                    }
                    Some("thinking") => {
                        let thinking = block
                            .get("thinking")
                            .and_then(Value::as_str)
                            .unwrap_or_default();
                        let signature = block
                            .get("signature")
                            .and_then(Value::as_str)
                            .filter(|signature| !signature.is_empty())
                            .map(str::to_owned);
                        if !thinking.is_empty() || signature.is_some() {
                            items.push(AiItem::thinking(thinking, signature));
                        }
                    }
                    Some("redacted_thinking") => {
                        // 密文是下一轮工具回合必须原样回传的凭据，缺失会令上游返回 400。
                        if let Some(data) = block
                            .get("data")
                            .and_then(Value::as_str)
                            .filter(|data| !data.is_empty())
                        {
                            items.push(AiItem::redacted_thinking(data));
                        }
                    }
                    Some("tool_use") => {
                        if let (Some(tc_id), Some(name)) = (
                            block.get("id").and_then(|v| v.as_str()),
                            block.get("name").and_then(|v| v.as_str()),
                        ) {
                            let input = block
                                .get("input")
                                .cloned()
                                .unwrap_or(Value::Object(Default::default()));
                            items.push(AiItem::function_call(ToolCall {
                                id: (tc_id.to_string()).into(),
                                name: name.to_string(),
                                arguments: input.to_string(),
                            }));
                        }
                    }
                    Some("server_tool_use") => {
                        if let (Some(id), Some(name), Some(input)) = (
                            block.get("id").and_then(Value::as_str),
                            block.get("name").and_then(Value::as_str),
                            block.get("input"),
                        ) {
                            items.push(AiItem {
                                role: stravia_runtime_contract::protocol::ir::Role::Assistant,
                                content: MessageContent::Blocks(vec![
                                    ContentBlock::ServerToolUse {
                                        id: id.to_owned().into(),
                                        name: name.to_owned(),
                                        input: input.clone(),
                                        server_type: Some("server_tool_use".into()),
                                        cache_control: None,
                                    },
                                ]),
                                tool_calls: None,
                                tool_call_id: None,
                                meta: None,
                            });
                        }
                    }
                    Some(
                        kind @ ("web_search_tool_result"
                        | "web_fetch_tool_result"
                        | "code_execution_tool_result"
                        | "bash_code_execution_tool_result"
                        | "text_editor_code_execution_tool_result"
                        | "tool_search_tool_result"),
                    ) => {
                        if let (Some(id), Some(content)) = (
                            block.get("tool_use_id").and_then(Value::as_str),
                            block.get("content"),
                        ) {
                            items.push(AiItem {
                                role: stravia_runtime_contract::protocol::ir::Role::Assistant,
                                content: MessageContent::Blocks(vec![
                                    ContentBlock::ServerToolResult {
                                        tool_use_id: id.to_owned().into(),
                                        content: content.clone(),
                                        content_kind: None,
                                        server_type: Some(kind.to_owned()),
                                        cache_control: None,
                                    },
                                ]),
                                tool_calls: None,
                                tool_call_id: None,
                                meta: None,
                            });
                        }
                    }
                    _ => {}
                }
            }
        }

        let stop_reason = resp
            .get("stop_reason")
            .and_then(|v| v.as_str())
            .map(|r| match r {
                "end_turn" => "stop".to_string(),
                "tool_use" => "tool_calls".to_string(),
                other => other.to_string(),
            });
        if stop_reason.as_deref() == Some("refusal") {
            items.push(AiItem::refusal(refusal_explanation(
                resp.get("stop_details"),
            )));
        }

        let usage = extract_anthropic_usage(&resp);

        let mut ai_resp = AiResponse::new(id, model);
        ai_resp.items = items;
        ai_resp.stop_reason = stop_reason;
        ai_resp.usage = usage;
        Ok(ai_resp)
    }
}

// ── Non-streaming response formatter ──

pub struct AnthropicResponseFormatter;

fn public_reasoning_text(summary: &[String], content: &[String]) -> String {
    let mut thinking = String::new();
    for text in summary
        .iter()
        .chain(content)
        .filter(|text| !text.is_empty())
    {
        if !thinking.is_empty() {
            thinking.push('\n');
        }
        thinking.push_str(text);
    }
    thinking
}

pub fn normalize_client_history_item(item: &mut AiItem) {
    let MessageContent::Blocks(blocks) = &mut item.content else {
        return;
    };
    for block in blocks {
        match block {
            ContentBlock::Reasoning {
                summary, content, ..
            } => {
                let thinking = public_reasoning_text(summary, content);
                *block = ContentBlock::Thinking {
                    thinking,
                    signature: None,
                };
            }
            ContentBlock::Refusal { refusal } => {
                *block = ContentBlock::Text {
                    text: std::mem::take(refusal).into(),
                    cache_control: None,
                };
            }
            _ => {}
        }
    }
}

impl AnthropicResponseFormatter {
    pub(crate) fn format_response(&self, resp: &AiResponse) -> Value {
        if resp.stop_reason.as_deref() == Some("compaction") || resp.items.iter().any(|item| item.is_compaction() || item.is_compaction_trigger() || matches!(&item.content, MessageContent::Blocks(blocks) if blocks.iter().any(|block| matches!(block, ContentBlock::Compaction { .. } | ContentBlock::CompactionTrigger {})))) {
            return serde_json::json!({"type": "error", "error": {"type": "invalid_request_error", "message": "Anthropic compaction is unsupported"}});
        }
        let mut content = Vec::new();
        let mut web_search_requests: u32 = 0;

        for item in &resp.items {
            if let MessageContent::Blocks(blocks) = &item.content {
                for block in blocks {
                    match block {
                        ContentBlock::RedactedThinking { data } => content
                            .push(serde_json::json!({"type": "redacted_thinking", "data": data})),
                        ContentBlock::ServerToolUse {
                            id,
                            name,
                            input,
                            server_type,
                            ..
                        } => {
                            if name == "web_search" {
                                web_search_requests = web_search_requests.saturating_add(1);
                            }
                            content.push(serde_json::json!({
                                "type": server_type.as_deref().unwrap_or("server_tool_use"),
                                "id": id, "name": name, "input": input,
                            }));
                        }
                        ContentBlock::ServerToolResult {
                            tool_use_id,
                            content: result,
                            server_type: Some(kind),
                            ..
                        } => {
                            content.push(serde_json::json!({
                                "type": kind, "tool_use_id": tool_use_id, "content": result,
                            }));
                        }
                        _ => {}
                    }
                }
            }
            if let Some((reasoning, signature)) = item.thinking_ref() {
                if reasoning.is_empty() {
                    continue;
                }
                let mut block = serde_json::json!({
                    "type": "thinking",
                    "thinking": reasoning,
                });
                if let Some(signature) = signature.filter(|value| !value.trim().is_empty()) {
                    block
                        .as_object_mut()
                        .expect("thinking block is an object")
                        .insert("signature".into(), serde_json::json!(signature));
                }
                content.push(block);
            } else if let Some((summary, body, _)) = item.reasoning_ref() {
                let thinking = public_reasoning_text(summary, body);
                if !thinking.is_empty() {
                    content.push(serde_json::json!({"type": "thinking", "thinking": thinking}));
                }
            } else if let Some(text) = item.output_text_ref() {
                if !text.is_empty() {
                    content.push(serde_json::json!({"type": "text", "text": text}));
                }
            } else if let Some(refusal) = item.refusal_ref() {
                // 拒答没有对应的内容块类型；以文本呈现，终止原因由 stop_reason 承载。
                if !refusal.is_empty() {
                    content.push(serde_json::json!({"type": "text", "text": refusal}));
                }
            } else if let Some(call) = item.function_call_ref() {
                let Ok(input) = serde_json::from_str::<Value>(&call.arguments) else {
                    continue;
                };
                if !input.is_object() {
                    continue;
                }
                content.push(serde_json::json!({
                    "type": "tool_use",
                    "id": call.id,
                    "name": call.name,
                    "input": input,
                }));
            }
        }

        let stop_reason = resp.stop_reason.as_deref().map(|reason| match reason {
            "stop" => "end_turn",
            "length" => "max_tokens",
            "tool_calls" => "tool_use",
            other => other,
        });

        let mut usage = serde_json::json!({
            "input_tokens": anthropic_input_tokens(&resp.usage),
            "output_tokens": resp.usage.completion_tokens,
        });
        extend_usage_json_with_web_search(&mut usage, &resp.usage, web_search_requests);

        serde_json::json!({
            "id": resp.id,
            "type": "message",
            "role": "assistant",
            "content": content,
            "model": resp.model,
            "stop_reason": stop_reason,
            "usage": usage
        })
    }
}

// ── Stream parser (upstream Anthropic SSE → deltas) ──

pub struct AnthropicStreamParser {
    buffer: String,
    usage: AnthropicStreamUsage,
}

/// Anthropic reports cumulative usage fields across message_start/message_delta,
/// rather than repeating the complete usage object in every event.
#[derive(Default)]
struct AnthropicStreamUsage {
    usage: Usage,
    input_tokens: Option<u32>,
    output_tokens: Option<u32>,
}

impl AnthropicStreamUsage {
    fn update(&mut self, value: &Value) -> Usage {
        let Some(raw) = value.get("usage") else {
            return self.usage.clone();
        };
        let count = |key| raw.get(key).and_then(Value::as_u64).map(|n| n as u32);
        self.input_tokens = count("input_tokens").or(self.input_tokens);
        self.output_tokens = count("output_tokens").or(self.output_tokens);
        let reported = extract_anthropic_usage(value);
        self.usage.cache_read_tokens = reported.cache_read_tokens.or(self.usage.cache_read_tokens);
        self.usage.cache_creation_tokens = reported
            .cache_creation_tokens
            .or(self.usage.cache_creation_tokens);
        if reported.server_tool_use.is_some() {
            self.usage.server_tool_use = reported.server_tool_use;
        }
        self.usage.prompt_tokens = self
            .input_tokens
            .unwrap_or(0)
            .saturating_add(self.usage.cache_read_tokens.unwrap_or(0))
            .saturating_add(self.usage.cache_creation_tokens.unwrap_or(0));
        self.usage.completion_tokens = self.output_tokens.unwrap_or(0);
        self.usage.required_components_known =
            self.input_tokens.is_some() && self.output_tokens.is_some();
        self.usage.total_tokens = if self.usage.required_components_known {
            self.usage
                .prompt_tokens
                .saturating_add(self.usage.completion_tokens)
        } else {
            0
        };
        self.usage.clone()
    }
}

impl Default for AnthropicStreamParser {
    fn default() -> Self {
        Self::new()
    }
}

impl AnthropicStreamParser {
    pub fn new() -> Self {
        Self {
            buffer: String::new(),
            usage: AnthropicStreamUsage::default(),
        }
    }
}

impl AnthropicStreamParser {
    pub(crate) fn parse_chunk(&mut self, raw: &str) -> Result<Vec<AiStreamDelta>> {
        let mut deltas = Vec::new();

        let mut buffer = std::mem::take(&mut self.buffer);
        let result = crate::consume_sse_frames(&mut buffer, raw, |block| {
            let mut event_type = None;
            let mut data_str = None;

            for line in block.lines() {
                if let Some(ev) = line.strip_prefix("event: ") {
                    event_type = Some(ev.trim());
                } else if let Some(d) = line.strip_prefix("data: ") {
                    data_str = Some(d.trim());
                }
            }

            if let Some(data) = data_str
                && let Ok(json) = serde_json::from_str::<Value>(data)
            {
                anyhow::ensure!(
                    json.pointer("/content_block/type").and_then(Value::as_str)
                        != Some("compaction")
                        && json.pointer("/delta/stop_reason").and_then(Value::as_str)
                            != Some("compaction")
                        && !json
                            .pointer("/message/content")
                            .and_then(Value::as_array)
                            .is_some_and(|blocks| blocks
                                .iter()
                                .any(|block| block.get("type").and_then(Value::as_str)
                                    == Some("compaction"))),
                    "Anthropic compaction is unsupported"
                );
                parse_anthropic_event(event_type, &json, &mut self.usage, &mut deltas);
            }
            Ok(())
        });
        self.buffer = buffer;
        result?;
        Ok(deltas)
    }

    pub(crate) fn finish(&mut self) -> Result<Vec<AiStreamDelta>> {
        if self.buffer.trim().is_empty() {
            return Ok(vec![]);
        }
        self.buffer.push_str("\n\n");
        self.parse_chunk("")
    }
}

fn parse_anthropic_event(
    event_type: Option<&str>,
    data: &Value,
    usage: &mut AnthropicStreamUsage,
    deltas: &mut Vec<AiStreamDelta>,
) {
    match event_type {
        Some("message_start") => {
            if let Some(msg) = data.get("message") {
                let id = msg
                    .get("id")
                    .and_then(|v| v.as_str())
                    .unwrap_or("")
                    .to_string();
                let model = msg
                    .get("model")
                    .and_then(|v| v.as_str())
                    .unwrap_or("")
                    .to_string();
                // Usage BEFORE MessageStart so the formatter has the correct
                // input_tokens available when it emits the message_start SSE event.
                *usage = AnthropicStreamUsage::default();
                let u = usage.update(msg);
                if u.required_components_known
                    || u.prompt_tokens > 0
                    || u.cache_read_tokens.is_some()
                    || u.cache_creation_tokens.is_some()
                    || u.server_tool_use.is_some()
                {
                    deltas.push(AiStreamDelta::Usage(u));
                }
                deltas.push(AiStreamDelta::MessageStart { id, model });
            }
        }
        Some("content_block_start") => {
            let idx = data.get("index").and_then(|v| v.as_u64()).unwrap_or(0) as usize;
            if let Some(block) = data.get("content_block") {
                match block.get("type").and_then(|t| t.as_str()) {
                    Some("tool_use") => {
                        let id = block
                            .get("id")
                            .and_then(|v| v.as_str())
                            .unwrap_or("")
                            .to_string();
                        let name = block
                            .get("name")
                            .and_then(|v| v.as_str())
                            .unwrap_or("")
                            .to_string();
                        deltas.push(AiStreamDelta::ToolCallStart {
                            index: idx,
                            id,
                            name,
                        });
                    }
                    // redacted_thinking 的 content_block_start 已带完整密文，没有后续 delta，
                    // 因此直接作为已完成的类型化 item 交付，而不是 Unknown 透传。
                    Some("redacted_thinking") => {
                        if let Some(data) = block
                            .get("data")
                            .and_then(|v| v.as_str())
                            .filter(|data| !data.is_empty())
                        {
                            deltas.push(AiStreamDelta::ItemDone {
                                index: idx,
                                item: AiItem::redacted_thinking(data),
                            });
                        }
                    }
                    // 无正文的签名思考也必须先占位，否则投影直到收尾才补出
                    // Marker，已交付的工具调用会越过它，下一轮回放顺序失真。
                    Some("thinking") => {
                        deltas.push(AiStreamDelta::ThinkingDelta(String::new()));
                    }
                    Some("text") => {}
                    // Anthropic server-side tool blocks (web_search, code_execution,
                    // mcp_tool_use, etc.) and any future block types not yet known:
                    // forward verbatim so downstream clients receive the full event.
                    _ => {
                        deltas.push(AiStreamDelta::Unknown {
                            raw: format!("event: content_block_start\ndata: {data}"),
                        });
                    }
                }
            }
        }
        Some("content_block_delta") => {
            if let Some(delta) = data.get("delta") {
                match delta.get("type").and_then(|t| t.as_str()) {
                    Some("text_delta") => {
                        if let Some(text) = delta.get("text").and_then(|t| t.as_str()) {
                            deltas.push(AiStreamDelta::TextDelta(text.to_string()));
                        }
                    }
                    Some("thinking_delta") => {
                        // Produced by Ollama and native Anthropic thinking models.
                        if let Some(text) = delta
                            .get("thinking")
                            .and_then(|t| t.as_str())
                            .filter(|text| !text.is_empty())
                        {
                            deltas.push(AiStreamDelta::ThinkingDelta(text.to_string()));
                        }
                    }
                    Some("signature_delta") => {
                        if let Some(signature) = delta
                            .get("signature")
                            .and_then(|t| t.as_str())
                            .filter(|signature| !signature.is_empty())
                        {
                            deltas.push(AiStreamDelta::ThinkingSignature(signature.to_string()));
                        }
                    }
                    Some("input_json_delta") => {
                        if let Some(json) = delta.get("partial_json").and_then(|t| t.as_str()) {
                            let idx =
                                data.get("index").and_then(|v| v.as_u64()).unwrap_or(0) as usize;
                            deltas.push(AiStreamDelta::ToolCallDelta {
                                index: idx,
                                arguments: json.to_string(),
                            });
                        }
                    }
                    // Unknown delta types (e.g. web_search_tool_result_delta,
                    // citations_delta, code_execution_tool_result_delta):
                    // forward verbatim.
                    _ => {
                        deltas.push(AiStreamDelta::Unknown {
                            raw: format!("event: content_block_delta\ndata: {data}"),
                        });
                    }
                }
            }
        }
        Some("message_delta") => {
            // Usage BEFORE Done: the formatter emits message_delta SSE on Done,
            // so self.usage must already reflect the final counts.
            // Also read input_tokens here — ZhipuAI and others publish the real
            // value in message_delta.usage rather than message_start.usage.
            let u = usage.update(data);
            if u.required_components_known
                || u.prompt_tokens > 0
                || u.completion_tokens > 0
                || u.cache_read_tokens.is_some()
                || u.cache_creation_tokens.is_some()
                || u.server_tool_use.is_some()
            {
                deltas.push(AiStreamDelta::Usage(u));
            }
            if let Some(delta) = data.get("delta")
                && let Some(reason) = delta.get("stop_reason").and_then(|v| v.as_str())
            {
                let normalized = match reason {
                    "end_turn" => "stop",
                    "tool_use" => "tool_calls",
                    other => other,
                };
                if normalized == "refusal" {
                    deltas.push(AiStreamDelta::RefusalDelta(refusal_explanation(
                        delta.get("stop_details"),
                    )));
                }
                deltas.push(AiStreamDelta::Done {
                    stop_reason: normalized.to_string(),
                });
            }
        }
        Some("ping") | Some("content_block_stop") | Some("message_stop") => {}
        // Unknown top-level event types: forward verbatim so no data is dropped.
        Some(ev) => {
            deltas.push(AiStreamDelta::Unknown {
                raw: format!("event: {ev}\ndata: {data}"),
            });
        }
        None => {}
    }
}

// ── Stream formatter (deltas → Anthropic SSE) ──

pub struct AnthropicStreamFormatter {
    usage: Usage,
    id: String,
    model: String,
    block_index: usize,
    in_thinking_block: bool,
    in_text_block: bool,
    in_tool_block: bool,
    message_started: bool,
    emitted_web_search_requests: u32,
}

impl Default for AnthropicStreamFormatter {
    fn default() -> Self {
        Self::new()
    }
}

impl AnthropicStreamFormatter {
    pub fn new() -> Self {
        Self {
            usage: Usage::default(),
            id: stravia_runtime_contract::identifier::new_id(),
            model: String::new(),
            block_index: 0,
            in_thinking_block: false,
            in_text_block: false,
            in_tool_block: false,
            message_started: false,
            emitted_web_search_requests: 0,
        }
    }

    fn ensure_message_start(&mut self, events: &mut Vec<SseEvent>) {
        if self.message_started {
            return;
        }
        self.message_started = true;
        let mut usage = serde_json::json!({
            "input_tokens": anthropic_input_tokens(&self.usage),
            "output_tokens": 0
        });
        extend_usage_json(&mut usage, &self.usage);
        let msg_start = serde_json::json!({
            "type": "message_start",
            "message": {
                "id": self.id,
                "type": "message",
                "role": "assistant",
                "content": [],
                "model": self.model,
                "stop_reason": null,
                "usage": usage
            }
        });
        events.push(SseEvent::new(Some("message_start"), msg_start.to_string()));
        events.push(SseEvent::new(Some("ping"), r#"{"type":"ping"}"#));
    }
}

impl AnthropicStreamFormatter {
    pub(crate) fn format_deltas(&mut self, deltas: &[AiStreamDelta]) -> Vec<SseEvent> {
        if deltas.iter().any(|delta| matches!(delta, AiStreamDelta::ItemDone { item, .. } if item.is_compaction() || item.is_compaction_trigger() || matches!(&item.content, MessageContent::Blocks(blocks) if blocks.iter().any(|block| matches!(block, ContentBlock::Compaction { .. } | ContentBlock::CompactionTrigger {})))) || matches!(delta, AiStreamDelta::Done { stop_reason } if stop_reason == "compaction")) {
            return vec![SseEvent::new(Some("error"), serde_json::json!({"type": "error", "error": {"type": "invalid_request_error", "message": "Anthropic compaction is unsupported"}}).to_string())];
        }
        let mut events = Vec::new();

        for delta in deltas {
            match delta {
                AiStreamDelta::MessageStart { id, model } => {
                    if !id.is_empty() {
                        self.id = id.clone();
                    }
                    self.model = model.clone();
                    self.ensure_message_start(&mut events);
                }
                AiStreamDelta::ThinkingDelta(text)
                | AiStreamDelta::ThinkingDeltaWithMetadata { text, .. }
                | AiStreamDelta::ReasoningSummaryDelta { text, .. } => {
                    self.ensure_message_start(&mut events);
                    self.close_text_block_if_open(&mut events);
                    if !self.in_thinking_block {
                        self.in_thinking_block = true;
                        let block_start = serde_json::json!({
                            "type": "content_block_start",
                            "index": self.block_index,
                            "content_block": {"type": "thinking", "thinking": ""}
                        });
                        events.push(SseEvent::new(
                            Some("content_block_start"),
                            block_start.to_string(),
                        ));
                    }
                    let delta_ev = serde_json::json!({
                        "type": "content_block_delta",
                        "index": self.block_index,
                        "delta": {"type": "thinking_delta", "thinking": text}
                    });
                    events.push(SseEvent::new(
                        Some("content_block_delta"),
                        delta_ev.to_string(),
                    ));
                }
                AiStreamDelta::ThinkingSignature(signature) => {
                    self.emit_thinking_signature(&mut events, signature);
                }
                AiStreamDelta::ItemDone { item, .. } => {
                    if let MessageContent::Blocks(blocks) = &item.content {
                        for block in blocks {
                            match block {
                                ContentBlock::RedactedThinking { data } => {
                                    self.ensure_message_start(&mut events);
                                    self.close_thinking_block_if_open(&mut events);
                                    self.close_text_block_if_open(&mut events);
                                    self.close_tool_block_if_open(&mut events);
                                    events.push(SseEvent::new(
                                        Some("content_block_start"),
                                        serde_json::json!({
                                            "type": "content_block_start",
                                            "index": self.block_index,
                                            "content_block": {"type": "redacted_thinking", "data": data},
                                        })
                                        .to_string(),
                                    ));
                                    events.push(SseEvent::new(
                                        Some("content_block_stop"),
                                        serde_json::json!({
                                            "type": "content_block_stop",
                                            "index": self.block_index,
                                        })
                                        .to_string(),
                                    ));
                                    self.block_index += 1;
                                }
                                ContentBlock::ServerToolUse {
                                    id,
                                    name,
                                    input,
                                    server_type,
                                    ..
                                } => {
                                    self.ensure_message_start(&mut events);
                                    self.close_thinking_block_if_open(&mut events);
                                    self.close_text_block_if_open(&mut events);
                                    self.close_tool_block_if_open(&mut events);
                                    if name == "web_search" {
                                        self.emitted_web_search_requests =
                                            self.emitted_web_search_requests.saturating_add(1);
                                    }
                                    events.push(SseEvent::new(
                                        Some("content_block_start"),
                                        serde_json::json!({
                                            "type": "content_block_start",
                                            "index": self.block_index,
                                            "content_block": {
                                                "type": server_type.as_deref().unwrap_or("server_tool_use"),
                                                "id": id,
                                                "name": name,
                                                "input": {},
                                            },
                                        })
                                        .to_string(),
                                    ));
                                    if !input.is_null() {
                                        events.push(SseEvent::new(
                                            Some("content_block_delta"),
                                            serde_json::json!({
                                                "type": "content_block_delta",
                                                "index": self.block_index,
                                                "delta": {
                                                    "type": "input_json_delta",
                                                    "partial_json": input.to_string(),
                                                },
                                            })
                                            .to_string(),
                                        ));
                                    }
                                    events.push(SseEvent::new(
                                        Some("content_block_stop"),
                                        serde_json::json!({
                                            "type": "content_block_stop",
                                            "index": self.block_index,
                                        })
                                        .to_string(),
                                    ));
                                    self.block_index += 1;
                                }
                                ContentBlock::ServerToolResult {
                                    tool_use_id,
                                    content: result,
                                    server_type: Some(kind),
                                    ..
                                } => {
                                    self.ensure_message_start(&mut events);
                                    self.close_thinking_block_if_open(&mut events);
                                    self.close_text_block_if_open(&mut events);
                                    self.close_tool_block_if_open(&mut events);
                                    events.push(SseEvent::new(
                                        Some("content_block_start"),
                                        serde_json::json!({
                                            "type": "content_block_start",
                                            "index": self.block_index,
                                            "content_block": {
                                                "type": kind,
                                                "tool_use_id": tool_use_id,
                                                "content": result,
                                            },
                                        })
                                        .to_string(),
                                    ));
                                    events.push(SseEvent::new(
                                        Some("content_block_stop"),
                                        serde_json::json!({
                                            "type": "content_block_stop",
                                            "index": self.block_index,
                                        })
                                        .to_string(),
                                    ));
                                    self.block_index += 1;
                                }
                                _ => {}
                            }
                        }
                    }
                }
                AiStreamDelta::TextDelta(text)
                | AiStreamDelta::TextDeltaWithMetadata { text, .. }
                | AiStreamDelta::RefusalDelta(text)
                | AiStreamDelta::RefusalDeltaWithIndex { text, .. } => {
                    if !self.in_text_block && text.trim().is_empty() {
                        continue;
                    }
                    self.ensure_message_start(&mut events);
                    self.close_thinking_block_if_open(&mut events);
                    self.close_tool_block_if_open(&mut events);
                    if !self.in_text_block {
                        self.in_text_block = true;
                        let block_start = serde_json::json!({
                            "type": "content_block_start",
                            "index": self.block_index,
                            "content_block": {"type": "text", "text": ""}
                        });
                        events.push(SseEvent::new(
                            Some("content_block_start"),
                            block_start.to_string(),
                        ));
                    }
                    let delta_ev = serde_json::json!({
                        "type": "content_block_delta",
                        "index": self.block_index,
                        "delta": {"type": "text_delta", "text": text}
                    });
                    events.push(SseEvent::new(
                        Some("content_block_delta"),
                        delta_ev.to_string(),
                    ));
                }
                AiStreamDelta::ToolCallStart { index: _, id, name } => {
                    self.ensure_message_start(&mut events);
                    self.close_thinking_block_if_open(&mut events);
                    self.close_text_block_if_open(&mut events);
                    self.close_tool_block_if_open(&mut events);
                    let tool_use_id = if id.trim().is_empty() {
                        stravia_runtime_contract::identifier::new_id()
                    } else {
                        id.clone()
                    };
                    let block_start = serde_json::json!({
                        "type": "content_block_start",
                        "index": self.block_index,
                        "content_block": {"type": "tool_use", "id": tool_use_id, "name": name, "input": {}}
                    });
                    events.push(SseEvent::new(
                        Some("content_block_start"),
                        block_start.to_string(),
                    ));
                    self.in_tool_block = true;
                }
                AiStreamDelta::ToolCallDelta {
                    index: _,
                    arguments,
                } => {
                    let delta_ev = serde_json::json!({
                        "type": "content_block_delta",
                        "index": self.block_index,
                        "delta": {"type": "input_json_delta", "partial_json": arguments}
                    });
                    events.push(SseEvent::new(
                        Some("content_block_delta"),
                        delta_ev.to_string(),
                    ));
                }
                AiStreamDelta::Usage(u) => {
                    if u.prompt_tokens > 0 {
                        self.usage.prompt_tokens = u.prompt_tokens;
                    }
                    if u.completion_tokens > 0 {
                        self.usage.completion_tokens = u.completion_tokens;
                    }
                    if u.cache_read_tokens.is_some() {
                        self.usage.cache_read_tokens = u.cache_read_tokens;
                    }
                    if u.cache_creation_tokens.is_some() {
                        self.usage.cache_creation_tokens = u.cache_creation_tokens;
                    }
                    if u.server_tool_use.is_some() {
                        self.usage.server_tool_use = u.server_tool_use.clone();
                    }
                }
                AiStreamDelta::StreamError { error } => {
                    let error = serde_json::json!({
                        "type": "error",
                        "error": {
                            "type": error.kind.to_string(),
                            "message": error.message,
                        }
                    });
                    events.push(SseEvent::new(Some("error"), error.to_string()));
                }
                AiStreamDelta::Done { stop_reason } => {
                    self.ensure_message_start(&mut events);
                    self.close_thinking_block_if_open(&mut events);
                    self.close_text_block_if_open(&mut events);
                    self.close_tool_block_if_open(&mut events);
                    let anthropic_reason = match stop_reason.as_str() {
                        "stop" => "end_turn",
                        "length" => "max_tokens",
                        "tool_calls" => "tool_use",
                        other => other,
                    };
                    let mut usage = serde_json::json!({
                        "input_tokens": anthropic_input_tokens(&self.usage),
                        "output_tokens": self.usage.completion_tokens
                    });
                    extend_usage_json_with_web_search(
                        &mut usage,
                        &self.usage,
                        self.emitted_web_search_requests,
                    );
                    let msg_delta = serde_json::json!({
                        "type": "message_delta",
                        "delta": {"stop_reason": anthropic_reason},
                        "usage": usage
                    });
                    events.push(SseEvent::new(Some("message_delta"), msg_delta.to_string()));
                    events.push(SseEvent::new(
                        Some("message_stop"),
                        r#"{"type":"message_stop"}"#,
                    ));
                }
                // Pass-through: raw is in SSE format "event: TYPE\ndata: DATA".
                AiStreamDelta::Unknown { raw } => {
                    let mut ev_type = None;
                    let mut ev_data = String::new();
                    for line in raw.lines() {
                        if let Some(t) = line.strip_prefix("event: ") {
                            ev_type = Some(t.to_string());
                        } else if let Some(d) = line.strip_prefix("data: ") {
                            ev_data = d.to_string();
                        }
                    }
                    if let Some(et) = ev_type {
                        events.push(SseEvent::new(Some(et.as_str()), ev_data));
                    }
                }
                _ => {}
            }
        }

        events
    }

    pub(crate) fn format_done(&mut self) -> Vec<SseEvent> {
        vec![]
    }

    #[cfg(test)]
    pub(crate) fn usage(&self) -> Usage {
        self.usage.clone()
    }
}

impl AnthropicStreamFormatter {
    fn emit_thinking_signature(&mut self, events: &mut Vec<SseEvent>, signature: &str) {
        self.ensure_message_start(events);
        self.close_text_block_if_open(events);
        if !self.in_thinking_block {
            self.in_thinking_block = true;
            let block_start = serde_json::json!({
                "type": "content_block_start",
                "index": self.block_index,
                "content_block": {"type": "thinking", "thinking": ""}
            });
            events.push(SseEvent::new(
                Some("content_block_start"),
                block_start.to_string(),
            ));
        }
        let delta_ev = serde_json::json!({
            "type": "content_block_delta",
            "index": self.block_index,
            "delta": {"type": "signature_delta", "signature": signature}
        });
        events.push(SseEvent::new(
            Some("content_block_delta"),
            delta_ev.to_string(),
        ));
    }

    fn close_text_block_if_open(&mut self, events: &mut Vec<SseEvent>) {
        if !self.in_text_block {
            return;
        }
        let stop = serde_json::json!({
            "type": "content_block_stop",
            "index": self.block_index,
        });
        events.push(SseEvent::new(Some("content_block_stop"), stop.to_string()));
        self.block_index += 1;
        self.in_text_block = false;
    }

    fn close_thinking_block_if_open(&mut self, events: &mut Vec<SseEvent>) {
        if !self.in_thinking_block {
            return;
        }
        let stop = serde_json::json!({
            "type": "content_block_stop",
            "index": self.block_index,
        });
        events.push(SseEvent::new(Some("content_block_stop"), stop.to_string()));
        self.block_index += 1;
        self.in_thinking_block = false;
    }

    fn close_tool_block_if_open(&mut self, events: &mut Vec<SseEvent>) {
        if !self.in_tool_block {
            return;
        }
        let stop = serde_json::json!({
            "type": "content_block_stop",
            "index": self.block_index,
        });
        events.push(SseEvent::new(Some("content_block_stop"), stop.to_string()));
        self.block_index += 1;
        self.in_tool_block = false;
    }
}

fn extract_anthropic_usage(v: &Value) -> Usage {
    let Some(u) = v.get("usage") else {
        return Usage::default();
    };
    let get_opt_u32 = |key: &str| u.get(key).and_then(|v| v.as_u64()).map(|n| n as u32);
    let input_tokens = get_opt_u32("input_tokens");
    let output_tokens = get_opt_u32("output_tokens");
    let cache_read_tokens = get_opt_u32("cache_read_input_tokens");
    let cache_creation_tokens = get_opt_u32("cache_creation_input_tokens");
    let prompt_tokens = input_tokens
        .unwrap_or(0)
        .saturating_add(cache_read_tokens.unwrap_or(0))
        .saturating_add(cache_creation_tokens.unwrap_or(0));
    let server_tool_use = u.get("server_tool_use").map(|stu| ServerToolUsage {
        web_search_requests: stu
            .get("web_search_requests")
            .and_then(|v| v.as_u64())
            .unwrap_or(0) as u32,
        web_fetch_requests: stu
            .get("web_fetch_requests")
            .and_then(|v| v.as_u64())
            .unwrap_or(0) as u32,
    });
    Usage {
        prompt_tokens,
        completion_tokens: output_tokens.unwrap_or(0),
        total_tokens: input_tokens
            .zip(output_tokens)
            .map(|(_, output)| prompt_tokens.saturating_add(output))
            .unwrap_or(0),
        required_components_known: input_tokens.is_some() && output_tokens.is_some(),
        cache_read_tokens,
        cache_creation_tokens,
        server_tool_use,
        ..Usage::default()
    }
}

fn anthropic_input_tokens(usage: &Usage) -> u32 {
    usage
        .prompt_tokens
        .saturating_sub(usage.cache_read_tokens.unwrap_or(0))
        .saturating_sub(usage.cache_creation_tokens.unwrap_or(0))
}

/// Append optional Anthropic-specific usage fields to an existing JSON usage object.
/// Omits keys whose values are `None`.
fn extend_usage_json(obj: &mut Value, u: &Usage) {
    extend_usage_json_with_web_search(obj, u, 0);
}

fn extend_usage_json_with_web_search(obj: &mut Value, u: &Usage, emitted_web_search_requests: u32) {
    if let Some(v) = u.cache_read_tokens {
        obj["cache_read_input_tokens"] = v.into();
    }
    if let Some(v) = u.cache_creation_tokens {
        obj["cache_creation_input_tokens"] = v.into();
    }
    if let Some(stu) = &u.server_tool_use {
        let web_search_requests = if stu.web_search_requests > 0 {
            stu.web_search_requests
        } else {
            emitted_web_search_requests
        };
        obj["server_tool_use"] = serde_json::json!({
            "web_search_requests": web_search_requests,
            "web_fetch_requests": stu.web_fetch_requests,
        });
    } else if emitted_web_search_requests > 0 {
        obj["server_tool_use"] = serde_json::json!({
            "web_search_requests": emitted_web_search_requests,
            "web_fetch_requests": 0,
        });
    }
}

#[cfg(test)]
mod tests;
