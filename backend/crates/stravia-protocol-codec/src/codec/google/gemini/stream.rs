use super::types::GoogleFunctionCall;
use anyhow::Result;
use serde::Deserialize;
use serde_json::{Map, Value};
use std::collections::HashMap;

use crate::SseEvent;
use stravia_runtime_contract::protocol::ir::AiItem;
use stravia_runtime_contract::protocol::ir::AiResponse;
use stravia_runtime_contract::protocol::ir::AiStreamDelta;
use stravia_runtime_contract::protocol::ir::request::ToolCall;
use stravia_runtime_contract::protocol::ir::usage::Usage;
use stravia_runtime_contract::protocol::ir::{ContentBlock, MessageContent, PlatformToolActivity};

// ── Non-streaming response parser ──

pub struct GoogleResponseParser;

impl GoogleResponseParser {
    pub(crate) fn parse_response(&self, resp: Value) -> Result<AiResponse> {
        let candidate = resp
            .get("candidates")
            .and_then(|c| c.as_array())
            .and_then(|a| a.first());

        let content_obj = candidate.and_then(|c| c.get("content"));

        let mut items = Vec::new();
        let mut has_tool_calls = false;

        if let Some(parts) = content_obj
            .and_then(|c| c.get("parts"))
            .and_then(|p| p.as_array())
        {
            for part in parts {
                if part.get("text").is_some() {
                    if let Some((text, is_thought, thought_signature)) = canonical_text_part(part) {
                        if is_thought {
                            items
                                .push(AiItem::thinking(text, thought_signature.map(str::to_owned)));
                        } else if let Some(signature) = thought_signature {
                            if !text.is_empty() {
                                items.push(AiItem::output_text(text));
                            }
                            items.push(AiItem::thinking(String::new(), Some(signature.to_owned())));
                        } else {
                            items.push(AiItem::output_text(text));
                        }
                    } else {
                        items.push(AiItem::unknown(part.clone()));
                    }
                    continue;
                }

                if part.get("functionCall").is_some() {
                    let Some((function_call, thought_signature)) =
                        canonical_function_call_part(part)
                    else {
                        items.push(AiItem::unknown(part.clone()));
                        continue;
                    };
                    if let Some(signature) = thought_signature {
                        items.push(AiItem::thinking(String::new(), Some(signature.to_owned())));
                    }
                    let name = function_call
                        .get("name")
                        .and_then(Value::as_str)
                        .expect("validated function call name")
                        .to_string();
                    let args = function_call
                        .get("args")
                        .cloned()
                        .unwrap_or(Value::Object(Default::default()));
                    let call_id = function_call
                        .get("id")
                        .and_then(Value::as_str)
                        .filter(|id| !id.trim().is_empty())
                        .map(str::to_owned)
                        .unwrap_or_else(stravia_runtime_contract::identifier::new_id);
                    has_tool_calls = true;
                    items.push(AiItem::function_call(ToolCall {
                        id: (call_id).into(),
                        name,
                        arguments: args.to_string(),
                    }));
                    continue;
                }

                if let Some(item) = google_media_item(part)? {
                    items.push(item);
                } else {
                    items.push(AiItem::unknown(part.clone()));
                }
            }
        }

        let stop_reason = candidate
            .and_then(|c| c.get("finishReason"))
            .and_then(|v| v.as_str())
            .map(|r| match r {
                "STOP" if has_tool_calls => "tool_calls".to_string(),
                "STOP" => "stop".to_string(),
                "MAX_TOKENS" => "length".to_string(),
                other => other.to_lowercase(),
            });

        let usage = extract_gemini_usage(&resp);

        let model = resp
            .get("modelVersion")
            .and_then(|v| v.as_str())
            .unwrap_or("")
            .to_string();
        let response_id = resp
            .get("responseId")
            .and_then(|v| v.as_str())
            .map(str::to_string)
            .unwrap_or_else(stravia_runtime_contract::identifier::new_id);

        let mut ai_resp = AiResponse::new(response_id, model);
        ai_resp.items = items;
        ai_resp.stop_reason = stop_reason;
        ai_resp.usage = usage;
        preserve_google_response_metadata(&mut ai_resp, &resp);
        if let Some(candidate) = candidate {
            ai_resp.vendor.egress.insert(
                "__google_native_candidate_index".into(),
                candidate
                    .get("index")
                    .and_then(Value::as_u64)
                    .unwrap_or(0)
                    .into(),
            );
        }
        if let Some(candidates) = resp.get("candidates").and_then(Value::as_array)
            && candidates.len() > 1
        {
            for candidate in &candidates[1..] {
                self.parse_response(serde_json::json!({"candidates": [candidate]}))?;
            }
            ai_resp.vendor.egress.insert(
                "__google_native_candidates".into(),
                Value::Array(
                    candidates[1..]
                        .iter()
                        .enumerate()
                        .map(|(position, candidate)| {
                            let mut native_candidate = candidate.clone();
                            native_candidate["index"] = candidate
                                .get("index")
                                .and_then(Value::as_u64)
                                .unwrap_or((position + 1) as u64)
                                .into();
                            native_candidate
                        })
                        .collect(),
                ),
            );
        }
        Ok(ai_resp)
    }
}

// ── Non-streaming response formatter ──

pub struct GoogleResponseFormatter;

impl GoogleResponseFormatter {
    pub(crate) fn format_response(&self, resp: &AiResponse) -> Value {
        let parts = google_parts_from_response(resp);

        let finish_reason = resp.stop_reason.as_deref().map(|r| match r {
            "stop" => "STOP",
            "length" => "MAX_TOKENS",
            "tool_calls" => "STOP",
            other => other,
        });

        let mut out = serde_json::json!({
            "candidates": [{
                "index": 0,
                "content": {"role": "model", "parts": parts},
                "finishReason": finish_reason,
            }],
            "usageMetadata": google_usage_metadata(resp)
        });
        add_preserved_google_response_metadata(&mut out, resp);
        out["candidates"][0]["index"] = resp
            .vendor
            .egress
            .get("__google_native_candidate_index")
            .and_then(Value::as_u64)
            .unwrap_or(0)
            .into();
        if let Some(extra) = resp
            .vendor
            .egress
            .get("__google_native_candidates")
            .and_then(Value::as_array)
        {
            out["candidates"]
                .as_array_mut()
                .expect("candidates array")
                .extend(extra.iter().cloned());
        }
        out
    }
}

// ── Stream parser (upstream Gemini SSE → deltas) ──

#[derive(Debug, Deserialize)]
struct GeminiStreamChunk {
    #[serde(default)]
    candidates: Vec<GeminiStreamCandidate>,
    #[serde(rename = "modelVersion")]
    model_version: Option<String>,
}

