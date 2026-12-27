//! Incremental restoration. Only an incomplete reference and JSON escape are retained.
use std::borrow::Cow;
use std::collections::{BTreeMap, BTreeSet};

use super::{RedactionError, marker, store::Mapping, text};
use stravia_runtime_contract::protocol::ir::AiStreamDelta;

trait TextOutput {
    fn push_str(&mut self, text: &str);
}

impl TextOutput for String {
    fn push_str(&mut self, text: &str) {
        String::push_str(self, text);
    }
}

// Keep the input borrowed until emitted bytes actually differ, including when a
// candidate prefix is withheld for the next fragment.
struct Output<'a> {
    input: &'a str,
    unchanged: usize,
    changed: Option<String>,
}

impl<'a> Output<'a> {
    fn new(input: &'a str) -> Self {
        Self {
            input,
            unchanged: 0,
            changed: None,
        }
    }

    fn push(&mut self, ch: char) {
        self.push_str(ch.encode_utf8(&mut [0; 4]));
    }

    fn finish(self) -> Cow<'a, str> {
        match self.changed {
            Some(output) => Cow::Owned(output),
            None if self.unchanged == self.input.len() => Cow::Borrowed(self.input),
            None => Cow::Owned(self.input[..self.unchanged].to_owned()),
        }
    }
}

impl TextOutput for Output<'_> {
    fn push_str(&mut self, text: &str) {
        if let Some(output) = &mut self.changed {
            output.push_str(text);
        } else if self.input[self.unchanged..].starts_with(text) {
            self.unchanged += text.len();
        } else {
            let mut output =
                String::with_capacity(self.input.len().max(self.unchanged + text.len()));
            output.push_str(&self.input[..self.unchanged]);
            output.push_str(text);
            self.changed = Some(output);
        }
    }
}

#[derive(Default)]
struct ReferenceScanner {
    // Raw spelling is retained so unknown references keep their original JSON escapes.
    pending: String,
    spelling: String,
}

impl ReferenceScanner {
    fn text(
        &mut self,
        input: &mut String,
        mappings: &[Mapping],
        used: &mut BTreeSet<String>,
    ) -> Result<(), RedactionError> {
        if self.pending.is_empty() && !input.contains('<') {
            return Ok(());
        }
        let mut output = Output::new(input);
        let mut position = 0;
        while position < input.len() {
            if self.pending.is_empty() {
                let rest = &input[position..];
                let end = rest
                    .find('<')
                    .map_or(input.len(), |offset| position + offset);
                output.push_str(&input[position..end]);
                position = end;
                if position == input.len() {
                    break;
                }
            }
            let ch = input[position..]
                .chars()
                .next()
                .expect("character boundary");
            let end = position + ch.len_utf8();
            self.push(
                ch,
                &input[position..end],
                false,
                mappings,
                used,
                &mut output,
            )?;
            position = end;
        }
        if let Cow::Owned(output) = output.finish() {
            *input = output;
        }
        Ok(())
    }

    fn flush(&mut self, output: &mut impl TextOutput) {
        output.push_str(&self.spelling);
        self.pending.clear();
        self.spelling.clear();
    }

    fn push(
        &mut self,
        ch: char,
        raw: &str,
        json: bool,
        mappings: &[Mapping],
        used: &mut BTreeSet<String>,
        output: &mut impl TextOutput,
    ) -> Result<(), RedactionError> {
        self.pending.push(ch);
        self.spelling.push_str(raw);
        match marker::check_prefix(&self.pending) {
            marker::PrefixState::Continue => {}
            marker::PrefixState::Complete => {
                if let Some(mapping) = mappings
                    .iter()
                    .find(|mapping| mapping.reference == self.pending && text::active(mapping))
                {
                    if json {
                        let escaped = serde_json::to_string(&mapping.secret)
                            .map_err(|_| RedactionError::SerializationFailed)?;
                        output.push_str(&escaped[1..escaped.len() - 1]);
                    } else {
                        output.push_str(&mapping.secret);
                    }
                    used.insert(mapping.reference.clone());
                    self.pending.clear();
                    self.spelling.clear();
                } else {
                    self.flush(output);
                }
            }
            marker::PrefixState::Invalid => {
                self.pending.pop();
                let keep_len = self.spelling.len().saturating_sub(raw.len());
                self.spelling.truncate(keep_len);
                self.flush(output);
                // A valid unfinished reference contains no second '<', so only
                // the current character can begin an overlapping candidate.
                if ch == '<' {
                    self.pending.push(ch);
                    self.spelling.push_str(raw);
                } else {
                    output.push_str(raw);
                }
            }
        }
        Ok(())
    }

    /// Read-only verification against known references: returns `Err(MalformedEncodedText)`
    /// as soon as a complete active reference is observed in the backslash-dropped
    /// view after a non-`\u` illegal escape.
    fn check_char(
        &mut self,
        ch: char,
        rearm_on_lt: bool,
        mappings: &[Mapping],
    ) -> Result<(), RedactionError> {
        self.pending.push(ch);
        match marker::check_prefix(&self.pending) {
            marker::PrefixState::Continue => {}
            marker::PrefixState::Complete => {
                if mappings
                    .iter()
                    .any(|mapping| mapping.reference == self.pending && text::active(mapping))
                {
                    return Err(RedactionError::MalformedEncodedText);
                }
                self.pending.clear();
            }
            marker::PrefixState::Invalid => {
                self.pending.clear();
                if rearm_on_lt && ch == '<' {
                    self.pending.push(ch);
                }
            }
        }
        Ok(())
    }
}

#[derive(Default)]
struct JsonScanner {
    inside: bool,
    key: bool,
    expect_key: bool,
    // JSON nesting is syntax state, not buffered document content. Match serde_json's limit.
    objects: Vec<bool>,
    escape: String,
    references: ReferenceScanner,
    // Read-only dual-view verifier activated when a non-`\u` illegal escape is
    // seen inside the current string so obfuscated references fail closed
    // consistently with non-streaming `rewrite_lenient_json_content`.
    drop_references: ReferenceScanner,
}

