use std::collections::{BTreeMap, HashMap};

use super::formatter::{format_usage, gateway_item_id, response_resource_snapshot};
use crate::SseEvent;
use stravia_runtime_contract::protocol::ir::AiItemStatus;
use stravia_runtime_contract::protocol::ir::usage::Usage;
use stravia_runtime_contract::protocol::ir::vendor_ext::CHAT_REASONING_FIELD_META;
use stravia_runtime_contract::protocol::ir::vendor_ext::OPEN_RESPONSES_PROVIDER_STORE_META;
use stravia_runtime_contract::protocol::ir::{AiError, AiErrorKind, AiStreamDelta};

fn public_stream_error(error: &AiError) -> serde_json::Value {
    if error.kind == AiErrorKind::Unknown
        && error.status_code == Some(502)
        && error
            .raw
            .as_ref()
            .and_then(|raw| raw.get("code"))
            .and_then(serde_json::Value::as_str)
            == Some("STRAVIA_STREAM_PARSE_ERROR")
    {
        return serde_json::json!({
            "type": "invalid_upstream_response",
            "code": "invalid_upstream_response",
            "message": "Invalid upstream response",
            "param": null,
            "retryable": false,
        });
    }
    if let Some((code, message)) =
        stravia_runtime_contract::redaction::platform_redaction_stream_error(error)
    {
        return serde_json::json!({
            "type": code,
            "code": code,
            "message": message,
            "param": null,
            "retryable": false,
        });
    }
    let kind = super::stream_error_kind(error);
    let code = match &kind {
        AiErrorKind::ServerError
        | AiErrorKind::ServiceUnavailable
        | AiErrorKind::Timeout
        | AiErrorKind::ModelNotAvailable
        | AiErrorKind::StreamMidError
        | AiErrorKind::UnexpectedEof => "server_error".to_owned(),
        AiErrorKind::RateLimitError => "rate_limit_error".to_owned(),
        _ => kind.to_string(),
    };
    serde_json::json!({
        "type": code.clone(),
        "code": code,
        "message": "The response stream failed.",
        "param": null,
    })
}

struct PendingFunctionCall {
    output_index: usize,
    item_id: String,
    call_id: String,
    name: String,
    namespace: Option<String>,
    arguments: String,
    is_custom: bool,
    status: Option<AiItemStatus>,
    done_emitted: bool,
}

impl PendingFunctionCall {
    fn to_wire_item(&self, default_status: &str) -> serde_json::Value {
        let mut item = if self.is_custom {
            serde_json::json!({
                "type": "custom_tool_call",
                "id": self.item_id,
                "call_id": self.call_id,
                "name": self.name,
                "input": self.arguments,
                "status": self.status.map(AiItemStatus::as_str).unwrap_or(default_status)
            })
        } else {
            serde_json::json!({
                "type": "function_call",
                "id": self.item_id,
                "call_id": self.call_id,
                "name": self.name,
                "arguments": self.arguments,
                "status": self.status.map(AiItemStatus::as_str).unwrap_or(default_status)
            })
        };
        if let Some(namespace) = &self.namespace {
            item["namespace"] = serde_json::Value::String(namespace.clone());
        }
        item
    }
}

struct PendingOutputItem {
    output_index: usize,
    item: serde_json::Value,
    done: bool,
}
struct PendingIndexedMessage {
    item_id: String,
    content: BTreeMap<usize, String>,
    refusals: BTreeMap<usize, String>,
    status: Option<AiItemStatus>,
}
struct PendingIndexedReasoning {
    item_id: String,
    summary: BTreeMap<usize, String>,
    // The IR retains summary deltas, not part-done events. A new index closes this part.
    active_summary_index: Option<usize>,
    content: BTreeMap<usize, String>,
    encrypted_content: Option<String>,
}

struct PendingPlatformActivity {
    activity_id: String,
    output_index: usize,
    item_id: String,
    tool_name: String,
    title: String,
    kind: stravia_runtime_contract::protocol::ir::PlatformToolActivityKind,
    status: stravia_runtime_contract::protocol::ir::PlatformToolActivityStatus,
    steps: Vec<stravia_runtime_contract::protocol::ir::PlatformToolActivityStep>,
    result: Option<stravia_runtime_contract::protocol::ir::PlatformToolActivityResult>,
    elapsed_ms: Option<u64>,
    summary_text: String,
    history_marker: Option<String>,
    hidden: bool,
}

pub struct ResponsesStreamFormatter {
    resp_id: String,
    msg_id: String,
    message_output_index: Option<usize>,
    model: String,
    accumulated_text: String,
    accumulated_refusal: String,
    text_content_index: Option<usize>,
    refusal_content_index: Option<usize>,
    next_message_content_index: usize,
    accumulated_reasoning: String,
    accumulated_reasoning_content: String,
    /// Ciphertext delivered by the typed Reasoning that completes the open unindexed item.
    reasoning_encrypted_content: Option<String>,
    reasoning_summary_started: bool,
    usage: Usage,
    started: bool,
    completed: bool,
    completion_frontier: usize,
    pending_completions: BTreeMap<usize, Vec<SseEvent>>,
    completed_messages: BTreeMap<usize, serde_json::Value>,
    output_index_base: usize,
    next_output_index: usize,
    next_sequence_number: u64,
    reasoning_item_id: Option<String>,
    reasoning_output_index: Option<usize>,
    sealed_reasoning_items: BTreeMap<usize, serde_json::Value>,
    tool_index_map: HashMap<usize, usize>,
    pending_tool_namespaces: HashMap<usize, String>,
    tool_calls: Vec<PendingFunctionCall>,
    standalone_items: Vec<PendingOutputItem>,
    completed_message_content: HashMap<usize, Vec<serde_json::Value>>,
    completed_item_fields: HashMap<usize, serde_json::Map<String, serde_json::Value>>,
    indexed_reasoning: BTreeMap<usize, PendingIndexedReasoning>,
    indexed_messages: BTreeMap<usize, PendingIndexedMessage>,
    indexed_function_outputs: BTreeMap<usize, serde_json::Value>,
    pending_activities: HashMap<String, PendingPlatformActivity>,
    pending_annotations: Vec<serde_json::Value>,
    response_profile: serde_json::Map<String, serde_json::Value>,
    compaction_requested: bool,
}

impl Default for ResponsesStreamFormatter {
    fn default() -> Self {
        Self::new()
    }
}

impl ResponsesStreamFormatter {
    pub fn new() -> Self {
        Self {
            resp_id: stravia_runtime_contract::identifier::new_id(),
            msg_id: String::new(),
            message_output_index: None,
            model: String::new(),
            accumulated_text: String::new(),
            accumulated_refusal: String::new(),
            text_content_index: None,
            refusal_content_index: None,
            next_message_content_index: 0,
            accumulated_reasoning: String::new(),
            accumulated_reasoning_content: String::new(),
            reasoning_encrypted_content: None,
            reasoning_summary_started: false,
            usage: Usage::default(),
            started: false,
            completed: false,
            completion_frontier: 0,
            pending_completions: BTreeMap::new(),
            completed_messages: BTreeMap::new(),
            output_index_base: 0,
            next_output_index: 0,
            next_sequence_number: 0,
            reasoning_item_id: None,
            reasoning_output_index: None,
            sealed_reasoning_items: BTreeMap::new(),
            tool_index_map: HashMap::new(),
            pending_tool_namespaces: HashMap::new(),
            tool_calls: Vec::new(),
            standalone_items: Vec::new(),
            completed_message_content: HashMap::new(),
            completed_item_fields: HashMap::new(),
            indexed_reasoning: BTreeMap::new(),
            indexed_messages: BTreeMap::new(),
            indexed_function_outputs: BTreeMap::new(),
            pending_activities: HashMap::new(),
            pending_annotations: Vec::new(),
            response_profile: serde_json::Map::new(),
            compaction_requested: false,
        }
    }

    pub(crate) fn begin_output_segment(&mut self) {
        // 后续上游响应从 0 重新编号。已公开的消息和平台活动仍占据原来的槽位，
        // 因此整段使用相同基址，保留段内稀疏索引和乱序完成的相对顺序。
        self.output_index_base = self.next_output_index;
        self.tool_index_map.clear();
        self.pending_tool_namespaces.clear();
    }

    pub(crate) fn set_response_profile_from_request(
        &mut self,
        request: &stravia_runtime_contract::protocol::ir::AiRequest,
        previous_response_id: Option<&str>,
    ) {
        self.compaction_requested = crate::codec::compaction::native_compaction_requested(request);
        if let serde_json::Value::Object(mut profile) =
            super::encoder::response_profile_from_request(request)
        {
            if let Some(previous_response_id) = previous_response_id {
                profile.insert(
                    "previous_response_id".into(),
                    serde_json::Value::String(previous_response_id.to_owned()),
                );
            }
            self.response_profile.extend(profile);
        }
    }

    fn apply_response_profile(&self, response: &mut serde_json::Value) {
        if let Some(object) = response.as_object_mut() {
            object.extend(self.response_profile.clone());
        }
    }

    fn ensure_started(&mut self, events: &mut Vec<SseEvent>) {
        if self.started {
            return;
        }
        self.started = true;
        events.extend(self.emit_preamble());
    }

    fn finalize_events(&mut self, events: &mut [SseEvent]) {
        for event in events {
            let Ok(mut body) = serde_json::from_str::<serde_json::Value>(&event.data) else {
                continue;
            };
            let Some(object) = body.as_object_mut() else {
                continue;
            };
            let Some(event_type) = object
                .get("type")
                .and_then(serde_json::Value::as_str)
                .map(str::to_owned)
            else {
                continue;
            };
            let output_index = object
                .get("output_index")
                .and_then(serde_json::Value::as_u64)
                .and_then(|index| usize::try_from(index).ok());
            if let Some(fields) =
                output_index.and_then(|index| self.completed_item_fields.get(&index))
                && let Some(item) = object
                    .get_mut("item")
                    .and_then(serde_json::Value::as_object_mut)
            {
                for (field, value) in fields {
                    item.entry(field.clone()).or_insert_with(|| value.clone());
                }
            }
            object.insert(
                "sequence_number".into(),
                serde_json::Value::from(self.next_sequence_number),
            );
            self.next_sequence_number += 1;
            event.event = Some(event_type);
            event.data = body.to_string();
        }
    }