#[derive(Debug, Deserialize)]
struct GeminiStreamCandidate {
    content: Option<GeminiStreamContent>,
    #[serde(rename = "finishReason")]
    finish_reason: Option<String>,
}

#[derive(Debug, Deserialize)]
struct GeminiStreamContent {
    #[serde(default)]
    parts: Vec<GeminiStreamPart>,
}

#[derive(Debug, Deserialize)]
#[serde(untagged)]
enum GeminiStreamPart {
    Text {
        text: String,
        #[serde(default)]
        thought: Option<bool>,
        #[serde(rename = "thoughtSignature", default)]
        thought_signature: Option<String>,
        #[serde(flatten)]
        extra: Map<String, Value>,
    },
    FunctionCall {
        #[serde(rename = "functionCall")]
        function_call: GoogleFunctionCall,
        #[serde(rename = "thoughtSignature", default)]
        thought_signature: Option<String>,
        #[serde(flatten)]
        extra: Map<String, Value>,
    },
    Other(Value),
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum NativeStreamKind {
    Thinking,
    Text,
    Tool,
    Other,
}

#[derive(Default)]
struct NativeStreamCursor {
    candidate_index: Option<u64>,
    kind: Option<NativeStreamKind>,
    index: usize,
    next_index: usize,
    text: String,
    has_tool_calls: bool,
}

impl NativeStreamCursor {
    fn close_text(&mut self, deltas: &mut Vec<AiStreamDelta>, signature: Option<String>) {
        let item = match self.kind {
            Some(NativeStreamKind::Thinking) => {
                AiItem::thinking(std::mem::take(&mut self.text), signature)
            }
            Some(NativeStreamKind::Text) => AiItem::output_text(std::mem::take(&mut self.text)),
            _ => return,
        };
        deltas.push(AiStreamDelta::ItemDone {
            index: self.index,
            item,
        });
        self.kind = None;
    }

