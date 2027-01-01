//! Platform Tool `activity_title` schema injection, pre-execution stripping,
//! sanitization, and 3-tier fallback resolution.

use std::time::{Duration, Instant};

use parking_lot::Mutex;
use serde_json::{Value, json};
use stravia_runtime_contract::hook::{
    PlatformTool, PlatformToolActivityMetadata, ToolProgress, ToolProgressSink,
};
use stravia_runtime_contract::protocol::ir::{
    ACTIVITY_TITLE_PARAM, MAX_ACTIVITY_TITLE_CHARS, PlatformToolActivityKind,
};

const PROGRESS_THROTTLE_WINDOW: Duration = Duration::from_millis(250);
const MAX_PROGRESS_PHASE_CHARS: usize = 40;
const MAX_PROGRESS_MESSAGE_CHARS: usize = 120;

const ACTIVITY_TITLE_DESCRIPTION_STRICT: &str = "Short natural-language title describing what this call is doing for the user (match the user's language, e.g. \"Searching Tokio docs\"). Pass null only if no concise title applies. Never include internal stravia:// URIs or secrets.";
const ACTIVITY_TITLE_DESCRIPTION_OPTIONAL: &str = "Optional short natural-language title describing what this call is doing for the user (match the user's language, e.g. \"Searching Tokio docs\"). Never include internal stravia:// URIs or secrets.";

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct ResolvedPlatformToolActivity {
    pub title: String,
    pub kind: PlatformToolActivityKind,
    pub query: Option<String>,
    pub url: Option<String>,
}

/// Inject the model-side `activity_title` parameter into a Platform Tool's
/// exposed JSON Schema without touching public tool definitions.
///
/// - When `strict_schema == true`: `type: ["string", "null"]` and added to `required`.
/// - When `strict_schema == false`: `type: "string"` and omitted from `required`.
pub(crate) fn inject_activity_title_parameter(mut parameters: Value, strict_schema: bool) -> Value {
    let Some(root) = parameters.as_object_mut() else {
        return parameters;
    };
    let is_object_schema = root.get("type").and_then(Value::as_str) == Some("object")
        || root.get("properties").is_some_and(Value::is_object);
    if !is_object_schema {
        return parameters;
    }

    let properties = root
        .entry("properties")
        .or_insert_with(|| Value::Object(serde_json::Map::new()));
    let Some(properties_obj) = properties.as_object_mut() else {
        return parameters;
    };

    if !properties_obj.contains_key(ACTIVITY_TITLE_PARAM) {
        let field_schema = if strict_schema {
            json!({
                "type": ["string", "null"],
                "description": ACTIVITY_TITLE_DESCRIPTION_STRICT,
            })
        } else {
            json!({
                "type": "string",
                "description": ACTIVITY_TITLE_DESCRIPTION_OPTIONAL,
            })
        };
        properties_obj.insert(ACTIVITY_TITLE_PARAM.to_owned(), field_schema);
    }

    if strict_schema {
        let required = root
            .entry("required")
            .or_insert_with(|| Value::Array(Vec::new()));
        if let Some(required_arr) = required.as_array_mut()
            && !required_arr
                .iter()
                .any(|entry| entry.as_str() == Some(ACTIVITY_TITLE_PARAM))
        {
            required_arr.push(Value::String(ACTIVITY_TITLE_PARAM.to_owned()));
        }
    }

    parameters
}

/// Strip `activity_title` from a parsed JSON arguments object before domain
/// tool validation/execution, returning its raw string value if present.
pub(crate) fn strip_activity_title(arguments: &mut Value) -> Option<String> {
    let object = arguments.as_object_mut()?;
    object
        .remove(ACTIVITY_TITLE_PARAM)
        .and_then(|value| match value {
            Value::String(text) => Some(text),
            _ => None,
        })
}

fn sanitize_visible_text(raw: &str, max_chars: usize) -> Option<String> {
    if raw
        .chars()
        .any(|character| character.is_control() || matches!(character, '<' | '>' | '`'))
    {
        return None;
    }
    let collapsed = raw.split_whitespace().collect::<Vec<_>>().join(" ");
    if collapsed.is_empty() {
        return None;
    }
    let lower = collapsed.to_ascii_lowercase();
    if lower.contains("stravia://")
        || lower.contains("<!--sh:")
        || lower.contains("<!--sp:")
        || lower.contains("<!--sr:")
        || lower.contains("<!-- stravia")
        || lower.contains("<!-- /stravia")
        || lower.contains("[stravia ·")
        || lower.contains("[/stravia]")
        || lower.contains("bearer ")
        || lower.contains("sk-")
        || lower.contains("api_key=")
        || lower.contains("token=")
        || lower.contains("password=")
    {
        return None;
    }
    let mut chars = collapsed.chars();
    let prefix: String = chars.by_ref().take(max_chars).collect();
    if chars.next().is_some() {
        let shortened: String = prefix.chars().take(max_chars.saturating_sub(1)).collect();
        let trimmed = shortened.trim_end();
        Some(format!("{trimmed}…"))
    } else {
        Some(prefix)
    }
}

