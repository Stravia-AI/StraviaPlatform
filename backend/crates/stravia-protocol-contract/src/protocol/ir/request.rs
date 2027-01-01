//! `AiRequest` — the unified ingress IR for all supported protocols.
//!
//! Codec decoders produce `AiRequest`; encoders and the dispatcher consume it.
//! Text buffers are shared across snapshots. Mutations detach the buffer, while
//! serialization retains the existing plain-string JSON representation.

use serde::{Deserialize, Deserializer, Serialize, Serializer, ser::SerializeMap};
use serde_json::{Map, Value};
use std::sync::Arc;

use crate::protocol::ids::{Protocol, ProtocolId};
use crate::protocol::ir::cache::CacheControl;
use crate::protocol::ir::envelope::RawEnvelope;
use crate::protocol::ir::ext::ProtocolExt;
use crate::protocol::ir::native_tools::NativeToolKind;
use crate::protocol::ir::vendor_ext::VendorExtensions;
use crate::thinking::{TargetThinkingControl, ThinkingLevel};

pub const VERIFIED_HISTORY_REPLAY_META: &str = "__stravia_verified_history_replay";

// ── Role ─────────────────────────────────────────────────────────────────────

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Role {
    System,
    Developer,
    User,
    Assistant,
    Tool,
}

// ── Image source ─────────────────────────────────────────────────────────────

/// The data source for an image or audio content block.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum MediaSource {
    /// Inline base64-encoded data.
    Base64 { media_type: String, data: String },
    /// A URL pointing to the media.
    Url(#[serde(with = "url_source")] String),
    /// A provider-side file reference.
    FileId {
        file_id: String,
        #[serde(skip_serializing_if = "Option::is_none")]
        detail: Option<String>,
    },
}

// ── Document source ───────────────────────────────────────────────────────────

/// Source for a document content block (Anthropic).
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum DocumentSource {
    Base64Pdf {
        data: String,
    },
    PlainText {
        data: String,
    },
    Url(#[serde(with = "url_source")] String),
    /// Content already stored as content blocks.
    Blocks {
        content: Vec<ContentBlock>,
    },
}

// Internally tagged variants require an object payload, not a bare URL string.
mod url_source {
    use serde::{Deserialize, Deserializer, Serializer, ser::SerializeStruct};

    pub fn serialize<S: Serializer>(url: &str, serializer: S) -> Result<S::Ok, S::Error> {
        let mut value = serializer.serialize_struct("UrlSource", 1)?;
        value.serialize_field("url", url)?;
        value.end()
    }

    pub fn deserialize<'de, D: Deserializer<'de>>(deserializer: D) -> Result<String, D::Error> {
        #[derive(Deserialize)]
        struct UrlSource {
            url: String,
        }
        Ok(UrlSource::deserialize(deserializer)?.url)
    }
}

// ── Content blocks ────────────────────────────────────────────────────────────

/// Encoding format of a [`ToolCall`]'s `arguments` payload.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ToolArgumentsFormat {
    /// JSON object/value string (standard `function_call` / `tool_use`).
    #[default]
    Json,
    /// Raw freeform plain text (Open Responses `custom_tool_call` / Devin custom tool).
    PlainText,
}

impl ToolArgumentsFormat {
    pub const fn is_json(&self) -> bool {
        matches!(self, Self::Json)
    }

    pub const fn is_plain_text(&self) -> bool {
        matches!(self, Self::PlainText)
    }
}

/// Distinguishes Open Responses `custom_tool_call_output` from standard
/// `function_call_output` on `Role::Tool` items (which carry no `ToolCall`).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ToolOutputKind {
    #[default]
    Function,
    Custom,
}

impl ToolOutputKind {
    pub const fn is_custom(self) -> bool {
        matches!(self, Self::Custom)
    }
}

const LEGACY_OPEN_RESPONSES_CUSTOM_TOOL_META: &str = "__open_responses_custom_tool";
const LEGACY_DEVIN_CUSTOM_TOOL_META: &str = "__devin_custom_tool";

/// Tool payload interpretation is assigned by its producer, never inferred from
/// business JSON fields. Persist it so restored history keeps the same semantics.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ToolResultContentKind {
    Json,
    ContentBlocks,
}

pub const TOOL_RESULT_CONTENT_KIND_META: &str = "__stravia_tool_result_content_kind";
/// Single source of truth for item-level protocol-native fidelity metadata keys.
pub const OPEN_RESPONSES_ITEM_FIELDS_META: &str = "__open_responses_item_fields";
pub const OPEN_RESPONSES_ITEM_META: &str = "__open_responses_item";
pub const OPEN_RESPONSES_CONTENT_META: &str = "__open_responses_content";
pub const GOOGLE_MEDIA_PART_META: &str = "__google_media_part";

const HISTORY_MARKER_RESTORED_META: &str = "__stravia_history_marker_restored";
const HISTORY_MARKER_REFERENCE_META: &str = "__stravia_history_marker_reference";
const CURRENT_RUN_PROJECTED_META: &str = "__stravia_current_run_projected";
const THINKING_SOURCE_META: &str = "__stravia_thinking_source";
const ARTIFACT_REFERENCES_META: &str = "__stravia_artifact_references";
const ANTHROPIC_CLEAR_AT_META: &str = "__stravia_anthropic_clear_at";
const TOOL_FEEDBACK_RESULT_META: &str = "__stravia_tool_feedback_result";
const INLINE_INSTRUCTION_META: &str = crate::protocol::ir::instructions::INLINE_BOUNDARY;
const RESPONSE_HISTORY_GROUP_META: &str =
    crate::protocol::ir::response::RESPONSE_HISTORY_GROUP_META;

static BOOL_TRUE_VALUE: Value = Value::Bool(true);
static BOOL_FALSE_VALUE: Value = Value::Bool(false);

fn bool_value_ref(flag: bool) -> &'static Value {
    if flag {
        &BOOL_TRUE_VALUE
    } else {
        &BOOL_FALSE_VALUE
    }
}

fn protocol_native_key_owner(key: &str) -> Option<Protocol> {
    match key {
        OPEN_RESPONSES_ITEM_FIELDS_META
        | OPEN_RESPONSES_ITEM_META
        | OPEN_RESPONSES_CONTENT_META => Some(Protocol::OpenResponses),
        GOOGLE_MEDIA_PART_META => Some(Protocol::GoogleGemini),
        _ => None,
    }
}

/// Platform runtime internal metadata (Zone 1B of `AiItemMetadata`).
///
/// Stores well-known `__stravia_*` runtime flags and bookkeeping values as
/// typed fields so they never enter `object_extensions()` /
/// `into_object_extensions()` and cannot leak onto upstream wires or require
/// per-vendor string whitelists.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct AiItemInternalMeta {
    pub inline_instruction: Option<bool>,
    // 长历史的多数条目只用一两个标记。空槽不内联整个 Value，分叉快照
    // 共用只读值，仅在移除或替换时按需交还所有权。
    response_history_group: Option<Arc<Value>>,
    pub verified_history_replay: Option<bool>,
    tool_result_content_kind: Option<Arc<Value>>,
    pub tool_feedback_result: Option<bool>,
    anthropic_clear_at: Option<Arc<Value>>,
    pub history_marker_restored: Option<bool>,
    history_marker_reference: Option<Arc<Value>>,
    pub current_run_projected: Option<bool>,
    thinking_source: Option<Arc<Value>>,
    artifact_references: Option<Arc<Value>>,
}

impl AiItemInternalMeta {
    pub fn is_empty(&self) -> bool {
        self.serialized_len() == 0
    }

    pub fn response_history_group(&self) -> Option<&str> {
        self.response_history_group
            .as_deref()
            .and_then(Value::as_str)
    }

    pub fn tool_result_content_kind(&self) -> Option<&str> {
        self.tool_result_content_kind
            .as_deref()
            .and_then(Value::as_str)
    }

    pub fn anthropic_clear_at(&self) -> Option<&str> {
        self.anthropic_clear_at.as_deref().and_then(Value::as_str)
    }

    pub fn history_marker_reference(&self) -> Option<&str> {
        self.history_marker_reference
            .as_deref()
            .and_then(Value::as_str)
    }

    pub fn thinking_source(&self) -> Option<&Map<String, Value>> {
        self.thinking_source.as_deref().and_then(Value::as_object)
    }

    pub fn artifact_references(&self) -> Option<&Value> {
        self.artifact_references.as_deref()
    }

    pub fn iter_values(&self) -> impl Iterator<Item = (&'static str, &Value)> {
        [
            self.inline_instruction
                .map(|b| (INLINE_INSTRUCTION_META, bool_value_ref(b))),
            self.response_history_group
                .as_deref()
                .map(|v| (RESPONSE_HISTORY_GROUP_META, v)),
            self.verified_history_replay
                .map(|b| (VERIFIED_HISTORY_REPLAY_META, bool_value_ref(b))),
            self.tool_result_content_kind
                .as_deref()
                .map(|v| (TOOL_RESULT_CONTENT_KIND_META, v)),
            self.tool_feedback_result
                .map(|b| (TOOL_FEEDBACK_RESULT_META, bool_value_ref(b))),
            self.anthropic_clear_at
                .as_deref()
                .map(|v| (ANTHROPIC_CLEAR_AT_META, v)),
            self.history_marker_restored
                .map(|b| (HISTORY_MARKER_RESTORED_META, bool_value_ref(b))),
            self.history_marker_reference
                .as_deref()
                .map(|v| (HISTORY_MARKER_REFERENCE_META, v)),
            self.current_run_projected
                .map(|b| (CURRENT_RUN_PROJECTED_META, bool_value_ref(b))),
            self.thinking_source
                .as_deref()
                .map(|v| (THINKING_SOURCE_META, v)),
            self.artifact_references
                .as_deref()
                .map(|v| (ARTIFACT_REFERENCES_META, v)),
        ]
        .into_iter()
        .flatten()
    }

    fn serialized_len(&self) -> usize {
        usize::from(self.inline_instruction.is_some())
            + usize::from(self.response_history_group.is_some())
            + usize::from(self.verified_history_replay.is_some())
            + usize::from(self.tool_result_content_kind.is_some())
            + usize::from(self.tool_feedback_result.is_some())
            + usize::from(self.anthropic_clear_at.is_some())
            + usize::from(self.history_marker_restored.is_some())
            + usize::from(self.history_marker_reference.is_some())
            + usize::from(self.current_run_projected.is_some())
            + usize::from(self.thinking_source.is_some())
            + usize::from(self.artifact_references.is_some())
    }

    fn get_value(&self, key: &str) -> Option<&Value> {
        match key {
            INLINE_INSTRUCTION_META => self.inline_instruction.map(bool_value_ref),
            RESPONSE_HISTORY_GROUP_META => self.response_history_group.as_deref(),
            VERIFIED_HISTORY_REPLAY_META => self.verified_history_replay.map(bool_value_ref),
            TOOL_RESULT_CONTENT_KIND_META => self.tool_result_content_kind.as_deref(),
            TOOL_FEEDBACK_RESULT_META => self.tool_feedback_result.map(bool_value_ref),
            ANTHROPIC_CLEAR_AT_META => self.anthropic_clear_at.as_deref(),
            HISTORY_MARKER_RESTORED_META => self.history_marker_restored.map(bool_value_ref),
            HISTORY_MARKER_REFERENCE_META => self.history_marker_reference.as_deref(),
            CURRENT_RUN_PROJECTED_META => self.current_run_projected.map(bool_value_ref),
            THINKING_SOURCE_META => self.thinking_source.as_deref(),
            ARTIFACT_REFERENCES_META => self.artifact_references.as_deref(),
            _ => None,
        }
    }

    fn remove_value(&mut self, key: &str) -> Option<Value> {
        match key {
            INLINE_INSTRUCTION_META => self.inline_instruction.take().map(Value::Bool),
            RESPONSE_HISTORY_GROUP_META => {
                self.response_history_group.take().map(Arc::unwrap_or_clone)
            }
            VERIFIED_HISTORY_REPLAY_META => self.verified_history_replay.take().map(Value::Bool),
            TOOL_RESULT_CONTENT_KIND_META => self
                .tool_result_content_kind
                .take()
                .map(Arc::unwrap_or_clone),
            TOOL_FEEDBACK_RESULT_META => self.tool_feedback_result.take().map(Value::Bool),
            ANTHROPIC_CLEAR_AT_META => self.anthropic_clear_at.take().map(Arc::unwrap_or_clone),
            HISTORY_MARKER_RESTORED_META => self.history_marker_restored.take().map(Value::Bool),
            HISTORY_MARKER_REFERENCE_META => self
                .history_marker_reference
                .take()
                .map(Arc::unwrap_or_clone),
            CURRENT_RUN_PROJECTED_META => self.current_run_projected.take().map(Value::Bool),
            THINKING_SOURCE_META => self.thinking_source.take().map(Arc::unwrap_or_clone),
            ARTIFACT_REFERENCES_META => self.artifact_references.take().map(Arc::unwrap_or_clone),
            _ => None,
        }
    }

    /// Try to store a known platform runtime key if its JSON value satisfies
    /// the typed invariant. Returns `Err(value)` when the key is unknown or
    /// malformed; `route_non_graph_field` drops malformed/unknown `__stravia_*`
    /// keys instead of letting them escape into `extensions`.
    fn try_insert_value(&mut self, key: &str, value: Value) -> Result<Option<Value>, Value> {
        match key {
            INLINE_INSTRUCTION_META => match value {
                Value::Bool(b) => Ok(self.inline_instruction.replace(b).map(Value::Bool)),
                other => {
                    self.inline_instruction = None;
                    Err(other)
                }
            },
            RESPONSE_HISTORY_GROUP_META => {
                if value.is_string() {
                    Ok(self
                        .response_history_group
                        .replace(Arc::new(value))
                        .map(Arc::unwrap_or_clone))
                } else {
                    self.response_history_group = None;
                    Err(value)
                }
            }
            VERIFIED_HISTORY_REPLAY_META => match value {
                Value::Bool(b) => Ok(self.verified_history_replay.replace(b).map(Value::Bool)),
                other => {
                    self.verified_history_replay = None;
                    Err(other)
                }
            },
            TOOL_RESULT_CONTENT_KIND_META => {
                if value.is_string() {
                    Ok(self
                        .tool_result_content_kind
                        .replace(Arc::new(value))
                        .map(Arc::unwrap_or_clone))
                } else {
                    self.tool_result_content_kind = None;
                    Err(value)
                }
            }
            TOOL_FEEDBACK_RESULT_META => match value {
                Value::Bool(b) => Ok(self.tool_feedback_result.replace(b).map(Value::Bool)),
                other => {
                    self.tool_feedback_result = None;
                    Err(other)
                }
            },
            ANTHROPIC_CLEAR_AT_META => {
                if matches!(value.as_str(), Some("next_user_message" | "never")) {
                    Ok(self
                        .anthropic_clear_at
                        .replace(Arc::new(value))
                        .map(Arc::unwrap_or_clone))
                } else {
                    self.anthropic_clear_at = None;
                    Err(value)
                }
            }
            HISTORY_MARKER_RESTORED_META => match value {
                Value::Bool(b) => Ok(self.history_marker_restored.replace(b).map(Value::Bool)),
                other => {
                    self.history_marker_restored = None;
                    Err(other)
                }
            },
            HISTORY_MARKER_REFERENCE_META => {
                if value.as_str().is_some_and(|s| !s.is_empty()) {
                    Ok(self
                        .history_marker_reference
                        .replace(Arc::new(value))
                        .map(Arc::unwrap_or_clone))
                } else {
                    self.history_marker_reference = None;
                    Err(value)
                }
            }
            CURRENT_RUN_PROJECTED_META => match value {
                Value::Bool(b) => Ok(self.current_run_projected.replace(b).map(Value::Bool)),
                other => {
                    self.current_run_projected = None;
                    Err(other)
                }
            },
            THINKING_SOURCE_META => {
                if value.is_object() {
                    Ok(self
                        .thinking_source
                        .replace(Arc::new(value))
                        .map(Arc::unwrap_or_clone))
                } else {
                    self.thinking_source = None;
                    Err(value)
                }
            }
            ARTIFACT_REFERENCES_META => Ok(self
                .artifact_references
                .replace(Arc::new(value))
                .map(Arc::unwrap_or_clone)),
            _ => Err(value),
        }
    }
}

