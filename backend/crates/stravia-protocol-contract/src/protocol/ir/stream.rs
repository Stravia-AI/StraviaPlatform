//! Stream deltas for `AiResponse`.

use crate::protocol::ir::error::AiError;
use crate::protocol::ir::request::{ToolArgumentsFormat, ToolCall};
use crate::protocol::ir::usage::Usage;
use serde::{Deserialize, Serialize};

use super::AiItem;

/// A single parsed delta from a streaming response.
///
/// The stream parser emits a sequence of `StreamDelta` values.  The accumulator
/// (PR-4) coalesces them into a complete `AiResponse`.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "kind", content = "data", rename_all = "snake_case")]
pub enum StreamDelta {
    /// First chunk — identifies the response and model.
    MessageStart { id: String, model: String },
    /// Effective response controls and echoed request state.
    ResponseMetadata { metadata: serde_json::Value },
    /// An indexed reasoning item is known to carry opaque protected state.
    ///
    /// This lifecycle signal contains no protected bytes. It lets delivery
    /// reserve a History Marker before public summary deltas arrive.
    ProtectedThinkingStart { index: usize },
    /// Incremental text output.
    TextDelta(String),
    /// Incremental text output with dated token metadata retained.
    TextDeltaWithMetadata {
        text: String,
        logprobs: Vec<serde_json::Value>,
        obfuscation: Option<String>,
        /// Original dated output-item index, when the source protocol exposes it.
        output_index: Option<usize>,
        /// Original message content-part index, when available.
        content_index: Option<usize>,
    },
    /// Incremental refusal content. Kept distinct from normal assistant text.
    RefusalDelta(String),
    /// Incremental refusal content with dated output/content indices.
    RefusalDeltaWithIndex {
        text: String,
        output_index: usize,
        content_index: usize,
    },
    /// Incremental thinking / reasoning output (Anthropic `ThinkingBlockParam`,
    /// Google `Part{thought=true}`, OpenAI reasoning items).
    ThinkingDelta(String),
    /// Incremental full reasoning content with dated padding metadata retained.
    ThinkingDeltaWithMetadata {
        text: String,
        obfuscation: Option<String>,
        output_index: Option<usize>,
        content_index: Option<usize>,
    },
    /// Incremental summary of reasoning, distinct from full reasoning content.
    ReasoningSummaryDelta {
        text: String,
        obfuscation: Option<String>,
        output_index: Option<usize>,
        content_index: Option<usize>,
    },
    /// Thinking signature for multi-turn passback (Anthropic).
    ThinkingSignature(String),
    /// Namespace of an upcoming or active tool call (`function_call.namespace`).
    ToolCallNamespace { index: usize, namespace: String },
    /// A tool call is starting.
    ToolCallStart {
        index: usize,
        id: String,
        name: String,
        /// Format of the tool call's incremental/complete arguments payload.
        #[serde(default, skip_serializing_if = "ToolArgumentsFormat::is_json")]
        format: ToolArgumentsFormat,
    },
    /// Incremental tool call argument JSON fragment.
    ToolCallDelta { index: usize, arguments: String },
    /// Tool call arguments are complete.
    ToolCallComplete { index: usize, tool_call: ToolCall },
    /// Completed canonical output item with dated wire metadata retained.
    ItemDone { index: usize, item: AiItem },
    /// A Platform Tool execution has started and its sanitized title is ready.
    PlatformToolActivityStart {
        activity_id: String,
        tool_name: String,
        title: String,
        kind: super::PlatformToolActivityKind,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        query: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        url: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        history_marker: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        output_index: Option<usize>,
    },
    /// Incremental execution phase update for an active Platform Tool.
    PlatformToolActivityProgress {
        activity_id: String,
        phase: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        message: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        output_index: Option<usize>,
    },
    /// Terminal (or mixed-turn handoff) completion for a Platform Tool activity.
    PlatformToolActivityDone {
        activity_id: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        tool_name: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        title: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        kind: Option<super::PlatformToolActivityKind>,
        status: super::PlatformToolActivityStatus,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        result: Option<super::PlatformToolActivityResult>,
        elapsed_ms: u64,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        history_marker: Option<String>,
        #[serde(default)]
        hidden: bool,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        output_index: Option<usize>,
    },
    /// Final token usage statistics.
    Usage(Usage),
    /// Dated Responses terminal resource semantics.
    ResponseTerminal {
        status: String,
        incomplete_details: Option<serde_json::Value>,
    },
    /// Stream ended normally.
    Done { stop_reason: String },
    /// A mid-stream error detected by the parser (e.g. OAI `data: {"error":{...}}`,
    /// Anthropic `event: error`, Google `promptFeedback.blockReason` in first chunk).
    StreamError { error: AiError },
    /// Stream was truncated without a `[DONE]` sentinel.
    UnexpectedEof,
    /// A verbatim SSE event not classified into any other variant.
    Unknown { raw: String },
}

