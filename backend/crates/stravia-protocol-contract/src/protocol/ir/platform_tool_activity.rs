//! Protocol-agnostic IR for live and terminal Platform Tool activity projection.
//!
//! Platform Tools (`StraviaRead`, `StraviaGenerate`, built-in Agent calls, etc.)
//! emit structured activity lifecycle deltas (`Start` -> `Progress` -> `Done`)
//! that reduce to a canonical [`PlatformToolActivity`] content block. Each
//! protocol codec maps this IR symmetrically into its safest wire carrier
//! without client-specific branching in the inference engine.

use serde::{Deserialize, Serialize};

/// Open Responses `reasoning` item ID prefix for synthesized Platform Tool activity items.
pub const STRAVIA_RESPONSES_ACTIVITY_ITEM_ID_PREFIX: &str = "rs_stravia_";

/// Controlled prefix carried in Anthropic `thinking.signature` and Google Gemini
/// `thoughtSignature` for synthesized History Markers (platform tools and protected thinking).
pub const STRAVIA_SIGNATURE_MARKER_PREFIX: &str = "stravia:h:";

/// Legacy signature marker prefix accepted during the dual-read compatibility window.
pub const LEGACY_STRAVIA_SIGNATURE_MARKER_PREFIX: &str = "stravia_sh:";

/// New Markdown-invisible History Marker reference token (`<!-- Stravia Ref · <id> -->`).
pub const STRAVIA_HISTORY_REF_MD_PREFIX: &str = "<!-- Stravia Ref · ";
pub const STRAVIA_HISTORY_REF_MD_SUFFIX: &str = " -->";

/// New plain-text badge History Marker reference token (`[Stravia · Ref · <id>]`).
pub const STRAVIA_HISTORY_REF_BADGE_PREFIX: &str = "[Stravia · Ref · ";
pub const STRAVIA_HISTORY_REF_BADGE_SUFFIX: &str = "]";

/// New plain-text badge Thinking Projection delimiters (`[Stravia · Thinking · <id>]` … `[/Stravia]`).
pub const STRAVIA_THINKING_BADGE_PREFIX: &str = "[Stravia · Thinking · ";
pub const STRAVIA_TAG_BADGE_END: &str = "[/Stravia]";

/// New Markdown-invisible Thinking / Text Projection delimiters
/// (`<!-- Stravia Thinking · <id> -->` / `<!-- Stravia Text · <id> -->` … `<!-- /Stravia -->`).
pub const STRAVIA_THINKING_MD_PREFIX: &str = "<!-- Stravia Thinking · ";
pub const STRAVIA_TEXT_MD_PREFIX: &str = "<!-- Stravia Text · ";
pub const STRAVIA_TAG_MD_END: &str = "<!-- /Stravia -->";

/// Legacy History Marker prefix/suffix accepted during the dual-read compatibility window.
pub const LEGACY_HISTORY_MARKER_PREFIX: &str = "<!--sh:";
pub const LEGACY_HISTORY_MARKER_SUFFIX: &str = "-->";

/// Uniform plain-text prefix rendered by text-based protocol carriers
/// (Open Responses `reasoning.summary`, Anthropic `thinking`, OpenAI Chat
/// `reasoning_content`, Google Gemini `thought`).
pub const STRAVIA_ACTIVITY_LINE_PREFIX: &str = "[Stravia · ";

/// Maximum Unicode scalar count for sanitized `activity_title` values.
pub const MAX_ACTIVITY_TITLE_CHARS: usize = 80;

/// Reserved model-side tool parameter name for natural-language action titles.
pub const ACTIVITY_TITLE_PARAM: &str = "activity_title";

/// Format a History Marker reference in Markdown-invisible HTML comment syntax.
pub fn format_history_marker_md(reference: &str) -> String {
    format!("{STRAVIA_HISTORY_REF_MD_PREFIX}{reference}{STRAVIA_HISTORY_REF_MD_SUFFIX}")
}

/// Format a History Marker reference in plain-text badge syntax (`reasoning_content`).
pub fn format_history_marker_badge(reference: &str) -> String {
    format!("{STRAVIA_HISTORY_REF_BADGE_PREFIX}{reference}{STRAVIA_HISTORY_REF_BADGE_SUFFIX}")
}