    /// Only complete contiguous indices before terminal: an unseen lower index
    /// can still arrive on native streams. Deltas and added events never wait.
    /// Summary part closure is an intra-item boundary, not item completion:
    /// it must reach the client before the next summary part starts.
    fn order_completions(&mut self, events: Vec<SseEvent>) -> Vec<SseEvent> {
        if !events.iter().any(|event| {
            event.event.as_deref().is_some_and(|kind| {
                kind.ends_with(".done")
                    || matches!(
                        kind,
                        "response.completed" | "response.incomplete" | "response.failed"
                    )
            })
        }) {
            return events;
        }
        #[derive(serde::Deserialize)]
        struct CompletionIndex {
            output_index: usize,
        }
        let mut ordered = Vec::with_capacity(events.len());
        for event in events {
            let kind = event.event.as_deref();
            if kind.is_some_and(|kind| {
                kind.ends_with(".done")
                    && !matches!(
                        kind,
                        "response.reasoning_summary_text.done"
                            | "response.reasoning_summary_part.done"
                    )
            }) && let Ok(CompletionIndex {
                output_index: index,
            }) = serde_json::from_str::<CompletionIndex>(&event.data)
            {
                if index < self.completion_frontier {
                    continue;
                }
                let pending = self.pending_completions.entry(index).or_default();
                if !pending
                    .iter()
                    .any(|event| event.event.as_deref() == Some("response.output_item.done"))
                {
                    pending.push(event);
                }
                self.drain_completions(&mut ordered, false);
            } else {
                if matches!(
                    kind,
                    Some("response.completed" | "response.incomplete" | "response.failed")
                ) {
                    self.drain_completions(&mut ordered, true);
                }
                ordered.push(event);
            }
        }
        ordered
    }

    fn drain_completions(&mut self, events: &mut Vec<SseEvent>, terminal: bool) {
        loop {
            let index = if terminal {
                self.pending_completions
                    .first_key_value()
                    .map(|(index, _)| *index)
            } else {
                Some(self.completion_frontier)
            };
            let Some(index) = index else { break };
            let Some(pending) = self.pending_completions.get(&index) else {
                break;
            };
            if !pending
                .iter()
                .any(|event| event.event.as_deref() == Some("response.output_item.done"))
            {
                break;
            }
            events.extend(
                self.pending_completions
                    .remove(&index)
                    .expect("completion exists"),
            );
            self.completion_frontier = index + 1;
        }
    }

    fn finish_message(
        &mut self,
        events: &mut Vec<SseEvent>,
        output_index: usize,
        default_status: &str,
    ) {
        if self.completed_messages.contains_key(&output_index) {
            return;
        }
        let Some(message) = self.indexed_messages.get(&output_index) else {
            return;
        };
        let mut parts = BTreeMap::new();
        for (content_index, text) in &message.content {
            let part = self.terminal_content_part(
                output_index,
                *content_index,
                serde_json::json!({
                    "type": "output_text", "text": text, "annotations": [], "logprobs": []
                }),
            );
            events.push(SseEvent::new(
                Some("response.output_text.done"),
                serde_json::json!({
                    "type": "response.output_text.done", "item_id": message.item_id,
                    "output_index": output_index, "content_index": content_index, "text": text
                })
                .to_string(),
            ));
            parts.insert(*content_index, part);
        }
        for (content_index, refusal) in &message.refusals {
            let part = self.terminal_content_part(
                output_index,
                *content_index,
                serde_json::json!({
                    "type": "refusal", "refusal": refusal
                }),
            );
            events.push(SseEvent::new(
                Some("response.refusal.done"),
                serde_json::json!({
                    "type": "response.refusal.done", "item_id": message.item_id,
                    "output_index": output_index, "content_index": content_index, "refusal": refusal
                })
                .to_string(),
            ));
            parts.insert(*content_index, part);
        }
        for (content_index, part) in &parts {
            events.push(SseEvent::new(
                Some("response.content_part.done"),
                serde_json::json!({
                    "type": "response.content_part.done", "item_id": message.item_id,
                    "output_index": output_index, "content_index": content_index, "part": part
                })
                .to_string(),
            ));
        }
        let item = serde_json::json!({
            "type": "message", "id": message.item_id, "role": "assistant",
            "status": message.status.map(AiItemStatus::as_str).unwrap_or(default_status),
            "content": parts.into_values().collect::<Vec<_>>()
        });
        events.push(SseEvent::new(
            Some("response.output_item.done"),
            serde_json::json!({
                "type": "response.output_item.done", "output_index": output_index, "item": item
            })
            .to_string(),
        ));
        self.completed_messages.insert(output_index, item);
    }

    fn finish_unindexed_message(&mut self, events: &mut Vec<SseEvent>) {
        if let Some(index) = self.close_message(None) {
            self.flush_pending_annotations(events, index);
            self.finish_message(events, index, "completed");
        }
    }

    fn emit_preamble(&mut self) -> Vec<SseEvent> {
        let model = if self.model.is_empty() {
            "unknown"
        } else {
            self.model.as_str()
        };
        let mut response = response_resource_snapshot(
            &self.resp_id,
            model,
            "in_progress",
            Vec::new(),
            serde_json::Value::Null,
            serde_json::Value::Null,
            serde_json::Value::Null,
        );
        self.apply_response_profile(&mut response);
        vec![
            SseEvent::new(
                Some("response.created"),
                serde_json::json!({
                    "type": "response.created",
                    "response": response.clone(),
                })
                .to_string(),
            ),
            SseEvent::new(
                Some("response.in_progress"),
                serde_json::json!({
                    "type": "response.in_progress",
                    "response": response,
                })
                .to_string(),
            ),
        ]
    }

    fn ensure_message_started(&mut self, events: &mut Vec<SseEvent>) {
        self.ensure_started(events);
        self.seal_reasoning_item(events);
        if self.message_output_index.is_some() {
            return;
        }
        let output_index = self.next_output_index;
        self.next_output_index += 1;
        self.message_output_index = Some(output_index);
        self.msg_id = gateway_item_id("msg", &self.resp_id, output_index);
        events.push(SseEvent::new(
            Some("response.output_item.added"),
            serde_json::json!({
                "type": "response.output_item.added",
                "output_index": output_index,
                "item": {
                    "type": "message",
                    "id": self.msg_id,
                    "status": "in_progress",
                    "role": "assistant",
                    "content": []
                }
            })
            .to_string(),
        ));
    }

    fn ensure_text_started(&mut self, events: &mut Vec<SseEvent>) {
        self.ensure_message_started(events);
        if self.text_content_index.is_some() {
            return;
        }
        let content_index = self.next_message_content_index;
        self.next_message_content_index += 1;
        self.text_content_index = Some(content_index);
        events.push(SseEvent::new(
            Some("response.content_part.added"),
            serde_json::json!({
                "type": "response.content_part.added",
                "item_id": self.msg_id,
                "output_index": self.message_output_index.expect("message started"),
                "content_index": content_index,
                "part": {
                    "type": "output_text",
                    "text": "",
                    "annotations": []
                }
            })
            .to_string(),
        ));
    }

    fn ensure_refusal_started(&mut self, events: &mut Vec<SseEvent>) {
        self.ensure_message_started(events);
        if self.refusal_content_index.is_some() {
            return;
        }
        let content_index = self.next_message_content_index;
        self.next_message_content_index += 1;
        self.refusal_content_index = Some(content_index);
        events.push(SseEvent::new(
            Some("response.content_part.added"),
            serde_json::json!({
                "type": "response.content_part.added",
                "item_id": self.msg_id,
                "output_index": self.message_output_index.expect("message started"),
                "content_index": content_index,
                "part": {
                    "type": "refusal",
                    "refusal": ""
                }
            })
            .to_string(),
        ));
    }

    fn close_message(&mut self, status: Option<AiItemStatus>) -> Option<usize> {
        let output_index = self.message_output_index.take()?;
        let mut content = BTreeMap::new();
        if let Some(content_index) = self.text_content_index.take() {
            content.insert(content_index, std::mem::take(&mut self.accumulated_text));
        }
        let mut refusals = BTreeMap::new();
        if let Some(content_index) = self.refusal_content_index.take() {
            refusals.insert(content_index, std::mem::take(&mut self.accumulated_refusal));
        }
        self.indexed_messages.insert(
            output_index,
            PendingIndexedMessage {
                item_id: std::mem::take(&mut self.msg_id),
                content,
                refusals,
                status,
            },
        );
        self.next_message_content_index = 0;
        Some(output_index)
    }

    fn ensure_reasoning_started(&mut self, events: &mut Vec<SseEvent>) {
        self.finish_unindexed_message(events);
        self.ensure_started(events);
        if self.reasoning_item_id.is_some() {
            return;
        }
        let item_id = gateway_item_id("rs", &self.resp_id, self.next_output_index);
        let output_index = self.next_output_index;
        self.next_output_index += 1;
        self.reasoning_item_id = Some(item_id.clone());
        self.reasoning_output_index = Some(output_index);
        events.push(SseEvent::new(
            Some("response.output_item.added"),
            serde_json::json!({
                "type": "response.output_item.added",
                "output_index": output_index,
                "item": {
                    "type": "reasoning",
                    "id": item_id,
                    "summary": [],
                    "content": []
                }
            })
            .to_string(),
        ));
    }

    fn reasoning_item(&self) -> serde_json::Value {
        let summary = if self.accumulated_reasoning.is_empty() {
            Vec::new()
        } else {
            vec![serde_json::json!({
                "type": "summary_text",
                "text": self.accumulated_reasoning
            })]
        };
        let mut item = serde_json::json!({
            "type": "reasoning",
            "id": self.reasoning_item_id,
            "summary": summary
        });
        if !self.accumulated_reasoning_content.is_empty() {
            item["content"] = serde_json::json!([{
                "type": "reasoning_text",
                "text": self.accumulated_reasoning_content
            }]);
        }
        if let Some(encrypted_content) = &self.reasoning_encrypted_content {
            item["encrypted_content"] = serde_json::Value::String(encrypted_content.clone());
        }
        item
    }