impl JsonScanner {
    fn push<'a>(
        &mut self,
        input: &'a str,
        mappings: &[Mapping],
        used: &mut BTreeSet<String>,
    ) -> Result<Cow<'a, str>, RedactionError> {
        let mut output = Output::new(input);
        for ch in input.chars() {
            if !self.inside {
                match ch {
                    '"' => {
                        self.inside = true;
                        self.key = self.expect_key;
                        self.drop_references.pending.clear();
                    }
                    '{' | '[' => {
                        if self.objects.len() >= 128 {
                            return Err(RedactionError::MalformedEncodedText);
                        }
                        self.objects.push(ch == '{');
                        self.expect_key = ch == '{';
                    }
                    '}' | ']' => {
                        self.objects.pop();
                        self.expect_key = false;
                    }
                    ',' => self.expect_key = self.objects.last().copied().unwrap_or(false),
                    ':' => self.expect_key = false,
                    _ => {}
                }
                output.push(ch);
                continue;
            }
            if !self.escape.is_empty() {
                if (ch as u32) < 0x20 {
                    return Err(RedactionError::MalformedEncodedText);
                }
                if self.escape.len() == 1 {
                    match ch {
                        'u' => {
                            self.escape.push('u');
                            continue;
                        }
                        '"' | '\\' | '/' | 'b' | 'f' | 'n' | 'r' | 't' => {
                            self.escape.push(ch);
                            let decoded = match ch {
                                '"' => '"',
                                '\\' => '\\',
                                '/' => '/',
                                'b' => '\x08',
                                'f' => '\x0c',
                                'n' => '\n',
                                'r' => '\r',
                                't' => '\t',
                                _ => unreachable!(),
                            };
                            if !self.drop_references.pending.is_empty() {
                                self.drop_references.check_char(decoded, false, mappings)?;
                            }
                            if self.key {
                                output.push_str(&self.escape);
                            } else {
                                self.references.push(
                                    decoded,
                                    &self.escape,
                                    true,
                                    mappings,
                                    used,
                                    &mut output,
                                )?;
                            }
                            self.escape.clear();
                            continue;
                        }
                        _ => {
                            // Non-`\u` illegal escape (e.g. `\d`, `\s`, `\U`, `\$`, `\<`):
                            // seed the backslash-dropped reference verifier from any
                            // unfinished prefix, flush the primary reference scanner,
                            // emit verbatim, and fail closed if the dropped view forms
                            // a known active reference.
                            if self.drop_references.pending.is_empty() {
                                self.drop_references
                                    .pending
                                    .push_str(&self.references.pending);
                            }
                            self.references.flush(&mut output);
                            output.push('\\');
                            output.push(ch);
                            self.escape.clear();
                            self.drop_references.check_char(ch, true, mappings)?;
                            continue;
                        }
                    }
                }
                // Inside `\uXXXX` (or UTF-16 surrogate pair `\uD800\uDC00`): strict fail-closed.
                if !ch.is_ascii() {
                    return Err(RedactionError::MalformedEncodedText);
                }
                let next_pos = self.escape.len();
                match next_pos {
                    2..=5 | 8..=11 if !ch.is_ascii_hexdigit() => {
                        return Err(RedactionError::MalformedEncodedText);
                    }
                    6 if ch != '\\' => return Err(RedactionError::MalformedEncodedText),
                    7 if ch != 'u' => return Err(RedactionError::MalformedEncodedText),
                    _ => {}
                }
                self.escape.push(ch);
                let bytes = self.escape.as_bytes();
                if bytes.len() < 6 {
                    continue;
                }
                if bytes.len() == 6 {
                    let high = u16::from_str_radix(&self.escape[2..6], 16)
                        .map_err(|_| RedactionError::MalformedEncodedText)?;
                    if (0xdc00..=0xdfff).contains(&high) {
                        return Err(RedactionError::MalformedEncodedText);
                    }
                    if (0xd800..=0xdbff).contains(&high) {
                        continue;
                    }
                } else if bytes.len() < 12 {
                    continue;
                }
                let token = format!("\"{}\"", self.escape);
                let decoded: String = serde_json::from_str(&token)
                    .map_err(|_| RedactionError::MalformedEncodedText)?;
                let decoded = decoded
                    .chars()
                    .next()
                    .ok_or(RedactionError::MalformedEncodedText)?;
                if !self.drop_references.pending.is_empty() {
                    self.drop_references.check_char(decoded, false, mappings)?;
                }
                if self.key {
                    output.push_str(&self.escape);
                } else {
                    self.references.push(
                        decoded,
                        &self.escape,
                        true,
                        mappings,
                        used,
                        &mut output,
                    )?;
                }
                self.escape.clear();
                continue;
            }
            match ch {
                '\\' => self.escape.push(ch),
                '"' => {
                    self.references.flush(&mut output);
                    self.drop_references.pending.clear();
                    self.inside = false;
                    output.push(ch);
                }
                _ => {
                    // RFC 8259 forbids only unescaped C0 control characters (< 0x20);
                    // U+007F and C1 controls (e.g. U+0085 NEL) are valid JSON string chars.
                    if (ch as u32) < 0x20 {
                        return Err(RedactionError::MalformedEncodedText);
                    }
                    if !self.drop_references.pending.is_empty() {
                        self.drop_references.check_char(ch, false, mappings)?;
                    }
                    if self.key {
                        output.push(ch);
                    } else {
                        self.references.push(
                            ch,
                            ch.encode_utf8(&mut [0; 4]),
                            true,
                            mappings,
                            used,
                            &mut output,
                        )?;
                    }
                }
            }
        }
        Ok(output.finish())
    }

    fn finish(&mut self) -> Result<String, RedactionError> {
        if self.escape.starts_with("\\u") {
            return Err(RedactionError::MalformedEncodedText);
        }
        self.references.pending.clear();
        let mut output = std::mem::take(&mut self.references.spelling);
        if output.is_empty() {
            return Ok(std::mem::take(&mut self.escape));
        }
        output.push_str(&self.escape);
        self.escape.clear();
        Ok(output)
    }
}

#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
struct Field {
    kind: u8,
    output: Option<usize>,
    content: Option<usize>,
}

impl Field {
    fn unindexed(self) -> bool {
        self.kind != 5 && self.output.is_none()
    }
}