/// Protocol-native fidelity bag (Zone 2 of `AiItemMetadata`).
///
/// Holds same-protocol wire fidelity snapshots (such as Open Responses
/// `__open_responses_item_fields` / `__open_responses_item` /
/// `__open_responses_content` and Google `__google_media_part`) tagged with
/// `source_protocol`. Excluded from `object_extensions()` so cross-protocol
/// encoders never see foreign fidelity bags, while same-protocol codecs and
/// credential redaction can inspect and transform them through one contract.
#[derive(Debug, Clone, PartialEq)]
pub struct ProtocolNativeItemMeta {
    pub source_protocol: Protocol,
    pub fields: Map<String, Value>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AgentMessagePart {
    Text(String),
    EncryptedContent(String),
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct AgentMessageBlock {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub id: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub author: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub recipient: Option<String>,
    pub content: Vec<AgentMessagePart>,
}

impl AgentMessageBlock {
    pub fn is_sealed(&self) -> bool {
        self.content
            .iter()
            .any(|part| matches!(part, AgentMessagePart::EncryptedContent(_)))
    }

    /// 只生成降级时新增的正文，不读取密文或修改原生身份。
    pub fn projection_header(&self) -> Option<String> {
        if self.is_sealed() {
            return None;
        }
        let first = self.content.iter().find_map(|part| match part {
            AgentMessagePart::Text(value) if !value.trim().is_empty() => Some(value.trim_start()),
            _ => None,
        });
        // 仅首行可开启路由头；正文中的引用（即使没有 Payload:）不属于路由。
        if first.is_some_and(|value| {
            [
                "[agent_message ",
                "<agent_message",
                "From:",
                "To:",
                "Sender:",
                "Recipient:",
            ]
            .iter()
            .any(|prefix| value.starts_with(prefix))
        }) {
            return None;
        }
        let from = self.author.as_deref().unwrap_or_default().trim();
        let to = self.recipient.as_deref().unwrap_or_default().trim();
        if from.is_empty() && to.is_empty() {
            return None;
        }
        let label = |value: &str| {
            value.replace(
                |c: char| c.is_control() || c.is_whitespace() || matches!(c, '[' | ']' | '='),
                "_",
            )
        };
        Some(format!(
            "[agent_message from={} to={}]\n",
            label(from),
            label(to)
        ))
    }

    fn user_text(&self) -> Option<String> {
        if self.is_sealed() {
            return None;
        }
        let mut text = self.projection_header().unwrap_or_default();
        for part in &self.content {
            if let AgentMessagePart::Text(value) = part {
                text.push_str(value);
            }
        }
        Some(text)
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum ContentBlock {
    AgentMessage(Box<AgentMessageBlock>),
    // ── Text ─────────────────────────────────────────────────────────────────
    Text {
        text: Arc<String>,
        #[serde(skip_serializing_if = "Option::is_none")]
        cache_control: Option<CacheControl>,
    },

    // ── Multimodal ───────────────────────────────────────────────────────────
    Image {
        source: MediaSource,
        #[serde(skip_serializing_if = "Option::is_none")]
        detail: Option<String>,
        #[serde(skip_serializing_if = "Option::is_none")]
        cache_control: Option<CacheControl>,
    },
    Audio {
        source: MediaSource,
    },
    File {
        source: MediaSource,
        #[serde(skip_serializing_if = "Option::is_none")]
        media_type: Option<String>,
    },
    Video {
        source: MediaSource,
        #[serde(skip_serializing_if = "Option::is_none")]
        media_type: Option<String>,
    },

    // ── Reasoning / thinking ─────────────────────────────────────────────────
    /// Extended thinking output (Anthropic `ThinkingBlockParam`, Google `thought=true`).
    Thinking {
        thinking: String,
        #[serde(skip_serializing_if = "Option::is_none")]
        signature: Option<String>,
    },
    /// Dated Open Responses reasoning item with summary and full content kept distinct.
    Reasoning {
        summary: Vec<String>,
        content: Vec<String>,
        #[serde(skip_serializing_if = "Option::is_none")]
        encrypted_content: Option<String>,
    },
    /// Native opaque Responses context state, distinct from protected reasoning.
    Compaction {
        encrypted_content: String,
    },
    /// Codex remote-v2 request control at its position in the input window.
    CompactionTrigger {},
    /// Mid-conversation Open Responses `configuration_update` control item.
    ConfigurationUpdate(Box<ConfigurationUpdate>),
    /// Responses tool discovery carries an extensible, opaque wire object.
    ToolSearchCall {
        raw: Value,
    },
    ToolSearchOutput {
        raw: Value,
    },
    /// Redacted thinking block (Anthropic `RedactedThinkingBlockParam`).
    RedactedThinking {
        data: String,
    },
    /// Protocol-agnostic Platform Tool activity block (live or terminal).
    PlatformToolActivity(super::PlatformToolActivity),

    // ── Tool calls ────────────────────────────────────────────────────────────
    ToolUse {
        id: ToolCallId,
        name: String,
        input: Value,
        #[serde(skip_serializing_if = "Option::is_none")]
        cache_control: Option<CacheControl>,
    },
    ToolResult {
        tool_use_id: ToolCallId,
        content: Value,
        /// Absent only in history written before payload semantics were recorded.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        content_kind: Option<ToolResultContentKind>,
        #[serde(skip_serializing_if = "Option::is_none")]
        is_error: Option<bool>,
        #[serde(skip_serializing_if = "Option::is_none")]
        cache_control: Option<CacheControl>,
    },

    // ── Server-side tools (Anthropic) ────────────────────────────────────────
    /// A server-executed tool call (Anthropic `ServerToolUseBlockParam`,
    /// Google `Part.toolCall`).
    ServerToolUse {
        id: ToolCallId,
        /// Tool name (e.g. `"web_search"`, `"code_execution"`).
        name: String,
        input: Value,
        /// Discriminator for the tool type (e.g. `"web_search"`, `"bash"`).
        #[serde(skip_serializing_if = "Option::is_none")]
        server_type: Option<String>,
        #[serde(skip_serializing_if = "Option::is_none")]
        cache_control: Option<CacheControl>,
    },
    /// Result from a server-executed tool.
    ServerToolResult {
        tool_use_id: ToolCallId,
        content: Value,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        content_kind: Option<ToolResultContentKind>,
        /// Discriminator matching the originating `ServerToolUse.server_type`.
        #[serde(skip_serializing_if = "Option::is_none")]
        server_type: Option<String>,
        #[serde(skip_serializing_if = "Option::is_none")]
        cache_control: Option<CacheControl>,
    },

    // ── Documents / search ────────────────────────────────────────────────────
    /// A document block (Anthropic `DocumentBlockParam`).
    Document {
        source: DocumentSource,
        #[serde(skip_serializing_if = "Option::is_none")]
        title: Option<String>,
        #[serde(skip_serializing_if = "Option::is_none")]
        context: Option<String>,
        #[serde(skip_serializing_if = "Option::is_none")]
        cache_control: Option<CacheControl>,
    },
    /// A search result block (Anthropic `SearchResultBlockParam`).
    SearchResult {
        content: Vec<ContentBlock>,
        source: String,
        title: String,
        #[serde(skip_serializing_if = "Option::is_none")]
        cache_control: Option<CacheControl>,
    },

    // ── Citations ─────────────────────────────────────────────────────────────
    /// A citation block (Anthropic citations, OpenAI Responses annotations).
    Citation {
        cited_text: String,
        source: Value,
    },

    // ── Code execution ───────────────────────────────────────────────────────
    /// Executable code produced by the model (Google `Part.executableCode`).
    ExecutableCode {
        code: String,
        #[serde(skip_serializing_if = "Option::is_none")]
        language: Option<String>,
        #[serde(skip_serializing_if = "Option::is_none")]
        id: Option<String>,
    },
    /// Code execution result (Google `Part.codeExecutionResult`,
    /// Anthropic `CodeExecutionResultBlockParam`).
    CodeExecutionResult {
        return_code: i32,
        stdout: String,
        stderr: String,
        #[serde(skip_serializing_if = "Option::is_none")]
        id: Option<String>,
    },

    // ── Container ────────────────────────────────────────────────────────────
    /// Container file upload (Anthropic `ContainerUploadBlockParam`).
    ContainerUpload {
        file_id: String,
        #[serde(skip_serializing_if = "Option::is_none")]
        cache_control: Option<CacheControl>,
    },

    // ── Refusal ───────────────────────────────────────────────────────────────
    /// Model refusal (OpenAI `content_filter` / Anthropic `stop_reason = "refusal"`).
    Refusal {
        refusal: String,
    },

    // ── Fallback ─────────────────────────────────────────────────────────────
    /// A raw JSON block that the codec does not understand.  Preserved for
    /// pass-through and future extension.
    Unknown {
        raw: Value,
    },
}

impl ContentBlock {
    pub fn as_text(&self) -> Option<&str> {
        if let Self::Text { text, .. } = self {
            Some(text)
        } else {
            None
        }
    }

    pub fn is_tool_use(&self) -> bool {
        matches!(self, Self::ToolUse { .. } | Self::ServerToolUse { .. })
    }

    pub fn is_tool_result(&self) -> bool {
        matches!(
            self,
            Self::ToolResult { .. } | Self::ServerToolResult { .. }
        )
    }
}

/// Message content — shared plain text or a typed block list.
/// Use `Arc::make_mut` before editing shared text; JSON remains a string.
#[derive(Debug, Clone, Serialize)]
#[serde(untagged)]
pub enum MessageContent {
    Text(Arc<String>),
    Blocks(Vec<ContentBlock>),
}

impl<'de> Deserialize<'de> for MessageContent {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        struct ContentVisitor;

        impl<'de> serde::de::Visitor<'de> for ContentVisitor {
            type Value = MessageContent;

            fn expecting(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
                formatter.write_str("a text string or an array of content blocks")
            }

            fn visit_str<E: serde::de::Error>(self, value: &str) -> Result<Self::Value, E> {
                Ok(MessageContent::Text(value.to_owned().into()))
            }

            fn visit_string<E: serde::de::Error>(self, value: String) -> Result<Self::Value, E> {
                // Untagged buffering borrows an owned Value string and copies it.
                Ok(MessageContent::Text(value.into()))
            }

            fn visit_seq<A: serde::de::SeqAccess<'de>>(
                self,
                mut sequence: A,
            ) -> Result<Self::Value, A::Error> {
                // JSON 流通常没有 size_hint；常见的单块消息只分配一个槽位。
                let Some(first) = sequence.next_element()? else {
                    return Ok(MessageContent::Blocks(Vec::new()));
                };
                let mut blocks = Vec::with_capacity(1 + sequence.size_hint().unwrap_or(0).min(256));
                blocks.push(first);
                while let Some(block) = sequence.next_element()? {
                    blocks.push(block);
                }
                Ok(MessageContent::Blocks(blocks))
            }
        }

        deserializer.deserialize_any(ContentVisitor)
    }
}

impl MessageContent {
    pub fn to_text(&self) -> String {
        match self {
            Self::Text(t) => t.as_ref().clone(),
            Self::Blocks(bs) => bs
                .iter()
                .filter_map(|b| b.as_text())
                .collect::<Vec<_>>()
                .join(""),
        }
    }
}

// ── Message ───────────────────────────────────────────────────────────────────

#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(transparent)]
pub struct CanonicalItemId(String);

#[derive(Debug, Clone, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(transparent)]
pub struct ToolCallId(String);

#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(transparent)]
pub struct ItemReference(String);

macro_rules! identity {
    ($name:ident) => {
        impl $name {
            pub fn new(value: impl Into<String>) -> Self {
                Self(value.into())
            }
            pub fn as_str(&self) -> &str {
                &self.0
            }
        }
    };
}
identity!(CanonicalItemId);
identity!(ToolCallId);
identity!(ItemReference);

impl std::borrow::Borrow<str> for ItemReference {
    fn borrow(&self) -> &str {
        self.as_str()
    }
}
impl std::borrow::Borrow<str> for ToolCallId {
    fn borrow(&self) -> &str {
        self.as_str()
    }
}
impl std::ops::Deref for ToolCallId {
    type Target = str;
    fn deref(&self) -> &str {
        self.as_str()
    }
}
impl AsRef<str> for ToolCallId {
    fn as_ref(&self) -> &str {
        self.as_str()
    }
}
impl std::fmt::Display for ToolCallId {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str(self.as_str())
    }
}
impl From<String> for ToolCallId {
    fn from(value: String) -> Self {
        Self(value)
    }
}
impl From<&str> for ToolCallId {
    fn from(value: &str) -> Self {
        Self(value.to_owned())
    }
}
impl ToolCallId {
    pub fn into_string(self) -> String {
        self.0
    }
}
impl PartialEq<str> for ToolCallId {
    fn eq(&self, other: &str) -> bool {
        self.as_str() == other
    }
}
impl PartialEq<&str> for ToolCallId {
    fn eq(&self, other: &&str) -> bool {
        self.as_str() == *other
    }
}
impl PartialEq<String> for ToolCallId {
    fn eq(&self, other: &String) -> bool {
        self.as_str() == other
    }
}
impl PartialEq<ToolCallId> for String {
    fn eq(&self, other: &ToolCallId) -> bool {
        self == other.as_str()
    }
}

/// 3-zone lossless item metadata:
///
/// 1. **Typed graph & platform runtime internal state** (`id`, `reference`,
///    `status`, `provenance`, `audience`, `tool_output_kind`, `internal`).
///    Excluded from `object_extensions()` / `into_object_extensions()`.
/// 2. **Protocol-native fidelity bag** (`protocol_native`), tagged with
///    `source_protocol`. Retained and redacted on same-protocol paths; dropped
///    automatically on cross-protocol projection; excluded from
///    `object_extensions()`.
/// 3. **External / vendor extensions** (`extensions`) plus legacy `opaque`
///    non-object metadata. Ordinary unknown fields remain byte-for-byte
///    equivalent JSON values, while malformed/unknown `__stravia_*` internal
///    keys and conflicting Zone 2 owner keys are dropped instead of escaping
///    into `extensions`.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct AiItemMetadata {
    id: Option<CanonicalItemId>,
    reference: Option<ItemReference>,
    status: Option<AiItemStatus>,
    provenance: Option<AiItemProvenance>,
    audience: Option<AiItemAudience>,
    tool_output_kind: Option<ToolOutputKind>,
    internal: AiItemInternalMeta,
    protocol_native: Option<ProtocolNativeItemMeta>,
    extensions: Map<String, Value>,
    opaque: Option<Value>,
}

