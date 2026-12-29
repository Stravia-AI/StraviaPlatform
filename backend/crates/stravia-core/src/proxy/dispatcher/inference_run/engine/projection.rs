//! Client Projection for one Inference Run.
//!
//! Canonical Text stays credential-free; upload placeholders are replaced only
//! in client delivery copies. OpenAI-compatible clients keep Thinking on the
//! reasoning carrier until the first non-empty Text, then use
//! quoted `content` previews bound to authoritative Thinking History Markers.
//! Lossless native Thinking needs no preview or Marker. Cross-protocol carriers
//! that may acquire protected payloads retain projection from their first delta;
//! deciding from their eventual payload would delay already-streaming output.

use std::collections::{BTreeMap, HashMap, HashSet, VecDeque};
use std::sync::Arc;

use crate::history_marker::{
    HISTORY_MARKER_PREFIX, HistoryMarker, HistoryMarkerError, HistoryMarkerStore,
    PROJECTION_DELIMITER_PREFIX, ThinkingMarkerInput, render_badge_thinking_end,
    render_badge_thinking_span, render_badge_thinking_start, render_history_marker,
    render_history_marker_badge, render_history_marker_token, render_md_thinking_end,
    render_md_thinking_start,
};
use stravia_protocol_codec::transform::ThinkingCarrierFacts;
use stravia_runtime_contract::Principal;
use stravia_runtime_contract::protocol::ids::{
    ANTHROPIC_MESSAGES_2023_06_01, GOOGLE_GEMINI_GENERATE_CONTENT_V1BETA,
    OPEN_RESPONSES_2026_04_24, OPENAI_COMPATIBLE_CHAT_COMPLETIONS_V1,
};
use stravia_runtime_contract::protocol::ir::{
    AiItem, AiResponse, AiStreamDelta, ContentBlock, LEGACY_HISTORY_MARKER_PREFIX, MessageContent,
    Role, STRAVIA_HISTORY_REF_BADGE_PREFIX, STRAVIA_TAG_BADGE_END, STRAVIA_TAG_MD_END,
    STRAVIA_TEXT_MD_PREFIX, STRAVIA_THINKING_BADGE_PREFIX, STRAVIA_THINKING_MD_PREFIX,
    ToolArgumentsFormat, encode_signature_marker,
};

const UPLOAD_PLACEHOLDER: &str = "<stravia-upload-key>";
const UPLOAD_PLACEHOLDER_JSON_ESCAPED_VARIANTS: [&str; 4] = [
    "\\u003cstravia-upload-key\\u003e",
    "\\u003Cstravia-upload-key\\u003E",
    "\\u003cstravia-upload-key\\u003E",
    "\\u003Cstravia-upload-key\\u003e",
];
const UPLOAD_PLACEHOLDER_JSON_NEEDLES: [&str; 5] = [
    UPLOAD_PLACEHOLDER,
    UPLOAD_PLACEHOLDER_JSON_ESCAPED_VARIANTS[0],
    UPLOAD_PLACEHOLDER_JSON_ESCAPED_VARIANTS[1],
    UPLOAD_PLACEHOLDER_JSON_ESCAPED_VARIANTS[2],
    UPLOAD_PLACEHOLDER_JSON_ESCAPED_VARIANTS[3],
];

fn json_value_contains_upload_placeholder(value: &serde_json::Value, needle: &str) -> bool {
    match value {
        serde_json::Value::String(text) => text.contains(needle),
        serde_json::Value::Array(items) => items
            .iter()
            .any(|item| json_value_contains_upload_placeholder(item, needle)),
        serde_json::Value::Object(entries) => entries
            .values()
            .any(|entry| json_value_contains_upload_placeholder(entry, needle)),
        _ => false,
    }
}

fn replace_upload_placeholder_in_json_value(
    value: &mut serde_json::Value,
    replacement: &str,
) -> bool {
    match value {
        serde_json::Value::String(text) => {
            if text.contains(UPLOAD_PLACEHOLDER) {
                *text = text.replace(UPLOAD_PLACEHOLDER, replacement);
                true
            } else {
                false
            }
        }
        serde_json::Value::Array(items) => {
            let mut changed = false;
            for item in items {
                changed |= replace_upload_placeholder_in_json_value(item, replacement);
            }
            changed
        }
        serde_json::Value::Object(entries) => {
            let mut changed = false;
            for entry in entries.values_mut() {
                changed |= replace_upload_placeholder_in_json_value(entry, replacement);
            }
            changed
        }
        _ => false,
    }
}

fn contains_upload_placeholder_candidate(text: &str, needle: &str) -> bool {
    text.contains(needle)
        || (needle == UPLOAD_PLACEHOLDER
            && UPLOAD_PLACEHOLDER_JSON_ESCAPED_VARIANTS
                .iter()
                .any(|variant| text.contains(variant)))
        || (needle == "<" && text.contains('\\'))
}

#[derive(Clone, Copy, PartialEq, Eq, Hash)]
enum UploadCarrier {
    Text(Option<usize>, Option<usize>),
    Tool(usize),
}

struct PendingUploadPrefix {
    text: String,
    slots: Vec<u64>,
}

/// Only delivery copies enter this state. Pending text is bounded by one
/// placeholder prefix per carrier; queued events retain their original order.
#[derive(Default)]
struct UploadProjection {
    gateway: Option<crate::Gateway>,
    #[cfg(test)]
    authorization_reads: usize,
    checked: bool,
    enabled: bool,
    grant: Option<crate::agent::upload_grant::UploadGrant>,
    pending: HashMap<UploadCarrier, PendingUploadPrefix>,
    tool_formats: HashMap<usize, ToolArgumentsFormat>,
    queue: VecDeque<(u64, AiStreamDelta)>,
    next_slot: u64,
}

impl UploadProjection {
    async fn refresh(&mut self, principal: &Principal) -> Result<(), HistoryMarkerError> {
        if let Some(gateway) = &self.gateway {
            #[cfg(test)]
            {
                self.authorization_reads += 1;
            }
            self.enabled = crate::agent::upload_grant::upload_prompt_base(gateway, principal)
                .await
                .map_err(|error| HistoryMarkerError::Storage(error.to_string()))?
                .is_some();
            self.checked = true;
        }
        Ok(())
    }

    fn issue_grant_key(&mut self, principal: &Principal) -> Result<&str, HistoryMarkerError> {
        let gateway = self
            .gateway
            .as_ref()
            .expect("enabled upload projection gateway");
        if !self
            .grant
            .as_ref()
            .is_some_and(|grant| gateway.upload_grants.is_valid(grant))
        {
            self.grant = Some(
                gateway
                    .upload_grants
                    .issue(principal)
                    .map_err(|error| HistoryMarkerError::Storage(error.to_string()))?,
            );
        }
        Ok(&self.grant.as_ref().expect("issued upload grant").key)
    }

    fn replace(
        &mut self,
        text: &mut String,
        principal: &Principal,
    ) -> Result<(), HistoryMarkerError> {
        if !self.enabled || !text.contains(UPLOAD_PLACEHOLDER) {
            return Ok(());
        }
        let key = self.issue_grant_key(principal)?.to_owned();
        *text = text.replace(UPLOAD_PLACEHOLDER, &key);
        Ok(())
    }

    fn replace_tool_arguments(
        &mut self,
        arguments: &mut String,
        format: ToolArgumentsFormat,
        principal: &Principal,
    ) -> Result<(), HistoryMarkerError> {
        if !self.enabled {
            return Ok(());
        }
        if format.is_plain_text() {
            return self.replace(arguments, principal);
        }
        let has_literal = arguments.contains(UPLOAD_PLACEHOLDER);
        let has_escaped = UPLOAD_PLACEHOLDER_JSON_ESCAPED_VARIANTS
            .iter()
            .any(|variant| arguments.contains(variant));
        if !has_literal && !has_escaped {
            return Ok(());
        }
        let key = self.issue_grant_key(principal)?.to_owned();
        if let Ok(mut parsed) = serde_json::from_str::<serde_json::Value>(arguments) {
            if replace_upload_placeholder_in_json_value(&mut parsed, &key)
                && let Ok(serialized) = serde_json::to_string(&parsed)
            {
                *arguments = serialized;
            }
            return Ok(());
        }
        // Streaming or truncated JSON fragment: escape the replacement as JSON
        // string content so quotes/backslashes/control chars cannot break JSON.
        let escaped_key = serde_json::to_string(&key)
            .map(|encoded| encoded[1..encoded.len() - 1].to_owned())
            .unwrap_or(key);
        if has_literal {
            *arguments = arguments.replace(UPLOAD_PLACEHOLDER, &escaped_key);
        }
        if has_escaped {
            for variant in UPLOAD_PLACEHOLDER_JSON_ESCAPED_VARIANTS {
                if arguments.contains(variant) {
                    *arguments = arguments.replace(variant, &escaped_key);
                }
            }
        }
        Ok(())
    }

    fn replace_item(
        &mut self,
        item: &mut AiItem,
        principal: &Principal,
    ) -> Result<(), HistoryMarkerError> {
        if item.role != Role::Assistant {
            return Ok(());
        }
        match &mut item.content {
            MessageContent::Text(text) => {
                self.replace(std::sync::Arc::make_mut(text), principal)?
            }
            MessageContent::Blocks(blocks) => {
                for block in blocks {
                    match block {
                        ContentBlock::Text { text, .. } => {
                            self.replace(std::sync::Arc::make_mut(text), principal)?;
                        }
                        ContentBlock::ToolUse { input, .. }
                            if self.enabled
                                && json_value_contains_upload_placeholder(
                                    input,
                                    UPLOAD_PLACEHOLDER,
                                ) =>
                        {
                            let key = self.issue_grant_key(principal)?.to_owned();
                            replace_upload_placeholder_in_json_value(input, &key);
                        }
                        _ => {}
                    }
                }
            }
        }
        if let Some(calls) = &mut item.tool_calls {
            for call in calls {
                self.replace_tool_arguments(&mut call.arguments, call.format, principal)?;
            }
        }
        Ok(())
    }

    fn item_candidate(item: &AiItem, needle: &str) -> bool {
        item.role == Role::Assistant
            && (match &item.content {
                MessageContent::Text(text) => text.contains(needle),
                MessageContent::Blocks(blocks) => blocks.iter().any(|block| match block {
                    ContentBlock::Text { text, .. } => text.contains(needle),
                    ContentBlock::ToolUse { input, .. } => {
                        json_value_contains_upload_placeholder(input, needle)
                    }
                    _ => false,
                }),
            } || item.tool_calls.as_ref().is_some_and(|calls| {
                calls.iter().any(|call| {
                    if call.format.is_plain_text() {
                        call.arguments.contains(needle)
                    } else {
                        contains_upload_placeholder_candidate(&call.arguments, needle)
                    }
                })
            }))
    }

    // The session owns one immutable principal. Cache the eligibility probe for
    // ordinary text, but reauthorize actual grants (including split markers)
    // so revocation still applies to an already open stream.
    // 禁用时不缓存占位符前缀；流中重新启用后不回溯已发的拆块，宁可原样交付也不补发授权。
    fn needs_refresh(&self, delta: &mut AiStreamDelta) -> bool {
        if self.gateway.is_none() {
            return false;
        }
        let needle = if self.checked {
            UPLOAD_PLACEHOLDER
        } else {
            "<"
        };
        if let Some(prefix) = Self::carrier(delta).and_then(|carrier| self.pending.get(&carrier)) {
            let text = Self::text(delta);
            if UPLOAD_PLACEHOLDER_JSON_NEEDLES.iter().any(|marker| {
                marker
                    .strip_prefix(&prefix.text)
                    .is_some_and(|rest| text.starts_with(rest))
            }) {
                return true;
            }
        }
        match delta {
            AiStreamDelta::TextDelta(text) | AiStreamDelta::TextDeltaWithMetadata { text, .. } => {
                text.contains(needle)
            }
            AiStreamDelta::ToolCallDelta {
                arguments: text, ..
            } => contains_upload_placeholder_candidate(text, needle),
            AiStreamDelta::ToolCallComplete { tool_call, .. } => {
                if tool_call.format.is_plain_text() {
                    tool_call.arguments.contains(needle)
                } else {
                    contains_upload_placeholder_candidate(&tool_call.arguments, needle)
                }
            }
            AiStreamDelta::ItemDone { item, .. } => Self::item_candidate(item, needle),
            _ => false,
        }
    }

    fn carrier(delta: &AiStreamDelta) -> Option<UploadCarrier> {
        match delta {
            AiStreamDelta::TextDelta(_) => Some(UploadCarrier::Text(None, None)),
            AiStreamDelta::TextDeltaWithMetadata {
                output_index,
                content_index,
                ..
            } => Some(UploadCarrier::Text(*output_index, *content_index)),
            AiStreamDelta::ToolCallDelta { index, .. } => Some(UploadCarrier::Tool(*index)),
            _ => None,
        }
    }

    fn text(delta: &mut AiStreamDelta) -> &mut String {
        match delta {
            AiStreamDelta::TextDelta(text)
            | AiStreamDelta::TextDeltaWithMetadata { text, .. }
            | AiStreamDelta::ToolCallDelta {
                arguments: text, ..
            } => text,
            _ => unreachable!("upload text carrier"),
        }
    }

    fn drain_ready(
        &mut self,
        principal: &Principal,
    ) -> Result<Vec<AiStreamDelta>, HistoryMarkerError> {
        let first_blocked = self
            .pending
            .values()
            .flat_map(|prefix| prefix.slots.iter())
            .min()
            .copied();
        let mut ready = Vec::new();
        while self
            .queue
            .front()
            .is_some_and(|(slot, _)| first_blocked.is_none_or(|blocked| *slot < blocked))
        {
            let mut delta = self.queue.pop_front().expect("queued upload delta").1;
            match &mut delta {
                AiStreamDelta::TextDelta(text)
                | AiStreamDelta::TextDeltaWithMetadata { text, .. } => {
                    self.replace(text, principal)?
                }
                AiStreamDelta::ToolCallDelta { index, arguments } => {
                    let format = self.tool_formats.get(index).copied().unwrap_or_default();
                    self.replace_tool_arguments(arguments, format, principal)?;
                }
                AiStreamDelta::ToolCallComplete { index, tool_call } => {
                    let format = if tool_call.format.is_plain_text() {
                        ToolArgumentsFormat::PlainText
                    } else {
                        self.tool_formats.get(index).copied().unwrap_or_default()
                    };
                    self.replace_tool_arguments(&mut tool_call.arguments, format, principal)?;
                }
                AiStreamDelta::ItemDone { item, .. } => self.replace_item(item, principal)?,
                _ => {}
            }
            ready.push(delta);
        }
        Ok(ready)
    }

    fn flush(&mut self, principal: &Principal) -> Result<Vec<AiStreamDelta>, HistoryMarkerError> {
        self.pending.clear();
        self.drain_ready(principal)
    }

