//! The readable canonical surface. Protocol identities and opaque payloads never enter it.
use std::{
    borrow::Cow,
    cmp::Ordering,
    collections::{BTreeMap, BTreeSet},
};

use aho_corasick::{AhoCorasick, Input as AcInput, MatchKind as AcMatchKind};
use serde_json::Value;

use super::{
    RedactionError, marker,
    store::{Mapping, MappingSnapshot, MappingStore},
    strength,
};
use stravia_runtime_contract::Principal;
use stravia_runtime_contract::protocol::ir::vendor_ext::IngressCarrier;
use stravia_runtime_contract::protocol::ir::{
    AiItem, AiRequest, AiResponse, ContentBlock, CustomTool, DocumentSource, MessageContent,
    NamespaceMember, NativeTool, ResponseFormat, TOOL_RESULT_CONTENT_KIND_META,
    ToolResultContentKind, ToolSpec,
};

/// 一段可读文本在请求中的位置：来源类别加块标识。
///
/// 只描述“在哪里”，不含文本、偏移或片段；块标识是客户端已知的工具调用 ID。
/// 偏移相对于被扫描文本，而请求在保护前已被历史还原改写，无法映射回客户端条目。
#[derive(Clone, Copy, Debug)]
pub(super) struct Origin<'a> {
    pub source: &'static str,
    /// 仅 `tool_arguments` 与 `tool_result` 携带。
    pub tool_id: Option<&'a str>,
    /// 仅 `user_message` 有意义。`None` 表示无法判定（例如供应商原始副本）。
    pub latest_input: Option<bool>,
    /// 本次请求新提交的内容；为假表示客户端重放的历史，或无法与历史区分的整请求副本。
    pub fresh: bool,
}

impl<'a> Origin<'a> {
    pub(super) const fn of(source: &'static str) -> Self {
        Self {
            source,
            tool_id: None,
            latest_input: None,
            fresh: true,
        }
    }

    /// 同一来源保留块标识；切换来源则丢弃，避免把一个工具的标识带到别处。
    pub(super) fn with_source(self, source: &'static str) -> Origin<'a> {
        Origin {
            source,
            tool_id: if self.source == source {
                self.tool_id
            } else {
                None
            },
            latest_input: self.latest_input,
            fresh: self.fresh,
        }
    }

    pub(super) fn with_tool<'b>(self, source: &'static str, id: &'b str) -> Origin<'b> {
        Origin {
            source,
            tool_id: Some(id),
            latest_input: self.latest_input,
            fresh: self.fresh,
        }
    }

    pub(super) fn with_tool_if_known<'b>(
        self,
        source: &'static str,
        id: Option<&'b str>,
    ) -> Origin<'b> {
        match id {
            Some(id) => self.with_tool(source, id),
            None => Origin {
                source,
                tool_id: None,
                latest_input: self.latest_input,
                fresh: self.fresh,
            },
        }
    }

    pub(super) fn with_latest_input(self, latest: bool) -> Origin<'a> {
        Origin {
            latest_input: Some(latest),
            ..self
        }
    }

    pub(super) fn with_fresh(self, fresh: bool) -> Origin<'a> {
        Origin { fresh, ..self }
    }

    /// 遍历回调里的块标识只在回调内有效；检测之后才用到它，所以转成自有数据保存。
    fn to_owned(self) -> TextOrigin {
        TextOrigin {
            source: self.source,
            tool_id: self.tool_id.map(str::to_owned),
            latest_input: self.latest_input,
            fresh: self.fresh,
        }
    }
}

/// [`Origin`] 的自有形式，与 `request_text_origins` 返回的文本一一对应。
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub(super) struct TextOrigin {
    pub source: &'static str,
    pub tool_id: Option<String>,
    pub latest_input: Option<bool>,
    pub fresh: bool,
}

pub(super) fn active(mapping: &Mapping) -> bool {
    marker::valid_reference(&mapping.reference)
}

/// 读取主体及可选历史来源的有效凭据映射快照，用于在历史文本离开 Core 前替换已知秘密。
/// 只保存已有映射，不检测或登记新秘密，也不发布映射或记录追踪。
/// 读边界可能一次处理数千段文本，候选顺序只在这里准备一次。
pub struct KnownSecrets {
    reader: MappingSnapshot,
    source: Option<MappingSnapshot>,
    entries: Vec<(usize, bool)>,
    matcher: Option<AhoCorasick>,
}

fn build_replace_matcher<'a>(
    needles: impl Iterator<Item = &'a str>,
    restore: bool,
) -> Option<AhoCorasick> {
    let patterns: Vec<&str> = if restore {
        needles.collect()
    } else {
        needles
            .chain([marker::PREFIX, marker::LEGACY_PREFIX])
            .collect()
    };
    if patterns.is_empty() {
        return None;
    }
    AhoCorasick::builder()
        .match_kind(AcMatchKind::LeftmostLongest)
        .build(patterns)
        .ok()
}

impl KnownSecrets {
    /// 输入是映射存储与要回看历史的 Principal；只读取 `store.active(principal)`。
    /// 回看是读边界，替换更多已知秘密更安全：不读取可逆脱敏总开关或禁用规则，
    /// 只跳过标记无效或秘密为空的映射；不检测、不登记、不发布，也不写追踪。
    pub async fn load(
        store: &dyn MappingStore,
        principal: &Principal,
    ) -> Result<Self, RedactionError> {
        Ok(Self::build(store.active(principal).await?, None))
    }

    /// 为跨主体回看附加该条历史的来源映射；加载失败时返回存储错误。
    /// 两份快照共享明文，在同一次最长匹配中处理重叠秘密；不登记或发布来源映射。
    pub async fn with_source(
        &self,
        store: &dyn MappingStore,
        source: &Principal,
    ) -> Result<Self, RedactionError> {
        Ok(Self::build(
            self.reader.clone(),
            Some(store.active(source).await?),
        ))
    }

    fn mapping(&self, index: usize) -> &Mapping {
        self.reader.get(index).unwrap_or_else(|| {
            &self.source.as_ref().expect("source mapping")[index - self.reader.len()]
        })
    }

    fn build(reader: MappingSnapshot, source: Option<MappingSnapshot>) -> Self {
        let mut entries: Vec<_> = reader
            .iter()
            .chain(source.iter().flat_map(|snapshot| snapshot.iter()))
            .enumerate()
            .filter(|(_, mapping)| active(mapping) && !mapping.secret.is_empty())
            .map(|(index, mapping)| {
                let weak = strength::is_weak(&mapping.secret);
                (index, weak)
            })
            .collect();
        let mut secrets = Self {
            reader,
            source,
            entries: Vec::new(),
            matcher: None,
        };
        entries.sort_by(|(a, _), (b, _)| {
            let (a, b) = (secrets.mapping(*a), secrets.mapping(*b));
            candidate_order((&a.secret, a), (&b.secret, b))
        });
        secrets.matcher = build_replace_matcher(
            entries
                .iter()
                .map(|(index, _)| secrets.mapping(*index).secret.as_str()),
            false,
        );
        secrets.entries = entries;
        secrets
    }

    /// 输入是任意历史纯文本，输出把已知秘密换成该映射的凭据标记。
    /// 重合时优先最长秘密，弱秘密只在词边界命中；已有标记是协议原子。
    /// 跨主体回看时秘密和已有标记均替换为不可还原的文本。
    /// 被替换的秘密含 k 个 LF 时，标记后追加 k 个 LF，使输出的 LF 数与输入相同。
    /// 无命中时返回 `Cow::Borrowed`，不排序也不分配。
    pub fn replace<'a>(&self, text: &'a str) -> Cow<'a, str> {
        if self.is_empty() {
            return Cow::Borrowed(text);
        }
        replace_with(
            text,
            if self.source.is_some() {
                Replacement::SharedHistory
            } else {
                Replacement::History
            },
            self.matcher.as_ref(),
            |text, position| {
                self.entries
                    .iter()
                    .find(|(index, weak)| {
                        matches_at(text, position, &self.mapping(*index).secret, *weak)
                    })
                    .map(|(index, _)| self.mapping(*index))
            },
            |_| {},
        )
    }

    /// 跨主体渲染时还必须屏蔽不依赖密钥即可使用的临时下载授权。
    pub fn is_shared_history(&self) -> bool {
        self.source.is_some()
    }

    /// 是否无需检查秘密或已有标记；此时 `replace` 直接借用输入。
    pub fn is_empty(&self) -> bool {
        self.source.is_none() && self.entries.is_empty()
    }
}

struct Candidate<'a> {
    mapping: &'a Mapping,
    /// 被查找的字面值：出站是秘密，还原是占位符。
    needle: &'a str,
    /// 弱秘密只在词边界处替换，见 [`strength`]。还原按固定格式的占位符匹配，不分强弱。
    weak: bool,
}

/// 一次请求（或一次还原）要查找的字面值，按长度降序准备一次，供其中每段文本复用；
/// 强弱判定也只在这里做一次，不在逐文本、逐位置的热路径上重复计算。
pub(super) struct Candidates<'a> {
    restore: bool,
    entries: Vec<Candidate<'a>>,
    matcher: Option<AhoCorasick>,
}

impl<'a> Candidates<'a> {
    /// 出站：把 `include` 允许的映射的秘密换成占位符。
    ///
    /// 使用已加载的快照；映射中的时间戳不影响替换。
    pub(super) fn outbound(mappings: &'a [Mapping], include: impl Fn(&Mapping) -> bool) -> Self {
        Self::build(mappings, false, include)
    }

    /// 还原：把有效占位符换回秘密。是否还原与规则开关无关。
    pub(super) fn restoring(mappings: &'a [Mapping]) -> Self {
        Self::build(mappings, true, active)
    }

    fn build(mappings: &'a [Mapping], restore: bool, include: impl Fn(&Mapping) -> bool) -> Self {
        let mut entries: Vec<_> = mappings
            .iter()
            .filter(|m| include(m) && !m.secret.is_empty())
            .map(|mapping| Candidate {
                mapping,
                needle: if restore {
                    &mapping.reference
                } else {
                    &mapping.secret
                },
                weak: !restore && strength::is_weak(&mapping.secret),
            })
            .collect();
        entries.sort_by(|a, b| candidate_order((a.needle, a.mapping), (b.needle, b.mapping)));
        let matcher = build_replace_matcher(entries.iter().map(|entry| entry.needle), restore);
        Self {
            restore,
            entries,
            matcher,
        }
    }

    fn find(&self, text: &str, position: usize) -> Option<&Candidate<'a>> {
        self.entries
            .iter()
            .find(|candidate| matches_at(text, position, candidate.needle, candidate.weak))
    }
}

/// 候选字面值的查找顺序：重合时最长者优先，其余按字面值与标记排序，使替换结果确定。
/// 出站、还原与回看替换共用这一顺序。
fn candidate_order((a, a_mapping): (&str, &Mapping), (b, b_mapping): (&str, &Mapping)) -> Ordering {
    b.len()
        .cmp(&a.len())
        .then_with(|| a.cmp(b))
        .then_with(|| a_mapping.reference.cmp(&b_mapping.reference))
}

/// 字面值在 `position` 处命中；弱秘密还须落在词边界，见 [`strength`]。
fn matches_at(text: &str, position: usize, needle: &str, weak: bool) -> bool {
    text[position..].starts_with(needle)
        && (!weak || strength::at_word_boundary(text, position, position + needle.len()))
}

/// Single pass over original bytes: inserted secrets/references are never scanned again.
pub(super) fn replace<'a>(
    text: &'a str,
    candidates: &Candidates<'_>,
    used: &mut BTreeSet<String>,
) -> Cow<'a, str> {
    if candidates.entries.is_empty() {
        return Cow::Borrowed(text);
    }
    replace_with(
        text,
        if candidates.restore {
            Replacement::Restore
        } else {
            Replacement::Outbound
        },
        candidates.matcher.as_ref(),
        |text, position| {
            candidates
                .find(text, position)
                .map(|candidate| candidate.mapping)
        },
        |mapping| {
            used.insert(mapping.reference.clone());
        },
    )
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Replacement {
    Outbound,
    Restore,
    History,
    SharedHistory,
}

fn replace_with<'a, 'm>(
    text: &'a str,
    mode: Replacement,
    matcher: Option<&AhoCorasick>,
    find: impl Fn(&str, usize) -> Option<&'m Mapping>,
    mut on_match: impl FnMut(&Mapping),
) -> Cow<'a, str> {
    if text.is_empty() {
        return Cow::Borrowed(text);
    }
    let mut result = String::new();
    let mut copied = 0;
    let mut position = 0;
    while position < text.len() {
        if let Some(matcher) = matcher {
            let Some(found) = matcher.find(AcInput::new(text).span(position..text.len())) else {
                break;
            };
            position = found.start();
        }
        // References are protocol atoms. Neither a broad detector nor a known
        // secret matching their identifier may nest another reference inside one.
        if mode != Replacement::Restore
            && let Some(reference) = marker::reference_prefix(&text[position..])
        {
            if mode == Replacement::SharedHistory {
                result.push_str(&text[copied..position]);
                result.push_str("[redacted]");
                copied = position + reference.len();
            }
            position += reference.len();
            continue;
        }
        if let Some(mapping) = find(text, position) {
            let (from, to) = match mode {
                Replacement::Restore => (&mapping.reference, mapping.secret.as_str()),
                Replacement::SharedHistory => (&mapping.secret, "[redacted]"),
                _ => (&mapping.secret, mapping.reference.as_str()),
            };
            result.push_str(&text[copied..position]);
            result.push_str(to);
            if matches!(mode, Replacement::History | Replacement::SharedHistory) {
                for _ in from.bytes().filter(|&byte| byte == b'\n') {
                    result.push('\n');
                }
            }
            position += from.len();
            copied = position;
            on_match(mapping);
        } else {
            let ch = text[position..].chars().next().expect("character boundary");
            position += ch.len_utf8();
        }
    }
    if copied == 0 {
        Cow::Borrowed(text)
    } else {
        result.push_str(&text[copied..]);
        Cow::Owned(result)
    }
}

type Visitor<'a> =
    dyn for<'text> FnMut(&'text str, Option<&str>) -> Result<Cow<'text, str>, RedactionError> + 'a;

#[derive(serde::Deserialize)]
struct DecodedString<'a>(#[serde(borrow)] Cow<'a, str>);

fn decode_string(raw: &str) -> Result<Cow<'_, str>, RedactionError> {
    serde_json::from_str::<DecodedString<'_>>(raw)
        .map(|decoded| decoded.0)
        .map_err(|_| RedactionError::MalformedEncodedText)
}

/// Security boundary for malformed/truncated JSON tool arguments:
///
/// 1. **Strict fail-closed (`Err(RedactionError::MalformedEncodedText)`)** on any
///    construct that can obfuscate secrets/references via parser differentials:
///    - Broken, incomplete, or non-hex `\uXXXX` escapes (e.g. `\u002`, `\uZZZZ`,
///      unclosed `\u` at EOF);
///    - Lone or malformed UTF-16 surrogate pairs (`\uD800` without `\uDC00..=DFFF`,
///      or lone low surrogate);
///    - Unescaped raw ASCII control characters (`byte < 0x20`, e.g. `\x00`, raw `\n`).
/// 2. **Safe dual-view / literal scan** ONLY for non-`\u` illegal JSON escapes
///    (such as regex `\d`/`\s`/`\w`, Windows `\U`, shell `\$`, `\'`) or a lone
///    trailing `\` from `max_tokens` truncation:
///    - Valid JSON escapes (including valid `\uXXXX` and surrogate pairs) are
///      still fully decoded so `\u002d`-obfuscated secrets are never missed.
///    - Non-`\u` illegal escapes split the raw string into clean JSON segments
///      plus raw escape bytes, AND produce two views:
///        * `view_keep`: keeps `\X` verbatim;
///        * `view_drop`: strips `\` to `X` (matching lenient JS/shell parsers).
///    - Detection (`read_arguments`) scans BOTH views.
///    - Rewrite (`malformed_arguments_text` / restore) rewrites clean segments
///      in-place while preserving untouched `\d`/`\$` bytes, then verifies that
///      NEITHER `view_keep` nor `view_drop` retains any unreplaced match —
///      failing closed if a secret or reference spanned/was split by an illegal
///      backslash (e.g. `sk\-live-...`).
enum JsonContentPiece {
    /// Byte slice in `content` that is 100% valid RFC 8259 JSON string content
    /// (every escape inside this slice is a legal JSON escape).
    ValidSegment {
        raw_start: usize,
        raw_end: usize,
        decoded: String,
    },
    /// A single non-`\u` illegal escape `\X` (or lone trailing `\` at EOF on an
    /// unterminated string). Kept verbatim in raw output.
    IllegalEscape { raw_start: usize, raw_end: usize },
}