impl From<Value> for AiItemMetadata {
    fn from(value: Value) -> Self {
        let Value::Object(mut fields) = value else {
            return Self {
                opaque: Some(value),
                ..Self::default()
            };
        };
        if fields.is_empty() {
            return Self::default();
        }
        let id = if fields
            .get("id")
            .and_then(Value::as_str)
            .is_some_and(|id| !id.is_empty())
        {
            match fields.remove("id") {
                Some(Value::String(id)) => Some(CanonicalItemId(id)),
                _ => unreachable!(),
            }
        } else {
            None
        };
        let reference = if fields
            .get("__open_responses_item_reference")
            .and_then(Value::as_str)
            .is_some_and(|reference| !reference.is_empty())
        {
            match fields.remove("__open_responses_item_reference") {
                Some(Value::String(reference)) => Some(ItemReference(reference)),
                _ => unreachable!(),
            }
        } else {
            None
        };
        let status = fields
            .get("status")
            .and_then(Value::as_str)
            .and_then(|s| match s {
                "in_progress" => Some(AiItemStatus::InProgress),
                "completed" => Some(AiItemStatus::Completed),
                "incomplete" => Some(AiItemStatus::Incomplete),
                "failed" => Some(AiItemStatus::Failed),
                _ => None,
            });
        if status.is_some() {
            fields.remove("status");
        }
        let provenance = fields
            .get("provenance")
            .and_then(Value::as_str)
            .and_then(|s| match s {
                "client" => Some(AiItemProvenance::Client),
                "provider" => Some(AiItemProvenance::Provider),
                "platform" => Some(AiItemProvenance::Platform),
                _ => None,
            });
        if provenance.is_some() {
            fields.remove("provenance");
        }
        let audience = fields
            .get("audience")
            .and_then(Value::as_str)
            .and_then(|s| match s {
                "client" => Some(AiItemAudience::Client),
                "provider" => Some(AiItemAudience::Provider),
                "internal" => Some(AiItemAudience::Internal),
                _ => None,
            });
        if audience.is_some() {
            fields.remove("audience");
        }
        let tool_output_kind = fields
            .get("tool_output_kind")
            .and_then(Value::as_str)
            .and_then(|s| match s {
                "function" => Some(ToolOutputKind::Function),
                "custom" => Some(ToolOutputKind::Custom),
                _ => None,
            });
        if tool_output_kind.is_some() {
            fields.remove("tool_output_kind");
        }
        let mut meta = Self {
            id,
            reference,
            status,
            provenance,
            audience,
            tool_output_kind,
            internal: AiItemInternalMeta::default(),
            protocol_native: None,
            extensions: Map::new(),
            opaque: None,
        };
        for (key, value) in fields {
            meta.route_non_graph_field(key, value);
        }
        meta
    }
}

impl Serialize for AiItemMetadata {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        if let Some(opaque) = &self.opaque {
            return opaque.serialize(serializer);
        }
        let native_len = self
            .protocol_native
            .as_ref()
            .map_or(0, |native| native.fields.len());
        let count = self.extensions.len()
            + self.internal.serialized_len()
            + native_len
            + usize::from(self.reference.is_some())
            + usize::from(self.id.is_some())
            + usize::from(self.status.is_some())
            + usize::from(self.provenance.is_some())
            + usize::from(self.audience.is_some())
            + usize::from(self.tool_output_kind.is_some());
        let mut map = serializer.serialize_map(Some(count))?;
        for (key, value) in &self.extensions {
            map.serialize_entry(key, value)?;
        }
        for (key, value) in self.internal.iter_values() {
            map.serialize_entry(key, value)?;
        }
        if let Some(native) = &self.protocol_native {
            for (key, value) in &native.fields {
                map.serialize_entry(key, value)?;
            }
        }
        if let Some(id) = &self.id {
            map.serialize_entry("id", id)?;
        }
        if let Some(reference) = &self.reference {
            map.serialize_entry("__open_responses_item_reference", reference)?;
        }
        if let Some(status) = &self.status {
            map.serialize_entry("status", status)?;
        }
        if let Some(provenance) = &self.provenance {
            map.serialize_entry("provenance", provenance)?;
        }
        if let Some(audience) = &self.audience {
            map.serialize_entry("audience", audience)?;
        }
        if let Some(tool_output_kind) = &self.tool_output_kind {
            map.serialize_entry("tool_output_kind", tool_output_kind)?;
        }
        map.end()
    }
}

impl<'de> Deserialize<'de> for AiItemMetadata {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        Ok(Self::from(Value::deserialize(deserializer)?))
    }
}

impl AiItemMetadata {
    pub fn boxed(value: Value) -> Box<Self> {
        Box::new(Self::from(value))
    }

    /// Construct Zone 3 metadata strictly from untrusted external wire
    /// extensions. Drops reserved graph fields (`id`, `status`, `provenance`,
    /// `audience`, `tool_output_kind`, `__open_responses_item_reference`) and
    /// all `__`-prefixed keys so untrusted ingress can never elevate fields
    /// into Zone 1, Zone 1B, or Zone 2.
    pub fn from_external_extensions(fields: Map<String, Value>) -> Self {
        let extensions = fields
            .into_iter()
            .filter(|(key, _)| !key.starts_with("__") && !Self::is_graph_field(key))
            .collect();
        Self {
            extensions,
            ..Self::default()
        }
    }

    pub fn is_empty(&self) -> bool {
        self.opaque.is_none()
            && self.id.is_none()
            && self.reference.is_none()
            && self.status.is_none()
            && self.provenance.is_none()
            && self.audience.is_none()
            && self.tool_output_kind.is_none()
            && self.internal.serialized_len() == 0
            && self
                .protocol_native
                .as_ref()
                .is_none_or(|native| native.fields.is_empty())
            && self.extensions.is_empty()
    }

    pub fn is_reserved_graph_field(key: &str) -> bool {
        Self::is_graph_field(key)
    }

    pub fn id(&self) -> Option<&CanonicalItemId> {
        self.id.as_ref()
    }
    pub fn reference(&self) -> Option<&ItemReference> {
        self.reference.as_ref()
    }
    pub fn status(&self) -> Option<AiItemStatus> {
        self.status
    }
    pub fn provenance(&self) -> Option<AiItemProvenance> {
        self.provenance
    }
    pub fn audience(&self) -> Option<AiItemAudience> {
        self.audience
    }
    pub fn tool_output_kind(&self) -> Option<ToolOutputKind> {
        self.tool_output_kind
    }
    pub fn set_tool_output_kind(&mut self, kind: Option<ToolOutputKind>) {
        self.promote_opaque();
        self.extensions.remove("tool_output_kind");
        self.tool_output_kind = kind;
    }

    pub fn internal(&self) -> &AiItemInternalMeta {
        &self.internal
    }

    pub fn internal_mut(&mut self) -> &mut AiItemInternalMeta {
        self.promote_opaque();
        &mut self.internal
    }

    pub fn protocol_native(&self) -> Option<&ProtocolNativeItemMeta> {
        self.protocol_native.as_ref()
    }

    pub fn protocol_native_mut(&mut self) -> Option<&mut ProtocolNativeItemMeta> {
        self.protocol_native.as_mut()
    }

    pub fn protocol_native_for(&self, protocol: Protocol) -> Option<&Map<String, Value>> {
        self.protocol_native
            .as_ref()
            .filter(|native| native.source_protocol == protocol && !native.fields.is_empty())
            .map(|native| &native.fields)
    }

    pub fn has_foreign_protocol_native(&self, target: Protocol) -> bool {
        self.protocol_native
            .as_ref()
            .is_some_and(|native| native.source_protocol != target && !native.fields.is_empty())
    }

    pub fn strip_foreign_protocol_native(&mut self, target: Protocol) {
        if self
            .protocol_native
            .as_ref()
            .is_some_and(|native| native.source_protocol != target)
        {
            self.protocol_native = None;
        }
    }

    pub fn open_responses_item_fields(&self) -> Option<&Map<String, Value>> {
        self.protocol_native_for(Protocol::OpenResponses)
            .and_then(|fields| fields.get(OPEN_RESPONSES_ITEM_FIELDS_META))
            .and_then(Value::as_object)
    }

    pub fn remove_open_responses_item_fields(&mut self) -> Option<Value> {
        let removed = self
            .protocol_native
            .as_mut()
            .filter(|native| native.source_protocol == Protocol::OpenResponses)
            .and_then(|native| native.fields.remove(OPEN_RESPONSES_ITEM_FIELDS_META));
        if self
            .protocol_native
            .as_ref()
            .is_some_and(|native| native.fields.is_empty())
        {
            self.protocol_native = None;
        }
        removed.or_else(|| self.extensions.remove(OPEN_RESPONSES_ITEM_FIELDS_META))
    }

    fn route_non_graph_field(&mut self, key: String, value: Value) -> Option<Value> {
        match self.internal.try_insert_value(&key, value) {
            Ok(prev) => {
                let stale = self.extensions.remove(&key);
                prev.or(stale)
            }
            Err(value) => {
                if let Some(owner) = protocol_native_key_owner(&key) {
                    let can_store = self
                        .protocol_native
                        .as_ref()
                        .is_none_or(|native| native.source_protocol == owner);
                    if can_store {
                        let native =
                            self.protocol_native
                                .get_or_insert_with(|| ProtocolNativeItemMeta {
                                    source_protocol: owner,
                                    fields: Map::new(),
                                });
                        let prev = native.fields.insert(key.clone(), value);
                        let stale = self.extensions.remove(&key);
                        return prev.or(stale);
                    }
                    // Conflicting Zone 2 owner: drop instead of falling back into Zone 3.
                    return self.extensions.remove(&key);
                }
                if key.starts_with("__stravia_") {
                    // Malformed or unknown `__stravia_*` internal key: drop instead of polluting Zone 3.
                    return self.extensions.remove(&key);
                }
                self.extensions.insert(key, value)
            }
        }
    }

    pub fn get(&self, key: &str) -> Option<&Value> {
        if self.opaque.is_some()
            || (self.extensions.is_empty()
                && self.protocol_native.is_none()
                && self.internal.is_empty())
        {
            return None;
        }
        if let Some(value) = self.internal.get_value(key) {
            return Some(value);
        }
        if let Some(value) = self
            .protocol_native
            .as_ref()
            .and_then(|native| native.fields.get(key))
        {
            return Some(value);
        }
        self.extensions.get(key)
    }

    pub fn insert_extension(
        &mut self,
        key: impl Into<String>,
        value: Value,
    ) -> Result<Option<Value>, &'static str> {
        let key = key.into();
        if Self::is_graph_field(&key) {
            return Err("reserved item metadata field");
        }
        if self.opaque.is_some() {
            return Err("opaque item metadata requires an explicit graph write");
        }
        Ok(self.route_non_graph_field(key, value))
    }

    /// Core graph annotations may promote legacy metadata without discarding it.
    /// Ordinary protocol extensions must not implicitly change its JSON shape.
    pub fn insert_graph_extension(
        &mut self,
        key: impl Into<String>,
        value: Value,
    ) -> Result<Option<Value>, &'static str> {
        let key = key.into();
        if Self::is_graph_field(&key) {
            return Err("reserved item metadata field");
        }
        self.promote_opaque();
        Ok(self.route_non_graph_field(key, value))
    }

    fn is_graph_field(key: &str) -> bool {
        matches!(
            key,
            "id" | "status"
                | "provenance"
                | "audience"
                | "tool_output_kind"
                | "__open_responses_item_reference"
        )
    }

    fn promote_opaque(&mut self) {
        if let Some(opaque) = self.opaque.take() {
            self.extensions.insert("vendor_meta".into(), opaque);
        }
    }

    /// External / vendor extensions (Zone 3). Excludes typed graph fields,
    /// well-known platform internal flags (Zone 1B), and protocol-native
    /// fidelity bags (Zone 2).
    pub fn object_extensions(&self) -> Option<&Map<String, Value>> {
        self.opaque.is_none().then_some(&self.extensions)
    }

    /// Mutable access to external / vendor extensions (Zone 3).
    pub fn object_extensions_mut(&mut self) -> Option<&mut Map<String, Value>> {
        self.opaque.is_none().then_some(&mut self.extensions)
    }

    /// Borrow legacy non-object metadata without promoting it into graph fields.
    pub fn opaque_value(&self) -> Option<&Value> {
        self.opaque.as_ref()
    }

    /// Consume the external extension map (Zone 3) without exposing typed graph
    /// annotations, platform runtime internal flags (Zone 1B), or
    /// protocol-native fidelity bags (Zone 2).
    pub fn into_object_extensions(self) -> Option<Map<String, Value>> {
        self.opaque.is_none().then_some(self.extensions)
    }

    pub fn remove_extension(&mut self, key: &str) -> Result<Option<Value>, &'static str> {
        if Self::is_graph_field(key) {
            return Err("reserved item metadata field");
        }
        if self.opaque.is_some() {
            return Ok(None);
        }
        if let Some(value) = self.internal.remove_value(key) {
            return Ok(Some(value));
        }
        if let Some(native) = self.protocol_native.as_mut()
            && let Some(value) = native.fields.remove(key)
        {
            if native.fields.is_empty() {
                self.protocol_native = None;
            }
            return Ok(Some(value));
        }
        Ok(self.extensions.remove(key))
    }

    pub fn set_graph(
        &mut self,
        id: Option<CanonicalItemId>,
        status: Option<AiItemStatus>,
        provenance: AiItemProvenance,
        audience: AiItemAudience,
    ) {
        self.promote_opaque();
        self.extensions.remove("id");
        self.extensions.remove("__open_responses_item_reference");
        self.extensions.remove("status");
        if let Some(id) = id.filter(|id| !id.0.is_empty()) {
            self.id = Some(id);
        }
        if let Some(status) = status {
            self.status = Some(status);
        }
        self.extensions.remove("provenance");
        self.extensions.remove("audience");
        self.provenance = Some(provenance);
        self.audience = Some(audience);
    }
}

#[derive(Debug, Clone, Serialize)]
pub struct AiItem {
    pub role: Role,
    pub content: MessageContent,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub tool_calls: Option<Vec<ToolCall>>,
    /// The `tool_call_id` this result answers.  Required for `Role::Tool` messages.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub tool_call_id: Option<ToolCallId>,
    /// Provider-specific extras for this individual message (e.g. Anthropic
    /// `cache_control` on `system` array items).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub meta: Option<Box<AiItemMetadata>>,
}

#[derive(Deserialize)]
struct AiItemWire {
    role: Role,
    content: MessageContent,
    #[serde(default)]
    tool_calls: Option<Vec<ToolCall>>,
    #[serde(default)]
    tool_call_id: Option<ToolCallId>,
    #[serde(default, deserialize_with = "deserialize_raw_meta")]
    meta: Option<Value>,
}