/// Sanitize a candidate `activity_title` string for safe display across all
/// protocol surfaces.
///
/// Rejects control characters, `<`, `>`, backticks, any case-insensitive
/// `stravia://` URI, and raw Stravia marker/placeholder tokens; collapses
/// whitespace and truncates to [`MAX_ACTIVITY_TITLE_CHARS`] Unicode scalars.
pub(crate) fn sanitize_activity_title(raw: &str) -> Option<String> {
    sanitize_visible_text(raw, MAX_ACTIVITY_TITLE_CHARS)
}

/// Sanitize a public HTTP(S) URL for visible activity metadata by stripping
/// userinfo (`user:pass@`), query string (`?...`), and fragment (`#...`).
pub(crate) fn sanitize_public_url(raw: &str) -> Option<String> {
    let mut parsed = url::Url::parse(raw.trim()).ok()?;
    if !matches!(parsed.scheme(), "http" | "https") {
        return None;
    }
    let _ = parsed.set_username("");
    let _ = parsed.set_password(None);
    parsed.set_query(None);
    parsed.set_fragment(None);
    Some(parsed.to_string())
}

/// Format a sanitized `host/path` summary for `WebFetch` fallback titles
/// (strips userinfo, query string, and fragment).
pub(crate) fn display_url_host_path(raw: &str) -> Option<String> {
    let parsed = url::Url::parse(raw.trim()).ok()?;
    if !matches!(parsed.scheme(), "http" | "https") {
        return None;
    }
    let host = parsed.host_str()?;
    let path = parsed.path().trim_end_matches('/');
    if path.is_empty() {
        Some(host.to_owned())
    } else {
        Some(format!("{host}{path}"))
    }
}

/// Resolve sanitized display title + activity classification metadata for a
/// Platform Tool invocation using the 3-tier fallback chain:
/// 1. Model-supplied `activity_title` (sanitized)
/// 2. Tool-specific parameter fallback (`PlatformTool::activity_title_fallback`, sanitized)
/// 3. Tool static `activity_label()` / fallback label
pub(crate) fn describe_platform_tool_activity(
    raw_arguments: &str,
    tool: Option<&dyn PlatformTool>,
    fallback_label: &str,
) -> ResolvedPlatformToolActivity {
    let mut parsed = serde_json::from_str::<Value>(raw_arguments).ok();
    let model_title = parsed.as_mut().and_then(strip_activity_title);
    let stripped_args = parsed.as_ref();

    let tier1 = model_title.as_deref().and_then(sanitize_activity_title);
    let tier2 = if tier1.is_none() {
        tool.and_then(|tool| stripped_args.and_then(|args| tool.activity_title_fallback(args)))
            .as_deref()
            .and_then(sanitize_activity_title)
    } else {
        None
    };
    let title = tier1.or(tier2).unwrap_or_else(|| {
        tool.map(|tool| tool.activity_label())
            .unwrap_or(fallback_label)
            .to_owned()
    });

    let PlatformToolActivityMetadata { kind, query, url } = tool
        .and_then(|tool| stripped_args.map(|args| tool.activity_metadata(args)))
        .unwrap_or_default();

    ResolvedPlatformToolActivity {
        title,
        kind,
        query,
        url,
    }
}

/// Real-time progress update emitted by an in-flight Platform Tool execution.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct PlatformToolProgressEvent {
    pub activity_id: String,
    pub phase: String,
    pub message: Option<String>,
}

pub(crate) fn sanitize_progress_text(raw: &str, max_chars: usize) -> Option<String> {
    sanitize_visible_text(raw, max_chars)
}

#[derive(Default)]
struct ProgressThrottleState {
    last_phase: Option<String>,
    last_message: Option<String>,
    last_emitted_at: Option<Instant>,
}

/// Live [`ToolProgressSink`] that sanitizes, deduplicates, and throttles
/// same-phase progress updates to 250ms while allowing phase transitions
/// through immediately.
pub(crate) struct LiveToolProgressSink {
    activity_id: String,
    tx: tokio::sync::mpsc::Sender<PlatformToolProgressEvent>,
    state: Mutex<ProgressThrottleState>,
}

impl LiveToolProgressSink {
    pub(crate) fn new(
        activity_id: String,
        tx: tokio::sync::mpsc::Sender<PlatformToolProgressEvent>,
    ) -> Self {
        Self {
            activity_id,
            tx,
            state: Mutex::new(ProgressThrottleState::default()),
        }
    }