struct LenientJsonString {
    view_keep: String,
    /// Present only when at least one non-`\u` illegal escape or trailing `\`
    /// was encountered. When `None`, the entire string is clean RFC 8259 JSON
    /// string content (`view_keep` is the exact decoded value).
    view_drop: Option<String>,
    pieces: Vec<JsonContentPiece>,
}

fn parse_hex4(slice: Option<&str>) -> Result<u16, RedactionError> {
    let hex = slice.ok_or(RedactionError::MalformedEncodedText)?;
    if hex.len() != 4 || !hex.bytes().all(|b| b.is_ascii_hexdigit()) {
        return Err(RedactionError::MalformedEncodedText);
    }
    u16::from_str_radix(hex, 16).map_err(|_| RedactionError::MalformedEncodedText)
}

fn decode_json_string_lenient(
    content: &str,
    closed: bool,
) -> Result<LenientJsonString, RedactionError> {
    let bytes = content.as_bytes();
    let mut view_keep = String::with_capacity(content.len());
    let mut view_drop: Option<String> = None;
    let mut pieces = Vec::new();
    let mut seg_raw_start = 0usize;
    let mut seg_decoded = String::new();
    let mut i = 0usize;

    while i < bytes.len() {
        let b = bytes[i];
        if b < 0x20 {
            return Err(RedactionError::MalformedEncodedText);
        }
        if b != b'\\' {
            let ch = content[i..].chars().next().expect("character boundary");
            view_keep.push(ch);
            if let Some(drop) = view_drop.as_mut() {
                drop.push(ch);
            }
            seg_decoded.push(ch);
            i += ch.len_utf8();
            continue;
        }
        // Backslash escape sequence.
        if i + 1 >= bytes.len() {
            if closed {
                return Err(RedactionError::MalformedEncodedText);
            }
            // Lone trailing `\` from `max_tokens` truncation.
            if view_drop.is_none() {
                view_drop = Some(view_keep.clone());
            }
            if seg_raw_start < i {
                pieces.push(JsonContentPiece::ValidSegment {
                    raw_start: seg_raw_start,
                    raw_end: i,
                    decoded: std::mem::take(&mut seg_decoded),
                });
            }
            view_keep.push('\\');
            pieces.push(JsonContentPiece::IllegalEscape {
                raw_start: i,
                raw_end: i + 1,
            });
            i += 1;
            seg_raw_start = i;
            continue;
        }
        let esc = bytes[i + 1];
        if esc < 0x20 {
            return Err(RedactionError::MalformedEncodedText);
        }
        match esc {
            b'"' | b'\\' | b'/' | b'b' | b'f' | b'n' | b'r' | b't' => {
                let decoded = match esc {
                    b'"' => '"',
                    b'\\' => '\\',
                    b'/' => '/',
                    b'b' => '\x08',
                    b'f' => '\x0c',
                    b'n' => '\n',
                    b'r' => '\r',
                    b't' => '\t',
                    _ => unreachable!(),
                };
                view_keep.push(decoded);
                if let Some(drop) = view_drop.as_mut() {
                    drop.push(decoded);
                }
                seg_decoded.push(decoded);
                i += 2;
            }
            b'u' => {
                // Strict RFC 8259 `\uXXXX` + UTF-16 surrogate pair decoding.
                // Any malformed/unclosed `\u` fails closed immediately.
                let code = parse_hex4(content.get(i + 2..i + 6))?;
                if (0xDC00..=0xDFFF).contains(&code) {
                    return Err(RedactionError::MalformedEncodedText);
                }
                let (decoded, next) = if (0xD800..=0xDBFF).contains(&code) {
                    if bytes.get(i + 6) != Some(&b'\\') || bytes.get(i + 7) != Some(&b'u') {
                        return Err(RedactionError::MalformedEncodedText);
                    }
                    let low = parse_hex4(content.get(i + 8..i + 12))?;
                    if !(0xDC00..=0xDFFF).contains(&low) {
                        return Err(RedactionError::MalformedEncodedText);
                    }
                    let scalar = 0x10000 + (((code as u32 - 0xD800) << 10) | (low as u32 - 0xDC00));
                    let ch = char::from_u32(scalar).ok_or(RedactionError::MalformedEncodedText)?;
                    (ch, i + 12)
                } else {
                    let ch =
                        char::from_u32(code as u32).ok_or(RedactionError::MalformedEncodedText)?;
                    (ch, i + 6)
                };
                view_keep.push(decoded);
                if let Some(drop) = view_drop.as_mut() {
                    drop.push(decoded);
                }
                seg_decoded.push(decoded);
                i = next;
            }
            _ => {
                // Non-`\u` illegal escape `\X` (e.g. `\d`, `\s`, `\U`, `\$`, `\'`).
                let ch = content[i + 1..].chars().next().expect("character boundary");
                let next = i + 1 + ch.len_utf8();
                if view_drop.is_none() {
                    view_drop = Some(view_keep.clone());
                }
                if seg_raw_start < i {
                    pieces.push(JsonContentPiece::ValidSegment {
                        raw_start: seg_raw_start,
                        raw_end: i,
                        decoded: std::mem::take(&mut seg_decoded),
                    });
                }
                view_keep.push('\\');
                view_keep.push(ch);
                view_drop.as_mut().expect("initialized above").push(ch);
                pieces.push(JsonContentPiece::IllegalEscape {
                    raw_start: i,
                    raw_end: next,
                });
                i = next;
                seg_raw_start = i;
            }
        }
    }

    if seg_raw_start < bytes.len() {
        pieces.push(JsonContentPiece::ValidSegment {
            raw_start: seg_raw_start,
            raw_end: bytes.len(),
            decoded: seg_decoded,
        });
    }

    Ok(LenientJsonString {
        view_keep,
        view_drop,
        pieces,
    })
}

fn rewrite_lenient_json_content(
    content: &str,
    closed: bool,
    context: Option<&str>,
    visit: &mut Visitor<'_>,
) -> Result<Option<String>, RedactionError> {
    let lenient = decode_json_string_lenient(content, closed)?;
    if lenient.view_drop.is_none() {
        return match visit(&lenient.view_keep, context)? {
            Cow::Borrowed(_) => Ok(None),
            Cow::Owned(replaced) => {
                let encoded = serde_json::to_string(&replaced)
                    .map_err(|_| RedactionError::SerializationFailed)?;
                Ok(Some(if closed {
                    encoded
                } else {
                    encoded[1..encoded.len() - 1].to_string()
                }))
            }
        };
    }

    // Contains non-`\u` illegal escape(s) or trailing `\`: rewrite each valid
    // JSON segment independently while keeping untouched illegal escapes verbatim.
    let mut rebuilt_content = String::with_capacity(content.len());
    let mut changed = false;
    for piece in &lenient.pieces {
        match piece {
            JsonContentPiece::ValidSegment {
                raw_start,
                raw_end,
                decoded,
            } => match visit(decoded, context)? {
                Cow::Borrowed(_) => rebuilt_content.push_str(&content[*raw_start..*raw_end]),
                Cow::Owned(replaced) => {
                    let encoded = serde_json::to_string(&replaced)
                        .map_err(|_| RedactionError::SerializationFailed)?;
                    rebuilt_content.push_str(&encoded[1..encoded.len() - 1]);
                    changed = true;
                }
            },
            JsonContentPiece::IllegalEscape { raw_start, raw_end } => {
                rebuilt_content.push_str(&content[*raw_start..*raw_end]);
            }
        }
    }

    // Dual-view safety verification: if a secret or reference spanned across an
    // illegal escape (e.g. `sk\-live-...` obfuscation or literal `sk-\d`),
    // segment-level rewriting could not replace it. Re-check both views of the
    // rewritten content and fail closed if anything still matches.
    let verify_target = if changed {
        rebuilt_content.as_str()
    } else {
        content
    };
    let verified = decode_json_string_lenient(verify_target, closed)?;
    if matches!(visit(&verified.view_keep, context)?, Cow::Owned(_)) {
        return Err(RedactionError::MalformedEncodedText);
    }
    if let Some(after_drop) = &verified.view_drop
        && matches!(visit(after_drop, context)?, Cow::Owned(_))
    {
        return Err(RedactionError::MalformedEncodedText);
    }

    if !changed {
        return Ok(None);
    }
    if closed {
        Ok(Some(format!("\"{rebuilt_content}\"")))
    } else {
        Ok(Some(rebuilt_content))
    }
}

fn json_values(
    value: &mut Value,
    context: Option<&str>,
    visit: &mut Visitor<'_>,
) -> Result<(), RedactionError> {
    match value {
        Value::String(text) => {
            if let Cow::Owned(replaced) = visit(text, context)? {
                *text = replaced;
            }
        }
        Value::Array(values) => {
            for value in values {
                json_values(value, context, visit)?;
            }
        }
        Value::Object(values) => {
            for (key, value) in values {
                // Valid JSON object keys cannot be safely rewritten in streaming
                // JSON deltas, so fail closed if a credential/reference appears
                // in a key position instead of silently leaking it upstream.
                if matches!(visit(key, None)?, Cow::Owned(_)) {
                    return Err(RedactionError::UnredactableJsonKey);
                }
                json_values(value, Some(key), visit)?;
            }
        }
        _ => {}
    }
    Ok(())
}

fn arguments_text(arguments: &mut String, visit: &mut Visitor<'_>) -> Result<(), RedactionError> {
    if arguments.is_empty() {
        return Ok(());
    }
    if serde_json::from_str::<serde::de::IgnoredAny>(arguments).is_err() {
        // 结构未闭合的入参：闭合且可解码的字符串 token 仍走解码-替换-重编码
        // 语义，字符串之外的字节只做字面扫描；转义损坏的 token 与无法解码
        // 的尾部可能藏有转义形式凭据或引用，任何方向都 fail-closed。
        return malformed_arguments_text(arguments, visit);
    }
    let bytes = arguments.as_bytes();
    let mut out = String::new();
    let mut cursor = 0;
    let mut copied = 0;
    let mut context: Option<Cow<'_, str>> = None;
    while cursor < bytes.len() {
        if bytes[cursor] != b'"' {
            cursor += 1;
            continue;
        }
        let start = cursor;
        cursor += 1;
        while cursor < bytes.len() {
            match bytes[cursor] {
                b'\\' => cursor += 2,
                b'"' => {
                    cursor += 1;
                    break;
                }
                _ => cursor += 1,
            }
        }
        let raw = &arguments[start..cursor];
        let decoded = decode_string(raw)?;
        let after = arguments[cursor..].trim_start();
        if after.starts_with(':') {
            // Never silently skip a registered credential/reference in a valid
            // JSON object key position: fail closed so plaintext cannot leak.
            if matches!(visit(&decoded, None)?, Cow::Owned(_)) {
                return Err(RedactionError::UnredactableJsonKey);
            }
            context = Some(decoded);
            continue;
        }
        if let Cow::Owned(replaced) = visit(&decoded, context.as_deref())? {
            out.push_str(&arguments[copied..start]);
            out.push_str(
                &serde_json::to_string(&replaced)
                    .map_err(|_| RedactionError::SerializationFailed)?,
            );
            copied = cursor;
        }
    }
    if copied != 0 {
        out.push_str(&arguments[copied..]);
        *arguments = out;
    }
    Ok(())
}

type ClosedStringToken<'a> = (usize, usize, Option<Cow<'a, str>>);

// 完整闭合的字符串 token：返回（含引号的字节区间, 严格 RFC 8259 解码值——含非法转义
// 或损坏 `\u` 时为 None），以及第一个未闭合字符串的开引号位置；其后的字节一律按字符串
// 残段处理。
fn closed_string_tokens(raw: &str) -> (Vec<ClosedStringToken<'_>>, Option<usize>) {
    let bytes = raw.as_bytes();
    let mut tokens = Vec::new();
    let mut unterminated = None;
    let mut cursor = 0;
    while cursor < bytes.len() {
        if bytes[cursor] != b'"' {
            cursor += 1;
            continue;
        }
        let start = cursor;
        cursor += 1;
        let mut closed = false;
        while cursor < bytes.len() {
            match bytes[cursor] {
                b'\\' => {
                    let step = raw[cursor + 1..]
                        .chars()
                        .next()
                        .map_or(1, |ch| 1 + ch.len_utf8());
                    cursor += step;
                }
                b'"' => {
                    cursor += 1;
                    closed = true;
                    break;
                }
                _ => {
                    let ch = raw[cursor..].chars().next().expect("character boundary");
                    cursor += ch.len_utf8();
                }
            }
        }
        if !closed {
            unterminated = Some(start);
            break;
        }
        let token = &raw[start..cursor];
        tokens.push((start, cursor, decode_string(token).ok()));
    }
    (tokens, unterminated)
}

fn malformed_arguments_text(
    arguments: &mut String,
    visit: &mut Visitor<'_>,
) -> Result<(), RedactionError> {
    let (tokens, unterminated_from) = closed_string_tokens(arguments);
    let mut edits: Vec<(usize, usize, String)> = Vec::new();
    let mut residuals: Vec<(usize, usize)> = Vec::new();
    let mut context: Option<Cow<'_, str>> = None;
    let mut last = 0;
    for (start, end, decoded) in tokens {
        if last < start {
            residuals.push((last, start));
        }
        last = end;
        let is_key = arguments[end..].trim_start().starts_with(':');
        if let Some(decoded) = decoded {
            if is_key {
                // In malformed JSON, a trailing `:` is only a heuristic and not
                // a validated object key: still redact/restore the token so a
                // credential cannot bypass redaction by placing `:` after it.
                if let Cow::Owned(replaced) = visit(&decoded, None)? {
                    edits.push((
                        start,
                        end,
                        serde_json::to_string(&replaced)
                            .map_err(|_| RedactionError::SerializationFailed)?,
                    ));
                }
                context = Some(decoded);
                continue;
            }
            if let Cow::Owned(replaced) = visit(&decoded, context.as_deref())? {
                edits.push((
                    start,
                    end,
                    serde_json::to_string(&replaced)
                        .map_err(|_| RedactionError::SerializationFailed)?,
                ));
            }
        } else {
            let content = &arguments[start + 1..end - 1];
            if is_key {
                if let Some(replacement) = rewrite_lenient_json_content(content, true, None, visit)?
                {
                    edits.push((start, end, replacement));
                }
                let lenient = decode_json_string_lenient(content, true)?;
                context = Some(Cow::Owned(lenient.view_keep));
                continue;
            }
            if let Some(replacement) =
                rewrite_lenient_json_content(content, true, context.as_deref(), visit)?
            {
                edits.push((start, end, replacement));
            }
        }
    }
    if let Some(open) = unterminated_from {
        // 开引号本身属于结构字节；引号之后是未闭合的字符串内容。
        residuals.push((last, open + 1));
        let content = &arguments[open + 1..];
        if let Some(replacement) =
            rewrite_lenient_json_content(content, false, context.as_deref(), visit)?
        {
            edits.push((open + 1, arguments.len(), replacement));
        }
    } else {
        residuals.push((last, arguments.len()));
    }
    for (start, end) in residuals {
        if start >= end {
            continue;
        }
        // 字符串之外的残段没有转义语义，字面扫描与拼接即为原始字节。
        if let Cow::Owned(after) = visit(&arguments[start..end], None)? {
            edits.push((start, end, after));
        }
    }
    if edits.is_empty() {
        return Ok(());
    }
    edits.sort_by_key(|(start, _, _)| *start);
    let mut out = String::with_capacity(arguments.len());
    let mut pos = 0;
    for (start, end, replacement) in edits {
        out.push_str(&arguments[pos..start]);
        out.push_str(&replacement);
        pos = end;
    }
    out.push_str(&arguments[pos..]);
    *arguments = out;
    Ok(())
}

fn content_result_type(kind: Option<&str>) -> bool {
    kind.is_some_and(|kind| {
        matches!(
            kind,
            "text"
                | "input_text"
                | "output_text"
                | "image"
                | "image_url"
                | "input_image"
                | "audio"
                | "input_audio"
                | "video"
                | "file"
                | "input_file"
                | "redacted_thinking"
                | "thinking"
                | "reasoning"
                | "document"
                | "search_result"
        )
    })
}

fn compound_array(value: &Value) -> bool {
    value.as_array().is_some_and(|values| {
        values
            .iter()
            .any(|value| value.is_object() || value.is_array())
    })
}

fn encoded_compound_array(text: &str) -> bool {
    text.trim_start().starts_with('[')
        && serde_json::from_str::<Value>(text).is_ok_and(|value| compound_array(&value))
}