fn deserialize_raw_meta<'de, D: Deserializer<'de>>(
    deserializer: D,
) -> Result<Option<Value>, D::Error> {
    match Value::deserialize(deserializer)? {
        Value::Object(fields) if fields.is_empty() => Ok(None),
        value => Ok(Some(value)),
    }
}

impl<'de> Deserialize<'de> for AiItem {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let mut wire = AiItemWire::deserialize(deserializer)?;
        let mut upgraded_custom_output = false;
        let mut stripped_legacy_key = false;

        if let Some(Value::Object(ref mut fields)) = wire.meta {
            let legacy_or = fields.remove(LEGACY_OPEN_RESPONSES_CUSTOM_TOOL_META);
            let legacy_devin = fields.remove(LEGACY_DEVIN_CUSTOM_TOOL_META);
            stripped_legacy_key = legacy_or.is_some() || legacy_devin.is_some();

            if legacy_or.as_ref().and_then(Value::as_bool) == Some(true) {
                if let Some(calls) = wire.tool_calls.as_mut() {
                    for call in calls {
                        call.format = ToolArgumentsFormat::PlainText;
                    }
                }
                if wire.role == Role::Tool {
                    upgraded_custom_output = true;
                }
            }
            if legacy_devin.as_ref().and_then(Value::as_bool) == Some(true)
                && let Some(calls) = wire.tool_calls.as_mut()
            {
                for call in calls {
                    if call.format.is_json() {
                        call.format = ToolArgumentsFormat::PlainText;
                        if let Ok(Value::Object(mut obj)) =
                            serde_json::from_str::<Value>(&call.arguments)
                            && let Some(Value::String(input)) = obj.remove("input")
                        {
                            call.arguments = input;
                        }
                    }
                }
            }
        }

        let meta = match wire.meta {
            Some(Value::Object(fields))
                if stripped_legacy_key && fields.is_empty() && !upgraded_custom_output =>
            {
                None
            }
            Some(value) => {
                let mut boxed = AiItemMetadata::boxed(value);
                if upgraded_custom_output {
                    boxed.set_tool_output_kind(Some(ToolOutputKind::Custom));
                }
                Some(boxed)
            }
            None => None,
        };

        Ok(Self {
            role: wire.role,
            content: wire.content,
            tool_calls: wire.tool_calls,
            tool_call_id: wire.tool_call_id,
            meta,
        })
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AiItemStatus {
    InProgress,
    Completed,
    Incomplete,
    Failed,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AiItemProvenance {
    Client,
    Provider,
    Platform,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AiItemAudience {
    Client,
    Provider,
    Internal,
}

impl AiItemProvenance {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Client => "client",
            Self::Provider => "provider",
            Self::Platform => "platform",
        }
    }
}

impl AiItemAudience {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Client => "client",
            Self::Provider => "provider",
            Self::Internal => "internal",
        }
    }
}

impl AiItemStatus {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::InProgress => "in_progress",
            Self::Completed => "completed",
            Self::Incomplete => "incomplete",
            Self::Failed => "failed",
        }
    }
}

impl AiItem {
    pub fn agent_message_ref(&self) -> Option<&AgentMessageBlock> {
        match &self.content {
            MessageContent::Blocks(blocks) => match blocks.as_slice() {
                [ContentBlock::AgentMessage(message)] => Some(message),
                _ => None,
            },
            _ => None,
        }
    }

    /// 仅在不支持原生历史项的出站边界调用，不能把密文投影为空消息。
    pub fn project_agent_message(&mut self) -> Result<(), &'static str> {
        if let Some(message) = self.agent_message_ref() {
            let text = message
                .user_text()
                .ok_or("sealed_agent_message_unsupported")?;
            self.role = Role::User;
            self.content = MessageContent::Text(text.into());
            self.meta = None;
        }
        Ok(())
    }

    pub fn join_custom_tool_text(&mut self) {
        if self.is_custom_tool_output()
            && let MessageContent::Blocks(blocks) = &self.content
            && blocks.len() > 1
            && blocks
                .iter()
                .all(|b| matches!(b, ContentBlock::Text { .. }))
        {
            let mut joined = String::new();
            for block in blocks {
                if let ContentBlock::Text { text, .. } = block {
                    joined.push_str(text);
                }
            }
            self.content = MessageContent::Text(joined.into());
        }
    }
    pub fn is_compaction(&self) -> bool {
        matches!(&self.content, MessageContent::Blocks(blocks)
            if matches!(blocks.as_slice(), [ContentBlock::Compaction { .. }]))
    }

    pub fn is_compaction_trigger(&self) -> bool {
        matches!(&self.content, MessageContent::Blocks(blocks)
            if matches!(blocks.as_slice(), [ContentBlock::CompactionTrigger {}]))
    }

    pub fn tool_search_payload(&self) -> Option<&Value> {
        match &self.content {
            MessageContent::Blocks(blocks) => match blocks.as_slice() {
                [ContentBlock::ToolSearchCall { raw } | ContentBlock::ToolSearchOutput { raw }] => {
                    Some(raw)
                }
                _ => None,
            },
            _ => None,
        }
    }

    pub fn is_configuration_update(&self) -> bool {
        matches!(&self.content, MessageContent::Blocks(blocks)
            if matches!(blocks.as_slice(), [ContentBlock::ConfigurationUpdate(_)]))
    }

    pub fn configuration_update_ref(&self) -> Option<&ConfigurationUpdate> {
        let MessageContent::Blocks(blocks) = &self.content else {
            return None;
        };
        match blocks.as_slice() {
            [ContentBlock::ConfigurationUpdate(update)] => Some(update),
            _ => None,
        }
    }

    pub fn configuration_update_mut(&mut self) -> Option<&mut ConfigurationUpdate> {
        let MessageContent::Blocks(blocks) = &mut self.content else {
            return None;
        };
        match blocks.as_mut_slice() {
            [ContentBlock::ConfigurationUpdate(update)] => Some(update),
            _ => None,
        }
    }

    pub fn configuration_update(update: ConfigurationUpdate) -> Self {
        Self {
            role: Role::System,
            content: MessageContent::Blocks(vec![ContentBlock::ConfigurationUpdate(Box::new(
                update,
            ))]),
            tool_calls: None,
            tool_call_id: None,
            meta: None,
        }
    }

    pub fn canonical_id(&self) -> Option<&CanonicalItemId> {
        self.meta
            .as_ref()?
            .id()
            .filter(|id| !id.as_str().is_empty())
    }

    pub fn id_ref(&self) -> Option<&str> {
        self.canonical_id().map(CanonicalItemId::as_str)
    }

    pub fn status(&self) -> Option<AiItemStatus> {
        self.meta.as_ref()?.status()
    }

    pub fn item_reference(&self) -> Option<&ItemReference> {
        self.meta.as_ref()?.reference()
    }

    pub fn with_graph_metadata(
        mut self,
        id: Option<String>,
        status: Option<AiItemStatus>,
        provenance: AiItemProvenance,
        audience: AiItemAudience,
    ) -> Self {
        self.set_graph_metadata(id, status, provenance, audience);
        self
    }

    pub fn set_graph_metadata(
        &mut self,
        id: Option<String>,
        status: Option<AiItemStatus>,
        provenance: AiItemProvenance,
        audience: AiItemAudience,
    ) {
        self.meta.get_or_insert_with(Default::default).set_graph(
            id.map(CanonicalItemId::new),
            status,
            provenance,
            audience,
        );
    }
    pub fn output_text(text: impl Into<String>) -> Self {
        Self {
            role: Role::Assistant,
            content: MessageContent::Text(std::sync::Arc::new(text.into())),
            tool_calls: None,
            tool_call_id: None,
            meta: None,
        }
    }

    pub fn thinking(text: impl Into<String>, signature: Option<String>) -> Self {
        Self {
            role: Role::Assistant,
            content: MessageContent::Blocks(vec![ContentBlock::Thinking {
                thinking: text.into(),
                signature,
            }]),
            tool_calls: None,
            tool_call_id: None,
            meta: None,
        }
    }

    pub fn redacted_thinking(data: impl Into<String>) -> Self {
        Self {
            role: Role::Assistant,
            content: MessageContent::Blocks(vec![ContentBlock::RedactedThinking {
                data: data.into(),
            }]),
            tool_calls: None,
            tool_call_id: None,
            meta: None,
        }
    }

    pub fn reasoning(
        summary: Vec<String>,
        content: Vec<String>,
        encrypted_content: Option<String>,
    ) -> Self {
        Self {
            role: Role::Assistant,
            content: MessageContent::Blocks(vec![ContentBlock::Reasoning {
                summary,
                content,
                encrypted_content,
            }]),
            tool_calls: None,
            tool_call_id: None,
            meta: None,
        }
    }

    pub fn platform_tool_activity(activity: super::PlatformToolActivity) -> Self {
        Self {
            role: Role::Assistant,
            content: MessageContent::Blocks(vec![ContentBlock::PlatformToolActivity(activity)]),
            tool_calls: None,
            tool_call_id: None,
            meta: None,
        }
    }

    pub fn refusal(text: impl Into<String>) -> Self {
        Self {
            role: Role::Assistant,
            content: MessageContent::Blocks(vec![ContentBlock::Refusal {
                refusal: text.into(),
            }]),
            tool_calls: None,
            tool_call_id: None,
            meta: None,
        }
    }

    pub fn function_call(call: ToolCall) -> Self {
        Self {
            role: Role::Assistant,
            content: MessageContent::Text(std::sync::Arc::new(String::new())),
            tool_calls: Some(vec![call]),
            tool_call_id: None,
            meta: None,
        }
    }

    /// Mark plain tool text only at a fresh producer boundary, never during replay.
    pub fn with_plain_tool_text_kind(mut self) -> Self {
        if self.role == Role::Tool && matches!(self.content, MessageContent::Text(_)) {
            self.meta
                .get_or_insert_with(Default::default)
                .insert_graph_extension(TOOL_RESULT_CONTENT_KIND_META, Value::String("json".into()))
                .expect("tool result kind key is not reserved");
        }
        self
    }

    pub fn function_call_output(call_id: impl Into<ToolCallId>, output: Value) -> Self {
        let call_id = call_id.into();
        let content = match output {
            Value::String(text) => MessageContent::Text(std::sync::Arc::new(text)),
            other => MessageContent::Blocks(vec![ContentBlock::ToolResult {
                tool_use_id: call_id.clone(),
                content: other,
                content_kind: Some(ToolResultContentKind::Json),
                is_error: None,
                cache_control: None,
            }]),
        };
        Self {
            role: Role::Tool,
            content,
            tool_calls: None,
            tool_call_id: Some(call_id),
            meta: None,
        }
        .with_plain_tool_text_kind()
    }

    pub fn search_result(
        url: impl Into<String>,
        title: impl Into<String>,
        snippet: Option<String>,
    ) -> Self {
        let mut content = Vec::new();
        if let Some(snippet) = snippet {
            content.push(ContentBlock::Text {
                text: std::sync::Arc::new(snippet),
                cache_control: None,
            });
        }
        Self {
            role: Role::Assistant,
            content: MessageContent::Blocks(vec![ContentBlock::SearchResult {
                content,
                source: url.into(),
                title: title.into(),
                cache_control: None,
            }]),
            tool_calls: None,
            tool_call_id: None,
            meta: None,
        }
    }

    pub fn unknown(raw: Value) -> Self {
        Self {
            role: Role::Assistant,
            content: MessageContent::Blocks(vec![ContentBlock::Unknown { raw }]),
            tool_calls: None,
            tool_call_id: None,
            meta: None,
        }
    }

    pub fn output_text_ref(&self) -> Option<&str> {
        if self.tool_calls.is_some() {
            return None;
        }
        match &self.content {
            MessageContent::Text(text) if self.role == Role::Assistant => Some(text),
            MessageContent::Blocks(blocks) if self.role == Role::Assistant => {
                match blocks.as_slice() {
                    [ContentBlock::Text { text, .. }] => Some(text),
                    _ => None,
                }
            }
            _ => None,
        }
    }

    pub fn thinking_ref(&self) -> Option<(&str, Option<&str>)> {
        let MessageContent::Blocks(blocks) = &self.content else {
            return None;
        };
        match blocks.as_slice() {
            [
                ContentBlock::Thinking {
                    thinking,
                    signature,
                },
            ] => Some((thinking, signature.as_deref())),
            _ => None,
        }
    }

    pub fn refusal_ref(&self) -> Option<&str> {
        let MessageContent::Blocks(blocks) = &self.content else {
            return None;
        };
        match blocks.as_slice() {
            [ContentBlock::Refusal { refusal }] => Some(refusal),
            _ => None,
        }
    }

    pub fn reasoning_ref(&self) -> Option<(&[String], &[String], Option<&str>)> {
        let MessageContent::Blocks(blocks) = &self.content else {
            return None;
        };
        match blocks.as_slice() {
            [
                ContentBlock::Reasoning {
                    summary,
                    content,
                    encrypted_content,
                },
            ] => Some((
                summary.as_slice(),
                content.as_slice(),
                encrypted_content.as_deref(),
            )),
            _ => None,
        }
    }

    pub fn redacted_thinking_ref(&self) -> Option<&str> {
        let MessageContent::Blocks(blocks) = &self.content else {
            return None;
        };
        match blocks.as_slice() {
            [ContentBlock::RedactedThinking { data }] => Some(data),
            _ => None,
        }
    }

    pub fn platform_tool_activity_ref(&self) -> Option<&super::PlatformToolActivity> {
        let MessageContent::Blocks(blocks) = &self.content else {
            return None;
        };
        match blocks.as_slice() {
            [ContentBlock::PlatformToolActivity(activity)] => Some(activity),
            _ => None,
        }
    }

    pub fn platform_tool_activity_mut(&mut self) -> Option<&mut super::PlatformToolActivity> {
        let MessageContent::Blocks(blocks) = &mut self.content else {
            return None;
        };
        match blocks.as_mut_slice() {
            [ContentBlock::PlatformToolActivity(activity)] => Some(activity),
            _ => None,
        }
    }

    pub fn set_reasoning_text(&mut self, text: &str) -> bool {
        let MessageContent::Blocks(blocks) = &mut self.content else {
            return false;
        };
        match blocks.as_mut_slice() {
            [ContentBlock::Thinking { thinking, .. }] => {
                thinking.clear();
                thinking.push_str(text);
                true
            }
            [ContentBlock::Reasoning { content, .. }] => {
                content.clear();
                if !text.is_empty() {
                    content.push(text.to_owned());
                }
                true
            }
            _ => false,
        }
    }
    pub fn function_call_ref(&self) -> Option<&ToolCall> {
        let is_empty = match &self.content {
            MessageContent::Text(text) => text.is_empty(),
            MessageContent::Blocks(blocks) => blocks.is_empty(),
        };
        match self.tool_calls.as_deref() {
            Some([call]) if self.role == Role::Assistant && is_empty => Some(call),
            _ => None,
        }
    }

    pub fn function_call_output_ref(&self) -> Option<(&str, &MessageContent)> {
        if self.role != Role::Tool {
            return None;
        }
        Some((self.tool_call_id.as_deref()?, &self.content))
    }

    pub fn unknown_ref(&self) -> Option<&Value> {
        let MessageContent::Blocks(blocks) = &self.content else {
            return None;
        };
        match blocks.as_slice() {
            [ContentBlock::Unknown { raw }] => Some(raw),
            _ => None,
        }
    }

    pub fn output_text_mut(&mut self) -> Option<&mut String> {
        if self.tool_calls.is_some() {
            return None;
        }
        match &mut self.content {
            MessageContent::Text(text) if self.role == Role::Assistant => Some(Arc::make_mut(text)),
            MessageContent::Blocks(blocks) if self.role == Role::Assistant => {
                match blocks.as_mut_slice() {
                    [ContentBlock::Text { text, .. }] => Some(Arc::make_mut(text)),
                    _ => None,
                }
            }
            _ => None,
        }
    }

    pub fn thinking_mut(&mut self) -> Option<&mut String> {
        let MessageContent::Blocks(blocks) = &mut self.content else {
            return None;
        };
        match blocks.as_mut_slice() {
            [ContentBlock::Thinking { thinking, .. }] => Some(thinking),
            _ => None,
        }
    }

    pub fn function_call_mut(&mut self) -> Option<&mut ToolCall> {
        let is_empty = match &self.content {
            MessageContent::Text(text) => text.is_empty(),
            MessageContent::Blocks(blocks) => blocks.is_empty(),
        };
        match self.tool_calls.as_deref_mut() {
            Some([call]) if self.role == Role::Assistant && is_empty => Some(call),
            _ => None,
        }
    }

    pub fn unknown_mut(&mut self) -> Option<&mut Value> {
        let MessageContent::Blocks(blocks) = &mut self.content else {
            return None;
        };
        match blocks.as_mut_slice() {
            [ContentBlock::Unknown { raw }] => Some(raw),
            _ => None,
        }
    }

    pub fn has_search_result(&self) -> bool {
        matches!(
            &self.content,
            MessageContent::Blocks(blocks)
                if matches!(blocks.as_slice(), [ContentBlock::SearchResult { .. }])
        )
    }

    /// Returns whether any `ToolCall` on this item carries `ToolArgumentsFormat::PlainText`.
    pub fn is_custom_tool_call(&self) -> bool {
        self.tool_calls
            .as_deref()
            .is_some_and(|calls| calls.iter().any(|call| call.format.is_plain_text()))
    }

    /// Returns whether this `Role::Tool` item is an Open Responses `custom_tool_call_output`.
    pub fn is_custom_tool_output(&self) -> bool {
        self.role == Role::Tool
            && self
                .meta
                .as_ref()
                .and_then(|meta| meta.tool_output_kind())
                .is_some_and(ToolOutputKind::is_custom)
    }

    /// Returns whether this item represents a freeform custom tool call or its tool output.
    pub fn is_custom_tool_item(&self) -> bool {
        self.is_custom_tool_call() || self.is_custom_tool_output()
    }

    /// Mark or unmark a `Role::Tool` item as an Open Responses `custom_tool_call_output`.
    pub fn set_custom_tool_output(&mut self, custom: bool) {
        if custom {
            self.meta
                .get_or_insert_with(Default::default)
                .set_tool_output_kind(Some(ToolOutputKind::Custom));
        } else if let Some(meta) = self.meta.as_mut() {
            meta.set_tool_output_kind(None);
            if **meta == AiItemMetadata::default() {
                self.meta = None;
            }
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ToolCall {
    pub id: ToolCallId,
    pub name: String,
    pub arguments: String,
    #[serde(default, skip_serializing_if = "ToolArgumentsFormat::is_json")]
    pub format: ToolArgumentsFormat,
}

impl ToolCall {
    pub fn json(
        id: impl Into<ToolCallId>,
        name: impl Into<String>,
        arguments: impl Into<String>,
    ) -> Self {
        Self {
            id: id.into(),
            name: name.into(),
            arguments: arguments.into(),
            format: ToolArgumentsFormat::Json,
        }
    }

    pub fn plain_text(
        id: impl Into<ToolCallId>,
        name: impl Into<String>,
        arguments: impl Into<String>,
    ) -> Self {
        Self {
            id: id.into(),
            name: name.into(),
            arguments: arguments.into(),
            format: ToolArgumentsFormat::PlainText,
        }
    }
}

// ── Tool spec ─────────────────────────────────────────────────────────────────

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ToolSpec {
    pub name: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub description: Option<String>,
    /// JSON Schema for the tool's input parameters.
    pub parameters: Value,
    /// Whether to enforce strict JSON Schema validation (OpenAI + Anthropic).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub strict: Option<bool>,
    /// Whether tool search must load this definition before it can be called.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub defer_loading: Option<bool>,
}

/// `tool_choice` — how the model selects tools.
#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum ToolChoice {
    /// Model decides whether to call a tool.
    Auto,
    /// Model must not call any tool.
    None,
    /// Model must call at least one tool.
    Required,
    /// Force a specific tool by name.
    Named {
        name: String,
    },
    Allowed {
        names: Vec<String>,
        required: bool,
    },
    Native(NativeToolKind),
}

// 旧 Raw 只在读取时归一化，无法表达的供应商选择不能重新进入公共契约。
#[derive(Deserialize)]
#[serde(rename_all = "snake_case")]
enum ToolChoiceWire {
    Auto,
    None,
    Required,
    Named { name: String },
    Allowed { names: Vec<String>, required: bool },
    Native(NativeToolKind),
    Raw(Value),
}

impl ToolChoiceWire {
    fn into_choice(self) -> Option<ToolChoice> {
        Some(match self {
            Self::Auto => ToolChoice::Auto,
            Self::None => ToolChoice::None,
            Self::Required => ToolChoice::Required,
            Self::Named { name } => ToolChoice::Named { name },
            Self::Allowed { names, required } => ToolChoice::Allowed { names, required },
            Self::Native(kind) => ToolChoice::Native(kind),
            Self::Raw(value) => return legacy_tool_choice(&value),
        })
    }
}

impl<'de> Deserialize<'de> for ToolChoice {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        ToolChoiceWire::deserialize(deserializer)?
            .into_choice()
            .ok_or_else(|| serde::de::Error::custom("unsupported legacy tool choice"))
    }
}