/// Extract the opaque History Marker reference from a new or legacy History Marker token.
pub fn extract_history_marker_reference(token: &str) -> Option<&str> {
    token
        .strip_prefix(STRAVIA_HISTORY_REF_MD_PREFIX)
        .and_then(|rest| rest.strip_suffix(STRAVIA_HISTORY_REF_MD_SUFFIX))
        .or_else(|| {
            token
                .strip_prefix(STRAVIA_HISTORY_REF_BADGE_PREFIX)
                .and_then(|rest| rest.strip_suffix(STRAVIA_HISTORY_REF_BADGE_SUFFIX))
        })
        .or_else(|| {
            token
                .strip_prefix(LEGACY_HISTORY_MARKER_PREFIX)
                .and_then(|rest| rest.strip_suffix(LEGACY_HISTORY_MARKER_SUFFIX))
        })
        .filter(|reference| !reference.is_empty())
}

/// Encode a History Marker reference into the controlled signature carrier format.
pub fn encode_signature_marker(reference: &str) -> String {
    format!("{STRAVIA_SIGNATURE_MARKER_PREFIX}{reference}")
}

/// Decode a History Marker reference from a new or legacy controlled signature carrier.
pub fn decode_signature_marker(signature: &str) -> Option<&str> {
    signature
        .strip_prefix(STRAVIA_SIGNATURE_MARKER_PREFIX)
        .or_else(|| signature.strip_prefix(LEGACY_STRAVIA_SIGNATURE_MARKER_PREFIX))
        .filter(|reference| !reference.is_empty())
}

/// Return whether a signature string carries a Stravia synthetic History Marker (new or legacy).
pub fn is_stravia_signature_marker(signature: &str) -> bool {
    signature.starts_with(STRAVIA_SIGNATURE_MARKER_PREFIX)
        || signature.starts_with(LEGACY_STRAVIA_SIGNATURE_MARKER_PREFIX)
}

/// Return whether a single line is a Stravia-synthesized plain-text activity line.
pub fn is_stravia_activity_line(line: &str) -> bool {
    let trimmed = line.trim();
    if trimmed.starts_with(STRAVIA_THINKING_BADGE_PREFIX)
        || trimmed.starts_with(STRAVIA_HISTORY_REF_BADGE_PREFIX)
    {
        return false;
    }
    trimmed
        .strip_prefix(STRAVIA_ACTIVITY_LINE_PREFIX)
        .is_some_and(|rest| rest.ends_with(']') || rest.contains("] "))
}

/// Strip Stravia-synthesized plain-text activity lines from inbound reasoning text.
///
/// Returns `Some(cleaned)` when at least one synthetic line was removed; returns
/// `None` when the text contained no Stravia activity lines.
pub fn strip_stravia_activity_lines(text: &str) -> Option<String> {
    if !text.contains(STRAVIA_ACTIVITY_LINE_PREFIX) {
        return None;
    }
    let mut removed = false;
    let mut kept = Vec::new();
    for line in text.lines() {
        if is_stravia_activity_line(line) {
            removed = true;
        } else {
            kept.push(line);
        }
    }
    if !removed {
        return None;
    }
    let joined = kept.join("\n");
    Some(joined.trim().to_owned())
}

/// Returns `true` when `text` is either blank or consists exclusively of
/// Stravia-synthesized `[Stravia · ...]` activity lines.
pub fn is_pure_stravia_activity_text(text: &str) -> bool {
    text.trim().is_empty()
        || strip_stravia_activity_lines(text).is_some_and(|remaining| remaining.is_empty())
}

/// Formats an elapsed duration in milliseconds compactly for status lines.
pub fn format_activity_elapsed_ms(elapsed_ms: u64) -> String {
    if elapsed_ms < 1000 {
        format!("{elapsed_ms}ms")
    } else {
        format!("{:.1}s", elapsed_ms as f64 / 1000.0)
    }
}

/// Formats the single-line plain-text start line for a Platform Tool activity:
/// `[Stravia · <Tool>] <Title>`.
pub fn format_activity_start_line(tool_name: &str, title: &str) -> String {
    if title.is_empty() {
        format!("{STRAVIA_ACTIVITY_LINE_PREFIX}{tool_name}]")
    } else {
        format!("{STRAVIA_ACTIVITY_LINE_PREFIX}{tool_name}] {title}")
    }
}

