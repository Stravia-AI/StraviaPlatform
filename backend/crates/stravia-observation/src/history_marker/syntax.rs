use std::collections::{HashMap, HashSet};

use stravia_runtime_contract::protocol::ir::vendor_ext::IngressCarrier;
use stravia_runtime_contract::protocol::ir::{
    AiItem, AiRequest, CacheControl, LEGACY_HISTORY_MARKER_PREFIX, LEGACY_HISTORY_MARKER_SUFFIX,
    MessageContent, Role, STRAVIA_HISTORY_REF_BADGE_PREFIX, STRAVIA_HISTORY_REF_BADGE_SUFFIX,
    STRAVIA_HISTORY_REF_MD_PREFIX, STRAVIA_HISTORY_REF_MD_SUFFIX, STRAVIA_TAG_BADGE_END,
    STRAVIA_TAG_MD_END, STRAVIA_TEXT_MD_PREFIX, STRAVIA_THINKING_BADGE_PREFIX,
    STRAVIA_THINKING_MD_PREFIX, extract_history_marker_reference, format_history_marker_badge,
    format_history_marker_md,
};

use super::*;

pub const HISTORY_MARKER_PREFIX: &str = STRAVIA_HISTORY_REF_MD_PREFIX;
pub const PROJECTION_DELIMITER_PREFIX: &str = "<!--sp:";
const LEGACY_PROJECTION_DELIMITER_SUFFIX: &str = "-->";
const MD_TAG_END_PREFIX: &str = "<!-- /Stravia";

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ProjectionMode {
    Text,
    Preview,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ProjectionBoundary {
    Start,
    End,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum DelimiterFamily {
    Badge,
    HtmlComment,
    Legacy,
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct ProjectionDelimiter {
    family: DelimiterFamily,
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

/// 仅在本次执行中保留未展开引用的零宽位置，不写入 IR、提供方请求或历史。
#[derive(Clone, Debug, Default)]
pub struct MarkerProjection {
    // None 仅用于没有解析记录的旧证明回放。有记录但无锚点的引用已被移除。
    missing: Option<std::sync::Arc<HashMap<String, std::ops::Range<usize>>>>,
}

impl MarkerProjection {
    /// 与普通解析共用一次查库，同时记录每个未展开引用所在的执行视图 gap。
    pub async fn resolve(
        store: &dyn HistoryMarkerStore,
        principal: &Principal,
        request: &mut AiRequest,
    ) -> Result<(MarkerResolution, Self), HistoryMarkerError> {
        let mut projection = Self {
            missing: Some(Default::default()),
        };
        let resolution = resolve_markers(store, principal, request, Some(&mut projection)).await?;
        Ok((resolution, projection))
    }

    /// 将零宽引用及其可读预览范围投影到编辑后的历史。返回 None 表示引用已移除。
    pub fn project_gaps(
        &mut self,
        mut project: impl FnMut(std::ops::Range<usize>) -> Option<std::ops::Range<usize>>,
    ) {
        if let Some(missing) = &mut self.missing {
            std::sync::Arc::make_mut(missing).retain(|_, span| {
                if let Some(updated) = project(span.clone()) {
                    *span = updated;
                    true
                } else {
                    false
                }
            });
        }
    }

    /// 压缩后的执行窗口从 `start` 开始，旧前缀以及被截断的预览不再有可回投的引用。
    pub fn trim_prefix(&mut self, start: usize) {
        self.project_gaps(|span| Some(span.start.checked_sub(start)?..span.end - start));
    }

    /// 给隐藏轮次复核已登记的 writer 前缀。第 i 项是持久化 gap i 在执行输入中的位置；
    /// 只在有 Marker 解析记录且所有位置都可证时提供逆映射。
    pub fn writer_history(
        &self,
        model: std::sync::Arc<AiRequest>,
        writer: &AiRequest,
        item_gap: usize,
        writer_gap: usize,
    ) -> Option<(std::sync::Arc<AiRequest>, usize, Vec<usize>)> {
        self.missing.as_ref()?;
        if item_gap > model.items.len() || writer_gap > writer.items.len() {
            return None;
        }
        let mut gaps = Vec::new();
        let (view, gap) = project_client_shaped_request(
            model,
            writer,
            Some(item_gap),
            self,
            Some(writer_gap),
            Some(&mut gaps),
        );
        (gaps.len() == view.items.len() + 1 && gaps.is_sorted()).then_some((view, gap?, gaps))
    }

    /// 将解析后的执行输入还原为持久化输入，保留可见的 Hook 修改。
    pub fn client_shaped_request(
        &self,
        model: std::sync::Arc<AiRequest>,
        writer: &AiRequest,
    ) -> std::sync::Arc<AiRequest> {
        project_client_shaped_request(model, writer, None, self, None, None).0
    }

    /// 将同一边界从执行视图投影到持久化视图。多个来源 gap 折叠时仅用原始
    /// writer 边界决定零宽引用的归属；边界越界或切开同一引用时返回 None。
    pub fn client_shaped_request_with_boundary(
        &self,
        model: std::sync::Arc<AiRequest>,
        writer: &AiRequest,
        item_gap: usize,
        writer_gap: usize,
    ) -> Option<(std::sync::Arc<AiRequest>, usize)> {
        if item_gap > model.items.len() || writer_gap > writer.items.len() {
            return None;
        }
        let (view, gap) = project_client_shaped_request(
            model,
            writer,
            Some(item_gap),
            self,
            Some(writer_gap),
            None,
        );
        Some((view, gap?))
    }
}

pub fn render_history_marker(marker: &HistoryMarker) -> String {
    render_history_marker_reference(&marker.reference)
}

pub fn render_history_marker_reference(reference: &str) -> String {
    render_history_marker_token(reference)
}

pub fn render_history_marker_badge(reference: &str) -> String {
    format_history_marker_badge(reference)
}

/// Responses `reasoning.encrypted_content` is the one reasoning slot that stateless clients
/// (Codex, AI SDK) return verbatim, while they drop or rewrite readable `content`. A projected
/// Thinking Marker therefore rides there as a bare marker comment, whichever upstream
/// produced the protected block.
pub fn render_history_marker_token(reference: &str) -> String {
    format_history_marker_md(reference)
}

/// Provider ciphertext is opaque base64-like data and never begins with our private prefix,
/// so the prefix alone separates Stravia-issued tokens (new or legacy) from real protected payloads.
pub use stravia_runtime_contract::thinking_provenance::is_history_marker_token;

pub fn render_badge_thinking_start(reference: &str, ordinal: usize) -> String {
    if ordinal == 0 {
        format!("{STRAVIA_THINKING_BADGE_PREFIX}{reference}]")
    } else {
        format!("{STRAVIA_THINKING_BADGE_PREFIX}{reference} #{ordinal}]")
    }
}

pub fn render_badge_thinking_end() -> &'static str {
    STRAVIA_TAG_BADGE_END
}

pub fn render_badge_thinking_span(reference: &str, ordinal: usize, visible: &str) -> String {
    format!(
        "{}{visible}{}",
        render_badge_thinking_start(reference, ordinal),
        render_badge_thinking_end()
    )
}

pub fn render_md_thinking_start(reference: &str, ordinal: usize) -> String {
    if ordinal == 0 {
        format!("{STRAVIA_THINKING_MD_PREFIX}{reference} -->")
    } else {
        format!("{STRAVIA_THINKING_MD_PREFIX}{reference} #{ordinal} -->")
    }
}

pub fn render_md_thinking_end() -> &'static str {
    STRAVIA_TAG_MD_END
}

#[cfg(test)]
pub use stravia_observation_test_support::render_preview_projection_span;

fn render_md_text_start(reference: &str, ordinal: usize) -> String {
    if ordinal == 0 {
        format!("{STRAVIA_TEXT_MD_PREFIX}{reference} -->")
    } else {
        format!("{STRAVIA_TEXT_MD_PREFIX}{reference} #{ordinal} -->")
    }
}

#[cfg(any(test, feature = "test-support"))]
pub fn render_text_projection_span(reference: &str, ordinal: usize, visible: &str) -> String {
    format!(
        "{}{visible}{STRAVIA_TAG_MD_END}",
        render_md_text_start(reference, ordinal)
    )
}

fn render_legacy_projection_delimiter(
    reference: &str,
    ordinal: usize,
    mode: ProjectionMode,
    boundary: ProjectionBoundary,
) -> String {
    let mode_str = match mode {
        ProjectionMode::Text => "t",
        ProjectionMode::Preview => "p",
    };
    let boundary_str = match boundary {
        ProjectionBoundary::Start => "s",
        ProjectionBoundary::End => "e",
    };
    format!(
        "{PROJECTION_DELIMITER_PREFIX}{reference}:{mode_str}:{ordinal}:{boundary_str}{LEGACY_PROJECTION_DELIMITER_SUFFIX}"
    )
}

fn parse_friendly_ref_and_ordinal(payload: &str) -> Option<(String, usize)> {
    if let Some((reference, ord_str)) = payload.split_once(" #") {
        let ordinal = ord_str.parse::<usize>().ok()?;
        if !valid_reference(reference) || (ord_str.len() > 1 && ord_str.starts_with('0')) {
            return None;
        }
        return Some((reference.to_owned(), ordinal));
    }
    valid_reference(payload).then(|| (payload.to_owned(), 0))
}

/// 把恰好一个跨协议投影 span 拆成 `(prefix, body, suffix)`；正文与两段字面量拼回
/// 后必须逐字节等于原文。文本形态不符合（多个 span、非法定界符、无法配对）时返回
/// `None`，调用方整串存为一个文本单元。同时支持新 `<!-- Stravia Text · ... -->` 与旧 `<!--sp:...:t:...-->`。
pub fn split_projected_text(text: &str) -> Option<(String, String, String)> {
    if let Some(start) = text.find(STRAVIA_TEXT_MD_PREFIX) {
        let payload = &text[start + STRAVIA_TEXT_MD_PREFIX.len()..];
        let comment_end = payload.find(STRAVIA_HISTORY_REF_MD_SUFFIX)?;
        let (reference, ordinal) = parse_friendly_ref_and_ordinal(&payload[..comment_end])?;
        let start_literal_end = start
            .checked_add(STRAVIA_TEXT_MD_PREFIX.len())?
            .checked_add(comment_end)?
            .checked_add(STRAVIA_HISTORY_REF_MD_SUFFIX.len())?;
        if text[start..start_literal_end] != render_md_text_start(&reference, ordinal) {
            return None;
        }
        let body_start = start_literal_end;
        let end = body_start + text[body_start..].find(STRAVIA_TAG_MD_END)?;
        let body = &text[body_start..end];
        let after_end = &text[end + STRAVIA_TAG_MD_END.len()..];
        if body.contains(STRAVIA_TEXT_MD_PREFIX)
            || body.contains(STRAVIA_TAG_MD_END)
            || body.contains(PROJECTION_DELIMITER_PREFIX)
            || after_end.contains(STRAVIA_TEXT_MD_PREFIX)
            || after_end.contains(PROJECTION_DELIMITER_PREFIX)
        {
            return None;
        }
        let prefix = &text[..body_start];
        let suffix = &text[end..];
        if format!("{prefix}{body}{suffix}") != text {
            return None;
        }
        return Some((prefix.to_owned(), body.to_owned(), suffix.to_owned()));
    }

    let start = text.find(PROJECTION_DELIMITER_PREFIX)?;
    let payload = &text[start + PROJECTION_DELIMITER_PREFIX.len()..];
    let comment_end = payload.find(LEGACY_PROJECTION_DELIMITER_SUFFIX)?;
    let delimiter = parse_legacy_projection_delimiter(&payload[..comment_end])?;
    // 只有正文投影（`t`）拆正文；预览定界符保持整串。
    if delimiter.mode != ProjectionMode::Text || delimiter.boundary != ProjectionBoundary::Start {
        return None;
    }
    let start_literal_end = start
        .checked_add(PROJECTION_DELIMITER_PREFIX.len())?
        .checked_add(comment_end)?
        .checked_add(LEGACY_PROJECTION_DELIMITER_SUFFIX.len())?;
    let start_literal = &text[start..start_literal_end];
    if start_literal
        != render_legacy_projection_delimiter(
            &delimiter.reference,
            delimiter.ordinal,
            delimiter.mode,
            ProjectionBoundary::Start,
        )
    {
        return None;
    }
    let end_literal = render_legacy_projection_delimiter(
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

pub fn new_reference() -> String {
    stravia_runtime_contract::identifier::new_llm_id()
}

pub fn valid_reference(reference: &str) -> bool {
    stravia_runtime_contract::identifier::is_accepted_llm_id(reference)
}

fn parse_legacy_projection_delimiter(payload: &str) -> Option<ProjectionDelimiter> {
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
        family: DelimiterFamily::Legacy,
        reference: reference.to_owned(),
        ordinal,
        mode,
        boundary,
    })
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum PrivateSyntaxKind {
    MdRef,
    MdThinking,
    MdText,
    MdEnd,
    BadgeRef,
    BadgeThinking,
    BadgeEnd,
    LegacyMarker,
    LegacyProjection,
}

const COMMENT_PREFIXES: [(&str, PrivateSyntaxKind); 6] = [
    (STRAVIA_HISTORY_REF_MD_PREFIX, PrivateSyntaxKind::MdRef),
    (STRAVIA_THINKING_MD_PREFIX, PrivateSyntaxKind::MdThinking),
    (STRAVIA_TEXT_MD_PREFIX, PrivateSyntaxKind::MdText),
    (MD_TAG_END_PREFIX, PrivateSyntaxKind::MdEnd),
    (
        LEGACY_HISTORY_MARKER_PREFIX,
        PrivateSyntaxKind::LegacyMarker,
    ),
    (
        PROJECTION_DELIMITER_PREFIX,
        PrivateSyntaxKind::LegacyProjection,
    ),
];
const BADGE_PREFIXES: [(&str, PrivateSyntaxKind); 3] = [
    (
        STRAVIA_HISTORY_REF_BADGE_PREFIX,
        PrivateSyntaxKind::BadgeRef,
    ),
    (
        STRAVIA_THINKING_BADGE_PREFIX,
        PrivateSyntaxKind::BadgeThinking,
    ),
    (STRAVIA_TAG_BADGE_END, PrivateSyntaxKind::BadgeEnd),
];

fn next_private_syntax(text: &str) -> Option<(usize, PrivateSyntaxKind)> {
    for pos in memchr::memchr2_iter(b'<', b'[', text.as_bytes()) {
        let prefixes: &[_] = if text.as_bytes()[pos] == b'<' {
            &COMMENT_PREFIXES
        } else {
            &BADGE_PREFIXES
        };
        for &(prefix, kind) in prefixes {
            if text[pos..].starts_with(prefix) {
                return Some((pos, kind));
            }
        }
    }
    None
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
        match syntax_kind {
            PrivateSyntaxKind::MdRef => {
                let payload = &remaining[start + STRAVIA_HISTORY_REF_MD_PREFIX.len()..];
                let Some(comment_end) = payload.find(STRAVIA_HISTORY_REF_MD_SUFFIX) else {
                    remaining = consume_malformed_private_syntax(payload);
                    continue;
                };
                let reference = &payload[..comment_end];
                if valid_reference(reference) {
                    tokens.push(PrivateToken::Marker(reference.to_owned()));
                }
                let mut consumed = comment_end + STRAVIA_HISTORY_REF_MD_SUFFIX.len();
                if payload[consumed..].starts_with('\n') {
                    consumed += 1;
                }
                remaining = &payload[consumed..];
            }
            PrivateSyntaxKind::BadgeRef => {
                let payload = &remaining[start + STRAVIA_HISTORY_REF_BADGE_PREFIX.len()..];
                let Some(end) = payload.find(STRAVIA_HISTORY_REF_BADGE_SUFFIX) else {
                    remaining = consume_malformed_private_syntax(payload);
                    continue;
                };
                let reference = &payload[..end];
                if valid_reference(reference) {
                    tokens.push(PrivateToken::Marker(reference.to_owned()));
                }
                let mut consumed = end + STRAVIA_HISTORY_REF_BADGE_SUFFIX.len();
                if payload[consumed..].starts_with('\n') {
                    consumed += 1;
                }
                remaining = &payload[consumed..];
            }
            PrivateSyntaxKind::MdThinking | PrivateSyntaxKind::MdText => {
                let prefix = if syntax_kind == PrivateSyntaxKind::MdThinking {
                    STRAVIA_THINKING_MD_PREFIX
                } else {
                    STRAVIA_TEXT_MD_PREFIX
                };
                let mode = if syntax_kind == PrivateSyntaxKind::MdThinking {
                    ProjectionMode::Preview
                } else {
                    ProjectionMode::Text
                };
                let payload = &remaining[start + prefix.len()..];
                let Some(comment_end) = payload.find(STRAVIA_HISTORY_REF_MD_SUFFIX) else {
                    remaining = consume_malformed_private_syntax(payload);
                    continue;
                };
                if let Some((reference, ordinal)) =
                    parse_friendly_ref_and_ordinal(&payload[..comment_end])
                {
                    tokens.push(PrivateToken::Delimiter(ProjectionDelimiter {
                        family: DelimiterFamily::HtmlComment,
                        reference,
                        ordinal,
                        mode,
                        boundary: ProjectionBoundary::Start,
                    }));
                }
                remaining = &payload[comment_end + STRAVIA_HISTORY_REF_MD_SUFFIX.len()..];
            }
            PrivateSyntaxKind::MdEnd => {
                let rest = &remaining[start..];
                if let Some(after) = rest.strip_prefix(STRAVIA_TAG_MD_END) {
                    tokens.push(PrivateToken::Delimiter(ProjectionDelimiter {
                        family: DelimiterFamily::HtmlComment,
                        reference: String::new(),
                        ordinal: 0,
                        mode: ProjectionMode::Preview,
                        boundary: ProjectionBoundary::End,
                    }));
                    remaining = after;
                } else {
                    remaining = consume_malformed_private_syntax(&rest[MD_TAG_END_PREFIX.len()..]);
                }
            }
            PrivateSyntaxKind::BadgeThinking => {
                let payload = &remaining[start + STRAVIA_THINKING_BADGE_PREFIX.len()..];
                let Some(end) = payload.find(']') else {
                    remaining = consume_malformed_private_syntax(payload);
                    continue;
                };
                if let Some((reference, ordinal)) = parse_friendly_ref_and_ordinal(&payload[..end])
                {
                    tokens.push(PrivateToken::Delimiter(ProjectionDelimiter {
                        family: DelimiterFamily::Badge,
                        reference,
                        ordinal,
                        mode: ProjectionMode::Preview,
                        boundary: ProjectionBoundary::Start,
                    }));
                }
                remaining = &payload[end + 1..];
            }
            PrivateSyntaxKind::BadgeEnd => {
                tokens.push(PrivateToken::Delimiter(ProjectionDelimiter {
                    family: DelimiterFamily::Badge,
                    reference: String::new(),
                    ordinal: 0,
                    mode: ProjectionMode::Preview,
                    boundary: ProjectionBoundary::End,
                }));
                remaining = &remaining[start + STRAVIA_TAG_BADGE_END.len()..];
            }
            PrivateSyntaxKind::LegacyMarker => {
                let payload = &remaining[start + LEGACY_HISTORY_MARKER_PREFIX.len()..];
                let Some(comment_end) = payload.find(LEGACY_HISTORY_MARKER_SUFFIX) else {
                    remaining = consume_malformed_private_syntax(payload);
                    continue;
                };
                let reference = &payload[..comment_end];
                if valid_reference(reference) {
                    tokens.push(PrivateToken::Marker(reference.to_owned()));
                }
                let mut consumed = comment_end + LEGACY_HISTORY_MARKER_SUFFIX.len();
                if payload[consumed..].starts_with('\n') {
                    consumed += 1;
                }
                remaining = &payload[consumed..];
            }
            PrivateSyntaxKind::LegacyProjection => {
                let payload = &remaining[start + PROJECTION_DELIMITER_PREFIX.len()..];
                let Some(comment_end) = payload.find(LEGACY_PROJECTION_DELIMITER_SUFFIX) else {
                    remaining = consume_malformed_private_syntax(payload);
                    continue;
                };
                if let Some(delimiter) = parse_legacy_projection_delimiter(&payload[..comment_end])
                {
                    tokens.push(PrivateToken::Delimiter(delimiter));
                }
                remaining = &payload[comment_end + LEGACY_PROJECTION_DELIMITER_SUFFIX.len()..];
            }
        }
    }
    if !remaining.is_empty() {
        tokens.push(PrivateToken::Visible(remaining.to_owned()));
    }
    tokens
}

fn delimiters_pair(start: &ProjectionDelimiter, end: &ProjectionDelimiter) -> bool {
    if start.boundary != ProjectionBoundary::Start
        || end.boundary != ProjectionBoundary::End
        || start.family != end.family
    {
        return false;
    }
    match start.family {
        DelimiterFamily::Legacy => {
            end.reference == start.reference
                && end.ordinal == start.ordinal
                && end.mode == start.mode
        }
        DelimiterFamily::Badge | DelimiterFamily::HtmlComment => true,
    }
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
                        PrivateToken::Delimiter(end) if delimiters_pair(start, end)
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
                if start.family != DelimiterFamily::Legacy && start.mode == ProjectionMode::Preview
                {
                    atoms.push(CarrierAtom::Marker(start.reference.clone()));
                }
                index += 3;
            }
            PrivateToken::Delimiter(start)
                if start.boundary == ProjectionBoundary::Start
                    && start.family != DelimiterFamily::Legacy
                    && start.mode == ProjectionMode::Preview
                    && index + 1 < tokens.len()
                    && matches!(
                        &tokens[index + 1],
                        PrivateToken::Delimiter(end) if delimiters_pair(start, end)
                    ) =>
            {
                atoms.push(CarrierAtom::Marker(start.reference.clone()));
                index += 2;
            }
            PrivateToken::Delimiter(_) => {
                index += 1;
            }
        }
    }
    atoms
}