    /// Close the open unindexed reasoning item. The IR has no explicit
    /// thinking-finished delta, so a reasoning run ends when the stream moves on
    /// to another item. Thinking that resumes afterwards opens
    /// a fresh reasoning item, matching how the IR itemizes non-adjacent
    /// thinking blocks.
    fn seal_reasoning_item(&mut self, events: &mut Vec<SseEvent>) {
        let (Some(item_id), Some(output_index)) =
            (self.reasoning_item_id.clone(), self.reasoning_output_index)
        else {
            return;
        };
        if !self.accumulated_reasoning.is_empty() {
            events.push(SseEvent::new(
                Some("response.reasoning_summary_text.done"),
                serde_json::json!({
                    "type": "response.reasoning_summary_text.done",
                    "item_id": item_id,
                    "output_index": output_index,
                    "summary_index": 0,
                    "text": self.accumulated_reasoning
                })
                .to_string(),
            ));
            events.push(SseEvent::new(
                Some("response.reasoning_summary_part.done"),
                serde_json::json!({
                    "type": "response.reasoning_summary_part.done",
                    "item_id": item_id,
                    "output_index": output_index,
                    "summary_index": 0,
                    "part": {
                        "type": "summary_text",
                        "text": self.accumulated_reasoning
                    }
                })
                .to_string(),
            ));
        }
        if !self.accumulated_reasoning_content.is_empty() {
            events.push(SseEvent::new(
                Some("response.reasoning_text.done"),
                serde_json::json!({
                    "type": "response.reasoning_text.done",
                    "item_id": item_id,
                    "output_index": output_index,
                    "content_index": 0,
                    "text": self.accumulated_reasoning_content
                })
                .to_string(),
            ));
        }
        let item = self.reasoning_item();
        events.push(SseEvent::new(
            Some("response.output_item.done"),
            serde_json::json!({
                "type": "response.output_item.done",
                "output_index": output_index,
                "item": item
            })
            .to_string(),
        ));
        self.sealed_reasoning_items.insert(output_index, item);
        self.reasoning_item_id = None;
        self.reasoning_output_index = None;
        self.accumulated_reasoning.clear();
        self.accumulated_reasoning_content.clear();
        self.reasoning_encrypted_content = None;
        self.reasoning_summary_started = false;
    }

    fn emit_reasoning_delta(
        &mut self,
        events: &mut Vec<SseEvent>,
        text: &str,
        obfuscation: Option<&str>,
    ) {
        self.ensure_reasoning_started(events);
        // 空增量只负责为随后到达的密文打开条目，不代表一个可读正文片段。
        if text.is_empty() {
            return;
        }
        self.accumulated_reasoning_content.push_str(text);
        let mut event = serde_json::json!({
            "type": "response.reasoning_text.delta",
            "item_id": self.reasoning_item_id,
            "output_index": self.reasoning_output_index,
            "content_index": 0,
            "delta": text
        });
        if let Some(obfuscation) = obfuscation {
            event["obfuscation"] = serde_json::Value::String(obfuscation.to_owned());
        }
        events.push(SseEvent::new(
            Some("response.reasoning_text.delta"),
            event.to_string(),
        ));
    }

    fn emit_reasoning_summary_delta(
        &mut self,
        events: &mut Vec<SseEvent>,
        text: &str,
        obfuscation: Option<&str>,
    ) {
        self.ensure_reasoning_started(events);
        if !self.reasoning_summary_started {
            self.reasoning_summary_started = true;
            events.push(SseEvent::new(
                Some("response.reasoning_summary_part.added"),
                serde_json::json!({
                    "type": "response.reasoning_summary_part.added",
                    "item_id": self.reasoning_item_id,
                    "output_index": self.reasoning_output_index,
                    "summary_index": 0,
                    "part": {
                        "type": "summary_text",
                        "text": ""
                    }
                })
                .to_string(),
            ));
        }
        self.accumulated_reasoning.push_str(text);
        let mut event = serde_json::json!({
            "type": "response.reasoning_summary_text.delta",
            "item_id": self.reasoning_item_id,
            "output_index": self.reasoning_output_index,
            "summary_index": 0,
            "delta": text
        });
        if let Some(obfuscation) = obfuscation {
            event["obfuscation"] = serde_json::Value::String(obfuscation.to_owned());
        }
        events.push(SseEvent::new(
            Some("response.reasoning_summary_text.delta"),
            event.to_string(),
        ));
    }

    fn emit_text_delta(
        &mut self,
        events: &mut Vec<SseEvent>,
        text: &str,
        metadata: Option<(&[serde_json::Value], Option<&str>)>,
    ) {
        self.ensure_text_started(events);
        self.accumulated_text.push_str(text);
        let mut event = serde_json::json!({
            "type": "response.output_text.delta",
            "item_id": self.msg_id,
            "output_index": self.message_output_index.expect("started message"),
            "content_index": self.text_content_index.expect("started text"),
            "delta": text
        });
        if let Some((logprobs, obfuscation)) = metadata {
            event["logprobs"] = serde_json::Value::Array(logprobs.to_vec());
            if let Some(obfuscation) = obfuscation {
                event["obfuscation"] = serde_json::Value::String(obfuscation.to_owned());
            }
        }
        events.push(SseEvent::new(
            Some("response.output_text.delta"),
            event.to_string(),
        ));
    }

    fn terminal_content_part(
        &self,
        output_index: usize,
        content_index: usize,
        fallback: serde_json::Value,
    ) -> serde_json::Value {
        let Some(original) = self
            .completed_message_content
            .get(&output_index)
            .and_then(|content| content.get(content_index))
            .filter(|original| original.get("type") == fallback.get("type"))
        else {
            return fallback;
        };
        let mut preserved = original.clone();
        match fallback.get("type").and_then(serde_json::Value::as_str) {
            Some("output_text") => {
                if preserved.get("text") != fallback.get("text") {
                    preserved["annotations"] = serde_json::Value::Array(Vec::new());
                    preserved["logprobs"] = serde_json::Value::Array(Vec::new());
                }
                preserved["text"] = fallback["text"].clone();
            }
            Some("refusal") => preserved["refusal"] = fallback["refusal"].clone(),
            _ => return fallback,
        }
        preserved
    }

    fn flush_pending_annotations(&mut self, events: &mut Vec<SseEvent>, output_index: usize) {
        let mut remaining = Vec::new();
        for event in std::mem::take(&mut self.pending_annotations) {
            let event_output_index = event
                .get("output_index")
                .and_then(serde_json::Value::as_u64)
                .and_then(|value| usize::try_from(value).ok());
            if event_output_index != Some(output_index) {
                remaining.push(event);
                continue;
            }
            let content_index = event
                .get("content_index")
                .and_then(serde_json::Value::as_u64)
                .and_then(|value| usize::try_from(value).ok());
            let original_text = content_index.and_then(|content_index| {
                self.completed_message_content
                    .get(&output_index)
                    .and_then(|content| content.get(content_index))
                    .and_then(|part| part.get("text"))
                    .and_then(serde_json::Value::as_str)
            });
            let current_text = content_index.and_then(|content_index| {
                self.indexed_messages
                    .get(&output_index)
                    .and_then(|message| message.content.get(&content_index))
                    .map(String::as_str)
                    .or_else(|| {
                        (self.message_output_index == Some(output_index)
                            && self.text_content_index == Some(content_index))
                        .then_some(self.accumulated_text.as_str())
                    })
            });
            if original_text.is_some() && original_text == current_text {
                events.push(SseEvent::new(
                    Some("response.output_text.annotation.added"),
                    event.to_string(),
                ));
            }
        }
        self.pending_annotations = remaining;
    }

    fn ensure_indexed_reasoning(
        &mut self,
        events: &mut Vec<SseEvent>,
        output_index: usize,
        preferred_item_id: Option<&str>,
    ) {
        self.finish_unindexed_message(events);
        self.ensure_started(events);
        self.next_output_index = self.next_output_index.max(output_index + 1);
        if self.indexed_reasoning.contains_key(&output_index) {
            return;
        }
        let item_id = preferred_item_id
            .filter(|id| !id.is_empty())
            .map(str::to_owned)
            .unwrap_or_else(|| gateway_item_id("rs", &self.resp_id, output_index));
        events.push(SseEvent::new(
            Some("response.output_item.added"),
            serde_json::json!({
                "type": "response.output_item.added",
                "output_index": output_index,
                "item": {
                    "type": "reasoning",
                    "id": item_id,
                    "summary": [],
                    "content": []
                }
            })
            .to_string(),
        ));
        self.indexed_reasoning.insert(
            output_index,
            PendingIndexedReasoning {
                item_id,
                summary: BTreeMap::new(),
                active_summary_index: None,
                content: BTreeMap::new(),
                encrypted_content: None,
            },
        );
    }

    fn emit_indexed_reasoning_delta(
        &mut self,
        events: &mut Vec<SseEvent>,
        output_index: usize,
        content_index: usize,
        text: &str,
        obfuscation: Option<&str>,
    ) {
        self.ensure_indexed_reasoning(events, output_index, None);
        if text.is_empty() {
            return;
        }
        let reasoning = self
            .indexed_reasoning
            .get_mut(&output_index)
            .expect("indexed reasoning was inserted");
        reasoning
            .content
            .entry(content_index)
            .or_default()
            .push_str(text);
        let mut event = serde_json::json!({
            "type": "response.reasoning_text.delta",
            "item_id": reasoning.item_id,
            "output_index": output_index,
            "content_index": content_index,
            "delta": text
        });
        if let Some(obfuscation) = obfuscation {
            event["obfuscation"] = serde_json::Value::String(obfuscation.to_owned());
        }
        events.push(SseEvent::new(
            Some("response.reasoning_text.delta"),
            event.to_string(),
        ));
    }