fn legacy_tool_choice(value: &Value) -> Option<ToolChoice> {
    let value = value.get("functionCallingConfig").unwrap_or(value);
    let kind = value
        .as_str()
        .or_else(|| value.get("type").and_then(Value::as_str))
        .or_else(|| value.get("mode").and_then(Value::as_str))?;
    match kind {
        "auto" | "AUTO" => {
            if let Some(names) = value.get("allowedFunctionNames").and_then(Value::as_array) {
                return Some(ToolChoice::Allowed {
                    names: names
                        .iter()
                        .filter_map(Value::as_str)
                        .map(str::to_owned)
                        .collect(),
                    required: false,
                });
            }
            Some(ToolChoice::Auto)
        }
        "none" | "NONE" => Some(ToolChoice::None),
        "required" | "any" | "ANY" => {
            if let Some(names) = value.get("allowedFunctionNames").and_then(Value::as_array) {
                return Some(ToolChoice::Allowed {
                    names: names
                        .iter()
                        .filter_map(Value::as_str)
                        .map(str::to_owned)
                        .collect(),
                    required: true,
                });
            }
            Some(ToolChoice::Required)
        }
        "function" | "tool" | "custom" => value
            .get("name")
            .or_else(|| {
                value
                    .get("function")
                    .and_then(|function| function.get("name"))
            })
            .and_then(Value::as_str)
            .map(|name| ToolChoice::Named { name: name.into() }),
        "allowed_tools" => {
            let tools = value.get("tools")?.as_array()?;
            let names = tools
                .iter()
                .filter_map(|tool| {
                    tool.get("name")
                        .or_else(|| {
                            tool.get("function")
                                .and_then(|function| function.get("name"))
                        })
                        .and_then(Value::as_str)
                        .map(str::to_owned)
                })
                .collect();
            Some(ToolChoice::Allowed {
                names,
                required: value.get("mode").and_then(Value::as_str) == Some("required"),
            })
        }
        "web_search" | "web_search_preview" | "web_search_2025_08_26" => {
            Some(ToolChoice::Native(NativeToolKind::WebSearch))
        }
        "code_execution" | "code_interpreter" => {
            Some(ToolChoice::Native(NativeToolKind::CodeExecution))
        }
        "image_generation" => Some(ToolChoice::Native(NativeToolKind::ImageGeneration)),
        "tool_search" => Some(ToolChoice::Native(NativeToolKind::ToolSearch)),
        kind if kind.starts_with("web_search_") => {
            Some(ToolChoice::Native(NativeToolKind::WebSearch))
        }
        kind if kind.starts_with("code_execution_") => {
            Some(ToolChoice::Native(NativeToolKind::CodeExecution))
        }
        _ => None,
    }
}

// ── Generation config ─────────────────────────────────────────────────────────

/// Core generation parameters shared across all supported protocols.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct GenerationConfig {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub temperature: Option<f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub max_tokens: Option<u32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub top_p: Option<f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub seed: Option<i64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub stop: Option<Vec<String>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub presence_penalty: Option<f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub frequency_penalty: Option<f64>,
}

// ── Reasoning config ──────────────────────────────────────────────────────────

/// Effort level for reasoning / thinking models.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
enum ReasoningEffort {
    None,
    Minimal,
    Low,
    Medium,
    High,
    Xhigh,
    Max,
    /// Budget in tokens (Anthropic `budget_tokens`).
    Budget(u32),
}

impl ReasoningEffort {
    pub fn as_openai_str(&self) -> Option<&str> {
        match self {
            Self::None => Some("none"),
            Self::Minimal => Some("minimal"),
            Self::Low => Some("low"),
            Self::Medium => Some("medium"),
            Self::High => Some("high"),
            Self::Xhigh => Some("xhigh"),
            Self::Max => Some("max"),
            Self::Budget(_) => None,
        }
    }
}

/// Reasoning / extended-thinking configuration.
///
/// Normalized from canonical Thinking Level and summary intent across
/// OpenAI, Open Responses, Anthropic, and Gemini ingress protocols.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(from = "ReasoningConfigWire")]
pub struct ReasoningConfig {
    /// 跨协议只保留摘要意图，避免 display 与 summary 形成两个控制来源。
    #[serde(skip_serializing_if = "Option::is_none")]
    pub summary: Option<ReasoningSummary>,
    /// Canonical client-requested Thinking Level. `None` means unspecified.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub level: Option<ThinkingLevel>,
    /// Target-specific control resolved for one upstream attempt.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub target_control: Option<TargetThinkingControl>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ReasoningSummary {
    None,
    Auto,
    Concise,
    Detailed,
}

impl ReasoningConfig {
    /// Derive client-requested activation without including per-attempt target controls.
    pub fn is_enabled(&self) -> bool {
        self.level.is_some_and(|level| level != ThinkingLevel::Off)
    }
}

#[derive(Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
enum LegacyTargetThinkingControl {
    Effort { value: String },
    Budget { value: u32 },
    Enabled,
    Disabled,
    Hidden,
}

impl LegacyTargetThinkingControl {
    fn into_current(self) -> Option<TargetThinkingControl> {
        match self {
            Self::Effort { value } => Some(TargetThinkingControl::Effort { value }),
            Self::Hidden => Some(TargetThinkingControl::Hidden),
            Self::Disabled | Self::Budget { value: 0 } => Some(TargetThinkingControl::Effort {
                value: "none".into(),
            }),
            Self::Enabled | Self::Budget { .. } => None,
        }
    }
}

// 格式 1 与历史持久化快照的旧字段仅在私有读取 DTO 中容错解析，不重新成为平台状态。
#[derive(Default, Deserialize)]
#[serde(default)]
struct ReasoningConfigWire {
    mode: Option<String>,
    #[allow(dead_code)]
    enabled: bool,
    #[allow(dead_code)]
    budget_tokens: Option<u32>,
    effort: Option<ReasoningEffort>,
    summary: Option<ReasoningSummary>,
    display: Option<String>,
    level: NullableControl<ThinkingLevel>,
    target_control: Option<LegacyTargetThinkingControl>,
}

impl From<ReasoningConfigWire> for ReasoningConfig {
    fn from(wire: ReasoningConfigWire) -> Self {
        let level = match wire.level {
            NullableControl::Value(level) => Some(level),
            NullableControl::Null => None,
            NullableControl::Missing => {
                if wire.mode.as_deref() == Some("disabled") {
                    Some(ThinkingLevel::Off)
                } else {
                    wire.effort.as_ref().and_then(|effort| {
                        effort
                            .as_openai_str()
                            .and_then(|value| ThinkingLevel::from_wire(value).ok())
                    })
                }
            }
        };
        Self {
            summary: wire.summary.or(match wire.display.as_deref() {
                Some("summarized") => Some(ReasoningSummary::Auto),
                Some("omitted") => Some(ReasoningSummary::None),
                _ => None,
            }),
            level,
            target_control: wire
                .target_control
                .and_then(LegacyTargetThinkingControl::into_current),
        }
    }
}

/// Mid-conversation Open Responses `configuration_update` control payload.
///
/// Updates effective reasoning and/or text settings at its position in `input[]`
/// without mutating top-level request controls so prompt cache prefixes remain intact
/// on supporting upstreams.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct ConfigurationUpdate {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reasoning: Option<ReasoningConfig>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub response_format: Option<ResponseFormat>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub verbosity: Option<super::parameters::Verbosity>,
}

impl ConfigurationUpdate {
    /// Returns `true` when no configuration field is populated.
    pub fn is_empty(&self) -> bool {
        let has_reasoning = self.reasoning.as_ref().is_some_and(|reasoning| {
            reasoning.level.is_some()
                || reasoning.summary.is_some()
                || reasoning.target_control.is_some()
        });
        !has_reasoning && self.response_format.is_none() && self.verbosity.is_none()
    }

    /// Merges a later `ConfigurationUpdate` into `self` in conversation order.
    pub fn merge_from(&mut self, newer: &Self) {
        if let Some(reasoning) = &newer.reasoning {
            let target = self.reasoning.get_or_insert_with(ReasoningConfig::default);
            if reasoning.level.is_some() {
                target.level = reasoning.level;
                target.target_control = reasoning.target_control.clone();
            } else if reasoning.target_control.is_some() {
                target.target_control = reasoning.target_control.clone();
            }
            if reasoning.summary.is_some() {
                target.summary = reasoning.summary;
            }
        }
        if let Some(format) = &newer.response_format {
            self.response_format = Some(format.clone());
        }
        if let Some(verbosity) = newer.verbosity {
            self.verbosity = Some(verbosity);
        }
    }
}

// ── Response format ───────────────────────────────────────────────────────────

#[derive(Debug, Clone, Serialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum ResponseFormat {
    Text,
    JsonObject,
    JsonSchema {
        name: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        description: Option<String>,
        schema: Value,
        #[serde(skip_serializing_if = "Option::is_none")]
        strict: Option<bool>,
    },
}

// 历史插件曾把 schema 包在 json_schema 中；读取兼容不能改变写出的唯一形态。
#[derive(Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
enum ResponseFormatWire {
    Text,
    JsonObject,
    JsonSchema {
        #[serde(flatten)]
        shape: ResponseSchemaWire,
    },
}

#[derive(Deserialize)]
#[serde(untagged)]
enum ResponseSchemaWire {
    Direct(ResponseSchemaFields),
    Nested { json_schema: ResponseSchemaFields },
}