struct PendingField {
    plain: ReferenceScanner,
    json: JsonScanner,
    plain_tool: bool,
    template: AiStreamDelta,
}

impl PendingField {
    fn finish(mut self) -> Result<Option<AiStreamDelta>, RedactionError> {
        let output =
            if matches!(self.template, AiStreamDelta::ToolCallDelta { .. }) && !self.plain_tool {
                self.json.finish()?
            } else {
                std::mem::take(&mut self.plain.spelling)
            };
        if output.is_empty() {
            return Ok(None);
        }
        *delta_text(&mut self.template).expect("readable template") = output;
        Ok(Some(self.template))
    }
}

fn field(delta: &AiStreamDelta) -> Option<Field> {
    let (kind, output, content) = match delta {
        AiStreamDelta::TextDelta(_) => (0, None, None),
        AiStreamDelta::TextDeltaWithMetadata {
            output_index,
            content_index,
            ..
        } => (0, *output_index, *content_index),
        AiStreamDelta::RefusalDelta(_) => (1, None, None),
        AiStreamDelta::RefusalDeltaWithIndex {
            output_index,
            content_index,
            ..
        } => (1, Some(*output_index), Some(*content_index)),
        AiStreamDelta::ThinkingDelta(_) => (2, None, None),
        AiStreamDelta::ThinkingDeltaWithMetadata {
            output_index,
            content_index,
            ..
        } => (3, *output_index, *content_index),
        AiStreamDelta::ReasoningSummaryDelta {
            output_index,
            content_index,
            ..
        } => (4, *output_index, *content_index),
        AiStreamDelta::ToolCallDelta { index, .. } => (5, Some(*index), None),
        _ => return None,
    };
    Some(Field {
        kind,
        output,
        content,
    })
}

fn delta_text(delta: &mut AiStreamDelta) -> Option<&mut String> {
    match delta {
        AiStreamDelta::TextDelta(text)
        | AiStreamDelta::RefusalDelta(text)
        | AiStreamDelta::ThinkingDelta(text)
        | AiStreamDelta::TextDeltaWithMetadata { text, .. }
        | AiStreamDelta::RefusalDeltaWithIndex { text, .. }
        | AiStreamDelta::ThinkingDeltaWithMetadata { text, .. }
        | AiStreamDelta::ReasoningSummaryDelta { text, .. } => Some(text),
        AiStreamDelta::ToolCallDelta { arguments, .. } => Some(arguments),
        _ => None,
    }
}

fn empty_template(delta: &AiStreamDelta) -> AiStreamDelta {
    // Do not retain chunk-sized text/logprobs, or replay dated token metadata on a flush.
    match delta {
        AiStreamDelta::TextDelta(_) => AiStreamDelta::TextDelta(String::new()),
        AiStreamDelta::RefusalDelta(_) => AiStreamDelta::RefusalDelta(String::new()),
        AiStreamDelta::ThinkingDelta(_) => AiStreamDelta::ThinkingDelta(String::new()),
        AiStreamDelta::TextDeltaWithMetadata {
            output_index,
            content_index,
            ..
        } => AiStreamDelta::TextDeltaWithMetadata {
            text: String::new(),
            logprobs: Vec::new(),
            obfuscation: None,
            output_index: *output_index,
            content_index: *content_index,
        },
        AiStreamDelta::RefusalDeltaWithIndex {
            output_index,
            content_index,
            ..
        } => AiStreamDelta::RefusalDeltaWithIndex {
            text: String::new(),
            output_index: *output_index,
            content_index: *content_index,
        },
        AiStreamDelta::ThinkingDeltaWithMetadata {
            output_index,
            content_index,
            ..
        } => AiStreamDelta::ThinkingDeltaWithMetadata {
            text: String::new(),
            obfuscation: None,
            output_index: *output_index,
            content_index: *content_index,
        },
        AiStreamDelta::ReasoningSummaryDelta {
            output_index,
            content_index,
            ..
        } => AiStreamDelta::ReasoningSummaryDelta {
            text: String::new(),
            obfuscation: None,
            output_index: *output_index,
            content_index: *content_index,
        },
        AiStreamDelta::ToolCallDelta { index, .. } => AiStreamDelta::ToolCallDelta {
            index: *index,
            arguments: String::new(),
        },
        _ => unreachable!("only readable deltas have field templates"),
    }
}

#[derive(Default)]
pub struct StreamRestorer {
    fields: BTreeMap<Field, PendingField>,
    unindexed: Option<Field>,
    used: BTreeSet<String>,
    tool_ids: BTreeMap<usize, String>,
    custom_tool_indices: BTreeSet<usize>,
    custom_tool_ids: BTreeSet<String>,
}

impl StreamRestorer {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn take_restored_references(&mut self) -> Vec<String> {
        std::mem::take(&mut self.used).into_iter().collect()
    }

    fn flush_where(
        &mut self,
        predicate: impl Fn(Field) -> bool,
        output: &mut Vec<AiStreamDelta>,
    ) -> Result<(), RedactionError> {
        let keys: Vec<_> = self
            .fields
            .keys()
            .copied()
            .filter(|key| predicate(*key))
            .collect();
        for key in keys {
            if let Some(pending) = self.fields.remove(&key)
                && let Some(flushed) = pending.finish()?
            {
                output.push(flushed);
            }
            if self.unindexed == Some(key) {
                self.unindexed = None;
            }
        }
        Ok(())
    }