    fn emit_indexed_reasoning_summary_delta(
        &mut self,
        events: &mut Vec<SseEvent>,
        output_index: usize,
        content_index: usize,
        text: &str,
        obfuscation: Option<&str>,
    ) {
        self.ensure_indexed_reasoning(events, output_index, None);
        let starts_new_part = !self
            .indexed_reasoning
            .get(&output_index)
            .expect("indexed reasoning was inserted")
            .summary
            .contains_key(&content_index);
        if starts_new_part {
            let reasoning = self
                .indexed_reasoning
                .get_mut(&output_index)
                .expect("indexed reasoning was inserted");
            Self::finish_active_indexed_reasoning_summary(events, output_index, reasoning);
        }
        let reasoning = self
            .indexed_reasoning
            .get_mut(&output_index)
            .expect("indexed reasoning was inserted");
        if starts_new_part {
            events.push(SseEvent::new(
                Some("response.reasoning_summary_part.added"),
                serde_json::json!({
                    "type": "response.reasoning_summary_part.added",
                    "item_id": reasoning.item_id,
                    "output_index": output_index,
                    "summary_index": content_index,
                    "part": {"type": "summary_text", "text": ""}
                })
                .to_string(),
            ));
        }
        reasoning
            .summary
            .entry(content_index)
            .or_default()
            .push_str(text);
        reasoning.active_summary_index = Some(content_index);
        let mut event = serde_json::json!({
            "type": "response.reasoning_summary_text.delta",
            "item_id": reasoning.item_id,
            "output_index": output_index,
            "summary_index": content_index,
            "delta": text
        });
        if let Some(obfuscation) = obfuscation {
            event["obfuscation"] = serde_json::Value::String(obfuscation.to_owned());
        }
        events.push(SseEvent::new(
            Some("response.reasoning_summary_text.delta"),
            event.to_string(),
        ));
    }

    fn finish_active_indexed_reasoning_summary(
        events: &mut Vec<SseEvent>,
        output_index: usize,
        reasoning: &mut PendingIndexedReasoning,
    ) {
        let Some(summary_index) = reasoning.active_summary_index.take() else {
            return;
        };
        let Some(text) = reasoning.summary.get(&summary_index) else {
            return;
        };
        events.push(SseEvent::new(
            Some("response.reasoning_summary_text.done"),
            serde_json::json!({
                "type": "response.reasoning_summary_text.done",
                "item_id": reasoning.item_id,
                "output_index": output_index,
                "summary_index": summary_index,
                "text": text
            })
            .to_string(),
        ));
        events.push(SseEvent::new(
            Some("response.reasoning_summary_part.done"),
            serde_json::json!({
                "type": "response.reasoning_summary_part.done",
                "item_id": reasoning.item_id,
                "output_index": output_index,
                "summary_index": summary_index,
                "part": {
                    "type": "summary_text",
                    "text": text
                }
            })
            .to_string(),
        ));
    }

    fn ensure_indexed_message(
        &mut self,
        events: &mut Vec<SseEvent>,
        output_index: usize,
        preferred_item_id: Option<&str>,
    ) {
        self.ensure_started(events);
        self.next_output_index = self.next_output_index.max(output_index + 1);
        if self.indexed_messages.contains_key(&output_index) {
            return;
        }
        let item_id = preferred_item_id
            .filter(|id| !id.is_empty())
            .map(str::to_owned)
            .unwrap_or_else(|| gateway_item_id("msg", &self.resp_id, output_index));
        events.push(SseEvent::new(
            Some("response.output_item.added"),
            serde_json::json!({
                "type": "response.output_item.added",
                "output_index": output_index,
                "item": {
                    "type": "message",
                    "id": item_id,
                    "status": "in_progress",
                    "role": "assistant",
                    "content": []
                }
            })
            .to_string(),
        ));
        self.indexed_messages.insert(
            output_index,
            PendingIndexedMessage {
                item_id,
                content: BTreeMap::new(),
                refusals: BTreeMap::new(),
                status: None,
            },
        );
    }

    fn ensure_indexed_content_part(
        &mut self,
        events: &mut Vec<SseEvent>,
        output_index: usize,
        content_index: usize,
        refusal: bool,
    ) {
        self.ensure_indexed_message(events, output_index, None);
        let message = self
            .indexed_messages
            .get(&output_index)
            .expect("indexed message was inserted");
        if message.content.contains_key(&content_index)
            || message.refusals.contains_key(&content_index)
        {
            return;
        }
        let part = if refusal {
            serde_json::json!({"type": "refusal", "refusal": ""})
        } else {
            serde_json::json!({
                "type": "output_text",
                "text": "",
                "annotations": []
            })
        };
        events.push(SseEvent::new(
            Some("response.content_part.added"),
            serde_json::json!({
                "type": "response.content_part.added",
                "item_id": message.item_id,
                "output_index": output_index,
                "content_index": content_index,
                "part": part
            })
            .to_string(),
        ));
        let message = self
            .indexed_messages
            .get_mut(&output_index)
            .expect("indexed message was inserted");
        if refusal {
            message.refusals.insert(content_index, String::new());
        } else {
            message.content.insert(content_index, String::new());
        }
    }

    fn emit_indexed_text_delta(
        &mut self,
        events: &mut Vec<SseEvent>,
        output_index: usize,
        content_index: usize,
        text: &str,
        metadata: Option<(&[serde_json::Value], Option<&str>)>,
    ) {
        self.ensure_indexed_content_part(events, output_index, content_index, false);
        let message = self
            .indexed_messages
            .get_mut(&output_index)
            .expect("indexed message was inserted");
        message
            .content
            .entry(content_index)
            .or_default()
            .push_str(text);
        let (logprobs, obfuscation) = metadata.unwrap_or((&[], None));
        let mut delta = serde_json::json!({
            "type": "response.output_text.delta",
            "item_id": message.item_id,
            "output_index": output_index,
            "content_index": content_index,
            "delta": text,
            "logprobs": logprobs
        });
        if let Some(obfuscation) = obfuscation {
            delta["obfuscation"] = serde_json::Value::String(obfuscation.to_owned());
        }
        events.push(SseEvent::new(
            Some("response.output_text.delta"),
            delta.to_string(),
        ));
    }

    fn emit_indexed_refusal_delta(
        &mut self,
        events: &mut Vec<SseEvent>,
        output_index: usize,
        content_index: usize,
        text: &str,
    ) {
        self.ensure_indexed_content_part(events, output_index, content_index, true);
        let message = self
            .indexed_messages
            .get_mut(&output_index)
            .expect("indexed message was inserted");
        message
            .refusals
            .entry(content_index)
            .or_default()
            .push_str(text);
        events.push(SseEvent::new(
            Some("response.refusal.delta"),
            serde_json::json!({
                "type": "response.refusal.delta",
                "item_id": message.item_id,
                "output_index": output_index,
                "content_index": content_index,
                "delta": text
            })
            .to_string(),
        ));
    }

    fn emit_function_call_done(
        &mut self,
        events: &mut Vec<SseEvent>,
        ir_index: usize,
        completed: Option<&stravia_runtime_contract::protocol::ir::ToolCall>,
        status: Option<AiItemStatus>,
    ) {
        let Some(pos) = self.tool_index_map.get(&ir_index).copied() else {
            return;
        };
        let Some(call) = self.tool_calls.get_mut(pos) else {
            return;
        };
        if let Some(completed) = completed {
            if !completed.id.is_empty() {
                completed.id.as_str().clone_into(&mut call.call_id);
            }
            if !completed.name.is_empty() {
                call.name.clone_from(&completed.name);
            }
            call.arguments.clone_from(&completed.arguments);
        }
        if status.is_some() {
            call.status = status;
        }
        if call.done_emitted {
            return;
        }
        call.done_emitted = true;
        let call = &self.tool_calls[pos];
        if call.is_custom {
            events.push(SseEvent::new(
                Some("response.custom_tool_call_input.done"),
                serde_json::json!({
                    "type": "response.custom_tool_call_input.done",
                    "item_id": call.item_id,
                    "output_index": call.output_index,
                    "input": call.arguments
                })
                .to_string(),
            ));
        } else {
            events.push(SseEvent::new(
                Some("response.function_call_arguments.done"),
                serde_json::json!({
                    "type": "response.function_call_arguments.done",
                    "item_id": call.item_id,
                    "output_index": call.output_index,
                    "arguments": call.arguments
                })
                .to_string(),
            ));
        }
        let item = call.to_wire_item("completed");
        events.push(SseEvent::new(
            Some("response.output_item.done"),
            serde_json::json!({
                "type": "response.output_item.done",
                "output_index": call.output_index,
                "item": item
            })
            .to_string(),
        ));
    }

    fn seal_platform_activity_item(
        &mut self,
        events: &mut Vec<SseEvent>,
        activity: PendingPlatformActivity,
    ) {
        let mut summary = Vec::new();
        if !activity.summary_text.is_empty() {
            events.push(SseEvent::new(
                Some("response.reasoning_summary_text.done"),
                serde_json::json!({
                    "type": "response.reasoning_summary_text.done",
                    "item_id": activity.item_id,
                    "output_index": activity.output_index,
                    "summary_index": 0,
                    "text": activity.summary_text
                })
                .to_string(),
            ));
            let part = serde_json::json!({
                "type": "summary_text",
                "text": activity.summary_text
            });
            events.push(SseEvent::new(
                Some("response.reasoning_summary_part.done"),
                serde_json::json!({
                    "type": "response.reasoning_summary_part.done",
                    "item_id": activity.item_id,
                    "output_index": activity.output_index,
                    "summary_index": 0,
                    "part": part
                })
                .to_string(),
            ));
            summary.push(part);
        }
        let mut item = serde_json::json!({
            "type": "reasoning",
            "id": activity.item_id,
            "summary": summary
        });
        if let Some(marker) = activity.history_marker {
            item["encrypted_content"] = serde_json::Value::String(marker);
        }
        if !activity.hidden {
            item["stravia_activity"] = serde_json::json!({
                "activity_id": activity.activity_id,
                "tool_name": activity.tool_name,
                "title": activity.title,
                "kind": activity.kind,
                "status": activity.status,
                "steps": activity.steps,
                "result": activity.result,
                "elapsed_ms": activity.elapsed_ms,
            });
        }
        events.push(SseEvent::new(
            Some("response.output_item.done"),
            serde_json::json!({
                "type": "response.output_item.done",
                "output_index": activity.output_index,
                "item": item
            })
            .to_string(),
        ));
        self.sealed_reasoning_items
            .insert(activity.output_index, item);
    }