    fn push(
        &mut self,
        mut delta: AiStreamDelta,
        principal: &Principal,
    ) -> Result<Vec<AiStreamDelta>, HistoryMarkerError> {
        if let AiStreamDelta::ToolCallStart { index, format, .. } = &delta {
            self.tool_formats.insert(*index, *format);
        } else if matches!(
            &delta,
            AiStreamDelta::Done { .. } | AiStreamDelta::ResponseTerminal { .. }
        ) && self.queue.is_empty()
        {
            self.tool_formats.clear();
        }
        if !self.enabled && self.pending.is_empty() && self.queue.is_empty() {
            return Ok(vec![delta]);
        }
        if let Some(carrier) = Self::carrier(&delta) {
            let text = Self::text(&mut delta);
            if text.is_empty() {
                self.queue.push_back((self.next_slot, delta));
                self.next_slot += 1;
                return self.drain_ready(principal);
            }
            let needles: &[&str] = match carrier {
                UploadCarrier::Tool(index)
                    if !self
                        .tool_formats
                        .get(&index)
                        .is_some_and(|format| format.is_plain_text()) =>
                {
                    &UPLOAD_PLACEHOLDER_JSON_NEEDLES
                }
                _ => &[UPLOAD_PLACEHOLDER],
            };
            if let Some(mut prefix) = self.pending.remove(&carrier) {
                if let Some((matched_needle, missing_len)) = needles.iter().find_map(|needle| {
                    needle
                        .strip_prefix(&prefix.text)
                        .filter(|missing| text.starts_with(missing))
                        .map(|missing| (*needle, missing.len()))
                }) {
                    let replacement = matched_needle.to_owned();
                    for (slot, queued) in &mut self.queue {
                        if prefix.slots.contains(slot) {
                            *Self::text(queued) = if *slot == prefix.slots[0] {
                                replacement.clone()
                            } else {
                                String::new()
                            };
                        }
                    }
                    text.drain(..missing_len);
                } else if needles.iter().any(|needle| {
                    needle
                        .strip_prefix(&prefix.text)
                        .is_some_and(|missing| missing.starts_with(text.as_str()))
                }) {
                    prefix.text.push_str(text);
                    prefix.slots.push(self.next_slot);
                    self.pending.insert(carrier, prefix);
                    self.queue.push_back((self.next_slot, delta));
                    self.next_slot += 1;
                    return self.drain_ready(principal);
                }
                // A mismatch releases the original fragments verbatim.
            }
            let keep = if self.enabled {
                needles
                    .iter()
                    .filter_map(|needle| {
                        (1..needle.len())
                            .rev()
                            .find(|&len| text.ends_with(&needle[..len]))
                    })
                    .max()
                    .unwrap_or(0)
            } else {
                0
            };
            let suffix = text.split_off(text.len() - keep);
            if keep > 0 {
                let mut pending_delta = delta.clone();
                *Self::text(&mut pending_delta) = suffix.clone();
                if let AiStreamDelta::TextDeltaWithMetadata {
                    logprobs,
                    obfuscation,
                    ..
                } = &mut pending_delta
                {
                    logprobs.clear();
                    *obfuscation = None;
                }
                self.queue.push_back((self.next_slot, delta));
                self.next_slot += 1;
                self.pending.insert(
                    carrier,
                    PendingUploadPrefix {
                        text: suffix,
                        slots: vec![self.next_slot],
                    },
                );
                self.queue.push_back((self.next_slot, pending_delta));
            } else {
                self.queue.push_back((self.next_slot, delta));
            }
            self.next_slot += 1;
        } else {
            match &mut delta {
                AiStreamDelta::ToolCallComplete { index, .. } => {
                    self.pending.remove(&UploadCarrier::Tool(*index));
                }
                AiStreamDelta::ItemDone { index, .. } => {
                    self.pending.retain(|carrier, _| {
                        !matches!(carrier, UploadCarrier::Tool(i) if i == index)
                            && !matches!(carrier, UploadCarrier::Text(Some(i), _) if i == index)
                    });
                }
                AiStreamDelta::ThinkingDelta(_)
                | AiStreamDelta::ThinkingDeltaWithMetadata { .. }
                | AiStreamDelta::ReasoningSummaryDelta { .. }
                | AiStreamDelta::ToolCallStart { .. } => {
                    self.pending.remove(&UploadCarrier::Text(None, None));
                }
                AiStreamDelta::Done { .. } | AiStreamDelta::ResponseTerminal { .. } => {
                    self.pending.clear()
                }
                _ => {}
            }
            self.queue.push_back((self.next_slot, delta));
            self.next_slot += 1;
        }
        self.drain_ready(principal)
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum PreviewCarrier {
    Unindexed,
    Indexed {
        output_index: Option<usize>,
        content_index: Option<usize>,
        summary: bool,
    },
}

impl PreviewCarrier {
    fn text_delta(self, text: String) -> AiStreamDelta {
        match self {
            Self::Unindexed => AiStreamDelta::TextDelta(text),
            Self::Indexed {
                output_index,
                content_index,
                ..
            } => AiStreamDelta::TextDeltaWithMetadata {
                text,
                logprobs: Vec::new(),
                obfuscation: None,
                output_index,
                content_index,
            },
        }
    }
}

struct QuotedThinkingPreviewEncoder {
    reference: String,
    pending_private_prefix: String,
    pending_cr: bool,
    started: bool,
}

impl QuotedThinkingPreviewEncoder {
    fn new(reference: String) -> Self {
        Self {
            reference,
            pending_private_prefix: String::new(),
            pending_cr: false,
            started: false,
        }
    }

    fn push(&mut self, text: &str) -> String {
        self.pending_private_prefix.push_str(text);
        let keep = private_prefix_lookbehind(&self.pending_private_prefix);
        let split_at = self.pending_private_prefix.len() - keep;
        let safe = self.pending_private_prefix[..split_at].to_owned();
        self.pending_private_prefix.drain(..split_at);

        let escaped = escape_private_syntax(&safe);
        let mut quoted = self.quote_lines(&escaped, false);
        if !self.started {
            self.started = true;
            quoted = format!(
                "{}\n\n> {quoted}",
                render_md_thinking_start(&self.reference, 0)
            );
        }
        quoted
    }

    fn finish(mut self) -> String {
        let pending = std::mem::take(&mut self.pending_private_prefix);
        let escaped = escape_private_syntax(&pending);
        let mut quoted = self.quote_lines(&escaped, true);
        if !self.started {
            quoted = format!(
                "{}\n\n> {quoted}",
                render_md_thinking_start(&self.reference, 0)
            );
        }
        quoted.push_str("\n\n");
        quoted.push_str(render_md_thinking_end());
        quoted
    }

    fn quote_lines(&mut self, text: &str, finishing: bool) -> String {
        let mut quoted = String::with_capacity(text.len() + 8);
        let mut chars = text.chars().peekable();
        if self.pending_cr {
            self.pending_cr = false;
            if chars.peek() == Some(&'\n') {
                chars.next();
                quoted.push_str("\r\n> ");
            } else {
                quoted.push_str("\r> ");
            }
        }
        while let Some(ch) = chars.next() {
            match ch {
                '\r' if chars.peek() == Some(&'\n') => {
                    chars.next();
                    quoted.push_str("\r\n> ");
                }
                '\r' if chars.peek().is_none() && !finishing => self.pending_cr = true,
                '\r' => quoted.push_str("\r> "),
                '\n' => quoted.push_str("\n> "),
                _ => quoted.push(ch),
            }
        }
        if finishing && self.pending_cr {
            self.pending_cr = false;
            quoted.push_str("\r> ");
        }
        quoted
    }
}

struct LiveThinkingPreview {
    marker: HistoryMarker,
    encoder: QuotedThinkingPreviewEncoder,
    carrier: PreviewCarrier,
    canonical_text: String,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum ProtectedPreviewCarrier {
    Unindexed,
    Thinking {
        output_index: Option<usize>,
        content_index: Option<usize>,
    },
    Summary {
        output_index: Option<usize>,
        content_index: Option<usize>,
    },
}

impl ProtectedPreviewCarrier {
    fn delta(self, text: String, obfuscation: Option<String>) -> AiStreamDelta {
        match self {
            Self::Unindexed => AiStreamDelta::ThinkingDelta(text),
            Self::Thinking {
                output_index,
                content_index,
            } => AiStreamDelta::ThinkingDeltaWithMetadata {
                text,
                obfuscation,
                output_index,
                content_index,
            },
            Self::Summary {
                output_index,
                content_index,
            } => AiStreamDelta::ReasoningSummaryDelta {
                text,
                obfuscation,
                output_index,
                content_index,
            },
        }
    }
}

struct LiveProtectedPreview {
    marker: HistoryMarker,
    post_text: bool,
    carrier: Option<ProtectedPreviewCarrier>,
    ordinal: usize,
    canonical_text: String,
    pending_private_prefix: String,
}

impl LiveProtectedPreview {
    fn escape_chunk(&mut self, text: &str) -> String {
        let mut combined = std::mem::take(&mut self.pending_private_prefix);
        combined.push_str(text);
        let lookbehind = private_prefix_lookbehind(&combined);
        let emit_end = combined.len() - lookbehind;
        self.pending_private_prefix.push_str(&combined[emit_end..]);
        escape_private_syntax(&combined[..emit_end])
    }

    fn flush_escaped(&mut self) -> String {
        let tail = std::mem::take(&mut self.pending_private_prefix);
        if tail.is_empty() {
            String::new()
        } else {
            escape_private_syntax(&tail)
        }
    }
}

#[derive(Clone)]
struct ProjectedThinkingMarker {
    marker: HistoryMarker,
    post_text: bool,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum UnindexedItemKind {
    Text,
    Thinking,
    Tool,
}

#[derive(Clone)]
struct ProjectedMarkerReference {
    reference: String,
    platform: bool,
}

/// A projected delivery unit. A batch holding Marker references must reach
/// `ClientProjectionSession::report_delivery` once its bytes are Sent;
/// discarding it skips the publish, so the type is `#[must_use]`.
#[must_use]
pub(super) struct ProjectedDeltaBatch {
    deltas: Vec<AiStreamDelta>,
    references: Vec<ProjectedMarkerReference>,
}

impl ProjectedDeltaBatch {
    fn visible(deltas: Vec<AiStreamDelta>) -> Self {
        Self {
            deltas,
            references: Vec::new(),
        }
    }

    pub(super) fn deltas(&self) -> &[AiStreamDelta] {
        &self.deltas
    }

    pub(super) fn is_empty(&self) -> bool {
        self.deltas.is_empty()
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum ProjectionDelivery {
    Sent,
    Cancelled,
}

struct ClosedThinking {
    finish_deltas: Vec<AiStreamDelta>,
    preview_deltas: Vec<AiStreamDelta>,
    marker_deltas: Vec<AiStreamDelta>,
    markers: Vec<HistoryMarker>,
    had_live_projection: bool,
}

/// Stateful Client Projection for exactly one Inference Run.
///
/// The session owns run-wide Post-Text state and Thinking Marker persistence.
/// Model Leg boundaries only reset the staged cursor; they never reset the
/// run-wide state.
pub(super) struct ClientProjectionSession {
    state: ProjectionState,
    marker_store: Arc<dyn HistoryMarkerStore>,
    principal: Principal,
    leg_started_post_text: bool,
    leg_started_native_thinking: bool,
    thinking_source: Option<stravia_runtime_contract::thinking_provenance::ThinkingSource>,
    early_thinking: BTreeMap<usize, VecDeque<ProjectedThinkingMarker>>,
    live_platform_carriers: HashMap<String, bool>,
    pending_prefix: Vec<AiStreamDelta>,
    pending_tool_deltas: HashMap<usize, Vec<AiStreamDelta>>,
    pending_tool_names: HashMap<usize, String>,
    exposed_tool_names: HashSet<String>,
    platform_tool_indices: HashSet<usize>,
    namespaced_tool_indices: HashSet<usize>,
    projected_thinking_items: HashSet<usize>,
    known_protected_thinking_indices: HashSet<usize>,
    streamed_protected_thinking_indices: HashSet<usize>,
    pending_protected_deltas: HashMap<usize, Vec<AiStreamDelta>>,
    prebuffered_protected_counts: HashMap<usize, usize>,
    deferred_after_thinking: VecDeque<AiStreamDelta>,
    pending_unindexed_thinking: Option<(usize, Vec<AiStreamDelta>)>,
    pending_unindexed_signature: Option<String>,
    carrier_facts: ThinkingCarrierFacts,
    next_unindexed_output_index: usize,
    model_leg_ordinal: usize,
    current_unindexed_item_kind: Option<UnindexedItemKind>,
    client_output_started: bool,
    client_output_committed: bool,
    response_started: bool,
    upload: UploadProjection,
    staged_upload_items: HashSet<usize>,
    staged_item_count: usize,
    retained_upload_items: Vec<bool>,
    hidden_upload_items: Vec<bool>,
    platform_tool_display: stravia_runtime_contract::hook::PlatformToolDisplay,
}

impl ClientProjectionSession {
    pub(super) fn new(
        marker_store: Arc<dyn HistoryMarkerStore>,
        principal: Principal,
        ingress: stravia_runtime_contract::protocol::ids::ProtocolId,
    ) -> Self {
        Self {
            state: ProjectionState::for_ingress(ingress),
            marker_store,
            principal,
            leg_started_post_text: false,
            leg_started_native_thinking: false,
            thinking_source: None,
            early_thinking: BTreeMap::new(),
            live_platform_carriers: HashMap::new(),
            pending_prefix: Vec::new(),
            pending_tool_deltas: HashMap::new(),
            pending_tool_names: HashMap::new(),
            exposed_tool_names: HashSet::new(),
            platform_tool_indices: HashSet::new(),
            namespaced_tool_indices: HashSet::new(),
            projected_thinking_items: HashSet::new(),
            known_protected_thinking_indices: HashSet::new(),
            streamed_protected_thinking_indices: HashSet::new(),
            pending_protected_deltas: HashMap::new(),
            prebuffered_protected_counts: HashMap::new(),
            deferred_after_thinking: VecDeque::new(),
            pending_unindexed_thinking: None,
            pending_unindexed_signature: None,
            carrier_facts: ThinkingCarrierFacts {
                indexed: false,
                may_be_protected: false,
                stream_unprotected_summaries: false,
            },
            next_unindexed_output_index: 0,
            model_leg_ordinal: 0,
            current_unindexed_item_kind: None,
            client_output_started: false,
            client_output_committed: false,
            response_started: false,
            upload: UploadProjection::default(),
            staged_upload_items: HashSet::new(),
            staged_item_count: 0,
            retained_upload_items: Vec::new(),
            hidden_upload_items: Vec::new(),
            platform_tool_display: stravia_runtime_contract::hook::PlatformToolDisplay::Auto,
        }
    }

    pub(super) fn with_platform_tool_display(
        mut self,
        display: stravia_runtime_contract::hook::PlatformToolDisplay,
    ) -> Self {
        self.platform_tool_display = display;
        self
    }

    pub(super) fn platform_tool_display(
        &self,
    ) -> stravia_runtime_contract::hook::PlatformToolDisplay {
        self.platform_tool_display
    }

    pub(super) fn with_upload_gateway(mut self, gateway: crate::Gateway) -> Self {
        self.upload.gateway = Some(gateway);
        self
    }

    /// Copy only at the transport boundary, after canonical persistence staging.
    pub(super) async fn prepare_upload_delivery<'a>(
        &mut self,
        response: &'a AiResponse,
    ) -> Result<std::borrow::Cow<'a, AiResponse>, HistoryMarkerError> {
        let hidden_count = response.items.len().saturating_sub(self.staged_item_count);
        let has_candidate = response.items.iter().enumerate().any(|(index, item)| {
            let eligible = if index < hidden_count {
                self.hidden_upload_items
                    .get(index)
                    .copied()
                    .unwrap_or(false)
            } else {
                self.staged_upload_items.contains(&(index - hidden_count))
            };
            eligible && UploadProjection::item_candidate(item, UPLOAD_PLACEHOLDER)
        });
        if !has_candidate {
            return Ok(std::borrow::Cow::Borrowed(response));
        }
        self.upload.refresh(&self.principal).await?;
        if !self.upload.enabled {
            return Ok(std::borrow::Cow::Borrowed(response));
        }
        let mut delivered = response.clone();
        for (index, item) in delivered.items.iter_mut().enumerate() {
            let eligible = if index < hidden_count {
                self.hidden_upload_items
                    .get(index)
                    .copied()
                    .unwrap_or(false)
            } else {
                self.staged_upload_items.contains(&(index - hidden_count))
            };
            if eligible {
                self.upload.replace_item(item, &self.principal)?;
            }
        }
        Ok(std::borrow::Cow::Owned(delivered))
    }

    pub(super) fn model_leg_ordinal(&self) -> usize {
        self.model_leg_ordinal
    }

    pub(super) fn begin_model_leg(
        &mut self,
        carrier_facts: ThinkingCarrierFacts,
        exposed_tool_names: impl IntoIterator<Item = String>,
        source: Option<stravia_runtime_contract::thinking_provenance::ThinkingSource>,
    ) {
        let native_source = !self.state.openai_compatible
            && source
                .as_ref()
                .and_then(|source| source.protocol.as_ref())
                .is_none_or(|protocol| protocol.matches_endpoint(self.state.ingress));
        // A scalar unsigned carrier is lossless even across protocols. Indexed
        // parts and late signatures need projection unless the client retains
        // the source's native representation.
        self.state.needs_thinking_marker =
            !native_source && (carrier_facts.indexed || carrier_facts.may_be_protected);
        self.model_leg_ordinal += 1;
        self.thinking_source = source;
        self.state.begin_model_leg();
        debug_assert!(
            self.early_thinking.is_empty()
                && self.live_platform_carriers.is_empty()
                && self.deferred_after_thinking.is_empty(),
            "the previous Model Leg must consume its live Client Projection"
        );
        self.leg_started_post_text = self.state.post_text_started();
        self.leg_started_native_thinking = self.state.native_thinking_seen;
        self.pending_tool_deltas.clear();
        self.pending_tool_names.clear();
        self.exposed_tool_names.clear();
        self.exposed_tool_names.extend(exposed_tool_names);
        self.platform_tool_indices.clear();
        self.namespaced_tool_indices.clear();
        self.projected_thinking_items.clear();
        self.known_protected_thinking_indices.clear();
        self.streamed_protected_thinking_indices.clear();
        self.pending_protected_deltas.clear();
        self.prebuffered_protected_counts.clear();
        self.pending_unindexed_thinking = None;
        self.pending_unindexed_signature = None;
        self.carrier_facts = carrier_facts;
        self.next_unindexed_output_index = 0;
        self.current_unindexed_item_kind = None;
        // Client Output Commit scopes to one Model Leg: a follow-up Leg
        // produces a new response whose output has not reached the client
        // yet, so completion hooks may still rewrite it.
        self.client_output_committed = false;
    }

    fn project_live_delta(
        &mut self,
        output_index: usize,
        delta: AiStreamDelta,
    ) -> Vec<AiStreamDelta> {
        self.state.project_delta(output_index, delta)
    }

    fn begin_protected_thinking(&mut self, output_index: usize) {
        self.state.begin_protected_thinking(output_index);
    }

    fn project_protected_delta(
        &mut self,
        output_index: usize,
        delta: AiStreamDelta,
    ) -> Vec<AiStreamDelta> {
        self.state.project_protected_delta(output_index, delta)
    }

    fn synthetic_thinking_item(&self, output_index: usize) -> Option<AiItem> {
        self.state.synthetic_thinking_item(output_index)
    }

    async fn close_thinking(
        &mut self,
        output_index: usize,
        item: &AiItem,
    ) -> Result<ClosedThinking, HistoryMarkerError> {
        if self.early_thinking.contains_key(&output_index) {
            return Err(HistoryMarkerError::InvalidPayload);
        }
        // 权威项可能在正文之后才封口；Marker 的载体仍属于思考开始时的位置。
        let post_text = self
            .state
            .pre_text_protected_previews
            .get(&output_index)
            .map_or_else(
                || self.state.post_text_started(),
                |preview| preview.post_text,
            );
        let had_pre_text_entry = self
            .state
            .pre_text_protected_previews
            .contains_key(&output_index);
        let reserved = self.state.reserved_thinking_marker(output_index).cloned();
        let preview_started = self.state.thinking_preview_started(output_index);
        let markers = self
            .persist_thinking_blocks(output_index, item, reserved.as_ref())
            .await?;
        let finish_deltas = self.state.close_thinking_preview(output_index);
        let mut preview_deltas = Vec::new();
        let mut marker_deltas = Vec::with_capacity(markers.len());
        if !markers.is_empty()
            && let MessageContent::Blocks(blocks) = &item.content
        {
            let mut markers_for_blocks = markers.iter();
            for block in blocks {
                if !is_thinking(block) {
                    continue;
                }
                let marker = markers_for_blocks
                    .next()
                    .ok_or(HistoryMarkerError::InvalidPayload)?;
                if self.state.openai_compatible && post_text {
                    if let Some(text) = public_thinking_text(block) {
                        preview_deltas.push(AiStreamDelta::TextDelta(render_quoted_preview(
                            &marker.reference,
                            &text,
                        )));
                    }
                } else {
                    preview_deltas.extend(self.state.preview_deltas(output_index, block, marker));
                }
            }
            if markers_for_blocks.next().is_some() {
                return Err(HistoryMarkerError::InvalidPayload);
            }
        }
        let mut marker_blocks = match &item.content {
            MessageContent::Blocks(blocks) => blocks.as_slice(),
            MessageContent::Text(_) => &[],
        }
        .iter()
        .filter(|block| is_thinking(block));
        let preview_streamed = preview_started || !preview_deltas.is_empty();
        for (position, marker) in markers.iter().enumerate() {
            let block = marker_blocks
                .next()
                .ok_or(HistoryMarkerError::InvalidPayload)?;
            if self.state.uses_responses_carrier() {
                // A block without a streamed preview (redacted data) still owns a reasoning item;
                // the empty delta opens it so the token never depends on index agreement.
                if position > 0 || !preview_streamed {
                    marker_deltas.push(AiStreamDelta::ThinkingDelta(String::new()));
                }
                marker_deltas.push(responses_marker_done(output_index, marker));
            } else if self.state.uses_signature_carrier() {
                marker_deltas.push(AiStreamDelta::ThinkingSignature(encode_signature_marker(
                    &marker.reference,
                )));
            } else {
                // OpenAI-compatible Chat: paired preview tags (`[Stravia · Thinking · <id>]`…`[/Stravia]`
                // or `<!-- Stravia Thinking · <id> -->`…`<!-- /Stravia -->`) already carry the marker;
                // emit a bare Ref tag only when the block had no visible preview (e.g. RedactedThinking).
                let block_has_preview = if preview_started {
                    position == 0
                } else {
                    !had_pre_text_entry && public_thinking_text(block).is_some()
                };
                if !block_has_preview {
                    marker_deltas.push(marker_delta_for(
                        self.state.openai_compatible,
                        post_text,
                        marker,
                    ));
                }
            }
        }
        if !markers.is_empty() {
            self.early_thinking.insert(
                output_index,
                markers
                    .iter()
                    .cloned()
                    .map(|marker| ProjectedThinkingMarker { marker, post_text })
                    .collect(),
            );
        }
        Ok(ClosedThinking {
            finish_deltas,
            preview_deltas,
            marker_deltas,
            markers,
            had_live_projection: preview_started,
        })
    }

    async fn persist_thinking_blocks(
        &self,
        output_index: usize,
        item: &AiItem,
        reserved: Option<&HistoryMarker>,
    ) -> Result<Vec<HistoryMarker>, HistoryMarkerError> {
        if !self.state.projects_thinking(output_index) {
            return reserved
                .is_none()
                .then(Vec::new)
                .ok_or(HistoryMarkerError::InvalidPayload);
        }
        let MessageContent::Blocks(blocks) = &item.content else {
            return reserved
                .is_none()
                .then(Vec::new)
                .ok_or(HistoryMarkerError::InvalidPayload);
        };
        let mut markers = Vec::new();
        let mut reserved = reserved;
        for block in blocks.iter().filter(|block| is_thinking(block)) {
            let marker = self
                .persist_thinking_block(
                    block.clone(),
                    reserved.take(),
                    stravia_runtime_contract::thinking_provenance::ThinkingSource::from_item(item)
                        .or_else(|| self.thinking_source.clone()),
                )
                .await?;
            markers.push(marker);
        }
        if reserved.is_some() {
            return Err(HistoryMarkerError::InvalidPayload);
        }
        Ok(markers)
    }

    async fn publish(&self, references: &[String]) -> Result<(), HistoryMarkerError> {
        self.marker_store.publish(&self.principal, references).await
    }

    /// Whether the current Model Leg's client output has been committed.
    ///
    /// `report_delivery` is the only place this flips: a `Sent` batch that
    /// carried visible deltas commits the current Model Leg's client output.
    /// `Cancelled` deliveries, publish failures, and empty batches never
    /// commit; `begin_model_leg` resets the flag for the next response.
    pub(super) fn client_output_committed(&self) -> bool {
        self.client_output_committed
    }

    pub(super) async fn report_delivery(
        &mut self,
        batch: ProjectedDeltaBatch,
        outcome: ProjectionDelivery,
    ) -> Result<Vec<String>, HistoryMarkerError> {
        if outcome == ProjectionDelivery::Cancelled {
            self.abandon_live_projection();
            return Ok(Vec::new());
        }
        let has_visible = !batch.is_empty();
        if batch.references.is_empty() {
            self.client_output_committed |= has_visible;
            return Ok(Vec::new());
        }
        let references = batch
            .references
            .iter()
            .map(|reference| reference.reference.clone())
            .collect::<Vec<_>>();
        if let Err(error) = self.publish(&references).await {
            self.abandon_live_projection();
            return Err(error);
        }
        self.client_output_committed |= has_visible;
        Ok(batch
            .references
            .into_iter()
            .filter(|reference| reference.platform)
            .map(|reference| reference.reference)
            .collect())
    }

    fn abandon_live_projection(&mut self) {
        self.state.abandon_live_projection();
        self.early_thinking.clear();
        self.live_platform_carriers.clear();
        self.pending_protected_deltas.clear();
        self.pending_unindexed_thinking = None;
        self.pending_unindexed_signature = None;
    }

    pub(super) fn project_platform_activity_start(
        &mut self,
        prepared: &super::completion::PreparedPlatformMarker,
    ) -> ProjectedDeltaBatch {
        let post_text = self.state.post_text_started();
        self.live_platform_carriers
            .insert(prepared.marker().reference.clone(), post_text);
        if self.platform_tool_display == stravia_runtime_contract::hook::PlatformToolDisplay::Off
            || prepared.is_always_hidden()
        {
            return ProjectedDeltaBatch {
                deltas: Vec::new(),
                references: Vec::new(),
            };
        }
        let delta = prepared.to_start_delta();
        ProjectedDeltaBatch {
            deltas: self.commit_visible(vec![delta]),
            references: vec![ProjectedMarkerReference {
                reference: prepared.marker().reference.clone(),
                platform: true,
            }],
        }
    }

    pub(super) fn project_platform_activity_progress(
        &mut self,
        event: crate::hook::activity::PlatformToolProgressEvent,
    ) -> ProjectedDeltaBatch {
        if self.platform_tool_display == stravia_runtime_contract::hook::PlatformToolDisplay::Off {
            return ProjectedDeltaBatch {
                deltas: Vec::new(),
                references: Vec::new(),
            };
        }
        ProjectedDeltaBatch::visible(vec![AiStreamDelta::PlatformToolActivityProgress {
            activity_id: event.activity_id,
            phase: event.phase,
            message: event.message,
            output_index: None,
        }])
    }

    pub(super) fn project_platform_activity_done(
        &mut self,
        activity: &stravia_runtime_contract::protocol::ir::PlatformToolActivity,
        publish_marker: bool,
    ) -> ProjectedDeltaBatch {
        let delta = AiStreamDelta::PlatformToolActivityDone {
            activity_id: activity.activity_id.clone(),
            tool_name: Some(activity.tool_name.clone()),
            title: Some(activity.title.clone()),
            kind: Some(activity.kind),
            status: activity.status,
            result: activity.result.clone(),
            elapsed_ms: activity.elapsed_ms.unwrap_or(0),
            history_marker: activity.history_marker.clone(),
            hidden: activity.hidden,
            output_index: None,
        };
        let references = if publish_marker {
            activity
                .marker_reference()
                .map(|reference| {
                    vec![ProjectedMarkerReference {
                        reference: reference.to_owned(),
                        platform: true,
                    }]
                })
                .unwrap_or_default()
        } else {
            Vec::new()
        };
        let deltas = if activity.hidden && !publish_marker {
            vec![delta]
        } else {
            self.commit_visible(vec![delta])
        };
        ProjectedDeltaBatch { deltas, references }
    }

    pub(super) async fn project_live_deltas(
        &mut self,
        mut deltas: Vec<AiStreamDelta>,
        model_leg_completed: bool,
    ) -> Result<Vec<ProjectedDeltaBatch>, HistoryMarkerError> {
        deltas = self.filter_platform_deltas(deltas);
        let mut ready = Vec::new();
        let mut refreshed = false;
        for mut delta in deltas {
            if !refreshed && self.upload.needs_refresh(&mut delta) {
                self.upload.refresh(&self.principal).await?;
                refreshed = true;
            }
            ready.extend(self.upload.push(delta, &self.principal)?);
        }
        if model_leg_completed {
            ready.extend(self.upload.flush(&self.principal)?);
        }
        deltas = ready;
        let mut batches = Vec::new();
        let mut deltas = VecDeque::from(deltas);
        while let Some(delta) = deltas.pop_front() {
            if Self::ends_unindexed_thinking(&delta)
                && let Some((index, item)) = self
                    .synthetic_buffered_thinking_item()
                    .or_else(|| self.synthetic_post_text_thinking_item())
                && !matches!(
                    &delta,
                    AiStreamDelta::ItemDone {
                        index: done_index,
                        item: done_item,
                    } if *done_index == index && is_thinking_item(done_item)
                )
                && !deltas.iter().any(|queued| {
                    matches!(
                        queued,
                        AiStreamDelta::ItemDone {
                            index: done_index,
                            item: done_item,
                        } if *done_index == index && is_thinking_item(done_item)
                    )
                })
            {
                let (projected, markers) = self.close_live_thinking(index, &item).await?;
                if !projected.is_empty() {
                    batches.push(ProjectedDeltaBatch {
                        deltas: self.commit_visible(projected),
                        references: markers
                            .into_iter()
                            .map(|marker| ProjectedMarkerReference {
                                reference: marker.reference,
                                platform: false,
                            })
                            .collect(),
                    });
                }
                self.current_unindexed_item_kind = None;
                if !self.deferred_after_thinking.is_empty() {
                    self.deferred_after_thinking.push_back(delta);
                    self.deferred_after_thinking.append(&mut deltas);
                    std::mem::swap(&mut deltas, &mut self.deferred_after_thinking);
                    continue;
                }
            }
            if self.must_wait_for_thinking_marker(&delta) {
                self.deferred_after_thinking.push_back(delta);
                continue;
            }
            self.capture_protected_candidates(std::slice::from_ref(&delta));
            let Some(delta) = self.capture_unindexed_signature(delta) else {
                continue;
            };
            let mut thinking_closed = false;
            if let AiStreamDelta::ItemDone { index, item } = &delta
                && is_thinking_item(item)
            {
                let (deltas, markers) = self.close_live_thinking(*index, item).await?;
                if !deltas.is_empty() {
                    batches.push(ProjectedDeltaBatch {
                        deltas: self.commit_visible(deltas),
                        references: markers
                            .into_iter()
                            .map(|marker| ProjectedMarkerReference {
                                reference: marker.reference,
                                platform: false,
                            })
                            .collect(),
                    });
                }
                thinking_closed = true;
            }
            let visible = self.filter_live_deltas(std::iter::once(delta));
            if !visible.is_empty() {
                batches.push(ProjectedDeltaBatch::visible(visible));
            }
            if thinking_closed && !self.deferred_after_thinking.is_empty() {
                self.deferred_after_thinking.append(&mut deltas);
                std::mem::swap(&mut deltas, &mut self.deferred_after_thinking);
            }
        }
        if model_leg_completed
            && let Some((index, item)) = self
                .synthetic_buffered_thinking_item()
                .or_else(|| self.synthetic_post_text_thinking_item())
        {
            let (deltas, markers) = self.close_live_thinking(index, &item).await?;
            if !deltas.is_empty() {
                batches.push(ProjectedDeltaBatch {
                    deltas: self.commit_visible(deltas),
                    references: markers
                        .into_iter()
                        .map(|marker| ProjectedMarkerReference {
                            reference: marker.reference,
                            platform: false,
                        })
                        .collect(),
                });
            }
            self.current_unindexed_item_kind = None;
        }
        if model_leg_completed && !self.deferred_after_thinking.is_empty() {
            return Err(HistoryMarkerError::InvalidPayload);
        }
        Ok(batches)
    }

    fn must_wait_for_thinking_marker(&self, delta: &AiStreamDelta) -> bool {
        let Some(open_index) = self
            .known_protected_thinking_indices
            .iter()
            .chain(self.pending_protected_deltas.keys())
            .chain(self.state.pre_text_protected_previews.keys())
            .chain(self.state.live_previews.keys())
            .chain(
                self.pending_unindexed_thinking
                    .iter()
                    .map(|(index, _)| index),
            )
            .copied()
            .min()
        else {
            return false;
        };
        if !self.state.projects_thinking(open_index) {
            return false;
        }
        // 密文可能晚于正文 delta 到达。只放行当前思考的更新与封口，
        // 后续可见项等权威 Marker 落盘并排入交付队列后再按原序释放。
        match delta {
            AiStreamDelta::ProtectedThinkingStart { index }
            | AiStreamDelta::ThinkingDeltaWithMetadata {
                output_index: Some(index),
                ..
            }
            | AiStreamDelta::ReasoningSummaryDelta {
                output_index: Some(index),
                ..
            } => *index != open_index,
            AiStreamDelta::ItemDone { index, item } if is_thinking_item(item) => {
                *index != open_index
            }
            AiStreamDelta::ThinkingDelta(_)
            | AiStreamDelta::ThinkingDeltaWithMetadata {
                output_index: None, ..
            }
            | AiStreamDelta::ReasoningSummaryDelta {
                output_index: None, ..
            }
            | AiStreamDelta::ThinkingSignature(_)
            | AiStreamDelta::MessageStart { .. }
            | AiStreamDelta::ResponseMetadata { .. }
            | AiStreamDelta::Usage(_) => false,
            _ => true,
        }
    }

    pub(super) fn complete_live_model_leg(&mut self) -> ProjectedDeltaBatch {
        debug_assert!(
            self.upload.queue.is_empty() && self.deferred_after_thinking.is_empty(),
            "completed Model Leg flushes upload delivery prefixes and thinking barriers"
        );
        let pending_thinking = self.flush_unindexed_thinking();
        ProjectedDeltaBatch::visible(self.route_visible_deltas(pending_thinking))
    }

    fn observe_unindexed_item(&mut self, kind: UnindexedItemKind) -> usize {
        if self.current_unindexed_item_kind != Some(kind) {
            self.current_unindexed_item_kind = Some(kind);
            let index = self.next_unindexed_output_index;
            self.next_unindexed_output_index = self.next_unindexed_output_index.saturating_add(1);
            index
        } else {
            self.next_unindexed_output_index.saturating_sub(1)
        }
    }

    fn capture_unindexed_signature(&mut self, delta: AiStreamDelta) -> Option<AiStreamDelta> {
        if self.pending_unindexed_thinking.is_none() {
            return Some(delta);
        }
        match delta {
            AiStreamDelta::ThinkingSignature(signature) => {
                if !signature.is_empty() {
                    self.pending_unindexed_signature
                        .get_or_insert_with(String::new)
                        .push_str(&signature);
                }
                self.pending_unindexed_thinking
                    .as_mut()
                    .expect("pending unindexed Thinking remains present")
                    .1
                    .push(AiStreamDelta::ThinkingSignature(signature));
                None
            }
            other => Some(other),
        }
    }

    fn synthetic_buffered_thinking_item(&self) -> Option<(usize, AiItem)> {
        let signature = self
            .pending_unindexed_signature
            .as_ref()
            .filter(|value| !value.is_empty());
        if signature.is_none() && !self.state.needs_thinking_marker {
            return None;
        }
        let (index, deltas) = self.pending_unindexed_thinking.as_ref()?;
        let thinking = deltas
            .iter()
            .filter_map(|delta| match delta {
                AiStreamDelta::ThinkingDelta(text)
                | AiStreamDelta::ThinkingDeltaWithMetadata { text, .. } => Some(text.as_str()),
                _ => None,
            })
            .collect::<String>();
        Some((*index, AiItem::thinking(thinking, signature.cloned())))
    }

    fn synthetic_post_text_thinking_item(&self) -> Option<(usize, AiItem)> {
        if self.current_unindexed_item_kind != Some(UnindexedItemKind::Thinking) {
            return None;
        }
        let index = self.next_unindexed_output_index.saturating_sub(1);
        self.synthetic_thinking_item(index)
            .map(|item| (index, item))
    }

    fn protected_candidate_index(&mut self, delta: &AiStreamDelta) -> Option<usize> {
        match delta {
            AiStreamDelta::ThinkingDeltaWithMetadata {
                output_index: Some(index),
                ..
            }
            | AiStreamDelta::ReasoningSummaryDelta {
                output_index: Some(index),
                ..
            } if self.carrier_facts.may_be_protected => Some(*index),
            AiStreamDelta::ThinkingDelta(_)
            | AiStreamDelta::ThinkingDeltaWithMetadata {
                output_index: None, ..
            }
            | AiStreamDelta::ReasoningSummaryDelta {
                output_index: None, ..
            } if self.carrier_facts.may_be_protected => {
                Some(self.observe_unindexed_item(UnindexedItemKind::Thinking))
            }
            _ => None,
        }
    }

    fn streams_unprotected_reasoning_summary(&self, index: usize, delta: &AiStreamDelta) -> bool {
        self.carrier_facts.stream_unprotected_summaries
            && (!self.state.needs_thinking_marker || self.state.openai_compatible)
            && !self.known_protected_thinking_indices.contains(&index)
            && matches!(delta, AiStreamDelta::ReasoningSummaryDelta { .. })
    }

    fn capture_protected_candidates(&mut self, deltas: &[AiStreamDelta]) {
        for delta in deltas {
            if let AiStreamDelta::ProtectedThinkingStart { index } = delta {
                self.known_protected_thinking_indices.insert(*index);
                continue;
            }
            let Some(index) = self.protected_candidate_index(delta) else {
                continue;
            };
            if self.streams_unprotected_reasoning_summary(index, delta) {
                continue;
            }
            if matches!(
                delta,
                AiStreamDelta::ThinkingDeltaWithMetadata {
                    output_index: Some(_),
                    ..
                } | AiStreamDelta::ReasoningSummaryDelta {
                    output_index: Some(_),
                    ..
                }
            ) {
                self.pending_protected_deltas
                    .entry(index)
                    .or_default()
                    .push(delta.clone());
            } else {
                match self.pending_unindexed_thinking.as_mut() {
                    Some((pending_index, pending)) if *pending_index == index => {
                        pending.push(delta.clone());
                    }
                    _ => self.pending_unindexed_thinking = Some((index, vec![delta.clone()])),
                }
            }
            *self.prebuffered_protected_counts.entry(index).or_default() += 1;
        }
    }

    async fn close_live_thinking(
        &mut self,
        index: usize,
        item: &AiItem,
    ) -> Result<(Vec<AiStreamDelta>, Vec<HistoryMarker>), HistoryMarkerError> {
        self.known_protected_thinking_indices.remove(&index);
        let streamed_protected = self.streamed_protected_thinking_indices.remove(&index);
        let pending = if let Some(pending) = self.pending_protected_deltas.remove(&index) {
            Some(pending)
        } else if self
            .pending_unindexed_thinking
            .as_ref()
            .is_some_and(|(pending_index, _)| *pending_index == index)
        {
            self.pending_unindexed_signature = None;
            self.current_unindexed_item_kind = None;
            self.pending_unindexed_thinking
                .take()
                .map(|(_, deltas)| deltas)
        } else {
            None
        };
        if self.current_unindexed_item_kind == Some(UnindexedItemKind::Thinking)
            && self.next_unindexed_output_index.checked_sub(1) == Some(index)
        {
            self.current_unindexed_item_kind = None;
        }
        // 已完成条目（如 Anthropic 一次性给出的 redacted_thinking）占用了该输出位置；
        // 之后的无索引条目若复用同一位置，会与它的 Marker 载体冲突。
        if index >= self.next_unindexed_output_index {
            self.next_unindexed_output_index = index.saturating_add(1);
            self.current_unindexed_item_kind = None;
        }
        let closed = self.close_thinking(index, item).await?;
        if closed.had_live_projection || !closed.markers.is_empty() {
            self.projected_thinking_items.insert(index);
        }
        let mut deltas = closed.finish_deltas;
        if closed.markers.is_empty() {
            if !streamed_protected && let Some(pending) = pending {
                deltas.extend(pending);
            }
            return Ok((deltas, closed.markers));
        }
        if !closed.had_live_projection && !streamed_protected {
            deltas.extend(closed.preview_deltas);
        }
        deltas.extend(closed.marker_deltas);
        Ok((deltas, closed.markers))
    }

    fn commit_visible(&mut self, mut deltas: Vec<AiStreamDelta>) -> Vec<AiStreamDelta> {
        if !self.client_output_started {
            self.client_output_started = true;
            self.pending_prefix.append(&mut deltas);
            let committed = std::mem::take(&mut self.pending_prefix);
            self.response_started |= committed
                .iter()
                .any(|delta| matches!(delta, AiStreamDelta::MessageStart { .. }));
            committed
        } else {
            deltas
        }
    }

    fn unindexed_item_kind(delta: &AiStreamDelta) -> Option<UnindexedItemKind> {
        match delta {
            AiStreamDelta::TextDelta(_)
            | AiStreamDelta::TextDeltaWithMetadata {
                output_index: None, ..
            }
            | AiStreamDelta::RefusalDelta(_)
            | AiStreamDelta::RefusalDeltaWithIndex { .. } => Some(UnindexedItemKind::Text),
            AiStreamDelta::ThinkingDelta(_)
            | AiStreamDelta::ThinkingDeltaWithMetadata {
                output_index: None, ..
            }
            | AiStreamDelta::ReasoningSummaryDelta {
                output_index: None, ..
            } => Some(UnindexedItemKind::Thinking),
            AiStreamDelta::ToolCallNamespace { .. }
            | AiStreamDelta::ToolCallStart { .. }
            | AiStreamDelta::ToolCallDelta { .. }
            | AiStreamDelta::ToolCallComplete { .. } => Some(UnindexedItemKind::Tool),
            _ => None,
        }
    }

    fn ends_unindexed_thinking(delta: &AiStreamDelta) -> bool {
        // Transport/response bookkeeping can arrive between public Thinking
        // and its late signature. Only a semantic item/turn boundary closes it.
        // Unknown events are prefix carriers here; typed ItemDone carries any
        // opaque content item's actual boundary.
        !matches!(
            delta,
            AiStreamDelta::MessageStart { .. }
                | AiStreamDelta::ResponseMetadata { .. }
                | AiStreamDelta::ProtectedThinkingStart { .. }
                | AiStreamDelta::Usage(_)
                | AiStreamDelta::ResponseTerminal { .. }
                | AiStreamDelta::Unknown { .. }
                | AiStreamDelta::ThinkingDelta(_)
                | AiStreamDelta::ThinkingDeltaWithMetadata {
                    output_index: None,
                    ..
                }
                | AiStreamDelta::ReasoningSummaryDelta {
                    output_index: None,
                    ..
                }
                | AiStreamDelta::ThinkingSignature(_)
        )
    }

    fn flush_unindexed_thinking(&mut self) -> Vec<AiStreamDelta> {
        self.pending_unindexed_signature = None;
        self.pending_unindexed_thinking
            .take()
            .map(|(_, deltas)| deltas)
            .unwrap_or_default()
    }

    fn route_visible_deltas(&mut self, deltas: Vec<AiStreamDelta>) -> Vec<AiStreamDelta> {
        let mut visible = Vec::new();
        for delta in deltas {
            let prefix_only = matches!(
                delta,
                AiStreamDelta::MessageStart { .. }
                    | AiStreamDelta::ResponseMetadata { .. }
                    | AiStreamDelta::Usage(_)
                    | AiStreamDelta::ResponseTerminal { .. }
                    | AiStreamDelta::Unknown { .. }
            );
            if !self.client_output_started && prefix_only {
                self.pending_prefix.push(delta);
                continue;
            }
            if !self.client_output_started {
                self.client_output_started = true;
                visible.append(&mut self.pending_prefix);
            }
            let output_index = match &delta {
                AiStreamDelta::ThinkingDeltaWithMetadata {
                    output_index: Some(index),
                    ..
                }
                | AiStreamDelta::ReasoningSummaryDelta {
                    output_index: Some(index),
                    ..
                }
                | AiStreamDelta::ItemDone { index, .. } => *index,
                AiStreamDelta::ThinkingDelta(_)
                | AiStreamDelta::ThinkingDeltaWithMetadata {
                    output_index: None, ..
                }
                | AiStreamDelta::ReasoningSummaryDelta {
                    output_index: None, ..
                } => self.observe_unindexed_item(UnindexedItemKind::Thinking),
                _ => self.next_unindexed_output_index,
            };
            visible.extend(self.project_live_delta(output_index, delta));
        }
        self.response_started |= visible
            .iter()
            .any(|delta| matches!(delta, AiStreamDelta::MessageStart { .. }));
        visible
    }

    fn filter_platform_deltas(&mut self, deltas: Vec<AiStreamDelta>) -> Vec<AiStreamDelta> {
        let mut visible = Vec::new();
        for delta in deltas {
            match &delta {
                AiStreamDelta::ToolCallNamespace { index, .. } => {
                    self.namespaced_tool_indices.insert(*index);
                }
                AiStreamDelta::ToolCallStart {
                    index,
                    name,
                    format,
                    ..
                } => {
                    if format.is_plain_text() {
                        self.namespaced_tool_indices.insert(*index);
                    }
                    if self.namespaced_tool_indices.contains(index) {
                        visible.push(delta);
                        continue;
                    }
                    if self.pending_tool_deltas.contains_key(index) {
                        let index = *index;
                        let accumulated = self.pending_tool_names.entry(index).or_default();
                        accumulated.push_str(name);
                        let is_platform = self.exposed_tool_names.contains(accumulated);
                        let remains_ambiguous = self
                            .exposed_tool_names
                            .iter()
                            .any(|registered| registered.starts_with(accumulated.as_str()));
                        self.pending_tool_deltas
                            .entry(index)
                            .or_default()
                            .push(delta);
                        if is_platform {
                            self.pending_tool_deltas.remove(&index);
                            self.pending_tool_names.remove(&index);
                            self.platform_tool_indices.insert(index);
                        } else if !remains_ambiguous {
                            if let Some(pending) = self.pending_tool_deltas.remove(&index) {
                                visible.extend(pending);
                            }
                            self.pending_tool_names.remove(&index);
                        }
                        continue;
                    }
                    if self.exposed_tool_names.contains(name) {
                        self.pending_tool_deltas.remove(index);
                        self.pending_tool_names.remove(index);
                        self.platform_tool_indices.insert(*index);
                        continue;
                    }
                    if self
                        .exposed_tool_names
                        .iter()
                        .any(|registered| registered.starts_with(name))
                    {
                        self.pending_tool_names.insert(*index, name.clone());
                        self.pending_tool_deltas
                            .entry(*index)
                            .or_default()
                            .push(delta);
                        continue;
                    }
                }
                AiStreamDelta::ToolCallDelta { index, .. }
                    if self.pending_tool_deltas.contains_key(index) =>
                {
                    self.pending_tool_deltas
                        .entry(*index)
                        .or_default()
                        .push(delta);
                    continue;
                }
                AiStreamDelta::ToolCallComplete { index, tool_call } => {
                    if !self.namespaced_tool_indices.contains(index)
                        && !tool_call.format.is_plain_text()
                        && self.exposed_tool_names.contains(&tool_call.name)
                    {
                        self.pending_tool_deltas.remove(index);
                        self.pending_tool_names.remove(index);
                        self.platform_tool_indices.insert(*index);
                        continue;
                    }
                    if let Some(pending) = self.pending_tool_deltas.remove(index) {
                        visible.extend(pending);
                    }
                    self.pending_tool_names.remove(index);
                }
                AiStreamDelta::ItemDone { index, item } => {
                    let is_namespaced = self.namespaced_tool_indices.contains(index)
                        || stravia_protocol_codec::codec::namespace_tools::item_namespace(item)
                            .is_some()
                        || item.is_custom_tool_item();
                    let platform = !is_namespaced
                        && item
                            .function_call_ref()
                            .is_some_and(|call| self.exposed_tool_names.contains(&call.name));
                    if platform {
                        self.pending_tool_deltas.remove(index);
                        self.pending_tool_names.remove(index);
                        self.platform_tool_indices.insert(*index);
                        continue;
                    }
                    if let Some(pending) = self.pending_tool_deltas.remove(index) {
                        visible.extend(pending);
                    }
                    self.pending_tool_names.remove(index);
                }
                _ => {}
            }
            let hidden_platform_delta = match &delta {
                AiStreamDelta::ToolCallStart {
                    index,
                    name,
                    format,
                    ..
                } if !self.namespaced_tool_indices.contains(index)
                    && !format.is_plain_text()
                    && self.exposed_tool_names.contains(name) =>
                {
                    self.platform_tool_indices.insert(*index);
                    true
                }
                AiStreamDelta::ToolCallDelta { index, .. } => {
                    self.platform_tool_indices.contains(index)
                }
                AiStreamDelta::ToolCallComplete { index, tool_call } => {
                    let hidden = self.platform_tool_indices.contains(index)
                        || (!self.namespaced_tool_indices.contains(index)
                            && !tool_call.format.is_plain_text()
                            && self.exposed_tool_names.contains(&tool_call.name));
                    if hidden {
                        self.platform_tool_indices.insert(*index);
                    }
                    hidden
                }
                AiStreamDelta::ItemDone { index, item } => {
                    let is_namespaced = self.namespaced_tool_indices.contains(index)
                        || stravia_protocol_codec::codec::namespace_tools::item_namespace(item)
                            .is_some()
                        || item.is_custom_tool_item();
                    let hidden = self.platform_tool_indices.contains(index)
                        || (!is_namespaced
                            && item
                                .function_call_ref()
                                .is_some_and(|call| self.exposed_tool_names.contains(&call.name)));
                    if hidden {
                        self.platform_tool_indices.insert(*index);
                    }
                    hidden
                }
                _ => false,
            };
            if hidden_platform_delta {
                continue;
            }
            visible.push(delta);
        }
        visible
    }

    fn filter_live_deltas(
        &mut self,
        deltas: impl IntoIterator<Item = AiStreamDelta>,
    ) -> Vec<AiStreamDelta> {
        let mut visible = Vec::new();
        for mut delta in deltas {
            if matches!(
                delta,
                AiStreamDelta::ProtectedThinkingStart { .. } | AiStreamDelta::Usage(_)
            ) {
                continue;
            }
            if let Some(index) = self.protected_candidate_index(&delta) {
                if self.streams_unprotected_reasoning_summary(index, &delta) {
                    visible.extend(self.route_visible_deltas(vec![delta]));
                    continue;
                }
                let prebuffered =
                    if let Some(count) = self.prebuffered_protected_counts.get(&index).copied() {
                        if count <= 1 {
                            self.prebuffered_protected_counts.remove(&index);
                        } else {
                            self.prebuffered_protected_counts.insert(index, count - 1);
                        }
                        true
                    } else {
                        false
                    };
                if !prebuffered {
                    if matches!(
                        delta,
                        AiStreamDelta::ThinkingDeltaWithMetadata {
                            output_index: Some(_),
                            ..
                        } | AiStreamDelta::ReasoningSummaryDelta {
                            output_index: Some(_),
                            ..
                        }
                    ) {
                        self.pending_protected_deltas
                            .entry(index)
                            .or_default()
                            .push(delta.clone());
                    } else {
                        match self.pending_unindexed_thinking.as_mut() {
                            Some((pending_index, pending)) if *pending_index == index => {
                                pending.push(delta.clone())
                            }
                            _ => {
                                self.pending_unindexed_thinking = Some((index, vec![delta.clone()]))
                            }
                        }
                    }
                }
                if self.state.post_text_started() {
                    visible.extend(self.project_live_delta(index, delta));
                } else if (self.state.needs_thinking_marker && !self.state.openai_compatible)
                    || self.known_protected_thinking_indices.contains(&index)
                {
                    self.streamed_protected_thinking_indices.insert(index);
                    self.begin_protected_thinking(index);
                    let projected = self.project_protected_delta(index, delta);
                    visible.extend(self.commit_visible(projected));
                }
                continue;
            }
            let kind = Self::unindexed_item_kind(&delta);
            if Self::ends_unindexed_thinking(&delta)
                && self.pending_unindexed_signature.is_none()
                && self.pending_unindexed_thinking.is_some()
            {
                let pending = self.flush_unindexed_thinking();
                visible.extend(self.route_visible_deltas(pending));
            }
            if let Some(kind) = kind
                && self.current_unindexed_item_kind != Some(kind)
            {
                self.observe_unindexed_item(kind);
            }
            if self.response_started
                && matches!(
                    delta,
                    AiStreamDelta::MessageStart { .. } | AiStreamDelta::ResponseMetadata { .. }
                )
            {
                // 后续 Model Leg 的 profile 仍不能覆盖已公开的消息头，但明确
                // empty/null reasoning 是消息字段更新，不能随重复头一起丢弃。
                let AiStreamDelta::ResponseMetadata { metadata } = &mut delta else {
                    continue;
                };
                let key =
                    stravia_runtime_contract::protocol::ir::vendor_ext::CHAT_REASONING_FIELD_META;
                let Some(fields) = metadata.as_object_mut() else {
                    continue;
                };
                if fields
                    .get(key)
                    .filter(|value| value.is_null() || value.as_str().is_some_and(str::is_empty))
                    .is_none()
                {
                    continue;
                }
                fields.retain(|field, _| field == key);
            }
            if matches!(&delta, AiStreamDelta::ItemDone { index, .. } if self.projected_thinking_items.remove(index))
            {
                continue;
            }
            visible.extend(self.route_visible_deltas(vec![delta]));
        }
        visible
    }

    /// Project a completed response into the staged client shape.
    ///
    /// Returns the Marker batch the caller must hand to `report_delivery` once
    /// the projected bytes are confirmed Sent. The batch is a value, not
    /// session state, so a settlement path cannot silently skip the publish.
    pub(super) async fn project_staged(
        &mut self,
        response: &mut AiResponse,
        platform: &[&super::completion::PreparedPlatformMarker],
    ) -> Result<ProjectedDeltaBatch, HistoryMarkerError> {
        let by_call_id = platform
            .iter()
            .map(|prepared| (prepared.call_id(), *prepared))
            .collect::<HashMap<&str, &super::completion::PreparedPlatformMarker>>();
        let has_client_calls = response
            .items
            .iter()
            .flat_map(|item| item.tool_calls.iter().flatten())
            .any(|call| !by_call_id.contains_key(call.id.as_str()));
        let is_platform_only = !by_call_id.is_empty() && !has_client_calls;
        let hidden =
            self.platform_tool_display == stravia_runtime_contract::hook::PlatformToolDisplay::Off;
        let mut post_text = self.leg_started_post_text;
        let mut native_thinking_seen = self.leg_started_native_thinking;
        let mut projected = Vec::with_capacity(response.items.len() + platform.len());
        let mut staged_deltas = Vec::new();
        let mut staged_references = Vec::new();
        self.hidden_upload_items
            .append(&mut self.retained_upload_items);
        self.staged_upload_items.clear();

        for (output_index, mut item) in std::mem::take(&mut response.items).into_iter().enumerate()
        {
            if item
                .function_call_output_ref()
                .is_some_and(|(call_id, _)| by_call_id.contains_key(call_id))
            {
                continue;
            }
            if item.role != Role::Assistant {
                projected.push(item);
                continue;
            }

            let projected_start = projected.len();
            let mut prepared = self
                .early_thinking
                .remove(&output_index)
                .unwrap_or_default();
            let source =
                stravia_runtime_contract::thinking_provenance::ThinkingSource::from_item(&item)
                    .or_else(|| self.thinking_source.clone());
            let mut meta = item.meta.take();
            match std::mem::replace(
                &mut item.content,
                MessageContent::Text(std::sync::Arc::new(String::new())),
            ) {
                MessageContent::Text(text) => {
                    if !text.is_empty() {
                        self.staged_upload_items.insert(projected.len());
                        projected.push(AiItem {
                            role: Role::Assistant,
                            content: MessageContent::Text(text),
                            tool_calls: None,
                            tool_call_id: None,
                            meta: meta.take(),
                        });
                        post_text = true;
                    }
                }
                MessageContent::Blocks(blocks) => {
                    for block in blocks {
                        if !is_thinking(&block) {
                            if matches!(&block, ContentBlock::Text { text, .. } if !text.is_empty())
                            {
                                post_text = true;
                                self.staged_upload_items.insert(projected.len());
                            }
                            push_projection_block(&mut projected, block, &mut meta);
                            continue;
                        }

                        let recorded = prepared.front().cloned();
                        let block_post_text =
                            recorded.as_ref().map_or(post_text, |entry| entry.post_text);
                        let needs_marker = self.state.needs_thinking_marker
                            || self.state.openai_compatible
                                && (block_post_text || native_thinking_seen);
                        if !needs_marker {
                            native_thinking_seen = true;
                            push_projection_block(&mut projected, block, &mut meta);
                            continue;
                        }
                        if recorded
                            .as_ref()
                            .is_some_and(|entry| entry.post_text != post_text)
                        {
                            return Err(HistoryMarkerError::InvalidPayload);
                        }
                        let (marker, newly_persisted) = if let Some(entry) = prepared.pop_front() {
                            (entry.marker, false)
                        } else {
                            let marker = self
                                .persist_thinking_block(block.clone(), None, source.clone())
                                .await?;
                            (marker, true)
                        };
                        if self.state.uses_responses_carrier() {
                            let mut carrier =
                                self.state.responses_thinking_carrier(&block, &marker);
                            carrier.meta = meta.take();
                            projected.push(carrier);
                            if newly_persisted {
                                staged_deltas.push(AiStreamDelta::ThinkingDelta(String::new()));
                                staged_deltas.push(responses_marker_done(output_index, &marker));
                            }
                        } else if self.state.uses_signature_carrier() {
                            let mut carrier =
                                self.state.signature_thinking_carrier(&block, &marker);
                            carrier.meta = meta.take();
                            projected.push(carrier);
                            if newly_persisted {
                                if let Some(text) = public_thinking_text(&block) {
                                    staged_deltas.push(AiStreamDelta::ThinkingDelta(text));
                                }
                                staged_deltas.push(AiStreamDelta::ThinkingSignature(
                                    encode_signature_marker(&marker.reference),
                                ));
                            }
                        } else if self.state.openai_compatible && block_post_text {
                            if let Some(mut preview) = self.state.post_text_preview(&block, &marker)
                            {
                                if newly_persisted && let Some(text) = preview.output_text_ref() {
                                    staged_deltas.push(AiStreamDelta::TextDelta(text.to_owned()));
                                }
                                preview.meta = meta.take();
                                projected.push(preview);
                            } else {
                                let mut marker_item = marker_item_for(true, true, &marker);
                                marker_item.meta = meta.take();
                                projected.push(marker_item);
                                if newly_persisted {
                                    staged_deltas.push(marker_delta_for(true, true, &marker));
                                }
                            }
                        } else if let Some(visible) =
                            self.state.badge_protected_block(&block, &marker)
                        {
                            if newly_persisted {
                                staged_deltas.extend(self.state.preview_deltas(
                                    output_index,
                                    &block,
                                    &marker,
                                ));
                            }
                            push_projection_block(&mut projected, visible, &mut meta);
                        } else {
                            let mut marker_item =
                                marker_item_for(self.state.openai_compatible, false, &marker);
                            marker_item.meta = meta.take();
                            projected.push(marker_item);
                            if newly_persisted {
                                staged_deltas.push(marker_delta_for(
                                    self.state.openai_compatible,
                                    false,
                                    &marker,
                                ));
                            }
                        }
                        if newly_persisted {
                            staged_references.push(ProjectedMarkerReference {
                                reference: marker.reference,
                                platform: false,
                            });
                        }
                    }
                }
            }

            if let Some(calls) = item.tool_calls.take() {
                for call in calls {
                    let mut call_item =
                        if let Some(prepared_marker) = by_call_id.get(call.id.as_str()) {
                            let marker = prepared_marker.marker();
                            let marker_hidden = hidden || prepared_marker.is_always_hidden();
                            let live_marker_post_text =
                                self.live_platform_carriers.remove(&marker.reference);
                            let marker_post_text = live_marker_post_text.unwrap_or(post_text);
                            if marker_post_text != post_text {
                                return Err(HistoryMarkerError::InvalidPayload);
                            }
                            if is_platform_only {
                                if live_marker_post_text.is_none() && !marker_hidden {
                                    staged_deltas.push(prepared_marker.to_start_delta());
                                    staged_references.push(ProjectedMarkerReference {
                                        reference: marker.reference.clone(),
                                        platform: true,
                                    });
                                }
                            } else {
                                if live_marker_post_text.is_none() && !marker_hidden {
                                    staged_deltas.push(prepared_marker.to_start_delta());
                                }
                                staged_deltas
                                    .push(prepared_marker.to_running_done_delta(marker_hidden));
                                if live_marker_post_text.is_none() || marker_hidden {
                                    staged_references.push(ProjectedMarkerReference {
                                        reference: marker.reference.clone(),
                                        platform: true,
                                    });
                                }
                            }
                            AiItem::platform_tool_activity(
                                prepared_marker.to_running_activity(marker_hidden),
                            )
                        } else {
                            self.staged_upload_items.insert(projected.len());
                            AiItem::function_call(call)
                        };
                    call_item.meta = meta.take();
                    projected.push(call_item);
                }
            }
            if !prepared.is_empty() {
                return Err(HistoryMarkerError::InvalidPayload);
            }
            if projected.len() == projected_start && meta.is_some() {
                item.meta = meta;
                projected.push(item);
            }
        }

        if !self.early_thinking.is_empty() || !self.live_platform_carriers.is_empty() {
            return Err(HistoryMarkerError::InvalidPayload);
        }
        if post_text {
            self.state.post_text_started = true;
        }
        self.state.native_thinking_seen = native_thinking_seen;
        self.staged_item_count = projected.len();
        self.retained_upload_items = projected
            .iter()
            .enumerate()
            .filter(|(_, item)| super::ledger::retain_hidden_round_item(item))
            .map(|(index, _)| self.staged_upload_items.contains(&index))
            .collect();
        response.items = projected;
        Ok(ProjectedDeltaBatch {
            deltas: staged_deltas,
            references: staged_references,
        })
    }

    async fn persist_thinking_block(
        &self,
        block: ContentBlock,
        reserved: Option<&HistoryMarker>,
        source: Option<stravia_runtime_contract::thinking_provenance::ThinkingSource>,
    ) -> Result<HistoryMarker, HistoryMarkerError> {
        let input = ThinkingMarkerInput {
            block,
            source,
            activity: "Preserving protected reasoning".into(),
        };
        if let Some(reserved) = reserved {
            self.marker_store
                .create_reserved_thinking(&self.principal, reserved, input)
                .await
        } else {
            self.marker_store
                .create_thinking(&self.principal, input)
                .await
        }
    }
}

/// Responses clients return `encrypted_content` verbatim but drop or rewrite readable reasoning
/// `content`, so a projected Thinking Marker is delivered as the typed completion of its reasoning
/// item, whichever upstream produced the protected block.
fn responses_marker_done(output_index: usize, marker: &HistoryMarker) -> AiStreamDelta {
    AiStreamDelta::ItemDone {
        index: output_index,
        item: AiItem::reasoning(
            Vec::new(),
            Vec::new(),
            Some(render_history_marker_token(&marker.reference)),
        ),
    }
}

fn marker_item_for(openai_compatible: bool, post_text: bool, marker: &HistoryMarker) -> AiItem {
    if openai_compatible && post_text {
        AiItem::output_text(render_history_marker(marker))
    } else if openai_compatible {
        AiItem::thinking(render_history_marker_badge(&marker.reference), None)
    } else {
        AiItem::thinking(render_history_marker(marker), None)
    }
}

fn marker_delta_for(
    openai_compatible: bool,
    post_text: bool,
    marker: &HistoryMarker,
) -> AiStreamDelta {
    if openai_compatible && post_text {
        AiStreamDelta::TextDelta(render_history_marker(marker))
    } else if openai_compatible {
        AiStreamDelta::ThinkingDelta(render_history_marker_badge(&marker.reference))
    } else {
        AiStreamDelta::ThinkingDelta(render_history_marker(marker))
    }
}

fn push_projection_block(
    projected: &mut Vec<AiItem>,
    block: ContentBlock,
    meta: &mut Option<Box<stravia_runtime_contract::protocol::ir::AiItemMetadata>>,
) {
    projected.push(AiItem {
        role: Role::Assistant,
        content: MessageContent::Blocks(vec![block]),
        tool_calls: None,
        tool_call_id: None,
        meta: meta.take(),
    });
}

/// Run-wide Client Projection state. `begin_model_leg` deliberately does not
/// reset `post_text_started`.
struct ProjectionState {
    ingress: stravia_runtime_contract::protocol::ids::ProtocolId,
    needs_thinking_marker: bool,
    openai_compatible: bool,
    post_text_started: bool,
    native_thinking_seen: bool,
    native_thinking_index: Option<usize>,
    live_previews: HashMap<usize, LiveThinkingPreview>,
    pre_text_protected_previews: HashMap<usize, LiveProtectedPreview>,
}

impl Default for ProjectionState {
    fn default() -> Self {
        Self {
            ingress: OPENAI_COMPATIBLE_CHAT_COMPLETIONS_V1,
            needs_thinking_marker: true,
            openai_compatible: true,
            post_text_started: false,
            native_thinking_seen: false,
            native_thinking_index: None,
            live_previews: HashMap::new(),
            pre_text_protected_previews: HashMap::new(),
        }
    }
}

impl ProjectionState {
    fn for_ingress(ingress: stravia_runtime_contract::protocol::ids::ProtocolId) -> Self {
        Self {
            ingress,
            needs_thinking_marker: ingress == OPENAI_COMPATIBLE_CHAT_COMPLETIONS_V1,
            openai_compatible: ingress == OPENAI_COMPATIBLE_CHAT_COMPLETIONS_V1,
            ..Self::default()
        }
    }

    fn uses_responses_carrier(&self) -> bool {
        self.ingress == OPEN_RESPONSES_2026_04_24
    }

    fn uses_signature_carrier(&self) -> bool {
        matches!(
            self.ingress,
            ANTHROPIC_MESSAGES_2023_06_01 | GOOGLE_GEMINI_GENERATE_CONTENT_V1BETA
        )
    }

    fn uses_hidden_carrier(&self) -> bool {
        self.uses_responses_carrier() || self.uses_signature_carrier()
    }

    pub(super) fn begin_model_leg(&mut self) {
        debug_assert!(
            self.live_previews.is_empty() && self.pre_text_protected_previews.is_empty(),
            "a completed Model Leg must finalize every Thinking Marker"
        );
        self.native_thinking_index = None;
    }

    fn projects_thinking(&self, output_index: usize) -> bool {
        self.needs_thinking_marker
            || self.openai_compatible
                && self.native_thinking_index != Some(output_index)
                && (self.post_text_started || self.native_thinking_seen)
    }

    fn abandon_live_projection(&mut self) {
        self.live_previews.clear();
        self.pre_text_protected_previews.clear();
    }

    pub(super) fn post_text_started(&self) -> bool {
        self.post_text_started
    }

    pub(super) fn observe_text(&mut self, text: &str) {
        if !text.is_empty() {
            self.post_text_started = true;
        }
    }

    pub(super) fn project_delta(
        &mut self,
        output_index: usize,
        delta: AiStreamDelta,
    ) -> Vec<AiStreamDelta> {
        match delta {
            AiStreamDelta::TextDelta(text) => {
                self.observe_text(&text);
                vec![AiStreamDelta::TextDelta(text)]
            }
            AiStreamDelta::TextDeltaWithMetadata {
                text,
                logprobs,
                obfuscation,
                output_index,
                content_index,
            } => {
                self.observe_text(&text);
                vec![AiStreamDelta::TextDeltaWithMetadata {
                    text,
                    logprobs,
                    obfuscation,
                    output_index,
                    content_index,
                }]
            }
            delta @ (AiStreamDelta::ThinkingDelta(_)
            | AiStreamDelta::ThinkingDeltaWithMetadata { .. }
            | AiStreamDelta::ReasoningSummaryDelta { .. })
                if self.projects_thinking(output_index) =>
            {
                if self.pre_text_protected_previews.contains_key(&output_index)
                    || !self.openai_compatible
                    || !self.post_text_started
                {
                    self.begin_protected_thinking(output_index);
                    return self.project_protected_delta(output_index, delta);
                }
                let (carrier, text) = match delta {
                    AiStreamDelta::ThinkingDelta(text) => (PreviewCarrier::Unindexed, text),
                    AiStreamDelta::ThinkingDeltaWithMetadata {
                        text,
                        output_index,
                        content_index,
                        ..
                    } => (
                        PreviewCarrier::Indexed {
                            output_index,
                            content_index,
                            summary: false,
                        },
                        text,
                    ),
                    AiStreamDelta::ReasoningSummaryDelta {
                        text,
                        output_index,
                        content_index,
                        ..
                    } => (
                        PreviewCarrier::Indexed {
                            output_index,
                            content_index,
                            summary: true,
                        },
                        text,
                    ),
                    _ => unreachable!(),
                };
                self.project_thinking_delta(output_index, carrier, text)
            }
            delta @ (AiStreamDelta::ThinkingDelta(_)
            | AiStreamDelta::ThinkingDeltaWithMetadata { .. }
            | AiStreamDelta::ReasoningSummaryDelta { .. }) => {
                self.native_thinking_seen = true;
                self.native_thinking_index = Some(output_index);
                vec![delta]
            }
            AiStreamDelta::ThinkingSignature(_) if self.needs_thinking_marker => Vec::new(),
            other => vec![other],
        }
    }

    pub(super) fn begin_protected_thinking(&mut self, output_index: usize) {
        if self.projects_thinking(output_index)
            && (!self.openai_compatible || !self.post_text_started)
        {
            self.pre_text_protected_previews
                .entry(output_index)
                .or_insert_with(|| LiveProtectedPreview {
                    marker: crate::history_marker::reserve_thinking_marker(),
                    post_text: self.post_text_started,
                    carrier: None,
                    ordinal: 0,
                    canonical_text: String::new(),
                    pending_private_prefix: String::new(),
                });
        }
    }

    pub(super) fn project_protected_delta(
        &mut self,
        output_index: usize,
        delta: AiStreamDelta,
    ) -> Vec<AiStreamDelta> {
        if !self.projects_thinking(output_index) {
            return vec![delta];
        }
        if self.openai_compatible
            && self.post_text_started
            && !self.pre_text_protected_previews.contains_key(&output_index)
        {
            return self.project_delta(output_index, delta);
        }
        let hidden_carrier = self.uses_hidden_carrier();
        let preview = self
            .pre_text_protected_previews
            .get_mut(&output_index)
            .expect("protected Thinking start precedes its public deltas");
        let (carrier, text, obfuscation) = match delta {
            AiStreamDelta::ThinkingDelta(text) => (ProtectedPreviewCarrier::Unindexed, text, None),
            AiStreamDelta::ThinkingDeltaWithMetadata {
                text,
                obfuscation,
                output_index,
                content_index,
            } => (
                ProtectedPreviewCarrier::Thinking {
                    output_index,
                    content_index,
                },
                text,
                obfuscation,
            ),
            AiStreamDelta::ReasoningSummaryDelta {
                text,
                obfuscation,
                output_index,
                content_index,
            } => (
                ProtectedPreviewCarrier::Summary {
                    output_index,
                    content_index,
                },
                text,
                obfuscation,
            ),
            other => return vec![other],
        };
        if text.is_empty() {
            return Vec::new();
        }
        preview.canonical_text.push_str(&text);
        if hidden_carrier {
            // Open Responses / Anthropic / Gemini carry the History Marker in a hidden
            // protocol metadata slot; readable thinking text stays completely delimiter-free.
            preview.carrier = Some(carrier);
            return vec![carrier.delta(text, obfuscation)];
        }
        let mut projected = Vec::with_capacity(2);
        if let Some(previous) = preview.carrier
            && previous != carrier
        {
            let flushed = preview.flush_escaped();
            projected.push(previous.delta(
                format!("{flushed}\n\n{}", render_badge_thinking_end()),
                None,
            ));
            preview.ordinal += 1;
        }
        let escaped = preview.escape_chunk(&text);
        let emitted = if preview.carrier == Some(carrier) {
            escaped
        } else {
            format!(
                "{}\n\n{escaped}",
                render_badge_thinking_start(&preview.marker.reference, preview.ordinal)
            )
        };
        preview.carrier = Some(carrier);
        if !emitted.is_empty() {
            projected.push(carrier.delta(emitted, obfuscation));
        }
        projected
    }

    fn project_thinking_delta(
        &mut self,
        output_index: usize,
        carrier: PreviewCarrier,
        text: String,
    ) -> Vec<AiStreamDelta> {
        if text.is_empty() {
            return Vec::new();
        }
        let preview = self.live_previews.entry(output_index).or_insert_with(|| {
            let marker = crate::history_marker::reserve_thinking_marker();
            LiveThinkingPreview {
                encoder: QuotedThinkingPreviewEncoder::new(marker.reference.clone()),
                marker,
                carrier,
                canonical_text: String::new(),
            }
        });
        let new_part = preview.carrier != carrier;
        preview.carrier = carrier;
        preview.canonical_text.push_str(&text);
        let projected = if new_part {
            let mut projected = preview.encoder.push("\n\n");
            projected.push_str(&preview.encoder.push(&text));
            projected
        } else {
            preview.encoder.push(&text)
        };
        (!projected.is_empty())
            .then(|| carrier.text_delta(projected))
            .into_iter()
            .collect()
    }

    pub(super) fn reserved_thinking_marker(&self, output_index: usize) -> Option<&HistoryMarker> {
        self.live_previews
            .get(&output_index)
            .map(|preview| &preview.marker)
            .or_else(|| {
                self.pre_text_protected_previews
                    .get(&output_index)
                    .map(|preview| &preview.marker)
            })
    }

    pub(super) fn thinking_preview_started(&self, output_index: usize) -> bool {
        self.live_previews.contains_key(&output_index)
            || self
                .pre_text_protected_previews
                .get(&output_index)
                .is_some_and(|preview| preview.carrier.is_some())
    }

    pub(super) fn synthetic_thinking_item(&self, output_index: usize) -> Option<AiItem> {
        self.live_previews
            .get(&output_index)
            .map(|preview| AiItem::thinking(preview.canonical_text.clone(), None))
            .or_else(|| {
                self.pre_text_protected_previews
                    .get(&output_index)
                    .map(|preview| AiItem::thinking(preview.canonical_text.clone(), None))
            })
    }

    pub(super) fn close_thinking_preview(&mut self, output_index: usize) -> Vec<AiStreamDelta> {
        if let Some(preview) = self.live_previews.remove(&output_index) {
            return vec![preview.carrier.text_delta(preview.encoder.finish())];
        }
        let hidden_carrier = self.uses_hidden_carrier();
        self.pre_text_protected_previews
            .remove(&output_index)
            .and_then(|mut preview| {
                if hidden_carrier {
                    return None;
                }
                preview.carrier.map(|carrier| {
                    let flushed = preview.flush_escaped();
                    carrier.delta(
                        format!("{flushed}\n\n{}", render_badge_thinking_end()),
                        None,
                    )
                })
            })
            .into_iter()
            .collect()
    }

    pub(super) fn preview_deltas(
        &self,
        output_index: usize,
        block: &ContentBlock,
        marker: &HistoryMarker,
    ) -> Vec<AiStreamDelta> {
        let visible = if self.uses_hidden_carrier() {
            self.clean_protected_block(block)
        } else {
            self.badge_protected_block(block, marker)
        };
        let Some(visible) = visible else {
            return Vec::new();
        };
        match visible {
            ContentBlock::Thinking { thinking, .. } => {
                vec![AiStreamDelta::ThinkingDelta(thinking)]
            }
            ContentBlock::Reasoning {
                summary, content, ..
            } => summary
                .into_iter()
                .enumerate()
                .map(
                    |(content_index, text)| AiStreamDelta::ReasoningSummaryDelta {
                        text,
                        obfuscation: None,
                        output_index: Some(output_index),
                        content_index: Some(content_index),
                    },
                )
                .chain(
                    content
                        .into_iter()
                        .enumerate()
                        .map(
                            |(content_index, text)| AiStreamDelta::ThinkingDeltaWithMetadata {
                                text,
                                obfuscation: None,
                                output_index: Some(output_index),
                                content_index: Some(content_index),
                            },
                        ),
                )
                .collect(),
            other => unreachable!("protected preview remains Thinking: {other:?}"),
        }
    }

    fn clean_protected_block(&self, block: &ContentBlock) -> Option<ContentBlock> {
        let visible = match block {
            ContentBlock::Thinking { thinking, .. } => {
                if thinking.is_empty() {
                    return None;
                }
                ContentBlock::Thinking {
                    thinking: thinking.clone(),
                    signature: None,
                }
            }
            ContentBlock::Reasoning {
                summary, content, ..
            } => {
                if summary.iter().chain(content).all(|part| part.is_empty()) {
                    return None;
                }
                ContentBlock::Reasoning {
                    summary: summary.clone(),
                    content: content.clone(),
                    encrypted_content: None,
                }
            }
            ContentBlock::RedactedThinking { .. } => return None,
            other => other.clone(),
        };
        Some(visible)
    }

    fn badge_protected_block(
        &self,
        block: &ContentBlock,
        marker: &HistoryMarker,
    ) -> Option<ContentBlock> {
        let mut visible = self.clean_protected_block(block)?;
        render_badge_preview_spans(&mut visible, marker);
        Some(visible)
    }

    fn responses_thinking_carrier(&self, block: &ContentBlock, marker: &HistoryMarker) -> AiItem {
        let (mut summary, mut content) = match self.clean_protected_block(block) {
            Some(ContentBlock::Reasoning {
                summary, content, ..
            }) => (summary, content),
            Some(ContentBlock::Thinking { thinking, .. }) => (
                Vec::new(),
                if thinking.is_empty() {
                    Vec::new()
                } else {
                    vec![thinking]
                },
            ),
            None => (Vec::new(), Vec::new()),
            _ => unreachable!("Thinking projection uses a native reasoning carrier"),
        };
        // Empty preview parts emit no live bytes. Their authoritative boundaries
        // remain in the marker payload rather than creating unary-only carriers.
        summary.retain(|part| !part.is_empty());
        content.retain(|part| !part.is_empty());
        // The Marker belongs to this synthetic block and rides in the opaque slot that
        // stateless clients return verbatim; the readable preview stays display-only.
        AiItem::reasoning(
            summary,
            content,
            Some(render_history_marker_token(&marker.reference)),
        )
    }

    fn signature_thinking_carrier(&self, block: &ContentBlock, marker: &HistoryMarker) -> AiItem {
        let thinking = public_thinking_text(block).unwrap_or_default();
        AiItem::thinking(thinking, Some(encode_signature_marker(&marker.reference)))
    }

    pub(super) fn post_text_preview(
        &self,
        block: &ContentBlock,
        marker: &HistoryMarker,
    ) -> Option<AiItem> {
        public_thinking_text(block)
            .map(|text| AiItem::output_text(render_quoted_preview(&marker.reference, &text)))
    }
}

fn is_thinking(block: &ContentBlock) -> bool {
    matches!(
        block,
        ContentBlock::Thinking { .. }
            | ContentBlock::Reasoning { .. }
            | ContentBlock::RedactedThinking { .. }
    )
}

fn is_thinking_item(item: &AiItem) -> bool {
    match &item.content {
        MessageContent::Blocks(blocks) => blocks.iter().any(is_thinking),
        MessageContent::Text(_) => false,
    }
}

fn public_thinking_text(block: &ContentBlock) -> Option<String> {
    match block {
        ContentBlock::Thinking { thinking, .. } => (!thinking.is_empty()).then(|| thinking.clone()),
        ContentBlock::Reasoning {
            summary, content, ..
        } => {
            let text = summary
                .iter()
                .chain(content)
                .filter(|text| !text.is_empty())
                .map(String::as_str)
                .collect::<Vec<_>>()
                .join("\n\n");
            (!text.is_empty()).then_some(text)
        }
        ContentBlock::RedactedThinking { .. } => None,
        _ => None,
    }
}

fn render_badge_preview_spans(block: &mut ContentBlock, marker: &HistoryMarker) {
    match block {
        ContentBlock::Thinking { thinking, .. } => {
            if !thinking.is_empty() {
                let escaped = escape_private_syntax(thinking);
                *thinking =
                    render_badge_thinking_span(&marker.reference, 0, &format!("\n\n{escaped}\n\n"));
            }
        }
        ContentBlock::Reasoning {
            summary, content, ..
        } => {
            for (ordinal, text) in summary
                .iter_mut()
                .chain(content)
                .filter(|text| !text.is_empty())
                .enumerate()
            {
                let escaped = escape_private_syntax(text);
                *text = render_badge_thinking_span(
                    &marker.reference,
                    ordinal,
                    &format!("\n\n{escaped}\n\n"),
                );
            }
        }
        _ => unreachable!("protected Thinking preview remains a reasoning block"),
    }
}

fn render_quoted_preview(reference: &str, text: &str) -> String {
    let mut encoder = QuotedThinkingPreviewEncoder::new(reference.to_owned());
    let mut rendered = encoder.push(text);
    rendered.push_str(&encoder.finish());
    rendered
}

const ESCAPED_PRIVATE_PREFIXES: &[&str] = &[
    HISTORY_MARKER_PREFIX,
    STRAVIA_THINKING_MD_PREFIX,
    STRAVIA_TEXT_MD_PREFIX,
    STRAVIA_TAG_MD_END,
    "<!-- /Stravia",
    STRAVIA_HISTORY_REF_BADGE_PREFIX,
    STRAVIA_THINKING_BADGE_PREFIX,
    STRAVIA_TAG_BADGE_END,
    LEGACY_HISTORY_MARKER_PREFIX,
    PROJECTION_DELIMITER_PREFIX,
];

fn private_prefix_lookbehind(text: &str) -> usize {
    ESCAPED_PRIVATE_PREFIXES
        .iter()
        .flat_map(|prefix| {
            (1..prefix.len()).filter(move |&length| {
                prefix.is_char_boundary(length) && text.ends_with(&prefix[..length])
            })
        })
        .max()
        .unwrap_or(0)
}

fn escape_private_syntax(text: &str) -> String {
    text.replace(HISTORY_MARKER_PREFIX, "&lt;!-- Stravia Ref · ")
        .replace(STRAVIA_THINKING_MD_PREFIX, "&lt;!-- Stravia Thinking · ")
        .replace(STRAVIA_TEXT_MD_PREFIX, "&lt;!-- Stravia Text · ")
        .replace("<!-- /Stravia", "&lt;!-- /Stravia")
        .replace(STRAVIA_HISTORY_REF_BADGE_PREFIX, "[ Stravia · Ref · ")
        .replace(STRAVIA_THINKING_BADGE_PREFIX, "[ Stravia · Thinking · ")
        .replace(STRAVIA_TAG_BADGE_END, "[/ Stravia]")
        .replace(LEGACY_HISTORY_MARKER_PREFIX, "&lt;!--sh:")
        .replace(PROJECTION_DELIMITER_PREFIX, "&lt;!--sp:")
}

#[cfg(test)]
async fn projection_session_fixture(
    principal_id: &str,
) -> (
    ClientProjectionSession,
    Arc<dyn HistoryMarkerStore>,
    Principal,
) {
    let pool = crate::test_support::migrated_sqlite_pool_unleased()
        .await
        .expect("SQLite pool");
    let store: Arc<dyn HistoryMarkerStore> =
        Arc::new(crate::history_marker::SqlHistoryMarkerStore::sqlite(pool));
    let principal = Principal::new(principal_id);
    (
        ClientProjectionSession::new(
            Arc::clone(&store),
            principal.clone(),
            OPENAI_COMPATIBLE_CHAT_COMPLETIONS_V1,
        ),
        store,
        principal,
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::history_marker::HistoryMarkerKind;
    use stravia_runtime_contract::protocol::ids::{
        ANTHROPIC_MESSAGES_2023_06_01, GOOGLE_GEMINI_GENERATE_CONTENT_V1BETA,
        OPEN_RESPONSES_2026_04_24,
    };
    use stravia_runtime_contract::thinking_provenance::{ThinkingProvenance, ThinkingSource};

    fn replay_source(
        protocol: impl Into<stravia_runtime_contract::protocol::ids::ProtocolIdentity>,
        model: &str,
    ) -> ThinkingSource {
        let protocol = protocol.into();
        ThinkingSource {
            namespace: format!("issuer-{protocol}-{model}"),
            actual_model: model.into(),
            target_id: "actual-provider".into(),
            authority: Some(format!("authority-{protocol}-{model}")),
            protocol: Some(protocol),
            issued: Vec::new(),
        }
    }

    fn protected_leg(session: &mut ClientProjectionSession, source: ThinkingSource) {
        session.begin_model_leg(
            ThinkingCarrierFacts {
                indexed: false,
                may_be_protected: true,
                stream_unprotected_summaries: false,
            },
            Vec::new(),
            Some(source),
        );
    }

    #[tokio::test]
    async fn responses_plugin_bare_thinking_keeps_one_carrier_through_tool_handoff() {
        use serde_json::json;
        use stravia_protocol_codec::codec::open_responses::{
            decoder::ResponsesDecoder, stream::ResponsesStreamFormatter,
        };
        let (_, store, principal) = projection_session_fixture("plugin-bare-owner").await;
        let mut session = ClientProjectionSession::new(
            Arc::clone(&store),
            principal.clone(),
            OPEN_RESPONSES_2026_04_24,
        );
        // The plugin/default facts permit indexed and protected items; they do
        // not describe the identity of this particular bare stream carrier.
        session.begin_model_leg(
            ThinkingCarrierFacts {
                indexed: true,
                may_be_protected: true,
                stream_unprotected_summaries: false,
            },
            Vec::new(),
            Some(replay_source(ANTHROPIC_MESSAGES_2023_06_01, "plugin")),
        );
        let call = stravia_runtime_contract::protocol::ir::ToolCall {
            id: "call-read".into(),
            name: "read".into(),
            arguments: "{}".into(),
            format: Default::default(),
        };
        let mut formatter = ResponsesStreamFormatter::new();
        let mut events = formatter.format_deltas(&[AiStreamDelta::MessageStart {
            id: "plugin".into(),
            model: "model".into(),
        }]);
        for (step, deltas) in [
            vec![AiStreamDelta::ThinkingDelta("Inspect the file.".into())],
            vec![
                AiStreamDelta::ToolCallStart {
                    index: 1,
                    id: call.id.to_string(),
                    name: call.name.clone(),
                    format: Default::default(),
                },
                AiStreamDelta::ToolCallComplete {
                    index: 1,
                    tool_call: call,
                },
            ],
        ]
        .into_iter()
        .enumerate()
        {
            for batch in session.project_live_deltas(deltas, false).await.unwrap() {
                events.extend(formatter.format_deltas(batch.deltas()));
                session
                    .report_delivery(batch, ProjectionDelivery::Sent)
                    .await
                    .unwrap();
            }
            if step == 0 {
                assert!(
                    events.iter().any(|event| {
                        event.event.as_deref() == Some("response.reasoning_text.delta")
                            && event.data.contains("Inspect the file.")
                    }),
                    "the preview streams before the tool handoff",
                );
            }
        }
        events.extend(formatter.format_deltas(&[AiStreamDelta::Done {
            stop_reason: "tool_calls".into(),
        }]));
        let reasoning_events = |kind: &str| {
            events
                .iter()
                .filter(|event| event.event.as_deref() == Some(kind))
                .map(|event| serde_json::from_str::<serde_json::Value>(&event.data).unwrap())
                .filter(|event| event["item"]["type"] == "reasoning")
                .collect::<Vec<_>>()
        };
        let added = reasoning_events("response.output_item.added");
        let done = reasoning_events("response.output_item.done");
        assert_eq!(added.len(), 1);
        assert_eq!(done.len(), 1);
        assert_eq!(added[0]["item"]["id"], done[0]["item"]["id"]);
        let terminal = events
            .iter()
            .find(|event| event.event.as_deref() == Some("response.completed"))
            .map(|event| serde_json::from_str::<serde_json::Value>(&event.data).unwrap())
            .unwrap();
        let output = terminal["response"]["output"].as_array().unwrap();
        assert_eq!(output.len(), 2);
        assert_eq!(output[0], done[0]["item"]);
        let preview = output[0]["content"][0]["text"].as_str().unwrap();
        assert_eq!(preview, "Inspect the file.");
        assert!(
            output[0]["encrypted_content"].as_str().is_some_and(
                stravia_runtime_contract::thinking_provenance::is_history_marker_token
            ),
            "Responses reasoning carrier must carry the hidden marker token: {:?}",
            output[0]
        );
        let mut replay = ResponsesDecoder
            .decode_request(json!({"model": "model", "input": output}))
            .unwrap();
        assert_eq!(
            crate::history_marker::history_marker_references(&replay.items).len(),
            1,
        );
        crate::history_marker::resolve_request_markers(store.as_ref(), &principal, &mut replay)
            .await
            .unwrap();
        assert_eq!(
            replay.items[0].thinking_ref().unwrap().0,
            "Inspect the file."
        );
        assert_eq!(replay.items[1].function_call_ref().unwrap().name, "read");
    }

    #[tokio::test]
    async fn responses_synthetic_carriers_preserve_independent_items_and_parts() {
        use serde_json::json;
        use stravia_protocol_codec::codec::open_responses::{
            decoder::ResponsesDecoder, formatter::ResponsesResponseFormatter,
            stream::ResponsesStreamFormatter,
        };
        let (_, store, principal) = projection_session_fixture("independent-responses-owner").await;
        let mut session = ClientProjectionSession::new(
            Arc::clone(&store),
            principal.clone(),
            OPEN_RESPONSES_2026_04_24,
        );
        session.begin_model_leg(
            ThinkingCarrierFacts {
                indexed: true,
                may_be_protected: true,
                stream_unprotected_summaries: false,
            },
            Vec::new(),
            Some(replay_source(ANTHROPIC_MESSAGES_2023_06_01, "source-model")),
        );
        let originals = vec![
            AiItem::reasoning(
                vec!["summary A".into(), String::new(), "summary B".into()],
                vec!["content A".into(), String::new(), "content B".into()],
                Some("cipher A".into()),
            ),
            AiItem::reasoning(
                vec!["independent summary".into()],
                Vec::new(),
                Some("cipher B".into()),
            ),
        ];
        let mut formatter = ResponsesStreamFormatter::new();
        let mut events = formatter.format_deltas(&[AiStreamDelta::MessageStart {
            id: "independent".into(),
            model: "model".into(),
        }]);
        for (index, original) in originals.iter().enumerate() {
            let (summary, content, _) = original.reasoning_ref().unwrap();
            let mut deltas = vec![AiStreamDelta::ProtectedThinkingStart { index }];
            deltas.extend(summary.iter().enumerate().map(|(content_index, text)| {
                AiStreamDelta::ReasoningSummaryDelta {
                    text: text.clone(),
                    obfuscation: None,
                    output_index: Some(index),
                    content_index: Some(content_index),
                }
            }));
            deltas.extend(content.iter().enumerate().map(|(content_index, text)| {
                AiStreamDelta::ThinkingDeltaWithMetadata {
                    text: text.clone(),
                    obfuscation: None,
                    output_index: Some(index),
                    content_index: Some(content_index),
                }
            }));
            deltas.push(AiStreamDelta::ItemDone {
                index,
                item: original.clone(),
            });
            for batch in session.project_live_deltas(deltas, false).await.unwrap() {
                events.extend(formatter.format_deltas(batch.deltas()));
                session
                    .report_delivery(batch, ProjectionDelivery::Sent)
                    .await
                    .unwrap();
            }
        }
        events.extend(formatter.format_deltas(&[AiStreamDelta::Done {
            stop_reason: "stop".into(),
        }]));
        let delivered = events
            .iter()
            .find(|event| event.event.as_deref() == Some("response.completed"))
            .map(|event| {
                serde_json::from_str::<serde_json::Value>(&event.data).unwrap()["response"].clone()
            })
            .unwrap();
        let output = delivered["output"].as_array().unwrap();
        assert_eq!(output.len(), 2, "independent source blocks are not merged");
        assert_eq!(output[0]["summary"].as_array().unwrap().len(), 2);
        assert_eq!(output[0]["content"].as_array().unwrap().len(), 2);
        assert_eq!(output[1]["summary"].as_array().unwrap().len(), 1);
        let added = events
            .iter()
            .filter(|event| event.event.as_deref() == Some("response.output_item.added"))
            .map(|event| serde_json::from_str::<serde_json::Value>(&event.data).unwrap())
            .collect::<Vec<_>>();
        let done = events
            .iter()
            .filter(|event| event.event.as_deref() == Some("response.output_item.done"))
            .map(|event| serde_json::from_str::<serde_json::Value>(&event.data).unwrap())
            .collect::<Vec<_>>();
        assert_eq!(added.len(), 2);
        assert_eq!(done.len(), 2);
        assert_ne!(added[0]["item"]["id"], added[1]["item"]["id"]);
        for (index, ((added, done), output)) in added.iter().zip(&done).zip(output).enumerate() {
            assert_eq!(added["output_index"], index);
            assert_eq!(done["output_index"], index);
            assert_eq!(added["item"]["id"], done["item"]["id"]);
            assert_eq!(&done["item"], output);
            assert!(
                output["encrypted_content"].as_str().is_some_and(
                    stravia_runtime_contract::thinking_provenance::is_history_marker_token,
                ),
                "{output}"
            );
            assert!(!output.to_string().contains("cipher"), "{output}");
        }
        let mut canonical = AiResponse::new("independent", "model");
        canonical.items = originals.clone();
        let batch = session.project_staged(&mut canonical, &[]).await.unwrap();
        session
            .report_delivery(batch, ProjectionDelivery::Sent)
            .await
            .unwrap();
        let unary = ResponsesResponseFormatter.format_response(&canonical);
        let mut replay = ResponsesDecoder
            .decode_request(json!({"model": "model", "input": output}))
            .unwrap();
        let unary_replay = ResponsesDecoder
            .decode_request(json!({"model": "model", "input": unary["output"]}))
            .unwrap();
        assert!(
            stravia_runtime_contract::protocol::ir::canonical::history_items_equal(
                &replay.items,
                &unary_replay.items
            )
        );
        crate::history_marker::resolve_request_markers(store.as_ref(), &principal, &mut replay)
            .await
            .unwrap();
        assert_eq!(replay.items.len(), 2);
        for (restored, original) in replay.items.iter().zip(&originals) {
            assert_eq!(
                serde_json::to_value(&restored.content).unwrap(),
                serde_json::to_value(&original.content).unwrap()
            );
        }
    }

    #[tokio::test]
    async fn cross_protocol_protected_delivery_restores_issuer_for_all_replay_targets() {
        for (issuer, ingress, model) in [
            (
                ANTHROPIC_MESSAGES_2023_06_01,
                OPEN_RESPONSES_2026_04_24,
                "claude",
            ),
            (
                GOOGLE_GEMINI_GENERATE_CONTENT_V1BETA,
                ANTHROPIC_MESSAGES_2023_06_01,
                "gemini",
            ),
        ] {
            let (_, store, principal) = projection_session_fixture("cross-protocol-owner").await;
            let source = replay_source(issuer, model);
            let mut session =
                ClientProjectionSession::new(Arc::clone(&store), principal.clone(), ingress);
            protected_leg(&mut session, source.clone());
            let mut original = AiItem::thinking("provider thought", Some("provider-opaque".into()));
            source.stamp_item(&mut original);
            let mut response = AiResponse::new("response", model);
            response.items = vec![original.clone()];
            let batch = session
                .project_staged(&mut response, &[])
                .await
                .expect("project foreign Thinking");
            assert!(
                !serde_json::to_string(&response.items)
                    .unwrap()
                    .contains("provider-opaque"),
                "client delivery must not expose a foreign native signature"
            );
            assert_eq!(
                crate::history_marker::history_marker_references(&response.items).len(),
                1
            );
            session
                .report_delivery(batch, ProjectionDelivery::Sent)
                .await
                .expect("publish marker");
            let mut restored =
                stravia_runtime_contract::protocol::ir::AiRequest::new(model, response.items);
            crate::history_marker::resolve_request_markers(
                store.as_ref(),
                &principal,
                &mut restored,
            )
            .await
            .expect("client resubmits delivery unchanged");
            let restored_thinking = restored
                .items
                .iter()
                .filter(|item| is_thinking_item(item))
                .collect::<Vec<_>>();
            assert_eq!(
                restored_thinking.len(),
                1,
                "one block must restore exactly once"
            );
            assert_eq!(
                serde_json::to_value(&restored_thinking[0].content).unwrap(),
                serde_json::to_value(&original.content).unwrap()
            );
            assert_eq!(
                ThinkingSource::from_item(restored_thinking[0]),
                ThinkingSource::from_item(&original)
            );
            for target in [
                OPEN_RESPONSES_2026_04_24,
                ANTHROPIC_MESSAGES_2023_06_01,
                GOOGLE_GEMINI_GENERATE_CONTENT_V1BETA,
                OPENAI_COMPATIBLE_CHAT_COMPLETIONS_V1,
            ] {
                let target_source = replay_source(target, model);
                let mut replay = restored.clone();
                assert_eq!(
                    stravia_protocol_codec::transform::prepare_thinking_replay(
                        &mut replay,
                        |item, block| {
                            let provenance = target_source.provenance(item, block);
                            if target == issuer {
                                assert_eq!(provenance, ThinkingProvenance::Own);
                            } else {
                                assert_eq!(
                                    provenance,
                                    ThinkingProvenance::Foreign(source.authority.clone().unwrap())
                                );
                            }
                            provenance == ThinkingProvenance::Own
                        }
                    ),
                    target != issuer
                );
                let thoughts = replay
                    .items
                    .iter()
                    .filter_map(AiItem::thinking_ref)
                    .collect::<Vec<_>>();
                assert_eq!(
                    thoughts,
                    vec![(
                        "provider thought",
                        (target == issuer).then_some("provider-opaque")
                    )]
                );
            }
            if issuer == GOOGLE_GEMINI_GENERATE_CONTENT_V1BETA {
                let other_model = replay_source(issuer, "different-gemini");
                let mut replay = restored;
                assert!(stravia_protocol_codec::transform::prepare_thinking_replay(
                    &mut replay,
                    |item, block| {
                        assert_eq!(
                            other_model.provenance(item, block),
                            ThinkingProvenance::Foreign(source.authority.clone().unwrap())
                        );
                        false
                    }
                ));
                assert_eq!(
                    replay
                        .items
                        .iter()
                        .filter_map(AiItem::thinking_ref)
                        .collect::<Vec<_>>(),
                    vec![("provider thought", None)]
                );
            }
        }
    }

    #[tokio::test]
    async fn gemini_native_sse_late_signatures_project_and_restore_through_responses() {
        use serde_json::json;
        use stravia_protocol_codec::accumulator::StreamResponseAccumulator;
        use stravia_protocol_codec::transform::ProtocolTransform;

        let (_, store, principal) = projection_session_fixture("native-gemini-sse-owner").await;
        let source = replay_source(GOOGLE_GEMINI_GENERATE_CONTENT_V1BETA, "gemini-native-model");
        let mut session = ClientProjectionSession::new(
            Arc::clone(&store),
            principal.clone(),
            OPEN_RESPONSES_2026_04_24,
        );
        let pair = ProtocolTransform::global()
            .bind(
                OPEN_RESPONSES_2026_04_24,
                GOOGLE_GEMINI_GENERATE_CONTENT_V1BETA,
            )
            .expect("Gemini source Responses client pair");
        session.begin_model_leg(
            pair.thinking_carrier_facts(),
            Vec::new(),
            Some(source.clone()),
        );
        let (mut decoder, mut encoder) = pair.stream().expect("native stream stages").into_parts();
        let frames = [
            json!({"candidates": [{"content": {"role": "model", "parts": [{"text": "thought A", "thought": true}]}}], "modelVersion": "gemini-native-model"}),
            json!({"candidates": [{"content": {"role": "model", "parts": [{"text": " / thought B", "thought": true}]}}]}),
            json!({"candidates": [{"content": {"role": "model", "parts": [{"text": "", "thought": true, "thoughtSignature": "native-thought-signature"}]}}]}),
            json!({"candidates": [{"content": {"role": "model", "parts": [{"text": "ordinary answer"}]}}]}),
            json!({"candidates": [{"content": {"role": "model", "parts": [{"functionCall": {"id": "native-call", "name": "lookup", "args": {"value": 1}}, "thoughtSignature": "native-call-signature"}]}, "finishReason": "STOP"}]}),
        ];
        let mut accumulator = StreamResponseAccumulator::default();
        let mut events = Vec::new();
        for (frame_index, frame) in frames.into_iter().enumerate() {
            let bytes = format!("data: {frame}\n\n");
            let deltas = decoder
                .decode_chunk(bytes.as_bytes())
                .expect("decode real native Gemini SSE");
            accumulator.apply_all(&deltas);
            let batches = session
                .project_live_deltas(deltas, false)
                .await
                .unwrap_or_else(|error| {
                    panic!("native frame {frame_index} projection typed failure: {error:?}")
                });
            for batch in batches {
                events.extend(
                    encoder
                        .encode_deltas(batch.deltas())
                        .expect("encode projected Responses live delivery"),
                );
                session
                    .report_delivery(batch, ProjectionDelivery::Sent)
                    .await
                    .expect("publish delivered Thinking markers");
            }
        }
        let final_deltas = decoder.finish().expect("finish native Gemini parser");
        accumulator.apply_all(&final_deltas);
        for batch in session
            .project_live_deltas(final_deltas, true)
            .await
            .expect("complete native projection")
        {
            events.extend(
                encoder
                    .encode_deltas(batch.deltas())
                    .expect("encode Responses completion"),
            );
            session
                .report_delivery(batch, ProjectionDelivery::Sent)
                .await
                .expect("publish final markers");
        }
        let completed = events
            .iter()
            .filter(|event| event.event.as_deref() == Some("response.completed"))
            .map(|event| {
                serde_json::from_str::<serde_json::Value>(&event.data).unwrap()["response"].clone()
            })
            .collect::<Vec<_>>();
        assert_eq!(
            completed.len(),
            1,
            "native source must produce exactly one successful client terminal"
        );
        assert!(
            !events
                .iter()
                .any(|event| matches!(event.event.as_deref(), Some("error" | "response.failed")))
        );
        let output = completed[0]["output"]
            .as_array()
            .expect("Responses terminal output");
        assert!(output.iter().any(|item| item["type"] == "function_call"
            && item["call_id"] == "native-call"
            && item["name"] == "lookup"));
        let client_pair = ProtocolTransform::global()
            .bind(OPEN_RESPONSES_2026_04_24, OPEN_RESPONSES_2026_04_24)
            .expect("Responses replay pair");
        let mut replay = client_pair
            .decode_request(json!({"model": "gemini-native-model", "input": output}))
            .expect("decode genuine client terminal history");
        let live_references = crate::history_marker::history_marker_references(&replay.items);
        assert_eq!(
            live_references.len(),
            2,
            "thought and native call-signature carrier each have one marker"
        );
        crate::history_marker::resolve_request_markers(store.as_ref(), &principal, &mut replay)
            .await
            .expect("restore original native Thinking from genuine client history");
        let thinking = replay
            .items
            .iter()
            .filter_map(AiItem::thinking_ref)
            .collect::<Vec<_>>();
        assert_eq!(
            thinking,
            vec![
                ("thought A / thought B", Some("native-thought-signature")),
                ("", Some("native-call-signature"))
            ]
        );
        for item in replay
            .items
            .iter()
            .filter(|item| item.thinking_ref().is_some())
        {
            let mut stamped = item.clone();
            source.stamp_item(&mut stamped);
            assert_eq!(
                ThinkingSource::from_item(item),
                ThinkingSource::from_item(&stamped)
            );
        }
        assert!(replay.items.iter().any(|item| {
            item.function_call_ref()
                .is_some_and(|call| call.id.as_str() == "native-call" && call.name == "lookup")
        }));
        let mut canonical = accumulator.into_ai_response();
        let staged = session
            .project_staged(&mut canonical, &[])
            .await
            .expect("settle parser canonical completion");
        assert!(
            staged.references.is_empty(),
            "staged history reuses live published markers"
        );
        assert_eq!(
            crate::history_marker::history_marker_references(&canonical.items),
            live_references
        );
        let unary =
            stravia_protocol_codec::codec::open_responses::formatter::ResponsesResponseFormatter
                .format_response(&canonical);
        let live_history = client_pair
            .decode_request(json!({
                "model": "gemini-native-model", "input": output,
            }))
            .expect("live replay");
        let unary_history = client_pair
            .decode_request(json!({
                "model": "gemini-native-model", "input": unary["output"],
            }))
            .expect("unary replay");
        assert!(
            stravia_runtime_contract::protocol::ir::canonical::history_items_equal(
                &live_history.items,
                &unary_history.items,
            ),
            "actual delivered live and unary histories preserve identical synthetic block boundaries"
        );
    }

    #[tokio::test]
    async fn gemini_unsigned_thought_before_signed_call_preserves_replay_without_empty_delta() {
        use serde_json::json;
        use stravia_protocol_codec::accumulator::StreamResponseAccumulator;
        use stravia_protocol_codec::transform::ProtocolTransform;

        let (_, store, principal) =
            projection_session_fixture("gemini-unsigned-thought-signed-call").await;
        let source = replay_source(GOOGLE_GEMINI_GENERATE_CONTENT_V1BETA, "gemini-4-neon");
        let mut session = ClientProjectionSession::new(
            Arc::clone(&store),
            principal.clone(),
            OPEN_RESPONSES_2026_04_24,
        );
        let pair = ProtocolTransform::global()
            .bind(
                OPEN_RESPONSES_2026_04_24,
                GOOGLE_GEMINI_GENERATE_CONTENT_V1BETA,
            )
            .expect("Gemini source Responses client pair");
        session.begin_model_leg(
            pair.thinking_carrier_facts(),
            Vec::new(),
            Some(source.clone()),
        );
        let (mut decoder, mut encoder) = pair.stream().expect("native stream stages").into_parts();
        let frames = [
            json!({"candidates": [{"content": {"role": "model", "parts": [{"text": "I will inspect Cargo.toml", "thought": true}]}}], "modelVersion": "gemini-4-neon"}),
            json!({"candidates": [{"content": {"role": "model", "parts": [{"functionCall": {"id": "call_read", "name": "read", "args": {"path": "Cargo.toml"}}, "thoughtSignature": "native-call-signature"}]}, "finishReason": "STOP"}]}),
        ];
        let mut accumulator = StreamResponseAccumulator::default();
        let mut events = Vec::new();
        for frame in frames {
            let bytes = format!("data: {frame}\n\n");
            let deltas = decoder
                .decode_chunk(bytes.as_bytes())
                .expect("decode Gemini SSE");
            accumulator.apply_all(&deltas);
            for batch in session
                .project_live_deltas(deltas, false)
                .await
                .expect("project live Gemini deltas")
            {
                events.extend(
                    encoder
                        .encode_deltas(batch.deltas())
                        .expect("encode Responses deltas"),
                );
                session
                    .report_delivery(batch, ProjectionDelivery::Sent)
                    .await
                    .expect("publish live markers");
            }
        }
        let final_deltas = decoder.finish().expect("finish Gemini parser");
        accumulator.apply_all(&final_deltas);
        for batch in session
            .project_live_deltas(final_deltas, true)
            .await
            .expect("complete live projection")
        {
            events.extend(
                encoder
                    .encode_deltas(batch.deltas())
                    .expect("encode final deltas"),
            );
            session
                .report_delivery(batch, ProjectionDelivery::Sent)
                .await
                .expect("publish final markers");
        }

        // 不得为纯签名载体发出空字符串 response.reasoning_text.delta。
        let empty_reasoning_deltas = events
            .iter()
            .filter(|event| event.event.as_deref() == Some("response.reasoning_text.delta"))
            .filter(|event| {
                serde_json::from_str::<serde_json::Value>(&event.data)
                    .ok()
                    .and_then(|value| {
                        value
                            .get("delta")
                            .and_then(|d| d.as_str())
                            .map(str::is_empty)
                    })
                    .unwrap_or(false)
            })
            .count();
        assert_eq!(
            empty_reasoning_deltas, 0,
            "signature-only reasoning carrier must not emit empty reasoning_text.delta events"
        );

        let completed = events
            .iter()
            .find(|event| event.event.as_deref() == Some("response.completed"))
            .map(|event| {
                serde_json::from_str::<serde_json::Value>(&event.data).unwrap()["response"].clone()
            })
            .expect("Responses terminal event");
        let output = completed["output"]
            .as_array()
            .expect("Responses terminal output");

        // 文本与工具签名是不同的权威块，各自保留 Marker，避免回放时误配签名。
        let client_pair = ProtocolTransform::global()
            .bind(OPEN_RESPONSES_2026_04_24, OPEN_RESPONSES_2026_04_24)
            .expect("Responses replay pair");
        let mut replay = client_pair
            .decode_request(json!({"model": "gemini-4-neon", "input": output}))
            .expect("decode client terminal output");
        let live_references = crate::history_marker::history_marker_references(&replay.items);
        assert_eq!(
            live_references.len(),
            2,
            "thought text and the native call signature retain independent replay boundaries"
        );

        // 回放回到 Gemini 时，无签名思考与带签名的 functionCall 都必须完整还原。
        crate::history_marker::resolve_request_markers(store.as_ref(), &principal, &mut replay)
            .await
            .expect("restore thinking marker");
        let gemini_pair = ProtocolTransform::global()
            .bind(
                GOOGLE_GEMINI_GENERATE_CONTENT_V1BETA,
                GOOGLE_GEMINI_GENERATE_CONTENT_V1BETA,
            )
            .expect("Gemini pair");
        let replayed = gemini_pair
            .encode_request(replay)
            .expect("encode replay back to Gemini");
        assert_eq!(
            replayed.body["contents"][0]["parts"],
            json!([
                {"text": "I will inspect Cargo.toml", "thought": true},
                {
                    "functionCall": {
                        "id": "call_read",
                        "name": "read",
                        "args": {"path": "Cargo.toml"}
                    },
                    "thoughtSignature": "native-call-signature"
                }
            ])
        );

        // 实时流式投影与非流式 staged 投影必须产生完全一致的客户端历史结构。
        let mut canonical = accumulator.into_ai_response();
        let staged = session
            .project_staged(&mut canonical, &[])
            .await
            .expect("settle canonical response");
        assert!(staged.references.is_empty());
        assert_eq!(
            crate::history_marker::history_marker_references(&canonical.items),
            live_references
        );
        let unary =
            stravia_protocol_codec::codec::open_responses::formatter::ResponsesResponseFormatter
                .format_response(&canonical);
        let live_history = client_pair
            .decode_request(json!({"model": "gemini-4-neon", "input": output}))
            .expect("live history");
        let unary_history = client_pair
            .decode_request(json!({"model": "gemini-4-neon", "input": unary["output"]}))
            .expect("unary history");
        assert!(
            stravia_runtime_contract::protocol::ir::canonical::history_items_equal(
                &live_history.items,
                &unary_history.items,
            ),
            "live and unary projections must preserve the native signature boundaries"
        );
    }

    #[tokio::test]
    async fn late_reasoning_completion_keeps_marker_before_following_text() {
        let (mut session, store, principal) =
            projection_session_fixture("late-marker-boundary-owner").await;
        session.begin_model_leg(
            ThinkingCarrierFacts {
                indexed: true,
                may_be_protected: true,
                stream_unprotected_summaries: true,
            },
            Vec::new(),
            Some(replay_source(OPEN_RESPONSES_2026_04_24, "model")),
        );
        let before_close = session
            .project_live_deltas(
                vec![
                    AiStreamDelta::ProtectedThinkingStart { index: 0 },
                    AiStreamDelta::ReasoningSummaryDelta {
                        text: "inspect repository".into(),
                        obfuscation: None,
                        output_index: Some(0),
                        content_index: Some(0),
                    },
                    AiStreamDelta::TextDeltaWithMetadata {
                        text: "answer".into(),
                        logprobs: Vec::new(),
                        obfuscation: None,
                        output_index: Some(1),
                        content_index: Some(0),
                    },
                ],
                false,
            )
            .await
            .expect("stream public thinking while its authoritative item is open");
        let mut visible = Vec::new();
        for batch in before_close {
            assert!(
                !batch.deltas().iter().any(|delta| matches!(
                    delta,
                    AiStreamDelta::TextDelta(_) | AiStreamDelta::TextDeltaWithMetadata { .. }
                )),
                "following text must wait for the durable thinking marker"
            );
            visible.extend_from_slice(batch.deltas());
            session
                .report_delivery(batch, ProjectionDelivery::Sent)
                .await
                .unwrap();
        }
        let original = AiItem::reasoning(
            vec!["inspect repository".into()],
            Vec::new(),
            Some("opaque-reasoning".into()),
        );
        for batch in session
            .project_live_deltas(
                vec![AiStreamDelta::ItemDone {
                    index: 0,
                    item: original.clone(),
                }],
                true,
            )
            .await
            .expect("close thinking before releasing following text")
        {
            visible.extend_from_slice(batch.deltas());
            session
                .report_delivery(batch, ProjectionDelivery::Sent)
                .await
                .unwrap();
        }
        let marker_position = visible
            .iter()
            .position(|delta| match delta {
                AiStreamDelta::ThinkingDelta(text)
                | AiStreamDelta::ReasoningSummaryDelta { text, .. } => {
                    text.contains(STRAVIA_HISTORY_REF_BADGE_PREFIX)
                        || text.contains(STRAVIA_THINKING_BADGE_PREFIX)
                }
                _ => false,
            })
            .expect("marker uses the thinking carrier");
        let text_position = visible
            .iter()
            .position(|delta| {
                matches!(delta, AiStreamDelta::TextDeltaWithMetadata { text, .. } if text == "answer")
            })
            .expect("following answer is delivered");
        assert!(marker_position < text_position);
        let reasoning = text_of(&visible[..text_position]);
        assert!(!reasoning.contains("opaque-reasoning"));
        let mut replay = stravia_runtime_contract::protocol::ir::AiRequest::new(
            "model",
            vec![
                AiItem::thinking(reasoning, None),
                AiItem::output_text("answer"),
            ],
        );
        crate::history_marker::resolve_request_markers(store.as_ref(), &principal, &mut replay)
            .await
            .unwrap();
        assert_eq!(replay.items.len(), 2);
        assert_eq!(
            serde_json::to_value(&replay.items[0].content).unwrap(),
            serde_json::to_value(&original.content).unwrap()
        );
        assert_eq!(
            serde_json::to_value(&replay.items[1].content).unwrap(),
            serde_json::to_value(AiItem::output_text("answer").content).unwrap()
        );
    }

    #[tokio::test]
    async fn indexed_thinking_closes_after_text_and_tool_without_duplicate_marker() {
        for ingress in [
            OPEN_RESPONSES_2026_04_24,
            OPENAI_COMPATIBLE_CHAT_COMPLETIONS_V1,
        ] {
            let (_, store, principal) =
                projection_session_fixture("interleaved-thinking-owner").await;
            let mut session =
                ClientProjectionSession::new(Arc::clone(&store), principal.clone(), ingress);
            let source = replay_source("acme/private-inference-v7", "deepseek-model");
            session.begin_model_leg(
                ThinkingCarrierFacts {
                    indexed: true,
                    may_be_protected: true,
                    stream_unprotected_summaries: false,
                },
                Vec::new(),
                Some(source.clone()),
            );
            let original =
                AiItem::reasoning(Vec::new(), vec!["Use the addition tool.".into()], None);
            let call = stravia_runtime_contract::protocol::ir::ToolCall {
                id: "call-add".into(),
                name: "add_integers".into(),
                arguments: "{\"a\":17,\"b\":25}".into(),
                format: Default::default(),
            };
            let mut live = Vec::new();
            for deltas in [
                vec![
                    AiStreamDelta::MessageStart {
                        id: "response-bound".into(),
                        model: "logical-model".into(),
                    },
                    AiStreamDelta::ProtectedThinkingStart { index: 0 },
                    AiStreamDelta::ThinkingDeltaWithMetadata {
                        text: "Use the ".into(),
                        obfuscation: None,
                        output_index: Some(0),
                        content_index: Some(0),
                    },
                ],
                vec![
                    AiStreamDelta::TextDeltaWithMetadata {
                        text: " \n".into(),
                        logprobs: Vec::new(),
                        obfuscation: None,
                        output_index: Some(1),
                        content_index: Some(0),
                    },
                    AiStreamDelta::ThinkingDeltaWithMetadata {
                        text: "addition tool.".into(),
                        obfuscation: None,
                        output_index: Some(0),
                        content_index: Some(0),
                    },
                ],
                vec![
                    AiStreamDelta::ToolCallStart {
                        index: 2,
                        id: call.id.to_string(),
                        name: call.name.clone(),
                        format: Default::default(),
                    },
                    AiStreamDelta::ToolCallDelta {
                        index: 2,
                        arguments: call.arguments.clone(),
                    },
                ],
                vec![
                    AiStreamDelta::ItemDone {
                        index: 1,
                        item: AiItem::output_text(" \n"),
                    },
                    AiStreamDelta::ItemDone {
                        index: 0,
                        item: original.clone(),
                    },
                    AiStreamDelta::ToolCallComplete {
                        index: 2,
                        tool_call: call.clone(),
                    },
                    AiStreamDelta::ItemDone {
                        index: 2,
                        item: AiItem::function_call(call.clone()),
                    },
                ],
            ] {
                for batch in session.project_live_deltas(deltas, false).await.unwrap() {
                    live.extend_from_slice(batch.deltas());
                    session
                        .report_delivery(batch, ProjectionDelivery::Sent)
                        .await
                        .unwrap();
                }
            }
            let tokens = reasoning_tokens_of(&live);
            let signatures = signature_markers_of(&live);
            let rendered = text_of(
                &live
                    .into_iter()
                    .filter(|delta| {
                        matches!(
                            delta,
                            AiStreamDelta::ThinkingDelta(_)
                                | AiStreamDelta::ThinkingDeltaWithMetadata { .. }
                                | AiStreamDelta::ReasoningSummaryDelta { .. }
                        )
                    })
                    .collect::<Vec<_>>(),
            );
            let text_refs = crate::history_marker::history_marker_references(&[AiItem::thinking(
                &rendered, None,
            )]);
            assert_eq!(
                text_refs.len() + tokens.len() + signatures.len(),
                1,
                "{ingress}: rendered={rendered:?}, tokens={tokens:?}, signatures={signatures:?}"
            );
            assert_eq!(
                tokens.len(),
                usize::from(ingress == OPEN_RESPONSES_2026_04_24),
                "only Responses delivers the Marker as a reasoning token"
            );
            assert_eq!(
                signatures.len(),
                usize::from(matches!(
                    ingress,
                    ANTHROPIC_MESSAGES_2023_06_01 | GOOGLE_GEMINI_GENERATE_CONTENT_V1BETA
                )),
                "Anthropic and Gemini deliver the Marker as a hidden signature"
            );
            if ingress != OPENAI_COMPATIBLE_CHAT_COMPLETIONS_V1 {
                assert!(
                    !rendered.contains(STRAVIA_THINKING_BADGE_PREFIX)
                        && !rendered.contains(STRAVIA_THINKING_MD_PREFIX)
                        && !rendered.contains(PROJECTION_DELIMITER_PREFIX),
                    "hidden-carrier protocols must emit zero visible delimiters: {ingress}: {rendered}"
                );
            }
            let mut response = AiResponse::new("response-bound", "logical-model");
            response.items = vec![
                original.clone(),
                AiItem::output_text(" \n"),
                AiItem::function_call(call),
            ];
            let staged = session
                .project_staged(&mut response, &[])
                .await
                .expect("settle delayed thinking");
            session
                .report_delivery(staged, ProjectionDelivery::Sent)
                .await
                .expect("deliver settled thinking");
            let replay_item = match tokens.first() {
                Some(token) => {
                    AiItem::reasoning(Vec::new(), vec![rendered.clone()], Some(token.clone()))
                }
                None => AiItem::thinking(rendered, signatures.first().cloned()),
            };
            let mut replay = stravia_runtime_contract::protocol::ir::AiRequest::new(
                "deepseek-model",
                vec![replay_item],
            );
            crate::history_marker::resolve_request_markers(store.as_ref(), &principal, &mut replay)
                .await
                .unwrap();
            let thoughts = replay
                .items
                .iter()
                .filter(|item| is_thinking_item(item))
                .collect::<Vec<_>>();
            assert_eq!(thoughts.len(), 1);
            assert_eq!(
                serde_json::to_value(&thoughts[0].content).unwrap(),
                serde_json::to_value(&original.content).unwrap()
            );
            let mut stamped = original.clone();
            source.stamp_item(&mut stamped);
            assert_eq!(
                ThinkingSource::from_item(thoughts[0]),
                ThinkingSource::from_item(&stamped)
            );
        }
    }

    #[tokio::test]
    async fn cross_protocol_indexed_summary_restores_only_original_reasoning() {
        for ingress in [
            ANTHROPIC_MESSAGES_2023_06_01,
            GOOGLE_GEMINI_GENERATE_CONTENT_V1BETA,
        ] {
            let (_, store, principal) =
                projection_session_fixture("indexed-late-cipher-owner").await;
            let source = replay_source(OPEN_RESPONSES_2026_04_24, "responses-model");
            let mut session =
                ClientProjectionSession::new(Arc::clone(&store), principal.clone(), ingress);
            session.begin_model_leg(
                ThinkingCarrierFacts {
                    indexed: true,
                    may_be_protected: true,
                    stream_unprotected_summaries: true,
                },
                Vec::new(),
                Some(source.clone()),
            );
            let original = AiItem::reasoning(
                vec!["public summary".into()],
                Vec::new(),
                Some("late-cipher".into()),
            );
            let mut live = Vec::new();
            for batch in session
                .project_live_deltas(
                    vec![AiStreamDelta::ReasoningSummaryDelta {
                        text: "public summary".into(),
                        obfuscation: None,
                        output_index: Some(0),
                        content_index: Some(0),
                    }],
                    false,
                )
                .await
                .expect("stream summary before cipher")
            {
                live.extend_from_slice(batch.deltas());
                session
                    .report_delivery(batch, ProjectionDelivery::Sent)
                    .await
                    .expect("deliver preview");
            }
            assert!(
                text_of(&live).contains("public summary"),
                "public summary must stream immediately"
            );
            for batch in session
                .project_live_deltas(
                    vec![AiStreamDelta::ItemDone {
                        index: 0,
                        item: original.clone(),
                    }],
                    true,
                )
                .await
                .expect("close with late cipher")
            {
                live.extend_from_slice(batch.deltas());
                session
                    .report_delivery(batch, ProjectionDelivery::Sent)
                    .await
                    .expect("publish marker");
            }
            let rendered = text_of(&live);
            let signatures = signature_markers_of(&live);
            assert!(!rendered.contains("late-cipher"));
            assert_eq!(rendered, "public summary");
            assert_eq!(signatures.len(), 1, "{ingress}: {signatures:?}");
            let signature = signatures.into_iter().next();
            let mut replay = stravia_runtime_contract::protocol::ir::AiRequest::new(
                "responses-model",
                vec![AiItem::thinking(rendered.clone(), signature.clone())],
            );
            crate::history_marker::resolve_request_markers(store.as_ref(), &principal, &mut replay)
                .await
                .expect("restore live delivery");
            let thoughts = replay
                .items
                .iter()
                .filter(|item| is_thinking_item(item))
                .collect::<Vec<_>>();
            assert_eq!(
                thoughts.len(),
                1,
                "preview must not duplicate restored reasoning"
            );
            assert_eq!(
                serde_json::to_value(&thoughts[0].content).unwrap(),
                serde_json::to_value(&original.content).unwrap()
            );
            let mut stamped = original.clone();
            source.stamp_item(&mut stamped);
            assert_eq!(
                ThinkingSource::from_item(thoughts[0]),
                ThinkingSource::from_item(&stamped)
            );
            let mut response = AiResponse::new("response", "responses-model");
            response.items = vec![original];
            let batch = session
                .project_staged(&mut response, &[])
                .await
                .expect("settle indexed reasoning");
            assert!(batch.references.is_empty());
            assert_eq!(
                crate::history_marker::history_marker_references(&response.items),
                crate::history_marker::history_marker_references(&[AiItem::thinking(
                    rendered, signature
                )])
            );
        }
    }

    #[tokio::test]
    async fn same_protocol_protected_delivery_keeps_native_carrier_without_marker() {
        for protocol in [
            ANTHROPIC_MESSAGES_2023_06_01,
            GOOGLE_GEMINI_GENERATE_CONTENT_V1BETA,
        ] {
            let (_, store, principal) = projection_session_fixture("native-protected-owner").await;
            let mut session = ClientProjectionSession::new(store, principal, protocol);
            protected_leg(&mut session, replay_source(protocol, "native-model"));
            let mut response = AiResponse::new("response", "native-model");
            response.items = vec![
                AiItem::output_text("answer"),
                AiItem::thinking("native thought", Some("native-signature".into())),
            ];
            let original = response.items.clone();
            let batch = session
                .project_staged(&mut response, &[])
                .await
                .expect("native projection");
            assert_eq!(
                serde_json::to_value(&response.items).unwrap(),
                serde_json::to_value(&original).unwrap()
            );
            assert!(crate::history_marker::history_marker_references(&response.items).is_empty());
            session
                .report_delivery(batch, ProjectionDelivery::Sent)
                .await
                .expect("native delivery");
        }
    }

    #[tokio::test]
    async fn responses_cross_protocol_live_and_staged_share_one_marker_after_text() {
        let (_, store, principal) = projection_session_fixture("responses-live-owner").await;
        let source = replay_source(ANTHROPIC_MESSAGES_2023_06_01, "claude");
        let mut session = ClientProjectionSession::new(
            Arc::clone(&store),
            principal.clone(),
            OPEN_RESPONSES_2026_04_24,
        );
        protected_leg(&mut session, source.clone());
        let original = AiItem::thinking("later thought", Some("claude-signature".into()));
        let mut live = Vec::new();
        for batch in session
            .project_live_deltas(
                vec![
                    AiStreamDelta::TextDelta("answer".into()),
                    AiStreamDelta::ThinkingDelta("later thought".into()),
                    AiStreamDelta::ThinkingSignature("claude-signature".into()),
                    AiStreamDelta::ItemDone {
                        index: 1,
                        item: original.clone(),
                    },
                ],
                true,
            )
            .await
            .expect("live foreign protected Thinking")
        {
            live.extend_from_slice(batch.deltas());
            session
                .report_delivery(batch, ProjectionDelivery::Sent)
                .await
                .expect("publish live marker");
        }
        assert!(
            !live
                .iter()
                .any(|delta| matches!(delta, AiStreamDelta::ThinkingSignature(_))),
            "Responses client must not receive a Claude signature as native opaque data"
        );
        let rendered = text_of(&live);
        assert!(
            rendered.starts_with("answer"),
            "ordinary Text must retain first position"
        );
        assert!(rendered.contains("later thought"));
        let tokens = reasoning_tokens_of(&live);
        assert_eq!(tokens.len(), 1, "{live:?}");
        assert!(
            !rendered.contains(HISTORY_MARKER_PREFIX),
            "the Marker rides in encrypted_content, not readable text: {rendered}"
        );
        let mut response = AiResponse::new("response", "claude");
        response.items = vec![AiItem::output_text("answer"), original.clone()];
        let batch = session
            .project_staged(&mut response, &[])
            .await
            .expect("settle same leg");
        let live_references =
            crate::history_marker::history_marker_references(&[AiItem::reasoning(
                Vec::new(),
                Vec::new(),
                Some(tokens[0].clone()),
            )]);
        assert_eq!(
            crate::history_marker::history_marker_references(&response.items),
            live_references
        );
        assert!(
            batch.references.is_empty(),
            "settlement must reuse the published live marker"
        );
        let mut request =
            stravia_runtime_contract::protocol::ir::AiRequest::new("claude", response.items);
        crate::history_marker::resolve_request_markers(store.as_ref(), &principal, &mut request)
            .await
            .expect("restore settled client history");
        let thought = request
            .items
            .iter()
            .filter(|item| is_thinking_item(item))
            .collect::<Vec<_>>();
        assert_eq!(thought.len(), 1);
        assert_eq!(
            serde_json::to_value(&thought[0].content).unwrap(),
            serde_json::to_value(&original.content).unwrap()
        );
        let mut stamped = original.clone();
        source.stamp_item(&mut stamped);
        assert_eq!(
            ThinkingSource::from_item(thought[0]),
            ThinkingSource::from_item(&stamped)
        );
    }

    #[tokio::test]

    async fn same_batch_text_and_thinking_close_in_wire_order_and_restore_original() {
        let (mut session, store, principal) = projection_session_fixture("same-batch-owner").await;
        begin_openai_leg(&mut session);
        let original = "**first**\nsecond";
        let batches = session
            .project_live_deltas(
                vec![
                    AiStreamDelta::TextDelta("answer".into()),
                    AiStreamDelta::ThinkingDelta(original.into()),
                    AiStreamDelta::ItemDone {
                        index: 1,
                        item: AiItem::thinking(original, None),
                    },
                ],
                true,
            )
            .await
            .expect("project same-batch completion");
        let rendered = batches
            .iter()
            .map(|batch| text_of(batch.deltas()))
            .collect::<String>();
        assert!(rendered.starts_with("answer"), "{rendered}");
        assert!(rendered.contains("> **first**\n> second"), "{rendered}");
        assert_eq!(
            crate::history_marker::history_marker_references(&[AiItem::output_text(&rendered)])
                .len(),
            1,
            "{rendered}"
        );
        for batch in batches {
            session
                .report_delivery(batch, ProjectionDelivery::Sent)
                .await
                .expect("publish delivery");
        }
        let mut request = stravia_runtime_contract::protocol::ir::AiRequest::new(
            "model",
            vec![AiItem::output_text(rendered)],
        );
        crate::history_marker::resolve_request_markers(store.as_ref(), &principal, &mut request)
            .await
            .expect("restore authoritative Thinking");
        let reasoning = request
            .items
            .iter()
            .filter_map(|item| match &item.content {
                MessageContent::Blocks(blocks) => Some(blocks),
                _ => None,
            })
            .flatten()
            .filter(|block| is_thinking(block))
            .collect::<Vec<_>>();
        assert!(matches!(
            reasoning.as_slice(),
            [ContentBlock::Thinking { thinking, signature: None }] if thinking == original
        ));
    }

    #[tokio::test]
    async fn empty_deltas_and_late_signature_restore_buffered_thinking_without_layout() {
        let (mut session, store, principal) =
            projection_session_fixture("signed-batch-owner").await;
        session.begin_model_leg(
            ThinkingCarrierFacts {
                indexed: false,
                may_be_protected: true,
                stream_unprotected_summaries: false,
            },
            Vec::new(),
            None,
        );
        let batches = session
            .project_live_deltas(
                vec![
                    AiStreamDelta::ThinkingDelta(String::new()),
                    AiStreamDelta::ThinkingDelta("**first**".into()),
                    AiStreamDelta::ThinkingDelta(String::new()),
                    AiStreamDelta::ThinkingDelta("second".into()),
                    AiStreamDelta::ThinkingSignature("opaque-signature".into()),
                    AiStreamDelta::TextDelta("answer".into()),
                ],
                true,
            )
            .await
            .expect("close signed buffered Thinking");
        let rendered = batches
            .iter()
            .map(|batch| text_of(batch.deltas()))
            .collect::<String>();
        assert!(rendered.contains("**first**second"), "{rendered}");
        assert!(rendered.ends_with("answer"), "{rendered}");
        assert!(!rendered.contains("opaque-signature"), "{rendered}");
        assert_eq!(
            rendered.matches(STRAVIA_THINKING_BADGE_PREFIX).count(),
            1,
            "{rendered}"
        );
        assert_eq!(
            rendered.matches(STRAVIA_TAG_BADGE_END).count(),
            1,
            "{rendered}"
        );
        for batch in batches {
            session
                .report_delivery(batch, ProjectionDelivery::Sent)
                .await
                .expect("publish delivery");
        }
        let mut request = stravia_runtime_contract::protocol::ir::AiRequest::new(
            "model",
            vec![AiItem::thinking(rendered, None)],
        );
        crate::history_marker::resolve_request_markers(store.as_ref(), &principal, &mut request)
            .await
            .expect("restore signed original");
        let reasoning = request
            .items
            .iter()
            .filter_map(|item| match &item.content {
                MessageContent::Blocks(blocks) => Some(blocks),
                _ => None,
            })
            .flatten()
            .filter_map(|block| match block {
                ContentBlock::Thinking {
                    thinking,
                    signature: Some(signature),
                } => Some((thinking.as_str(), signature.as_str())),
                _ => None,
            })
            .collect::<Vec<_>>();
        assert_eq!(reasoning, vec![("**first**second", "opaque-signature")]);
    }

    #[tokio::test]
    async fn upload_delivery_renews_expired_grants_without_extending_old_authorization() {
        use crate::agent::upload_grant::{UPLOAD_PLACEHOLDER, UploadGrantIssuer};
        use std::sync::atomic::{AtomicI64, Ordering};

        async fn deliver(session: &mut ClientProjectionSession) -> String {
            let batches = session
                .project_live_deltas(
                    vec![AiStreamDelta::TextDelta(UPLOAD_PLACEHOLDER.into())],
                    false,
                )
                .await
                .unwrap();
            let mut text = String::new();
            for batch in batches {
                text.push_str(&text_of(batch.deltas()));
                session
                    .report_delivery(batch, ProjectionDelivery::Sent)
                    .await
                    .unwrap();
            }
            text
        }

        let directory = tempfile::tempdir().unwrap();
        let mut gateway = crate::Gateway::new(crate::config::GatewayConfig {
            data_dir: directory.path().to_path_buf(),
            ..Default::default()
        })
        .await
        .unwrap();
        let now = Arc::new(AtomicI64::new(1_800_000_000_000));
        let clock = Arc::clone(&now);
        gateway.upload_grants = Arc::new(UploadGrantIssuer::with_clock(
            &[17; 32],
            Arc::new(move || clock.load(Ordering::SeqCst)),
        ));
        let owner = gateway
            .admin()
            .create_api_key(crate::db::models::CreateApiKey {
                name: "long-upload-owner".into(),
                transparent_injection_enabled: true,
                ..Default::default()
            })
            .await
            .unwrap();
        let settings = stravia_runtime_contract::artifact::ArtifactSettings {
            client_base_url: "https://client.example/prefix".into(),
            ..Default::default()
        };
        gateway
            .admin()
            .set_setting(
                "artifact_settings",
                &serde_json::to_string(&settings).unwrap(),
            )
            .await
            .unwrap();
        let (session, _, principal) = projection_session_fixture(&owner.id).await;
        let mut session = session.with_upload_gateway(gateway.clone());
        begin_openai_leg(&mut session);
        for text in ["Vec<T>", "if x < 2", "<", "<", "div>"] {
            for batch in session
                .project_live_deltas(vec![AiStreamDelta::TextDelta(text.into())], false)
                .await
                .unwrap()
            {
                session
                    .report_delivery(batch, ProjectionDelivery::Sent)
                    .await
                    .unwrap();
            }
        }
        assert_eq!(session.upload.authorization_reads, 1);
        let first = deliver(&mut session).await;
        assert_eq!(
            gateway.upload_grants.authenticate(&first).unwrap(),
            principal
        );
        now.fetch_add(14 * 60 * 1000, Ordering::SeqCst);
        assert_eq!(deliver(&mut session).await, first);
        now.fetch_add(60 * 1000, Ordering::SeqCst);
        let renewed = deliver(&mut session).await;
        assert_ne!(renewed, first);
        assert!(gateway.upload_grants.authenticate(&first).is_err());
        assert_eq!(
            gateway.upload_grants.authenticate(&renewed).unwrap(),
            principal
        );

        let (next, _, _) = projection_session_fixture(&owner.id).await;
        let mut next = next.with_upload_gateway(gateway.clone());
        begin_openai_leg(&mut next);
        assert_ne!(deliver(&mut next).await, renewed);
        gateway
            .admin()
            .update_api_key(
                &owner.id,
                crate::db::models::UpdateApiKey {
                    transparent_injection_enabled: Some(false),
                    ..Default::default()
                },
            )
            .await
            .unwrap();
        assert_eq!(deliver(&mut session).await, UPLOAD_PLACEHOLDER);
        gateway.shutdown().await;
    }

    #[tokio::test]
    async fn upload_projection_handles_json_escaped_and_plain_text_tool_calls() {
        use crate::agent::upload_grant::{UPLOAD_PLACEHOLDER, UploadGrantIssuer};
        use stravia_runtime_contract::protocol::ir::{ToolArgumentsFormat, ToolCall};

        let directory = tempfile::tempdir().unwrap();
        let mut gateway = crate::Gateway::new(crate::config::GatewayConfig {
            data_dir: directory.path().to_path_buf(),
            ..Default::default()
        })
        .await
        .unwrap();
        gateway.upload_grants = Arc::new(UploadGrantIssuer::with_clock(
            &[19; 32],
            Arc::new(|| 1_800_000_000_000),
        ));
        let owner = gateway
            .admin()
            .create_api_key(crate::db::models::CreateApiKey {
                name: "upload-tool-format".into(),
                transparent_injection_enabled: true,
                ..Default::default()
            })
            .await
            .unwrap();
        let principal = Principal::new(owner.id.clone());
        let grant = gateway.upload_grants.issue(&principal).unwrap();
        let key = grant.key.clone();
        let mut upload = UploadProjection {
            gateway: Some(gateway.clone()),
            enabled: true,
            grant: Some(grant),
            ..Default::default()
        };

        // 1. JSON tool call with `\u003cstravia-upload-key\u003e` replaces cleanly as valid JSON.
        let mut json_item = AiItem::function_call(ToolCall {
            id: "call_json".into(),
            name: "upload".into(),
            arguments: r#"{"token":"\u003cstravia-upload-key\u003e","path":"a\\b"}"#.into(),
            format: ToolArgumentsFormat::Json,
        });
        assert!(UploadProjection::item_candidate(
            &json_item,
            UPLOAD_PLACEHOLDER
        ));
        upload.replace_item(&mut json_item, &principal).unwrap();
        let parsed: serde_json::Value =
            serde_json::from_str(&json_item.tool_calls.as_ref().unwrap()[0].arguments).unwrap();
        assert_eq!(parsed["token"], key);
        assert_eq!(parsed["path"], "a\\b");

        // 2. PlainText custom tool call keeps raw bash text intact without JSON escaping.
        let mut plain_item = AiItem::function_call(ToolCall::plain_text(
            "call_plain",
            "exec",
            format!("curl -H \"X-Key: {UPLOAD_PLACEHOLDER}\" \"\\${{p}}view.cjs\""),
        ));
        upload.replace_item(&mut plain_item, &principal).unwrap();
        assert_eq!(
            plain_item.tool_calls.as_ref().unwrap()[0].arguments,
            format!("curl -H \"X-Key: {key}\" \"\\${{p}}view.cjs\"")
        );

        // 3. ContentBlock::ToolUse inside item.content also gets replaced.
        let mut tool_use_item = AiItem {
            role: Role::Assistant,
            content: MessageContent::Blocks(vec![ContentBlock::ToolUse {
                id: "call_blk".into(),
                name: "upload".into(),
                input: serde_json::json!({ "token": UPLOAD_PLACEHOLDER }),
                cache_control: None,
            }]),
            tool_calls: None,
            tool_call_id: None,
            meta: None,
        };
        assert!(UploadProjection::item_candidate(
            &tool_use_item,
            UPLOAD_PLACEHOLDER
        ));
        upload.replace_item(&mut tool_use_item, &principal).unwrap();
        match &tool_use_item.content {
            MessageContent::Blocks(blocks) => match &blocks[0] {
                ContentBlock::ToolUse { input, .. } => assert_eq!(input["token"], key),
                other => panic!("expected ToolUse, got {other:?}"),
            },
            other => panic!("expected Blocks, got {other:?}"),
        }

        // 4. Streaming JSON tool call replaces split `\u003c` / `\u003C` placeholders across fragments.
        for (chunks, idx) in [
            (
                vec![r#"{"t":"\u00"#, r#"3cstravia-upload"#, r#"-key\u003e"}"#],
                0usize,
            ),
            (
                vec![r#"{"t":"\u003Cstravia-upload-key"#, r#"\u003E"}"#],
                1usize,
            ),
        ] {
            let mut out = String::new();
            let _ = upload
                .push(
                    AiStreamDelta::ToolCallStart {
                        index: idx,
                        id: format!("c_stream_{idx}"),
                        name: "upload".into(),
                        format: ToolArgumentsFormat::Json,
                    },
                    &principal,
                )
                .unwrap();
            for chunk in chunks {
                for delta in upload
                    .push(
                        AiStreamDelta::ToolCallDelta {
                            index: idx,
                            arguments: chunk.into(),
                        },
                        &principal,
                    )
                    .unwrap()
                {
                    if let AiStreamDelta::ToolCallDelta { arguments, .. } = delta {
                        out.push_str(&arguments);
                    }
                }
            }
            for delta in upload.flush(&principal).unwrap() {
                if let AiStreamDelta::ToolCallDelta { arguments, .. } = delta {
                    out.push_str(&arguments);
                }
            }
            let parsed: serde_json::Value = serde_json::from_str(&out).unwrap();
            assert_eq!(parsed["t"], key);
        }

        // 5. Streaming PlainText tool call leaves literal `\u003cstravia-upload-key\u003e` untouched.
        let mut plain_out = String::new();
        let _ = upload
            .push(
                AiStreamDelta::ToolCallStart {
                    index: 2,
                    id: "c_plain_stream".into(),
                    name: "exec".into(),
                    format: ToolArgumentsFormat::PlainText,
                },
                &principal,
            )
            .unwrap();
        for chunk in [r#"echo \u003cstravia-upload"#, r#"-key\u003e"#] {
            for delta in upload
                .push(
                    AiStreamDelta::ToolCallDelta {
                        index: 2,
                        arguments: chunk.into(),
                    },
                    &principal,
                )
                .unwrap()
            {
                if let AiStreamDelta::ToolCallDelta { arguments, .. } = delta {
                    plain_out.push_str(&arguments);
                }
            }
        }
        for delta in upload.flush(&principal).unwrap() {
            if let AiStreamDelta::ToolCallDelta { arguments, .. } = delta {
                plain_out.push_str(&arguments);
            }
        }
        assert_eq!(plain_out, r#"echo \u003cstravia-upload-key\u003e"#);

        gateway.shutdown().await;
    }

    fn marker(reference: &str, kind: HistoryMarkerKind) -> HistoryMarker {
        HistoryMarker {
            reference: reference.into(),
            kind,
            activity: "Preserving protected reasoning".into(),
        }
    }

    fn begin_openai_leg(session: &mut ClientProjectionSession) {
        session.begin_model_leg(
            ThinkingCarrierFacts {
                indexed: false,
                may_be_protected: false,
                stream_unprotected_summaries: false,
            },
            Vec::new(),
            None,
        );
    }

    #[tokio::test]
    async fn unsigned_scalar_thinking_round_trips_natively_and_remains_client_editable() {
        use serde_json::json;
        use stravia_protocol_codec::transform::ProtocolTransform;

        for original in ["  first\nsecond\n", " \t\n"] {
            for ingress in [
                OPENAI_COMPATIBLE_CHAT_COMPLETIONS_V1,
                ANTHROPIC_MESSAGES_2023_06_01,
                GOOGLE_GEMINI_GENERATE_CONTENT_V1BETA,
                OPEN_RESPONSES_2026_04_24,
            ] {
                let (_, store, principal) = projection_session_fixture("native-scalar-owner").await;
                let mut session =
                    ClientProjectionSession::new(Arc::clone(&store), principal.clone(), ingress);
                let pair = ProtocolTransform::global()
                    .bind(ingress, OPENAI_COMPATIBLE_CHAT_COMPLETIONS_V1)
                    .unwrap();
                session.begin_model_leg(
                    pair.thinking_carrier_facts(),
                    Vec::new(),
                    Some(replay_source(
                        OPENAI_COMPATIBLE_CHAT_COMPLETIONS_V1,
                        "model",
                    )),
                );
                let (first, second) = original.split_at(original.len() / 2);
                let mut live = Vec::new();
                for delta in [
                    AiStreamDelta::ThinkingDelta(first.into()),
                    AiStreamDelta::ThinkingDelta(second.into()),
                    AiStreamDelta::ItemDone {
                        index: 0,
                        item: AiItem::thinking(original, None),
                    },
                    AiStreamDelta::TextDelta("answer".into()),
                ] {
                    for batch in session
                        .project_live_deltas(vec![delta], false)
                        .await
                        .unwrap()
                    {
                        assert!(batch.references.is_empty());
                        live.extend_from_slice(batch.deltas());
                        session
                            .report_delivery(batch, ProjectionDelivery::Sent)
                            .await
                            .unwrap();
                    }
                }
                let thinking = live
                    .iter()
                    .filter_map(|delta| match delta {
                        AiStreamDelta::ThinkingDelta(text) => Some(text.as_str()),
                        _ => None,
                    })
                    .collect::<String>();
                assert_eq!(thinking, original, "{ingress}");

                let mut response = AiResponse::new("native-response", "model");
                response.items = vec![
                    AiItem::thinking(original, None),
                    AiItem::output_text("answer"),
                ];
                let staged = session.project_staged(&mut response, &[]).await.unwrap();
                assert!(staged.references.is_empty());
                assert!(
                    crate::history_marker::history_marker_references(&response.items).is_empty()
                );
                let wire = pair.encode_response(&response).unwrap();
                let edited = serde_json::from_str::<serde_json::Value>(
                    &wire.to_string().replace("first", "client-edited"),
                )
                .unwrap();
                let request = if ingress == OPENAI_COMPATIBLE_CHAT_COMPLETIONS_V1 {
                    json!({"model":"model", "messages":[edited["choices"][0]["message"].clone()]})
                } else if ingress == ANTHROPIC_MESSAGES_2023_06_01 {
                    json!({"model":"model", "max_tokens":64, "messages":[{"role":"assistant", "content":edited["content"]}]})
                } else if ingress == GOOGLE_GEMINI_GENERATE_CONTENT_V1BETA {
                    json!({"contents":[edited["candidates"][0]["content"].clone()]})
                } else {
                    json!({"model":"model", "input":edited["output"]})
                };
                let mut replay = pair.decode_request(request).unwrap();
                crate::history_marker::resolve_request_markers(
                    store.as_ref(),
                    &principal,
                    &mut replay,
                )
                .await
                .unwrap();
                let replayed = replay
                    .items
                    .iter()
                    .flat_map(|item| match &item.content {
                        MessageContent::Blocks(blocks) => blocks.as_slice(),
                        MessageContent::Text(_) => &[],
                    })
                    .filter_map(public_thinking_text)
                    .collect::<String>();
                assert_eq!(
                    replayed,
                    original.replace("first", "client-edited"),
                    "{ingress}"
                );
            }
        }
    }

    #[tokio::test]
    async fn independent_pre_text_thinking_blocks_keep_their_replay_boundaries() {
        let (mut session, store, principal) =
            projection_session_fixture("native-boundary-owner").await;
        begin_openai_leg(&mut session);
        let mut live = Vec::new();
        for (index, text) in [(0, "first"), (1, "second")] {
            for delta in [
                AiStreamDelta::ThinkingDelta(text.into()),
                AiStreamDelta::ItemDone {
                    index,
                    item: AiItem::thinking(text, None),
                },
            ] {
                for batch in session
                    .project_live_deltas(vec![delta], false)
                    .await
                    .unwrap()
                {
                    live.extend_from_slice(batch.deltas());
                    session
                        .report_delivery(batch, ProjectionDelivery::Sent)
                        .await
                        .unwrap();
                }
            }
        }
        let mut response = AiResponse::new("response", "model");
        response.items = vec![
            AiItem::thinking("first", None),
            AiItem::thinking("second", None),
        ];
        let staged = session.project_staged(&mut response, &[]).await.unwrap();
        assert!(
            staged.references.is_empty(),
            "staged output reuses the delivered projection"
        );
        assert_eq!(
            crate::history_marker::history_marker_references(&response.items).len(),
            1
        );
        let mut replay = stravia_runtime_contract::protocol::ir::AiRequest::new(
            "model",
            vec![AiItem::thinking(text_of(&live), None)],
        );
        crate::history_marker::resolve_request_markers(store.as_ref(), &principal, &mut replay)
            .await
            .unwrap();
        assert_eq!(
            replay
                .items
                .iter()
                .filter_map(|item| item.thinking_ref().map(|(text, _)| text))
                .collect::<Vec<_>>(),
            vec!["first", "second"]
        );
    }

    #[tokio::test]
    async fn native_then_projected_thinking_keeps_marker_before_following_text() {
        let (mut session, _, _) = projection_session_fixture("native-marker-order-owner").await;
        begin_openai_leg(&mut session);
        let mut visible = Vec::new();
        for batch in session
            .project_live_deltas(
                vec![
                    AiStreamDelta::ThinkingDelta("native".into()),
                    AiStreamDelta::ItemDone {
                        index: 0,
                        item: AiItem::thinking("native", None),
                    },
                ],
                false,
            )
            .await
            .unwrap()
        {
            visible.extend_from_slice(batch.deltas());
            session
                .report_delivery(batch, ProjectionDelivery::Sent)
                .await
                .unwrap();
        }
        assert_eq!(text_of(&visible), "native");
        for batch in session
            .project_live_deltas(
                vec![
                    AiStreamDelta::ThinkingDelta("projected".into()),
                    AiStreamDelta::TextDelta("answer".into()),
                    AiStreamDelta::ItemDone {
                        index: 1,
                        item: AiItem::thinking("projected", None),
                    },
                ],
                true,
            )
            .await
            .unwrap()
        {
            visible.extend_from_slice(batch.deltas());
            session
                .report_delivery(batch, ProjectionDelivery::Sent)
                .await
                .unwrap();
        }
        let delivered = text_of(&visible);
        let marker = delivered
            .find(STRAVIA_THINKING_BADGE_PREFIX)
            .or_else(|| delivered.find(STRAVIA_HISTORY_REF_BADGE_PREFIX))
            .or_else(|| delivered.find(HISTORY_MARKER_PREFIX))
            .expect("projected marker");
        let answer = delivered.find("answer").expect("following text");
        assert!(
            marker < answer,
            "projected marker must precede following text"
        );
    }

    fn text_of(deltas: &[AiStreamDelta]) -> String {
        deltas
            .iter()
            .filter_map(|delta| match delta {
                AiStreamDelta::TextDelta(text)
                | AiStreamDelta::ThinkingDelta(text)
                | AiStreamDelta::TextDeltaWithMetadata { text, .. }
                | AiStreamDelta::ThinkingDeltaWithMetadata { text, .. }
                | AiStreamDelta::ReasoningSummaryDelta { text, .. } => Some(text.as_str()),
                _ => None,
            })
            .collect()
    }

    /// Marker tokens Responses clients receive in `encrypted_content`, in delivery order.
    fn reasoning_tokens_of(deltas: &[AiStreamDelta]) -> Vec<String> {
        deltas
            .iter()
            .filter_map(|delta| match delta {
                AiStreamDelta::ItemDone { item, .. } => item
                    .reasoning_ref()
                    .and_then(|(_, _, token)| token)
                    .filter(|token| {
                        stravia_runtime_contract::thinking_provenance::is_history_marker_token(
                            token,
                        )
                    })
                    .map(str::to_owned),
                _ => None,
            })
            .collect()
    }

    /// Signature markers Anthropic/Gemini clients receive in `thinking.signature` / `thoughtSignature`.
    fn signature_markers_of(deltas: &[AiStreamDelta]) -> Vec<String> {
        deltas
            .iter()
            .filter_map(|delta| match delta {
                AiStreamDelta::ThinkingSignature(sig)
                    if stravia_runtime_contract::protocol::ir::is_stravia_signature_marker(sig) =>
                {
                    Some(sig.clone())
                }
                _ => None,
            })
            .collect()
    }

    fn preview_reference(deltas: &[AiStreamDelta]) -> String {
        let text = text_of(deltas);
        if let Some(rest) = text.split_once(STRAVIA_THINKING_MD_PREFIX).map(|(_, r)| r) {
            return rest
                .split([' ', '#'])
                .next()
                .expect("projected MD Thinking reference")
                .to_owned();
        }
        if let Some(rest) = text
            .split_once(STRAVIA_THINKING_BADGE_PREFIX)
            .map(|(_, r)| r)
        {
            return rest
                .split([']', ' ', '#'])
                .next()
                .expect("projected Badge Thinking reference")
                .to_owned();
        }
        text.split_once(PROJECTION_DELIMITER_PREFIX)
            .expect("projected Thinking Preview delimiter")
            .1
            .split(':')
            .next()
            .expect("projected Thinking Preview reference")
            .to_owned()
    }

    #[tokio::test]
    async fn sent_publishes_persisted_thinking_marker_through_the_session() {
        let (mut session, store, principal) = projection_session_fixture("sent-owner").await;
        begin_openai_leg(&mut session);

        let answer = session
            .project_live_deltas(vec![AiStreamDelta::TextDelta("answer".into())], false)
            .await
            .expect("project answer");
        for batch in answer {
            session
                .report_delivery(batch, ProjectionDelivery::Sent)
                .await
                .expect("deliver answer");
        }
        let preview = session
            .project_live_deltas(vec![AiStreamDelta::ThinkingDelta("reason".into())], false)
            .await
            .expect("project Preview");
        let reference = preview_reference(preview[0].deltas());
        for batch in preview {
            session
                .report_delivery(batch, ProjectionDelivery::Sent)
                .await
                .expect("deliver Preview");
        }
        let mut closed = session
            .project_live_deltas(vec![AiStreamDelta::TextDelta("later".into())], true)
            .await
            .expect("close Thinking");
        assert_eq!(closed.len(), 2, "Marker barrier precedes later Text");
        let marker = closed.remove(0);
        assert!(
            store
                .resolve(&principal, &reference)
                .await
                .expect("resolve persisted Marker")
                .is_some_and(|resolved| !resolved.published)
        );

        session
            .report_delivery(marker, ProjectionDelivery::Sent)
            .await
            .expect("publish delivered Marker");
        assert!(
            store
                .resolve(&principal, &reference)
                .await
                .expect("resolve published Marker")
                .is_some_and(|resolved| resolved.published)
        );
        session
            .report_delivery(closed.remove(0), ProjectionDelivery::Sent)
            .await
            .expect("deliver later Text");
    }

    #[tokio::test]
    async fn cancelled_delivery_abandons_the_session_reservation_without_publish() {
        let (mut session, store, principal) = projection_session_fixture("cancelled-owner").await;
        begin_openai_leg(&mut session);
        session
            .project_live_deltas(vec![AiStreamDelta::TextDelta("answer".into())], false)
            .await
            .expect("project answer");
        let preview = session
            .project_live_deltas(vec![AiStreamDelta::ThinkingDelta("reason".into())], false)
            .await
            .expect("project Preview");
        let reference = preview_reference(preview[0].deltas());
        let mut closed = session
            .project_live_deltas(vec![AiStreamDelta::TextDelta("later".into())], true)
            .await
            .expect("close Thinking");
        let marker = closed.remove(0);

        session
            .report_delivery(marker, ProjectionDelivery::Cancelled)
            .await
            .expect("cancel projected Marker");
        assert!(
            store
                .resolve(&principal, &reference)
                .await
                .expect("resolve cancelled Marker")
                .is_some_and(|resolved| !resolved.published)
        );
    }

    #[tokio::test]
    async fn injected_carrier_facts_control_summary_streaming_without_protocol_ids() {
        let (mut session, _, _) = projection_session_fixture("carrier-facts-owner").await;
        session.begin_model_leg(
            ThinkingCarrierFacts {
                indexed: true,
                may_be_protected: true,
                stream_unprotected_summaries: true,
            },
            Vec::new(),
            None,
        );
        let streamed = session
            .project_live_deltas(
                vec![AiStreamDelta::ReasoningSummaryDelta {
                    text: "public summary".into(),
                    obfuscation: None,
                    output_index: Some(0),
                    content_index: Some(0),
                }],
                false,
            )
            .await
            .expect("project public summary");
        assert_eq!(streamed.len(), 1);
        assert!(text_of(streamed[0].deltas()).contains("public summary"));

        let (mut session, _, _) = projection_session_fixture("carrier-facts-indexed-owner").await;
        session.begin_model_leg(
            ThinkingCarrierFacts {
                indexed: true,
                may_be_protected: true,
                stream_unprotected_summaries: false,
            },
            Vec::new(),
            None,
        );
        let indexed_buffered = session
            .project_live_deltas(
                vec![AiStreamDelta::ReasoningSummaryDelta {
                    text: "possibly protected summary".into(),
                    obfuscation: None,
                    output_index: Some(0),
                    content_index: Some(0),
                }],
                false,
            )
            .await
            .expect("buffer indexed protected candidate");
        assert!(indexed_buffered.is_empty());

        let (mut session, _, _) = projection_session_fixture("carrier-facts-unindexed-owner").await;
        session.begin_model_leg(
            ThinkingCarrierFacts {
                indexed: false,
                may_be_protected: true,
                stream_unprotected_summaries: false,
            },
            Vec::new(),
            None,
        );
        let unindexed_buffered = session
            .project_live_deltas(
                vec![AiStreamDelta::ThinkingDelta(
                    "possibly protected unindexed Thinking".into(),
                )],
                false,
            )
            .await
            .expect("buffer unindexed protected candidate");
        assert!(unindexed_buffered.is_empty());
    }

    #[tokio::test]
    async fn split_platform_tool_name_is_classified_and_hidden_inside_the_session() {
        let (mut session, _, _) = projection_session_fixture("tool-name-owner").await;
        session.begin_model_leg(
            ThinkingCarrierFacts {
                indexed: false,
                may_be_protected: false,
                stream_unprotected_summaries: false,
            },
            vec!["stravia__ordered_tool".to_owned()],
            None,
        );
        for delta in [
            AiStreamDelta::ToolCallStart {
                index: 0,
                id: "call-split".into(),
                name: "stravia__ord".into(),
                format: Default::default(),
            },
            AiStreamDelta::ToolCallStart {
                index: 0,
                id: String::new(),
                name: "ered_tool".into(),
                format: Default::default(),
            },
            AiStreamDelta::ToolCallDelta {
                index: 0,
                arguments: "{}".into(),
            },
            AiStreamDelta::ToolCallComplete {
                index: 0,
                tool_call: stravia_runtime_contract::protocol::ir::ToolCall {
                    id: "call-split".into(),
                    name: "stravia__ordered_tool".into(),
                    arguments: "{}".into(),
                    format: Default::default(),
                },
            },
        ] {
            assert!(
                session
                    .project_live_deltas(vec![delta], true)
                    .await
                    .expect("classify Platform Tool delta")
                    .is_empty()
            );
        }
    }

    #[tokio::test]
    async fn unambiguous_client_tool_arguments_stream_without_waiting_for_complete() {
        let (mut session, _, _) = projection_session_fixture("client-tool-stream-owner").await;
        session.begin_model_leg(
            ThinkingCarrierFacts {
                indexed: false,
                may_be_protected: false,
                stream_unprotected_summaries: false,
            },
            vec!["StraviaRead".to_owned()],
            None,
        );

        let started = session
            .project_live_deltas(
                vec![AiStreamDelta::ToolCallStart {
                    index: 0,
                    id: "call-eval".into(),
                    name: "eval".into(),
                    format: Default::default(),
                }],
                true,
            )
            .await
            .expect("forward client tool start");
        assert!(started.iter().any(|batch| {
            batch.deltas().iter().any(|delta| {
                matches!(
                    delta,
                    AiStreamDelta::ToolCallStart { name, .. } if name == "eval"
                )
            })
        }));

        let streamed = session
            .project_live_deltas(
                vec![AiStreamDelta::ToolCallDelta {
                    index: 0,
                    arguments: r#"{"language":"py"}"#.into(),
                }],
                true,
            )
            .await
            .expect("forward client tool arguments");
        assert!(streamed.iter().any(|batch| {
            batch.deltas().iter().any(|delta| {
                matches!(
                    delta,
                    AiStreamDelta::ToolCallDelta { arguments, .. }
                        if arguments == r#"{"language":"py"}"#
                )
            })
        }));
    }

    #[tokio::test]
    async fn parallel_client_tools_stream_arguments_independently() {
        let (mut session, _, _) = projection_session_fixture("parallel-client-tools-owner").await;
        session.begin_model_leg(
            ThinkingCarrierFacts {
                indexed: false,
                may_be_protected: false,
                stream_unprotected_summaries: false,
            },
            vec!["StraviaRead".to_owned()],
            None,
        );

        let first = session
            .project_live_deltas(
                vec![
                    AiStreamDelta::ToolCallStart {
                        index: 0,
                        id: "call-read".into(),
                        name: "read".into(),
                        format: Default::default(),
                    },
                    AiStreamDelta::ToolCallDelta {
                        index: 0,
                        arguments: r#"{"path":"a"}"#.into(),
                    },
                ],
                true,
            )
            .await
            .expect("forward first client tool");
        assert!(first.iter().any(|batch| {
            batch
                .deltas()
                .iter()
                .any(|delta| matches!(delta, AiStreamDelta::ToolCallDelta { index: 0, .. }))
        }));

        let second = session
            .project_live_deltas(
                vec![
                    AiStreamDelta::ToolCallStart {
                        index: 1,
                        id: "call-grep".into(),
                        name: "grep".into(),
                        format: Default::default(),
                    },
                    AiStreamDelta::ToolCallDelta {
                        index: 1,
                        arguments: r#"{"pattern":"x"}"#.into(),
                    },
                ],
                true,
            )
            .await
            .expect("forward second client tool");
        assert!(second.iter().any(|batch| {
            batch
                .deltas()
                .iter()
                .any(|delta| matches!(delta, AiStreamDelta::ToolCallDelta { index: 1, .. }))
        }));
        assert!(
            session
                .project_live_deltas(
                    vec![AiStreamDelta::ToolCallStart {
                        index: 2,
                        id: "call-platform".into(),
                        name: "StraviaRead".into(),
                        format: Default::default(),
                    }],
                    true,
                )
                .await
                .expect("hide platform tool")
                .iter()
                .all(|batch| batch.is_empty())
        );
    }

    #[tokio::test]
    async fn protected_thinking_without_public_bytes_projects_only_its_marker() {
        let (mut session, _, _) = projection_session_fixture("marker-only-owner").await;
        session.begin_model_leg(
            ThinkingCarrierFacts {
                indexed: true,
                may_be_protected: true,
                stream_unprotected_summaries: false,
            },
            Vec::new(),
            None,
        );
        assert!(
            session
                .project_live_deltas(
                    vec![AiStreamDelta::ProtectedThinkingStart { index: 0 }],
                    false,
                )
                .await
                .expect("reserve protected Marker")
                .is_empty()
        );
        let projected = session
            .project_live_deltas(
                vec![AiStreamDelta::ItemDone {
                    index: 0,
                    item: AiItem {
                        role: Role::Assistant,
                        content: MessageContent::Blocks(vec![ContentBlock::RedactedThinking {
                            data: "opaque".into(),
                        }]),
                        tool_calls: None,
                        tool_call_id: None,
                        meta: None,
                    },
                }],
                true,
            )
            .await
            .expect("project protected Marker");

        assert_eq!(projected.len(), 1);
        let visible = text_of(projected[0].deltas());
        assert!(
            visible.contains(STRAVIA_HISTORY_REF_BADGE_PREFIX),
            "{visible}"
        );
        assert!(!visible.contains("opaque"), "{visible}");
    }

    #[tokio::test]
    async fn platform_marker_publishes_only_after_session_reports_sent() {
        let (mut session, store, principal) =
            projection_session_fixture("platform-sent-owner").await;
        begin_openai_leg(&mut session);
        let marker = store
            .create_platform(
                &principal,
                crate::history_marker::PlatformMarkerInput {
                    tool_id: "web_search".into(),
                    call: stravia_runtime_contract::protocol::ir::ToolCall {
                        id: "call-platform".into(),
                        name: "web_search".into(),
                        arguments: "{}".into(),
                        format: Default::default(),
                    },
                    activity: "Searching".into(),
                    execution_limit: std::time::Duration::from_secs(30),
                },
            )
            .await
            .expect("persist Platform Marker");
        let prepared = super::super::completion::PreparedPlatformMarker::for_test(
            "call-platform",
            "web_search",
            marker.clone(),
        );
        let batch = session.project_platform_activity_start(&prepared);
        assert!(
            store
                .resolve(&principal, &marker.reference)
                .await
                .expect("resolve pending Platform Marker")
                .is_some_and(|resolved| !resolved.published)
        );

        assert_eq!(
            session
                .report_delivery(batch, ProjectionDelivery::Sent)
                .await
                .expect("publish Platform Marker"),
            vec![marker.reference.clone()]
        );
        assert!(
            store
                .resolve(&principal, &marker.reference)
                .await
                .expect("resolve published Platform Marker")
                .is_some_and(|resolved| resolved.published)
        );
    }

    #[tokio::test]
    async fn one_session_projects_live_and_staged_with_the_same_marker() {
        let (mut session, store, principal) = projection_session_fixture("projection-owner").await;
        begin_openai_leg(&mut session);
        let platform = store
            .create_platform(
                &principal,
                crate::history_marker::PlatformMarkerInput {
                    tool_id: "web_search".into(),
                    call: stravia_runtime_contract::protocol::ir::ToolCall {
                        id: "call-platform".into(),
                        name: "web_search".into(),
                        arguments: "{}".into(),
                        format: Default::default(),
                    },
                    activity: "Searching".into(),
                    execution_limit: std::time::Duration::from_secs(30),
                },
            )
            .await
            .expect("persist Platform Marker");
        let mut live = Vec::new();
        for batch in session
            .project_live_deltas(vec![AiStreamDelta::TextDelta("answer".into())], false)
            .await
            .expect("project Text")
        {
            live.extend_from_slice(batch.deltas());
            session
                .report_delivery(batch, ProjectionDelivery::Sent)
                .await
                .expect("deliver Text");
        }
        for batch in session
            .project_live_deltas(vec![AiStreamDelta::ThinkingDelta("reason".into())], false)
            .await
            .expect("project Thinking Preview")
        {
            live.extend_from_slice(batch.deltas());
            session
                .report_delivery(batch, ProjectionDelivery::Sent)
                .await
                .expect("deliver Thinking Preview");
        }
        let reserved = preview_reference(&live);
        assert!(
            store
                .resolve(&principal, &reserved)
                .await
                .expect("resolve reserved marker")
                .is_none()
        );

        let closed = session
            .project_live_deltas(
                vec![AiStreamDelta::ItemDone {
                    index: 1,
                    item: AiItem::thinking("reason", None),
                }],
                false,
            )
            .await
            .expect("close Thinking");
        assert_eq!(closed.len(), 1);
        for batch in closed {
            live.extend_from_slice(batch.deltas());
            session
                .report_delivery(batch, ProjectionDelivery::Sent)
                .await
                .expect("deliver Thinking Marker");
        }
        let prepared_platform = super::super::completion::PreparedPlatformMarker::for_test(
            "call-platform",
            "web_search",
            platform.clone(),
        );
        let platform_batch = session.project_platform_activity_start(&prepared_platform);
        live.extend_from_slice(platform_batch.deltas());
        session
            .report_delivery(platform_batch, ProjectionDelivery::Sent)
            .await
            .expect("deliver Platform Marker");
        let persisted = store
            .resolve(&principal, &reserved)
            .await
            .expect("resolve persisted marker")
            .expect("persisted marker");
        assert!(persisted.published);

        let mut staged = AiResponse::new("response", "model");
        staged.items = vec![
            AiItem::output_text("answer"),
            AiItem::thinking("reason", None),
            AiItem::function_call(stravia_runtime_contract::protocol::ir::ToolCall {
                id: "call-platform".into(),
                name: "web_search".into(),
                arguments: "{}".into(),
                format: Default::default(),
            }),
        ];
        let staged_batch = session
            .project_staged(&mut staged, &[&prepared_platform])
            .await
            .expect("project staged response");
        assert!(
            staged_batch.references.is_empty(),
            "staged projection must consume the live Markers"
        );
        let staged_text = staged
            .items
            .iter()
            .filter_map(AiItem::output_text_ref)
            .collect::<String>();

        assert_eq!(text_of(&live), staged_text);
        assert_eq!(
            crate::history_marker::history_marker_references(&staged.items),
            vec![reserved.clone(), platform.reference.clone()]
        );
        assert!(
            store
                .resolve(&principal, &reserved)
                .await
                .expect("resolve published marker")
                .is_some_and(|marker| marker.published)
        );
    }

    #[tokio::test]
    async fn persist_failure_abandons_preview_without_retyping_it_as_canonical_text() {
        let (mut session, _, _) = projection_session_fixture("persist-failure-owner").await;
        begin_openai_leg(&mut session);
        session
            .project_live_deltas(vec![AiStreamDelta::TextDelta("answer".into())], false)
            .await
            .expect("project Text");
        let preview = session
            .project_live_deltas(vec![AiStreamDelta::ThinkingDelta("reason".into())], false)
            .await
            .expect("project Thinking Preview");

        assert!(matches!(
            session
                .project_live_deltas(
                    vec![AiStreamDelta::ItemDone {
                        index: 1,
                        item: AiItem::thinking(String::new(), None),
                    }],
                    false,
                )
                .await,
            Err(HistoryMarkerError::InvalidPayload)
        ));
        let preview = preview
            .iter()
            .map(|batch| text_of(batch.deltas()))
            .collect::<String>();
        assert!(preview.contains(STRAVIA_THINKING_MD_PREFIX), "{preview}");
        assert_ne!(preview, "reason");
    }

    #[tokio::test]
    async fn publish_failure_leaves_the_persisted_marker_unpublished() {
        let (mut session, store, principal) =
            projection_session_fixture("publish-failure-owner").await;
        begin_openai_leg(&mut session);
        session
            .project_live_deltas(vec![AiStreamDelta::TextDelta("answer".into())], false)
            .await
            .expect("project Text");
        session
            .project_live_deltas(vec![AiStreamDelta::ThinkingDelta("reason".into())], false)
            .await
            .expect("project Preview");
        let mut closed = session
            .project_live_deltas(vec![AiStreamDelta::TextDelta("later".into())], true)
            .await
            .expect("persist Thinking Marker");
        let mut marker_delivery = closed.remove(0);
        let reference = marker_delivery.references[0].reference.clone();
        marker_delivery.references.push(ProjectedMarkerReference {
            reference: "abcdefghijklmnopqrstuvwxyzaz".to_owned(),
            platform: false,
        });

        let error = session
            .report_delivery(marker_delivery, ProjectionDelivery::Sent)
            .await
            .expect_err("missing sibling reference must roll publication back");
        assert!(matches!(error, HistoryMarkerError::Storage(_)));
        assert!(!text_of(closed[0].deltas()).contains("reason"));
        assert!(
            store
                .resolve(&principal, &reference)
                .await
                .expect("resolve unpublished marker")
                .is_some_and(|marker| !marker.published)
        );
    }

    #[tokio::test]
    async fn post_text_survives_a_hidden_model_leg_boundary() {
        let (mut session, _, _) = projection_session_fixture("hidden-leg-owner").await;
        begin_openai_leg(&mut session);
        let mut first_leg = AiResponse::new("first", "model");
        first_leg.items = vec![AiItem::output_text("visible answer")];
        let _ = session
            .project_staged(&mut first_leg, &[])
            .await
            .expect("project first leg");

        begin_openai_leg(&mut session);
        let mut hidden_leg = AiResponse::new("hidden", "model");
        hidden_leg.items = vec![AiItem::thinking("later reasoning", None)];
        let delivery = session
            .project_staged(&mut hidden_leg, &[])
            .await
            .expect("project hidden leg");

        assert_eq!(delivery.references.len(), 1);
        assert!(
            hidden_leg
                .items
                .iter()
                .all(|item| item.thinking_ref().is_none())
        );
        let visible = hidden_leg
            .items
            .iter()
            .filter_map(AiItem::output_text_ref)
            .collect::<String>();
        assert!(visible.contains("> later reasoning"), "{visible}");
        assert!(visible.contains(STRAVIA_THINKING_MD_PREFIX), "{visible}");
        assert!(visible.contains(STRAVIA_TAG_MD_END), "{visible}");
    }

    #[tokio::test]
    async fn explicit_reasoning_metadata_survives_committed_model_leg_boundaries() {
        use stravia_runtime_contract::protocol::ir::vendor_ext::CHAT_REASONING_FIELD_META;

        let (mut session, _, _) = projection_session_fixture("reasoning-field-owner").await;
        begin_openai_leg(&mut session);
        let mut initial = AiResponse::new("first", "model");
        initial.push_output_text("answer");
        session
            .project_live_deltas(
                crate::model_turn::support::ai_response_to_deltas(&initial),
                true,
            )
            .await
            .expect("commit first response");
        assert!(session.response_started);

        for value in [serde_json::json!(""), serde_json::Value::Null] {
            begin_openai_leg(&mut session);
            let mut response = AiResponse::new("next", "model");
            response
                .vendor
                .ingress
                .insert(CHAT_REASONING_FIELD_META.into(), value.clone());
            response.push_output_text("next answer");
            let mut deltas = crate::model_turn::support::ai_response_to_deltas(&response);
            let AiStreamDelta::ResponseMetadata { metadata } = &mut deltas[1] else {
                panic!("explicit field must follow MessageStart");
            };
            metadata["model"] = serde_json::json!("other-model");
            let batches = session.project_live_deltas(deltas, true).await.unwrap();
            let visible = batches.iter().flat_map(|batch| batch.deltas());
            let mut fields = 0;
            for delta in visible {
                match delta {
                    AiStreamDelta::ResponseMetadata { metadata } => {
                        assert_eq!(metadata.get(CHAT_REASONING_FIELD_META), Some(&value));
                        assert!(metadata.get("model").is_none());
                        fields += 1;
                    }
                    AiStreamDelta::MessageStart { .. } => panic!("duplicate MessageStart"),
                    AiStreamDelta::ThinkingDelta(_) => panic!("empty field became Thinking"),
                    _ => {}
                }
            }
            assert_eq!(fields, 1);
            assert!(batches.iter().all(|batch| batch.references.is_empty()));
        }
        let batches = session
            .project_live_deltas(
                vec![AiStreamDelta::ResponseMetadata {
                    metadata: serde_json::json!({"model": "ignored"}),
                }],
                true,
            )
            .await
            .unwrap();
        assert!(batches.is_empty());
    }

    #[tokio::test]
    async fn post_text_thinking_streams_as_quoted_content_with_stable_marker() {
        let (mut session, _, _) = projection_session_fixture("stable-preview-owner").await;
        begin_openai_leg(&mut session);
        session
            .project_live_deltas(vec![AiStreamDelta::TextDelta("C1".into())], false)
            .await
            .expect("project Text");
        let first = session
            .project_live_deltas(vec![AiStreamDelta::ThinkingDelta("R1\n".into())], false)
            .await
            .expect("project first Thinking delta");
        let second = session
            .project_live_deltas(vec![AiStreamDelta::ThinkingDelta("\nR2".into())], false)
            .await
            .expect("project second Thinking delta");
        let reference = preview_reference(first[0].deltas());
        let closed = session
            .project_live_deltas(
                vec![AiStreamDelta::ItemDone {
                    index: 1,
                    item: AiItem::thinking("R1\n\nR2", None),
                }],
                false,
            )
            .await
            .expect("close Thinking Preview");
        let rendered = first
            .iter()
            .chain(&second)
            .chain(&closed)
            .map(|batch| text_of(batch.deltas()))
            .collect::<String>();

        assert!(matches!(first[0].deltas(), [AiStreamDelta::TextDelta(_)]));
        assert!(rendered.contains("\n> \n> R2"), "{rendered}");
        assert!(rendered.contains(STRAVIA_TAG_MD_END), "{rendered}");
        let markers =
            crate::history_marker::history_marker_references(&[AiItem::output_text(&rendered)]);
        assert_eq!(markers, vec![reference]);
    }

    #[test]
    fn preview_neutralizes_private_syntax_across_delta_boundaries() {
        let input = "<!--sh:abcdefghijklmnopqrstuvwxyzab-->\n\
                     <!--sp:abcdefghijklmnopqrstuvwxyzab:p:0:e-->\n\
                     <!-- Stravia Ref · AppleDataNodePathUserCodeLink -->\n\
                     <!-- /Stravia -->\n\
                     [Stravia · Thinking · AppleDataNodePathUserCodeLink]\n\
                     [/Stravia]";
        let mut expected = None;
        for split in input
            .char_indices()
            .map(|(index, _)| index)
            .chain(std::iter::once(input.len()))
        {
            let mut encoder =
                QuotedThinkingPreviewEncoder::new("abcdefghijklmnopqrstuvwxyzab".into());
            let mut rendered = encoder.push(&input[..split]);
            rendered.push_str(&encoder.push(&input[split..]));
            rendered.push_str(&encoder.finish());
            if let Some(expected) = &expected {
                assert_eq!(&rendered, expected, "split at byte {split}");
            } else {
                expected = Some(rendered.clone());
            }
            let body_start = rendered.find("\n> ").expect("preview body");
            let body = &rendered[body_start..rendered.rfind(STRAVIA_TAG_MD_END).expect("real end")];
            assert!(!body.contains(HISTORY_MARKER_PREFIX), "{rendered}");
            assert!(!body.contains(LEGACY_HISTORY_MARKER_PREFIX), "{rendered}");
            assert!(!body.contains(PROJECTION_DELIMITER_PREFIX), "{rendered}");
            assert!(!body.contains(STRAVIA_TAG_MD_END), "{rendered}");
            assert!(!body.contains(STRAVIA_THINKING_BADGE_PREFIX), "{rendered}");
            assert!(!body.contains(STRAVIA_TAG_BADGE_END), "{rendered}");
            assert!(body.contains("&lt;!--sh:"), "{rendered}");
            assert!(body.contains("&lt;!--sp:"), "{rendered}");
            assert!(body.contains("&lt;!-- Stravia Ref · "), "{rendered}");
            assert!(body.contains("&lt;!-- /Stravia"), "{rendered}");
            assert!(body.contains("[ Stravia · Thinking · "), "{rendered}");
            assert!(body.contains("[/ Stravia]"), "{rendered}");
        }
    }

    #[test]
    fn quoted_preview_is_split_invariant_and_contains_every_physical_line() {
        let input = "# Heading\n\n> nested quote\n- list\n```rust\nlet π = 3;\n```\r\n终";
        let reference = "abcdefghijklmnopqrstuvwxyzab";
        let expected = render_quoted_preview(reference, input);
        for split in input
            .char_indices()
            .map(|(index, _)| index)
            .chain(std::iter::once(input.len()))
        {
            let mut encoder = QuotedThinkingPreviewEncoder::new(reference.into());
            let mut actual = encoder.push(&input[..split]);
            actual.push_str(&encoder.push(&input[split..]));
            actual.push_str(&encoder.finish());
            assert_eq!(actual, expected, "split at byte {split}");
        }

        let start = expected.find('\n').expect("Preview layout starts");
        let end = expected.rfind(STRAVIA_TAG_MD_END).expect("Preview end");
        let body = &expected[start + 1..end];
        assert!(
            body.replace("\r\n", "\n")
                .lines()
                .filter(|line| !line.is_empty())
                .all(|line| line.starts_with("> ")),
            "{expected}"
        );
        assert!(body.contains("> # Heading"), "{expected}");
        assert!(body.contains("> > nested quote"), "{expected}");
        assert!(body.contains("> ```rust"), "{expected}");
    }

    #[tokio::test]
    async fn platform_markers_follow_run_wide_post_text_carrier() {
        let (mut session, _, _) = projection_session_fixture("platform-owner").await;
        begin_openai_leg(&mut session);
        let platform = super::super::completion::PreparedPlatformMarker::for_test(
            "call-before",
            "web_search",
            marker("abcdefghijklmnopqrstuvwxyzab", HistoryMarkerKind::Platform),
        );
        assert!(matches!(
            session.project_platform_activity_start(&platform).deltas(),
            [AiStreamDelta::PlatformToolActivityStart { .. }]
        ));
        session
            .project_live_deltas(vec![AiStreamDelta::TextDelta("C1".into())], false)
            .await
            .expect("project Text");
        let second = super::super::completion::PreparedPlatformMarker::for_test(
            "call-after",
            "web_search",
            marker("abcdefghijklmnopqrstuvwxyzac", HistoryMarkerKind::Platform),
        );
        assert!(matches!(
            session.project_platform_activity_start(&second).deltas(),
            [AiStreamDelta::PlatformToolActivityStart { .. }]
        ));
        let mut staged = AiResponse::new("response", "model");
        staged.items = vec![
            AiItem::function_call(stravia_runtime_contract::protocol::ir::ToolCall {
                id: "call-before".into(),
                name: "web_search".into(),
                arguments: "{}".into(),
                format: Default::default(),
            }),
            AiItem::output_text("C1"),
            AiItem::function_call(stravia_runtime_contract::protocol::ir::ToolCall {
                id: "call-after".into(),
                name: "web_search".into(),
                arguments: "{}".into(),
                format: Default::default(),
            }),
        ];
        let _ = session
            .project_staged(&mut staged, &[&platform, &second])
            .await
            .expect("consume live Platform Marker carriers");
        begin_openai_leg(&mut session);
        let third = super::super::completion::PreparedPlatformMarker::for_test(
            "call-next",
            "web_search",
            marker("abcdefghijklmnopqrstuvwxyzad", HistoryMarkerKind::Platform),
        );
        assert!(matches!(
            session.project_platform_activity_start(&third).deltas(),
            [AiStreamDelta::PlatformToolActivityStart { .. }]
        ));
    }

    #[tokio::test]
    async fn only_non_empty_text_starts_post_text_state() {
        let (mut session, _, _) = projection_session_fixture("text-state-owner").await;
        session.begin_model_leg(
            ThinkingCarrierFacts {
                indexed: false,
                may_be_protected: false,
                stream_unprotected_summaries: false,
            },
            vec!["stravia__ordered_tool".to_owned()],
            None,
        );
        let empty = session
            .project_live_deltas(vec![AiStreamDelta::TextDelta(String::new())], false)
            .await
            .expect("project empty Text");
        assert!(!session.state.post_text_started);
        let before_text = super::super::completion::PreparedPlatformMarker::for_test(
            "call-before",
            "web_search",
            marker("abcdefghijklmnopqrstuvwxyzab", HistoryMarkerKind::Platform),
        );
        assert!(matches!(
            session
                .project_platform_activity_start(&before_text)
                .deltas(),
            [AiStreamDelta::PlatformToolActivityStart { .. }]
        ));

        let whitespace = session
            .project_live_deltas(vec![AiStreamDelta::TextDelta(" ".into())], false)
            .await
            .expect("project whitespace Text");
        assert!(session.state.post_text_started);
        let after_text = super::super::completion::PreparedPlatformMarker::for_test(
            "call-after",
            "web_search",
            marker("abcdefghijklmnopqrstuvwxyzac", HistoryMarkerKind::Platform),
        );
        assert!(matches!(
            session
                .project_platform_activity_start(&after_text)
                .deltas(),
            [AiStreamDelta::PlatformToolActivityStart { .. }]
        ));
        assert_eq!(empty.len(), 1);
        assert_eq!(whitespace.len(), 1);
        assert_eq!(text_of(whitespace[0].deltas()), " ");
    }

    #[tokio::test]
    async fn protected_post_text_blocks_expose_only_public_preview_bytes() {
        let (mut session, _, _) = projection_session_fixture("protected-owner").await;
        begin_openai_leg(&mut session);
        let mut response = AiResponse::new("response", "model");
        response.items = vec![
            AiItem::output_text("answer"),
            AiItem::reasoning(
                vec!["public summary".into()],
                Vec::new(),
                Some("opaque-encrypted-payload".into()),
            ),
            AiItem::thinking(String::new(), Some("opaque-signature".into())),
            AiItem {
                role: Role::Assistant,
                content: MessageContent::Blocks(vec![ContentBlock::RedactedThinking {
                    data: "opaque-redacted-payload".into(),
                }]),
                tool_calls: None,
                tool_call_id: None,
                meta: None,
            },
        ];

        let delivery = session
            .project_staged(&mut response, &[])
            .await
            .expect("project protected Thinking");
        let visible = response
            .items
            .iter()
            .filter_map(AiItem::output_text_ref)
            .collect::<String>();

        assert!(visible.contains("> public summary"), "{visible}");
        assert!(!visible.contains("opaque-encrypted-payload"), "{visible}");
        assert!(!visible.contains("opaque-signature"), "{visible}");
        assert!(!visible.contains("opaque-redacted-payload"), "{visible}");
        assert_eq!(delivery.references.len(), 3);
        assert_eq!(
            crate::history_marker::history_marker_references(&response.items).len(),
            3
        );
    }

    #[tokio::test]
    async fn each_post_text_thinking_block_reserves_a_distinct_marker() {
        let (mut session, _, _) = projection_session_fixture("block-owner").await;
        begin_openai_leg(&mut session);
        session
            .project_live_deltas(vec![AiStreamDelta::TextDelta("C1".into())], false)
            .await
            .expect("project Text");
        let first_preview = session
            .project_live_deltas(vec![AiStreamDelta::ThinkingDelta("R1".into())], false)
            .await
            .expect("project first Thinking Preview");
        let first_batches = session
            .project_live_deltas(
                vec![AiStreamDelta::ItemDone {
                    index: 1,
                    item: AiItem::thinking("R1", None),
                }],
                false,
            )
            .await
            .expect("close first Thinking block");
        let first_rendered = first_preview
            .iter()
            .chain(&first_batches)
            .map(|batch| text_of(batch.deltas()))
            .collect::<String>();
        let first = crate::history_marker::history_marker_references(&[AiItem::output_text(
            first_rendered,
        )])
        .into_iter()
        .next()
        .expect("first marker");
        let mut first_response = AiResponse::new("first", "model");
        first_response.items = vec![AiItem::output_text("C1"), AiItem::thinking("R1", None)];
        let _ = session
            .project_staged(&mut first_response, &[])
            .await
            .expect("consume first live projection");

        let second_preview = session
            .project_live_deltas(vec![AiStreamDelta::ThinkingDelta("R2".into())], false)
            .await
            .expect("project second Thinking Preview");
        let second_batches = session
            .project_live_deltas(
                vec![AiStreamDelta::ItemDone {
                    index: 2,
                    item: AiItem::thinking("R2", None),
                }],
                false,
            )
            .await
            .expect("close second Thinking block");
        let second_rendered = second_preview
            .iter()
            .chain(&second_batches)
            .map(|batch| text_of(batch.deltas()))
            .collect::<String>();
        let second = crate::history_marker::history_marker_references(&[AiItem::output_text(
            second_rendered,
        )])
        .into_iter()
        .next()
        .expect("second marker");

        assert_ne!(first, second);
    }

    #[tokio::test]
    async fn client_output_committed_flips_only_on_sent_delivery() {
        let (mut session, _, _) = projection_session_fixture("commit-owner").await;
        begin_openai_leg(&mut session);
        assert!(!session.client_output_committed());

        let mut cancelled = session
            .project_live_deltas(vec![AiStreamDelta::TextDelta("lost".into())], false)
            .await
            .expect("project cancelled batch");
        session
            .report_delivery(cancelled.remove(0), ProjectionDelivery::Cancelled)
            .await
            .expect("report cancelled delivery");
        assert!(!session.client_output_committed());

        let mut sent = session
            .project_live_deltas(vec![AiStreamDelta::TextDelta("answer".into())], false)
            .await
            .expect("project sent batch");
        session
            .report_delivery(sent.remove(0), ProjectionDelivery::Sent)
            .await
            .expect("report sent delivery");
        assert!(session.client_output_committed());
    }

    #[tokio::test]
    async fn platform_tool_display_off_suppresses_start_and_progress_and_marks_done_hidden() {
        let (mut session, _, _) = projection_session_fixture("display-off-owner").await;
        session = session
            .with_platform_tool_display(stravia_runtime_contract::hook::PlatformToolDisplay::Off);
        begin_openai_leg(&mut session);

        let prepared = super::super::completion::PreparedPlatformMarker::for_test(
            "call-off",
            "web_search",
            marker("abcdefghijklmnopqrstuvwxyzab", HistoryMarkerKind::Platform),
        );
        assert!(
            session
                .project_platform_activity_start(&prepared)
                .deltas()
                .is_empty(),
            "Off mode must suppress Start delta"
        );
        assert!(
            session
                .project_platform_activity_progress(
                    crate::hook::activity::PlatformToolProgressEvent {
                        activity_id: "abcdefghijklmnopqrstuvwxyzab".into(),
                        phase: "searching".into(),
                        message: Some("q".into()),
                    }
                )
                .deltas()
                .is_empty(),
            "Off mode must suppress Progress delta"
        );
        let activity = prepared.to_running_activity(true);
        let done = session.project_platform_activity_done(&activity, true);
        assert!(matches!(
            done.deltas(),
            [AiStreamDelta::PlatformToolActivityDone { hidden: true, .. }]
        ));
    }

    #[tokio::test]
    async fn platform_projection_never_retypes_text() {
        let platform = marker("abcdefghijklmnopqrstuvwxyzab", HistoryMarkerKind::Platform);
        let prepared_platform = super::super::completion::PreparedPlatformMarker::for_test(
            "call-1",
            "web_search",
            platform.clone(),
        );
        let (mut session, _, _) = projection_session_fixture("platform-staged-owner").await;
        begin_openai_leg(&mut session);
        let mut response = AiResponse::new("response", "model");
        response.items = vec![
            AiItem::output_text("C1"),
            AiItem::function_call(stravia_runtime_contract::protocol::ir::ToolCall {
                id: "call-1".into(),
                name: "web_search".into(),
                arguments: "{}".into(),
                format: Default::default(),
            }),
        ];
        let _ = session
            .project_staged(&mut response, &[&prepared_platform])
            .await
            .expect("project Platform Marker");

        assert_eq!(response.items[0].output_text_ref(), Some("C1"));
        assert!(response.items[0].thinking_ref().is_none());
        let activity = response.items[1]
            .platform_tool_activity_ref()
            .expect("platform tool activity item");
        assert_eq!(
            activity.marker_reference(),
            Some(platform.reference.as_str())
        );
    }

    #[tokio::test]
    async fn unindexed_thinking_closes_before_indexed_redacted_thinking_item_done() {
        let (mut session, _, _) =
            projection_session_fixture("anthropic-redacted-after-thinking").await;
        session.begin_model_leg(
            ThinkingCarrierFacts {
                indexed: false,
                may_be_protected: true,
                stream_unprotected_summaries: false,
            },
            Vec::new(),
            None,
        );
        let batches = session
            .project_live_deltas(
                vec![
                    AiStreamDelta::ThinkingDelta("R1 private reasoning.".into()),
                    AiStreamDelta::ThinkingSignature("EqoBCk_SIG_R1".into()),
                    AiStreamDelta::ItemDone {
                        index: 1,
                        item: AiItem {
                            role: Role::Assistant,
                            content: MessageContent::Blocks(vec![ContentBlock::RedactedThinking {
                                data: "REDACTED_BLOB_1".into(),
                            }]),
                            tool_calls: None,
                            tool_call_id: None,
                            meta: None,
                        },
                    },
                    AiStreamDelta::Done {
                        stop_reason: "tool_use".into(),
                    },
                ],
                true,
            )
            .await
            .expect("unindexed thinking followed by indexed redacted_thinking must not deadlock");
        let refs: Vec<&str> = batches
            .iter()
            .flat_map(|batch| batch.references.iter().map(|r| r.reference.as_str()))
            .collect();
        assert_eq!(
            refs.len(),
            2,
            "both signed thinking and redacted_thinking must persist distinct markers: {refs:?}"
        );
    }
}