    pub fn push(
        &mut self,
        mut delta: AiStreamDelta,
        mappings: &[Mapping],
    ) -> Result<Vec<AiStreamDelta>, RedactionError> {
        let mut output = Vec::new();
        if let Some(key) = field(&delta) {
            // Legacy unindexed blocks are ordered runs, not one turn-wide text bucket.
            if let Some(previous) = self.unindexed
                && previous != key
            {
                self.flush_where(|field| field == previous, &mut output)?;
            }
            if key.unindexed() {
                self.unindexed = Some(key);
            }
            let plain_tool = key.kind == 5
                && key
                    .output
                    .is_some_and(|index| self.custom_tool_indices.contains(&index));
            let pending = self.fields.entry(key).or_insert_with(|| PendingField {
                plain: ReferenceScanner::default(),
                json: JsonScanner::default(),
                plain_tool,
                template: empty_template(&delta),
            });
            let input = delta_text(&mut delta).expect("readable delta");
            if key.kind == 5 && !pending.plain_tool {
                if let Cow::Owned(restored) = pending.json.push(input, mappings, &mut self.used)? {
                    *input = restored;
                }
            } else {
                pending.plain.text(input, mappings, &mut self.used)?;
            }
            // Even an empty readable delta can carry logprobs or obfuscation.
            output.push(delta);
            return Ok(output);
        }
        match &mut delta {
            AiStreamDelta::ToolCallStart {
                index, id, format, ..
            } => {
                self.flush_where(|key| key.unindexed(), &mut output)?;
                let format_changed = self
                    .fields
                    .get(&Field {
                        kind: 5,
                        output: Some(*index),
                        content: None,
                    })
                    .is_some_and(|pending| pending.plain_tool != format.is_plain_text());
                if format_changed
                    || self
                        .tool_ids
                        .get(index)
                        .is_some_and(|previous| !id.is_empty() && previous != id)
                {
                    self.flush_where(
                        |key| key.kind == 5 && key.output == Some(*index),
                        &mut output,
                    )?;
                }
                if !id.is_empty() {
                    self.tool_ids.insert(*index, id.clone());
                }
                if format.is_plain_text() {
                    self.custom_tool_indices.insert(*index);
                    if !id.is_empty() {
                        self.custom_tool_ids.insert(id.clone());
                    }
                } else {
                    self.custom_tool_indices.remove(index);
                    if !id.is_empty() {
                        self.custom_tool_ids.remove(id.as_str());
                    }
                }
            }
            AiStreamDelta::ToolCallComplete { index, tool_call } => {
                self.flush_where(
                    |key| key.kind == 5 && key.output == Some(*index),
                    &mut output,
                )?;
                let is_plain = tool_call.format.is_plain_text()
                    || self.custom_tool_indices.contains(index)
                    || self.custom_tool_ids.contains(tool_call.id.as_str());
                if is_plain {
                    tool_call.format =
                        stravia_runtime_contract::protocol::ir::ToolArgumentsFormat::PlainText;
                    if !tool_call.id.is_empty() {
                        self.custom_tool_ids
                            .insert(tool_call.id.as_str().to_owned());
                    }
                    text::restore_plain_text(&mut tool_call.arguments, mappings, &mut self.used);
                } else {
                    text::restore_arguments(&mut tool_call.arguments, mappings, &mut self.used)?;
                }
                self.tool_ids.remove(index);
                self.custom_tool_indices.remove(index);
            }
            AiStreamDelta::ItemDone { index, item } => {
                let calls: BTreeSet<_> = item
                    .tool_calls
                    .iter()
                    .flatten()
                    .map(|call| call.id.as_str())
                    .collect();
                let tool_indices: BTreeSet<_> = self
                    .tool_ids
                    .iter()
                    .filter_map(|(tool_index, id)| {
                        calls.contains(id.as_str()).then_some(*tool_index)
                    })
                    .collect();
                self.flush_where(
                    |key| {
                        key.unindexed()
                            || (key.kind != 5 && key.output == Some(*index))
                            || (key.kind == 5
                                && key
                                    .output
                                    .is_some_and(|tool_index| tool_indices.contains(&tool_index)))
                    },
                    &mut output,
                )?;
                if let Some(tool_calls) = item.tool_calls.as_mut() {
                    for call in tool_calls {
                        let matched_custom_index = self
                            .tool_ids
                            .iter()
                            .find_map(|(tool_index, id)| {
                                (id == call.id.as_str()).then_some(*tool_index)
                            })
                            .is_some_and(|tool_index| {
                                self.custom_tool_indices.contains(&tool_index)
                            });
                        if self.custom_tool_ids.remove(call.id.as_str()) || matched_custom_index {
                            call.format =
                                stravia_runtime_contract::protocol::ir::ToolArgumentsFormat::PlainText;
                        }
                    }
                }
                for tool_index in tool_indices {
                    self.tool_ids.remove(&tool_index);
                    self.custom_tool_indices.remove(&tool_index);
                }
                text::restore_item(item, mappings, &mut self.used)?;
            }
            AiStreamDelta::Unknown { raw } => {
                if text::restore_unknown(raw, mappings, &mut self.used)? {
                    self.flush_where(|key| key.unindexed(), &mut output)?;
                }
            }
            AiStreamDelta::PlatformToolActivityStart {
                title, query, url, ..
            } => {
                self.flush_where(|key| key.unindexed(), &mut output)?;
                text::restore_plain_text(title, mappings, &mut self.used);
                if let Some(query) = query {
                    text::restore_plain_text(query, mappings, &mut self.used);
                }
                if let Some(url) = url {
                    text::restore_plain_text(url, mappings, &mut self.used);
                }
            }
            AiStreamDelta::PlatformToolActivityProgress { phase, message, .. } => {
                self.flush_where(|key| key.unindexed(), &mut output)?;
                text::restore_plain_text(phase, mappings, &mut self.used);
                if let Some(message) = message {
                    text::restore_plain_text(message, mappings, &mut self.used);
                }
            }
            AiStreamDelta::PlatformToolActivityDone { title, result, .. } => {
                self.flush_where(|key| key.unindexed(), &mut output)?;
                if let Some(title) = title {
                    text::restore_plain_text(title, mappings, &mut self.used);
                }
                if let Some(result) = result {
                    text::restore_activity_result(result, mappings, &mut self.used);
                }
            }
            AiStreamDelta::ThinkingSignature(_)
            | AiStreamDelta::ProtectedThinkingStart { .. }
            | AiStreamDelta::ToolCallNamespace { .. } => {
                self.flush_where(|key| key.unindexed(), &mut output)?;
            }
            AiStreamDelta::Done { .. }
            | AiStreamDelta::ResponseTerminal { .. }
            | AiStreamDelta::StreamError { .. }
            | AiStreamDelta::UnexpectedEof
            | AiStreamDelta::MessageStart { .. } => {
                self.flush_where(|_| true, &mut output)?;
                self.tool_ids.clear();
                self.custom_tool_indices.clear();
                self.custom_tool_ids.clear();
            }
            _ => {}
        }
        output.push(delta);
        Ok(output)
    }