fn strip_markers(text: &str) -> (String, Vec<String>) {
    let tokens = tokenize_private_syntax(text);
    let mut cleaned = String::with_capacity(text.len());
    let mut references = Vec::new();
    let mut index = 0;
    while index < tokens.len() {
        match &tokens[index] {
            PrivateToken::Visible(text) => {
                cleaned.push_str(text);
                index += 1;
            }
            PrivateToken::Marker(reference) => {
                references.push(reference.clone());
                index += 1;
            }
            PrivateToken::Delimiter(start)
                if start.boundary == ProjectionBoundary::Start
                    && start.family != DelimiterFamily::Legacy
                    && start.mode == ProjectionMode::Preview
                    && index + 2 < tokens.len()
                    && matches!(&tokens[index + 1], PrivateToken::Visible(_))
                    && matches!(
                        &tokens[index + 2],
                        PrivateToken::Delimiter(end) if delimiters_pair(start, end)
                    ) =>
            {
                if let PrivateToken::Visible(body) = &tokens[index + 1] {
                    cleaned.push_str(body);
                }
                references.push(start.reference.clone());
                index += 3;
            }
            PrivateToken::Delimiter(start)
                if start.boundary == ProjectionBoundary::Start
                    && start.family != DelimiterFamily::Legacy
                    && start.mode == ProjectionMode::Preview
                    && index + 1 < tokens.len()
                    && matches!(
                        &tokens[index + 1],
                        PrivateToken::Delimiter(end) if delimiters_pair(start, end)
                    ) =>
            {
                references.push(start.reference.clone());
                index += 2;
            }
            PrivateToken::Delimiter(_) => {
                index += 1;
            }
        }
    }
    (cleaned.trim_matches('\n').to_owned(), references)
}