fn result_kind(
    value: &Value,
    kind: Option<ToolResultContentKind>,
    reject_ambiguous: bool,
) -> Result<Option<ToolResultContentKind>, RedactionError> {
    if let Some(kind) = kind {
        return Ok(Some(kind));
    }
    // Old compound arrays can be business JSON or protocol blocks. Their
    // contents cannot prove which interpretation the original producer intended.
    if compound_array(value) || value.as_str().is_some_and(encoded_compound_array) {
        // Protection rejects before egress. Restoration leaves opaque legacy
        // payloads untouched instead of making disabled requests fail.
        return if reject_ambiguous {
            Err(RedactionError::AmbiguousToolResult)
        } else {
            Ok(None)
        };
    }
    Ok(Some(ToolResultContentKind::Json))
}

fn tool_result(
    value: &mut Value,
    kind: Option<ToolResultContentKind>,
    reject_ambiguous: bool,
    visit: &mut Visitor<'_>,
) -> Result<(), RedactionError> {
    match result_kind(value, kind, reject_ambiguous)? {
        Some(ToolResultContentKind::Json) => json_values(value, None, visit),
        Some(ToolResultContentKind::ContentBlocks) => {
            write_surface::wire_text(value, Origin::of("tool_result"), &mut |text, context, _| {
                visit(text, context)
            })
        }
        None => Ok(()),
    }
}

fn encoded_tool_result(
    text: &mut String,
    kind: ToolResultContentKind,
    visit: &mut Visitor<'_>,
) -> Result<(), RedactionError> {
    if let Some(replaced) = encoded_tool_result_replacement(text, kind, visit)? {
        *text = replaced;
    }
    Ok(())
}

fn encoded_tool_result_replacement(
    text: &str,
    kind: ToolResultContentKind,
    visit: &mut Visitor<'_>,
) -> Result<Option<String>, RedactionError> {
    let mut value: Value =
        serde_json::from_str(text).map_err(|_| RedactionError::MalformedEncodedText)?;
    let mut changed = false;
    tool_result(&mut value, Some(kind), true, &mut |text, context| {
        let replaced = visit(text, context)?;
        changed |= matches!(replaced, Cow::Owned(_));
        Ok(replaced)
    })?;
    if changed {
        return serde_json::to_string(&value)
            .map(Some)
            .map_err(|_| RedactionError::SerializationFailed);
    }
    Ok(None)
}

// Both borrows expand from one field-selection definition. Collection never clones
// media, vendor metadata, opaque reasoning, or the request itself.
macro_rules! readable_surface {
    ($module:ident, $json:ident, $arguments:ident, $result:ident, $encoded:ident, $iter:ident, $get:ident, $values:ident, $slice:ident, $protocol_native:ident, $object_extensions:ident, $shared_text:path, $shared_encoded:path, $apply:path, $text_type:ty, $($qualifier:tt)*) => {
        mod $module {
            use super::*;
            fn json_values(value: & $($qualifier)* Value, context: Option<&str>, location: Origin<'_>, visit: &mut Visitor<'_>) -> Result<(), RedactionError> {
    super::$json(value, context, &mut |text, context| visit(text, context, location))
}
fn arguments_text(value: $text_type, location: Origin<'_>, visit: &mut Visitor<'_>) -> Result<(), RedactionError> {
    super::$arguments(value, &mut |text, context| visit(text, context, location.with_source("tool_arguments")))
}
fn tool_result(value: & $($qualifier)* Value, kind: Option<ToolResultContentKind>, reject: bool, location: Origin<'_>, visit: &mut Visitor<'_>) -> Result<(), RedactionError> {
    super::$result(value, kind, reject, &mut |text, context| visit(text, context, location.with_source("tool_result")))
}
fn encoded_tool_result(value: $text_type, kind: ToolResultContentKind, location: Origin<'_>, visit: &mut Visitor<'_>) -> Result<(), RedactionError> {
    super::$encoded(value, kind, &mut |text, context| visit(text, context, location.with_source("tool_result")))
}
            pub(super) type Visitor<'a> = dyn for<'text> FnMut(&'text str, Option<&str>, Origin<'_>) -> Result<Cow<'text, str>, RedactionError> + 'a;
fn apply(text: $text_type, context: Option<&str>, location: Origin<'_>, visit: &mut Visitor<'_>) -> Result<(), RedactionError> {
    $apply(text, context, location, visit)
}
fn protocol_native_item_fields(value: & $($qualifier)* Value, location: Origin<'_>, visit: &mut Visitor<'_>) -> Result<(), RedactionError> {
    let Value::Object(fields) = value else {
        return Ok(());
    };
    for (key, value) in fields {
        // Skip structural identifiers and opaque protected replay payloads;
        // every other rolling/native field on the item is model-visible text.
        if matches!(
            key.as_str(),
            "encrypted_content"
                | "signature"
                | "thought_signature"
                | "namespace"
                | "id"
                | "call_id"
                | "item_id"
                | "response_id"
                | "status"
                | "type"
                | "role"
                | "phase"
        ) {
            continue;
        }
        json_values(value, Some(key), location, visit)?;
    }
    Ok(())
}
pub(super) fn schema(value: & $($qualifier)* Value, location: Origin<'_>, visit: &mut Visitor<'_>) -> Result<(), RedactionError> {
    match value {
        Value::Object(values) => for (key, value) in values {
            match key.as_str() {
                "description" | "title" | "$comment" | "default" | "examples" | "example" | "const" | "enum" => json_values(value, Some(key), location, visit)?,
                "properties" | "patternProperties" | "$defs" | "definitions" | "dependentSchemas" => if let Value::Object(entries) = value { for entry in entries.$values() { schema(entry, location, visit)?; } },
                _ => if value.is_object() || value.is_array() { schema(value, location, visit)?; },
            }
        },
        Value::Array(values) => for value in values { schema(value, location, visit)?; },
        _ => {}
    }
    Ok(())
}


pub(super) fn wire_text(value: & $($qualifier)* Value, location: Origin<'_>, visit: &mut Visitor<'_>) -> Result<(), RedactionError> {
    match value {
        Value::Array(values) => for value in values { wire_text(value, location, visit)?; },
        Value::Object(values) => {
            let kind = values.get("type").and_then(Value::as_str).unwrap_or("");
            if matches!(kind, "image" | "image_url" | "input_image" | "audio" | "input_audio" | "video" | "file" | "input_file" | "redacted_thinking" | "compaction" | "compaction_trigger") { return Ok(()); }
            let document = kind == "document";
            let search = kind == "search_result";
            let embedded_resource = kind == "resource";
            let tool_input = matches!(kind, "tool_use" | "server_tool_use");
            let location = if tool_input { location.with_source("tool_arguments") } else if matches!(kind, "tool_result" | "server_tool_result" | "codeExecutionResult") { location.with_source("tool_result") } else { match values.get("role").and_then(Value::as_str) { Some("user") => location.with_source("user_message"), Some("tool") => location.with_source("tool_result"), Some("assistant" | "system" | "developer") => location.with_source("system_or_history"), _ => location } };
            if search && let Some(Value::String(source)) = values.$get("source") { apply(source, None, location, visit)?; }
            if document && let Some(source) = values.$get("source") {
                match source.get("type").and_then(Value::as_str) {
                    Some("text" | "plain_text") => if let Some(Value::String(data)) = source.$get("data") { apply(data, None, location, visit)?; },
                    Some("content" | "blocks") => if let Some(content) = source.$get("content") { wire_text(content, location, visit)?; },
                    _ => {}
                }
            }
            for (key, value) in values {
                match key.as_str() {
                    "text" | "refusal" | "thinking" | "reasoning_content" | "url" | "cited_text" | "title" | "description" | "code" | "stdout" | "stderr" | "query" | "queries" | "prompt" => json_values(value, Some(key), location, visit)?,
                    "arguments" | "partial_json" => if let Value::String(arguments) = value { arguments_text(arguments, location, visit)?; } else { json_values(value, None, location.with_source("tool_arguments"), visit)?; },
                    "input" if tool_input => json_values(value, None, location, visit)?,
                    "input" | "output" | "variables" | "json" => json_values(value, None, location, visit)?,
                    "functionCall" => if let Some(arguments) = value.$get("args") { json_values(arguments, None, location.with_source("tool_arguments"), visit)?; },
                    "functionResponse" => if let Some(result) = value.$get("response") { json_values(result, None, location.with_source("tool_result"), visit)?; },
                    "resource" if embedded_resource => if let Some(Value::String(text)) = value.$get("text") { apply(text, None, location, visit)?; },
                    "format" | "json_schema" | "parts" | "part" | "item" | "content_block" | "message" | "functionDeclarations" | "executableCode" | "codeExecutionResult" | "citations" | "annotation" | "error" => wire_text(value, location, visit)?,
                    "content" | "summary" | "results" | "context" | "delta" => if let Value::String(text) = value { apply(text, Some(key), location, visit)?; } else { wire_text(value, location, visit)?; },
                    "schema" | "parameters" | "input_schema" | "responseSchema" | "responseJsonSchema" => schema(value, location, visit)?,
                    "input_examples" => json_values(value, None, location, visit)?,
                    _ => {}
                }
            }
        },
        Value::String(text) => apply(text, None, location, visit)?,
        _ => {}
    }
    Ok(())
}


pub(super) fn blocks(blocks: & $($qualifier)* [ContentBlock], reject_ambiguous: bool, location: Origin<'_>, visit: &mut Visitor<'_>) -> Result<(), RedactionError> {
    for block in blocks {
        match block {
            ContentBlock::AgentMessage(message) => for part in message.content.$iter() {
                if let stravia_runtime_contract::protocol::ir::AgentMessagePart::Text(text) = part {
                    apply(text, None, location, visit)?;
                }
            },
            ContentBlock::Text { text, .. } => $shared_text(text, None, location, visit)?,
            ContentBlock::Thinking { thinking, .. } => apply(thinking, None, location, visit)?,
            ContentBlock::Reasoning { summary, content, .. } => for text in summary.$iter().chain(content) { apply(text, None, location, visit)?; },
            ContentBlock::ToolUse { id, input, .. } | ContentBlock::ServerToolUse { id, input, .. } => json_values(input, None, location.with_tool("tool_arguments", id), visit)?,
            ContentBlock::ToolResult { tool_use_id, content, content_kind, .. } | ContentBlock::ServerToolResult { tool_use_id, content, content_kind, .. } => tool_result(content, *content_kind, reject_ambiguous, location.with_tool("tool_result", tool_use_id), visit)?,
            ContentBlock::Document { source, title, context, .. } => {
                for text in title.$iter().chain(context) { apply(text, None, location, visit)?; }
                match source { DocumentSource::PlainText { data } => apply(data, None, location, visit)?, DocumentSource::Blocks { content } => self::blocks(content, reject_ambiguous, location, visit)?, _ => {} }
            }
            ContentBlock::SearchResult { content, title, source, .. } => { apply(title, None, location, visit)?; apply(source, None, location, visit)?; self::blocks(content, reject_ambiguous, location, visit)?; }
            ContentBlock::Citation { cited_text, .. } => apply(cited_text, None, location, visit)?,
            ContentBlock::ExecutableCode { code, .. } => apply(code, None, location, visit)?,
            ContentBlock::CodeExecutionResult { stdout, stderr, .. } => { let location = location.with_source("tool_result"); apply(stdout, None, location, visit)?; apply(stderr, None, location, visit)?; }
            ContentBlock::Refusal { refusal } => apply(refusal, None, location, visit)?,
            ContentBlock::PlatformToolActivity(activity) => {
                apply(& $($qualifier)* activity.title, None, location, visit)?;
                if let Some(query) = & $($qualifier)* activity.query {
                    apply(query, None, location, visit)?;
                }
                if let Some(url) = & $($qualifier)* activity.url {
                    apply(url, None, location, visit)?;
                }
                for step in activity.steps.$iter() {
                    apply(& $($qualifier)* step.phase, None, location, visit)?;
                    if let Some(message) = & $($qualifier)* step.message {
                        apply(message, None, location, visit)?;
                    }
                }
                if let Some(result) = & $($qualifier)* activity.result {
                    match result {
                        stravia_runtime_contract::protocol::ir::PlatformToolActivityResult::Summary { summary } => {
                            apply(summary, None, location, visit)?;
                        }
                        stravia_runtime_contract::protocol::ir::PlatformToolActivityResult::WebSearch { query, sources, .. } => {
                            apply(query, None, location, visit)?;
                            for source in sources.$iter() {
                                apply(& $($qualifier)* source.url, None, location, visit)?;
                                if let Some(title) = & $($qualifier)* source.title {
                                    apply(title, None, location, visit)?;
                                }
                                if let Some(page_age) = & $($qualifier)* source.page_age {
                                    apply(page_age, None, location, visit)?;
                                }
                            }
                        }
                        stravia_runtime_contract::protocol::ir::PlatformToolActivityResult::WebFetch { url, title, summary, .. } => {
                            apply(url, None, location, visit)?;
                            if let Some(title) = title {
                                apply(title, None, location, visit)?;
                            }
                            if let Some(summary) = summary {
                                apply(summary, None, location, visit)?;
                            }
                        }
                    }
                }
            }
            ContentBlock::ToolSearchCall { raw } | ContentBlock::ToolSearchOutput { raw } => json_values(raw, None, location, visit)?,
            ContentBlock::Unknown { raw } => wire_text(raw, location, visit)?,
            ContentBlock::Image { .. } | ContentBlock::Audio { .. } | ContentBlock::File { .. } | ContentBlock::Video { .. } | ContentBlock::RedactedThinking { .. } | ContentBlock::Compaction { .. } | ContentBlock::CompactionTrigger {} | ContentBlock::ConfigurationUpdate(_) | ContentBlock::ContainerUpload { .. } => {}
        }
    }
    Ok(())
}


pub(super) fn item_text(item: & $($qualifier)* AiItem, reject_ambiguous: bool, location: Origin<'_>, visit: &mut Visitor<'_>) -> Result<(), RedactionError> {
    let location = match item.role {
        stravia_runtime_contract::protocol::ir::Role::User => location.with_source("user_message"),
        stravia_runtime_contract::protocol::ir::Role::Tool => location.with_tool_if_known("tool_result", item.tool_call_id.as_deref()),
        _ => location.with_source("system_or_history"),
    };
    let encoded_kind = if item.role == stravia_runtime_contract::protocol::ir::Role::Tool {
        item.meta.as_ref().and_then(|meta| meta.get(TOOL_RESULT_CONTENT_KIND_META))
        .map(|kind| serde_json::from_value::<ToolResultContentKind>(kind.clone()).map_err(|_| RedactionError::InvalidToolResultContentKind))
        .transpose()?
    } else { None };
    match & $($qualifier)* item.content {
        MessageContent::Text(text) if item.role == stravia_runtime_contract::protocol::ir::Role::Tool => match encoded_kind {
            Some(ToolResultContentKind::ContentBlocks) => $shared_encoded(text, ToolResultContentKind::ContentBlocks, location, visit)?,
            Some(ToolResultContentKind::Json) => $shared_text(text, None, location, visit)?,
            None if encoded_compound_array(text) => if reject_ambiguous { return Err(RedactionError::AmbiguousToolResult); },
            None => $shared_text(text, None, location, visit)?,
        },
        MessageContent::Text(text) => $shared_text(text, None, location, visit)?,
        MessageContent::Blocks(content) if item.role == stravia_runtime_contract::protocol::ir::Role::Tool => for block in content {
            if let (Some(kind), ContentBlock::ToolResult { content: Value::String(text), .. }
                | ContentBlock::ServerToolResult { content: Value::String(text), .. }) = (encoded_kind, & $($qualifier)* *block) {
                match kind {
                    ToolResultContentKind::ContentBlocks => encoded_tool_result(text, kind, location, visit)?,
                    ToolResultContentKind::Json => apply(text, None, location, visit)?,
                }
            } else if let ContentBlock::Unknown { raw } = block {
                if content_result_type(raw.get("type").and_then(Value::as_str)) {
                    if reject_ambiguous { return Err(RedactionError::AmbiguousToolResult); }
                    continue;
                }
                tool_result(raw, None, reject_ambiguous, location, visit)?;
            }
            else { blocks(std::slice::$slice(block), reject_ambiguous, location, visit)?; }
        },
        MessageContent::Blocks(content) => blocks(content, reject_ambiguous, location, visit)?,
    }
    if let Some(calls) = & $($qualifier)* item.tool_calls {
        for call in calls {
            let call_origin = location.with_tool("tool_arguments", &call.id);
            if call.format.is_plain_text() {
                apply(& $($qualifier)* call.arguments, None, call_origin, visit)?;
            } else {
                arguments_text(& $($qualifier)* call.arguments, call_origin, visit)?;
            }
        }
    }
    if let Some(meta) = & $($qualifier)* item.meta {
        if let Some(native) = meta.$protocol_native() {
            for (key, value) in & $($qualifier)* native.fields {
                match key.as_str() {
                    stravia_runtime_contract::protocol::ir::OPEN_RESPONSES_ITEM_FIELDS_META => {
                        protocol_native_item_fields(value, location, visit)?;
                    }
                    stravia_runtime_contract::protocol::ir::OPEN_RESPONSES_CONTENT_META
                    | stravia_runtime_contract::protocol::ir::OPEN_RESPONSES_ITEM_META => {
                        wire_text(value, location, visit)?;
                    }
                    _ => {}
                }
            }
        }
        if let Some(extensions) = meta.$object_extensions() {
            for (key, value) in extensions {
                match key.as_str() {
                    "reasoning_content" | "reasoning" | "reasoning_text" | "refusal" => {
                        if let Value::String(text) = value {
                            apply(text, Some(key), location, visit)?;
                        }
                    }
                    "reasoning_details" => {
                        wire_text(value, location, visit)?;
                    }
                    _ => {}
                }
            }
        }
    }
    Ok(())
}


pub(super) fn request(request: & $($qualifier)* AiRequest, reject_ambiguous: bool, location: Origin<'_>, visit: &mut Visitor<'_>) -> Result<(), RedactionError> {
    // 本次提交的内容是最后一条 Assistant 之后的条目（新用户消息或工具结果）；更早的是客户端重放的历史。
    // 末尾若只剩 Assistant（预填），其前的条目才是本次输入，故边界在最后一条非 Assistant 条目之前找。
    let history_end = request.items.iter().rposition(|item| item.role != stravia_runtime_contract::protocol::ir::Role::Assistant)
        .and_then(|end| request.items[..end].iter().rposition(|item| item.role == stravia_runtime_contract::protocol::ir::Role::Assistant))
        .map(|boundary| boundary + 1);
    // 指令、工具定义、元数据和供应商整请求副本每轮都会重发，无法单独判定新旧：有历史就一律不算新输入。
    let location = location.with_fresh(history_end.is_none());
    if let Some(text) = & $($qualifier)* request.instructions { apply(text, None, location.with_source("system_or_history"), visit)?; }
    // 只有请求窗口内最后一条 User 条目才是本次输入；其余 User 条目是客户端重放的历史。
    let latest_input = request.items.iter().rposition(|item| item.role == stravia_runtime_contract::protocol::ir::Role::User);
    for (index, item) in (& $($qualifier)* request.items).into_iter().enumerate() {
        let origin = location.with_latest_input(Some(index) == latest_input).with_fresh(index >= history_end.unwrap_or(0));
        item_text(item, reject_ambiguous, origin, visit)?;
    }
    if let Some(tools) = & $($qualifier)* request.tools { for tool in tools { function_tool(tool, location, visit)?; } }
    if let Some(ResponseFormat::JsonSchema { schema: value, description, .. }) = & $($qualifier)* request.response_format {
        schema(value, location, visit)?;
        if let Some(description) = description { apply(description, None, location, visit)?; }
    }
    // 旧快照和原生选项都可能被发送，统一按载体分类，跳过不透明的供应商元数据。
    let ingress = request.meta.vendor.ingress.$iter().filter_map(|(key, value)| {
        IngressCarrier::from_key(key).map(|carrier| (carrier, value))
    });
    let context = request.provider_options.anthropic.$iter()
        .flat_map(|options| options.context_edits.$iter())
        .map(|value| (IngressCarrier::AnthropicContextEdits, value));
    for (carrier, value) in ingress.chain(context) {
        match carrier {
            IngressCarrier::AnthropicSystem | IngressCarrier::GoogleSystemInstruction =>
                wire_text(value, location.with_source("system_or_history"), visit)?,
            // context_management 整体透传，不能只按 wire_text 的已知正文键扫描。
            IngressCarrier::AnthropicContextEdits => json_values(value, None, location, visit)?,
            IngressCarrier::AnthropicMessages | IngressCarrier::GoogleGenerationConfig
            | IngressCarrier::Prediction | IngressCarrier::ResponseFormat => wire_text(value, location, visit)?,
        }
    }
    if let Some(metadata) = & $($qualifier)* request.parameters.metadata {
        for (key, text) in metadata { apply(text, Some(key), location, visit)?; }
    }
    for tool in & $($qualifier)* request.parameters.native_tools {
        match tool {
            NativeTool::ToolSearch(tool) => {
                if let Some(text) = & $($qualifier)* tool.description { apply(text, None, location, visit)?; }
                if let Some(parameters) = & $($qualifier)* tool.parameters { schema(parameters, location, visit)?; }
            }
            NativeTool::Custom(tool) => custom_tool(tool, location, visit)?,
            NativeTool::Namespace(namespace) => {
                if let Some(text) = & $($qualifier)* namespace.description { apply(text, None, location, visit)?; }
                for member in & $($qualifier)* namespace.tools {
                    match member {
                        NamespaceMember::Function(tool) => function_tool(tool, location, visit)?,
                        NamespaceMember::Custom(tool) => custom_tool(tool, location, visit)?,
                    }
                }
            }
            NativeTool::WebSearch(_) | NativeTool::CodeExecution(_) | NativeTool::ImageGeneration(_) => {}
        }
    }
    Ok(())
}

fn function_tool(tool: & $($qualifier)* ToolSpec, location: Origin<'_>, visit: &mut Visitor<'_>) -> Result<(), RedactionError> {
    if let Some(text) = & $($qualifier)* tool.description { apply(text, None, location, visit)?; }
    schema(& $($qualifier)* tool.parameters, location, visit)
}

fn custom_tool(tool: & $($qualifier)* CustomTool, location: Origin<'_>, visit: &mut Visitor<'_>) -> Result<(), RedactionError> {
    if let Some(text) = & $($qualifier)* tool.description { apply(text, None, location, visit)?; }
    if let Some(grammar) = & $($qualifier)* tool.grammar { apply(& $($qualifier)* grammar.definition, None, location, visit)?; }
    Ok(())
}

        }
    };
}