/// Formats a single-line plain-text progress line for a Platform Tool activity:
/// `[Stravia · <Tool>] ↻ <Message>`.
pub fn format_activity_progress_line(
    tool_name: &str,
    phase: &str,
    message: Option<&str>,
) -> String {
    let body = message
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .unwrap_or(phase);
    format!("{STRAVIA_ACTIVITY_LINE_PREFIX}{tool_name}] ↻ {body}")
}

/// Formats a compact detail string from a sanitized [`PlatformToolActivityResult`].
pub fn format_activity_result_detail(result: &PlatformToolActivityResult) -> Option<String> {
    match result {
        PlatformToolActivityResult::Summary { summary } => {
            let trimmed = summary.trim();
            (!trimmed.is_empty()).then(|| trimmed.to_owned())
        }
        PlatformToolActivityResult::WebSearch {
            sources,
            error_code,
            ..
        } => {
            if let Some(code) = error_code.as_deref().filter(|code| !code.is_empty()) {
                Some(code.to_owned())
            } else {
                Some(format!("{} sources", sources.len()))
            }
        }
        PlatformToolActivityResult::WebFetch {
            title,
            summary,
            error_code,
            ..
        } => {
            if let Some(code) = error_code.as_deref().filter(|code| !code.is_empty()) {
                Some(code.to_owned())
            } else if let Some(title) = title.as_deref().filter(|t| !t.trim().is_empty()) {
                Some(title.trim().to_owned())
            } else {
                summary
                    .as_deref()
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .map(str::to_owned)
            }
        }
    }
}

/// Formats the single-line plain-text terminal line for a Platform Tool activity:
/// `[Stravia · <Tool>] ✓/✗ <Title> (<Detail>, <Elapsed>)`.
pub fn format_activity_done_line(
    tool_name: &str,
    title: &str,
    status: PlatformToolActivityStatus,
    result: Option<&PlatformToolActivityResult>,
    elapsed_ms: Option<u64>,
) -> String {
    let icon = match status {
        PlatformToolActivityStatus::Completed => "✓",
        PlatformToolActivityStatus::Failed => "✗",
        PlatformToolActivityStatus::Running => "↻",
    };
    let mut suffix_parts = Vec::with_capacity(2);
    if let Some(detail) = result.and_then(format_activity_result_detail) {
        suffix_parts.push(detail);
    }
    if let Some(ms) = elapsed_ms {
        suffix_parts.push(format_activity_elapsed_ms(ms));
    }
    let suffix = if suffix_parts.is_empty() {
        String::new()
    } else {
        format!(" ({})", suffix_parts.join(", "))
    };
    if title.is_empty() {
        format!("{STRAVIA_ACTIVITY_LINE_PREFIX}{tool_name}] {icon}{suffix}")
    } else {
        format!("{STRAVIA_ACTIVITY_LINE_PREFIX}{tool_name}] {icon} {title}{suffix}")
    }
}

/// Renders a complete [`PlatformToolActivity`] into newline-separated
/// `[Stravia · ...]` status lines (excluding hidden activities).
pub fn format_activity_lines(activity: &PlatformToolActivity) -> String {
    if activity.hidden {
        return String::new();
    }
    let mut lines = Vec::with_capacity(activity.steps.len() + 2);
    lines.push(format_activity_start_line(
        &activity.tool_name,
        &activity.title,
    ));
    for step in &activity.steps {
        lines.push(format_activity_progress_line(
            &activity.tool_name,
            &step.phase,
            step.message.as_deref(),
        ));
    }
    if activity.status != PlatformToolActivityStatus::Running {
        lines.push(format_activity_done_line(
            &activity.tool_name,
            &activity.title,
            activity.status,
            activity.result.as_ref(),
            activity.elapsed_ms,
        ));
    }
    lines.join("\n")
}