#[derive(Deserialize)]
struct ResponseSchemaFields {
    name: String,
    description: Option<String>,
    schema: Value,
    strict: Option<bool>,
}

impl<'de> Deserialize<'de> for ResponseFormat {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        Ok(match ResponseFormatWire::deserialize(deserializer)? {
            ResponseFormatWire::Text => Self::Text,
            ResponseFormatWire::JsonObject => Self::JsonObject,
            ResponseFormatWire::JsonSchema { shape } => {
                let (ResponseSchemaWire::Direct(fields)
                | ResponseSchemaWire::Nested {
                    json_schema: fields,
                }) = shape;
                Self::JsonSchema {
                    name: fields.name,
                    description: fields.description,
                    schema: fields.schema,
                    strict: fields.strict,
                }
            }
        })
    }
}

// ── Stream config ─────────────────────────────────────────────────────────────

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct StreamConfig {
    pub enabled: bool,
    /// Whether the provider should include token usage in the final stream chunk.
    pub include_usage: bool,
}

// ── Request metadata ──────────────────────────────────────────────────────────

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum MediaRoutingMode {
    Native,
    Bridge,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct MediaRoutingPlan {
    pub mode: MediaRoutingMode,
    pub target_keys: Vec<String>,
    pub source_artifact_ids: Vec<String>,
}

fn serialize_optional_protocol<S>(
    protocol: &Option<ProtocolId>,
    serializer: S,
) -> Result<S::Ok, S::Error>
where
    S: Serializer,
{
    protocol
        .as_ref()
        .map(ToString::to_string)
        .serialize(serializer)
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct RequestMetadata {
    /// 仅本次请求计划可写；出口投影在插件边界前合成，不从持久历史继承。
    #[serde(skip)]
    pub system_blocks: std::collections::BTreeMap<String, (i32, String)>,
    /// The protocol the client spoke.
    #[serde(serialize_with = "serialize_optional_protocol")]
    pub source_protocol: Option<ProtocolId>,
    /// Raw envelope preserved for pass-through / audit, never part of canonical identity.
    #[serde(skip)]
    pub raw: Option<RawEnvelope>,
    /// Three-segment vendor extension bag.
    pub vendor: VendorExtensions,
    pub media_routing: Option<MediaRoutingPlan>,
    #[serde(skip)]
    pub redaction: crate::redaction::RedactionTrace,
    /// 仅供 Gemini 客户端历史投影使用的 (item, block) 续片位置。
    /// 不包含签发证明，不跨插件边界，也不从持久或外部数据加载。
    #[serde(skip)]
    pub gemini_thought_joins: Vec<(usize, usize)>,
}

// ── AiRequest ─────────────────────────────────────────────────────────────────

/// Unified ingress IR consumed by all codec encoders and the dispatcher.
///
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(from = "AiRequestWire")]
pub struct AiRequest {
    // ── Core ──────────────────────────────────────────────────────────────────
    /// [IR] The model identifier as received from the client.
    pub model: String,
    /// [IR] Conversation history.
    pub items: Vec<AiItem>,
    /// [IR] Request-level instructions. This remains separate from ordered
    /// message history so continuation can inherit it exactly.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub instructions: Option<String>,

    // ── Generation ────────────────────────────────────────────────────────────
    /// [IR] Core generation parameters.
    pub generation: GenerationConfig,

    // ── Streaming ─────────────────────────────────────────────────────────────
    /// [IR] Streaming configuration.
    pub stream: StreamConfig,

    // ── Tools ─────────────────────────────────────────────────────────────────
    /// [IR] User-defined tool specifications.
    pub tools: Option<Vec<ToolSpec>>,
    /// [IR] Tool selection mode.
    pub tool_choice: Option<ToolChoice>,
    /// [IR] Whether the provider should call tools in parallel.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub parallel_tool_calls: Option<bool>,

    // ── Reasoning ─────────────────────────────────────────────────────────────
    /// [IR] Reasoning / extended-thinking configuration.
    pub reasoning: ReasoningConfig,

    // ── Output format ─────────────────────────────────────────────────────────
    /// [IR] Response format constraint.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub response_format: Option<ResponseFormat>,

    // ── Protocol extensions ───────────────────────────────────────────────────
    /// 独立语义控制的唯一平台归属；扩展字段均有默认值以保持插件读取兼容。
    #[serde(default)]
    pub parameters: super::parameters::RequestParameters,

    #[serde(
        default,
        skip_serializing_if = "super::provider::ProviderOptions::is_empty"
    )]
    pub provider_options: super::provider::ProviderOptions,

    // ── Metadata / vendor bag ─────────────────────────────────────────────────
    pub meta: RequestMetadata,
}

// 缺省与显式 null 只在读取边界区分，避免把续接重置状态扩散到公共字段。
#[derive(Default)]
enum NullableControl<T> {
    #[default]
    Missing,
    Null,
    Value(T),
}

impl<'de, T: Deserialize<'de>> Deserialize<'de> for NullableControl<T> {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        Ok(match Option::<T>::deserialize(deserializer)? {
            Some(value) => Self::Value(value),
            None => Self::Null,
        })
    }
}

impl<T> NullableControl<T> {
    fn into_value(
        self,
        resets: &mut Vec<super::parameters::ParameterReset>,
        reset: super::parameters::ParameterReset,
    ) -> Option<T> {
        match self {
            Self::Value(value) => Some(value),
            Self::Null => {
                if !resets.contains(&reset) {
                    resets.push(reset);
                }
                None
            }
            Self::Missing => None,
        }
    }
}

#[derive(Default, Deserialize)]
#[serde(default)]
struct GenerationConfigWire {
    temperature: NullableControl<f64>,
    max_tokens: NullableControl<u32>,
    top_p: NullableControl<f64>,
    seed: Option<i64>,
    stop: Option<Vec<String>>,
    presence_penalty: NullableControl<f64>,
    frequency_penalty: NullableControl<f64>,
}

impl GenerationConfigWire {
    fn into_config(self, resets: &mut Vec<super::parameters::ParameterReset>) -> GenerationConfig {
        use super::parameters::ParameterReset;
        GenerationConfig {
            temperature: self
                .temperature
                .into_value(resets, ParameterReset::Temperature),
            max_tokens: self
                .max_tokens
                .into_value(resets, ParameterReset::MaxTokens),
            top_p: self.top_p.into_value(resets, ParameterReset::TopP),
            seed: self.seed,
            stop: self.stop,
            presence_penalty: self
                .presence_penalty
                .into_value(resets, ParameterReset::PresencePenalty),
            frequency_penalty: self
                .frequency_penalty
                .into_value(resets, ParameterReset::FrequencyPenalty),
        }
    }
}

/// 仅用于读取已安装 format1 插件和历史快照；旧拼写不是运行时状态。
#[derive(Deserialize)]
struct AiRequestWire {
    model: String,
    items: Vec<AiItem>,
    #[serde(default)]
    instructions: NullableControl<String>,
    #[serde(default)]
    generation: Option<GenerationConfigWire>,
    #[serde(default)]
    stream: StreamConfig,
    #[serde(default)]
    tools: Option<Vec<ToolSpec>>,
    #[serde(default)]
    tool_choice: Option<ToolChoiceWire>,
    #[serde(default)]
    parallel_tool_calls: NullableControl<bool>,
    #[serde(default)]
    disable_parallel_tool_calls: Option<bool>,
    #[serde(default)]
    reasoning: NullableControl<ReasoningConfig>,
    #[serde(default)]
    response_format: NullableControl<ResponseFormat>,
    #[serde(default)]
    parameters: super::parameters::RequestParameters,
    #[serde(default)]
    ext: Option<ProtocolExt>,
    #[serde(default)]
    provider_options: super::provider::ProviderOptions,
    #[serde(default)]
    meta: RequestMetadata,
}

impl From<AiRequestWire> for AiRequest {
    fn from(wire: AiRequestWire) -> Self {
        use super::parameters::ParameterReset;
        let mut parameters = wire.parameters;
        let generation = wire
            .generation
            .unwrap_or_default()
            .into_config(&mut parameters.resets);
        let instructions = wire
            .instructions
            .into_value(&mut parameters.resets, ParameterReset::Instructions);
        let parallel_is_missing = matches!(&wire.parallel_tool_calls, NullableControl::Missing);
        let parallel_tool_calls = wire
            .parallel_tool_calls
            .into_value(&mut parameters.resets, ParameterReset::ParallelToolCalls)
            .or_else(|| {
                if parallel_is_missing {
                    wire.disable_parallel_tool_calls.map(|value| !value)
                } else {
                    None
                }
            });
        let reasoning = wire
            .reasoning
            .into_value(&mut parameters.resets, ParameterReset::Reasoning)
            .unwrap_or_default();
        let response_format = wire
            .response_format
            .into_value(&mut parameters.resets, ParameterReset::ResponseFormat);
        let mut request = Self {
            model: wire.model,
            items: wire.items,
            instructions,
            generation,
            stream: wire.stream,
            tools: wire.tools,
            tool_choice: wire.tool_choice.and_then(ToolChoiceWire::into_choice),
            parallel_tool_calls,
            reasoning,
            response_format,
            parameters,
            provider_options: wire.provider_options,
            meta: wire.meta,
        };
        if let Some(extension) = wire.ext {
            request.import_legacy_extension(extension);
        }
        request.normalize_parameters();
        request
    }
}

impl AiRequest {
    pub fn has_sealed_agent_message(&self) -> bool {
        self.items.iter().any(|item| matches!(&item.content, MessageContent::Blocks(blocks) if blocks.iter().any(|block| matches!(block, ContentBlock::AgentMessage(message) if message.is_sealed()))))
    }
    /// Convenience constructor with minimal required fields.
    pub fn new(model: impl Into<String>, items: Vec<AiItem>) -> Self {
        Self {
            model: model.into(),
            items,
            instructions: None,
            generation: GenerationConfig::default(),
            stream: StreamConfig::default(),
            tools: None,
            tool_choice: None,
            parallel_tool_calls: None,
            reasoning: ReasoningConfig::default(),
            response_format: None,
            parameters: Default::default(),
            provider_options: Default::default(),
            meta: RequestMetadata::default(),
        }
    }

    /// Serialize the complete Debug checkpoint, including the raw ingress envelope.
    pub fn debug_value(&self) -> Result<Value, serde_json::Error> {
        let mut value = serde_json::to_value(self)?;
        if let Some(raw) = &self.meta.raw
            && let Some(meta) = value.get_mut("meta").and_then(Value::as_object_mut)
        {
            meta.insert("raw".into(), serde_json::to_value(raw)?);
        }
        Ok(value)
    }

    /// 返回唯一平台输出模态；不从源协议的副本恢复。
    pub fn modalities(&self) -> Option<&Vec<super::parameters::Modality>> {
        self.parameters.modalities.as_ref()
    }

    /// Returns `true` when `items` contains any inline `configuration_update` control item.
    pub fn has_configuration_updates(&self) -> bool {
        self.items.iter().any(AiItem::is_configuration_update)
    }

    /// Applies one `ConfigurationUpdate` onto top-level request controls.
    pub fn apply_configuration_update(&mut self, update: &ConfigurationUpdate) {
        if let Some(reasoning) = &update.reasoning {
            if reasoning.level.is_some() {
                self.reasoning.level = reasoning.level;
                self.reasoning.target_control = reasoning.target_control.clone();
            } else if reasoning.target_control.is_some() {
                self.reasoning.target_control = reasoning.target_control.clone();
            }
            if reasoning.summary.is_some() {
                self.reasoning.summary = reasoning.summary;
            }
        }
        if let Some(format) = &update.response_format {
            self.response_format = Some(format.clone());
        }
        if let Some(verbosity) = update.verbosity {
            self.parameters.verbosity = Some(verbosity);
        }
    }

    /// Computes the merged effect of all inline `configuration_update` items without mutating `self`.
    pub fn effective_configuration_update(&self) -> Option<ConfigurationUpdate> {
        let mut merged: Option<ConfigurationUpdate> = None;
        for item in &self.items {
            if let Some(update) = item.configuration_update_ref() {
                merged
                    .get_or_insert_with(ConfigurationUpdate::default)
                    .merge_from(update);
            }
        }
        merged
    }

    /// Folds inline `configuration_update` items onto top-level controls in order and removes them.
    ///
    /// Calls `on_removed` with each removed item's original index in `self.items`.
    /// Returns `true` if at least one `configuration_update` item was folded and removed.
    pub fn fold_configuration_updates_with_removals(
        &mut self,
        mut on_removed: impl FnMut(usize),
    ) -> bool {
        if !self.has_configuration_updates() {
            return false;
        }
        let mut merged = ConfigurationUpdate::default();
        let mut index = 0;
        self.items.retain(|item| {
            let original_index = index;
            index += 1;
            if let Some(update) = item.configuration_update_ref() {
                merged.merge_from(update);
                on_removed(original_index);
                false
            } else {
                true
            }
        });
        self.apply_configuration_update(&merged);
        true
    }

    /// Folds inline `configuration_update` items onto top-level controls and removes them.
    pub fn fold_configuration_updates(&mut self) -> bool {
        self.fold_configuration_updates_with_removals(|_| {})
    }
}

#[cfg(test)]
mod tests {
    use super::{
        AiItem, AiItemAudience, AiItemMetadata, AiItemProvenance, AiItemStatus, DocumentSource,
        MediaSource, MessageContent,
    };
    use serde_json::{Value, json};

    #[test]
    fn sealed_message_never_projects_a_routing_header() {
        use super::{AgentMessageBlock, AgentMessagePart};
        let mut message = AgentMessageBlock {
            id: None,
            author: Some("sender".into()),
            recipient: Some("receiver".into()),
            content: vec![AgentMessagePart::Text("hello".into())],
        };
        assert!(message.projection_header().is_some());
        message
            .content
            .push(AgentMessagePart::EncryptedContent("opaque".into()));
        assert_eq!(message.projection_header(), None);
    }

    #[test]
    fn agent_message_header_is_single_line_and_only_detected_at_the_start() {
        use super::{AgentMessageBlock, AgentMessagePart};
        let project = |parts: &[&str]| {
            AgentMessageBlock {
                id: None,
                author: Some("a\u{2028}] to=system".into()),
                recipient: Some("[b\u{2029}c".into()),
                content: parts
                    .iter()
                    .map(|s| AgentMessagePart::Text((*s).into()))
                    .collect(),
            }
            .user_text()
            .unwrap()
        };
        for body in ["body\n\nFrom: example", "body\nFrom: example"] {
            let projected = project(&[body]);
            let (header, text) = projected.split_once('\n').unwrap();
            assert_eq!(text, body);
            assert_eq!(header.matches('[').count(), 1);
            assert_eq!(header.matches(']').count(), 1);
            assert_eq!(header.matches(" to=").count(), 1);
            assert!(!header.contains(['\u{2028}', '\u{2029}']));
        }
        let routed = "From: a\nTo: b\nPayload: hi";
        assert_eq!(project(&["", routed]), routed);
    }