readable_surface!(
    read_surface,
    read_json_values,
    read_arguments,
    read_tool_result,
    read_encoded_tool_result,
    iter,
    get,
    values,
    from_ref,
    protocol_native,
    object_extensions,
    read_shared,
    read_shared_encoded,
    apply_read,
    &str,
);
readable_surface!(
    write_surface,
    json_values,
    arguments_text,
    tool_result,
    encoded_tool_result,
    iter_mut,
    get_mut,
    values_mut,
    from_mut,
    protocol_native_mut,
    object_extensions_mut,
    write_shared,
    write_shared_encoded,
    apply_write,
    &mut String,
    mut
);

fn apply_read(
    text: &str,
    context: Option<&str>,
    location: Origin<'_>,
    visit: &mut read_surface::Visitor<'_>,
) -> Result<(), RedactionError> {
    visit(text, context, location)?;
    Ok(())
}

fn apply_write(
    text: &mut String,
    context: Option<&str>,
    location: Origin<'_>,
    visit: &mut write_surface::Visitor<'_>,
) -> Result<(), RedactionError> {
    if let Cow::Owned(replaced) = visit(text, context, location)? {
        *text = replaced;
    }
    Ok(())
}

fn read_shared(
    text: &std::sync::Arc<String>,
    context: Option<&str>,
    location: Origin<'_>,
    visit: &mut read_surface::Visitor<'_>,
) -> Result<(), RedactionError> {
    apply_read(text, context, location, visit)
}

fn write_shared(
    text: &mut std::sync::Arc<String>,
    context: Option<&str>,
    location: Origin<'_>,
    visit: &mut write_surface::Visitor<'_>,
) -> Result<(), RedactionError> {
    if let Cow::Owned(replaced) = visit(text, context, location)? {
        set_shared(text, replaced);
    }
    Ok(())
}

fn set_shared(text: &mut std::sync::Arc<String>, replaced: String) {
    if let Some(text) = std::sync::Arc::get_mut(text) {
        *text = replaced;
    } else {
        *text = std::sync::Arc::new(replaced);
    }
}

fn read_shared_encoded(
    text: &std::sync::Arc<String>,
    kind: ToolResultContentKind,
    location: Origin<'_>,
    visit: &mut read_surface::Visitor<'_>,
) -> Result<(), RedactionError> {
    read_encoded_tool_result(text, kind, &mut |text, context| {
        visit(text, context, location.with_source("tool_result"))
    })
}

fn write_shared_encoded(
    text: &mut std::sync::Arc<String>,
    kind: ToolResultContentKind,
    location: Origin<'_>,
    visit: &mut write_surface::Visitor<'_>,
) -> Result<(), RedactionError> {
    if let Some(replaced) = encoded_tool_result_replacement(text, kind, &mut |text, context| {
        visit(text, context, location.with_source("tool_result"))
    })? {
        set_shared(text, replaced);
    }
    Ok(())
}

type ReadVisitor<'a> =
    dyn for<'text> FnMut(&'text str, Option<&str>) -> Result<Cow<'text, str>, RedactionError> + 'a;

fn append_context(
    output: &mut String,
    text: &str,
    context: Option<&str>,
) -> Result<(), RedactionError> {
    if let Some(key) = context {
        output.push_str(
            &serde_json::to_string(key).map_err(|_| RedactionError::SerializationFailed)?,
        );
        output.push_str(" = ");
    }
    output.push_str(text);
    output.push('\n');
    Ok(())
}

fn decoded_json(
    value: &Value,
    context: Option<&str>,
    output: &mut String,
) -> Result<(), RedactionError> {
    match value {
        Value::String(text) => append_context(output, text, context)?,
        Value::Array(values) => {
            for value in values {
                decoded_json(value, context, output)?;
            }
        }
        Value::Object(values) => {
            for (key, value) in values {
                // Always emit the decoded key unconditionally: `append_context`
                // below serializes the key as JSON-escaped context when the value
                // is a string, which would hide secrets containing `"`, `\`, or
                // `\n` (such as multi-line PEM private keys) from detection.
                append_context(output, key, None)?;
                decoded_json(value, Some(key), output)?;
            }
        }
        _ => {}
    }
    Ok(())
}

/// One input per JSON tree keeps sibling credentials together for composite rules.
/// Values remain decoded, so a detected secret is exactly the string later replaced.
fn read_json_values(
    value: &Value,
    context: Option<&str>,
    visit: &mut ReadVisitor<'_>,
) -> Result<(), RedactionError> {
    if let Value::String(text) = value {
        return visit(text, context).map(|_| ());
    }
    let mut readable = String::new();
    decoded_json(value, context, &mut readable)?;
    if !readable.is_empty() {
        visit(&readable, None)?;
    }
    Ok(())
}

fn read_arguments(arguments: &str, visit: &mut ReadVisitor<'_>) -> Result<(), RedactionError> {
    if arguments.is_empty() {
        return Ok(());
    }
    let Ok(value) = serde_json::from_str::<Value>(arguments) else {
        // 检测必须完整覆盖：合法 JSON token 按 RFC 8259 解码；含非 `\u` 非法转义的
        // token 走双视图（保留/剥离反斜杠）扫描，损坏 `\uXXXX` 与控制字符一律 fail-closed。
        let (tokens, unterminated_from) = closed_string_tokens(arguments);
        let mut readable = String::new();
        let mut last = 0;
        for (start, end, decoded) in tokens {
            readable.push_str(&arguments[last..start]);
            if let Some(decoded) = decoded {
                readable.push_str(&decoded);
            } else {
                let lenient = decode_json_string_lenient(&arguments[start + 1..end - 1], true)?;
                readable.push_str(&lenient.view_keep);
                if let Some(view_drop) = lenient.view_drop {
                    readable.push('\n');
                    readable.push_str(&view_drop);
                }
            }
            last = end;
        }
        if let Some(open) = unterminated_from {
            readable.push_str(&arguments[last..open]);
            let content = &arguments[open + 1..];
            let lenient = decode_json_string_lenient(content, false)?;
            readable.push_str(&lenient.view_keep);
            if let Some(view_drop) = lenient.view_drop {
                readable.push('\n');
                readable.push_str(&view_drop);
            }
        } else {
            readable.push_str(&arguments[last..]);
        }
        return visit(&readable, None).map(|_| ());
    };
    read_json_values(&value, None, visit)
}

fn read_tool_result(
    value: &Value,
    kind: Option<ToolResultContentKind>,
    reject_ambiguous: bool,
    visit: &mut ReadVisitor<'_>,
) -> Result<(), RedactionError> {
    let mut readable = String::new();
    match result_kind(value, kind, reject_ambiguous)? {
        Some(ToolResultContentKind::Json) => {
            read_json_values(value, None, &mut |text, context| {
                append_context(&mut readable, text, context)?;
                Ok(Cow::Borrowed(text))
            })?
        }
        Some(ToolResultContentKind::ContentBlocks) => {
            read_surface::wire_text(value, Origin::of("tool_result"), &mut |text, context, _| {
                append_context(&mut readable, text, context)?;
                Ok(Cow::Borrowed(text))
            })?
        }
        None => {}
    }
    if !readable.is_empty() {
        visit(&readable, None)?;
    }
    Ok(())
}

fn read_encoded_tool_result(
    text: &str,
    kind: ToolResultContentKind,
    visit: &mut ReadVisitor<'_>,
) -> Result<(), RedactionError> {
    let value: Value =
        serde_json::from_str(text).map_err(|_| RedactionError::MalformedEncodedText)?;
    read_tool_result(&value, Some(kind), true, visit)
}

/// 检测与引用核对读到的全部文本，顺序与 [`request_text_origins`] 一致。
pub fn request_texts(
    value: &AiRequest,
    reject_ambiguous: bool,
) -> Result<Vec<String>, RedactionError> {
    collect_texts(value, reject_ambiguous, None)
}

/// 同 [`request_texts`]，并按同样的下标返回每段文本的来源；只有需要定位命中时才付出复制工具 ID 的代价。
pub fn request_text_origins(
    value: &AiRequest,
    reject_ambiguous: bool,
) -> Result<(Vec<String>, Vec<TextOrigin>), RedactionError> {
    let mut origins = Vec::new();
    let texts = collect_texts(value, reject_ambiguous, Some(&mut origins))?;
    Ok((texts, origins))
}

fn collect_texts(
    value: &AiRequest,
    reject_ambiguous: bool,
    mut origins: Option<&mut Vec<TextOrigin>>,
) -> Result<Vec<String>, RedactionError> {
    let mut texts = Vec::new();
    read_surface::request(
        value,
        reject_ambiguous,
        Origin::of("other_text"),
        &mut |text, context, origin| {
            if let Some(origins) = origins.as_deref_mut() {
                origins.push(origin.to_owned());
            }
            if let Some(key) = context {
                let mut readable = String::new();
                append_context(&mut readable, text, Some(key))?;
                texts.push(readable);
            } else {
                texts.push(text.to_owned());
            }
            Ok(Cow::Borrowed(text))
        },
    )?;
    Ok(texts)
}

/// 出站改写的结果。
#[derive(Debug, PartialEq, Eq)]
pub(super) struct Redacted {
    /// 请求里被替换过的全部引用。
    pub references: Vec<String>,
    /// 每个引用在哪些本次新提交的位置被替换；客户端重放的历史不在其中。
    pub placements: BTreeMap<String, BTreeSet<TextOrigin>>,
}

/// `include` 决定哪些映射参与出站替换；其余映射只用于核对与还原。
pub fn redact_request(
    value: &mut AiRequest,
    mappings: &[Mapping],
    include: impl Fn(&Mapping) -> bool,
) -> Result<Redacted, RedactionError> {
    let candidates = Candidates::outbound(mappings, include);
    let mut used = BTreeSet::new();
    let mut placements: BTreeMap<String, BTreeSet<TextOrigin>> = BTreeMap::new();
    write_surface::request(
        value,
        true,
        Origin::of("other_text"),
        &mut |text, _, origin| {
            let mut here = BTreeSet::new();
            let replaced = replace(text, &candidates, &mut here);
            if origin.fresh {
                for reference in &here {
                    placements
                        .entry(reference.clone())
                        .or_default()
                        .insert(origin.to_owned());
                }
            }
            used.extend(here);
            Ok(replaced)
        },
    )?;
    // 原生编码器会原样发送路由身份。非 sealed 消息的身份字段不能被替换，
    // 命中已有映射时直接拒绝，避免 projection_header 的降级投影造成不对称。
    let mut routing_used = BTreeSet::new();
    for item in &value.items {
        if let Some(message) = item.agent_message_ref()
            && !message.is_sealed()
        {
            for value in [message.author.as_deref(), message.recipient.as_deref()]
                .into_iter()
                .flatten()
            {
                if matches!(
                    replace(value, &candidates, &mut routing_used),
                    Cow::Owned(_)
                ) {
                    return Err(RedactionError::UnredactableAgentRoutingHeader);
                }
            }
        }
    }
    // 使用正文改写后的实际降级头和同一组出站映射，包括本轮新检出的秘密。
    if mappings
        .iter()
        .any(|mapping| used.contains(&mapping.reference) && !active(mapping))
    {
        return Err(RedactionError::InvalidText);
    }
    Ok(Redacted {
        references: used.into_iter().collect(),
        placements,
    })
}