fn is_false(value: &bool) -> bool {
    !*value
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PlatformToolActivityKind {
    #[default]
    Generic,
    WebSearch,
    WebFetch,
    MediaGeneration,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PlatformToolActivityStatus {
    #[default]
    Running,
    Completed,
    Failed,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PlatformToolActivityStep {
    pub phase: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub message: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PlatformToolActivitySearchSource {
    pub url: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub title: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub page_age: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum PlatformToolActivityResult {
    Summary {
        summary: String,
    },
    WebSearch {
        query: String,
        #[serde(default)]
        sources: Vec<PlatformToolActivitySearchSource>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        error_code: Option<String>,
    },
    WebFetch {
        url: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        title: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        summary: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        error_code: Option<String>,
    },
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PlatformToolActivity {
    pub activity_id: String,
    pub tool_name: String,
    pub title: String,
    #[serde(default)]
    pub kind: PlatformToolActivityKind,
    #[serde(default)]
    pub status: PlatformToolActivityStatus,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub query: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub url: Option<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub steps: Vec<PlatformToolActivityStep>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub result: Option<PlatformToolActivityResult>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub elapsed_ms: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub history_marker: Option<String>,
    /// When `true` (`platform_tool_display = off`), visible activity text and
    /// native search/fetch cards are suppressed while invisible History Marker
    /// carriers remain active on supporting protocols.
    #[serde(default, skip_serializing_if = "is_false")]
    pub hidden: bool,
}

impl PlatformToolActivity {
    /// Extract the opaque marker reference from `history_marker` when present.
    pub fn marker_reference(&self) -> Option<&str> {
        self.history_marker
            .as_deref()
            .and_then(extract_history_marker_reference)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn signature_marker_round_trip() {
        let encoded = encode_signature_marker("AppleDataNodePathUserCodeLink");
        assert_eq!(encoded, "stravia:h:AppleDataNodePathUserCodeLink");
        assert!(is_stravia_signature_marker(&encoded));
        assert_eq!(
            decode_signature_marker(&encoded),
            Some("AppleDataNodePathUserCodeLink")
        );
        // Legacy dual-read
        assert!(is_stravia_signature_marker("stravia_sh:abc123"));
        assert_eq!(decode_signature_marker("stravia_sh:abc123"), Some("abc123"));
        assert!(!is_stravia_signature_marker("opaque-provider-sig"));
        assert_eq!(decode_signature_marker("stravia:h:"), None);
        assert_eq!(decode_signature_marker("stravia_sh:"), None);
    }

    #[test]
    fn history_marker_reference_extraction_supports_new_and_legacy() {
        let id = "AppleDataNodePathUserCodeLink";
        assert_eq!(
            extract_history_marker_reference(&format_history_marker_md(id)),
            Some(id)
        );
        assert_eq!(
            extract_history_marker_reference(&format_history_marker_badge(id)),
            Some(id)
        );
        assert_eq!(
            extract_history_marker_reference("<!--sh:abcdefghijklmnopqrstuvwxyzab-->"),
            Some("abcdefghijklmnopqrstuvwxyzab")
        );
        assert_eq!(extract_history_marker_reference("<!--sh:-->"), None);
        assert_eq!(
            extract_history_marker_reference("<!-- Stravia Ref ·  -->"),
            None
        );
    }

    #[test]
    fn strip_stravia_activity_lines_removes_only_synthetic_lines() {
        let only_synthetic = "[Stravia · StraviaRead] 搜索文档\n[Stravia · StraviaRead] ✓ 搜索文档 (3 sources, 1.2s)";
        assert_eq!(
            strip_stravia_activity_lines(only_synthetic),
            Some(String::new())
        );

        let mixed = "Model thought line\n[Stravia · StraviaRead] 搜索文档\nAnother thought";
        assert_eq!(
            strip_stravia_activity_lines(mixed),
            Some("Model thought line\nAnother thought".to_owned())
        );

        // New Thinking & Ref badges in OpenAI Chat reasoning_content are NOT activity lines.
        assert!(!is_stravia_activity_line(
            "[Stravia · Thinking · AppleDataNodePathUserCodeLink]"
        ));
        assert!(!is_stravia_activity_line(
            "[Stravia · Ref · AppleDataNodePathUserCodeLink]"
        ));
        assert_eq!(
            strip_stravia_activity_lines("[Stravia · Thinking · AppleDataNodePathUserCodeLink]"),
            None
        );

        assert_eq!(strip_stravia_activity_lines("Normal model reasoning"), None);
    }
}