    fn begin(&mut self, kind: NativeStreamKind, deltas: &mut Vec<AiStreamDelta>) -> usize {
        if self.kind != Some(kind) {
            self.close_text(deltas, None);
            self.index = self.next_index;
            self.next_index += 1;
            self.kind = Some(kind);
        }
        self.index
    }
}

pub struct GoogleStreamParser {
    buffer: String,
    first: bool,
    cursor: NativeStreamCursor,
}

impl Default for GoogleStreamParser {
    fn default() -> Self {
        Self::new()
    }
}

impl GoogleStreamParser {
    pub fn new() -> Self {
        Self {
            buffer: String::new(),
            first: true,
            cursor: NativeStreamCursor::default(),
        }
    }
}

impl GoogleStreamParser {
    pub(crate) fn parse_chunk(&mut self, raw: &str) -> Result<Vec<AiStreamDelta>> {
        let mut deltas = Vec::new();

        let mut buffer = std::mem::take(&mut self.buffer);
        let result = crate::consume_sse_frames(&mut buffer, raw, |block| {
            let mut saw_sse_data = false;
            for line in block.lines() {
                if let Some(data) = line.strip_prefix("data:") {
                    saw_sse_data = true;
                    let chunk = serde_json::from_str::<Value>(data.trim())?;
                    parse_gemini_chunk(&chunk, &mut deltas, &mut self.first, &mut self.cursor)?;
                }
            }

            let bare = block.trim();
            if !saw_sse_data && (bare.starts_with('{') || bare.starts_with('[')) {
                let chunk = serde_json::from_str::<Value>(bare)?;
                parse_gemini_chunk(&chunk, &mut deltas, &mut self.first, &mut self.cursor)?;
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

fn parse_gemini_chunk(
    raw_chunk: &Value,
    deltas: &mut Vec<AiStreamDelta>,
    first: &mut bool,
    cursor: &mut NativeStreamCursor,
) -> Result<()> {
    if let Some(error) = raw_chunk.get("error").filter(|error| !error.is_null()) {
        deltas.push(AiStreamDelta::StreamError {
            error: stravia_runtime_contract::protocol::ir::AiError::new(
                stravia_runtime_contract::protocol::ir::AiErrorKind::StreamMidError,
                error
                    .get("message")
                    .and_then(Value::as_str)
                    .unwrap_or("upstream stream error"),
            )
            .with_raw(raw_chunk.clone()),
        });
        return Ok(());
    }
    let chunk: GeminiStreamChunk = serde_json::from_value(raw_chunk.clone())?;
    if *first {
        *first = false;
        deltas.push(AiStreamDelta::MessageStart {
            id: stravia_runtime_contract::identifier::new_id(),
            model: chunk.model_version.unwrap_or_default(),
        });
    }

    let raw_candidates = raw_chunk.get("candidates").and_then(Value::as_array);
    let canonical_index = cursor.candidate_index.unwrap_or_else(|| {
        raw_candidates
            .and_then(|candidates| candidates.first())
            .and_then(|candidate| candidate.get("index"))
            .and_then(Value::as_u64)
            .unwrap_or(0)
    });
    if !chunk.candidates.is_empty() && cursor.candidate_index.is_none() {
        cursor.candidate_index = Some(canonical_index);
        // Index zero is the native default and needs no private frame.
        if canonical_index != 0 {
            deltas.push(AiStreamDelta::Unknown {
                raw: serde_json::json!({"__google_native_candidate_index": canonical_index})
                    .to_string(),
            });
        }
    }
    let mut candidate = None;
    let mut extra = Vec::new();
    for (position, parsed) in chunk.candidates.iter().enumerate() {
        let raw = &raw_candidates.expect("typed candidates came from array")[position];
        let index = raw
            .get("index")
            .and_then(Value::as_u64)
            .unwrap_or(position as u64);
        if index == canonical_index {
            candidate = Some(parsed);
        } else {
            if let Some(content) = &parsed.content {
                for part in &content.parts {
                    if let GeminiStreamPart::Other(raw) = part {
                        google_media_item(raw)?;
                        if raw.as_object().is_some_and(|fields| {
                            fields.contains_key("text") || fields.contains_key("functionCall")
                        }) {
                            anyhow::bail!("invalid typed Gemini stream part: {raw}");
                        }
                    }
                }
            }
            let mut native_candidate = raw.clone();
            native_candidate["index"] = index.into();
            extra.push(native_candidate);
        }
    }
    if !extra.is_empty() {
        deltas.push(AiStreamDelta::Unknown {
            raw: serde_json::json!({"__google_native_candidates": extra}).to_string(),
        });
    }
    if let Some(parts) = candidate
        .and_then(|candidate| candidate.content.as_ref())
        .map(|content| content.parts.as_slice())
    {
        for part in parts {
            match part {
                GeminiStreamPart::Text {
                    text,
                    thought,
                    thought_signature,
                    extra,
                } if extra.is_empty() => {
                    // 空 thought 占位没有内容或签名；建项会使实时序号与完成项错位。
                    if text.is_empty() && thought_signature.is_none() {
                        continue;
                    }
                    if thought.unwrap_or(false) {
                        cursor.begin(NativeStreamKind::Thinking, deltas);
                        if !text.is_empty() {
                            cursor.text.push_str(text);
                            deltas.push(AiStreamDelta::ThinkingDelta(text.clone()));
                        } else if thought_signature.is_some() {
                            deltas.push(AiStreamDelta::ThinkingDelta(String::new()));
                        }
                        if let Some(signature) = thought_signature {
                            deltas.push(AiStreamDelta::ThinkingSignature(signature.clone()));
                            cursor.close_text(deltas, Some(signature.clone()));
                        }
                    } else if let Some(signature) = thought_signature {
                        if !text.is_empty() {
                            cursor.begin(NativeStreamKind::Text, deltas);
                            cursor.text.push_str(text);
                            deltas.push(AiStreamDelta::TextDelta(text.clone()));
                        }
                        cursor.begin(NativeStreamKind::Thinking, deltas);
                        deltas.push(AiStreamDelta::ThinkingDelta(String::new()));
                        deltas.push(AiStreamDelta::ThinkingSignature(signature.clone()));
                        cursor.close_text(deltas, Some(signature.clone()));
                    } else if !text.is_empty() {
                        cursor.begin(NativeStreamKind::Text, deltas);
                        cursor.text.push_str(text);
                        deltas.push(AiStreamDelta::TextDelta(text.clone()));
                    }
                }
                GeminiStreamPart::FunctionCall {
                    function_call,
                    thought_signature,
                    extra,
                } if extra.is_empty() => {
                    cursor.close_text(deltas, None);
                    if let Some(signature) = thought_signature {
                        cursor.kind = None;
                        cursor.begin(NativeStreamKind::Thinking, deltas);
                        deltas.push(AiStreamDelta::ThinkingDelta(String::new()));
                        cursor.close_text(deltas, Some(signature.clone()));
                    }
                    cursor.kind = None;
                    let index = cursor.begin(NativeStreamKind::Tool, deltas);
                    let id = function_call
                        .id
                        .clone()
                        .unwrap_or_else(stravia_runtime_contract::identifier::new_id);
                    cursor.has_tool_calls = true;
                    deltas.push(AiStreamDelta::ToolCallStart {
                        index,
                        id: id.clone(),
                        name: function_call.name.clone(),
                    });
                    let arguments = function_call.args.to_string();
                    deltas.push(AiStreamDelta::ToolCallDelta {
                        index,
                        arguments: arguments.clone(),
                    });
                    deltas.push(AiStreamDelta::ItemDone {
                        index,
                        item: AiItem::function_call(ToolCall {
                            id: id.into(),
                            name: function_call.name.clone(),
                            arguments,
                        }),
                    });
                    cursor.kind = None;
                }
                GeminiStreamPart::Text {
                    text,
                    thought,
                    thought_signature,
                    extra,
                } => {
                    cursor.close_text(deltas, None);
                    cursor.kind = None;
                    cursor.begin(NativeStreamKind::Other, deltas);
                    let mut raw = extra.clone();
                    raw.insert("text".into(), Value::String(text.clone()));
                    if let Some(thought) = thought {
                        raw.insert("thought".into(), Value::Bool(*thought));
                    }
                    if let Some(signature) = thought_signature {
                        raw.insert("thoughtSignature".into(), Value::String(signature.clone()));
                    }
                    let raw = Value::Object(raw);
                    deltas.push(AiStreamDelta::Unknown {
                        raw: raw.to_string(),
                    });
                    deltas.push(AiStreamDelta::ItemDone {
                        index: cursor.index,
                        item: AiItem::unknown(raw),
                    });
                }
                GeminiStreamPart::FunctionCall {
                    function_call,
                    thought_signature,
                    extra,
                } => {
                    cursor.close_text(deltas, None);
                    cursor.kind = None;
                    cursor.begin(NativeStreamKind::Other, deltas);
                    let mut raw = extra.clone();
                    raw.insert("functionCall".into(), serde_json::to_value(function_call)?);
                    if let Some(signature) = thought_signature {
                        raw.insert("thoughtSignature".into(), Value::String(signature.clone()));
                    }
                    let raw = Value::Object(raw);
                    deltas.push(AiStreamDelta::Unknown {
                        raw: raw.to_string(),
                    });
                    deltas.push(AiStreamDelta::ItemDone {
                        index: cursor.index,
                        item: AiItem::unknown(raw),
                    });
                }
                GeminiStreamPart::Other(raw) => {
                    cursor.close_text(deltas, None);
                    cursor.kind = None;
                    let index = cursor.begin(NativeStreamKind::Other, deltas);
                    if let Some(item) = google_media_item(raw)? {
                        deltas.push(AiStreamDelta::ItemDone { index, item });
                        continue;
                    }
                    if raw.as_object().is_some_and(|fields| {
                        fields.contains_key("text") || fields.contains_key("functionCall")
                    }) {
                        anyhow::bail!("invalid typed Gemini stream part: {raw}");
                    }
                    deltas.push(AiStreamDelta::Unknown {
                        raw: raw.to_string(),
                    });
                    deltas.push(AiStreamDelta::ItemDone {
                        index,
                        item: AiItem::unknown(raw.clone()),
                    });
                }
            }
        }
    }

    let usage = extract_gemini_usage(raw_chunk);
    if usage.required_components_known
        || usage.prompt_tokens > 0
        || usage.completion_tokens > 0
        || usage.reasoning_tokens.is_some()
        || usage.cache_read_tokens.is_some()
    {
        deltas.push(AiStreamDelta::Usage(usage));
    }
    if let Some(metadata) = google_stream_metadata(raw_chunk) {
        deltas.push(AiStreamDelta::Unknown {
            raw: serde_json::json!({"__google_response_metadata": metadata}).to_string(),
        });
    }

    if let Some(reason) = candidate.and_then(|candidate| candidate.finish_reason.as_deref()) {
        cursor.close_text(deltas, None);
        let normalized = match reason {
            "STOP" if cursor.has_tool_calls => "tool_calls",
            "STOP" => "stop",
            "MAX_TOKENS" => "length",
            other => other,
        };
        deltas.push(AiStreamDelta::Done {
            stop_reason: normalized.to_string(),
        });
    }
    Ok(())
}

// ── Stream formatter (deltas → Gemini SSE) ──

struct StreamToolCall {
    name: String,
    id: String,
    arguments: String,
    signature: Option<String>,
}

pub struct GoogleStreamFormatter {
    candidate_index: u64,
    usage: Usage,
    usage_observed: bool,
    model: String,
    tools: HashMap<usize, StreamToolCall>,
    response_metadata: serde_json::Map<String, Value>,
    pending_signature: Option<String>,
    thinking_signature_emitted: bool,
    reasoning_has_text: bool,
    pending_activities: HashMap<String, (String, String)>,
}

fn activity_text(activity: &PlatformToolActivity) -> String {
    let mut text = stravia_runtime_contract::protocol::ir::format_activity_lines(activity);
    if !text.is_empty() {
        text.push('\n');
    }
    text
}

/// 按客户端回送 Gemini parts 后的解码形态记录历史，不改动权威输出。
pub fn normalize_client_history_item(item: &mut AiItem, streaming: bool) {
    use super::decoder::push_thought;
    use stravia_runtime_contract::protocol::ir::{
        PlatformToolActivityStatus, encode_signature_marker, format_activity_done_line,
        format_activity_progress_line, format_activity_start_line,
    };

    let MessageContent::Blocks(blocks) = &mut item.content else {
        return;
    };
    if !blocks.iter().any(|block| {
        matches!(
            block,
            ContentBlock::Reasoning { .. } | ContentBlock::PlatformToolActivity(_)
        ) || (streaming
            && matches!(
                block,
                ContentBlock::Thinking {
                    signature: Some(_),
                    ..
                }
            ))
    }) {
        return;
    }
    for block in std::mem::take(blocks) {
        match block {
            ContentBlock::Reasoning {
                summary, content, ..
            } => {
                for text in summary
                    .into_iter()
                    .chain(content)
                    .filter(|text| !text.is_empty())
                {
                    push_thought(blocks, text, None);
                }
            }
            ContentBlock::Thinking {
                thinking,
                signature: Some(signature),
            } if streaming => {
                if !thinking.is_empty() {
                    push_thought(blocks, thinking, None);
                }
                push_thought(blocks, String::new(), Some(signature));
            }
            ContentBlock::PlatformToolActivity(activity) => {
                let signature = activity.marker_reference().map(encode_signature_marker);
                if !streaming {
                    let text = activity_text(&activity);
                    if !text.is_empty() || signature.is_some() {
                        push_thought(blocks, text, signature);
                    }
                    continue;
                }
                // SSE 每个生命周期事件独立成段，不能按换行拆分可能含多行的结果。
                if !activity.hidden {
                    let mut emit = |mut line: String| {
                        line.push('\n');
                        push_thought(blocks, line, None);
                    };
                    emit(format_activity_start_line(
                        &activity.tool_name,
                        &activity.title,
                    ));
                    for step in &activity.steps {
                        emit(format_activity_progress_line(
                            &activity.tool_name,
                            &step.phase,
                            step.message.as_deref(),
                        ));
                    }
                    if activity.status != PlatformToolActivityStatus::Running {
                        emit(format_activity_done_line(
                            &activity.tool_name,
                            &activity.title,
                            activity.status,
                            activity.result.as_ref(),
                            activity.elapsed_ms,
                        ));
                    }
                }
                if signature.is_some() {
                    push_thought(blocks, String::new(), signature);
                }
            }
            other => blocks.push(other),
        }
    }
}

impl Default for GoogleStreamFormatter {
    fn default() -> Self {
        Self::new()
    }
}

impl GoogleStreamFormatter {
    pub fn new() -> Self {
        Self {
            candidate_index: 0,
            usage: Usage::default(),
            usage_observed: false,
            model: String::new(),
            tools: HashMap::new(),
            response_metadata: serde_json::Map::new(),
            pending_signature: None,
            thinking_signature_emitted: false,
            reasoning_has_text: false,
            pending_activities: HashMap::new(),
        }
    }
}

impl GoogleStreamFormatter {
    fn emit_thinking_signature(&self, events: &mut Vec<SseEvent>, signature: &str) {
        let chunk = serde_json::json!({
            "candidates": [{
                "index": self.candidate_index,
                "content": {
                    "role": "model",
                    "parts": [{
                        "text": "",
                        "thought": true,
                        "thoughtSignature": signature
                    }]
                },
            }],
            "modelVersion": self.model,
        });
        events.push(SseEvent::new(None, chunk.to_string()));
    }

    pub(crate) fn format_deltas(&mut self, deltas: &[AiStreamDelta]) -> Vec<SseEvent> {
        let mut events = Vec::new();

        for delta in deltas {
            if (matches!(
                delta,
                AiStreamDelta::ThinkingDelta(_)
                    | AiStreamDelta::ThinkingDeltaWithMetadata { .. }
                    | AiStreamDelta::TextDelta(_)
                    | AiStreamDelta::TextDeltaWithMetadata { .. }
                    | AiStreamDelta::RefusalDelta(_)
                    | AiStreamDelta::RefusalDeltaWithIndex { .. }
                    | AiStreamDelta::Unknown { .. }
                    | AiStreamDelta::Done { .. }
                    | AiStreamDelta::ThinkingSignature(_)
            ) || matches!(delta, AiStreamDelta::ItemDone { item, .. }
                    if item.thinking_ref().is_none() && item.reasoning_ref().is_none()))
                && let Some(signature) = self.pending_signature.take()
            {
                self.emit_thinking_signature(&mut events, &signature);
            }
            match delta {
                AiStreamDelta::MessageStart { model, .. } => {
                    self.model = model.clone();
                }
                AiStreamDelta::ThinkingDelta(text)
                | AiStreamDelta::ThinkingDeltaWithMetadata { text, .. }
                | AiStreamDelta::ReasoningSummaryDelta { text, .. } => {
                    self.thinking_signature_emitted = false;
                    if text.is_empty() {
                        continue;
                    }
                    self.reasoning_has_text = true;
                    let chunk = serde_json::json!({
                        "candidates": [{
                            "index": self.candidate_index,
                            "content": {
                                "role": "model",
                                "parts": [{"text": text, "thought": true}]
                            },
                        }],
                        "modelVersion": self.model,
                    });
                    events.push(SseEvent::new(None, chunk.to_string()));
                }
                AiStreamDelta::ThinkingSignature(signature) => {
                    self.emit_thinking_signature(&mut events, signature);
                    self.thinking_signature_emitted = true;
                }
                AiStreamDelta::PlatformToolActivityStart {
                    activity_id,
                    tool_name,
                    title,
                    ..
                } => {
                    self.thinking_signature_emitted = false;
                    let line = format!(
                        "{}\n",
                        stravia_runtime_contract::protocol::ir::format_activity_start_line(
                            tool_name, title
                        )
                    );
                    self.pending_activities
                        .insert(activity_id.clone(), (tool_name.clone(), title.clone()));
                    let chunk = serde_json::json!({
                        "candidates": [{
                            "index": self.candidate_index,
                            "content": {
                                "role": "model",
                                "parts": [{"text": line, "thought": true}]
                            },
                        }],
                        "modelVersion": self.model,
                    });
                    events.push(SseEvent::new(None, chunk.to_string()));
                }
                AiStreamDelta::PlatformToolActivityProgress {
                    activity_id,
                    phase,
                    message,
                    ..
                } => {
                    self.thinking_signature_emitted = false;
                    let tool_name = self
                        .pending_activities
                        .get(activity_id)
                        .map(|(tool, _)| tool.as_str())
                        .unwrap_or("Tool");
                    let line = format!(
                        "{}\n",
                        stravia_runtime_contract::protocol::ir::format_activity_progress_line(
                            tool_name,
                            phase,
                            message.as_deref()
                        )
                    );
                    let chunk = serde_json::json!({
                        "candidates": [{
                            "index": self.candidate_index,
                            "content": {
                                "role": "model",
                                "parts": [{"text": line, "thought": true}]
                            },
                        }],
                        "modelVersion": self.model,
                    });
                    events.push(SseEvent::new(None, chunk.to_string()));
                }
                AiStreamDelta::PlatformToolActivityDone {
                    activity_id,
                    tool_name,
                    title,
                    status,
                    result,
                    elapsed_ms,
                    history_marker,
                    hidden,
                    ..
                } => {
                    let prev = self.pending_activities.remove(activity_id);
                    if !*hidden
                        && *status
                            != stravia_runtime_contract::protocol::ir::PlatformToolActivityStatus::Running
                    {
                        let eff_tool = tool_name
                            .as_deref()
                            .or_else(|| prev.as_ref().map(|(tool, _)| tool.as_str()))
                            .unwrap_or("Tool");
                        let eff_title = title
                            .as_deref()
                            .or_else(|| prev.as_ref().map(|(_, title)| title.as_str()))
                            .unwrap_or("");
                        let line = format!(
                            "{}\n",
                            stravia_runtime_contract::protocol::ir::format_activity_done_line(
                                eff_tool,
                                eff_title,
                                *status,
                                result.as_ref(),
                                Some(*elapsed_ms),
                            )
                        );
                        let chunk = serde_json::json!({
                            "candidates": [{
                                "index": self.candidate_index,
                                "content": {
                                    "role": "model",
                                    "parts": [{"text": line, "thought": true}]
                                },
                            }],
                            "modelVersion": self.model,
                        });
                        events.push(SseEvent::new(None, chunk.to_string()));
                    }
                    if let Some(reference) = history_marker.as_deref().and_then(
                        stravia_runtime_contract::protocol::ir::extract_history_marker_reference,
                    ) {
                        let sig = stravia_runtime_contract::protocol::ir::encode_signature_marker(
                            reference,
                        );
                        self.emit_thinking_signature(&mut events, &sig);
                        self.thinking_signature_emitted = true;
                    }
                }
                AiStreamDelta::ItemDone { index, item } => {
                    if let Some(call) = item.function_call_ref() {
                        let tool = self.tools.remove(index).unwrap_or_else(|| StreamToolCall {
                            name: call.name.clone(),
                            id: call.id.as_str().to_owned(),
                            arguments: String::new(),
                            signature: None,
                        });
                        self.emit_tool_call(tool, &call.arguments, &mut events);
                    }
                    if let Some((text, signature)) = item.thinking_ref() {
                        if let Some(pending) = self.pending_signature.take() {
                            self.emit_thinking_signature(&mut events, &pending);
                        } else if !self.thinking_signature_emitted
                            && let Some(signature) = signature
                        {
                            if text.is_empty() {
                                self.pending_signature = Some(signature.to_owned());
                            } else {
                                self.emit_thinking_signature(&mut events, signature);
                            }
                        }
                    }
                    self.thinking_signature_emitted = false;
                    if let Some((summary, content, _)) = item.reasoning_ref()
                        && !self.reasoning_has_text
                    {
                        for text in summary
                            .iter()
                            .chain(content)
                            .filter(|text| !text.is_empty())
                        {
                            events.push(SseEvent::new(None, serde_json::json!({
                                "candidates": [{"index": self.candidate_index, "content": {"role": "model", "parts": [{"text": text, "thought": true}]}}],
                                "modelVersion": self.model,
                            }).to_string()));
                        }
                    }
                    self.reasoning_has_text = false;
                    if let Some(part) = google_media_part(item) {
                        events.push(SseEvent::new(None, serde_json::json!({"candidates":[{"index":self.candidate_index,"content":{"role":"model","parts":[part]}}],"modelVersion":self.model}).to_string()));
                    }
                }
                AiStreamDelta::TextDelta(text)
                | AiStreamDelta::TextDeltaWithMetadata { text, .. }
                | AiStreamDelta::RefusalDelta(text)
                | AiStreamDelta::RefusalDeltaWithIndex { text, .. } => {
                    let chunk = serde_json::json!({
                        "candidates": [{
                            "index": self.candidate_index,
                            "content": {"role": "model", "parts": [{"text": text}]},
                        }],
                        "modelVersion": self.model,
                    });
                    events.push(SseEvent::new(None, chunk.to_string()));
                }
                AiStreamDelta::ToolCallStart { index, id, name } => {
                    self.tools.insert(
                        *index,
                        StreamToolCall {
                            name: name.clone(),
                            id: id.clone(),
                            arguments: String::new(),
                            signature: self.pending_signature.take(),
                        },
                    );
                }
                AiStreamDelta::ToolCallDelta { index, arguments } => {
                    let Some(tool) = self.tools.get_mut(index) else {
                        continue;
                    };
                    tool.arguments.push_str(arguments);
                }
                AiStreamDelta::Usage(u) => {
                    if crate::accumulator::merge_usage_snapshot(&mut self.usage, u) {
                        self.usage_observed = true;
                    }
                }
                AiStreamDelta::Unknown { raw } => {
                    let Ok(value) = serde_json::from_str::<Value>(raw) else {
                        continue;
                    };
                    if let Some(index) = value
                        .get("__google_native_candidate_index")
                        .and_then(Value::as_u64)
                    {
                        self.candidate_index = index;
                        continue;
                    }
                    if let Some(candidates) = value
                        .get("__google_native_candidates")
                        .and_then(Value::as_array)
                    {
                        let mut chunk = serde_json::json!({"candidates": candidates, "modelVersion": self.model});
                        add_stream_response_metadata(&mut chunk, &self.response_metadata);
                        events.push(SseEvent::new(None, chunk.to_string()));
                        continue;
                    }
                    if let Some(metadata) = value
                        .get("__google_response_metadata")
                        .and_then(Value::as_object)
                    {
                        merge_json_object(&mut self.response_metadata, metadata);
                        continue;
                    }
                    let chunk = serde_json::json!({
                        "candidates": [{
                            "index": self.candidate_index,
                            "content": {"role": "model", "parts": [value]},
                        }],
                        "modelVersion": self.model,
                    });
                    events.push(SseEvent::new(None, chunk.to_string()));
                }
                AiStreamDelta::StreamError { error } => {
                    let error = serde_json::json!({
                        "error": {
                            "code": error.status_code.unwrap_or(500),
                            "message": error.message,
                            "status": error.kind.to_string(),
                        }
                    });
                    events.push(SseEvent::new(None, error.to_string()));
                }
                AiStreamDelta::Done { stop_reason } => {
                    self.flush_tool_calls(&mut events);
                    let gemini_reason = match stop_reason.as_str() {
                        "stop" | "tool_calls" => "STOP",
                        "length" => "MAX_TOKENS",
                        other => other,
                    };
                    let mut chunk = serde_json::json!({
                        "candidates": [{
                            "index": self.candidate_index,
                            "content": {"role": "model", "parts": []},
                            "finishReason": gemini_reason,
                        }],
                    });
                    if self.usage_observed {
                        chunk["usageMetadata"] = merge_usage_counts(
                            self.response_metadata
                                .get("usageMetadata")
                                .cloned()
                                .unwrap_or_else(|| google_usage_from_counts(&self.usage)),
                            &AiResponse {
                                usage: self.usage.clone(),
                                ..AiResponse::new("", self.model.clone())
                            },
                        );
                    } else if let Some(usage) = self.response_metadata.get("usageMetadata") {
                        chunk["usageMetadata"] = usage.clone();
                    }
                    add_stream_response_metadata(&mut chunk, &self.response_metadata);
                    events.push(SseEvent::new(None, chunk.to_string()));
                }
                _ => {}
            }
        }

        events
    }

    pub(crate) fn format_done(&mut self) -> Vec<SseEvent> {
        let mut events = Vec::new();
        self.flush_tool_calls(&mut events);
        if let Some(signature) = self.pending_signature.take() {
            self.emit_thinking_signature(&mut events, &signature);
        }
        events
    }

    fn emit_tool_call(&self, tool: StreamToolCall, arguments: &str, events: &mut Vec<SseEvent>) {
        let Ok(args @ Value::Object(_)) = serde_json::from_str::<Value>(arguments) else {
            return;
        };
        let args = normalize_tool_args(&tool.name, args);
        let mut part = serde_json::json!({"functionCall": {
            "id": tool.id, "name": tool.name, "args": args
        }});
        if let Some(signature) = tool.signature {
            part["thoughtSignature"] = Value::String(signature);
        }
        events.push(SseEvent::new(
            None,
            serde_json::json!({
                "candidates": [{"index": self.candidate_index, "content": {"role": "model", "parts": [part]}}]
            })
            .to_string(),
        ));
    }

    fn flush_tool_calls(&mut self, events: &mut Vec<SseEvent>) {
        let mut tools: Vec<_> = self.tools.drain().collect();
        tools.sort_unstable_by_key(|(index, _)| *index);
        for (_, mut tool) in tools {
            let arguments = std::mem::take(&mut tool.arguments);
            self.emit_tool_call(tool, &arguments, events);
        }
    }
}

fn google_parts_from_response(resp: &AiResponse) -> Vec<Value> {
    let mut parts = Vec::new();
    for item in &resp.items {
        if let Some((summary, content, _)) = item.reasoning_ref() {
            parts.extend(
                summary
                    .iter()
                    .chain(content)
                    .filter(|text| !text.is_empty())
                    .map(|text| serde_json::json!({"text": text, "thought": true})),
            );
        } else if let Some((thinking, signature)) = item.thinking_ref() {
            let mut part = serde_json::json!({"text": thinking, "thought": true});
            if let Some(signature) = signature {
                part["thoughtSignature"] = Value::String(signature.to_owned());
            }
            parts.push(part);
        } else if let Some(activity) = item.platform_tool_activity_ref() {
            let text = activity_text(activity);
            let signature = activity
                .marker_reference()
                .map(stravia_runtime_contract::protocol::ir::encode_signature_marker);
            if !text.is_empty() || signature.is_some() {
                let mut part = serde_json::json!({"text": text, "thought": true});
                if let Some(signature) = signature {
                    part["thoughtSignature"] = Value::String(signature);
                }
                parts.push(part);
            }
        } else if let Some(text) = item.output_text_ref()
            && !text.is_empty()
        {
            parts.push(serde_json::json!({"text": text}));
        } else if let Some(call) = item.function_call_ref() {
            let Ok(args @ Value::Object(_)) = serde_json::from_str(&call.arguments) else {
                continue;
            };
            parts.push(serde_json::json!({
                "functionCall": {"id": call.id, "name": call.name, "args": args}
            }));
        } else if let Some(part) = google_media_part(item) {
            parts.push(part);
        } else if let Some(raw) = item.unknown_ref() {
            parts.push(raw.clone());
        }
    }
    super::encoder::pair_thought_signatures(&mut parts);
    parts
}

fn google_media_part(item: &AiItem) -> Option<Value> {
    use stravia_runtime_contract::protocol::ir::{ContentBlock, MessageContent};
    let MessageContent::Blocks(blocks) = &item.content else {
        return None;
    };
    let [
        block @ (ContentBlock::Image { .. }
        | ContentBlock::Audio { .. }
        | ContentBlock::Video { .. }
        | ContentBlock::File { .. }),
    ] = blocks.as_slice()
    else {
        return None;
    };
    // 这里只处理媒体块；媒体块在 Gemini 上总有对应 part。
    let mut part = super::encoder::encode_content_block_for_gemini(block.clone(), &HashMap::new())?;
    if let Some(extra) = item
        .meta
        .as_ref()
        .and_then(|meta| meta.get("__google_media_part"))
        .and_then(Value::as_object)
    {
        part.as_object_mut()?.extend(
            extra
                .iter()
                .map(|(key, value)| (key.clone(), value.clone())),
        );
    }
    Some(part)
}

fn google_media_item(part: &Value) -> Result<Option<AiItem>> {
    use stravia_runtime_contract::protocol::ir::{ContentBlock, MediaSource, MessageContent, Role};
    let Some(data) = part.get("inlineData") else {
        return Ok(None);
    };
    let mime = data
        .get("mimeType")
        .and_then(Value::as_str)
        .ok_or_else(|| anyhow::anyhow!("Gemini inlineData is missing mimeType"))?;
    let data = data
        .get("data")
        .and_then(Value::as_str)
        .ok_or_else(|| anyhow::anyhow!("Gemini inlineData is missing data"))?;
    let source = MediaSource::Base64 {
        media_type: mime.to_owned(),
        data: data.to_owned(),
    };
    let block = if mime.starts_with("image/") {
        ContentBlock::Image {
            source,
            detail: None,
            cache_control: None,
        }
    } else if mime.starts_with("audio/") {
        ContentBlock::Audio { source }
    } else if mime.starts_with("video/") {
        ContentBlock::Video {
            source,
            media_type: Some(mime.to_owned()),
        }
    } else {
        ContentBlock::File {
            source,
            media_type: Some(mime.to_owned()),
        }
    };
    let extra = part
        .as_object()
        .map(|fields| {
            fields
                .iter()
                .filter(|(key, _)| key.as_str() != "inlineData")
                .map(|(key, value)| (key.clone(), value.clone()))
                .collect::<Map<String, Value>>()
        })
        .unwrap_or_default();
    Ok(Some(AiItem {
        role: Role::Assistant,
        content: MessageContent::Blocks(vec![block]),
        tool_calls: None,
        tool_call_id: None,
        meta: Some(
            stravia_runtime_contract::protocol::ir::AiItemMetadata::boxed(
                serde_json::json!({"__google_media_part": extra}),
            ),
        ),
    }))
}

fn canonical_text_part(part: &Value) -> Option<(&str, bool, Option<&str>)> {
    let fields = part.as_object()?;
    if !fields
        .keys()
        .all(|key| matches!(key.as_str(), "text" | "thought" | "thoughtSignature"))
    {
        return None;
    }
    let text = fields.get("text")?.as_str()?;
    let thought = match fields.get("thought") {
        None | Some(Value::Null) => false,
        Some(Value::Bool(thought)) => *thought,
        Some(_) => return None,
    };
    let thought_signature = match fields.get("thoughtSignature") {
        None | Some(Value::Null) => None,
        Some(Value::String(signature)) => Some(signature.as_str()),
        Some(_) => return None,
    };
    Some((text, thought, thought_signature))
}

fn canonical_function_call_part(part: &Value) -> Option<(&Map<String, Value>, Option<&str>)> {
    let fields = part.as_object()?;
    if !fields
        .keys()
        .all(|key| matches!(key.as_str(), "functionCall" | "thoughtSignature"))
    {
        return None;
    }
    let function_call = fields.get("functionCall")?.as_object()?;
    if !function_call
        .keys()
        .all(|key| matches!(key.as_str(), "id" | "name" | "args"))
        || !function_call.get("name").is_some_and(Value::is_string)
        || function_call
            .get("id")
            .is_some_and(|id| !id.is_null() && !id.is_string())
    {
        return None;
    }
    let thought_signature = match fields.get("thoughtSignature") {
        None | Some(Value::Null) => None,
        Some(Value::String(signature)) => Some(signature.as_str()),
        Some(_) => return None,
    };
    Some((function_call, thought_signature))
}

fn preserve_google_response_metadata(resp: &mut AiResponse, raw: &Value) {
    let mut metadata = serde_json::Map::new();
    if let Some(obj) = raw.as_object() {
        for (key, value) in obj {
            if key != "candidates" {
                metadata.insert(key.clone(), value.clone());
            }
        }
    }

    if let Some(candidate) = raw
        .get("candidates")
        .and_then(Value::as_array)
        .and_then(|arr| arr.first())
        .and_then(Value::as_object)
    {
        let mut candidate_extra = serde_json::Map::new();
        for (key, value) in candidate {
            if key != "content" && key != "finishReason" {
                candidate_extra.insert(key.clone(), value.clone());
            }
        }
        if !candidate_extra.is_empty() {
            metadata.insert(
                "__candidate_extra".to_string(),
                Value::Object(candidate_extra),
            );
        }

        if let Some(content) = candidate.get("content").and_then(Value::as_object) {
            let mut content_extra = serde_json::Map::new();
            for (key, value) in content {
                if key != "role" && key != "parts" {
                    content_extra.insert(key.clone(), value.clone());
                }
            }
            if !content_extra.is_empty() {
                metadata.insert("__content_extra".to_string(), Value::Object(content_extra));
            }
        }
    }

    if !metadata.is_empty() {
        resp.vendor.ingress.insert(
            "__google_response_metadata".to_string(),
            Value::Object(metadata),
        );
    }
}

fn add_preserved_google_response_metadata(out: &mut Value, resp: &AiResponse) {
    let Some(metadata) = resp
        .vendor
        .ingress
        .get("__google_response_metadata")
        .and_then(Value::as_object)
    else {
        if !resp.model.is_empty() {
            out.as_object_mut()
                .expect("Gemini response is an object")
                .insert(
                    "modelVersion".to_string(),
                    Value::String(resp.model.clone()),
                );
        }
        if !resp.id.is_empty() {
            out.as_object_mut()
                .expect("Gemini response is an object")
                .insert("responseId".to_string(), Value::String(resp.id.clone()));
        }
        return;
    };

    let obj = out.as_object_mut().expect("Gemini response is an object");
    for (key, value) in metadata {
        if key.starts_with("__") {
            continue;
        }
        if key == "usageMetadata" {
            obj.insert(
                "usageMetadata".to_string(),
                merge_usage_counts(value.clone(), resp),
            );
        } else {
            obj.insert(key.clone(), value.clone());
        }
    }
    if let Some(candidate_extra) = metadata.get("__candidate_extra").and_then(Value::as_object)
        && let Some(candidate) = out
            .get_mut("candidates")
            .and_then(Value::as_array_mut)
            .and_then(|arr| arr.first_mut())
            .and_then(Value::as_object_mut)
    {
        merge_json_object(candidate, candidate_extra);
    }
    if let Some(content_extra) = metadata.get("__content_extra").and_then(Value::as_object)
        && let Some(content) = out
            .get_mut("candidates")
            .and_then(Value::as_array_mut)
            .and_then(|arr| arr.first_mut())
            .and_then(|candidate| candidate.get_mut("content"))
            .and_then(Value::as_object_mut)
    {
        merge_json_object(content, content_extra);
    }
}

fn google_usage_metadata(resp: &AiResponse) -> Value {
    let preserved = resp
        .vendor
        .ingress
        .get("__google_response_metadata")
        .and_then(|m| m.get("usageMetadata"));
    if let Some(usage) = preserved {
        return merge_usage_counts(usage.clone(), resp);
    }

    google_usage_from_counts(&resp.usage)
}

fn merge_usage_counts(mut usage: Value, resp: &AiResponse) -> Value {
    let Some(obj) = usage.as_object_mut() else {
        return google_usage_metadata_fallback(resp);
    };
    let reasoning_tokens = resp.usage.reasoning_tokens.unwrap_or(0);
    obj.insert(
        "promptTokenCount".to_string(),
        resp.usage.prompt_tokens.into(),
    );
    obj.insert(
        "candidatesTokenCount".to_string(),
        resp.usage
            .completion_tokens
            .saturating_sub(reasoning_tokens)
            .into(),
    );
    obj.insert(
        "totalTokenCount".to_string(),
        if resp.usage.total_tokens > 0 {
            resp.usage.total_tokens
        } else {
            resp.usage.prompt_tokens + resp.usage.completion_tokens
        }
        .into(),
    );
    if resp.usage.reasoning_tokens.is_some() {
        obj.insert("thoughtsTokenCount".to_string(), reasoning_tokens.into());
    }
    if let Some(cache_read_tokens) = resp.usage.cache_read_tokens {
        obj.entry("cachedContentTokenCount".to_string())
            .or_insert_with(|| cache_read_tokens.into());
    }
    usage
}

fn google_usage_metadata_fallback(resp: &AiResponse) -> Value {
    google_usage_from_counts(&resp.usage)
}

fn google_usage_from_counts(usage: &Usage) -> Value {
    let reasoning_tokens = usage.reasoning_tokens.unwrap_or(0);
    let candidate_tokens = usage.completion_tokens.saturating_sub(reasoning_tokens);
    let mut metadata = serde_json::json!({
        "promptTokenCount": usage.prompt_tokens,
        "candidatesTokenCount": candidate_tokens,
        "totalTokenCount": usage.prompt_tokens + usage.completion_tokens,
    });
    if usage.reasoning_tokens.is_some() {
        metadata["thoughtsTokenCount"] = reasoning_tokens.into();
    }
    if let Some(cache_read_tokens) = usage.cache_read_tokens {
        metadata["cachedContentTokenCount"] = cache_read_tokens.into();
    }
    metadata
}

fn merge_json_object(
    target: &mut serde_json::Map<String, Value>,
    source: &serde_json::Map<String, Value>,
) {
    for (key, value) in source {
        target.entry(key.clone()).or_insert_with(|| value.clone());
    }
}

fn google_stream_metadata(chunk: &Value) -> Option<Value> {
    let mut metadata = serde_json::Map::new();
    if let Some(obj) = chunk.as_object() {
        for (key, value) in obj {
            if key != "candidates" {
                metadata.insert(key.clone(), value.clone());
            }
        }
    }
    if metadata.is_empty() {
        None
    } else {
        Some(Value::Object(metadata))
    }
}

fn add_stream_response_metadata(out: &mut Value, metadata: &serde_json::Map<String, Value>) {
    let obj = out
        .as_object_mut()
        .expect("Gemini stream chunk is an object");
    for (key, value) in metadata {
        if key == "usageMetadata" || key == "candidates" {
            continue;
        }
        obj.entry(key.clone()).or_insert_with(|| value.clone());
    }
}

fn extract_gemini_usage(v: &Value) -> Usage {
    let usage = v
        .get("usageMetadata")
        .or_else(|| v.get("usage_metadata"))
        .or_else(|| v.get("usage"));
    let Some(u) = usage else {
        return Usage::default();
    };

    let input = first_u64(
        u,
        &[
            "promptTokenCount",
            "prompt_tokens",
            "inputTokenCount",
            "input_tokens",
        ],
    );
    let total = first_u64(u, &["totalTokenCount", "total_tokens"]);
    let candidate_output = first_u64(
        u,
        &[
            "candidatesTokenCount",
            "completion_tokens",
            "outputTokenCount",
            "output_tokens",
        ],
    );
    let thoughts = first_u64(
        u,
        &["thoughtsTokenCount", "reasoning_tokens", "thought_tokens"],
    );
    let cache_read = first_u64(
        u,
        &["cachedContentTokenCount", "cached_content_token_count"],
    );
    let output = input.and_then(|input| {
        total
            .and_then(|total| total.checked_sub(input))
            .or_else(|| candidate_output.map(|output| output.saturating_add(thoughts.unwrap_or(0))))
    });

    Usage {
        prompt_tokens: input.unwrap_or(0) as u32,
        completion_tokens: output.unwrap_or(0) as u32,
        total_tokens: input
            .zip(output)
            .map(|(input, output)| total.unwrap_or(input.saturating_add(output)))
            .unwrap_or(0) as u32,
        required_components_known: input.is_some() && output.is_some(),
        cache_read_tokens: cache_read.map(|tokens| tokens as u32),
        reasoning_tokens: thoughts.map(|tokens| tokens as u32),
        ..Usage::default()
    }
}

fn first_u64(obj: &Value, keys: &[&str]) -> Option<u64> {
    keys.iter()
        .find_map(|k| obj.get(*k).and_then(|v| v.as_u64()))
}

fn normalize_tool_args(tool_name: &str, mut args: Value) -> Value {
    let Some(obj) = args.as_object_mut() else {
        return args;
    };

    if let Some(v) = obj.get("exclude_patterns").cloned() {
        obj.insert(
            "exclude_patterns".to_string(),
            normalize_stringified_string_array(v),
        );
    }
    if let Some(v) = obj.remove("exclude_pattern") {
        let normalized = match v {
            Value::String(s) => Value::Array(vec![Value::String(s)]),
            other => normalize_stringified_string_array(other),
        };
        obj.entry("exclude_patterns".to_string())
            .or_insert(normalized);
    }

    match tool_name {
        "glob" => {
            if let Some(v) = obj.remove("include_pattern") {
                obj.entry("pattern".to_string()).or_insert(v);
            }
            if let Some(v) = obj.remove("path") {
                obj.entry("root_dir".to_string()).or_insert(v);
            }
            if let Some(v) = obj.remove("search_root") {
                obj.entry("root_dir".to_string()).or_insert(v);
            }
        }
        "list_directory" => {
            if let Some(v) = obj.remove("path") {
                obj.entry("dir_path".to_string()).or_insert(v);
            }
        }
        _ => {}
    }

    args
}

fn normalize_stringified_string_array(v: Value) -> Value {
    match v {
        Value::String(s) => {
            let parsed = serde_json::from_str::<Value>(&s).ok();
            if let Some(Value::Array(arr)) = parsed {
                let only_strings = arr.iter().all(|item| item.is_string());
                if only_strings {
                    return Value::Array(arr);
                }
            }
            Value::String(s)
        }
        Value::Array(arr) => Value::Array(arr),
        other => other,
    }
}

#[cfg(test)]
mod tests;