    fn seal_indexed_reasoning_item(
        &mut self,
        events: &mut Vec<SseEvent>,
        output_index: usize,
        mut reasoning: PendingIndexedReasoning,
    ) {
        Self::finish_active_indexed_reasoning_summary(events, output_index, &mut reasoning);
        let summary = reasoning
            .summary
            .into_values()
            .map(|text| serde_json::json!({"type": "summary_text", "text": text}))
            .collect::<Vec<_>>();
        let mut content = Vec::with_capacity(reasoning.content.len());
        for (content_index, text) in reasoning.content {
            events.push(SseEvent::new(
                Some("response.reasoning_text.done"),
                serde_json::json!({
                    "type": "response.reasoning_text.done",
                    "item_id": reasoning.item_id,
                    "output_index": output_index,
                    "content_index": content_index,
                    "text": text
                })
                .to_string(),
            ));
            content.push(serde_json::json!({
                "type": "reasoning_text",
                "text": text
            }));
        }
        let mut item = serde_json::json!({
            "type": "reasoning",
            "id": reasoning.item_id,
            "summary": summary,
            "content": content
        });
        if let Some(encrypted_content) = reasoning.encrypted_content {
            item["encrypted_content"] = serde_json::Value::String(encrypted_content);
        }
        events.push(SseEvent::new(
            Some("response.output_item.done"),
            serde_json::json!({
                "type": "response.output_item.done",
                "output_index": output_index,
                "item": item
            })
            .to_string(),
        ));
        self.sealed_reasoning_items.insert(output_index, item);
    }

    fn emit_terminal(
        &mut self,
        status: &str,
        incomplete_details: serde_json::Value,
        error: serde_json::Value,
    ) -> Vec<SseEvent> {
        let mut events = Vec::new();
        let failed = status == "failed";
        let default_item_status = if failed { "incomplete" } else { "completed" };

        self.seal_reasoning_item(&mut events);

        let pending_activities: Vec<_> = std::mem::take(&mut self.pending_activities)
            .into_values()
            .collect();
        for activity in pending_activities {
            self.seal_platform_activity_item(&mut events, activity);
        }

        for (output_index, reasoning) in std::mem::take(&mut self.indexed_reasoning) {
            self.seal_indexed_reasoning_item(&mut events, output_index, reasoning);
        }

        for call in &self.tool_calls {
            if call.done_emitted {
                continue;
            }
            if call.is_custom {
                let input_done = serde_json::json!({
                    "type": "response.custom_tool_call_input.done",
                    "item_id": call.item_id,
                    "output_index": call.output_index,
                    "input": call.arguments
                });
                events.push(SseEvent::new(
                    Some("response.custom_tool_call_input.done"),
                    input_done.to_string(),
                ));
            } else {
                let arguments_done = serde_json::json!({
                    "type": "response.function_call_arguments.done",
                    "item_id": call.item_id,
                    "output_index": call.output_index,
                    "arguments": call.arguments
                });
                events.push(SseEvent::new(
                    Some("response.function_call_arguments.done"),
                    arguments_done.to_string(),
                ));
            }
        }
        for call in &self.tool_calls {
            if call.done_emitted {
                continue;
            }
            let tool_done = serde_json::json!({
                "type": "response.output_item.done",
                "output_index": call.output_index,
                "item": call.to_wire_item(default_item_status)
            });
            events.push(SseEvent::new(
                Some("response.output_item.done"),
                tool_done.to_string(),
            ));
        }
        for (output_index, item) in &self.indexed_function_outputs {
            events.push(SseEvent::new(
                Some("response.output_item.done"),
                serde_json::json!({
                    "type": "response.output_item.done",
                    "output_index": output_index,
                    "item": item
                })
                .to_string(),
            ));
        }
        for unknown in &self.standalone_items {
            if unknown.done {
                continue;
            }
            let unknown_done = serde_json::json!({
                "type": "response.output_item.done",
                "output_index": unknown.output_index,
                "item": unknown.item.clone()
            });
            events.push(SseEvent::new(
                Some("response.output_item.done"),
                unknown_done.to_string(),
            ));
        }

        let mut indexed_output = Vec::new();
        let mut next_message = self
            .indexed_messages
            .first_key_value()
            .map(|(index, _)| *index);
        while let Some(output_index) = next_message {
            self.finish_message(
                &mut events,
                output_index,
                if failed { default_item_status } else { status },
            );
            next_message = self
                .indexed_messages
                .range((
                    std::ops::Bound::Excluded(output_index),
                    std::ops::Bound::Unbounded,
                ))
                .next()
                .map(|(index, _)| *index);
        }
        for (output_index, item) in &self.completed_messages {
            indexed_output.push((*output_index, item.clone()));
        }

        let mut indexed_message_content = Vec::new();
        if let Some(output_index) = self.message_output_index {
            if let Some(content_index) = self.text_content_index {
                let text_done = serde_json::json!({
                    "type": "response.output_text.done",
                    "item_id": self.msg_id,
                    "output_index": output_index,
                    "content_index": content_index,
                    "text": self.accumulated_text
                });
                events.push(SseEvent::new(
                    Some("response.output_text.done"),
                    text_done.to_string(),
                ));
                let part = self.terminal_content_part(
                    output_index,
                    content_index,
                    serde_json::json!({
                        "type": "output_text",
                        "text": self.accumulated_text,
                        "annotations": [],
                        "logprobs": []
                    }),
                );
                events.push(SseEvent::new(
                    Some("response.content_part.done"),
                    serde_json::json!({
                        "type": "response.content_part.done",
                        "item_id": self.msg_id,
                        "output_index": output_index,
                        "content_index": content_index,
                        "part": part.clone()
                    })
                    .to_string(),
                ));
                indexed_message_content.push((content_index, part));
            }
            if let Some(content_index) = self.refusal_content_index {
                let refusal_done = serde_json::json!({
                    "type": "response.refusal.done",
                    "item_id": self.msg_id,
                    "output_index": output_index,
                    "content_index": content_index,
                    "refusal": self.accumulated_refusal
                });
                events.push(SseEvent::new(
                    Some("response.refusal.done"),
                    refusal_done.to_string(),
                ));
                let part = self.terminal_content_part(
                    output_index,
                    content_index,
                    serde_json::json!({
                        "type": "refusal",
                        "refusal": self.accumulated_refusal
                    }),
                );
                events.push(SseEvent::new(
                    Some("response.content_part.done"),
                    serde_json::json!({
                        "type": "response.content_part.done",
                        "item_id": self.msg_id,
                        "output_index": output_index,
                        "content_index": content_index,
                        "part": part.clone()
                    })
                    .to_string(),
                ));
                indexed_message_content.push((content_index, part));
            }
            indexed_message_content.sort_by_key(|(content_index, _)| *content_index);
            let content = indexed_message_content
                .iter()
                .map(|(_, part)| part.clone())
                .collect::<Vec<_>>();
            events.push(SseEvent::new(
                Some("response.output_item.done"),
                serde_json::json!({
                    "type": "response.output_item.done",
                    "output_index": output_index,
                    "item": {
                        "type": "message",
                        "id": self.msg_id,
                        "status": default_item_status,
                        "role": "assistant",
                        "content": content
                    }
                })
                .to_string(),
            ));
        }
        if let Some(output_index) = self.message_output_index {
            indexed_output.push((
                output_index,
                serde_json::json!({
                    "type": "message",
                    "id": self.msg_id,
                    "status": default_item_status,
                    "role": "assistant",
                    "content": indexed_message_content
                        .iter()
                        .map(|(_, part)| part.clone())
                        .collect::<Vec<_>>()
                }),
            ));
        }
        for (output_index, item) in &self.sealed_reasoning_items {
            indexed_output.push((*output_index, item.clone()));
        }
        for call in &self.tool_calls {
            indexed_output.push((call.output_index, call.to_wire_item(default_item_status)));
        }
        for (output_index, item) in &self.indexed_function_outputs {
            indexed_output.push((*output_index, item.clone()));
        }
        for unknown in &self.standalone_items {
            indexed_output.push((unknown.output_index, unknown.item.clone()));
        }
        indexed_output.sort_by_key(|(output_index, _)| *output_index);

        let output = indexed_output
            .into_iter()
            .map(|(index, mut item)| {
                if let Some(fields) = self.completed_item_fields.get(&index)
                    && let Some(object) = item.as_object_mut()
                {
                    for (field, value) in fields {
                        object.entry(field.clone()).or_insert_with(|| value.clone());
                    }
                }
                item
            })
            .collect::<Vec<_>>();

        let usage = format_usage(&self.usage);
        let mut response = response_resource_snapshot(
            &self.resp_id,
            &self.model,
            status,
            output,
            incomplete_details,
            error,
            usage,
        );
        self.apply_response_profile(&mut response);
        let event_type = format!("response.{status}");
        events.push(SseEvent::new(
            Some(&event_type),
            serde_json::json!({
                "type": event_type,
                "response": response,
            })
            .to_string(),
        ));

        events
    }
}

