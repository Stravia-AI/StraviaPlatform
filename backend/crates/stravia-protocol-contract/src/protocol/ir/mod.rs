//! Internal Representation (IR) for Stravia Agent infra.
//!
//! # Design principles
//!
//! 1. **Unified controls** — supported request intent has one typed canonical
//!    field; unsupported vendor controls are discarded at the protocol boundary.
//!    `ProtocolExt` is only a legacy snapshot DTO, not runtime request state.
//! 2. **Lossless envelope** — `RawEnvelope` keeps a snapshot of the original
//!    request body + headers for pass-through and audit.
//! 3. **Repair, not validate** — `repair.rs` performs single-direction
//!    mutations (fill missing `tool_call_id`, fix orphaned refs) without
//!    rejecting the request.

pub mod cache;
pub mod content;
pub mod envelope;
pub mod error;
mod ext;
pub mod instructions;
pub mod native_tools;

/// 仅在上游协议要求显式输出预算时使用，不属于模型规格。
pub const DEFAULT_MAX_OUTPUT_TOKENS: u32 = 64_000;

pub fn default_max_output_tokens(output: Option<u32>, context: Option<u64>) -> u32 {
    output.filter(|n| *n > 0).unwrap_or_else(|| {
        context
            .filter(|n| *n > 0)
            .and_then(|n| u32::try_from(n).ok())
            .map_or(DEFAULT_MAX_OUTPUT_TOKENS, |n| {
                n.min(DEFAULT_MAX_OUTPUT_TOKENS)
            })
    })
}

#[test]
fn output_defaults_use_context_only_when_model_output_is_unknown() {
    assert_eq!(
        default_max_output_tokens(Some(128_000), Some(8_192)),
        128_000
    );
    assert_eq!(default_max_output_tokens(None, Some(8_192)), 8_192);
    assert_eq!(default_max_output_tokens(Some(0), Some(u64::MAX)), 64_000);
    assert_eq!(default_max_output_tokens(None, Some(0)), 64_000);
    assert_eq!(default_max_output_tokens(None, None), 64_000);
}
pub mod parameters;
pub mod platform_tool_activity;
pub mod repair;
pub mod request;
pub mod response;
pub mod schema;
pub mod stream;
pub mod usage;
pub mod vendor_ext;

// ── Cache ──────────────────────────────────────────────────────────────────────
pub use cache::{CacheControl, CacheTtl};

// ── Error ──────────────────────────────────────────────────────────────────────
pub use error::{AiError, AiErrorKind};

// ── ProtocolExt ───────────────────────────────────────────────────────────────
use ext::ProtocolExt;
pub use native_tools::{
    CodeExecutionTool, CustomTool, ImageGenerationTool, NamespaceMember, NativeTool,
    NativeToolKind, STRAVIA_ANTHROPIC_WEB_SEARCH_TOOL_USE_ID_PREFIX, SearchContextSize,
    ToolGrammar, ToolNamespace, ToolSearchTool, UserLocation, WebSearchTool,
    native_tool_from_anthropic, native_tool_from_chat_web_search_options, native_tool_from_gemini,
    native_tool_from_responses, native_tool_to_anthropic, native_tool_to_chat_web_search_options,
    native_tool_to_gemini, native_tool_to_responses,
};
pub use parameters::{
    AudioOutput, CacheParameters, CacheRetention, CompactionControl, Continuation, Modality,
    ParameterReset, RequestParameters, ServiceTier, SessionParameters, Truncation, Verbosity,
};
pub use platform_tool_activity::{
    ACTIVITY_TITLE_PARAM, LEGACY_HISTORY_MARKER_PREFIX, LEGACY_HISTORY_MARKER_SUFFIX,
    LEGACY_STRAVIA_SIGNATURE_MARKER_PREFIX, MAX_ACTIVITY_TITLE_CHARS, PlatformToolActivity,
    PlatformToolActivityKind, PlatformToolActivityResult, PlatformToolActivitySearchSource,
    PlatformToolActivityStatus, PlatformToolActivityStep, STRAVIA_ACTIVITY_LINE_PREFIX,
    STRAVIA_HISTORY_REF_BADGE_PREFIX, STRAVIA_HISTORY_REF_BADGE_SUFFIX,
    STRAVIA_HISTORY_REF_MD_PREFIX, STRAVIA_HISTORY_REF_MD_SUFFIX,
    STRAVIA_RESPONSES_ACTIVITY_ITEM_ID_PREFIX, STRAVIA_SIGNATURE_MARKER_PREFIX,
    STRAVIA_TAG_BADGE_END, STRAVIA_TAG_MD_END, STRAVIA_TEXT_MD_PREFIX,
    STRAVIA_THINKING_BADGE_PREFIX, STRAVIA_THINKING_MD_PREFIX, decode_signature_marker,
    encode_signature_marker, extract_history_marker_reference, format_activity_done_line,
    format_activity_elapsed_ms, format_activity_lines, format_activity_progress_line,
    format_activity_result_detail, format_activity_start_line, format_history_marker_badge,
    format_history_marker_md, is_pure_stravia_activity_text, is_stravia_activity_line,
    is_stravia_signature_marker, strip_stravia_activity_lines,
};

// ── Request ───────────────────────────────────────────────────────────────────
pub use request::TOOL_RESULT_CONTENT_KIND_META;
pub use request::{
    AiItem, AiItemAudience, AiItemMetadata, AiItemProvenance, AiItemStatus, AiRequest,
    CanonicalItemId, ConfigurationUpdate, ContentBlock, DocumentSource, GenerationConfig,
    ItemReference, MediaSource, MessageContent, ReasoningConfig, ReasoningSummary, RequestMetadata,
    ResponseFormat, Role, StreamConfig, ToolCall, ToolCallId, ToolChoice, ToolResultContentKind,
    ToolSpec,
};

// ── Response ──────────────────────────────────────────────────────────────────
pub use response::{AiResponse, NativeCompactionResponse};

// ── Schema ────────────────────────────────────────────────────────────────────
pub use schema::SchemaObject;

// ── Stream ────────────────────────────────────────────────────────────────────
pub use stream::StreamDelta as AiStreamDelta;

// ── Usage ─────────────────────────────────────────────────────────────────────
pub use usage::{ServerToolUsage, Usage};

// ── Vendor ────────────────────────────────────────────────────────────────────
pub use envelope::RawEnvelope;
pub use vendor_ext::VendorExtensions;