pub fn strip_markers_text(text: &str) -> String {
    strip_markers(text).0
}

fn private_references(text: &str, include_projections: bool) -> Vec<String> {
    let tokens = tokenize_private_syntax(text);
    let mut references = Vec::new();
    let mut index = 0;
    while index < tokens.len() {
        match &tokens[index] {
            PrivateToken::Marker(reference) => {
                references.push(reference.clone());
                index += 1;
            }
            PrivateToken::Delimiter(start)
                if start.boundary == ProjectionBoundary::Start
                    && start.family != DelimiterFamily::Legacy
                    && start.mode == ProjectionMode::Preview
                    && index + 2 < tokens.len()
                    && matches!(&tokens[index + 1], PrivateToken::Visible(_))
                    && matches!(
                        &tokens[index + 2],
                        PrivateToken::Delimiter(end) if delimiters_pair(start, end)
                    ) =>
            {
                references.push(start.reference.clone());
                index += 3;
            }
            PrivateToken::Delimiter(start)
                if start.boundary == ProjectionBoundary::Start
                    && start.family != DelimiterFamily::Legacy
                    && start.mode == ProjectionMode::Preview
                    && index + 1 < tokens.len()
                    && matches!(
                        &tokens[index + 1],
                        PrivateToken::Delimiter(end) if delimiters_pair(start, end)
                    ) =>
            {
                references.push(start.reference.clone());
                index += 2;
            }
            PrivateToken::Delimiter(delimiter)
                if include_projections && !delimiter.reference.is_empty() =>
            {
                references.push(delimiter.reference.clone());
                index += 1;
            }
            PrivateToken::Visible(_) | PrivateToken::Delimiter(_) => {
                index += 1;
            }
        }
    }
    references
}