impl ResponsesStreamFormatter {
    pub fn format_deltas(&mut self, deltas: &[AiStreamDelta]) -> Vec<SseEvent> {
        let mut events = Vec::new();

        for delta in deltas {
            match delta {
                AiStreamDelta::MessageStart { id, model } => {
                    if !id.is_empty() {
                        self.resp_id = id.clone();
                    }
                    self.message_output_index = None;
                    self.model = model.clone();
                    self.ensure_started(&mut events);
                }
                AiStreamDelta::ResponseMetadata { metadata } => {
                    if let Some(metadata) = metadata.as_object() {
                        // 私有字段存在性和上游存储事实不属于公开资源。
                        self.response_profile.extend(
                            metadata
                                .iter()
                                .filter(|(key, _)| {
                                    !matches!(
                                        key.as_str(),
                                        CHAT_REASONING_FIELD_META
                                            | OPEN_RESPONSES_PROVIDER_STORE_META
                                    )
                                })
                                .map(|(key, value)| (key.clone(), value.clone())),
                        );
                    }
                }
                AiStreamDelta::ThinkingDelta(text) => {
                    self.emit_reasoning_delta(&mut events, text, None);
                }
                AiStreamDelta::ThinkingDeltaWithMetadata {
                    text,
                    obfuscation,
                    output_index: Some(output_index),
                    content_index: Some(content_index),
                } => self.emit_indexed_reasoning_delta(
                    &mut events,
                    self.output_index_base + *output_index,
                    *content_index,
                    text,
                    obfuscation.as_deref(),
                ),
                AiStreamDelta::ThinkingDeltaWithMetadata {
                    text, obfuscation, ..
                } => {
                    self.emit_reasoning_delta(&mut events, text, obfuscation.as_deref());
                }
                AiStreamDelta::ReasoningSummaryDelta {
                    text,
                    obfuscation,
                    output_index: Some(output_index),
                    content_index: Some(content_index),
                } => self.emit_indexed_reasoning_summary_delta(
                    &mut events,
                    self.output_index_base + *output_index,
                    *content_index,
                    text,
                    obfuscation.as_deref(),
                ),
                AiStreamDelta::ReasoningSummaryDelta {
                    text, obfuscation, ..
                } => {
                    self.emit_reasoning_summary_delta(&mut events, text, obfuscation.as_deref());
                }
                // Native Responses ciphertext arrives on typed Reasoning ItemDone;
                // a generic Thinking signature belongs to another wire format.
                AiStreamDelta::ThinkingSignature(_) => {}
                AiStreamDelta::PlatformToolActivityStart {
                    activity_id,
                    tool_name,
                    title,
                    kind,
                    history_marker,
                    ..
                } => {
                    self.finish_unindexed_message(&mut events);
                    self.ensure_started(&mut events);
                    self.seal_reasoning_item(&mut events);
                    let output_index = self.next_output_index;
                    self.next_output_index += 1;
                    let item_id =
                        super::formatter::gateway_item_id("rs", &self.resp_id, output_index);
                    events.push(SseEvent::new(
                        Some("response.output_item.added"),
                        serde_json::json!({
                            "type": "response.output_item.added",
                            "output_index": output_index,
                            "item": {
                                "type": "reasoning",
                                "id": item_id,
                                "summary": [],
                                "content": [],
                                "stravia_activity": {
                                    "activity_id": activity_id,
                                    "tool_name": tool_name,
                                    "title": title,
                                    "kind": kind,
                                    "status": stravia_runtime_contract::protocol::ir::PlatformToolActivityStatus::Running,
                                    "steps": [],
                                    "result": serde_json::Value::Null,
                                    "elapsed_ms": serde_json::Value::Null,
                                }
                            }
                        })
                        .to_string(),
                    ));
                    events.push(SseEvent::new(
                        Some("response.reasoning_summary_part.added"),
                        serde_json::json!({
                            "type": "response.reasoning_summary_part.added",
                            "item_id": item_id,
                            "output_index": output_index,
                            "summary_index": 0,
                            "part": {"type": "summary_text", "text": ""}
                        })
                        .to_string(),
                    ));
                    let start_line =
                        stravia_runtime_contract::protocol::ir::format_activity_start_line(
                            tool_name, title,
                        );
                    events.push(SseEvent::new(
                        Some("response.reasoning_summary_text.delta"),
                        serde_json::json!({
                            "type": "response.reasoning_summary_text.delta",
                            "item_id": item_id,
                            "output_index": output_index,
                            "summary_index": 0,
                            "delta": start_line
                        })
                        .to_string(),
                    ));
                    self.pending_activities.insert(
                        activity_id.clone(),
                        PendingPlatformActivity {
                            activity_id: activity_id.clone(),
                            output_index,
                            item_id,
                            tool_name: tool_name.clone(),
                            title: title.clone(),
                            kind: *kind,
                            status: stravia_runtime_contract::protocol::ir::PlatformToolActivityStatus::Running,
                            steps: Vec::new(),
                            result: None,
                            elapsed_ms: None,
                            summary_text: start_line,
                            history_marker: history_marker.clone(),
                            hidden: false,
                        },
                    );
                }
                AiStreamDelta::PlatformToolActivityProgress {
                    activity_id,
                    phase,
                    message,
                    ..
                } => {
                    if let Some(activity) = self.pending_activities.get_mut(activity_id) {
                        activity.steps.push(
                            stravia_runtime_contract::protocol::ir::PlatformToolActivityStep {
                                phase: phase.clone(),
                                message: message.clone(),
                            },
                        );
                        let line = format!(
                            "\n{}",
                            stravia_runtime_contract::protocol::ir::format_activity_progress_line(
                                &activity.tool_name,
                                phase,
                                message.as_deref(),
                            )
                        );
                        activity.summary_text.push_str(&line);
                        events.push(SseEvent::new(
                            Some("response.reasoning_summary_text.delta"),
                            serde_json::json!({
                                "type": "response.reasoning_summary_text.delta",
                                "item_id": activity.item_id,
                                "output_index": activity.output_index,
                                "summary_index": 0,
                                "delta": line
                            })
                            .to_string(),
                        ));
                    }
                }
                AiStreamDelta::PlatformToolActivityDone {
                    activity_id,
                    tool_name,
                    title,
                    kind,
                    status,
                    result,
                    elapsed_ms,
                    history_marker,
                    hidden,
                    ..
                } => {
                    if let Some(mut activity) = self.pending_activities.remove(activity_id) {
                        if let Some(name) = tool_name {
                            activity.tool_name = name.clone();
                        }
                        if let Some(title) = title {
                            activity.title = title.clone();
                        }
                        if let Some(kind) = kind {
                            activity.kind = *kind;
                        }
                        activity.status = *status;
                        activity.result = result.clone();
                        activity.elapsed_ms = Some(*elapsed_ms);
                        activity.hidden = *hidden;
                        if let Some(marker) = history_marker {
                            activity.history_marker = Some(marker.clone());
                        }
                        if !*hidden
                            && *status
                                != stravia_runtime_contract::protocol::ir::PlatformToolActivityStatus::Running
                        {
                            let done_line = format!(
                                "\n{}",
                                stravia_runtime_contract::protocol::ir::format_activity_done_line(
                                    &activity.tool_name,
                                    &activity.title,
                                    *status,
                                    result.as_ref(),
                                    Some(*elapsed_ms),
                                )
                            );
                            activity.summary_text.push_str(&done_line);
                            events.push(SseEvent::new(
                                Some("response.reasoning_summary_text.delta"),
                                serde_json::json!({
                                    "type": "response.reasoning_summary_text.delta",
                                    "item_id": activity.item_id,
                                    "output_index": activity.output_index,
                                    "summary_index": 0,
                                    "delta": done_line
                                })
                                .to_string(),
                            ));
                        }
                        self.seal_platform_activity_item(&mut events, activity);
                    } else if !*hidden || history_marker.is_some() {
                        self.finish_unindexed_message(&mut events);
                        self.ensure_started(&mut events);
                        self.seal_reasoning_item(&mut events);
                        let output_index = self.next_output_index;
                        self.next_output_index += 1;
                        let item_id =
                            super::formatter::gateway_item_id("rs", &self.resp_id, output_index);
                        events.push(SseEvent::new(
                            Some("response.output_item.added"),
                            serde_json::json!({
                                "type": "response.output_item.added",
                                "output_index": output_index,
                                "item": {
                                    "type": "reasoning",
                                    "id": item_id,
                                    "summary": [],
                                    "content": []
                                }
                            })
                            .to_string(),
                        ));
                        let mut summary_text = String::new();
                        if !*hidden {
                            let eff_tool = tool_name.as_deref().unwrap_or("Tool");
                            let eff_title = title.as_deref().unwrap_or("");
                            summary_text =
                                stravia_runtime_contract::protocol::ir::format_activity_done_line(
                                    eff_tool,
                                    eff_title,
                                    *status,
                                    result.as_ref(),
                                    Some(*elapsed_ms),
                                );
                            events.push(SseEvent::new(
                                Some("response.reasoning_summary_part.added"),
                                serde_json::json!({
                                    "type": "response.reasoning_summary_part.added",
                                    "item_id": item_id,
                                    "output_index": output_index,
                                    "summary_index": 0,
                                    "part": {"type": "summary_text", "text": ""}
                                })
                                .to_string(),
                            ));
                            events.push(SseEvent::new(
                                Some("response.reasoning_summary_text.delta"),
                                serde_json::json!({
                                    "type": "response.reasoning_summary_text.delta",
                                    "item_id": item_id,
                                    "output_index": output_index,
                                    "summary_index": 0,
                                    "delta": summary_text
                                })
                                .to_string(),
                            ));
                        }
                        self.seal_platform_activity_item(
                            &mut events,
                            PendingPlatformActivity {
                                activity_id: activity_id.clone(),
                                output_index,
                                item_id,
                                tool_name: tool_name.clone().unwrap_or_default(),
                                title: title.clone().unwrap_or_default(),
                                kind: kind.unwrap_or_default(),
                                status: *status,
                                steps: Vec::new(),
                                result: result.clone(),
                                elapsed_ms: Some(*elapsed_ms),
                                summary_text,
                                history_marker: history_marker.clone(),
                                hidden: *hidden,
                            },
                        );
                    }
                }
                AiStreamDelta::TextDelta(text) => {
                    self.emit_text_delta(&mut events, text, None);
                }
                AiStreamDelta::TextDeltaWithMetadata {
                    text,
                    logprobs,
                    obfuscation,
                    output_index: Some(output_index),
                    content_index: Some(content_index),
                } => self.emit_indexed_text_delta(
                    &mut events,
                    self.output_index_base + *output_index,
                    *content_index,
                    text,
                    Some((logprobs, obfuscation.as_deref())),
                ),
                AiStreamDelta::TextDeltaWithMetadata {
                    text,
                    logprobs,
                    obfuscation,
                    ..
                } => {
                    self.emit_text_delta(
                        &mut events,
                        text,
                        Some((logprobs, obfuscation.as_deref())),
                    );
                }

                AiStreamDelta::RefusalDelta(text) => {
                    self.ensure_refusal_started(&mut events);
                    self.accumulated_refusal.push_str(text);
                    let ev = serde_json::json!({
                        "type": "response.refusal.delta",
                        "item_id": self.msg_id,
                        "output_index": self.message_output_index.expect("started message"),
                        "content_index": self.refusal_content_index.expect("started refusal"),
                        "delta": text
                    });
                    events.push(SseEvent::new(
                        Some("response.refusal.delta"),
                        ev.to_string(),
                    ));
                }
                AiStreamDelta::RefusalDeltaWithIndex {
                    text,
                    output_index,
                    content_index,
                } => self.emit_indexed_refusal_delta(
                    &mut events,
                    self.output_index_base + *output_index,
                    *content_index,
                    text,
                ),
                AiStreamDelta::ToolCallNamespace { index, namespace } => {
                    if let Some(pos) = self.tool_index_map.get(index).copied()
                        && let Some(call) = self.tool_calls.get_mut(pos)
                    {
                        call.namespace = Some(namespace.clone());
                    } else {
                        self.pending_tool_namespaces
                            .insert(*index, namespace.clone());
                    }
                }
                AiStreamDelta::ToolCallStart {
                    index,
                    id,
                    name,
                    format,
                } => {
                    self.finish_unindexed_message(&mut events);
                    self.ensure_started(&mut events);
                    self.seal_reasoning_item(&mut events);
                    let namespace = self.pending_tool_namespaces.remove(index);
                    let is_custom = format.is_plain_text();
                    if let Some(pos) = self.tool_index_map.get(index).copied()
                        && let Some(call) = self.tool_calls.get_mut(pos)
                    {
                        if call.name.is_empty() && !name.is_empty() {
                            call.name = name.clone();
                        }
                        if call.namespace.is_none() && namespace.is_some() {
                            call.namespace = namespace;
                        }
                        if is_custom {
                            call.is_custom = true;
                        }
                        continue;
                    }
                    let output_index = self.next_output_index;
                    self.next_output_index += 1;
                    let item_id = gateway_item_id(
                        if is_custom { "ctc" } else { "fc" },
                        &self.resp_id,
                        output_index,
                    );
                    let call_id = if id.is_empty() {
                        stravia_runtime_contract::identifier::new_id()
                    } else {
                        id.clone()
                    };

                    self.tool_index_map.insert(*index, self.tool_calls.len());
                    self.tool_calls.push(PendingFunctionCall {
                        output_index,
                        item_id: item_id.clone(),
                        call_id: call_id.clone(),
                        name: name.clone(),
                        namespace: namespace.clone(),
                        arguments: String::new(),
                        is_custom,
                        status: None,
                        done_emitted: false,
                    });

                    let mut added_item = if is_custom {
                        serde_json::json!({
                            "type": "custom_tool_call",
                            "id": item_id,
                            "call_id": call_id,
                            "name": name,
                            "input": "",
                            "status": "in_progress"
                        })
                    } else {
                        serde_json::json!({
                            "type": "function_call",
                            "id": item_id,
                            "call_id": call_id,
                            "name": name,
                            "arguments": "",
                            "status": "in_progress"
                        })
                    };
                    if let Some(namespace) = namespace {
                        added_item["namespace"] = serde_json::Value::String(namespace);
                    }
                    let added = serde_json::json!({
                        "type": "response.output_item.added",
                        "output_index": output_index,
                        "item": added_item
                    });
                    events.push(SseEvent::new(
                        Some("response.output_item.added"),
                        added.to_string(),
                    ));
                }
                AiStreamDelta::ToolCallDelta { index, arguments } => {
                    if let Some(pos) = self.tool_index_map.get(index).copied()
                        && let Some(call) = self.tool_calls.get_mut(pos)
                    {
                        call.arguments.push_str(arguments);
                        let event_type = if call.is_custom {
                            "response.custom_tool_call_input.delta"
                        } else {
                            "response.function_call_arguments.delta"
                        };
                        let ev = serde_json::json!({
                            "type": event_type,
                            "item_id": call.item_id,
                            "output_index": call.output_index,
                            "delta": arguments
                        });
                        events.push(SseEvent::new(Some(event_type), ev.to_string()));
                    }
                }
                AiStreamDelta::ToolCallComplete { index, tool_call } => {
                    self.emit_function_call_done(&mut events, *index, Some(tool_call), None);
                }
                AiStreamDelta::Unknown { raw } => {
                    let Ok(mut item) = serde_json::from_str::<serde_json::Value>(raw) else {
                        continue;
                    };
                    if let Some(object) = item.as_object_mut() {
                        object.remove("stravia_artifact_id");
                        object.remove("stravia_partial_images");
                    }
                    if let Some(mut event) = item
                        .as_object_mut()
                        .and_then(|object| object.remove("__open_responses_event"))
                    {
                        // Only this recognized metadata event uses the raw rolling channel.
                        // Resumable state must arrive through registered typed ItemDone.
                        if event.get("type").and_then(serde_json::Value::as_str)
                            != Some("response.output_text.annotation.added")
                        {
                            continue;
                        }
                        if event.get("type").and_then(serde_json::Value::as_str)
                            == Some("response.output_text.annotation.added")
                        {
                            let output_index = event
                                .get("output_index")
                                .and_then(serde_json::Value::as_u64)
                                .and_then(|value| usize::try_from(value).ok());
                            let content_index = event
                                .get("content_index")
                                .and_then(serde_json::Value::as_u64)
                                .and_then(|value| usize::try_from(value).ok());
                            if let (Some(output_index), Some(content_index)) =
                                (output_index, content_index)
                            {
                                let output_index = self.output_index_base + output_index;
                                self.ensure_indexed_content_part(
                                    &mut events,
                                    output_index,
                                    content_index,
                                    false,
                                );
                                event["item_id"] = serde_json::Value::String(
                                    self.indexed_messages[&output_index].item_id.clone(),
                                );
                                event["output_index"] = serde_json::Value::from(output_index);
                                event["content_index"] = serde_json::Value::from(content_index);
                            } else {
                                self.ensure_text_started(&mut events);
                                event["item_id"] = serde_json::Value::String(self.msg_id.clone());
                                event["output_index"] = serde_json::Value::from(
                                    self.message_output_index.expect("started message"),
                                );
                                event["content_index"] = serde_json::Value::from(
                                    self.text_content_index.expect("started text"),
                                );
                            }
                        } else {
                            self.ensure_started(&mut events);
                        }
                        let event_type = event
                            .get("type")
                            .and_then(serde_json::Value::as_str)
                            .unwrap_or("error")
                            .to_owned();
                        if event_type == "response.output_text.annotation.added" {
                            self.pending_annotations.push(event);
                        } else {
                            events.push(SseEvent::new(Some(&event_type), event.to_string()));
                        }
                        continue;
                    }
                    if let Some("stravia:agent_result") =
                        item.get("type").and_then(|value| value.as_str())
                    {
                        self.finish_unindexed_message(&mut events);
                        self.ensure_started(&mut events);
                        self.seal_reasoning_item(&mut events);
                        let output_index = self.next_output_index;
                        self.next_output_index += 1;
                        if let Some(object) = item.as_object_mut() {
                            object.insert(
                                "id".into(),
                                serde_json::Value::String(gateway_item_id(
                                    "item",
                                    &self.resp_id,
                                    output_index,
                                )),
                            );
                        }
                        self.standalone_items.push(PendingOutputItem {
                            output_index,
                            item: item.clone(),
                            done: true,
                        });
                        let mut pending = item;
                        pending["status"] = serde_json::Value::String("in_progress".into());
                        events.push(SseEvent::new(
                            Some("response.output_item.added"),
                            serde_json::json!({
                                "type": "response.output_item.added",
                                "output_index": output_index,
                                "item": pending
                            })
                            .to_string(),
                        ));
                        events.push(SseEvent::new(
                            Some("response.output_item.done"),
                            serde_json::json!({
                                "type": "response.output_item.done",
                                "output_index": output_index,
                                "item": self.standalone_items.last().expect("item inserted").item
                            })
                            .to_string(),
                        ));
                    }
                }
                AiStreamDelta::ItemDone {
                    index: source_index,
                    item,
                } => {
                    // 函数调用的分片按上游局部索引关联；其公开索引在 ToolCallStart 时分配。
                    let index = &(self.output_index_base + *source_index);
                    if let Some(parts) = super::formatter::split_assistant_output(item) {
                        self.finish_unindexed_message(&mut events);
                        self.ensure_started(&mut events);
                        self.seal_reasoning_item(&mut events);
                        self.next_output_index = self.next_output_index.max(*index);
                        let outputs = super::formatter::ResponsesResponseFormatter
                            .format_output_items(&parts, &self.resp_id);
                        for mut output in outputs {
                            let output_index = self.next_output_index;
                            self.next_output_index += 1;
                            let prefix =
                                match output.get("type").and_then(serde_json::Value::as_str) {
                                    Some("message") => "msg",
                                    Some("reasoning") => "rs",
                                    Some("function_call") => "fc",
                                    Some("custom_tool_call") => "ctc",
                                    _ => unreachable!(
                                        "assistant projection has native output carriers"
                                    ),
                                };
                            output["id"] =
                                gateway_item_id(prefix, &self.resp_id, output_index).into();
                            let mut added = output.clone();
                            added["status"] = "in_progress".into();
                            events.push(SseEvent::new(
                                Some("response.output_item.added"),
                                serde_json::json!({"type": "response.output_item.added",
                                    "output_index": output_index, "item": added})
                                .to_string(),
                            ));
                            events.push(SseEvent::new(
                                Some("response.output_item.done"),
                                serde_json::json!({"type": "response.output_item.done",
                                    "output_index": output_index, "item": output})
                                .to_string(),
                            ));
                            self.standalone_items.push(PendingOutputItem {
                                output_index,
                                item: output,
                                done: true,
                            });
                        }
                        continue;
                    }
                    // An unindexed native Thinking block has finished. Its public
                    // preview and marker share the current reasoning carrier, but
                    // the next independent block must open a new item.
                    if item.thinking_ref().is_some() {
                        self.seal_reasoning_item(&mut events);
                    }
                    if let Some(fields) = item
                        .meta
                        .as_ref()
                        .and_then(|meta| meta.get("__open_responses_item_fields"))
                        .and_then(serde_json::Value::as_object)
                    {
                        let target_output_index = if item.function_call_ref().is_some() {
                            self.tool_index_map
                                .get(source_index)
                                .copied()
                                .and_then(|pos| self.tool_calls.get_mut(pos))
                                .map(|call| {
                                    if call.namespace.is_none()
                                        && let Some(ns) =
                                            crate::codec::namespace_tools::map_namespace(fields)
                                    {
                                        call.namespace = Some(ns.to_owned());
                                    }
                                    call.output_index
                                })
                                .unwrap_or(*index)
                        } else {
                            *index
                        };
                        self.completed_item_fields
                            .insert(target_output_index, fields.clone());
                    }
                    if let Some(native) = super::formatter::native_output(item) {
                        self.finish_unindexed_message(&mut events);
                        self.ensure_started(&mut events);
                        self.seal_reasoning_item(&mut events);
                        self.next_output_index = self.next_output_index.max(*index + 1);
                        for event in ["response.output_item.added", "response.output_item.done"] {
                            events.push(SseEvent::new(
                                Some(event),
                                serde_json::json!({
                                    "type": event,
                                    "output_index": index,
                                    "item": native,
                                })
                                .to_string(),
                            ));
                        }
                        self.standalone_items.push(PendingOutputItem {
                            output_index: *index,
                            item: native,
                            done: true,
                        });
                        continue;
                    }
                    if let Some(content) = item
                        .meta
                        .as_ref()
                        .and_then(|meta| meta.get("__open_responses_content"))
                        .and_then(serde_json::Value::as_array)
                    {
                        self.completed_message_content
                            .insert(*index, content.clone());
                    }
                    self.flush_pending_annotations(&mut events, *index);
                    if let Some(call) = item.function_call_ref() {
                        self.emit_function_call_done(
                            &mut events,
                            *source_index,
                            Some(call),
                            item.status(),
                        );
                    }
                    if let Some((call_id, content)) = item.function_call_output_ref() {
                        let Some(output) = super::formatter::function_output_value(content) else {
                            continue;
                        };
                        self.finish_unindexed_message(&mut events);
                        self.ensure_started(&mut events);
                        self.seal_reasoning_item(&mut events);
                        self.next_output_index = self.next_output_index.max(*index + 1);
                        let is_custom = item.is_custom_tool_output();
                        let (wire_type, prefix) = if is_custom {
                            ("custom_tool_call_output", "ctco")
                        } else {
                            ("function_call_output", "fco")
                        };
                        let item_id = gateway_item_id(prefix, &self.resp_id, *index);
                        events.push(SseEvent::new(
                            Some("response.output_item.added"),
                            serde_json::json!({
                                "type": "response.output_item.added",
                                "output_index": index,
                                "item": {
                                    "type": wire_type,
                                    "id": item_id.clone(),
                                    "call_id": call_id,
                                    "output": output.clone(),
                                    "status": "in_progress"
                                }
                            })
                            .to_string(),
                        ));
                        self.indexed_function_outputs.insert(
                            *index,
                            serde_json::json!({
                                "type": wire_type,
                                "id": item_id,
                                "call_id": call_id,
                                "output": output,
                                "status": item
                                    .status()
                                    .map(AiItemStatus::as_str)
                                    .unwrap_or("completed")
                            }),
                        );
                        events.push(SseEvent::new(
                            Some("response.output_item.done"),
                            serde_json::json!({
                                "type": "response.output_item.done", "output_index": index,
                                "item": self.indexed_function_outputs[index]
                            })
                            .to_string(),
                        ));
                    }
                    let is_message = item.role
                        == stravia_runtime_contract::protocol::ir::Role::Assistant
                        && item.tool_calls.is_none()
                        && match &item.content {
                            stravia_runtime_contract::protocol::ir::MessageContent::Text(_) => true,
                            stravia_runtime_contract::protocol::ir::MessageContent::Blocks(blocks) => blocks.iter().all(|block| matches!(block,
                                stravia_runtime_contract::protocol::ir::ContentBlock::Text { .. }
                                | stravia_runtime_contract::protocol::ir::ContentBlock::Refusal { .. })),
                        };
                    if is_message {
                        let mut message_index = *index;
                        if !self.indexed_messages.contains_key(index)
                            && let Some(output_index) = self.close_message(item.status())
                        {
                            message_index = output_index;
                            if output_index != *index {
                                if let Some(content) = self.completed_message_content.remove(index)
                                {
                                    self.completed_message_content.insert(output_index, content);
                                }
                                if let Some(fields) = self.completed_item_fields.remove(index) {
                                    self.completed_item_fields.insert(output_index, fields);
                                }
                            }
                        } else {
                            self.ensure_indexed_message(&mut events, *index, None);
                            self.indexed_messages
                                .get_mut(index)
                                .expect("indexed message was inserted")
                                .status = item.status();
                        }
                        self.finish_message(&mut events, message_index, "completed");
                    }
                    if let Some((_, _, encrypted_content)) = item.reasoning_ref() {
                        if let Some(mut reasoning) = self.indexed_reasoning.remove(index) {
                            reasoning.encrypted_content = encrypted_content.map(str::to_owned);
                            // Typed ItemDone proves native ciphertext complete.
                            self.seal_indexed_reasoning_item(&mut events, *index, reasoning);
                        } else if self.reasoning_item_id.is_some() {
                            // Providers without output indices (Anthropic, Gemini) stream Thinking
                            // through the unindexed item; its typed completion finishes that item
                            // instead of opening a second one at the same position. Check this
                            // before `sealed_reasoning_items` so a later hidden round whose local
                            // `index` collides with an already-sealed earlier item seals the open
                            // item rather than overwriting the earlier turn's ciphertext.
                            self.reasoning_encrypted_content = encrypted_content.map(str::to_owned);
                            self.seal_reasoning_item(&mut events);
                        } else if let Some(sealed) = self.sealed_reasoning_items.get_mut(index) {
                            match (
                                sealed
                                    .get("encrypted_content")
                                    .and_then(serde_json::Value::as_str),
                                encrypted_content,
                            ) {
                                (None, Some(ciphertext)) => {
                                    sealed["encrypted_content"] =
                                        serde_json::Value::String(ciphertext.to_owned());
                                }
                                (Some(existing), Some(ciphertext)) if existing != ciphertext => {
                                    let output_index = self.next_output_index;
                                    self.next_output_index += 1;
                                    self.ensure_indexed_reasoning(&mut events, output_index, None);
                                    let mut reasoning = self
                                        .indexed_reasoning
                                        .remove(&output_index)
                                        .expect("indexed reasoning was inserted");
                                    reasoning.encrypted_content = Some(ciphertext.to_owned());
                                    self.seal_indexed_reasoning_item(
                                        &mut events,
                                        output_index,
                                        reasoning,
                                    );
                                }
                                _ => {}
                            }
                        } else {
                            self.ensure_indexed_reasoning(&mut events, *index, None);
                            let mut reasoning = self
                                .indexed_reasoning
                                .remove(index)
                                .expect("indexed reasoning was inserted");
                            reasoning.encrypted_content = encrypted_content.map(str::to_owned);
                            // Typed ItemDone proves native ciphertext complete.
                            self.seal_indexed_reasoning_item(&mut events, *index, reasoning);
                        }
                    }
                }
                AiStreamDelta::Usage(u) => {
                    crate::accumulator::merge_usage_snapshot(&mut self.usage, u);
                }
                AiStreamDelta::StreamError { error } => {
                    if self.completed {
                        break;
                    }
                    self.completed = true;
                    let public_error =
                        if stravia_runtime_contract::redaction::platform_redaction_stream_error(
                            error,
                        )
                        .is_some()
                        {
                            public_stream_error(error)
                        } else {
                            error
                                .raw
                                .as_ref()
                                .filter(|_| self.compaction_requested)
                                .and_then(|raw| {
                                    raw.pointer("/response/error").or_else(|| raw.get("error"))
                                })
                                .filter(|candidate| {
                                    !stravia_runtime_contract::redaction::is_canonical_redaction_error_object(
                                        candidate,
                                    )
                                })
                                .cloned()
                                .map(|mut candidate| {
                                    stravia_runtime_contract::redaction::strip_platform_redaction_marker_value(
                                        &mut candidate,
                                    );
                                    candidate
                                })
                                .unwrap_or_else(|| public_stream_error(error))
                        };
                    // 已开始的响应只用失败终态交付，客户端才能消费完整内容与用量快照。
                    if !self.started {
                        events.push(SseEvent::new(
                            Some("error"),
                            serde_json::json!({
                                "type": "error",
                                "error": public_error.clone(),
                            })
                            .to_string(),
                        ));
                    }
                    events.extend(self.emit_terminal(
                        "failed",
                        serde_json::Value::Null,
                        public_error,
                    ));
                    break;
                }
                AiStreamDelta::ResponseTerminal {
                    status,
                    incomplete_details,
                } if !self.completed => {
                    self.completed = true;
                    events.extend(
                        self.emit_terminal(
                            status,
                            incomplete_details
                                .clone()
                                .unwrap_or(serde_json::Value::Null),
                            serde_json::Value::Null,
                        ),
                    );
                }
                AiStreamDelta::Done { stop_reason } if !self.completed => {
                    self.completed = true;
                    let incomplete = matches!(
                        stop_reason.as_str(),
                        "length" | "max_tokens" | "content_filter"
                    );
                    let status = if incomplete {
                        "incomplete"
                    } else {
                        "completed"
                    };
                    let details = incomplete.then(|| {
                        serde_json::json!({
                            "reason": if stop_reason == "content_filter" {
                                "content_filter"
                            } else {
                                "max_output_tokens"
                            }
                        })
                    });
                    events.extend(self.emit_terminal(
                        status,
                        details.unwrap_or(serde_json::Value::Null),
                        serde_json::Value::Null,
                    ));
                }
                AiStreamDelta::Done { .. } => {}
                _ => {}
            }
        }
        let mut events = self.order_completions(events);
        self.finalize_events(&mut events);

        events
    }

    pub(crate) fn format_done(&mut self) -> Vec<SseEvent> {
        let mut events = Vec::new();
        if !self.completed {
            self.completed = true;
            events.extend(self.emit_terminal(
                "completed",
                serde_json::Value::Null,
                serde_json::Value::Null,
            ));
        }
        let mut events = self.order_completions(events);
        self.finalize_events(&mut events);
        events.push(SseEvent::new(None, "[DONE]"));
        events
    }
}
#[cfg(test)]
mod tests;