// 还原与出站保护共用同一遍历：转义损坏区域对引用同样不可判定（引用也可能
// 被上游 unicode 转义后藏入），故所有方向统一 fail-closed。
pub(super) fn restore_item(
    item: &mut AiItem,
    mappings: &[Mapping],
    used: &mut BTreeSet<String>,
) -> Result<(), RedactionError> {
    let candidates = Candidates::restoring(mappings);
    write_surface::item_text(item, false, Origin::of("other_text"), &mut |text, _, _| {
        Ok(replace(text, &candidates, used))
    })
}

pub(super) fn restore_arguments(
    arguments: &mut String,
    mappings: &[Mapping],
    used: &mut BTreeSet<String>,
) -> Result<(), RedactionError> {
    let candidates = Candidates::restoring(mappings);
    arguments_text(arguments, &mut |text, _| {
        Ok(replace(text, &candidates, used))
    })
}

fn restore_unknown_json(
    value: &mut Value,
    mappings: &[Mapping],
    used: &mut BTreeSet<String>,
) -> Result<bool, RedactionError> {
    let mut changed = false;
    let candidates = Candidates::restoring(mappings);
    write_surface::wire_text(value, Origin::of("other_text"), &mut |text, _, _| {
        let replaced = replace(text, &candidates, used);
        changed |= matches!(replaced, Cow::Owned(_));
        Ok(replaced)
    })?;
    Ok(changed)
}

pub(super) fn restore_unknown(
    raw: &mut String,
    mappings: &[Mapping],
    used: &mut BTreeSet<String>,
) -> Result<bool, RedactionError> {
    // Return whether the accumulator considers this a new canonical item.
    if let Ok(mut value) = serde_json::from_str::<Value>(raw) {
        if let Some(event) = value.get_mut("__open_responses_event") {
            if restore_unknown_json(event, mappings, used)? {
                *raw = serde_json::to_string(&value)
                    .map_err(|_| RedactionError::SerializationFailed)?;
            }
            return Ok(false);
        }
        // Gemini emits response metadata between text deltas. Like the stream
        // accumulator, keep it outside canonical item boundaries: flushing here
        // would expose an unfinished reference instead of restoring its next delta.
        let response_metadata = value
            .get("__google_response_metadata")
            .is_some_and(Value::is_object);
        if restore_unknown_json(&mut value, mappings, used)? {
            *raw =
                serde_json::to_string(&value).map_err(|_| RedactionError::SerializationFailed)?;
        }
        return Ok(!response_metadata);
    }

    // Non-JSON-root SSE frames (Anthropic `event: ...\ndata: <json>` including
    // multi-line `data:` blocks, and Cohere/Gateway/CommandCode `<event>: <json>`):
    // restore the embedded JSON payload with proper JSON escaping so quotes or
    // newlines in restored secrets cannot corrupt the wire frame; fall back to
    // plain-text restore otherwise.
    if restore_sse_data_block(raw, mappings, used)? {
        return Ok(false);
    }
    if let Some((prefix, payload)) = raw.split_once(": ")
        && let Ok(mut value) = serde_json::from_str::<Value>(payload)
    {
        if restore_unknown_json(&mut value, mappings, used)? {
            let encoded =
                serde_json::to_string(&value).map_err(|_| RedactionError::SerializationFailed)?;
            *raw = format!("{prefix}: {encoded}");
        }
        return Ok(false);
    }

    restore_plain_text(raw, mappings, used);
    Ok(false)
}

fn restore_sse_data_block(
    raw: &mut String,
    mappings: &[Mapping],
    used: &mut BTreeSet<String>,
) -> Result<bool, RedactionError> {
    let mut block_start: Option<usize> = None;
    let mut block_end: usize = 0;
    let mut payload = String::new();
    let mut offset = 0;
    for segment in raw.split_inclusive('\n') {
        let line = segment.strip_suffix('\n').unwrap_or(segment);
        let line = line.strip_suffix('\r').unwrap_or(line);
        if let Some(data) = line
            .strip_prefix("data: ")
            .or_else(|| line.strip_prefix("data:"))
        {
            if block_start.is_none() {
                block_start = Some(offset);
            } else {
                payload.push('\n');
            }
            payload.push_str(data);
            block_end = offset + segment.len();
        } else if block_start.is_some() {
            break;
        }
        offset += segment.len();
    }
    let Some(start) = block_start else {
        return Ok(false);
    };
    let Ok(mut value) = serde_json::from_str::<Value>(&payload) else {
        return Ok(false);
    };
    if restore_unknown_json(&mut value, mappings, used)? {
        let encoded =
            serde_json::to_string(&value).map_err(|_| RedactionError::SerializationFailed)?;
        let trailing_nl = if raw[start..block_end].ends_with("\r\n") {
            "\r\n"
        } else if raw[start..block_end].ends_with('\n') {
            "\n"
        } else {
            ""
        };
        raw.replace_range(start..block_end, &format!("data: {encoded}{trailing_nl}"));
    }
    Ok(true)
}

pub(super) fn restore_plain_text(
    text: &mut String,
    mappings: &[Mapping],
    used: &mut BTreeSet<String>,
) {
    let candidates = Candidates::restoring(mappings);
    if let Cow::Owned(replaced) = replace(text, &candidates, used) {
        *text = replaced;
    }
}

pub(super) fn restore_activity_result(
    result: &mut stravia_runtime_contract::protocol::ir::PlatformToolActivityResult,
    mappings: &[Mapping],
    used: &mut BTreeSet<String>,
) {
    let candidates = Candidates::restoring(mappings);
    let mut restore_one = |text: &mut String| {
        if let Cow::Owned(replaced) = replace(text, &candidates, used) {
            *text = replaced;
        }
    };
    match result {
        stravia_runtime_contract::protocol::ir::PlatformToolActivityResult::Summary { summary } => {
            restore_one(summary);
        }
        stravia_runtime_contract::protocol::ir::PlatformToolActivityResult::WebSearch {
            query,
            sources,
            ..
        } => {
            restore_one(query);
            for source in sources {
                restore_one(&mut source.url);
                if let Some(title) = &mut source.title {
                    restore_one(title);
                }
                if let Some(page_age) = &mut source.page_age {
                    restore_one(page_age);
                }
            }
        }
        stravia_runtime_contract::protocol::ir::PlatformToolActivityResult::WebFetch {
            url,
            title,
            summary,
            ..
        } => {
            restore_one(url);
            if let Some(title) = title {
                restore_one(title);
            }
            if let Some(summary) = summary {
                restore_one(summary);
            }
        }
    }
}

pub(super) fn restore_compaction(
    value: &mut stravia_runtime_contract::protocol::ir::NativeCompactionResponse,
    mappings: &[Mapping],
) -> Result<Vec<String>, RedactionError> {
    let mut used = BTreeSet::new();
    for item in &mut value.items {
        restore_item(item, mappings, &mut used)?;
    }
    let candidates = Candidates::restoring(mappings);
    if let Some(output) = value.wire.get_mut("output").and_then(Value::as_array_mut) {
        for item in output {
            write_surface::wire_text(item, Origin::of("other_text"), &mut |text, _, _| {
                Ok(replace(text, &candidates, &mut used))
            })?;
        }
    }
    Ok(used.into_iter().collect())
}

/// 还原模型响应的结果。
pub(super) struct Restored {
    /// 响应里被还原过的全部引用。
    pub references: Vec<String>,
    /// 工具调用 ID 到该调用参数里被还原的引用。
    pub tool_calls: BTreeMap<String, BTreeSet<String>>,
}