impl StreamDelta {
    /// Canonical `snake_case` wire tag matching `#[serde(tag = "kind", rename_all = "snake_case")]`.
    pub const fn wire_kind(&self) -> &'static str {
        match self {
            Self::MessageStart { .. } => "message_start",
            Self::ResponseMetadata { .. } => "response_metadata",
            Self::ProtectedThinkingStart { .. } => "protected_thinking_start",
            Self::TextDelta(_) => "text_delta",
            Self::TextDeltaWithMetadata { .. } => "text_delta_with_metadata",
            Self::RefusalDelta(_) => "refusal_delta",
            Self::RefusalDeltaWithIndex { .. } => "refusal_delta_with_index",
            Self::ThinkingDelta(_) => "thinking_delta",
            Self::ThinkingDeltaWithMetadata { .. } => "thinking_delta_with_metadata",
            Self::ReasoningSummaryDelta { .. } => "reasoning_summary_delta",
            Self::ThinkingSignature(_) => "thinking_signature",
            Self::ToolCallNamespace { .. } => "tool_call_namespace",
            Self::ToolCallStart { .. } => "tool_call_start",
            Self::ToolCallDelta { .. } => "tool_call_delta",
            Self::ToolCallComplete { .. } => "tool_call_complete",
            Self::ItemDone { .. } => "item_done",
            Self::PlatformToolActivityStart { .. } => "platform_tool_activity_start",
            Self::PlatformToolActivityProgress { .. } => "platform_tool_activity_progress",
            Self::PlatformToolActivityDone { .. } => "platform_tool_activity_done",
            Self::Usage(_) => "usage",
            Self::ResponseTerminal { .. } => "response_terminal",
            Self::Done { .. } => "done",
            Self::StreamError { .. } => "stream_error",
            Self::UnexpectedEof => "unexpected_eof",
            Self::Unknown { .. } => "unknown",
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn wire_kind_matches_serde_tag() {
        let samples = [
            StreamDelta::MessageStart {
                id: "m".into(),
                model: "gpt".into(),
            },
            StreamDelta::TextDelta("hi".into()),
            StreamDelta::ToolCallNamespace {
                index: 0,
                namespace: "multi_agent_v1".into(),
            },
            StreamDelta::ToolCallStart {
                index: 0,
                id: "c".into(),
                name: "f".into(),
                format: ToolArgumentsFormat::Json,
            },
            StreamDelta::ToolCallStart {
                index: 1,
                id: "c2".into(),
                name: "exec".into(),
                format: ToolArgumentsFormat::PlainText,
            },
            StreamDelta::ToolCallDelta {
                index: 0,
                arguments: "{}".into(),
            },
            StreamDelta::Done {
                stop_reason: "stop".into(),
            },
            StreamDelta::StreamError {
                error: AiError::new(
                    crate::protocol::ir::AiErrorKind::ServerError,
                    "boom".to_owned(),
                ),
            },
            StreamDelta::UnexpectedEof,
            StreamDelta::Unknown { raw: "x".into() },
        ];
        for delta in samples {
            let value = serde_json::to_value(&delta).expect("serialize delta");
            assert_eq!(value["kind"].as_str(), Some(delta.wire_kind()));
        }
    }
}
