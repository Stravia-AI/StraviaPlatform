use serde::{Deserialize, Serialize};
use serde_json::Value;

// ── Primitive helpers ─────────────────────────────────────────────────────────

#[derive(Debug, Clone, Deserialize, Serialize)]
pub struct CacheControl {
    #[serde(rename = "type")]
    pub kind: String, // "ephemeral"
    #[serde(skip_serializing_if = "Option::is_none")]
    pub ttl: Option<String>,
}

#[derive(Debug, Clone, Deserialize, Serialize)]
pub struct ThinkingConfig {
    #[serde(rename = "type")]
    pub kind: String, // "adaptive" | "disabled" ("enabled" rejected with 400 migration hint)
    #[serde(skip_serializing_if = "Option::is_none")]
    pub budget_tokens: Option<Value>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub display: Option<String>,
}

// ── Top-level request ─────────────────────────────────────────────────────────

#[derive(Debug, Deserialize, Serialize)]
pub struct AnthropicRequest {
    pub model: String,
    pub messages: Vec<AnthropicMessage>,
    pub max_tokens: Option<u32>,
    #[serde(default)]
    pub stream: bool,
    pub system: Option<AnthropicSystem>,
    pub temperature: Option<f64>,
    pub top_p: Option<f64>,
    pub top_k: Option<u32>,
    pub tools: Option<Vec<AnthropicToolDef>>,
    pub tool_choice: Option<Value>,

    // PR-10 additions ─────────────────────────────────────────────────────────
    pub thinking: Option<ThinkingConfig>,
    pub output_config: Option<Value>,
    #[serde(default, deserialize_with = "present_value")]
    pub cache_control: Option<Value>,
    #[serde(default, deserialize_with = "present_value")]
    pub context_management: Option<Value>,
    #[serde(default, deserialize_with = "present_value")]
    pub container: Option<Value>,
    pub service_tier: Option<String>,
    pub metadata: Option<Value>,
    pub stop_sequences: Option<Vec<String>>,
}

fn present_value<'de, D: serde::Deserializer<'de>>(
    deserializer: D,
) -> Result<Option<Value>, D::Error> {
    Value::deserialize(deserializer).map(Some)
}

// ── System ────────────────────────────────────────────────────────────────────

/// Anthropic `system` field: plain text OR array of typed content blocks
/// (the block form is required when using `cache_control`).
#[derive(Debug, Clone, Deserialize, Serialize)]
#[serde(untagged)]
pub enum AnthropicSystem {
    Text(String),
    Blocks(Vec<AnthropicSystemBlock>),
}

#[derive(Debug, Clone, Deserialize, Serialize)]
pub struct AnthropicSystemBlock {
    #[serde(rename = "type")]
    pub kind: String, // currently always "text"
    pub text: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub cache_control: Option<CacheControl>,
}

// ── Messages ──────────────────────────────────────────────────────────────────

#[derive(Debug, Deserialize, Serialize)]
pub struct AnthropicMessage {
    pub role: String,
    pub content: AnthropicContent,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub clear_at: Option<String>,
}

#[derive(Debug, Deserialize, Serialize)]
#[serde(untagged)]
pub enum AnthropicContent {
    Text(String),
    Blocks(Vec<AnthropicContentBlock>),
}

// ── Content blocks ────────────────────────────────────────────────────────────

#[derive(Debug, Clone, Deserialize, Serialize)]
#[serde(tag = "type")]
pub enum AnthropicContentBlock {
    #[serde(rename = "text")]
    Text {
        text: String,
        #[serde(skip_serializing_if = "Option::is_none")]
        cache_control: Option<CacheControl>,
    },
    #[serde(rename = "thinking")]
    Thinking {
        thinking: String,
        #[serde(default)]
        signature: Option<String>,
        #[serde(skip_serializing_if = "Option::is_none")]
        cache_control: Option<CacheControl>,
    },
    #[serde(rename = "redacted_thinking")]
    RedactedThinking { data: String },
    #[serde(rename = "image")]
    Image {
        source: AnthropicImageSource,
        #[serde(skip_serializing_if = "Option::is_none")]
        cache_control: Option<CacheControl>,
    },
    #[serde(rename = "tool_use")]
    ToolUse {
        id: String,
        name: String,
        input: Value,
        #[serde(skip_serializing_if = "Option::is_none")]
        cache_control: Option<CacheControl>,
    },
    #[serde(rename = "tool_result")]
    ToolResult {
        tool_use_id: String,
        content: Option<Value>,
        #[serde(skip_serializing_if = "Option::is_none")]
        is_error: Option<bool>,
        #[serde(skip_serializing_if = "Option::is_none")]
        cache_control: Option<CacheControl>,
    },
    #[serde(rename = "server_tool_use")]
    ServerToolUse {
        id: String,
        name: String,
        input: Value,
        #[serde(skip_serializing_if = "Option::is_none")]
        cache_control: Option<CacheControl>,
    },
    #[serde(rename = "web_search_tool_result")]
    WebSearchToolResult {
        tool_use_id: String,
        content: Value,
        #[serde(skip_serializing_if = "Option::is_none")]
        cache_control: Option<CacheControl>,
    },
    #[serde(rename = "web_fetch_tool_result")]
    WebFetchToolResult {
        tool_use_id: String,
        content: Value,
        #[serde(skip_serializing_if = "Option::is_none")]
        cache_control: Option<CacheControl>,
    },
    #[serde(rename = "code_execution_tool_result")]
    CodeExecutionToolResult {
        tool_use_id: String,
        content: Value,
        #[serde(skip_serializing_if = "Option::is_none")]
        cache_control: Option<CacheControl>,
    },
    #[serde(rename = "bash_code_execution_tool_result")]
    BashCodeExecutionToolResult {
        tool_use_id: String,
        content: Value,
        #[serde(skip_serializing_if = "Option::is_none")]
        cache_control: Option<CacheControl>,
    },
    #[serde(rename = "text_editor_code_execution_tool_result")]
    TextEditorCodeExecutionToolResult {
        tool_use_id: String,
        content: Value,
        #[serde(skip_serializing_if = "Option::is_none")]
        cache_control: Option<CacheControl>,
    },
    #[serde(rename = "tool_search_tool_result")]
    ToolSearchToolResult {
        tool_use_id: String,
        content: Value,
        #[serde(skip_serializing_if = "Option::is_none")]
        cache_control: Option<CacheControl>,
    },
    /// PDF / text / URL document for context (claude-3-5-sonnet+ with document support).
    #[serde(rename = "document")]
    Document {
        source: DocumentSource,
        #[serde(skip_serializing_if = "Option::is_none")]
        title: Option<String>,
        #[serde(skip_serializing_if = "Option::is_none")]
        context: Option<String>,
        #[serde(skip_serializing_if = "Option::is_none")]
        citations: Option<Value>,
        #[serde(skip_serializing_if = "Option::is_none")]
        cache_control: Option<CacheControl>,
    },
    /// Audio input block.
    #[serde(rename = "input_audio")]
    InputAudio {
        source: AudioSource,
        #[serde(skip_serializing_if = "Option::is_none")]
        cache_control: Option<CacheControl>,
    },
}