    pub fn finish(&mut self, _mappings: &[Mapping]) -> Result<Vec<AiStreamDelta>, RedactionError> {
        let mut output = Vec::new();
        self.flush_where(|_| true, &mut output)?;
        self.tool_ids.clear();
        self.custom_tool_indices.clear();
        self.custom_tool_ids.clear();
        Ok(output)
    }
}

#[cfg(test)]
mod tests {
    #[test]
    fn json_scanner_keeps_unknown_escaped_atoms_and_restores_across_every_boundary() {
        let reference = "<!--sr:abcdefghijklmnopqrstuvwxyzab-->";
        let unknown = "<!--sr:zzzzzzzzzzzzzzzzzzzzzzzzzzzz-->";
        let secret = "密钥\"\\\n";
        let mappings = [Mapping {
            reference: reference.into(),
            secret: secret.into(),
            rule_ids: Default::default(),
            last_detected_at: 0,
        }];
        let input = format!(
            "{{\"{reference}\":\"前缀\\u003c!--sr:abcdefghijklmnopqrstuvwxyzab-->尾部\",\"other\":\"\\u003c{}\"}}",
            &unknown[1..],
        );
        let encoded = serde_json::to_string(secret).unwrap();
        let expected = input.replace(
            "\\u003c!--sr:abcdefghijklmnopqrstuvwxyzab-->",
            &encoded[1..encoded.len() - 1],
        );
        for split in input
            .char_indices()
            .map(|(index, _)| index)
            .chain([input.len()])
        {
            let mut scanner = JsonScanner::default();
            let mut used = BTreeSet::new();
            let mut output = String::new();
            for chunk in [&input[..split], &input[split..]] {
                output.push_str(&scanner.push(chunk, &mappings, &mut used).unwrap());
            }
            output.push_str(&scanner.finish().unwrap());
            assert_eq!(output, expected, "split at {split}");
            assert_eq!(used, BTreeSet::from([reference.to_owned()]));
        }
    }

    use super::*;

    #[test]
    fn gemini_response_metadata_preserves_fragmented_client_text() {
        let reference = "<!--sr:abcdefghijklmnopqrstuvwxyzab-->";
        let mappings = [Mapping {
            reference: reference.into(),
            secret: "restored-credential".into(),
            rule_ids: Default::default(),
            last_detected_at: 0,
        }];
        for split in 1..reference.len() {
            let mut restorer = StreamRestorer::new();
            let metadata = AiStreamDelta::Unknown {
                raw: serde_json::json!({
                    "__google_response_metadata": {
                        "responseId": "gemini-response",
                        "modelVersion": "gemini-model"
                    }
                })
                .to_string(),
            };
            let mut client_text = String::new();
            let mut completed_text = None;
            let mut saw_metadata = false;
            for delta in [
                AiStreamDelta::TextDelta(format!("before {}", &reference[..split])),
                metadata.clone(),
                AiStreamDelta::TextDelta(format!("{} after", &reference[split..])),
                AiStreamDelta::ItemDone {
                    index: 0,
                    item: stravia_runtime_contract::protocol::ir::AiItem::output_text(format!(
                        "before {reference} after"
                    )),
                },
                AiStreamDelta::Done {
                    stop_reason: "stop".into(),
                },
            ] {
                for restored in restorer.push(delta, &mappings).unwrap() {
                    match restored {
                        AiStreamDelta::TextDelta(text) => client_text.push_str(&text),
                        AiStreamDelta::ItemDone { item, .. } => {
                            completed_text = item.output_text_ref().map(str::to_owned);
                        }
                        AiStreamDelta::Unknown { raw } => {
                            let AiStreamDelta::Unknown { raw: expected } = &metadata else {
                                unreachable!()
                            };
                            assert_eq!(&raw, expected);
                            saw_metadata = true;
                        }
                        _ => {}
                    }
                }
            }
            assert!(saw_metadata);
            assert_eq!(client_text, "before restored-credential after");
            assert_eq!(completed_text.as_deref(), Some(client_text.as_str()));
            assert_eq!(restorer.take_restored_references(), vec![reference]);
            assert!(restorer.finish(&mappings).unwrap().is_empty());
        }
    }

    #[test]
    fn inline_marker_restoration_preserves_paths_at_every_split() {
        let reference = "<!--sr:abcdefghijklmnopqrstuvwxyzab-->";
        let unknown = "<!--sr:zzzzzzzzzzzzzzzzzzzzzzzzzzzz-->";
        let legacy = "~stravia-secret:0123456789abcdef0123456789abcdef~";
        let mappings = [Mapping {
            reference: reference.into(),
            secret: "stravia".into(),
            rule_ids: Default::default(),
            last_detected_at: 0,
        }];
        let input = format!("前缀<<backend/crates/{reference}-core/src {unknown} {legacy} <!--sr:");
        let expected = input.replace(reference, "stravia");
        for split in input
            .char_indices()
            .map(|(index, _)| index)
            .chain(std::iter::once(input.len()))
        {
            let mut restorer = StreamRestorer::new();
            let mut output = String::new();
            for chunk in [&input[..split], &input[split..]] {
                for delta in restorer
                    .push(AiStreamDelta::TextDelta(chunk.into()), &mappings)
                    .unwrap()
                {
                    let AiStreamDelta::TextDelta(text) = delta else {
                        panic!("unexpected delta");
                    };
                    output.push_str(&text);
                }
            }
            for delta in restorer.finish(&mappings).unwrap() {
                let AiStreamDelta::TextDelta(text) = delta else {
                    panic!("unexpected trailing delta");
                };
                output.push_str(&text);
            }
            assert_eq!(output, expected, "split at {split}");
            assert_eq!(restorer.take_restored_references(), [reference]);
        }
    }

