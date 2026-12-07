use std::collections::{HashMap, HashSet};

use stravia_runtime_contract::protocol::ir::AiItem;
use stravia_runtime_contract::protocol::ir::AiRequest;
use stravia_runtime_contract::protocol::ir::CacheControl;
use stravia_runtime_contract::protocol::ir::MessageContent;
use stravia_runtime_contract::protocol::ir::Role;

use super::*;

pub const HISTORY_MARKER_PREFIX: &str = "<!--sh:";
const HISTORY_MARKER_SUFFIX: &str = "-->";
pub const PROJECTION_DELIMITER_PREFIX: &str = "<!--sp:";
const PROJECTION_DELIMITER_SUFFIX: &str = "-->";

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ProjectionMode {
    Text,
    Preview,
}

impl ProjectionMode {
    fn as_str(self) -> &'static str {
        match self {
            Self::Text => "t",
            Self::Preview => "p",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ProjectionBoundary {
    Start,
    End,
}

impl ProjectionBoundary {
    fn as_str(self) -> &'static str {
        match self {
            Self::Start => "s",
            Self::End => "e",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct ProjectionDelimiter {
    reference: String,
    ordinal: usize,
    mode: ProjectionMode,
    boundary: ProjectionBoundary,
}

#[derive(Debug, Clone)]
enum PrivateToken {
    Visible(String),
    Marker(String),
    Delimiter(ProjectionDelimiter),
}

#[derive(Debug, Clone)]
enum ScalarKind {
    Text(Option<CacheControl>),
    Thinking,
    ReasoningSummary,
    ReasoningContent,
}

#[derive(Debug, Clone)]
enum CarrierAtom {
    Visible(ContentBlock),
    Marker(String),
    Projection {
        reference: String,
        mode: ProjectionMode,
        source: ContentBlock,
    },
}

enum ParsedItem {
    Unchanged(AiItem),
    Parsed {
        original: AiItem,
        atoms: Vec<CarrierAtom>,
        had_marker: bool,
    },
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct MarkerResolution {
    pub restored_platform_segments: usize,
    pub restored_thinking_segments: usize,
    /// Resolved item gap for each source item gap, including both endpoints.
    pub source_item_gaps: Vec<usize>,
}

pub fn render_history_marker(marker: &HistoryMarker) -> String {
    render_history_marker_reference(&marker.reference)
}

pub(crate) fn render_history_marker_reference(reference: &str) -> String {
    render_history_marker_token(reference)
}

/// Responses `reasoning.encrypted_content` is the one reasoning slot that stateless clients
/// (Codex, AI SDK) return verbatim, while they drop or rewrite readable `content`. A projected
/// Thinking Marker therefore rides there as a bare marker comment, whichever upstream
/// produced the protected block.
pub(crate) fn render_history_marker_token(reference: &str) -> String {
    format!("{HISTORY_MARKER_PREFIX}{reference}{HISTORY_MARKER_SUFFIX}")
}

/// Provider ciphertext is opaque base64-like data and never begins with the private prefix,
/// so the prefix alone separates Stravia-issued tokens from real protected payloads.
pub(crate) fn is_history_marker_token(encrypted_content: &str) -> bool {
    encrypted_content.starts_with(HISTORY_MARKER_PREFIX)
}

fn render_projection_delimiter(
    reference: &str,
    ordinal: usize,
    mode: ProjectionMode,
    boundary: ProjectionBoundary,
) -> String {
    format!(
        "{PROJECTION_DELIMITER_PREFIX}{reference}:{}:{ordinal}:{}{PROJECTION_DELIMITER_SUFFIX}",
        mode.as_str(),
        boundary.as_str()
    )
}

fn render_projection_span(
    reference: &str,
    ordinal: usize,
    mode: ProjectionMode,
    visible: &str,
) -> String {
    format!(
        "{}{visible}{}",
        render_projection_delimiter(reference, ordinal, mode, ProjectionBoundary::Start),
        render_projection_delimiter(reference, ordinal, mode, ProjectionBoundary::End)
    )
}

#[cfg(test)]
pub(crate) fn render_text_projection_span(
    reference: &str,
    ordinal: usize,
    visible: &str,
) -> String {
    render_projection_span(reference, ordinal, ProjectionMode::Text, visible)
}

pub(crate) fn render_preview_projection_span(
    reference: &str,
    ordinal: usize,
    visible: &str,
) -> String {
    render_projection_span(reference, ordinal, ProjectionMode::Preview, visible)
}

pub(crate) fn render_preview_projection_start(reference: &str, ordinal: usize) -> String {
    render_projection_delimiter(
        reference,
        ordinal,
        ProjectionMode::Preview,
        ProjectionBoundary::Start,
    )
}

pub(crate) fn render_preview_projection_end(reference: &str, ordinal: usize) -> String {
    render_projection_delimiter(
        reference,
        ordinal,
        ProjectionMode::Preview,
        ProjectionBoundary::End,
    )
}

/// 把恰好一个跨协议投影 span 拆成 `(prefix, body, suffix)`；正文与两段字面量拼回
/// 后必须逐字节等于原文。文本形态不符合（多个 span、非法定界符、无法配对）时返回
/// `None`，调用方整串存为一个文本单元。
pub(crate) fn split_projected_text(text: &str) -> Option<(String, String, String)> {
    let start = text.find(PROJECTION_DELIMITER_PREFIX)?;
    let payload = &text[start + PROJECTION_DELIMITER_PREFIX.len()..];
    let comment_end = payload.find(PROJECTION_DELIMITER_SUFFIX)?;
    let delimiter = parse_projection_delimiter(&payload[..comment_end])?;
    // 只有正文投影（`t`）拆正文；预览定界符保持整串。
    if delimiter.mode != ProjectionMode::Text || delimiter.boundary != ProjectionBoundary::Start {
        return None;
    }
    let start_literal_end = start
        .checked_add(PROJECTION_DELIMITER_PREFIX.len())?
        .checked_add(comment_end)?
        .checked_add(PROJECTION_DELIMITER_SUFFIX.len())?;
    let start_literal = &text[start..start_literal_end];
    if start_literal
        != render_projection_delimiter(
            &delimiter.reference,
            delimiter.ordinal,
            delimiter.mode,
            ProjectionBoundary::Start,
        )
    {
        return None;
    }
    let end_literal = render_projection_delimiter(
        &delimiter.reference,
        delimiter.ordinal,
        delimiter.mode,
        ProjectionBoundary::End,
    );
    let body_start = start_literal_end;
    let end = body_start + text[body_start..].find(&end_literal)?;
    let body = &text[body_start..end];
    let suffix = &text[end..];
    if body.contains(PROJECTION_DELIMITER_PREFIX)
        || text[end + end_literal.len()..].contains(PROJECTION_DELIMITER_PREFIX)
    {
        return None;
    }
    let prefix = &text[..body_start];
    let reconstructed = format!("{prefix}{body}{suffix}");
    if reconstructed != text {
        return None;
    }
    Some((prefix.to_owned(), body.to_owned(), suffix.to_owned()))
}

pub(crate) fn new_reference() -> String {
    stravia_runtime_contract::identifier::new_id()
}

pub(crate) fn valid_reference(reference: &str) -> bool {
    stravia_runtime_contract::identifier::valid_id(reference)
}

fn parse_projection_delimiter(payload: &str) -> Option<ProjectionDelimiter> {
    let mut parts = payload.split(':');
    let reference = parts.next()?;
    let mode = match parts.next()? {
        "t" => ProjectionMode::Text,
        "p" => ProjectionMode::Preview,
        _ => return None,
    };
    let ordinal = parts.next()?.parse().ok()?;
    let boundary = match parts.next()? {
        "s" => ProjectionBoundary::Start,
        "e" => ProjectionBoundary::End,
        _ => return None,
    };
    if parts.next().is_some() || !valid_reference(reference) {
        return None;
    }
    Some(ProjectionDelimiter {
        reference: reference.to_owned(),
        ordinal,
        mode,
        boundary,
    })
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum PrivateSyntaxKind {
    HistoryMarker,
    ProjectionDelimiter,
}

fn next_private_syntax(text: &str) -> Option<(usize, PrivateSyntaxKind)> {
    match (
        text.find(HISTORY_MARKER_PREFIX),
        text.find(PROJECTION_DELIMITER_PREFIX),
    ) {
        (Some(marker), Some(delimiter)) if marker <= delimiter => {
            Some((marker, PrivateSyntaxKind::HistoryMarker))
        }
        (Some(_), Some(delimiter)) => Some((delimiter, PrivateSyntaxKind::ProjectionDelimiter)),
        (Some(marker), None) => Some((marker, PrivateSyntaxKind::HistoryMarker)),
        (None, Some(delimiter)) => Some((delimiter, PrivateSyntaxKind::ProjectionDelimiter)),
        (None, None) => None,
    }
}

fn consume_malformed_private_syntax(text: &str) -> &str {
    text.find('\n').map_or("", |line_end| &text[line_end + 1..])
}

fn tokenize_private_syntax(text: &str) -> Vec<PrivateToken> {
    let mut tokens = Vec::new();
    let mut remaining = text;
    while let Some((start, syntax_kind)) = next_private_syntax(remaining) {
        if start > 0 {
            tokens.push(PrivateToken::Visible(remaining[..start].to_owned()));
        }
        if syntax_kind == PrivateSyntaxKind::HistoryMarker {
            let payload = &remaining[start + HISTORY_MARKER_PREFIX.len()..];
            let Some(comment_end) = payload.find(HISTORY_MARKER_SUFFIX) else {
                remaining = consume_malformed_private_syntax(payload);
                continue;
            };
            let reference = &payload[..comment_end];
            if valid_reference(reference) {
                tokens.push(PrivateToken::Marker(reference.to_owned()));
            }
            let mut consumed = comment_end + HISTORY_MARKER_SUFFIX.len();
            if payload[consumed..].starts_with('\n') {
                consumed += 1;
            }
            remaining = &payload[consumed..];
            continue;
        }

        let payload = &remaining[start + PROJECTION_DELIMITER_PREFIX.len()..];
        let Some(comment_end) = payload.find(PROJECTION_DELIMITER_SUFFIX) else {
            remaining = consume_malformed_private_syntax(payload);
            continue;
        };
        if let Some(delimiter) = parse_projection_delimiter(&payload[..comment_end]) {
            tokens.push(PrivateToken::Delimiter(delimiter));
        }
        remaining = &payload[comment_end + PROJECTION_DELIMITER_SUFFIX.len()..];
    }
    if !remaining.is_empty() {
        tokens.push(PrivateToken::Visible(remaining.to_owned()));
    }
    tokens
}

fn scalar_block(kind: &ScalarKind, text: String) -> ContentBlock {
    match kind {
        ScalarKind::Text(cache_control) => ContentBlock::Text {
            text: text.into(),
            cache_control: cache_control.clone(),
        },
        ScalarKind::Thinking => ContentBlock::Thinking {
            thinking: text,
            signature: None,
        },
        ScalarKind::ReasoningSummary => ContentBlock::Reasoning {
            summary: vec![text],
            content: Vec::new(),
            encrypted_content: None,
        },
        ScalarKind::ReasoningContent => ContentBlock::Reasoning {
            summary: Vec::new(),
            content: vec![text],
            encrypted_content: None,
        },
    }
}

fn parse_scalar(text: &str, kind: ScalarKind) -> Vec<CarrierAtom> {
    let strip_activity = matches!(
        kind,
        ScalarKind::Thinking | ScalarKind::ReasoningSummary | ScalarKind::ReasoningContent
    );
    let tokens = tokenize_private_syntax(text);
    let mut atoms = Vec::new();
    let mut index = 0;
    while index < tokens.len() {
        match &tokens[index] {
            PrivateToken::Visible(text) => {
                let effective = if strip_activity {
                    match stravia_runtime_contract::protocol::ir::strip_stravia_activity_lines(text)
                    {
                        Some(cleaned) => cleaned,
                        None => text.clone(),
                    }
                } else {
                    text.clone()
                };
                if !effective.is_empty() {
                    atoms.push(CarrierAtom::Visible(scalar_block(&kind, effective)));
                }
                index += 1;
            }
            PrivateToken::Marker(reference) => {
                atoms.push(CarrierAtom::Marker(reference.clone()));
                index += 1;
            }
            PrivateToken::Delimiter(start)
                if start.boundary == ProjectionBoundary::Start
                    && index + 2 < tokens.len()
                    && matches!(&tokens[index + 1], PrivateToken::Visible(_))
                    && matches!(
                        &tokens[index + 2],
                        PrivateToken::Delimiter(end)
                            if end.boundary == ProjectionBoundary::End
                                && end.reference == start.reference
                                && end.ordinal == start.ordinal
                                && end.mode == start.mode
                    ) =>
            {
                let PrivateToken::Visible(text) = &tokens[index + 1] else {
                    unreachable!("projection pair requires a visible body");
                };
                atoms.push(CarrierAtom::Projection {
                    reference: start.reference.clone(),
                    mode: start.mode,
                    source: scalar_block(&kind, text.clone()),
                });
                index += 3;
            }
            PrivateToken::Delimiter(_) => {
                index += 1;
            }
        }
    }
    atoms
}

fn strip_markers(text: &str) -> (String, Vec<String>) {
    let mut cleaned = String::with_capacity(text.len());
    let mut references = Vec::new();
    for token in tokenize_private_syntax(text) {
        match token {
            PrivateToken::Visible(text) => cleaned.push_str(&text),
            PrivateToken::Marker(reference) => references.push(reference),
            PrivateToken::Delimiter(_) => {}
        }
    }
    (cleaned.trim_matches('\n').to_owned(), references)
}

pub(crate) fn strip_markers_text(text: &str) -> String {
    strip_markers(text).0
}

fn private_references(text: &str, include_projections: bool) -> Vec<String> {
    let mut references = Vec::new();
    for token in tokenize_private_syntax(text) {
        match token {
            PrivateToken::Marker(reference) => references.push(reference),
            PrivateToken::Delimiter(delimiter) if include_projections => {
                references.push(delimiter.reference);
            }
            PrivateToken::Visible(_) | PrivateToken::Delimiter(_) => {}
        }
    }
    references
}

/// 收集文本中的 Marker reference，并包含跨协议投影定界符携带的 reference。
/// 用于提交时登记依赖；读取侧的 [`history_marker_references`] 只返回可还原的 Marker。
pub(crate) fn history_marker_references_in_text(text: &str) -> Vec<String> {
    private_references(text, true)
}

/// 请求增量与响应 item 中需要随节点登记的 Marker reference（含投影语法）。
pub(crate) fn history_marker_commit_references(items: &[AiItem]) -> Vec<String> {
    let mut references = Vec::new();
    for item in items {
        if item.role != Role::Assistant {
            continue;
        }
        let mut collect = |text: &str| references.extend(private_references(text, true));
        match &item.content {
            MessageContent::Text(text) => collect(text),
            MessageContent::Blocks(blocks) => {
                for block in blocks {
                    match block {
                        ContentBlock::Text { text, .. } => collect(text),
                        ContentBlock::Thinking {
                            thinking: text,
                            signature: None,
                        } => collect(text),
                        ContentBlock::Reasoning {
                            summary,
                            content,
                            encrypted_content: None,
                        } => {
                            for text in summary.iter().chain(content) {
                                collect(text);
                            }
                        }
                        // 无状态客户端只原样回传 `encrypted_content`，Marker 令牌是该 item 唯一的依赖。
                        ContentBlock::Reasoning {
                            summary,
                            content,
                            encrypted_content: Some(token),
                        } if is_history_marker_token(token) => {
                            for text in summary.iter().chain(content) {
                                collect(text);
                            }
                            collect(token);
                        }
                        _ => {}
                    }
                }
            }
        }
    }
    references
}

pub fn history_marker_references(items: &[AiItem]) -> Vec<String> {
    history_marker_references_iter(items.iter())
}

pub(crate) fn history_marker_references_iter<'a>(
    items: impl IntoIterator<Item = &'a AiItem>,
) -> Vec<String> {
    let mut references = Vec::new();
    for item in items {
        if item.role != Role::Assistant {
            continue;
        }
        match &item.content {
            MessageContent::Text(text) => references.extend(strip_markers(text).1),
            MessageContent::Blocks(blocks) => {
                for block in blocks {
                    match block {
                        ContentBlock::Text { text, .. } => references.extend(strip_markers(text).1),
                        ContentBlock::Thinking {
                            thinking: text,
                            signature: None,
                        } => references.extend(strip_markers(text).1),
                        ContentBlock::Thinking {
                            signature: Some(sig),
                            ..
                        } => {
                            if let Some(reference) =
                                stravia_runtime_contract::protocol::ir::decode_signature_marker(sig)
                                && valid_reference(reference)
                            {
                                references.push(reference.to_owned());
                            }
                        }
                        ContentBlock::ServerToolUse { id, .. } => {
                            if let Some(reference) = synthetic_server_tool_marker_reference(id) {
                                references.push(reference.to_owned());
                            }
                        }
                        ContentBlock::Reasoning {
                            summary,
                            content,
                            encrypted_content: None,
                        } => {
                            for text in summary.iter().chain(content) {
                                references.extend(strip_markers(text).1);
                            }
                        }
                        ContentBlock::Reasoning {
                            summary,
                            content,
                            encrypted_content: Some(token),
                        } if is_history_marker_token(token) => {
                            for text in summary.iter().chain(content) {
                                references.extend(strip_markers(text).1);
                            }
                            references.extend(strip_markers(token).1);
                        }
                        ContentBlock::PlatformToolActivity(activity) => {
                            if let Some(reference) = activity.marker_reference() {
                                references.push(reference.to_owned());
                            }
                        }
                        _ => {}
                    }
                }
            }
        }
    }
    references
}

fn mark_restored(
    mut item: AiItem,
    provenance: stravia_runtime_contract::protocol::ir::AiItemProvenance,
    reference: &str,
) -> AiItem {
    item.set_graph_metadata(
        None,
        None,
        provenance,
        stravia_runtime_contract::protocol::ir::AiItemAudience::Internal,
    );
    let meta = item.meta.as_mut().expect("graph metadata set above");
    meta.insert_extension(
        "__stravia_history_marker_restored",
        serde_json::Value::Bool(true),
    )
    .expect("marker key is not reserved");
    meta.insert_extension(
        "__stravia_history_marker_reference",
        serde_json::Value::String(reference.to_owned()),
    )
    .expect("marker key is not reserved");
    item
}

fn segment_items(
    segment: HiddenHistorySegment,
    reference: &str,
) -> (Vec<AiItem>, MarkerResolution) {
    match segment {
        HiddenHistorySegment::Platform { call, result } => {
            let result_item = match result {
                ContentBlock::ToolResult {
                    tool_use_id,
                    content,
                    content_kind,
                    is_error,
                    cache_control,
                } => AiItem {
                    role: Role::Tool,
                    content: MessageContent::Blocks(vec![ContentBlock::ToolResult {
                        tool_use_id: tool_use_id.clone(),
                        content,
                        content_kind,
                        is_error,
                        cache_control,
                    }]),
                    tool_calls: None,
                    tool_call_id: Some(tool_use_id),
                    meta: None,
                },
                _ => unreachable!("History Marker Store validates Platform terminal results"),
            };
            let call_item = mark_restored(
                AiItem::function_call(call),
                stravia_runtime_contract::protocol::ir::AiItemProvenance::Platform,
                reference,
            );
            let result_item = mark_restored(
                result_item,
                stravia_runtime_contract::protocol::ir::AiItemProvenance::Platform,
                reference,
            );
            (
                vec![call_item, result_item],
                MarkerResolution {
                    restored_platform_segments: 1,
                    restored_thinking_segments: 0,
                    ..Default::default()
                },
            )
        }
        HiddenHistorySegment::Thinking { block, source } => {
            let item = AiItem {
                role: Role::Assistant,
                content: MessageContent::Blocks(vec![block]),
                tool_calls: None,
                tool_call_id: None,
                meta: None,
            };
            let mut item = mark_restored(
                item,
                stravia_runtime_contract::protocol::ir::AiItemProvenance::Provider,
                reference,
            );
            if let Some(source) = source {
                source.stamp_item(&mut item);
            }
            (
                vec![item],
                MarkerResolution {
                    restored_platform_segments: 0,
                    restored_thinking_segments: 1,
                    ..Default::default()
                },
            )
        }
    }
}

fn synthetic_server_tool_marker_reference(id: &str) -> Option<&str> {
    let suffix = id.strip_prefix(
        stravia_runtime_contract::protocol::ir::STRAVIA_ANTHROPIC_WEB_SEARCH_TOOL_USE_ID_PREFIX,
    )?;
    valid_reference(suffix).then_some(suffix)
}

fn contains_private_syntax(text: &str) -> bool {
    text.contains(HISTORY_MARKER_PREFIX) || text.contains(PROJECTION_DELIMITER_PREFIX)
}

fn block_needs_parsing(block: &ContentBlock) -> bool {
    use stravia_runtime_contract::protocol::ir::{
        STRAVIA_ACTIVITY_LINE_PREFIX, STRAVIA_ANTHROPIC_WEB_SEARCH_TOOL_USE_ID_PREFIX,
        is_stravia_signature_marker,
    };
    match block {
        ContentBlock::Text { text, .. } => contains_private_syntax(text),
        ContentBlock::Thinking {
            thinking,
            signature: None,
        } => contains_private_syntax(thinking) || thinking.contains(STRAVIA_ACTIVITY_LINE_PREFIX),
        ContentBlock::Thinking {
            signature: Some(sig),
            ..
        } => is_stravia_signature_marker(sig),
        ContentBlock::Reasoning {
            summary,
            content,
            encrypted_content: None,
        } => summary.iter().chain(content).any(|text| {
            contains_private_syntax(text) || text.contains(STRAVIA_ACTIVITY_LINE_PREFIX)
        }),
        ContentBlock::Reasoning {
            encrypted_content: Some(token),
            ..
        } => is_history_marker_token(token),
        ContentBlock::ServerToolUse { id, .. } => id
            .as_str()
            .starts_with(STRAVIA_ANTHROPIC_WEB_SEARCH_TOOL_USE_ID_PREFIX),
        ContentBlock::ServerToolResult { tool_use_id, .. } => tool_use_id
            .as_str()
            .starts_with(STRAVIA_ANTHROPIC_WEB_SEARCH_TOOL_USE_ID_PREFIX),
        ContentBlock::PlatformToolActivity(_) => true,
        _ => false,
    }
}

fn item_needs_parsing(item: &AiItem) -> bool {
    item.role == Role::Assistant
        && match &item.content {
            MessageContent::Text(text) => contains_private_syntax(text),
            MessageContent::Blocks(blocks) => blocks.iter().any(block_needs_parsing),
        }
}

/// Detect private carriers without detaching a shared request or copying content.
pub(crate) fn request_needs_marker_resolution(request: &AiRequest) -> bool {
    request.items.iter().any(item_needs_parsing)
}

fn parse_item(item: AiItem) -> ParsedItem {
    if !item_needs_parsing(&item) {
        return ParsedItem::Unchanged(item);
    }
    let mut atoms = Vec::new();
    let mut changed = false;
    match &item.content {
        MessageContent::Text(text) => {
            if contains_private_syntax(text) {
                changed = true;
                atoms.extend(parse_scalar(text, ScalarKind::Text(None)));
            }
        }
        MessageContent::Blocks(blocks) => {
            for block in blocks {
                if !block_needs_parsing(block) {
                    atoms.push(CarrierAtom::Visible(block.clone()));
                    continue;
                }
                match block {
                    ContentBlock::Text {
                        text,
                        cache_control,
                    } => {
                        changed = true;
                        atoms.extend(parse_scalar(text, ScalarKind::Text(cache_control.clone())));
                    }
                    ContentBlock::Thinking {
                        thinking,
                        signature: None,
                    } => {
                        changed = true;
                        let cleaned =
                            stravia_runtime_contract::protocol::ir::strip_stravia_activity_lines(
                                thinking,
                            );
                        let effective = cleaned.as_deref().unwrap_or(thinking);
                        if !effective.is_empty() {
                            atoms.extend(parse_scalar(effective, ScalarKind::Thinking));
                        }
                    }
                    ContentBlock::Thinking {
                        signature: Some(sig),
                        ..
                    } => {
                        changed = true;
                        if let Some(reference) =
                            stravia_runtime_contract::protocol::ir::decode_signature_marker(sig)
                            && valid_reference(reference)
                        {
                            atoms.push(CarrierAtom::Marker(reference.to_owned()));
                        }
                    }
                    ContentBlock::ServerToolUse { id, .. } => {
                        changed = true;
                        if let Some(reference) = synthetic_server_tool_marker_reference(id) {
                            atoms.push(CarrierAtom::Marker(reference.to_owned()));
                        }
                    }
                    ContentBlock::ServerToolResult { .. } => {
                        changed = true;
                        // Synthetic pair for ServerToolUse; always stripped so it never reaches upstream.
                    }
                    ContentBlock::PlatformToolActivity(activity) => {
                        changed = true;
                        if let Some(reference) = activity.marker_reference()
                            && valid_reference(reference)
                        {
                            atoms.push(CarrierAtom::Marker(reference.to_owned()));
                        }
                    }
                    ContentBlock::Reasoning {
                        summary,
                        content,
                        encrypted_content,
                    } => {
                        changed = true;
                        let synthetic_activity_reasoning = encrypted_content
                            .as_deref()
                            .is_some_and(is_history_marker_token)
                            && summary.iter().chain(content).all(|text| {
                                stravia_runtime_contract::protocol::ir::is_pure_stravia_activity_text(
                                    text,
                                )
                            });
                        if !synthetic_activity_reasoning {
                            for text in summary {
                                let cleaned =
                                    stravia_runtime_contract::protocol::ir::strip_stravia_activity_lines(
                                        text,
                                    );
                                let effective = cleaned.as_deref().unwrap_or(text);
                                if !effective.is_empty() {
                                    atoms.extend(parse_scalar(
                                        effective,
                                        ScalarKind::ReasoningSummary,
                                    ));
                                }
                            }
                            for text in content {
                                let cleaned =
                                    stravia_runtime_contract::protocol::ir::strip_stravia_activity_lines(
                                        text,
                                    );
                                let effective = cleaned.as_deref().unwrap_or(text);
                                if !effective.is_empty() {
                                    atoms.extend(parse_scalar(
                                        effective,
                                        ScalarKind::ReasoningContent,
                                    ));
                                }
                            }
                        }
                        // The token is the item's authoritative reference and follows its preview,
                        // matching the order the projection emitted. A token that names no valid
                        // reference contributes nothing, so malformed state is cleared, never forwarded.
                        if let Some(token) = encrypted_content {
                            atoms.extend(
                                strip_markers(token).1.into_iter().map(CarrierAtom::Marker),
                            );
                        }
                    }
                    _ => unreachable!("Only private/synthetic carriers need parsing"),
                }
            }
        }
    }
    if !changed {
        return ParsedItem::Unchanged(item);
    }
    let had_marker = atoms
        .iter()
        .any(|atom| matches!(atom, CarrierAtom::Marker(_)));
    ParsedItem::Parsed {
        original: item,
        atoms,
        had_marker,
    }
}

fn projection_source_text(source: &ContentBlock) -> &str {
    match source {
        ContentBlock::Text { text, .. } => text,
        ContentBlock::Thinking { thinking, .. } => thinking,
        ContentBlock::Reasoning {
            summary, content, ..
        } => summary
            .first()
            .or_else(|| content.first())
            .map(String::as_str)
            .unwrap_or_default(),
        _ => unreachable!("Projection Delimiters only wrap textual carriers"),
    }
}

fn strip_redundant_reasoning_meta(
    meta: &mut Option<Box<stravia_runtime_contract::protocol::ir::AiItemMetadata>>,
) {
    let Some(entry) = meta.as_mut() else {
        return;
    };
    for field in ["reasoning_content", "reasoning"] {
        if entry.get(field).is_some_and(serde_json::Value::is_string) {
            let _ = entry.remove_extension(field);
        }
    }
    if **entry == stravia_runtime_contract::protocol::ir::AiItemMetadata::default() {
        *meta = None;
    }
}

fn legacy_cleaned_item(original: &AiItem, atoms: &[CarrierAtom]) -> Option<AiItem> {
    let visible = atoms
        .iter()
        .filter_map(|atom| match atom {
            CarrierAtom::Visible(block) | CarrierAtom::Projection { source: block, .. } => {
                Some(block.clone())
            }
            CarrierAtom::Marker(_) => None,
        })
        .collect::<Vec<_>>();
    let has_tools = original
        .tool_calls
        .as_ref()
        .is_some_and(|calls| !calls.is_empty())
        || original.tool_call_id.is_some();
    if visible.is_empty() && !has_tools {
        return None;
    }
    let content = if matches!(original.content, MessageContent::Text(_))
        && visible
            .iter()
            .all(|block| matches!(block, ContentBlock::Text { .. }))
    {
        MessageContent::Text(std::sync::Arc::new(
            visible
                .iter()
                .filter_map(ContentBlock::as_text)
                .collect::<String>(),
        ))
    } else {
        MessageContent::Blocks(visible)
    };
    let mut meta = original.meta.clone();
    if matches!(original.content, MessageContent::Blocks(_)) {
        strip_redundant_reasoning_meta(&mut meta);
    }
    Some(AiItem {
        role: original.role,
        content,
        tool_calls: original.tool_calls.clone(),
        tool_call_id: original.tool_call_id.clone(),
        meta,
    })
}

fn client_fragment(
    original: &AiItem,
    block: ContentBlock,
    meta: &mut Option<Box<stravia_runtime_contract::protocol::ir::AiItemMetadata>>,
) -> AiItem {
    AiItem {
        role: original.role,
        content: MessageContent::Blocks(vec![block]),
        tool_calls: None,
        tool_call_id: None,
        meta: meta.take(),
    }
}

async fn cached_marker(
    store: &dyn HistoryMarkerStore,
    principal: &Principal,
    cache: &mut HashMap<String, Option<ResolvedHistoryMarker>>,
    reference: &str,
) -> Result<Option<ResolvedHistoryMarker>, HistoryMarkerError> {
    if let Some(marker) = cache.get(reference) {
        return Ok(marker.clone());
    }
    let marker = store.resolve(principal, reference).await?;
    cache.insert(reference.to_owned(), marker.clone());
    Ok(marker)
}

struct ResolutionContext<'a> {
    seen: &'a mut HashSet<String>,
    cache: &'a mut HashMap<String, Option<ResolvedHistoryMarker>>,
    resolved_items: &'a mut Vec<AiItem>,
    summary: &'a mut MarkerResolution,
}

async fn materialize_parsed_item(
    store: &dyn HistoryMarkerStore,
    principal: &Principal,
    mut original: AiItem,
    atoms: Vec<CarrierAtom>,
    request_marker_references: &HashSet<String>,
    context: &mut ResolutionContext<'_>,
) -> Result<(), HistoryMarkerError> {
    let output_start = context.resolved_items.len();
    let mut meta = original.meta.clone();
    if matches!(original.content, MessageContent::Blocks(_)) {
        strip_redundant_reasoning_meta(&mut meta);
    }
    let mut remaining_calls = original.tool_calls.take().unwrap_or_default();
    for atom in atoms {
        match atom {
            CarrierAtom::Visible(block) => {
                // 同一 item 的 tool_use 与 canonical call 是镜像，拆分后仍须同项保存。
                let tool_calls = if let ContentBlock::ToolUse { id, .. } = &block {
                    remaining_calls
                        .iter()
                        .position(|call| &call.id == id)
                        .map(|index| vec![remaining_calls.remove(index)])
                } else {
                    None
                };
                let mut fragment = client_fragment(&original, block, &mut meta);
                fragment.tool_calls = tool_calls;
                context.resolved_items.push(fragment);
            }
            CarrierAtom::Projection {
                reference,
                mode,
                source,
            } => {
                let marker = cached_marker(store, principal, context.cache, &reference)
                    .await?
                    .filter(|marker| marker.published);
                match (mode, marker) {
                    (ProjectionMode::Text, Some(_))
                        if request_marker_references.contains(&reference) =>
                    {
                        context.resolved_items.push(client_fragment(
                            &original,
                            ContentBlock::Text {
                                text: std::sync::Arc::new(
                                    projection_source_text(&source).to_owned(),
                                ),
                                cache_control: None,
                            },
                            &mut meta,
                        ));
                    }
                    (ProjectionMode::Preview, Some(marker))
                        if marker.marker.kind == HistoryMarkerKind::Thinking
                            && request_marker_references.contains(&reference) => {}
                    _ => {
                        context
                            .resolved_items
                            .push(client_fragment(&original, source, &mut meta));
                    }
                }
            }
            CarrierAtom::Marker(reference) => {
                if !context.seen.insert(reference.clone()) {
                    continue;
                }
                let Some(mut marker) =
                    cached_marker(store, principal, context.cache, &reference).await?
                else {
                    continue;
                };
                if !marker.published {
                    continue;
                }
                if matches!(
                    marker.execution_state,
                    Some(PlatformExecutionState::Pending | PlatformExecutionState::Running)
                ) {
                    let Some(terminal) = store.wait_terminal(principal, &reference).await? else {
                        continue;
                    };
                    context
                        .cache
                        .insert(reference.clone(), Some(terminal.clone()));
                    marker = terminal;
                }
                let Some(segment) = marker.segment else {
                    continue;
                };
                let (mut restored, restored_summary) = segment_items(segment, &reference);
                context.summary.restored_platform_segments +=
                    restored_summary.restored_platform_segments;
                context.summary.restored_thinking_segments +=
                    restored_summary.restored_thinking_segments;
                context.resolved_items.append(&mut restored);
            }
        }
    }

    let has_tool_calls = !remaining_calls.is_empty();
    if has_tool_calls || original.tool_call_id.is_some() {
        context.resolved_items.push(AiItem {
            role: original.role,
            content: MessageContent::Text(std::sync::Arc::new(String::new())),
            tool_calls: has_tool_calls.then_some(remaining_calls),
            tool_call_id: original.tool_call_id,
            meta,
        });
    }
    // 展开可信历史载体后，只继承响应归属，不复制条目 ID 或受保护载荷的来源证明。
    let group_key = stravia_runtime_contract::protocol::ir::response::RESPONSE_HISTORY_GROUP_META;
    if let Some(group) = original
        .meta
        .as_ref()
        .and_then(|meta| meta.get(group_key))
        .and_then(serde_json::Value::as_str)
    {
        for item in &mut context.resolved_items[output_start..] {
            if item.role == Role::Assistant
                && item
                    .meta
                    .as_ref()
                    .and_then(|meta| meta.get(group_key))
                    .is_none()
            {
                stravia_runtime_contract::protocol::ir::response::mark_response_history(
                    std::slice::from_mut(item),
                    group,
                );
            }
        }
    }
    Ok(())
}

pub async fn resolve_request_markers(
    store: &dyn HistoryMarkerStore,
    principal: &Principal,
    request: &mut AiRequest,
) -> Result<MarkerResolution, HistoryMarkerError> {
    let parsed_items = std::mem::take(&mut request.items)
        .into_iter()
        .map(parse_item)
        .collect::<Vec<_>>();
    let request_marker_references = parsed_items
        .iter()
        .flat_map(|item| match item {
            ParsedItem::Unchanged(_) => Vec::new(),
            ParsedItem::Parsed { atoms, .. } => atoms
                .iter()
                .filter_map(|atom| match atom {
                    CarrierAtom::Marker(reference) => Some(reference.clone()),
                    _ => None,
                })
                .collect(),
        })
        .collect::<HashSet<_>>();
    let mut seen = HashSet::new();
    let mut cache = HashMap::new();
    let mut resolved_items = Vec::with_capacity(parsed_items.len());
    let mut legacy_duplicate_candidate: Option<AiItem> = None;
    let mut items_modified = false;
    let mut summary = MarkerResolution {
        source_item_gaps: Vec::with_capacity(parsed_items.len() + 1),
        ..Default::default()
    };
    summary.source_item_gaps.push(0);
    for parsed in parsed_items {
        let original = match &parsed {
            ParsedItem::Unchanged(item) | ParsedItem::Parsed { original: item, .. } => item,
        };
        if legacy_duplicate_candidate
            .as_ref()
            .is_some_and(|candidate| {
                stravia_runtime_contract::protocol::ir::canonical::history_items_equal(
                    std::slice::from_ref(candidate),
                    std::slice::from_ref(original),
                )
            })
        {
            legacy_duplicate_candidate = None;
            items_modified = true;
            summary.source_item_gaps.push(resolved_items.len());
            continue;
        }
        legacy_duplicate_candidate = None;
        match parsed {
            ParsedItem::Unchanged(item) => resolved_items.push(item),
            ParsedItem::Parsed {
                original,
                atoms,
                had_marker,
            } => {
                items_modified = true;
                if had_marker {
                    legacy_duplicate_candidate = legacy_cleaned_item(&original, &atoms);
                }
                materialize_parsed_item(
                    store,
                    principal,
                    original,
                    atoms,
                    &request_marker_references,
                    &mut ResolutionContext {
                        seen: &mut seen,
                        cache: &mut cache,
                        resolved_items: &mut resolved_items,
                        summary: &mut summary,
                    },
                )
                .await?;
            }
        }
        summary.source_item_gaps.push(resolved_items.len());
    }
    request.items = resolved_items;
    if items_modified {
        request
            .meta
            .vendor
            .ingress
            .remove("__anthropic_raw_messages");
    }
    Ok(summary)
}

/// 对照只属于本次恢复/执行视图，不改写任何已经持久化的历史。
/// 输入历史的恢复项回到原 Marker；本 run 已投影到最终响应的轮次则只在
/// output 中表达，不能同时作为 effective input 再落盘。
pub(crate) fn client_shaped_request(
    model: std::sync::Arc<AiRequest>,
    client: &AiRequest,
) -> std::sync::Arc<AiRequest> {
    project_client_shaped_request(model, client, None).0
}

pub(crate) fn client_shaped_request_with_boundary(
    model: std::sync::Arc<AiRequest>,
    client: &AiRequest,
    item_gap: usize,
) -> Option<(std::sync::Arc<AiRequest>, usize)> {
    if item_gap > model.items.len() {
        return None;
    }
    let (request, gap) = project_client_shaped_request(model, client, Some(item_gap));
    Some((request, gap?))
}

fn pure_marker_carrier(item: &AiItem, reference: &str, resolved: bool) -> Option<AiItem> {
    let has_tools = item
        .tool_calls
        .as_ref()
        .is_some_and(|calls| !calls.is_empty())
        || item.tool_call_id.is_some();
    if has_tools {
        return None;
    }
    let ParsedItem::Parsed { atoms, .. } = parse_item(item.clone()) else {
        return None;
    };
    let mut saw_marker = false;
    let mut saw_preview = false;
    for atom in atoms {
        match atom {
            CarrierAtom::Marker(found) if found == reference => {
                saw_marker = true;
            }
            CarrierAtom::Projection {
                reference: found,
                mode: ProjectionMode::Preview,
                ..
            } if found == reference => {
                saw_preview = true;
            }
            _ => return None,
        }
    }
    // 仅当标记已解析时，预览投影片段才会从执行视图中移除；未解析时片段仍在 model.items 中，不重复还原。
    if !saw_marker || (saw_preview && !resolved) {
        return None;
    }
    Some(item.clone())
}

fn project_client_shaped_request(
    mut model: std::sync::Arc<AiRequest>,
    client: &AiRequest,
    item_gap: Option<usize>,
) -> (std::sync::Arc<AiRequest>, Option<usize>) {
    let restored = |item: &AiItem| {
        item.meta
            .as_ref()
            .and_then(|meta| meta.get("__stravia_history_marker_restored"))
            .and_then(serde_json::Value::as_bool)
            == Some(true)
    };
    let projected = |item: &AiItem| {
        item.meta
            .as_ref()
            .and_then(|meta| meta.get("__stravia_current_run_projected"))
            .and_then(serde_json::Value::as_bool)
            == Some(true)
    };
    let mut gap = item_gap.map(|index| {
        model.items[..index]
            .iter()
            .filter(|item| !restored(item) && !projected(item))
            .count()
    });
    let mut references = Vec::new();
    for (source_index, item) in client.items.iter().enumerate() {
        for reference in history_marker_references(std::slice::from_ref(item)) {
            if !references
                .iter()
                .any(|(_, existing)| existing == &reference)
            {
                references.push((source_index, reference));
            }
        }
    }
    if references.is_empty()
        && !model
            .items
            .iter()
            .any(|item| restored(item) || projected(item))
    {
        return (model, gap);
    }
    let mut insertions = references
        .into_iter()
        .enumerate()
        .map(|(ordinal, (source_index, reference))| {
            let matches = |item: &AiItem| {
                restored(item)
                    && item
                        .meta
                        .as_ref()
                        .and_then(|meta| meta.get("__stravia_history_marker_reference"))
                        .and_then(serde_json::Value::as_str)
                        == Some(reference.as_str())
            };
            let anchor = model.items.iter().position(&matches);
            let index = anchor.map_or(source_index, |anchor| {
                model.items[..anchor]
                    .iter()
                    .filter(|item| !restored(item) && !projected(item))
                    .count()
            });
            let before_gap = item_gap.and_then(|boundary| {
                if let Some(anchor) = anchor {
                    if anchor < boundary && model.items[boundary..].iter().any(matches) {
                        // 一个引用恢复的多个 items 不能在持久化 marker 内重新划边界。
                        return None;
                    }
                    Some(anchor < boundary)
                } else {
                    // 缺少恢复锚点时，不能猜测同一 gap 上新插入 marker 的归属。
                    let boundary = gap?;
                    (index != boundary).then_some(index < boundary)
                }
            });
            if item_gap.is_some() && before_gap.is_none() {
                gap = None;
            }
            let carrier =
                pure_marker_carrier(&client.items[source_index], &reference, anchor.is_some())
                    .unwrap_or_else(|| {
                        AiItem::thinking(render_history_marker_reference(&reference), None)
                    });
            (index, ordinal, carrier, before_gap)
        })
        .collect::<Vec<_>>();
    if let Some(gap) = &mut gap {
        *gap += insertions
            .iter()
            .filter(|entry| entry.3 == Some(true))
            .count();
    }
    let request = std::sync::Arc::make_mut(&mut model);
    request
        .items
        .retain(|item| !restored(item) && !projected(item));
    insertions.sort_by_key(|(index, ordinal, _, _)| (*index, *ordinal));
    for (offset, (index, _, carrier, before_gap)) in insertions.into_iter().enumerate() {
        let index = index.saturating_add(offset).min(request.items.len());
        if gap.is_some_and(|gap| Some(index < gap) != before_gap) {
            gap = None;
        }
        request.items.insert(index, carrier);
    }
    (model, gap)
}

pub(crate) fn mark_current_run_projected(items: &mut [AiItem]) {
    for item in items {
        item.meta
            .get_or_insert_with(Default::default)
            .insert_extension(
                "__stravia_current_run_projected",
                serde_json::Value::Bool(true),
            )
            .expect("projection ownership key is not reserved");
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const REFERENCE: &str = "abcdefghijklmnopqrstuvwxyzab";

    #[test]
    fn client_shape_boundary_preserves_hook_history_and_rejects_split_markers() {
        let restore = |text: &str| {
            let mut item = AiItem::thinking(text, None);
            let meta = item.meta.get_or_insert_with(Default::default);
            meta.insert_extension(
                "__stravia_history_marker_restored",
                serde_json::Value::Bool(true),
            )
            .unwrap();
            meta.insert_extension(
                "__stravia_history_marker_reference",
                serde_json::Value::String(REFERENCE.into()),
            )
            .unwrap();
            item
        };
        let marker = AiItem::thinking(render_history_marker_reference(REFERENCE), None);
        let prefix = AiItem::output_text("hook summary");
        let suffix = AiItem::output_text("new input");
        let writer = AiRequest::new("model", vec![marker.clone(), suffix.clone()]);
        let model = std::sync::Arc::new(AiRequest::new(
            "model",
            vec![
                prefix.clone(),
                restore("part one"),
                restore("part two"),
                suffix.clone(),
            ],
        ));
        let expected = vec![prefix, marker, suffix];
        for (model_gap, writer_gap) in [(0, 0), (1, 1), (3, 2), (4, 3)] {
            let (view, gap) = client_shaped_request_with_boundary(
                std::sync::Arc::clone(&model),
                &writer,
                model_gap,
            )
            .unwrap();
            assert_eq!(gap, writer_gap);
            assert!(
                stravia_runtime_contract::protocol::ir::canonical::history_items_equal(
                    &view.items,
                    &expected,
                )
            );
        }
        assert!(client_shaped_request_with_boundary(model, &writer, 2).is_none());
    }

    #[test]
    fn generated_reference_uses_shared_identifier_contract() {
        let reference = new_reference();
        assert_eq!(
            reference.len(),
            stravia_runtime_contract::identifier::ID_LEN
        );
        assert!(valid_reference(&reference));
    }

    #[test]
    fn references_require_exactly_twenty_eight_lowercase_letters() {
        assert!(valid_reference(REFERENCE));
        for invalid in [
            "abcdefghijklmnopqrstuvwxyza",
            "abcdefghijklmnopqrstuvwxyzabc",
            "abcdefghijklmnopqrstuvwxyza1",
            "Abcdefghijklmnopqrstuvwxyzab",
        ] {
            assert!(!valid_reference(invalid));
        }

        let old = "<!-- stravia-history-marker:hm_0123456789abcdefabcd -->";
        assert_eq!(strip_markers(old), (old.into(), Vec::new()));
    }

    #[test]
    fn marker_reference_is_machine_readable_and_invisible() {
        let marker = HistoryMarker {
            reference: REFERENCE.into(),
            kind: HistoryMarkerKind::Platform,
            activity: "Searching the web".into(),
        };
        let rendered = render_history_marker(&marker);
        assert_eq!(rendered, "<!--sh:abcdefghijklmnopqrstuvwxyzab-->");
        assert_eq!(
            strip_markers(&rendered),
            (String::new(), vec![REFERENCE.into()])
        );
        // Legacy outputs carried a trailing newline; stripping stays backward-compatible.
        assert_eq!(
            strip_markers(&format!("{rendered}\n")),
            (String::new(), vec![REFERENCE.into()])
        );
    }

    #[test]
    fn projection_delimiters_use_compact_fields() {
        assert_eq!(
            render_text_projection_span(REFERENCE, 12, "visible"),
            "<!--sp:abcdefghijklmnopqrstuvwxyzab:t:12:s-->visible<!--sp:abcdefghijklmnopqrstuvwxyzab:t:12:e-->"
        );
        assert_eq!(
            render_preview_projection_span(REFERENCE, 3, "preview"),
            "<!--sp:abcdefghijklmnopqrstuvwxyzab:p:3:s-->preview<!--sp:abcdefghijklmnopqrstuvwxyzab:p:3:e-->"
        );
    }

    #[test]
    fn marker_preserves_extra_newlines_and_public_blockquotes() {
        let marker = "<!--sh:abcdefghijklmnopqrstuvwxyzab-->";
        assert_eq!(
            strip_markers(&format!("before{marker}\n\npublic text")).0,
            "before\npublic text"
        );
        assert_eq!(
            strip_markers(&format!("before\n{marker}\n> cited evidence")).0,
            "before\n> cited evidence"
        );
    }

    #[test]
    fn malformed_private_marker_is_removed() {
        let text = "before\n<!--sh:not-private\npreserved after";
        let (cleaned, references) = strip_markers(text);
        assert_eq!(cleaned, "before\npreserved after");
        assert!(references.is_empty());
    }

    #[test]
    fn inbound_replay_resolves_and_strips_all_platform_activity_carriers() {
        use stravia_runtime_contract::protocol::ir::{
            ContentBlock, STRAVIA_ANTHROPIC_WEB_SEARCH_TOOL_USE_ID_PREFIX, encode_signature_marker,
        };

        let atoms_of = |item: AiItem| match parse_item(item) {
            ParsedItem::Parsed { atoms, .. } => atoms,
            ParsedItem::Unchanged(item) => panic!("expected Parsed, got Unchanged({item:?})"),
        };

        // 1. Signed Anthropic/Gemini thinking with stravia_sh: prefix resolves marker & strips visible text.
        let signed_thinking = AiItem {
            role: Role::Assistant,
            content: MessageContent::Blocks(vec![ContentBlock::Thinking {
                thinking: "[Stravia · StraviaGenerate] 生成插画\n✓ 生成插画 (1.2s)".into(),
                signature: Some(encode_signature_marker(REFERENCE)),
            }]),
            tool_calls: None,
            tool_call_id: None,
            meta: None,
        };
        assert_eq!(
            history_marker_references(std::slice::from_ref(&signed_thinking)),
            vec![REFERENCE.to_owned()]
        );
        let signed_atoms = atoms_of(signed_thinking);
        assert!(matches!(
            signed_atoms.as_slice(),
            [CarrierAtom::Marker(r)] if r == REFERENCE
        ));

        // 2. Synthetic Anthropic server_tool_use + web_search_tool_result: ServerToolUse resolves marker, result stripped.
        let server_item = AiItem {
            role: Role::Assistant,
            content: MessageContent::Blocks(vec![
                ContentBlock::ServerToolUse {
                    id: format!("{STRAVIA_ANTHROPIC_WEB_SEARCH_TOOL_USE_ID_PREFIX}{REFERENCE}")
                        .into(),
                    name: "web_search".into(),
                    input: serde_json::json!({"query": "rust"}),
                    server_type: Some("server_tool_use".into()),
                    cache_control: None,
                },
                ContentBlock::ServerToolResult {
                    tool_use_id: format!(
                        "{STRAVIA_ANTHROPIC_WEB_SEARCH_TOOL_USE_ID_PREFIX}{REFERENCE}"
                    )
                    .into(),
                    server_type: Some("web_search_tool_result".into()),
                    content: serde_json::json!([]),
                    content_kind: None,
                    cache_control: None,
                },
            ]),
            tool_calls: None,
            tool_call_id: None,
            meta: None,
        };
        assert_eq!(
            history_marker_references(std::slice::from_ref(&server_item)),
            vec![REFERENCE.to_owned()]
        );
        let server_atoms = atoms_of(server_item);
        assert!(matches!(
            server_atoms.as_slice(),
            [CarrierAtom::Marker(r)] if r == REFERENCE
        ));

        // 3. Unsigned thinking containing mixed real thinking and Stravia activity lines preserves real thinking.
        let mixed_thinking = AiItem::thinking(
            "Real chain of thought\n[Stravia · WebSearch] 搜索文档\n[Stravia · WebSearch] ↻ searching\n[Stravia · WebSearch] ✓ 搜索文档 (420ms)\nMore reasoning",
            None,
        );
        let mixed_atoms = atoms_of(mixed_thinking);
        assert_eq!(mixed_atoms.len(), 1);
        match &mixed_atoms[0] {
            CarrierAtom::Visible(ContentBlock::Thinking { thinking, .. }) => {
                assert_eq!(thinking, "Real chain of thought\nMore reasoning");
            }
            other => panic!("expected visible cleaned thinking, got {other:?}"),
        }

        // 4. Open Responses Reasoning item with encrypted_content marker + pure Stravia summary drops synthetic summary.
        let responses_item = AiItem::reasoning(
            vec!["[Stravia · WebSearch] 搜索文档\n[Stravia · WebSearch] ✓ 搜索文档 (420ms)".into()],
            Vec::new(),
            Some(render_history_marker_reference(REFERENCE)),
        );
        assert_eq!(
            history_marker_references(std::slice::from_ref(&responses_item)),
            vec![REFERENCE.to_owned()]
        );
        let responses_atoms = atoms_of(responses_item);
        assert!(
            responses_atoms
                .iter()
                .any(|atom| matches!(atom, CarrierAtom::Marker(r) if r == REFERENCE))
        );
        assert!(
            !responses_atoms
                .iter()
                .any(|atom| matches!(atom, CarrierAtom::Visible(_))),
            "pure Stravia synthetic reasoning summary must be dropped on replay"
        );

        // 5. Activity line immediately following a projection delimiter on the same line
        //    must still be stripped without leaving synthetic visible residue.
        let glued_thinking = AiItem::thinking(
            format!(
                "{}[Stravia · StraviaRead] 检索历史\n[Stravia · StraviaRead] ✓ 检索历史 (4ms)\n<!--sh:{REFERENCE}-->\n",
                render_preview_projection_span(REFERENCE, 0, "Real private thought."),
            ),
            None,
        );
        let glued_atoms = atoms_of(glued_thinking);
        assert!(
            !glued_atoms.iter().any(|atom| matches!(
                atom,
                CarrierAtom::Visible(ContentBlock::Thinking { thinking, .. })
                    if thinking.contains("[Stravia ·")
            )),
            "glued synthetic activity line must be stripped after delimiter tokenization: {glued_atoms:?}"
        );
        assert!(
            glued_atoms
                .iter()
                .any(|atom| matches!(atom, CarrierAtom::Projection { reference, .. } if reference == REFERENCE))
        );
        assert!(
            glued_atoms
                .iter()
                .any(|atom| matches!(atom, CarrierAtom::Marker(r) if r == REFERENCE))
        );
    }
}