    fn emit_at(&self, progress: ToolProgress, now: Instant) {
        let Some(phase) = sanitize_progress_text(&progress.phase, MAX_PROGRESS_PHASE_CHARS) else {
            return;
        };
        let raw_message = progress.payload.as_ref().and_then(|payload| {
            payload
                .as_str()
                .or_else(|| payload.get("message").and_then(Value::as_str))
                .or_else(|| payload.get("summary").and_then(Value::as_str))
        });
        let message =
            raw_message.and_then(|msg| sanitize_progress_text(msg, MAX_PROGRESS_MESSAGE_CHARS));

        let mut state = self.state.lock();
        let same_phase = state.last_phase.as_deref() == Some(phase.as_str());
        if same_phase && state.last_message == message {
            return;
        }
        if same_phase
            && state
                .last_emitted_at
                .is_some_and(|at| now.saturating_duration_since(at) < PROGRESS_THROTTLE_WINDOW)
        {
            return;
        }
        state.last_phase = Some(phase.clone());
        state.last_message = message.clone();
        state.last_emitted_at = Some(now);
        drop(state);

        let _ = self.tx.try_send(PlatformToolProgressEvent {
            activity_id: self.activity_id.clone(),
            phase,
            message,
        });
    }
}

impl ToolProgressSink for LiveToolProgressSink {
    fn emit(&self, progress: ToolProgress) {
        self.emit_at(progress, Instant::now());
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use async_trait::async_trait;
    use stravia_runtime_contract::hook::{
        PlatformToolError, PlatformToolOutput, ToolExecutionContext, ToolId,
    };

    struct DummyTool;

    #[async_trait]
    impl PlatformTool for DummyTool {
        fn id(&self) -> ToolId {
            ToolId::new("dummy")
        }
        fn external_name(&self) -> &str {
            "Dummy"
        }
        fn activity_label(&self) -> &str {
            "Running dummy tool"
        }
        fn activity_title_fallback(&self, arguments: &Value) -> Option<String> {
            arguments
                .get("topic")
                .and_then(Value::as_str)
                .map(|topic| format!("Checking {topic}"))
        }
        fn parameters(&self) -> Value {
            json!({
                "type": "object",
                "properties": { "topic": { "type": "string" } },
                "required": ["topic"],
                "additionalProperties": false
            })
        }
        async fn execute(
            &self,
            _arguments: Value,
            _context: ToolExecutionContext,
        ) -> Result<PlatformToolOutput, PlatformToolError> {
            Ok(PlatformToolOutput::ok(json!({})))
        }
    }

    #[test]
    fn schema_injection_handles_strict_and_non_strict_modes() {
        let base = json!({
            "type": "object",
            "properties": { "path": { "type": "string" } },
            "required": ["path"],
            "additionalProperties": false
        });

        let strict = inject_activity_title_parameter(base.clone(), true);
        assert_eq!(
            strict["properties"]["activity_title"]["type"],
            json!(["string", "null"])
        );
        let required = strict["required"].as_array().unwrap();
        assert!(required.iter().any(|v| v == "activity_title"));
        assert!(required.iter().any(|v| v == "path"));

        let non_strict = inject_activity_title_parameter(base, false);
        assert_eq!(
            non_strict["properties"]["activity_title"]["type"],
            json!("string")
        );
        let required = non_strict["required"].as_array().unwrap();
        assert!(!required.iter().any(|v| v == "activity_title"));
    }

    #[test]
    fn sanitize_rejects_unsafe_characters_uris_and_truncates_unicode() {
        assert_eq!(
            sanitize_activity_title("  搜索   Tokio   文档  "),
            Some("搜索 Tokio 文档".to_owned())
        );
        assert_eq!(sanitize_activity_title("bad <tag>"), None);
        assert_eq!(sanitize_activity_title("bad `code`"), None);
        assert_eq!(sanitize_activity_title("line1\nline2"), None);
        assert_eq!(sanitize_activity_title("Read stravia://skills/demo"), None);
        assert_eq!(sanitize_activity_title("Read stravia://turns/abc"), None);
        assert_eq!(
            sanitize_activity_title("Read STRAVIA://artifacts/xyz"),
            None
        );
        assert_eq!(sanitize_activity_title("<!--sh:abc-->"), None);
        assert_eq!(sanitize_activity_title("<!-- Stravia Ref · abc -->"), None);
        assert_eq!(sanitize_activity_title("<!-- /Stravia -->"), None);
        assert_eq!(sanitize_activity_title("[Stravia · Thinking · abc]"), None);
        assert_eq!(sanitize_activity_title("[/Stravia]"), None);
        assert_eq!(sanitize_activity_title("   "), None);

        let long = "中".repeat(90);
        let truncated = sanitize_activity_title(&long).unwrap();
        assert_eq!(truncated.chars().count(), MAX_ACTIVITY_TITLE_CHARS);
        assert!(truncated.ends_with('…'));
    }

    #[test]
    fn three_tier_fallback_resolves_model_then_params_then_static_label() {
        let tool = DummyTool;
        let t1 = describe_platform_tool_activity(
            r#"{"topic":"rust","activity_title":"搜索 Rust 异步文档"}"#,
            Some(&tool),
            "fallback",
        );
        assert_eq!(t1.title, "搜索 Rust 异步文档");

        // Unsafe model title falls back to Tier 2.
        let t2 = describe_platform_tool_activity(
            r#"{"topic":"rust","activity_title":"Reading stravia://turns/abc"}"#,
            Some(&tool),
            "fallback",
        );
        assert_eq!(t2.title, "Checking rust");

        // Missing/unsafe Tier 2 falls back to Tier 3 static label.
        let t3 = describe_platform_tool_activity(
            r#"{"topic":"stravia://artifacts/abc","activity_title":null}"#,
            Some(&tool),
            "fallback",
        );
        assert_eq!(t3.title, "Running dummy tool");

        // Malformed JSON falls back to Tier 3.
        let bad = describe_platform_tool_activity("{not json", Some(&tool), "fallback");
        assert_eq!(bad.title, "Running dummy tool");

        // Credential-like strings in model title fall back to Tier 2.
        let secret_bearer = describe_platform_tool_activity(
            r#"{"topic":"docs","activity_title":"Fetch with Bearer secret123"}"#,
            Some(&tool),
            "fallback",
        );
        assert_eq!(secret_bearer.title, "Checking docs");
        let secret_sk = describe_platform_tool_activity(
            r#"{"topic":"docs","activity_title":"Using sk-proj-abcdef123456"}"#,
            Some(&tool),
            "fallback",
        );
        assert_eq!(secret_sk.title, "Checking docs");
    }

    #[test]
    fn live_progress_sink_dedups_throttles_same_phase_and_passes_phase_changes() {
        let (tx, mut rx) = tokio::sync::mpsc::channel(16);
        let sink = LiveToolProgressSink::new("act-1".into(), tx);
        let t0 = Instant::now();
        let make = |phase: &str, msg: Option<&str>, ordinal: u32| ToolProgress {
            call_id: "call-1".into(),
            phase: phase.into(),
            ordinal,
            payload: msg.map(|m| Value::String(m.into())),
        };

        sink.emit_at(make("searching", Some("q1"), 1), t0);
        // Exact duplicate dropped.
        sink.emit_at(
            make("searching", Some("q1"), 2),
            t0 + Duration::from_secs(1),
        );
        // Different message in same phase within 250ms throttled.
        sink.emit_at(
            make("searching", Some("q2"), 3),
            t0 + Duration::from_millis(100),
        );
        // Phase change bypasses 250ms throttle immediately.
        sink.emit_at(
            make("fetching", Some("reading page"), 4),
            t0 + Duration::from_millis(120),
        );
        // Same phase after 250ms passes.
        sink.emit_at(
            make("fetching", Some("parsing body"), 5),
            t0 + Duration::from_millis(400),
        );
        // Unsafe internal URI stripped from message.
        sink.emit_at(
            make("done", Some("stravia://turns/secret"), 6),
            t0 + Duration::from_millis(450),
        );

        let mut events = Vec::new();
        while let Ok(ev) = rx.try_recv() {
            events.push(ev);
        }
        assert_eq!(events.len(), 4);
        assert_eq!(events[0].phase, "searching");
        assert_eq!(events[0].message.as_deref(), Some("q1"));
        assert_eq!(events[1].phase, "fetching");
        assert_eq!(events[1].message.as_deref(), Some("reading page"));
        assert_eq!(events[2].phase, "fetching");
        assert_eq!(events[2].message.as_deref(), Some("parsing body"));
        assert_eq!(events[3].phase, "done");
        assert_eq!(events[3].message, None);
    }

    #[test]
    fn sanitize_public_url_strips_userinfo_query_and_fragment() {
        assert_eq!(
            sanitize_public_url(
                "https://alice:secret@docs.rs/tokio/latest/tokio/?api_key=sk-123&token=abc#section"
            )
            .as_deref(),
            Some("https://docs.rs/tokio/latest/tokio/")
        );
        assert_eq!(
            display_url_host_path("https://user:pass@docs.rs/tokio/latest/?token=secret#top")
                .as_deref(),
            Some("docs.rs/tokio/latest")
        );
        assert_eq!(sanitize_public_url("stravia://turns/abc"), None);
        assert_eq!(sanitize_public_url("javascript:alert(1)"), None);
    }
}