impl AnthropicContentBlock {
    pub fn cache_control(&self) -> Option<&CacheControl> {
        match self {
            Self::Text { cache_control, .. }
            | Self::Thinking { cache_control, .. }
            | Self::Image { cache_control, .. }
            | Self::ToolUse { cache_control, .. }
            | Self::ToolResult { cache_control, .. }
            | Self::ServerToolUse { cache_control, .. }
            | Self::WebSearchToolResult { cache_control, .. }
            | Self::WebFetchToolResult { cache_control, .. }
            | Self::CodeExecutionToolResult { cache_control, .. }
            | Self::BashCodeExecutionToolResult { cache_control, .. }
            | Self::TextEditorCodeExecutionToolResult { cache_control, .. }
            | Self::ToolSearchToolResult { cache_control, .. }
            | Self::Document { cache_control, .. }
            | Self::InputAudio { cache_control, .. } => cache_control.as_ref(),
            Self::RedactedThinking { .. } => None,
        }
    }

    pub fn is_exotic(&self) -> bool {
        matches!(self, Self::Document { .. } | Self::InputAudio { .. })
    }

    pub fn is_stravia_synthetic_server_block(&self) -> bool {
        use stravia_runtime_contract::protocol::ir::{
            STRAVIA_ANTHROPIC_WEB_SEARCH_TOOL_USE_ID_PREFIX, is_stravia_signature_marker,
        };
        match self {
            Self::ServerToolUse { id, .. } => {
                id.starts_with(STRAVIA_ANTHROPIC_WEB_SEARCH_TOOL_USE_ID_PREFIX)
            }
            Self::WebSearchToolResult { tool_use_id, .. }
            | Self::WebFetchToolResult { tool_use_id, .. }
            | Self::CodeExecutionToolResult { tool_use_id, .. }
            | Self::BashCodeExecutionToolResult { tool_use_id, .. }
            | Self::TextEditorCodeExecutionToolResult { tool_use_id, .. }
            | Self::ToolSearchToolResult { tool_use_id, .. } => {
                tool_use_id.starts_with(STRAVIA_ANTHROPIC_WEB_SEARCH_TOOL_USE_ID_PREFIX)
            }
            Self::Thinking {
                signature: Some(signature),
                ..
            } => is_stravia_signature_marker(signature),
            _ => false,
        }
    }
}

// ── Source types ──────────────────────────────────────────────────────────────

#[derive(Debug, Clone, Deserialize, Serialize)]
pub struct AnthropicImageSource {
    #[serde(rename = "type")]
    pub source_type: String, // "base64" | "url" | "file"
    #[serde(skip_serializing_if = "Option::is_none")]
    pub file_id: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub media_type: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub data: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub url: Option<String>,
}

#[derive(Debug, Clone, Deserialize, Serialize)]
pub struct DocumentSource {
    #[serde(rename = "type")]
    pub kind: String, // "base64" | "text" | "url" | "content" | "file"
    #[serde(skip_serializing_if = "Option::is_none")]
    pub file_id: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub media_type: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub data: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub url: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub content: Option<Value>,
}

#[derive(Debug, Clone, Deserialize, Serialize)]
pub struct AudioSource {
    #[serde(rename = "type")]
    pub kind: String, // "base64"
    pub media_type: String, // "audio/wav" | "audio/mp3" …
    pub data: String,
}

// ── Tools ─────────────────────────────────────────────────────────────────────

#[derive(Debug, Clone, Deserialize, Serialize)]
pub struct AnthropicToolDef {
    pub name: String,
    pub description: Option<String>,
    /// For function tools the schema goes here; built-in tools may omit it.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub input_schema: Option<Value>,
    /// Canonical strict control, projected subject to aggregate compilation limits.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub strict: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub defer_loading: Option<bool>,
    /// Built-in tool type string e.g. "computer_20241022", "text_editor_20241022".
    #[serde(rename = "type", skip_serializing_if = "Option::is_none")]
    pub tool_type: Option<String>,
    /// Wire-only native fields are reduced by the shared typed tool decoder.
    #[serde(flatten)]
    pub options: serde_json::Map<String, Value>,
}