pub(super) fn restore_response(
    value: &mut AiResponse,
    mappings: &[Mapping],
) -> Result<Restored, RedactionError> {
    let mut used = BTreeSet::new();
    let mut tool_calls: BTreeMap<String, BTreeSet<String>> = BTreeMap::new();
    let candidates = Candidates::restoring(mappings);
    for item in &mut value.items {
        write_surface::item_text(
            item,
            false,
            Origin::of("other_text"),
            &mut |text, _, origin| {
                let mut here = BTreeSet::new();
                let restored = replace(text, &candidates, &mut here);
                if let (Some(id), "tool_arguments") = (origin.tool_id, origin.source) {
                    tool_calls
                        .entry(id.to_owned())
                        .or_default()
                        .extend(here.iter().cloned());
                }
                used.extend(here);
                Ok(restored)
            },
        )?;
    }
    Ok(Restored {
        references: used.into_iter().collect(),
        tool_calls,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::marker::{
        LEGACY_IDENTIFIER_LEN as IDENTIFIER_LEN, LEGACY_PREFIX as PREFIX, LEGACY_SUFFIX as SUFFIX,
    };
    use std::sync::atomic::{AtomicUsize, Ordering};
    use stravia_runtime_contract::Principal;
    use stravia_runtime_contract::hook::{ContextCompleteness, ContextSnapshot};

    fn redact_all(value: &mut AiRequest, mappings: &[Mapping]) -> Result<Redacted, RedactionError> {
        redact_request(value, mappings, |_| true)
    }

    fn mapping_of(secret: &str, fill: char) -> Mapping {
        Mapping {
            reference: format!(
                "{PREFIX}{}{SUFFIX}",
                fill.to_string().repeat(IDENTIFIER_LEN)
            ),
            secret: secret.into(),
            rule_ids: Default::default(),
            last_detected_at: 0,
        }
    }

    fn outbound(text: &str, mappings: &[Mapping]) -> String {
        replace(
            text,
            &Candidates::outbound(mappings, |_| true),
            &mut BTreeSet::new(),
        )
        .into_owned()
    }

    #[test]
    fn weak_secrets_only_match_at_word_boundaries() {
        let weak = mapping_of("pass", 'a');
        let input = "password bypass my_pass pass1 | pass, = pass \"pass\" 请使用pass登录";
        assert_eq!(
            outbound(input, std::slice::from_ref(&weak)),
            format!(
                "password bypass my_pass pass1 | {r}, = {r} \"{r}\" 请使用{r}登录",
                r = weak.reference
            )
        );
    }

    #[test]
    fn strong_secrets_match_anywhere_including_next_to_word_characters() {
        let strong = mapping_of("sk-proj-Qz8Xv2Lm9Tt4Rb7Hs1", 'b');
        assert!(!strength::is_weak(&strong.secret));
        // 字面量 `\n` 之后紧跟秘密：前一个字符是单词字符 `n`，强秘密仍须替换。
        let input = format!("log\\n{0} and x{0}y", strong.secret);
        assert_eq!(
            outbound(&input, std::slice::from_ref(&strong)),
            format!("log\\n{0} and x{0}y", strong.reference)
        );
    }

    #[test]
    fn a_weak_match_rejected_at_its_boundary_falls_back_to_a_shorter_candidate() {
        // `foo bar x` 紧贴 `y`，在边界处被拒绝；同一位置更短的 `foo bar` 后面是空格，可以替换。
        let longer = mapping_of("foo bar x", 'c');
        let shorter = mapping_of("foo bar", 'd');
        assert!(strength::is_weak(&longer.secret) && strength::is_weak(&shorter.secret));
        let mappings = [longer, shorter.clone()];
        assert_eq!(
            outbound("foo bar xy", &mappings),
            format!("{} xy", shorter.reference)
        );
    }

    #[test]
    fn restoration_ignores_secret_strength() {
        let weak = mapping_of("pass", 'e');
        let input = format!("see {}word", weak.reference);
        let restored = replace(
            &input,
            &Candidates::restoring(std::slice::from_ref(&weak)),
            &mut BTreeSet::new(),
        );
        assert_eq!(restored, "see password");
    }

    #[test]
    fn outbound_replacement_skips_mappings_the_caller_excludes() {
        let kept = mapping_of("Q8n4Vk7sT2p9X5a3Lc6D0h1R", 'f');
        let excluded = mapping_of("Z7m3Bx5vN1c9Kd2Fq8Wr4Ty6", 'g');
        let all = [kept.clone(), excluded.clone()];
        let candidates = Candidates::outbound(&all, |m| m.secret != excluded.secret);
        let input = format!("{} {}", kept.secret, excluded.secret);
        assert_eq!(
            replace(&input, &candidates, &mut BTreeSet::new()),
            format!("{} {}", kept.reference, excluded.secret)
        );
    }

    #[test]
    fn replacements_keep_longest_matches_unicode_and_inserted_values_literal() {
        let first = Mapping {
            reference: format!("{PREFIX}{}{SUFFIX}", "a".repeat(IDENTIFIER_LEN)),
            secret: "密钥-long".into(),
            rule_ids: Default::default(),
            last_detected_at: 0,
        };
        let second = Mapping {
            reference: format!("{PREFIX}{}{SUFFIX}", "b".repeat(IDENTIFIER_LEN)),
            secret: "密钥".into(),
            rule_ids: Default::default(),
            last_detected_at: 0,
        };
        let mappings = [second, first];
        let mut used = BTreeSet::new();
        let input = "开始 密钥-long / 密钥 结束";
        assert_eq!(
            replace(input, &Candidates::outbound(&mappings, |_| true), &mut used),
            format!(
                "开始 {} / {} 结束",
                mappings[1].reference, mappings[0].reference
            ),
        );
        assert_eq!(used.len(), 2);
        let nested = [
            Mapping {
                secret: mappings[1].reference.clone(),
                ..mappings[0].clone()
            },
            mappings[1].clone(),
        ];
        assert_eq!(
            replace(
                &nested[0].reference,
                &Candidates::restoring(&nested),
                &mut BTreeSet::new()
            ),
            nested[1].reference,
        );
    }

    #[test]
    fn untouched_argument_spelling_survives_valid_and_malformed_json() {
        let mappings = [Mapping {
            reference: format!("{PREFIX}{}{SUFFIX}", "a".repeat(IDENTIFIER_LEN)),
            secret: "not-present".into(),
            rule_ids: Default::default(),
            last_detected_at: 0,
        }];
        for original in [
            " { \"key\" : \"前缀\\u003c-no-reference\", \"number\": 1.00e+02 } ",
            " { \"key\" : \"前缀\\u003c-no-reference\", bare-tail",
            " { \"key\" : \"前缀\\u003c-no-reference",
        ] {
            let mut arguments = original.to_owned();
            let mut used = BTreeSet::new();
            restore_arguments(&mut arguments, &mappings, &mut used).unwrap();
            assert_eq!(arguments, original);
            assert!(used.is_empty());
        }
    }

    #[test]
    fn outbound_replacement_preserves_reference_atoms_when_identifiers_are_known_secrets() {
        let identifier = "abcdefghijklmnopqrstuvwxyzab";
        let reference = format!("{PREFIX}{identifier}{SUFFIX}");
        let mapping = Mapping {
            reference: format!("{PREFIX}{}{SUFFIX}", "b".repeat(IDENTIFIER_LEN)),
            secret: identifier.into(),
            rule_ids: Default::default(),
            last_detected_at: 0,
        };
        let mut used = BTreeSet::new();
        let input = format!("{reference} {identifier}");
        let replaced = replace(
            &input,
            &Candidates::outbound(std::slice::from_ref(&mapping), |_| true),
            &mut used,
        );
        assert_eq!(replaced, format!("{reference} {}", mapping.reference));
        assert_eq!(used, BTreeSet::from([mapping.reference.clone()]));
        assert_eq!(
            replace(
                &replaced,
                &Candidates::restoring(std::slice::from_ref(&mapping)),
                &mut BTreeSet::new()
            ),
            format!("{reference} {identifier}")
        );
    }

    #[test]
    fn encoded_tool_media_stays_opaque_after_context_rebuilds() {
        let mapping = Mapping {
            reference: format!("{PREFIX}{}{SUFFIX}", "b".repeat(IDENTIFIER_LEN)),
            secret: "Q8n4Vk7sT2p9X5a3Lc6D0h1R".into(),
            rule_ids: Default::default(),
            last_detected_at: 0,
        };
        let mut payload = serde_json::json!([
            {"type": "text", "text": mapping.secret},
            {"type": "image", "source": {
                "type": "base64", "media_type": "image/png", "data": mapping.secret
            }}
        ]);
        let mut item =
            AiItem::function_call_output("call-media", Value::String(payload.to_string()));
        item.meta = Some(
            stravia_runtime_contract::protocol::ir::AiItemMetadata::boxed(serde_json::json!({
                (TOOL_RESULT_CONTENT_KIND_META): "content_blocks"
            })),
        );
        let mut request = AiRequest::new("model", vec![item]);
        for _ in 0..2 {
            ContextSnapshot::from_request(&request, ContextCompleteness::Full)
                .write_to_request(&mut request);
        }
        redact_all(&mut request, std::slice::from_ref(&mapping)).unwrap();
        payload[0]["text"] = Value::String(mapping.reference.clone());
        let MessageContent::Blocks(blocks) = &request.items[0].content else {
            panic!("expected a rebuilt tool result");
        };
        let ContentBlock::ToolResult {
            content: Value::String(content),
            ..
        } = &blocks[0]
        else {
            panic!("expected the original encoded payload");
        };
        assert_eq!(serde_json::from_str::<Value>(content).unwrap(), payload);
    }

    #[test]
    fn invalid_tool_result_kind_is_distinct_from_malformed_text() {
        let mut item = AiItem::function_call_output("call", Value::String("result".into()));
        item.meta = Some(
            stravia_runtime_contract::protocol::ir::AiItemMetadata::boxed(serde_json::json!({
                (TOOL_RESULT_CONTENT_KIND_META): "unsupported"
            })),
        );
        let request = AiRequest::new("model", vec![item]);
        assert!(matches!(
            request_texts(&request, true),
            Err(RedactionError::InvalidToolResultContentKind)
        ));
    }

    #[test]
    fn legacy_encoded_tool_results_fail_closed_and_restore_without_guessing() {
        let mapping = Mapping {
            reference: format!("{PREFIX}{}{SUFFIX}", "c".repeat(IDENTIFIER_LEN)),
            secret: "Q8n4Vk7sT2p9X5a3Lc6D0h1R".into(),
            rule_ids: Default::default(),
            last_detected_at: 0,
        };
        let payload = serde_json::json!([
            {"type": "text", "text": mapping.secret},
            {"type": "image", "source": {
                "type": "url", "url": format!("https://opaque.invalid/{}", mapping.reference)
            }}
        ])
        .to_string();
        let mut item = AiItem::function_call_output("call-legacy", Value::String(payload.clone()));
        item.meta = None;
        let mut request = AiRequest::new("model", vec![item]);
        for _ in 0..2 {
            assert!(matches!(
                redact_all(&mut request, std::slice::from_ref(&mapping)),
                Err(RedactionError::AmbiguousToolResult)
            ));
            restore_item(
                &mut request.items[0],
                std::slice::from_ref(&mapping),
                &mut BTreeSet::new(),
            )
            .unwrap();
            let actual = match &request.items[0].content {
                MessageContent::Text(text) => text.as_ref(),
                MessageContent::Blocks(blocks) => {
                    let ContentBlock::ToolResult {
                        content: Value::String(text),
                        ..
                    } = &blocks[0]
                    else {
                        panic!("expected the original legacy representation");
                    };
                    text
                }
            };
            assert_eq!(actual, &payload);
            ContextSnapshot::from_request(&request, ContextCompleteness::Full)
                .write_to_request(&mut request);
        }
    }

    #[test]
    fn fresh_tool_text_is_not_reinterpreted_as_media() {
        let mapping = Mapping {
            reference: format!("{PREFIX}{}{SUFFIX}", "d".repeat(IDENTIFIER_LEN)),
            secret: "Q8n4Vk7sT2p9X5a3Lc6D0h1R".into(),
            rule_ids: Default::default(),
            last_detected_at: 0,
        };
        let payload = serde_json::json!([{"type": "image", "value": mapping.secret}]).to_string();
        let item = AiItem::function_call_output("call-json", Value::String(payload.clone()));
        let mut request = AiRequest::new("model", vec![item]);
        ContextSnapshot::from_request(&request, ContextCompleteness::Full)
            .write_to_request(&mut request);
        redact_all(&mut request, std::slice::from_ref(&mapping)).unwrap();
        let MessageContent::Blocks(blocks) = &request.items[0].content else {
            panic!("expected a rebuilt tool result");
        };
        let ContentBlock::ToolResult {
            content: Value::String(text),
            ..
        } = &blocks[0]
        else {
            panic!("expected ordinary tool text");
        };
        assert_eq!(text, &payload.replace(&mapping.secret, &mapping.reference));
    }

    #[test]
    fn malformed_tool_arguments_still_sweep_credentials_and_pass_through() {
        let mapping = Mapping {
            reference: format!("{PREFIX}{}{SUFFIX}", "b".repeat(IDENTIFIER_LEN)),
            secret: "sk-live-7f3a9c".into(),
            rule_ids: Default::default(),
            last_detected_at: 0,
        };
        let malformed = format!("{{\"key\":\"{}\"", mapping.secret);

        // 未闭合字符串残段中的字面凭据仍被检测并替换成引用原子。
        let mut request = AiRequest::new(
            "model",
            vec![AiItem::function_call(
                stravia_runtime_contract::protocol::ir::ToolCall {
                    id: "call-1".into(),
                    name: "local_probe".into(),
                    arguments: malformed.clone(),
                    format: Default::default(),
                },
            )],
        );
        let texts = request_texts(&request, true)
            .expect("malformed arguments are still readable for detection");
        assert!(texts.iter().any(|text| text.contains(&mapping.secret)));
        redact_all(&mut request, std::slice::from_ref(&mapping))
            .expect("malformed arguments must not fail redaction");
        let redacted = &request.items[0].tool_calls.as_ref().unwrap()[0].arguments;
        assert!(!redacted.contains(&mapping.secret));
        assert!(redacted.contains(&mapping.reference));
        assert!(redacted.starts_with("{\"key\":\""));

        // 还原方向把引用原子按原样字节放回残段。
        let mut item = AiItem::function_call(stravia_runtime_contract::protocol::ir::ToolCall {
            id: "call-1".into(),
            name: "local_probe".into(),
            arguments: redacted.clone(),
            format: Default::default(),
        });
        let mut used = BTreeSet::new();
        restore_item(&mut item, std::slice::from_ref(&mapping), &mut used)
            .expect("malformed arguments must not fail restoration");
        assert_eq!(item.tool_calls.as_ref().unwrap()[0].arguments, malformed);
    }

    #[test]
    fn malformed_tool_arguments_keep_decoded_credential_and_escape_semantics() {
        // 转义形式的凭据：闭合字符串 token 解码后可检测；裸原始字节扫描
        // 反而匹配不到 "\u002d" 形态。
        let escaped = Mapping {
            reference: format!("{PREFIX}{}{SUFFIX}", "b".repeat(IDENTIFIER_LEN)),
            secret: "sk-live-7f3a9c".into(),
            rule_ids: Default::default(),
            last_detected_at: 0,
        };
        let malformed = "{\"k\":\"sk\\u002dlive\\u002d7f3a9c\",\"t\":".to_string();
        let mut request = AiRequest::new(
            "model",
            vec![AiItem::function_call(
                stravia_runtime_contract::protocol::ir::ToolCall {
                    id: "call-1".into(),
                    name: "local_probe".into(),
                    arguments: malformed.clone(),
                    format: Default::default(),
                },
            )],
        );
        let texts = request_texts(&request, true).expect("readable");
        assert!(texts.iter().any(|text| text.contains(&escaped.secret)));
        redact_all(&mut request, std::slice::from_ref(&escaped)).expect("redact");
        let redacted = &request.items[0].tool_calls.as_ref().unwrap()[0].arguments;
        assert!(redacted.contains(&escaped.reference));
        assert!(!redacted.contains(&escaped.secret));
        let mut item = AiItem::function_call(stravia_runtime_contract::protocol::ir::ToolCall {
            id: "call-1".into(),
            name: "local_probe".into(),
            arguments: redacted.clone(),
            format: Default::default(),
        });
        let mut used = BTreeSet::new();
        restore_item(&mut item, std::slice::from_ref(&escaped), &mut used).expect("restore");
        assert!(
            item.tool_calls.as_ref().unwrap()[0]
                .arguments
                .contains(&escaped.secret),
            "decoded credential must restore inside the same token"
        );

        // 需要 JSON 转义的 secret 在闭合 token 内往返：还原必须重新转义，
        // 而不是把原始引号字节直接插入字符串。
        let quoting = Mapping {
            reference: format!("{PREFIX}{}{SUFFIX}", "c".repeat(IDENTIFIER_LEN)),
            secret: "a\"b".into(),
            rule_ids: Default::default(),
            last_detected_at: 0,
        };
        let malformed = "{\"k\":\"a\\\"b\",\"t\":".to_string();
        let mut item = AiItem::function_call(stravia_runtime_contract::protocol::ir::ToolCall {
            id: "call-1".into(),
            name: "local_probe".into(),
            arguments: format!("{{\"k\":\"{}\",\"t\":", quoting.reference),
            format: Default::default(),
        });
        let mut used = BTreeSet::new();
        restore_item(&mut item, std::slice::from_ref(&quoting), &mut used).expect("restore");
        assert_eq!(
            item.tool_calls.as_ref().unwrap()[0].arguments,
            malformed,
            "restored secret must be re-escaped as JSON string content"
        );
    }

    #[test]
    fn nonsealed_agent_routing_identity_is_rejected_without_projection_noise() {
        use stravia_runtime_contract::protocol::ir::{AgentMessageBlock, AgentMessagePart, Role};

        let mapping = mapping_of("sk-routing-test-9f2c41", 'r');
        let make_request = |author: &str, recipient: &str| {
            AiRequest::new(
                "model",
                vec![AiItem {
                    role: Role::User,
                    content: MessageContent::Blocks(vec![ContentBlock::AgentMessage(Box::new(
                        AgentMessageBlock {
                            id: None,
                            author: Some(author.into()),
                            recipient: Some(recipient.into()),
                            content: vec![AgentMessagePart::Text(
                                "From: ordinary body prefix".into(),
                            )],
                        },
                    ))]),
                    tool_calls: None,
                    tool_call_id: None,
                    meta: None,
                }],
            )
        };

        for (author, recipient) in [
            (mapping.secret.as_str(), "/root"),
            ("/root", "sk-routing-test-9f2c41 = with space"),
        ] {
            let mut request = make_request(author, recipient);
            let error = redact_all(&mut request, std::slice::from_ref(&mapping)).unwrap_err();
            assert!(matches!(
                error,
                RedactionError::UnredactableAgentRoutingHeader
            ));
            assert!(!format!("{error:?}").contains(&mapping.secret));
        }

        for (author, recipient) in [("/root", "/root/landscape"), ("/root", "/root")] {
            let mut request = make_request(author, recipient);
            redact_all(&mut request, std::slice::from_ref(&mapping)).unwrap();
        }
    }

    #[test]
    fn tool_search_payloads_protect_nested_extensions() {
        let mapping = mapping_of("synthetic-sensitive-value", 'a');
        let mut request = AiRequest::new("model", [
            ContentBlock::ToolSearchCall { raw: serde_json::json!({"type":"tool_search_call","arguments":{"query":mapping.secret}}) },
            ContentBlock::ToolSearchOutput { raw: serde_json::json!({"type":"tool_search_output","tools":[{"future":mapping.secret}]}) },
        ].into_iter().map(|block| AiItem { role: stravia_runtime_contract::protocol::ir::Role::Assistant, content:MessageContent::Blocks(vec![block]), tool_calls:None,tool_call_id:None,meta:None }).collect());
        redact_all(&mut request, std::slice::from_ref(&mapping)).unwrap();
        assert_eq!(
            request.items[0].tool_search_payload().unwrap()["arguments"]["query"],
            mapping.reference
        );
        assert_eq!(
            request.items[1].tool_search_payload().unwrap()["tools"][0]["future"],
            mapping.reference
        );
    }

    #[test]
    fn agent_message_only_protects_plain_text() {
        use stravia_runtime_contract::protocol::ir::{AgentMessageBlock, AgentMessagePart, Role};
        let mapping = mapping_of("synthetic-sensitive-value", 'a');
        let message = AgentMessageBlock {
            id: None,
            author: Some(mapping.secret.clone()),
            recipient: Some(mapping.secret.clone()),
            content: vec![
                AgentMessagePart::Text(mapping.secret.clone()),
                AgentMessagePart::EncryptedContent(mapping.secret.clone()),
            ],
        };
        let mut request = AiRequest::new(
            "model",
            vec![AiItem {
                role: Role::User,
                content: MessageContent::Blocks(vec![ContentBlock::AgentMessage(Box::new(
                    message.clone(),
                ))]),
                tool_calls: None,
                tool_call_id: None,
                meta: None,
            }],
        );
        assert_eq!(
            request_texts(&request, true)
                .unwrap()
                .iter()
                .filter(|s| s.contains(&mapping.secret))
                .count(),
            1
        );
        redact_all(&mut request, std::slice::from_ref(&mapping)).unwrap();
        let mut expected = message;
        expected.content[0] = AgentMessagePart::Text(mapping.reference.clone());
        assert_eq!(request.items[0].agent_message_ref(), Some(&expected));
    }

    #[test]
    fn typed_context_edits_protect_nested_values_and_reject_secret_keys() {
        let mapping = mapping_of("sensitive-context-label", 'c');
        let mappings = std::slice::from_ref(&mapping);
        let mut request = AiRequest::new("model", vec![]);
        request
            .provider_options
            .anthropic
            .get_or_insert_default()
            .context_edits = Some(serde_json::json!({
            "edits":[{"exclude_tools":[mapping.secret], "future":{"nested":mapping.secret}}]
        }));
        assert!(
            request_texts(&request, true)
                .unwrap()
                .iter()
                .any(|text| text.contains(&mapping.secret))
        );
        redact_all(&mut request, mappings).unwrap();
        let context = request
            .provider_options
            .anthropic
            .as_mut()
            .unwrap()
            .context_edits
            .take()
            .unwrap();
        assert!(!context.to_string().contains(&mapping.secret));
        assert_eq!(context["edits"][0]["exclude_tools"][0], mapping.reference);
        assert_eq!(context["edits"][0]["future"]["nested"], mapping.reference);
        let mut restored = context["edits"][0]["exclude_tools"][0]
            .as_str()
            .unwrap()
            .to_owned();
        restore_plain_text(&mut restored, mappings, &mut BTreeSet::new());
        assert_eq!(restored, mapping.secret);
        request
            .provider_options
            .anthropic
            .as_mut()
            .unwrap()
            .context_edits = Some(serde_json::json!({"edits":[{(mapping.secret.clone()):true}]}));
        assert!(matches!(
            redact_all(&mut request, mappings),
            Err(RedactionError::UnredactableJsonKey)
        ));
    }

    #[test]
    fn ingress_carriers_scan_and_redact_only_readable_text() {
        use IngressCarrier::*;
        let mapping = mapping_of("sensitive-carrier-label", 'c');
        let mut request = AiRequest::new("model", vec![]);
        let carriers = [
            (
                AnthropicSystem,
                serde_json::json!([{"text": mapping.secret}]),
            ),
            (
                GoogleSystemInstruction,
                serde_json::json!({"parts":[{"text": mapping.secret}]}),
            ),
            (
                AnthropicMessages,
                serde_json::json!([{"content": mapping.secret}]),
            ),
            (
                GoogleGenerationConfig,
                serde_json::json!({"responseSchema":{"description": mapping.secret}}),
            ),
            (Prediction, serde_json::json!({"content": mapping.secret})),
            (
                ResponseFormat,
                serde_json::json!({"json_schema":{"description": mapping.secret}}),
            ),
            (
                AnthropicContextEdits,
                serde_json::json!({"future":[mapping.secret]}),
            ),
        ];
        for (carrier, value) in &carriers {
            carrier.insert(&mut request.meta.vendor.ingress, value.clone());
        }
        request
            .meta
            .vendor
            .ingress
            .insert("opaque".into(), serde_json::json!({"text": mapping.secret}));
        request
            .provider_options
            .anthropic
            .get_or_insert_default()
            .context_edits = Some(serde_json::json!({"future": mapping.secret}));
        let mut sources = Vec::new();
        read_surface::request(
            &request,
            true,
            Origin::of("request"),
            &mut |text, _, origin| {
                assert!(text.contains(&mapping.secret));
                sources.push(origin.source);
                Ok(Cow::Borrowed(text))
            },
        )
        .unwrap();
        assert_eq!(sources.len(), carriers.len() + 1);
        assert_eq!(
            sources
                .iter()
                .filter(|&&source| source == "system_or_history")
                .count(),
            2
        );
        redact_all(&mut request, std::slice::from_ref(&mapping)).unwrap();
        for (carrier, _) in carriers {
            assert!(
                request.meta.vendor.ingress[carrier.key()]
                    .to_string()
                    .contains(&mapping.reference),
                "{carrier:?}"
            );
        }
        assert_eq!(
            request
                .provider_options
                .anthropic
                .unwrap()
                .context_edits
                .unwrap()["future"],
            mapping.reference
        );
        assert_eq!(
            request.meta.vendor.ingress["opaque"]["text"],
            mapping.secret
        );
    }

    #[test]
    fn anthropic_context_management_scans_and_redacts_nested_values() {
        let mapping = mapping_of("sensitive-context-label", 'c');
        let mut request = AiRequest::new("model", vec![]);
        let key = IngressCarrier::AnthropicContextEdits.key();
        request.meta.vendor.ingress.insert(
            key.into(),
            serde_json::json!({
                "edits": [{"exclude_tools": [mapping.secret], "future": {"nested": mapping.secret}}]
            }),
        );
        assert!(
            request_texts(&request, true)
                .unwrap()
                .iter()
                .any(|text| text.contains(&mapping.secret))
        );
        redact_all(&mut request, std::slice::from_ref(&mapping)).unwrap();
        let edit = &request.meta.vendor.ingress[key]["edits"][0];
        assert_eq!(edit["exclude_tools"][0], mapping.reference);
        assert_eq!(edit["future"]["nested"], mapping.reference);
    }

    #[test]
    fn typed_native_prompt_carriers_protect_text_without_mutating_identities() {
        let mapping = Mapping {
            reference: format!("{PREFIX}{}{SUFFIX}", "d".repeat(IDENTIFIER_LEN)),
            secret: "sk-native-prompt-secret".into(),
            rule_ids: Default::default(),
            last_detected_at: 0,
        };
        let mut request = AiRequest::new("model", Vec::new());
        request.parameters.session.id = Some(mapping.secret.clone());
        request.parameters.metadata =
            Some([(mapping.secret.clone(), mapping.secret.clone())].into());
        request.parameters.native_tools = serde_json::from_value(serde_json::json!([
            {"type": "tool_search", "description": mapping.secret,
                "parameters": {"type": "object", "description": mapping.secret}},
            {"type": "custom", "name": mapping.secret, "description": mapping.secret,
                "grammar": {"syntax": "lark", "definition": mapping.secret}},
            {"type": "namespace", "name": mapping.secret, "description": mapping.secret,
                "tools": [
                    {"type": "function", "name": mapping.secret,
                        "description": mapping.secret,
                        "parameters": {"type": "object", "description": mapping.secret}},
                    {"type": "custom", "name": mapping.secret,
                        "grammar": {"syntax": "regex", "definition": mapping.secret}}
                ]}
        ]))
        .unwrap();
        let texts = request_texts(&request, true).unwrap();
        assert_eq!(
            texts
                .iter()
                .filter(|text| text.contains(&mapping.secret))
                .count(),
            9
        );
        redact_all(&mut request, std::slice::from_ref(&mapping)).unwrap();
        assert_eq!(
            request.parameters.session.id.as_deref(),
            Some(mapping.secret.as_str())
        );
        assert_eq!(
            request.parameters.metadata.as_ref().unwrap()[&mapping.secret],
            mapping.reference
        );
        let tools = serde_json::to_value(&request.parameters.native_tools).unwrap();
        assert_eq!(tools[0]["description"], mapping.reference);
        assert_eq!(tools[0]["parameters"]["description"], mapping.reference);
        assert_eq!(tools[1]["name"], mapping.secret);
        assert_eq!(tools[1]["grammar"]["definition"], mapping.reference);
        assert_eq!(tools[2]["name"], mapping.secret);
        assert_eq!(tools[2]["tools"][0]["name"], mapping.secret);
        assert_eq!(
            tools[2]["tools"][0]["parameters"]["description"],
            mapping.reference
        );
        assert_eq!(
            tools[2]["tools"][1]["grammar"]["definition"],
            mapping.reference
        );
        read_surface::request(&request, true, Origin::of("request"), &mut |text, _, _| {
            assert!(!text.contains(&mapping.secret));
            Ok(Cow::Borrowed(text))
        })
        .unwrap();
    }

    #[test]
    fn undecodable_escape_regions_fail_closed_in_all_directions() {
        // 损坏/未闭合 `\uXXXX`、孤立代理对与原始控制字符在所有方向严格 fail-closed；
        // 用非法反斜杠拆分真实凭据/引用的混淆载荷也在改写与还原方向 fail-closed。
        let mapping = Mapping {
            reference: format!("{PREFIX}{}{SUFFIX}", "b".repeat(IDENTIFIER_LEN)),
            secret: "sk-live-7f3a9c".into(),
            rule_ids: Default::default(),
            last_detected_at: 0,
        };
        let make_request = |malformed: &str| {
            AiRequest::new(
                "model",
                vec![AiItem::function_call(
                    stravia_runtime_contract::protocol::ir::ToolCall {
                        id: "call-1".into(),
                        name: "local_probe".into(),
                        arguments: malformed.to_string(),
                        format: Default::default(),
                    },
                )],
            )
        };
        for malformed in [
            "{\"k\":\"sk\\u002",
            "{\"k\":\"sk\\uZZZZ\"}",
            "{\"k\":\"\\uD800\"}",
            "{\"k\":\"\\uD800\\u0041\"}",
            "{\"k\":\"\\uDC00\"}",
            "{\"k\":\"sk\\u\"}",
            "{\"k\":\"a\x00b\"}",
            "{\"k\":\"a\nb\"}",
        ] {
            assert!(
                matches!(
                    request_texts(&make_request(malformed), true),
                    Err(RedactionError::MalformedEncodedText)
                ),
                "detection must fail closed on broken \\u/control char: {malformed:?}"
            );
            let mut request = make_request(malformed);
            assert!(matches!(
                redact_all(&mut request, std::slice::from_ref(&mapping)),
                Err(RedactionError::MalformedEncodedText)
            ));
            let mut item =
                AiItem::function_call(stravia_runtime_contract::protocol::ir::ToolCall {
                    id: "call-1".into(),
                    name: "local_probe".into(),
                    arguments: malformed.to_string(),
                    format: Default::default(),
                });
            let mut used = BTreeSet::new();
            assert!(matches!(
                restore_item(&mut item, std::slice::from_ref(&mapping), &mut used),
                Err(RedactionError::MalformedEncodedText)
            ));
        }

        // Adversarial backslash-insertion obfuscation splitting a known secret:
        // detection catches it via dual-view (`view_drop`), and outbound redaction
        // fails closed instead of letting the obfuscated secret leak.
        let obfuscated = "{\"k\":\"sk\\-live-7f3a9c\"}";
        let detected = request_texts(&make_request(obfuscated), true)
            .expect("dual-view detection exposes de-obfuscated secret");
        assert!(detected.iter().any(|t| t.contains(&mapping.secret)));
        let mut req_obfuscated = make_request(obfuscated);
        assert!(matches!(
            redact_all(&mut req_obfuscated, std::slice::from_ref(&mapping)),
            Err(RedactionError::MalformedEncodedText)
        ));

        // Adversarial backslash-insertion obfuscation splitting a reference:
        // restoration fails closed instead of silently leaving a corrupted reference.
        let obfuscated_ref = format!("{{\"k\":\"<!--s\\r:{}-->\"}}", "b".repeat(IDENTIFIER_LEN));
        // Note: `\r` is valid JSON; use `\s` which is illegal in JSON!
        let obfuscated_ref_illegal =
            format!("{{\"k\":\"<!--\\sr:{}-->\"}}", "b".repeat(IDENTIFIER_LEN));
        let _ = obfuscated_ref;
        let mut item_obf =
            AiItem::function_call(stravia_runtime_contract::protocol::ir::ToolCall {
                id: "call-1".into(),
                name: "local_probe".into(),
                arguments: obfuscated_ref_illegal,
                format: Default::default(),
            });
        let mut used = BTreeSet::new();
        assert!(matches!(
            restore_item(&mut item_obf, std::slice::from_ref(&mapping), &mut used),
            Err(RedactionError::MalformedEncodedText)
        ));
    }

    #[test]
    fn non_unicode_illegal_escapes_and_plain_text_tool_calls_round_trip_safely() {
        use stravia_runtime_contract::protocol::ir::{ToolArgumentsFormat, ToolCall};

        let mapping = Mapping {
            reference: format!("{PREFIX}{}{SUFFIX}", "f".repeat(IDENTIFIER_LEN)),
            secret: "sk-live-7f3a9c".into(),
            rule_ids: Default::default(),
            last_detected_at: 0,
        };

        // 1. PlainText custom_tool_call with bash `"\${p}view.cjs"` + secret + quotes/newlines.
        let raw_bash = format!(
            "echo \"\\${{p}}view.cjs\" && curl -H 'Bearer {}'",
            mapping.secret
        );
        let mut plain_req = AiRequest::new(
            "model",
            vec![AiItem::function_call(ToolCall::plain_text(
                "call_custom",
                "exec",
                raw_bash.clone(),
            ))],
        );
        let texts = request_texts(&plain_req, true).expect("plain_text detection succeeds");
        assert!(texts.iter().any(|t| t.contains(&mapping.secret)));
        redact_all(&mut plain_req, std::slice::from_ref(&mapping))
            .expect("plain_text redaction succeeds without JSON parsing");
        let redacted_plain = &plain_req.items[0].tool_calls.as_ref().unwrap()[0].arguments;
        assert_eq!(
            redacted_plain,
            &format!(
                "echo \"\\${{p}}view.cjs\" && curl -H 'Bearer {}'",
                mapping.reference
            )
        );
        let mut resp = AiResponse::new("r1", "model");
        resp.items.push(plain_req.items[0].clone());
        let restored = restore_response(&mut resp, std::slice::from_ref(&mapping))
            .expect("plain_text response restore succeeds");
        assert_eq!(restored.references, vec![mapping.reference.clone()]);
        assert_eq!(
            resp.items[0].tool_calls.as_ref().unwrap()[0].arguments,
            raw_bash
        );

        // 2. JSON tool call containing non-`\u` illegal escapes (`\$`, `\d`, `\s`, `\U`)
        //    plus a secret (including `\u002d`-escaped secret) and trailing `\` truncation.
        let json_with_illegal =
            "{\"re\":\"\\d+\\s+\",\"cmd\":\"echo \\${p}view.cjs && curl sk\\u002dlive-7f3a9c\",\"win\":\"C:\\Users\\alice\\"
                .to_string();
        let mut json_req = AiRequest::new(
            "model",
            vec![AiItem::function_call(ToolCall {
                id: "call_json".into(),
                name: "shell".into(),
                arguments: json_with_illegal,
                format: ToolArgumentsFormat::Json,
            })],
        );
        let texts = request_texts(&json_req, true).expect("non-\\u illegal escapes detectable");
        assert!(texts.iter().any(|t| t.contains(&mapping.secret)));
        redact_all(&mut json_req, std::slice::from_ref(&mapping))
            .expect("non-\\u illegal escapes redact cleanly");
        let redacted_json = &json_req.items[0].tool_calls.as_ref().unwrap()[0].arguments;
        assert!(!redacted_json.contains(&mapping.secret));
        assert!(!redacted_json.contains("sk\\u002dlive"));
        assert!(redacted_json.contains(&mapping.reference));
        assert!(redacted_json.contains("\\d+\\s+"));
        assert!(redacted_json.contains("\\${p}view.cjs"));
        assert!(redacted_json.ends_with("C:\\Users\\alice\\"));

        let mut used = BTreeSet::new();
        restore_item(
            &mut json_req.items[0],
            std::slice::from_ref(&mapping),
            &mut used,
        )
        .expect("non-\\u illegal escapes restore cleanly");
        let restored_json = &json_req.items[0].tool_calls.as_ref().unwrap()[0].arguments;
        assert!(restored_json.contains(&mapping.secret));
        assert!(restored_json.contains("\\d+\\s+"));
        assert!(restored_json.contains("\\${p}view.cjs"));
        assert!(restored_json.ends_with("C:\\Users\\alice\\"));
    }

    #[test]
    fn item_meta_protocol_native_and_reasoning_and_refusal_are_redacted_and_restored() {
        let mapping = Mapping {
            reference: format!("{PREFIX}{}{SUFFIX}", "e".repeat(IDENTIFIER_LEN)),
            secret: "sk-meta-secret-999".into(),
            rule_ids: Default::default(),
            last_detected_at: 0,
        };
        let mut item = AiItem {
            role: stravia_runtime_contract::protocol::ir::Role::Assistant,
            content: MessageContent::Blocks(vec![ContentBlock::Refusal {
                refusal: format!("refused {}", mapping.secret),
            }]),
            tool_calls: None,
            tool_call_id: None,
            meta: Some(
                stravia_runtime_contract::protocol::ir::AiItemMetadata::boxed(serde_json::json!({
                    "reasoning_content": format!("thinking {}", mapping.secret),
                    "__open_responses_item_fields": {
                        "note": format!("field {}", mapping.secret),
                        "encrypted_content": mapping.secret,
                        "namespace": "my_ns"
                    }
                })),
            ),
        };
        let mut req = AiRequest::new("model", vec![item.clone()]);
        let texts = request_texts(&req, true).unwrap();
        assert_eq!(
            texts.iter().filter(|t| t.contains(&mapping.secret)).count(),
            3,
            "refusal + reasoning_content + __open_responses_item_fields.note (not encrypted_content)"
        );
        redact_all(&mut req, std::slice::from_ref(&mapping)).unwrap();
        let serialized = serde_json::to_value(&req.items[0]).unwrap();
        assert_eq!(
            serialized["content"][0]["refusal"],
            format!("refused {}", mapping.reference)
        );
        assert_eq!(
            serialized["meta"]["reasoning_content"],
            format!("thinking {}", mapping.reference)
        );
        assert_eq!(
            serialized["meta"]["__open_responses_item_fields"]["note"],
            format!("field {}", mapping.reference)
        );
        // Protected encrypted_content stays untouched
        assert_eq!(
            serialized["meta"]["__open_responses_item_fields"]["encrypted_content"],
            mapping.secret
        );

        let mut used = BTreeSet::new();
        item = req.items.remove(0);
        restore_item(&mut item, std::slice::from_ref(&mapping), &mut used).unwrap();
        let restored = serde_json::to_value(&item).unwrap();
        assert_eq!(
            restored["content"][0]["refusal"],
            format!("refused {}", mapping.secret)
        );
        assert_eq!(
            restored["meta"]["reasoning_content"],
            format!("thinking {}", mapping.secret)
        );
        assert_eq!(
            restored["meta"]["__open_responses_item_fields"]["note"],
            format!("field {}", mapping.secret)
        );

        // Non-JSON and wrapped Unknown SSE frames restore cleanly with JSON-safe escaping.
        let quoted_mapping = Mapping {
            reference: format!("{PREFIX}{}{SUFFIX}", "d".repeat(IDENTIFIER_LEN)),
            secret: "sk-live-\"quoted\"\nline".into(),
            rule_ids: Default::default(),
            last_detected_at: 0,
        };
        let all_mappings = [mapping.clone(), quoted_mapping.clone()];

        // 1. Anthropic SSE frame (`event: ...\ndata: <json>`) preserves valid JSON.
        let mut anthropic_frame = format!(
            "event: content_block_start\ndata: {{\"type\":\"content_block_start\",\"content_block\":{{\"type\":\"server_tool_use\",\"input\":{{\"query\":\"{}\"}}}}}}",
            quoted_mapping.reference
        );
        let mut frame_used = BTreeSet::new();
        assert!(!restore_unknown(&mut anthropic_frame, &all_mappings, &mut frame_used).unwrap());
        let anthropic_json: Value =
            serde_json::from_str(anthropic_frame.split_once("\ndata: ").unwrap().1).unwrap();
        assert_eq!(
            anthropic_json["content_block"]["input"]["query"],
            quoted_mapping.secret
        );

        // 2. Cohere/Gateway prefixed JSON frame (`<event>: <json>`) preserves valid JSON.
        let mut cohere_frame = format!(
            "tool-plan-delta: {{\"delta\":{{\"message\":{{\"text\":\"{}\"}}}}}}",
            quoted_mapping.reference
        );
        assert!(!restore_unknown(&mut cohere_frame, &all_mappings, &mut frame_used).unwrap());
        let cohere_json: Value =
            serde_json::from_str(cohere_frame.split_once(": ").unwrap().1).unwrap();
        assert_eq!(
            cohere_json["delta"]["message"]["text"],
            quoted_mapping.secret
        );

        // 3. Open Responses `__open_responses_event` restores inside event payload without
        //    breaking canonical item boundaries (`Ok(false)`).
        let mut or_event = serde_json::json!({
            "__open_responses_event": {
                "type": "response.custom_tool_call_input.done",
                "input": quoted_mapping.reference
            }
        })
        .to_string();
        assert!(!restore_unknown(&mut or_event, &all_mappings, &mut frame_used).unwrap());
        let or_json: Value = serde_json::from_str(&or_event).unwrap();
        assert_eq!(
            or_json["__open_responses_event"]["input"],
            quoted_mapping.secret
        );

        // 4. Plain non-JSON raw SSE frame falls back to plain-text restore.
        let mut raw_frame = format!("event: ping\ndata: token={}\n\n", mapping.reference);
        assert!(!restore_unknown(&mut raw_frame, &all_mappings, &mut frame_used).unwrap());
        assert_eq!(
            raw_frame,
            format!("event: ping\ndata: token={}\n\n", mapping.secret)
        );
        assert!(frame_used.contains(&mapping.reference));
        assert!(frame_used.contains(&quoted_mapping.reference));
    }

    fn known_mapping(letter: &str, rule_ids: &[&str]) -> Mapping {
        Mapping {
            reference: format!("{PREFIX}{}{SUFFIX}", letter.repeat(IDENTIFIER_LEN)),
            secret: "sk-known-9f2c41".into(),
            rule_ids: rule_ids
                .iter()
                .map(|rule| (*rule).to_owned())
                .collect::<Vec<_>>()
                .into(),
            last_detected_at: 0,
        }
    }

    #[test]
    fn redaction_places_a_known_secret_only_where_the_request_submits_it() {
        use stravia_runtime_contract::protocol::ir::{Role, ToolCall};

        let mapping = known_mapping("e", &["github-pat"]);
        let user = |text: &str| AiItem {
            role: Role::User,
            content: MessageContent::Text(std::sync::Arc::new(text.into())),
            tool_calls: None,
            tool_call_id: None,
            meta: None,
        };
        let call = AiItem::function_call(ToolCall {
            id: "call-9".into(),
            name: "read".into(),
            arguments: "{}".into(),
            format: Default::default(),
        });
        let result = AiItem::function_call_output("call-9", Value::String(mapping.secret.clone()));

        // 密钥只在客户端重放的历史里：替换了，但没有本次提交的位置。
        let mut replayed = AiRequest::new(
            "model",
            vec![
                user(&mapping.secret),
                AiItem::output_text("ok"),
                user("thanks"),
            ],
        );
        let outcome = redact_all(&mut replayed, std::slice::from_ref(&mapping)).unwrap();
        assert_eq!(outcome.references, vec![mapping.reference.clone()]);
        assert!(outcome.placements.is_empty());

        // 同一密钥出现在最后一条 Assistant 之后的工具结果里：那是本次提交的位置，不是裸文本位置。
        let mut submitted = AiRequest::new("model", vec![user(&mapping.secret), call, result]);
        let outcome = redact_all(&mut submitted, std::slice::from_ref(&mapping)).unwrap();
        let places = &outcome.placements[&mapping.reference];
        assert_eq!(places.len(), 1);
        let place = places.iter().next().unwrap();
        assert_eq!(place.source, "tool_result");
        assert_eq!(place.tool_id.as_deref(), Some("call-9"));
    }

    #[test]
    fn restoring_a_response_attributes_references_to_the_tool_call_that_carried_them() {
        use stravia_runtime_contract::protocol::ir::ToolCall;

        let mapping = known_mapping("f", &["github-pat"]);
        let mut response = AiResponse::new("resp", "model");
        response
            .items
            .push(AiItem::output_text(format!("saw {}", mapping.reference)));
        response.items.push(AiItem::function_call(ToolCall {
            id: "call-a".into(),
            name: "run".into(),
            arguments: format!("{{\"token\":\"{}\"}}", mapping.reference),
            format: Default::default(),
        }));
        response.items.push(AiItem::function_call(ToolCall {
            id: "call-b".into(),
            name: "run".into(),
            arguments: "{}".into(),
            format: Default::default(),
        }));

        let restored = restore_response(&mut response, std::slice::from_ref(&mapping)).unwrap();

        assert_eq!(restored.references, vec![mapping.reference.clone()]);
        // 助手文本里的还原不是工具调用；没有引用的调用不出现。
        assert_eq!(
            restored.tool_calls,
            BTreeMap::from([(
                "call-a".to_owned(),
                BTreeSet::from([mapping.reference.clone()])
            )])
        );
        let calls = response.items[1].tool_calls.as_ref().unwrap();
        assert!(calls[0].arguments.contains(&mapping.secret));
    }

    #[tokio::test]
    async fn known_secrets_replace_active_mappings_for_only_its_principal() {
        let store = test_store(vec![
            mapping_of("first\nsecret", 'a'),
            mapping_of("secret", 'b'),
        ]);
        let owner = KnownSecrets::load(&store, &store.owner).await.unwrap();
        let other = KnownSecrets::load(&store, &Principal::new("key-2"))
            .await
            .unwrap();
        assert!(!owner.is_empty());
        assert!(matches!(owner.replace("ordinary text"), Cow::Borrowed(_)));
        assert!(other.is_empty());
        assert!(matches!(other.replace("first\nsecret"), Cow::Borrowed(_)));
        assert_eq!(
            owner.replace("first\nsecret tail secret").as_ref(),
            format!(
                "{}\n tail {}",
                mapping_of("", 'a').reference,
                mapping_of("", 'b').reference
            )
        );
    }

    #[tokio::test]
    async fn known_secrets_prefer_longest_match_and_preserve_existing_markers() {
        let store = test_store(vec![
            mapping_of("secret", 'a'),
            mapping_of("secret-long", 'b'),
            mapping_of("pass", 'c'),
        ]);
        let secrets = KnownSecrets::load(&store, &store.owner).await.unwrap();
        assert_eq!(
            secrets
                .replace("secret-long / pass / notpass / secret")
                .as_ref(),
            format!(
                "{} / {} / notpass / {}",
                mapping_of("", 'b').reference,
                mapping_of("", 'c').reference,
                mapping_of("", 'a').reference
            )
        );
        let marker = mapping_of("", 'a').reference;
        let unchanged = secrets.replace(&marker);
        assert!(matches!(unchanged, Cow::Borrowed(_)));
        assert_eq!(unchanged.as_ref(), marker);
    }

    #[tokio::test]
    async fn known_secrets_replace_mappings_with_only_disabled_rules() {
        let mut mapping = mapping_of("secret-token", 'a');
        let built_in_rule = "built-in";
        let custom_rule = format!("{}disabled", crate::custom::ID_PREFIX);
        mapping.rule_ids = vec![built_in_rule.to_owned(), custom_rule.clone()].into();
        let disabled = std::collections::BTreeSet::from([built_in_rule.to_owned()]);
        let custom = crate::detection::CompiledCustomRules::compile([]).unwrap();
        let scope = crate::policy::RuleScope::new(
            std::sync::Arc::new(disabled),
            custom.ids().map(str::to_owned),
        );
        let store = test_store(vec![mapping.clone()]);
        let secrets = KnownSecrets::load(&store, &store.owner).await.unwrap();
        assert!(!scope.allows(&mapping));
        assert_eq!(secrets.replace(&mapping.secret).as_ref(), mapping.reference);
        assert_eq!(store.active_calls.load(Ordering::Relaxed), 1);
        assert_eq!(store.side_effects.load(Ordering::Relaxed), 0);
    }

    #[tokio::test]
    async fn known_secrets_skip_empty_and_inactive_mappings() {
        let mut inactive = mapping_of("inactive-value", 'a');
        inactive.reference = "stale-reference".to_owned();
        let store = test_store(vec![mapping_of("", 'b'), inactive.clone()]);
        let secrets = KnownSecrets::load(&store, &store.owner).await.unwrap();
        assert!(secrets.is_empty());
        assert!(matches!(
            secrets.replace("inactive-value"),
            Cow::Borrowed(_)
        ));
    }

    #[tokio::test]
    async fn shared_history_uses_longest_match_across_keys_without_exposing_references() {
        let reader = test_store(vec![mapping_of("reader", 'a')]);
        let mut source = test_store(vec![mapping_of(
            "reader
source",
            'b',
        )]);
        source.owner = Principal::new("key-2");
        let secrets = KnownSecrets::load(&reader, &reader.owner).await.unwrap();
        let shared = secrets.with_source(&source, &source.owner).await.unwrap();
        let input = format!(
            "reader
source {} reader",
            source.mappings[0].reference
        );
        assert_eq!(
            shared.replace(&input),
            "[redacted]
 [redacted] [redacted]"
        );
        assert_eq!(secrets.replace("reader"), reader.mappings[0].reference);
    }

    #[tokio::test]
    async fn known_secrets_keep_the_input_line_count() {
        let store = test_store(vec![mapping_of("a\nb\nc", 'a')]);
        let secrets = KnownSecrets::load(&store, &store.owner).await.unwrap();
        let input = "head\na\nb\nc\ntail";
        let output = secrets.replace(input);
        assert_eq!(output.matches('\n').count(), input.matches('\n').count());
        assert_eq!(
            output.as_ref(),
            format!("head\n{}\n\n\ntail", mapping_of("", 'a').reference)
        );
    }

    #[test]
    fn malformed_and_valid_json_object_keys_never_bypass_redaction() {
        let secret = "ghp_SyntheticTestMatrixSecret0123456789A";
        let reference = "<!--sr:abcdefghijklmnopqrstuvwxyzab-->";
        fn replace<'a>(
            text: &'a str,
            secret: &str,
            reference: &str,
        ) -> Result<Cow<'a, str>, RedactionError> {
            if text.contains(secret) {
                Ok(Cow::Owned(text.replace(secret, reference)))
            } else {
                Ok(Cow::Borrowed(text))
            }
        }

        // 1. Malformed JSON with `"secret":` must NOT skip redaction via is_key heuristic.
        for malformed in [
            format!(r#"{{"cmd": "{secret}": "x"}}"#),
            format!(r#"["{secret}": 1]"#),
        ] {
            let mut args = malformed;
            arguments_text(&mut args, &mut |text, _| replace(text, secret, reference))
                .expect("malformed arguments redact cleanly");
            assert!(
                !args.contains(secret),
                "malformed arguments leaked secret: {args}"
            );
            assert!(args.contains(reference));
        }

        // 2. Valid JSON with secret in an object key (string OR non-string value) must fail closed.
        for valid_key_secret in [
            format!(r#"{{"{secret}": "x"}}"#),
            format!(r#"{{"{secret}": 1}}"#),
            format!(r#"{{"outer": {{"{secret}": true}}}}"#),
        ] {
            let mut args = valid_key_secret;
            let err = arguments_text(&mut args, &mut |text, _| replace(text, secret, reference))
                .expect_err("valid JSON secret in object key must fail closed");
            assert!(matches!(err, RedactionError::UnredactableJsonKey));
        }
    }

    #[test]
    fn restore_unknown_and_item_text_cover_url_reasoning_details_and_multiline_sse() {
        use stravia_runtime_contract::protocol::ir::{AiItem, AiItemMetadata, AiResponse};

        let secret = "sec-\"q\"\\s\nline";
        let reference = "<!--sr:abcdefghijklmnopqrstuvwxyzab-->";
        let mappings = [Mapping {
            reference: reference.into(),
            secret: secret.into(),
            rule_ids: Default::default(),
            last_detected_at: 0,
        }];

        // 1. restore_unknown restores annotation.url, reasoning_content, error.message
        let mut raw_json = serde_json::json!({
            "annotation": { "url": format!("https://example.test/?t={reference}") },
            "reasoning_content": format!("think {reference}"),
            "error": { "message": format!("bad {reference}") }
        })
        .to_string();
        let mut used = BTreeSet::new();
        restore_unknown(&mut raw_json, &mappings, &mut used).unwrap();
        let parsed: Value = serde_json::from_str(&raw_json).unwrap();
        assert_eq!(
            parsed["annotation"]["url"],
            format!("https://example.test/?t={secret}")
        );
        assert_eq!(parsed["reasoning_content"], format!("think {secret}"));
        assert_eq!(parsed["error"]["message"], format!("bad {secret}"));

        // 2. Multi-line SSE data: frame restores with valid JSON escaping
        let mut sse = format!("event: delta\ndata: {{\"text\":\ndata: \"{reference}\"}}\n\n");
        let mut used = BTreeSet::new();
        restore_unknown(&mut sse, &mappings, &mut used).unwrap();
        let json_line = sse
            .lines()
            .find_map(|l| l.strip_prefix("data: "))
            .expect("single normalized data line");
        let sse_val: Value = serde_json::from_str(json_line).unwrap();
        assert_eq!(sse_val["text"], secret);

        // 3. item_text redacts & restores reasoning_details in Zone 3 extensions
        let mut meta = AiItemMetadata::default();
        meta.insert_extension(
            "reasoning_details",
            serde_json::json!([{"type": "reasoning.text", "text": format!("detail {reference}")}]),
        )
        .unwrap();
        let mut item = AiItem::output_text("ok");
        item.meta = Some(Box::new(meta));
        let mut resp = AiResponse::new("r1", "m1");
        resp.items.push(item);
        let used = restore_response(&mut resp, &mappings).unwrap();
        assert!(used.references.iter().any(|r| r == reference));
        assert_eq!(
            resp.items[0]
                .meta
                .as_ref()
                .unwrap()
                .object_extensions()
                .unwrap()
                .get("reasoning_details")
                .unwrap()[0]["text"],
            format!("detail {secret}")
        );
    }

    struct TestStore {
        owner: Principal,
        mappings: Vec<Mapping>,
        active_calls: AtomicUsize,
        side_effects: AtomicUsize,
    }

    fn test_store(mappings: Vec<Mapping>) -> TestStore {
        TestStore {
            owner: Principal::new("key-1"),
            mappings,
            active_calls: AtomicUsize::new(0),
            side_effects: AtomicUsize::new(0),
        }
    }

    #[async_trait::async_trait]
    impl crate::store::MappingStore for TestStore {
        async fn active(&self, principal: &Principal) -> Result<MappingSnapshot, RedactionError> {
            self.active_calls.fetch_add(1, Ordering::Relaxed);
            Ok(std::sync::Arc::new(if principal == &self.owner {
                self.mappings.clone()
            } else {
                Vec::new()
            }))
        }
        async fn intern(
            &self,
            _: &Principal,
            _: &[crate::store::DetectedSecret],
        ) -> Result<crate::store::InternedMappings, RedactionError> {
            self.side_effects.fetch_add(1, Ordering::Relaxed);
            unreachable!()
        }
        async fn publish(&self, _: &Principal, _: &[String]) -> Result<(), RedactionError> {
            self.side_effects.fetch_add(1, Ordering::Relaxed);
            unreachable!()
        }
        async fn sweep(&self, _: i64, _: std::time::Duration) -> Result<u64, RedactionError> {
            self.side_effects.fetch_add(1, Ordering::Relaxed);
            unreachable!()
        }
        async fn plaintext(&self, _: &str) -> Result<Option<String>, RedactionError> {
            self.side_effects.fetch_add(1, Ordering::Relaxed);
            unreachable!()
        }
    }

    /// 映射不再有过期时间，快照条目失效的唯一形态是占位符不再合法（例如被篡改或截断）。
    /// 外发替换命中这样的条目必须整体失败，而不是把明文放行；还原则保持字面。
    /// 映射被回收之后的提交保护由历史保留期场景覆盖：引用已回收映射的提交按依赖不可用失败。
    #[test]
    fn inactive_outbound_snapshot_entry_fails_closed_but_restore_stays_literal() {
        let mapping = Mapping {
            reference: format!("{PREFIX}{}{SUFFIX}", "a".repeat(IDENTIFIER_LEN - 1)),
            secret: "synthetic snapshot secret".into(),
            rule_ids: Default::default(),
            last_detected_at: 0,
        };
        let mut request = AiRequest::new("model", Vec::new());
        request.instructions = Some(mapping.secret.clone());
        assert!(matches!(
            redact_all(&mut request, std::slice::from_ref(&mapping)),
            Err(RedactionError::InvalidText)
        ));
        let mut used = BTreeSet::new();
        assert_eq!(
            replace(
                &mapping.reference,
                &Candidates::restoring(std::slice::from_ref(&mapping)),
                &mut used
            ),
            mapping.reference
        );
        assert!(used.is_empty());
        request.instructions = Some("ordinary text".into());
        assert_eq!(
            redact_all(&mut request, &[mapping]).unwrap().references,
            Vec::<String>::new()
        );
        assert_eq!(request.instructions.as_deref(), Some("ordinary text"));
    }
}