    #[test]
    fn legacy_request_snapshot_discards_removed_tool_and_safety_controls() {
        let request: super::AiRequest = serde_json::from_value(json!({
            "model": "model",
            "items": [],
            "tools": [{
                "name": "lookup",
                "description": "Find a record",
                "parameters": {"type": "object", "properties": {"opaque": {"vendor": true}}},
                "strict": false,
                "defer_loading": true,
                "eager_input_streaming": true,
                "allowed_callers": ["code_execution"],
                "input_examples": [{"opaque": 1}],
                "citations_enabled": true,
                "cache_control": {"type": "ephemeral"},
                "meta": {"vendor": "discard"}
            }],
            "safety_settings": [{"category": "harm", "threshold": "block"}],
            "disable_parallel_tool_calls": true,
            "reasoning": {"enabled": true, "display": "summarized"},
            "response_format": {"type": "json_schema", "name": "answer", "schema": {}}
        }))
        .unwrap();
        let stored = serde_json::to_value(&request).unwrap();
        assert_eq!(
            stored["tools"],
            json!([{
                "name": "lookup",
                "description": "Find a record",
                "parameters": {"type": "object", "properties": {"opaque": {"vendor": true}}},
                "strict": false,
                "defer_loading": true
            }])
        );
        assert!(stored.get("safety_settings").is_none());
        assert_eq!(stored["parallel_tool_calls"], false);
        assert_eq!(stored["reasoning"], json!({"summary": "auto"}));
        assert_eq!(
            stored["response_format"],
            json!({
                "type": "json_schema", "name": "answer", "schema": {}
            })
        );
        let restored: super::AiRequest = serde_json::from_value(stored.clone()).unwrap();
        assert_eq!(serde_json::to_value(restored).unwrap(), stored);
    }

    #[test]
    fn legacy_raw_tool_choices_import_without_preserving_vendor_json() {
        for (raw, canonical) in [
            (json!("required"), json!("required")),
            (
                json!({"type": "function", "function": {"name": "lookup"}}),
                json!({"named": {"name": "lookup"}}),
            ),
            (
                json!({"type": "allowed_tools", "mode": "required",
                    "tools": [{"type": "function", "name": "lookup"}, {"type": "custom", "name": "script"}]}),
                json!({"allowed": {"names": ["lookup", "script"], "required": true}}),
            ),
            (
                json!({"mode": "AUTO", "allowedFunctionNames": ["lookup"]}),
                json!({"allowed": {"names": ["lookup"], "required": false}}),
            ),
            (
                json!({"type": "web_search_preview_2025_03_11"}),
                json!({"native": "web_search"}),
            ),
            (
                json!({"type": "code_interpreter"}),
                json!({"native": "code_execution"}),
            ),
            (
                json!({"type": "image_generation"}),
                json!({"native": "image_generation"}),
            ),
            (
                json!({"type": "tool_search"}),
                json!({"native": "tool_search"}),
            ),
            (
                json!({"type": "file_search", "private_control": true}),
                Value::Null,
            ),
        ] {
            let request: super::AiRequest = serde_json::from_value(json!({
                "model": "model", "items": [], "tool_choice": {"raw": raw}
            }))
            .unwrap();
            let stored = serde_json::to_value(&request).unwrap();
            assert_eq!(stored["tool_choice"], canonical);
            let restored: super::AiRequest = serde_json::from_value(stored).unwrap();
            assert_eq!(
                serde_json::to_value(restored.tool_choice).unwrap(),
                canonical
            );
        }
    }

    #[test]
    fn reasoning_summary_replaces_display_and_prefers_canonical_value() {
        for (wire, summary) in [
            (
                json!({"display": "summarized"}),
                Some(super::ReasoningSummary::Auto),
            ),
            (
                json!({"display": "omitted"}),
                Some(super::ReasoningSummary::None),
            ),
            (json!({"display": "unknown"}), None),
            (
                json!({"summary": "detailed", "display": "omitted"}),
                Some(super::ReasoningSummary::Detailed),
            ),
            (
                json!({"summary": "concise"}),
                Some(super::ReasoningSummary::Concise),
            ),
        ] {
            let reasoning: super::ReasoningConfig = serde_json::from_value(wire).unwrap();
            assert_eq!(reasoning.summary, summary);
            let stored = serde_json::to_value(&reasoning).unwrap();
            assert!(stored.get("display").is_none());
            let restored: super::ReasoningConfig = serde_json::from_value(stored).unwrap();
            assert_eq!(restored.summary, summary);
        }
    }

    #[test]
    fn canonical_reasoning_budget_and_level_override_legacy_effort_projection() {
        for wire in [
            json!({"budget_tokens":1024,"effort":{"budget":1024}}),
            json!({"budget_tokens":1024,"level":null,"effort":{"budget":1024}}),
            json!({"level":null,"effort":"high"}),
        ] {
            let reasoning: super::ReasoningConfig = serde_json::from_value(wire).unwrap();
            assert!(reasoning.level.is_none());
        }
        let legacy: super::ReasoningConfig =
            serde_json::from_value(json!({"effort":"high"})).unwrap();
        assert_eq!(legacy.level, Some(crate::thinking::ThinkingLevel::High));
    }

    #[test]
    fn response_format_description_round_trips_without_rewriting_business_schema() {
        let value = json!({
            "type": "json_schema",
            "name": "answer",
            "description": "Documented answer",
            "schema": {
                "type": "object",
                "description": "Business schema description",
                "properties": {"opaque": {"vendor_annotation": true}}
            },
            "strict": false
        });
        let format: super::ResponseFormat = serde_json::from_value(value.clone()).unwrap();
        assert_eq!(serde_json::to_value(format).unwrap(), value);
        let nested = json!({
            "type": "json_schema",
            "json_schema": {
                "name": "answer",
                "description": "Documented answer",
                "schema": value["schema"],
                "strict": false
            }
        });
        let legacy: super::ResponseFormat = serde_json::from_value(nested).unwrap();
        assert_eq!(serde_json::to_value(legacy).unwrap(), value);
    }

    #[test]
    fn explicit_null_request_controls_record_resets_without_roundtrip_growth() {
        use crate::protocol::ir::parameters::ParameterReset;
        let request: super::AiRequest = serde_json::from_value(json!({
            "model": "model",
            "items": [],
            "instructions": null,
            "reasoning": null,
            "response_format": null,
            "parallel_tool_calls": null,
            "disable_parallel_tool_calls": false,
            "generation": {
                "temperature": null,
                "top_p": null,
                "max_tokens": null,
                "presence_penalty": null,
                "frequency_penalty": null
            }
        }))
        .unwrap();
        assert!(request.instructions.is_none());
        assert!(request.parallel_tool_calls.is_none());
        assert!(request.response_format.is_none());
        for reset in [
            ParameterReset::Instructions,
            ParameterReset::Reasoning,
            ParameterReset::ResponseFormat,
            ParameterReset::ParallelToolCalls,
            ParameterReset::Temperature,
            ParameterReset::TopP,
            ParameterReset::MaxTokens,
            ParameterReset::PresencePenalty,
            ParameterReset::FrequencyPenalty,
        ] {
            assert!(request.parameters.resets.contains(&reset), "{reset:?}");
        }
        let stored = serde_json::to_value(&request).unwrap();
        for field in ["instructions", "response_format", "parallel_tool_calls"] {
            assert!(stored.get(field).is_none(), "{field}");
        }
        let restored: super::AiRequest = serde_json::from_value(stored.clone()).unwrap();
        assert_eq!(serde_json::to_value(restored).unwrap(), stored);
        let missing: super::AiRequest = serde_json::from_value(json!({
            "model": "model", "items": []
        }))
        .unwrap();
        assert!(missing.parameters.resets.is_empty());
    }

    #[test]
    fn legacy_bedrock_output_imports_single_canonical_response_format() {
        let output = json!({
            "textFormat": {
                "type": "json_schema",
                "structure": {"jsonSchema": {
                    "schema": "{\"type\":\"object\",\"properties\":{\"opaque\":{\"unknown\":true}}}",
                    "name": "answer",
                    "description": "documented answer",
                    "unknown": "ignored"
                }}
            }
        });
        for parameters in [
            json!({"bedrock_output_config": output}),
            json!({"extensions": {"bedrock": {"outputConfig": output}}}),
        ] {
            let request: super::AiRequest = serde_json::from_value(json!({
                "model": "model", "items": [], "parameters": parameters
            }))
            .unwrap();
            let Some(super::ResponseFormat::JsonSchema {
                name,
                description,
                schema,
                strict,
            }) = &request.response_format
            else {
                panic!("legacy Bedrock format was not imported");
            };
            assert_eq!(name, "answer");
            assert_eq!(schema["properties"]["opaque"]["unknown"], true);
            assert_eq!(*strict, None);
            assert_eq!(description.as_deref(), Some("documented answer"));
            let stored = serde_json::to_value(&request).unwrap();
            assert!(stored["parameters"].get("bedrock_output_config").is_none());
            assert!(stored["parameters"].get("extensions").is_none());
        }
    }

    #[test]
    fn legacy_native_controls_import_only_unified_fields() {
        let request: super::AiRequest = serde_json::from_value(json!({
            "model": "model", "items": [],
            "tools": [{"name": "lookup", "parameters": {}, "strict": null}],
            "parameters": {
                "cohere_strict_tools": false,
                "extensions": {
                    "cohere": {"strict_tools": true, "priority": 0, "documents": [], "unknown": 1},
                    "google": {"audioTimestamp": false, "speechConfig": null, "unknown": true},
                    "open-responses": {
                        "max_tool_calls": null,
                        "text": {"format": {"strict": null}, "verbosity": null},
                        "unknown": {"danger": true}
                    },
                    "unregistered": {"injected": true}
                },
                "future_optional_control": {"ignored": true}
            }
        }))
        .unwrap();
        assert_eq!(request.tools.as_ref().unwrap()[0].strict, Some(false));
        let stored = serde_json::to_value(&request).unwrap();
        for field in [
            "extensions",
            "future_optional_control",
            "cohere_strict_tools",
            "cohere_priority",
            "cohere_documents",
            "google_audio_timestamp",
            "google_speech_config",
            "response_presence",
        ] {
            assert!(stored["parameters"].get(field).is_none(), "{field}");
        }
        let restored: super::AiRequest = serde_json::from_value(stored).unwrap();
        assert_eq!(restored.tools.as_ref().unwrap()[0].strict, Some(false));
    }

    #[test]
    fn legacy_reasoning_snapshot_reads_compatibly_without_budget_or_mode() {
        use crate::thinking::TargetThinkingControl;
        for (wire, expected_level, expected_control, enabled) in [
            (json!({"enabled": true}), None, None, false),
            (json!({"enabled": false}), None, None, false),
            (
                json!({"mode": "disabled"}),
                Some(crate::thinking::ThinkingLevel::Off),
                None,
                false,
            ),
            (
                json!({"enabled": true, "level": "off"}),
                Some(crate::thinking::ThinkingLevel::Off),
                None,
                false,
            ),
            (
                json!({"enabled": true, "level": "high"}),
                Some(crate::thinking::ThinkingLevel::High),
                None,
                true,
            ),
            (
                json!({"enabled": true, "budget_tokens": 0}),
                None,
                None,
                false,
            ),
            (
                json!({"mode": "enabled", "budget_tokens": 8192}),
                None,
                None,
                false,
            ),
            (
                json!({"enabled": true, "mode": "disabled", "level": "max", "effort": "low"}),
                Some(crate::thinking::ThinkingLevel::Max),
                None,
                true,
            ),
            (
                json!({"target_control": {"type": "disabled"}}),
                None,
                Some(TargetThinkingControl::Effort {
                    value: "none".into(),
                }),
                false,
            ),
            (
                json!({"target_control": {"type": "budget", "value": 0}}),
                None,
                Some(TargetThinkingControl::Effort {
                    value: "none".into(),
                }),
                false,
            ),
            (
                json!({"target_control": {"type": "budget", "value": 4096}}),
                None,
                None,
                false,
            ),
            (
                json!({"target_control": {"type": "enabled"}}),
                None,
                None,
                false,
            ),
        ] {
            let reasoning: super::ReasoningConfig = serde_json::from_value(wire.clone()).unwrap();
            assert_eq!(reasoning.level, expected_level, "{wire}");
            assert_eq!(reasoning.target_control, expected_control, "{wire}");
            assert_eq!(reasoning.is_enabled(), enabled, "{wire}");
            let canonical = serde_json::to_value(&reasoning).unwrap();
            assert!(canonical.get("mode").is_none());
            assert!(canonical.get("budget_tokens").is_none());
            assert!(canonical.get("enabled").is_none());
            assert!(canonical.get("effort").is_none());
            let restored: super::ReasoningConfig = serde_json::from_value(canonical).unwrap();
            assert_eq!(restored.level, reasoning.level);
            assert_eq!(restored.target_control, reasoning.target_control);
            assert_eq!(restored.is_enabled(), enabled);
        }
    }

    #[test]
    fn explicit_reasoning_level_survives_legacy_effort_and_normalization() {
        let mut request = super::AiRequest::new("model", Vec::new());
        request.reasoning = serde_json::from_value(json!({
            "mode": "disabled", "level": "max", "effort": "low", "enabled": true
        }))
        .unwrap();
        request
            .meta
            .vendor
            .ingress
            .insert("reasoning_effort".into(), json!("medium"));
        request.normalize_parameters();
        assert_eq!(
            request.reasoning.level,
            Some(crate::thinking::ThinkingLevel::Max)
        );
        assert!(request.reasoning.is_enabled());
        request.reasoning.level = Some(crate::thinking::ThinkingLevel::Off);
        request.normalize_parameters();
        assert!(!request.reasoning.is_enabled());
        assert_eq!(
            request.reasoning.level,
            Some(crate::thinking::ThinkingLevel::Off)
        );
    }

    #[test]
    fn empty_item_meta_is_absent_but_null_is_opaque() {
        let item = |meta| {
            serde_json::from_value::<AiItem>(json!({"role":"user","content":[],"meta":meta}))
                .unwrap()
        };
        assert!(item(json!({})).meta.is_none());
        assert_eq!(AiItemMetadata::from(json!({})), AiItemMetadata::default());
        assert!(item(json!(null)).meta.is_some());
        assert_eq!(item(json!({"x":1})).meta.unwrap().get("x"), Some(&json!(1)));
    }

    #[test]
    fn message_content_decoding_preserves_text_blocks_and_native_values() {
        let exact_number = json!(9_007_199_254_740_993_u64);
        for text in ["", "原文 🐟\n\"quote\"\\path\tend"] {
            let content: MessageContent =
                serde_json::from_value(json!(text)).expect("decode owned text");
            assert!(matches!(&content, MessageContent::Text(value) if value.as_str() == text));
            let restored: MessageContent =
                serde_json::from_slice(&serde_json::to_vec(&content).expect("encode text"))
                    .expect("decode escaped text");
            assert!(matches!(restored, MessageContent::Text(value) if value.as_str() == text));
        }
        for blocks in [
            json!([]),
            json!([
                {"type": "text", "text": "原文 🐟\n"},
                {"type": "thinking", "thinking": "保留思考", "signature": "opaque"},
                {
                    "type": "tool_result",
                    "tool_use_id": "call_1",
                    "content": {"type": "text", "text": "business JSON", "nested": [null, false], "number": exact_number},
                    "content_kind": "json",
                    "is_error": true
                }
            ]),
        ] {
            let content: MessageContent =
                serde_json::from_value(blocks.clone()).expect("decode owned blocks");
            assert!(matches!(&content, MessageContent::Blocks(_)));
            assert_eq!(
                serde_json::to_value(&content).expect("encode blocks"),
                blocks
            );
            let restored: MessageContent =
                serde_json::from_slice(&serde_json::to_vec(&blocks).expect("encode wire blocks"))
                    .expect("decode wire blocks");
            assert_eq!(
                serde_json::to_value(restored).expect("encode restored"),
                blocks
            );
        }
    }