/// 收集文本中的 Marker reference，并包含跨协议投影定界符携带的 reference。
/// 用于提交时登记依赖；读取侧的 [`history_marker_references`] 只返回可还原的 Marker。
pub fn history_marker_references_in_text(text: &str) -> Vec<String> {
    private_references(text, true)
}

/// 请求增量与响应 item 中需要随节点登记的 Marker reference（含投影语法）。
pub fn history_marker_commit_references(items: &[AiItem]) -> Vec<String> {
    let mut references = Vec::new();
    for item in items {
        if item.role != Role::Assistant {
            continue;
        }
        match &item.content {
            MessageContent::Text(text) => references.extend(private_references(text, true)),
            MessageContent::Blocks(blocks) => {
                for block in blocks {
                    match block {
                        ContentBlock::Text { text, .. } => {
                            references.extend(private_references(text, true));
                        }
                        ContentBlock::Thinking {
                            thinking: text,
                            signature: None,
                        } => references.extend(private_references(text, true)),
                        ContentBlock::Thinking {
                            thinking: text,
                            signature: Some(sig),
                        } => {
                            if let Some(reference) =
                                stravia_runtime_contract::protocol::ir::decode_signature_marker(sig)
                                && valid_reference(reference)
                            {
                                references.extend(private_references(text, true));
                                references.push(reference.to_owned());
                            }
                        }
                        ContentBlock::ServerToolUse { id, .. } => {
                            if let Some(reference) = synthetic_server_tool_marker_reference(id) {
                                references.push(reference.to_owned());
                            }
                        }
                        ContentBlock::PlatformToolActivity(activity) => {
                            if let Some(reference) = activity.marker_reference()
                                && valid_reference(reference)
                            {
                                references.push(reference.to_owned());
                            }
                        }
                        ContentBlock::Reasoning {
                            summary,
                            content,
                            encrypted_content: None,
                        } => {
                            for text in summary.iter().chain(content) {
                                references.extend(private_references(text, true));
                            }
                        }
                        // 无状态客户端只原样回传 `encrypted_content`，Marker 令牌是该 item 唯一的依赖。
                        ContentBlock::Reasoning {
                            summary,
                            content,
                            encrypted_content: Some(token),
                        } if is_history_marker_token(token) => {
                            for text in summary.iter().chain(content) {
                                references.extend(private_references(text, true));
                            }
                            references.extend(private_references(token, true));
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

pub fn history_marker_references_iter<'a>(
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
                            let token_refs = strip_markers(token).1;
                            for text in summary.iter().chain(content) {
                                references.extend(
                                    strip_markers(text)
                                        .1
                                        .into_iter()
                                        .filter(|r| !token_refs.contains(r)),
                                );
                            }
                            references.extend(token_refs);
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
    next_private_syntax(text).is_some()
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
pub fn request_needs_marker_resolution(request: &AiRequest) -> bool {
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
                        thinking,
                        signature: Some(sig),
                    } => {
                        changed = true;
                        if let Some(reference) =
                            stravia_runtime_contract::protocol::ir::decode_signature_marker(sig)
                            && valid_reference(reference)
                        {
                            // Platform activity text starts with `[Stravia · ...]` (not a thinking/ref tag)
                            // and is never kept as visible reasoning; cross-provider thinking previews
                            // are emitted as Projection(Preview) so they fold away when the Thinking marker
                            // resolves and degrade to readable thinking if expired/unpublished.
                            let is_activity = thinking.lines().next().is_some_and(
                                stravia_runtime_contract::protocol::ir::is_stravia_activity_line,
                            );
                            if !thinking.is_empty() && !is_activity {
                                if contains_private_syntax(thinking) {
                                    atoms.extend(
                                        parse_scalar(thinking, ScalarKind::Thinking)
                                            .into_iter()
                                            .filter(|atom| {
                                                !matches!(atom, CarrierAtom::Marker(r) if r == reference)
                                            }),
                                    );
                                } else {
                                    atoms.push(CarrierAtom::Projection {
                                        reference: reference.to_owned(),
                                        mode: ProjectionMode::Preview,
                                        source: ContentBlock::Thinking {
                                            thinking: thinking.clone(),
                                            signature: None,
                                        },
                                    });
                                }
                            }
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
                        let token_reference = encrypted_content
                            .as_deref()
                            .and_then(extract_history_marker_reference)
                            .filter(|reference| valid_reference(reference));
                        let synthetic_activity_reasoning = encrypted_content
                            .as_deref()
                            .is_some_and(is_history_marker_token)
                            && summary.iter().chain(content).all(|text| {
                                stravia_runtime_contract::protocol::ir::is_pure_stravia_activity_text(
                                    text,
                                )
                            });
                        if !synthetic_activity_reasoning {
                            for (kind, parts) in [
                                (ScalarKind::ReasoningSummary, summary),
                                (ScalarKind::ReasoningContent, content),
                            ] {
                                for text in parts {
                                    let cleaned =
                                        stravia_runtime_contract::protocol::ir::strip_stravia_activity_lines(
                                            text,
                                        );
                                    let effective = cleaned.as_deref().unwrap_or(text);
                                    if !effective.is_empty() {
                                        if contains_private_syntax(effective) {
                                            atoms.extend(
                                                parse_scalar(effective, kind.clone())
                                                    .into_iter()
                                                    .filter(|atom| {
                                                        !matches!(
                                                            atom,
                                                            CarrierAtom::Marker(r)
                                                                if token_reference == Some(r.as_str())
                                                        )
                                                    }),
                                            );
                                        } else if let Some(reference) = token_reference {
                                            atoms.push(CarrierAtom::Projection {
                                                reference: reference.to_owned(),
                                                mode: ProjectionMode::Preview,
                                                source: scalar_block(&kind, effective.to_owned()),
                                            });
                                        } else {
                                            atoms.push(CarrierAtom::Visible(scalar_block(
                                                &kind,
                                                effective.to_owned(),
                                            )));
                                        }
                                    }
                                }
                            }
                        }
                        // The token is the item's authoritative reference and follows its preview,
                        // matching the order the projection emitted. A token that names no valid
                        // reference contributes nothing, so malformed state is cleared, never forwarded.
                        if let Some(reference) = token_reference {
                            atoms.push(CarrierAtom::Marker(reference.to_owned()));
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
    projection: Option<&'a mut MarkerProjection>,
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
    let standalone_preview = remaining_calls.is_empty()
        && original.tool_call_id.is_none()
        && matches!(atoms.split_last(), Some((CarrierAtom::Marker(token), previews))
            if !previews.is_empty() && previews.iter().all(|atom| matches!(atom,
                CarrierAtom::Projection { reference, mode: ProjectionMode::Preview, .. }
                if reference == token)));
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
                let mut marker = cached_marker(store, principal, context.cache, &reference)
                    .await?
                    .filter(|marker| marker.published);
                if matches!(
                    marker.as_ref().and_then(|marker| marker.execution_state),
                    Some(PlatformExecutionState::Pending | PlatformExecutionState::Running)
                ) {
                    marker = store.wait_terminal(principal, &reference).await?;
                    if marker.is_some() {
                        context.cache.insert(reference.clone(), marker.clone());
                    }
                }
                let Some(segment) = marker.and_then(|marker| marker.segment) else {
                    if let Some(projection) = &mut context.projection {
                        let missing = projection.missing.get_or_insert_with(Default::default);
                        let end = context.resolved_items.len();
                        let start = if standalone_preview {
                            output_start
                        } else {
                            end
                        };
                        std::sync::Arc::make_mut(missing).insert(reference, start..end);
                    }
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
    resolve_markers(store, principal, request, None).await
}

async fn resolve_markers(
    store: &dyn HistoryMarkerStore,
    principal: &Principal,
    request: &mut AiRequest,
    mut projection: Option<&mut MarkerProjection>,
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
    // 一次性批量预热所有涉及的 Marker（含 Projection 引用），避免逐条 `resolve` 触发 N+1 查询。
    let mut batch_references = Vec::new();
    let mut batch_seen = HashSet::new();
    for item in &parsed_items {
        if let ParsedItem::Parsed { atoms, .. } = item {
            for atom in atoms {
                let reference = match atom {
                    CarrierAtom::Marker(reference) | CarrierAtom::Projection { reference, .. } => {
                        reference
                    }
                    _ => continue,
                };
                if batch_seen.insert(reference.as_str()) {
                    batch_references.push(reference.clone());
                }
            }
        }
    }
    let mut seen = HashSet::new();
    let mut cache = HashMap::with_capacity(batch_references.len());
    if !batch_references.is_empty() {
        let resolved_batch = store.resolve_many(principal, &batch_references).await?;
        for (reference, marker) in batch_references.into_iter().zip(resolved_batch) {
            cache.insert(reference, marker);
        }
    }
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
                        projection: projection.as_deref_mut(),
                    },
                )
                .await?;
            }
        }
        summary.source_item_gaps.push(resolved_items.len());
    }
    request.items = resolved_items;
    if items_modified {
        IngressCarrier::AnthropicMessages.take(&mut request.meta.vendor.ingress);
    }
    Ok(summary)
}

/// 对照只属于本次恢复/执行视图，不改写任何已经持久化的历史。
/// 输入历史的恢复项回到原 Marker；本 run 已投影到最终响应的轮次则只在
/// output 中表达，不能同时作为 effective input 再落盘。
pub fn client_shaped_request(
    model: std::sync::Arc<AiRequest>,
    client: &AiRequest,
) -> std::sync::Arc<AiRequest> {
    MarkerProjection::default().client_shaped_request(model, client)
}

pub fn client_shaped_request_with_boundary(
    model: std::sync::Arc<AiRequest>,
    client: &AiRequest,
    item_gap: usize,
) -> Option<(std::sync::Arc<AiRequest>, usize)> {
    if item_gap > model.items.len() {
        return None;
    }
    let (request, gap) = project_client_shaped_request(
        model,
        client,
        Some(item_gap),
        &MarkerProjection::default(),
        None,
        None,
    );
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
    projection: &MarkerProjection,
    writer_gap: Option<usize>,
    mut reverse: Option<&mut Vec<usize>>,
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
    let mut references = Vec::new();
    let mut seen = HashSet::new();
    for (source_index, item) in client.items.iter().enumerate() {
        for reference in history_marker_references(std::slice::from_ref(item)) {
            if seen.insert(reference.clone()) {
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
        if let Some(gaps) = reverse {
            gaps.extend(0..=model.items.len());
        }
        return (model, item_gap);
    }

    // 按执行视图定位，不把含 Marker 的 writer 下标当作移除恢复项后的紧凑下标。
    let mut anchors: HashMap<&str, std::ops::Range<usize>> = HashMap::new();
    let mut kept = Vec::with_capacity(model.items.len());
    for (index, item) in model.items.iter().enumerate() {
        let restored = restored(item);
        if restored
            && let Some(reference) = item
                .meta
                .as_ref()
                .and_then(|meta| meta.get("__stravia_history_marker_reference"))
                .and_then(serde_json::Value::as_str)
        {
            anchors
                .entry(reference)
                .and_modify(|span| span.end = index + 1)
                .or_insert(index..index + 1);
        }
        kept.push(!restored && !projected(item));
    }
    let mut insertions = Vec::with_capacity(references.len());
    let mut valid = true;
    for (source_index, reference) in references {
        let missing = projection
            .missing
            .as_ref()
            .and_then(|map| map.get(&reference));
        let span = if let Some(span) = missing {
            let Some(preview) = kept.get_mut(span.clone()) else {
                valid = false;
                continue;
            };
            // 退化预览仍在执行输入中，只能以原载体折叠一次。
            preview.fill(false);
            Some(span.clone())
        } else if let Some(span) = anchors.remove(reference.as_str()) {
            Some(span)
        } else if projection.missing.is_some() {
            // 已解析但锚点被 Hook 或内联压缩移除，不能从旧 writer 恢复。
            continue;
        } else {
            // 旧边界证明回放没有解析记录，必须逐字复原旧版的 writer。
            None
        };
        let carrier = pure_marker_carrier(
            &client.items[source_index],
            &reference,
            span.as_ref().is_some_and(|span| !span.is_empty()),
        )
        .unwrap_or_else(|| AiItem::thinking(render_history_marker_reference(&reference), None));
        insertions.push((source_index, span, carrier));
    }
    let positions = kept
        .iter()
        .enumerate()
        .filter_map(|(i, keep)| keep.then_some(i))
        .collect::<Vec<_>>();
    let compact_gap = |at| positions.partition_point(|index| *index < at);
    let mut gap = item_gap.map(compact_gap);
    let mut ordered = insertions
        .into_iter()
        .map(|(source_index, span, carrier)| {
            let index = span
                .as_ref()
                .map_or(source_index, |span| compact_gap(span.start));
            let before = item_gap.and_then(|at| match &span {
                Some(span) if span.start < at && at < span.end => None,
                Some(span) if span.is_empty() && span.start == at => {
                    writer_gap.map(|gap| source_index < gap)
                }
                Some(span) => Some(span.end <= at),
                None => gap.and_then(|boundary| (index != boundary).then_some(index < boundary)),
            });
            if item_gap.is_some() && before.is_none() {
                valid = false;
            }
            (index, span, carrier, before)
        })
        .collect::<Vec<_>>();
    if let Some(gap) = &mut gap {
        *gap += ordered.iter().filter(|entry| entry.3 == Some(true)).count();
    }
    if let Some(gaps) = reverse.as_deref_mut() {
        gaps.push(0);
        gaps.extend(positions.into_iter().map(|index| index + 1));
    }
    let request = std::sync::Arc::make_mut(&mut model);
    let mut keep = kept.into_iter();
    request
        .items
        .retain(|_| keep.next().expect("one flag per model item"));
    ordered.sort_by_key(|entry| entry.0);
    for (offset, (index, span, carrier, before)) in ordered.into_iter().enumerate() {
        let index = index.saturating_add(offset).min(request.items.len());
        if gap.is_some_and(|gap| Some(index < gap) != before) {
            valid = false;
        }
        if let (Some(gaps), Some(span)) = (reverse.as_deref_mut(), span) {
            gaps.insert(index + 1, span.end);
        }
        request.items.insert(index, carrier);
    }
    if !valid {
        gap = None;
        if let Some(gaps) = reverse {
            gaps.clear();
        }
    }
    (model, gap)
}

pub fn mark_current_run_projected(items: &mut [AiItem]) {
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

    #[test]
    fn private_syntax_matches_leftmost_prefix_search() {
        let patterns = || COMMENT_PREFIXES.into_iter().chain(BADGE_PREFIXES);
        let check = |text: &str| {
            let expected = patterns()
                .filter_map(|(prefix, kind)| text.find(prefix).map(|pos| (pos, kind)))
                .min_by_key(|pair| pair.0);
            assert_eq!(next_private_syntax(text), expected, "{text:?}");
        };
        for text in ["", "纯文本", "[Stravia] <!-- Strav <[<!--s:"] {
            check(text);
        }
        for (prefix, _) in patterns() {
            check(prefix);
            let partial = &prefix[..prefix.char_indices().next_back().unwrap().0];
            check(partial);
            for (nested, _) in patterns() {
                check(&format!("伪[<<{prefix}嵌套{nested}]-->"));
                check(&format!("{partial}{nested}"));
            }
        }
    }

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
        assert!(stravia_runtime_contract::identifier::is_valid_llm_id(
            &reference
        ));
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
        assert_eq!(
            rendered,
            "<!-- Stravia Ref · abcdefghijklmnopqrstuvwxyzab -->"
        );
        assert_eq!(
            strip_markers(&rendered),
            (String::new(), vec![REFERENCE.into()])
        );
        // Legacy outputs carried a trailing newline; stripping stays backward-compatible.
        assert_eq!(
            strip_markers(&format!("{rendered}\n")),
            (String::new(), vec![REFERENCE.into()])
        );
        // Legacy `<!--sh:...-->` format remains readable during dual-read window.
        assert_eq!(
            strip_markers("<!--sh:abcdefghijklmnopqrstuvwxyzab-->"),
            (String::new(), vec![REFERENCE.into()])
        );
        // Badge ref format in OpenAI Chat `reasoning_content`.
        let badge = render_history_marker_badge(REFERENCE);
        assert_eq!(badge, "[Stravia · Ref · abcdefghijklmnopqrstuvwxyzab]");
        assert_eq!(
            strip_markers(&badge),
            (String::new(), vec![REFERENCE.into()])
        );
    }

    #[test]
    fn projection_delimiters_use_compact_fields() {
        assert_eq!(
            render_text_projection_span(REFERENCE, 12, "visible"),
            "<!-- Stravia Text · abcdefghijklmnopqrstuvwxyzab #12 -->visible<!-- /Stravia -->"
        );
        assert_eq!(
            render_preview_projection_span(REFERENCE, 3, "preview"),
            "<!-- Stravia Thinking · abcdefghijklmnopqrstuvwxyzab #3 -->preview<!-- /Stravia -->"
        );
        assert_eq!(
            render_preview_projection_span(REFERENCE, 0, "preview"),
            "<!-- Stravia Thinking · abcdefghijklmnopqrstuvwxyzab -->preview<!-- /Stravia -->"
        );
        assert_eq!(
            render_badge_thinking_span(REFERENCE, 0, "thought"),
            "[Stravia · Thinking · abcdefghijklmnopqrstuvwxyzab]thought[/Stravia]"
        );
        assert_eq!(
            render_badge_thinking_span(REFERENCE, 2, "thought"),
            "[Stravia · Thinking · abcdefghijklmnopqrstuvwxyzab #2]thought[/Stravia]"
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