    #[test]
    fn new_vocab_redaction_marker_restores_across_every_split_and_json_escapes() {
        let fresh = marker::new_reference();
        let unknown_fresh = marker::new_reference();
        let legacy = "<!--sr:abcdefghijklmnopqrstuvwxyzab-->";
        let secret = "sk-live-new-\"quoted\"\nvalue";
        let legacy_secret = "sk-legacy-secret";
        let mappings = [
            Mapping {
                reference: fresh.clone(),
                secret: secret.into(),
                rule_ids: Default::default(),
                last_detected_at: 0,
            },
            Mapping {
                reference: legacy.into(),
                secret: legacy_secret.into(),
                rule_ids: Default::default(),
                last_detected_at: 0,
            },
        ];
        // Plain streaming across every UTF-8 char boundary (including `·`)
        let input = format!(
            "前缀<<{fresh} 和 {legacy} 以及 {unknown_fresh} <!-- foo --> <!-- Stravia Secret · "
        );
        let expected = input.replace(&fresh, secret).replace(legacy, legacy_secret);
        for split in input
            .char_indices()
            .map(|(index, _)| index)
            .chain(std::iter::once(input.len()))
        {
            let mut restorer = StreamRestorer::new();
            let mut output = String::new();
            for chunk in [&input[..split], &input[split..]] {
                for delta in restorer
                    .push(AiStreamDelta::TextDelta(chunk.into()), &mappings)
                    .unwrap()
                {
                    let AiStreamDelta::TextDelta(text) = delta else {
                        panic!("unexpected delta");
                    };
                    output.push_str(&text);
                }
            }
            for delta in restorer.finish(&mappings).unwrap() {
                let AiStreamDelta::TextDelta(text) = delta else {
                    panic!("unexpected trailing delta");
                };
                output.push_str(&text);
            }
            assert_eq!(output, expected, "plain split at {split}");
            let restored = restorer.take_restored_references();
            assert!(restored.contains(&fresh));
            assert!(restored.contains(&legacy.to_owned()));
        }

        // JSON streaming with `\u00b7` escaped middle dot
        let escaped_fresh = fresh.replace('·', "\\u00b7");
        let json_input =
            format!(r#"{{"token":"pre {escaped_fresh} post","keep":"{unknown_fresh}"}}"#);
        let encoded_secret = serde_json::to_string(secret).unwrap();
        let expected_json =
            json_input.replace(&escaped_fresh, &encoded_secret[1..encoded_secret.len() - 1]);
        for split in json_input
            .char_indices()
            .map(|(index, _)| index)
            .chain(std::iter::once(json_input.len()))
        {
            let mut scanner = JsonScanner::default();
            let mut used = BTreeSet::new();
            let mut output = String::new();
            for chunk in [&json_input[..split], &json_input[split..]] {
                output.push_str(&scanner.push(chunk, &mappings, &mut used).unwrap());
            }
            output.push_str(&scanner.finish().unwrap());
            assert_eq!(output, expected_json, "json split at {split}");
            assert_eq!(used, BTreeSet::from([fresh.clone()]));
        }
    }

    #[test]
    fn custom_tool_call_restores_plain_text_without_json_escaping() {
        let reference = "<!--sr:abcdefghijklmnopqrstuvwxyzab-->";
        let mappings = [Mapping {
            reference: reference.into(),
            secret: "sk-live-\"quoted\"\nline".into(),
            rule_ids: Default::default(),
            last_detected_at: 0,
        }];
        let mut restorer = StreamRestorer::new();
        let mut output = String::new();
        for delta in [
            AiStreamDelta::ToolCallStart {
                index: 0,
                id: "call_1".into(),
                name: "apply_patch".into(),
                format: stravia_runtime_contract::protocol::ir::ToolArgumentsFormat::PlainText,
            },
            AiStreamDelta::ToolCallDelta {
                index: 0,
                arguments: format!("*** Begin Patch\n+TOKEN={reference}\n"),
            },
            AiStreamDelta::ToolCallDelta {
                index: 0,
                arguments: "*** End Patch".into(),
            },
        ] {
            for restored in restorer.push(delta, &mappings).unwrap() {
                if let AiStreamDelta::ToolCallDelta { arguments, .. } = restored {
                    output.push_str(&arguments);
                }
            }
        }
        for restored in restorer.finish(&mappings).unwrap() {
            if let AiStreamDelta::ToolCallDelta { arguments, .. } = restored {
                output.push_str(&arguments);
            }
        }
        assert_eq!(
            output,
            "*** Begin Patch\n+TOKEN=sk-live-\"quoted\"\nline\n*** End Patch"
        );
        assert_eq!(restorer.take_restored_references(), [reference]);
    }

    #[test]
    fn custom_tool_complete_followed_by_item_done_preserves_plain_text_without_race() {
        use stravia_runtime_contract::protocol::ir::{AiItem, ToolArgumentsFormat, ToolCall};

        let reference = "<!--sr:abcdefghijklmnopqrstuvwxyzab-->";
        let mappings = [Mapping {
            reference: reference.into(),
            secret: "sk-live-secret".into(),
            rule_ids: Default::default(),
            last_detected_at: 0,
        }];
        let raw_bash = format!("echo \"\\${{p}}view.cjs\" && token={reference}");
        let expected = "echo \"\\${p}view.cjs\" && token=sk-live-secret";

        let mut restorer = StreamRestorer::new();
        restorer
            .push(
                AiStreamDelta::ToolCallStart {
                    index: 0,
                    id: "call_custom".into(),
                    name: "exec".into(),
                    format: ToolArgumentsFormat::PlainText,
                },
                &mappings,
            )
            .unwrap();
        let completed = restorer
            .push(
                AiStreamDelta::ToolCallComplete {
                    index: 0,
                    tool_call: ToolCall::plain_text("call_custom", "exec", raw_bash.clone()),
                },
                &mappings,
            )
            .unwrap();
        assert!(matches!(
            completed.last(),
            Some(AiStreamDelta::ToolCallComplete { tool_call, .. }) if tool_call.arguments == expected
        ));

        // Even if a subsequent ItemDone arrives after ToolCallComplete (and even if
        // its ToolCall had default format), StreamRestorer still restores it as PlainText.
        let done = restorer
            .push(
                AiStreamDelta::ItemDone {
                    index: 0,
                    item: AiItem::function_call(ToolCall {
                        id: "call_custom".into(),
                        name: "exec".into(),
                        arguments: raw_bash,
                        format: ToolArgumentsFormat::Json,
                    }),
                },
                &mappings,
            )
            .unwrap();
        assert!(matches!(
            done.last(),
            Some(AiStreamDelta::ItemDone { item, .. })
                if item.tool_calls.as_ref().unwrap()[0].arguments == expected
                    && item.tool_calls.as_ref().unwrap()[0].format.is_plain_text()
        ));
    }

    #[test]
    fn json_scanner_allows_non_unicode_illegal_escapes_but_fails_closed_on_broken_unicode() {
        let reference = "<!--sr:abcdefghijklmnopqrstuvwxyzab-->";
        let mappings = [Mapping {
            reference: reference.into(),
            secret: "sk-live-secret".into(),
            rule_ids: Default::default(),
            last_detected_at: 0,
        }];

        // Non-`\u` illegal escapes (`\$`, `\d`) pass through while restoring references.
        let mut scanner = JsonScanner::default();
        let mut used = BTreeSet::new();
        let input = format!("{{\"cmd\":\"echo \\${{p}} && rg \\d+ {reference}\"}}");
        let out = scanner.push(&input, &mappings, &mut used).unwrap();
        assert_eq!(out, "{\"cmd\":\"echo \\${p} && rg \\d+ sk-live-secret\"}");
        assert!(used.contains(reference));

        // Broken `\u`, lone surrogate, unclosed `\u` at EOF, and control char fail closed.
        for bad in [
            "{\"k\":\"\\u002\"}",
            "{\"k\":\"\\uZZZZ\"}",
            "{\"k\":\"\\uD800\"}",
            "{\"k\":\"\\uD800\\u0041\"}",
            "{\"k\":\"a\x00b\"}",
        ] {
            let mut scanner = JsonScanner::default();
            let mut used = BTreeSet::new();
            assert!(
                matches!(
                    scanner.push(bad, &mappings, &mut used),
                    Err(RedactionError::MalformedEncodedText)
                ),
                "expected MalformedEncodedText for {bad:?}"
            );
        }

        // Unclosed `\u00` at stream EOF must fail closed on finish().
        let mut scanner = JsonScanner::default();
        let mut used = BTreeSet::new();
        scanner
            .push("{\"k\":\"\\u00", &mappings, &mut used)
            .unwrap();
        assert!(matches!(
            scanner.finish(),
            Err(RedactionError::MalformedEncodedText)
        ));
    }

    #[test]
    fn stream_restorer_isolates_parallel_mixed_tools_item_done_index_and_format_upgrade() {
        use stravia_runtime_contract::protocol::ir::{AiItem, ToolArgumentsFormat, ToolCall};

        let reference = "<!--sr:abcdefghijklmnopqrstuvwxyzab-->";
        let secret = "sec-\"q\"\\s\nline";
        let mappings = [Mapping {
            reference: reference.into(),
            secret: secret.into(),
            rule_ids: Default::default(),
            last_detected_at: 0,
        }];

        // 1. Concurrent PlainText (tool index 0) + Json (tool index 1), with a text
        // ItemDone { index: 0 } arriving mid-stream before the custom tool finishes.
        let mut restorer = StreamRestorer::default();
        let _ = restorer
            .push(
                AiStreamDelta::ToolCallStart {
                    index: 0,
                    id: "c_custom".into(),
                    name: "exec".into(),
                    format: ToolArgumentsFormat::PlainText,
                },
                &mappings,
            )
            .unwrap();
        let _ = restorer
            .push(
                AiStreamDelta::ToolCallStart {
                    index: 1,
                    id: "c_fn".into(),
                    name: "run_cmd".into(),
                    format: ToolArgumentsFormat::Json,
                },
                &mappings,
            )
            .unwrap();
        // Text ItemDone with output index 0 must NOT remove custom tool index 0.
        let _ = restorer
            .push(
                AiStreamDelta::ItemDone {
                    index: 0,
                    item: AiItem::output_text("hello"),
                },
                &mappings,
            )
            .unwrap();
        let plain_delta = restorer
            .push(
                AiStreamDelta::ToolCallDelta {
                    index: 0,
                    arguments: format!("echo {reference}"),
                },
                &mappings,
            )
            .unwrap();
        assert!(matches!(
            plain_delta.as_slice(),
            [AiStreamDelta::ToolCallDelta { index: 0, arguments }] if arguments == &format!("echo {secret}")
        ));

        // Parallel mixed ItemDone containing BOTH c_custom and c_fn: c_fn MUST stay Json!
        let mut mixed_item = AiItem::function_call(ToolCall::plain_text(
            "c_custom",
            "exec",
            format!("echo {reference}"),
        ));
        mixed_item.tool_calls.as_mut().unwrap().push(ToolCall {
            id: "c_fn".into(),
            name: "run_cmd".into(),
            arguments: format!(r#"{{"cmd":"{reference}"}}"#),
            format: ToolArgumentsFormat::Json,
        });
        let done = restorer
            .push(
                AiStreamDelta::ItemDone {
                    index: 1,
                    item: mixed_item,
                },
                &mappings,
            )
            .unwrap();
        let item = done
            .into_iter()
            .find_map(|d| match d {
                AiStreamDelta::ItemDone { item, .. } => Some(item),
                _ => None,
            })
            .expect("ItemDone emitted");
        let calls = item.tool_calls.unwrap();
        assert!(calls[0].format.is_plain_text());
        assert_eq!(calls[0].arguments, format!("echo {secret}"));
        assert!(!calls[1].format.is_plain_text());
        let parsed: serde_json::Value = serde_json::from_str(&calls[1].arguments)
            .expect("Json tool call in mixed ItemDone must remain valid JSON");
        assert_eq!(parsed["cmd"], secret);

        // 2. Repeated ToolCallStart upgrading Json -> PlainText flushes PendingField cleanly.
        let mut upgrader = StreamRestorer::default();
        let _ = upgrader
            .push(
                AiStreamDelta::ToolCallStart {
                    index: 0,
                    id: "c_up".into(),
                    name: "exec".into(),
                    format: ToolArgumentsFormat::Json,
                },
                &mappings,
            )
            .unwrap();
        let _ = upgrader
            .push(
                AiStreamDelta::ToolCallDelta {
                    index: 0,
                    arguments: r#"{"a":"<!--sr"#.into(),
                },
                &mappings,
            )
            .unwrap();
        let upgraded = upgrader
            .push(
                AiStreamDelta::ToolCallStart {
                    index: 0,
                    id: "c_up".into(),
                    name: "exec".into(),
                    format: ToolArgumentsFormat::PlainText,
                },
                &mappings,
            )
            .unwrap();
        assert!(upgraded.iter().any(|d| matches!(
            d,
            AiStreamDelta::ToolCallDelta { index: 0, arguments } if arguments == "<!--sr"
        )));
        let after = upgrader
            .push(
                AiStreamDelta::ToolCallDelta {
                    index: 0,
                    arguments: reference.into(),
                },
                &mappings,
            )
            .unwrap();
        assert!(matches!(
            after.as_slice(),
            [AiStreamDelta::ToolCallDelta { index: 0, arguments }] if arguments == secret
        ));
    }

    #[test]
    fn json_scanner_matches_rfc8259_c1_and_dual_view_illegal_escape_boundaries() {
        let reference = "<!--sr:abcdefghijklmnopqrstuvwxyzab-->";
        let mappings = [Mapping {
            reference: reference.into(),
            secret: "sk-live-secret".into(),
            rule_ids: Default::default(),
            last_detected_at: 0,
        }];

        // Legal RFC 8259 C1 characters (U+0085 NEL, U+007F DEL) must pass.
        for ch in ['\u{007f}', '\u{0085}'] {
            let mut scanner = JsonScanner::default();
            let mut used = BTreeSet::new();
            let input = format!("{{\"k\":\"a{ch}b {reference}\"}}");
            let out = scanner.push(&input, &mappings, &mut used).unwrap();
            assert_eq!(out, format!("{{\"k\":\"a{ch}b sk-live-secret\"}}"));
        }

        // Obfuscated reference hidden via non-`\u` illegal escape must fail closed,
        // including when preceded by a partial `<!--sr:` prefix before `\<`.
        for obfuscated in [
            format!("{{\"k\":\"\\{reference}\"}}"),
            format!("{{\"k\":\"<!--sr\\:{}\"}}", &reference[7..]),
            format!("{{\"cmd\":\"<!--sr:\\{reference}\"}}"),
        ] {
            let mut scanner = JsonScanner::default();
            let mut used = BTreeSet::new();
            let mut saw_err = false;
            for ch in obfuscated.chars() {
                if let Err(err) = scanner.push(&ch.to_string(), &mappings, &mut used) {
                    assert!(matches!(err, RedactionError::MalformedEncodedText));
                    saw_err = true;
                    break;
                }
            }
            if !saw_err {
                assert!(
                    matches!(scanner.finish(), Err(RedactionError::MalformedEncodedText)),
                    "obfuscated streaming reference must fail closed: {obfuscated:?}"
                );
            }

            // Non-streaming restore must match and also fail closed.
            let mut non_stream_resp =
                stravia_runtime_contract::protocol::ir::AiResponse::new("r_obf", "m1");
            non_stream_resp.items.push(
                stravia_runtime_contract::protocol::ir::AiItem::function_call(
                    stravia_runtime_contract::protocol::ir::ToolCall {
                        id: "c_obf".into(),
                        name: "run_cmd".into(),
                        arguments: obfuscated.clone(),
                        format: stravia_runtime_contract::protocol::ir::ToolArgumentsFormat::Json,
                    },
                ),
            );
            assert!(
                matches!(
                    text::restore_response(&mut non_stream_resp, &mappings),
                    Err(RedactionError::MalformedEncodedText)
                ),
                "non-streaming must also fail closed for {obfuscated:?}"
            );
        }

        // Clean reference immediately following a benign illegal escape (`\<` or `<!--sr:\d`)
        // must NOT trigger false-positive 500s and must match non-streaming restore exactly.
        for (input, expected) in [
            (
                format!("{{\"cmd\":\"\\<{reference}\"}}"),
                r#"{"cmd":"\<sk-live-secret"}"#,
            ),
            (
                format!("{{\"cmd\":\"<!--sr:\\d{reference}\"}}"),
                r#"{"cmd":"<!--sr:\dsk-live-secret"}"#,
            ),
        ] {
            // Single-shot streaming
            let mut scanner = JsonScanner::default();
            let mut used = BTreeSet::new();
            let mut out = scanner
                .push(&input, &mappings, &mut used)
                .unwrap()
                .into_owned();
            out.push_str(&scanner.finish().unwrap());
            assert_eq!(
                out, expected,
                "single-shot streaming mismatch for {input:?}"
            );
            assert!(used.contains(reference));

            // Char-by-char streaming
            let mut char_scanner = JsonScanner::default();
            let mut char_used = BTreeSet::new();
            let mut char_out = String::new();
            for ch in input.chars() {
                char_out.push_str(
                    &char_scanner
                        .push(&ch.to_string(), &mappings, &mut char_used)
                        .unwrap(),
                );
            }
            char_out.push_str(&char_scanner.finish().unwrap());
            assert_eq!(
                char_out, expected,
                "char-by-char streaming mismatch for {input:?}"
            );
            assert!(char_used.contains(reference));

            // Non-streaming parity check
            let mut resp = stravia_runtime_contract::protocol::ir::AiResponse::new("r_clean", "m1");
            resp.items.push(
                stravia_runtime_contract::protocol::ir::AiItem::function_call(
                    stravia_runtime_contract::protocol::ir::ToolCall {
                        id: "c_clean".into(),
                        name: "run_cmd".into(),
                        arguments: input.clone(),
                        format: stravia_runtime_contract::protocol::ir::ToolArgumentsFormat::Json,
                    },
                ),
            );
            text::restore_response(&mut resp, &mappings).unwrap();
            assert_eq!(
                resp.items[0].tool_calls.as_ref().unwrap()[0].arguments,
                expected,
                "non-streaming mismatch for {input:?}"
            );
        }
    }
}