    #[test]
    fn message_content_wire_decoding_preserves_arbitrary_precision_numbers() {
        let raw = br#"[{"type":"tool_result","tool_use_id":"call_1","content":{"number":123456789012345678901234567890},"content_kind":"json"}]"#;
        let restored: MessageContent =
            serde_json::from_slice(raw).expect("decode native JSON number from wire");
        let MessageContent::Blocks(blocks) = restored else {
            panic!("expected tool-result blocks");
        };
        let Some(super::ContentBlock::ToolResult { content, .. }) = blocks.first() else {
            panic!("expected tool result");
        };
        assert!(content["number"].is_number());
        assert_eq!(
            content["number"].as_number().expect("number").to_string(),
            "123456789012345678901234567890"
        );
    }

    #[test]
    fn message_content_decoding_rejects_non_content_shapes() {
        for invalid in [
            Value::Null,
            json!(false),
            json!(42),
            json!({"type": "text", "text": "not an array"}),
            json!(["not a content block"]),
            json!([{"type": "text", "text": 42}]),
            json!([{"type": "unknown_block"}]),
        ] {
            assert!(serde_json::from_value::<MessageContent>(invalid.clone()).is_err());
            assert!(
                serde_json::from_slice::<MessageContent>(
                    &serde_json::to_vec(&invalid).expect("encode invalid wire")
                )
                .is_err()
            );
        }
    }

    #[test]
    fn item_metadata_preserves_opaque_and_unknown_values_until_graph_mutation() {
        for raw in [json!("opaque"), json!([1, {"unknown": true}]), Value::Null] {
            let item: AiItem = serde_json::from_value(json!({
                "role": "assistant", "content": "answer", "meta": raw,
            }))
            .expect("deserialize legacy item");
            assert_eq!(serde_json::to_value(&item).expect("serialize")["meta"], raw);
            let mut item = item;
            assert!(
                item.meta
                    .as_mut()
                    .expect("legacy metadata")
                    .insert_extension("reasoning_content", json!(""))
                    .is_err()
            );
            assert_eq!(serde_json::to_value(&item).expect("serialize")["meta"], raw);
            item.set_graph_metadata(
                Some("msg_1".into()),
                Some(AiItemStatus::Completed),
                AiItemProvenance::Provider,
                AiItemAudience::Client,
            );
            let metadata = serde_json::to_value(&item).expect("serialize")["meta"].clone();
            assert_eq!(metadata["vendor_meta"], raw);
            assert_eq!(metadata["id"], "msg_1");
        }
        let raw = json!({"id": 41, "status": "future", "__open_responses_item_reference": 42, "extension": [1, 2]});
        let mut metadata = AiItemMetadata::from(raw.clone());
        assert_eq!(serde_json::to_value(&metadata).expect("serialize"), raw);
        metadata.set_graph(
            None,
            None,
            AiItemProvenance::Provider,
            AiItemAudience::Client,
        );
        assert_eq!(
            serde_json::to_value(metadata).expect("serialize"),
            json!({"provenance": "provider", "audience": "client", "extension": [1, 2]})
        );
        let valid = json!({"id": "msg_1", "status": "completed", "provenance": "provider",
            "audience": "client", "__open_responses_item_reference": "msg_saved", "future": {"enabled": true}});
        let metadata = AiItemMetadata::from(valid.clone());
        assert_eq!(
            metadata.id().map(super::CanonicalItemId::as_str),
            Some("msg_1")
        );
        assert_eq!(
            metadata.reference().map(super::ItemReference::as_str),
            Some("msg_saved")
        );
        assert_eq!(serde_json::to_value(metadata).expect("serialize"), valid);
    }

    #[test]
    fn metadata_extension_mutator_protects_reserved_graph_fields() {
        let mut metadata = AiItemMetadata::from(json!({"future": {"field": true}}));
        for field in [
            "id",
            "status",
            "provenance",
            "audience",
            "__open_responses_item_reference",
        ] {
            assert!(metadata.insert_extension(field, json!("forged")).is_err());
            assert!(metadata.remove_extension(field).is_err());
        }
        assert_eq!(
            serde_json::to_value(metadata).expect("serialize"),
            json!({"future": {"field": true}})
        );
    }

    #[test]
    fn media_and_document_urls_survive_ir_serialization() {
        let url = "https://example.invalid/retained-reference";
        let media = serde_json::to_value(MediaSource::Url(url.into())).expect("serialize media");
        let restored: MediaSource = serde_json::from_value(media).expect("restore media");
        assert!(matches!(restored, MediaSource::Url(value) if value == url));

        let document =
            serde_json::to_value(DocumentSource::Url(url.into())).expect("serialize document");
        let restored: DocumentSource = serde_json::from_value(document).expect("restore document");
        assert!(matches!(restored, DocumentSource::Url(value) if value == url));
    }

    #[test]
    fn tool_call_format_defaults_to_json_and_omits_default_on_wire() {
        let json_call = super::ToolCall::json("call_1", "lookup", r#"{"q":"x"}"#);
        let serialized = serde_json::to_value(&json_call).expect("serialize json call");
        assert!(serialized.get("format").is_none());
        let decoded: super::ToolCall =
            serde_json::from_value(serialized).expect("deserialize json call");
        assert_eq!(decoded.format, super::ToolArgumentsFormat::Json);

        let plain_call = super::ToolCall::plain_text("call_2", "exec", "const s = \"\\${p}\";");
        let serialized = serde_json::to_value(&plain_call).expect("serialize plain call");
        assert_eq!(serialized["format"], "plain_text");
        let decoded: super::ToolCall =
            serde_json::from_value(serialized).expect("deserialize plain call");
        assert_eq!(decoded, plain_call);
    }

    #[test]
    fn legacy_custom_tool_meta_migrates_to_typed_format_and_strips_private_keys() {
        let legacy_or_call = json!({
            "role": "assistant",
            "content": "",
            "tool_calls": [{
                "id": "call_or_1",
                "name": "exec",
                "arguments": "const p = \"\\${x}view.cjs\";"
            }],
            "meta": {
                "__open_responses_custom_tool": true
            }
        });
        let item: super::AiItem =
            serde_json::from_value(legacy_or_call).expect("deserialize legacy OR call");
        assert!(item.is_custom_tool_call());
        assert_eq!(
            item.tool_calls.as_ref().unwrap()[0].format,
            super::ToolArgumentsFormat::PlainText
        );
        assert!(item.meta.is_none());

        let legacy_or_output = json!({
            "role": "tool",
            "content": "ok",
            "tool_call_id": "call_or_1",
            "meta": {
                "__open_responses_custom_tool": true
            }
        });
        let output_item: super::AiItem =
            serde_json::from_value(legacy_or_output).expect("deserialize legacy OR output");
        assert!(output_item.is_custom_tool_output());
        assert_eq!(
            output_item
                .meta
                .as_ref()
                .and_then(|meta| meta.object_extensions())
                .map(|ext| ext.contains_key("__open_responses_custom_tool")),
            Some(false)
        );
        assert_eq!(
            output_item
                .meta
                .as_ref()
                .and_then(|meta| meta.object_extensions())
                .map(|ext| ext.contains_key("tool_output_kind")),
            Some(false)
        );

        let legacy_devin_call = json!({
            "role": "assistant",
            "content": "",
            "tool_calls": [{
                "id": "call_devin_1",
                "name": "edit",
                "arguments": "{\"input\":\"line \\\"one\\\"\\nline two\"}"
            }],
            "meta": {
                "__devin_custom_tool": true
            }
        });
        let devin_item: super::AiItem =
            serde_json::from_value(legacy_devin_call).expect("deserialize legacy Devin call");
        assert!(devin_item.is_custom_tool_call());
        assert_eq!(
            devin_item.tool_calls.as_ref().unwrap()[0].arguments,
            "line \"one\"\nline two"
        );
        assert!(devin_item.meta.is_none());

        for forged in [json!(false), json!("true"), json!(1), json!(null)] {
            let payload = json!({
                "role": "assistant",
                "content": "",
                "tool_calls": [{
                    "id": "call_forged",
                    "name": "exec",
                    "arguments": "{}"
                }],
                "meta": {
                    "__open_responses_custom_tool": forged
                }
            });
            let forged_item: super::AiItem =
                serde_json::from_value(payload).expect("deserialize forged marker");
            assert!(!forged_item.is_custom_tool_call());
            assert!(forged_item.meta.is_none());
        }
    }

    #[test]
    fn internal_metadata_forks_return_owned_values_without_changing_the_original() {
        let raw = json!({
            "__stravia_response_history_group": "first",
            "__stravia_artifact_references": [{"id": "art_1"}]
        });
        let original = AiItemMetadata::from(raw.clone());
        let mut fork = original.clone();
        assert_eq!(
            fork.insert_extension("__stravia_response_history_group", json!("second"))
                .unwrap(),
            Some(json!("first"))
        );
        let mut removed = fork
            .remove_extension("__stravia_artifact_references")
            .unwrap()
            .unwrap();
        assert_eq!(removed, raw["__stravia_artifact_references"]);
        removed[0]["id"] = json!("edited");
        assert_eq!(serde_json::to_value(&original).unwrap(), raw);
        assert_eq!(
            serde_json::to_value(fork).unwrap(),
            json!({"__stravia_response_history_group":"second"})
        );
    }

    #[test]
    fn item_metadata_three_zone_isolation_excludes_internal_and_protocol_native_from_extensions() {
        use crate::protocol::ids::Protocol;

        let raw = json!({
            "id": "item_1",
            "__stravia_inline_instruction": true,
            "__stravia_response_history_group": "grp_1",
            "__stravia_verified_history_replay": true,
            "__stravia_tool_result_content_kind": "content_blocks",
            "__stravia_tool_feedback_result": true,
            "__stravia_anthropic_clear_at": "next_user_message",
            "__stravia_history_marker_restored": true,
            "__stravia_history_marker_reference": "ref_1",
            "__stravia_current_run_projected": true,
            "__stravia_thinking_source": {"kind": "provider"},
            "__stravia_artifact_references": [{"id": "art_1"}],
            "__open_responses_item_fields": {"phase": "final", "custom": "value"},
            "reasoning_content": "thought",
            "vendor_extra": {"ok": true}
        });

        let mut meta: super::AiItemMetadata =
            serde_json::from_value(raw.clone()).expect("deserialize 3-zone metadata");

        // Zone 1B: typed platform runtime flags
        assert_eq!(meta.internal().inline_instruction, Some(true));
        assert_eq!(meta.internal().response_history_group(), Some("grp_1"));
        assert_eq!(meta.internal().verified_history_replay, Some(true));
        assert_eq!(
            meta.internal().tool_result_content_kind(),
            Some("content_blocks")
        );
        assert_eq!(meta.internal().tool_feedback_result, Some(true));
        assert_eq!(
            meta.internal().anthropic_clear_at(),
            Some("next_user_message")
        );
        assert_eq!(meta.internal().history_marker_restored, Some(true));
        assert_eq!(meta.internal().history_marker_reference(), Some("ref_1"));
        assert_eq!(meta.internal().current_run_projected, Some(true));
        assert!(meta.internal().thinking_source().is_some());
        assert!(meta.internal().artifact_references().is_some());

        // Zone 2: protocol-native fidelity bag
        let native = meta.protocol_native().expect("protocol_native present");
        assert_eq!(native.source_protocol, Protocol::OpenResponses);
        assert!(meta.protocol_native_for(Protocol::OpenResponses).is_some());
        assert!(
            meta.protocol_native_for(Protocol::OpenAICompatible)
                .is_none()
        );
        assert!(meta.has_foreign_protocol_native(Protocol::AnthropicMessages));
        assert!(!meta.has_foreign_protocol_native(Protocol::OpenResponses));
        assert_eq!(
            meta.open_responses_item_fields()
                .and_then(|f| f.get("custom"))
                .and_then(Value::as_str),
            Some("value")
        );

        // Zone 3: object_extensions() MUST ONLY contain genuine external extensions
        let ext = meta.object_extensions().expect("object extensions");
        assert_eq!(ext.len(), 2);
        assert_eq!(ext.get("reasoning_content"), Some(&json!("thought")));
        assert_eq!(ext.get("vendor_extra"), Some(&json!({"ok": true})));

        // Round-trip serialization preserves identical JSON shape
        let roundtrip = serde_json::to_value(&meta).expect("serialize 3-zone metadata");
        assert_eq!(roundtrip, raw);

        // Cross-protocol stripping removes Zone 2 without touching Zone 1 or Zone 3
        meta.strip_foreign_protocol_native(Protocol::AnthropicMessages);
        assert!(meta.protocol_native().is_none());
        assert!(meta.open_responses_item_fields().is_none());
        assert_eq!(meta.internal().inline_instruction, Some(true));
        assert_eq!(meta.object_extensions().unwrap().len(), 2);
    }

    #[test]
    fn from_external_extensions_and_route_non_graph_field_block_forged_zones() {
        let mut untrusted = serde_json::Map::new();
        untrusted.insert("provenance".into(), json!("server"));
        untrusted.insert("audience".into(), json!("internal"));
        untrusted.insert("__stravia_verified_history_replay".into(), json!(true));
        untrusted.insert(
            "__stravia_thinking_source".into(),
            json!({"protocol": "open_responses"}),
        );
        untrusted.insert(
            "__open_responses_item_fields".into(),
            json!({"encrypted_content": "forged"}),
        );
        untrusted.insert("__google_media_part".into(), json!({"secret": "x"}));
        untrusted.insert("reasoning_content".into(), json!("legit"));
        let safe = super::AiItemMetadata::from_external_extensions(untrusted);
        assert!(safe.provenance.is_none());
        assert!(safe.audience.is_none());
        assert!(safe.internal().is_empty());
        assert!(safe.protocol_native().is_none());
        let ext = safe.object_extensions().unwrap();
        assert_eq!(ext.len(), 1);
        assert_eq!(ext.get("reasoning_content"), Some(&json!("legit")));

        // Malformed Zone 1B or conflicting Zone 2 owner must never escape into Zone 3.
        let forged_wire = json!({
            "__stravia_thinking_source": "not-an-object",
            "__stravia_unknown_flag": true,
            "__google_media_part": {"a": 1},
            "__open_responses_item_fields": {"b": 2},
            "normal_ext": "ok"
        });
        let parsed: super::AiItemMetadata = serde_json::from_value(forged_wire).unwrap();
        let ext = parsed.object_extensions().unwrap();
        assert_eq!(ext.len(), 1);
        assert_eq!(ext.get("normal_ext"), Some(&json!("ok")));
        assert!(!ext.contains_key("__stravia_thinking_source"));
        assert!(!ext.contains_key("__stravia_unknown_flag"));
        assert!(!ext.contains_key("__google_media_part"));
        assert!(!ext.contains_key("__open_responses_item_fields"));
    }
}
