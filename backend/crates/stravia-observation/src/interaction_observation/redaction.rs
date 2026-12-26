use std::{borrow::Cow, collections::BTreeSet};

use serde::{Deserialize, Serialize};
use serde_json::Value;
use sha2::{Digest, Sha256};
use stravia_credential_protection::marker;

pub const REDACTED: &str = "***";

fn is_user_input_item(item: &stravia_runtime_contract::protocol::ir::AiItem) -> bool {
    use stravia_runtime_contract::protocol::ir::{MessageContent, Role};
    if item.role != Role::User {
        return false;
    }
    match &item.content {
        MessageContent::Text(_) => true,
        // 纯工具结果载体（例如 Anthropic 的 role=user + tool_result 块）属于工具续跑，不是用户输入。
        MessageContent::Blocks(blocks) => {
            blocks.is_empty() || blocks.iter().any(|block| !block.is_tool_result())
        }
    }
}

/// 本轮用户 items 的完整有序文本单元；与 Turn Chain 使用同一拆分函数，摘要因此一致。
///
/// 从最后一个用户输入 item 向前扫描至本轮边界（`Assistant`、`Tool` 或纯 `tool_result` 的 `User`），
/// 跳过夹在同轮用户输入之间的 `System`/`Developer` 上下文注入（不收录其文本，也不截断本轮）。
pub fn user_input_units(
    items: &[stravia_runtime_contract::protocol::ir::AiItem],
) -> Option<Vec<String>> {
    use stravia_runtime_contract::protocol::ir::{
        Role,
        content::{ContentUnitBody, item_content_units},
    };
    let end = items.iter().rposition(is_user_input_item)?;
    let mut start = end;
    while start > 0 {
        let prev = &items[start - 1];
        if is_user_input_item(prev) || matches!(prev.role, Role::System | Role::Developer) {
            start -= 1;
        } else {
            break;
        }
    }
    let texts: Vec<String> = items[start..=end]
        .iter()
        .filter(|item| is_user_input_item(item))
        .flat_map(item_content_units)
        .filter_map(|unit| match unit.body {
            ContentUnitBody::Text(text) => Some(text.to_owned()),
            ContentUnitBody::Json(_) => None,
        })
        .collect();
    (!texts.is_empty()).then_some(texts)
}

// Shared only by a Run and its trace handles. Deliberately has no Debug implementation.
#[derive(Clone, Default)]
pub struct ProtectedSecrets(std::sync::Arc<parking_lot::RwLock<Vec<ProtectedSecret>>>);

enum SecretText {
    Owned(String),
    Mapping(stravia_credential_protection::store::MappingSnapshot, usize),
}

struct ProtectedSecret {
    raw: SecretText,
    json: Option<String>,
    /// 弱秘密只在词边界处遮罩，与出站替换同一判定，避免 `pass` 把 `password` 拆开。
    weak: bool,
}

impl ProtectedSecret {
    fn new(raw: SecretText) -> Self {
        let text = match &raw {
            SecretText::Owned(text) => text.as_str(),
            SecretText::Mapping(snapshot, index) => snapshot[*index].secret.as_str(),
        };
        let weak = stravia_credential_protection::strength::is_weak(text);
        let json = text
            .bytes()
            .any(|b| b < 0x20 || b == b'"' || b == b'\\')
            .then(|| {
                let encoded = serde_json::to_string(text).expect("string serialization");
                encoded[1..encoded.len() - 1].to_owned()
            });
        Self { raw, json, weak }
    }

    fn raw(&self) -> &str {
        match &self.raw {
            SecretText::Owned(text) => text,
            SecretText::Mapping(snapshot, index) => &snapshot[*index].secret,
        }
    }
}

impl ProtectedSecrets {
    pub fn from_snapshot(
        snapshot: stravia_credential_protection::store::MappingSnapshot,
        scope: &stravia_credential_protection::policy::RuleScope,
    ) -> Self {
        let protected = Self::default();
        protected.register_snapshot_filtered(snapshot, |mapping| scope.allows(mapping));
        protected
    }

    fn register_snapshot_filtered(
        &self,
        snapshot: stravia_credential_protection::store::MappingSnapshot,
        allows: impl Fn(&stravia_credential_protection::store::Mapping) -> bool,
    ) {
        let mut values = self.0.write();
        for (index, mapping) in snapshot.iter().enumerate() {
            if !mapping.secret.is_empty()
                && allows(mapping)
                && !values.iter().any(|value| value.raw() == mapping.secret)
            {
                values.push(ProtectedSecret::new(SecretText::Mapping(
                    snapshot.clone(),
                    index,
                )));
            }
        }
        values.sort_unstable_by_key(|value| std::cmp::Reverse(value.raw().len()));
    }

    pub fn register<'a>(&self, secrets: impl IntoIterator<Item = &'a str>) {
        let mut values = self.0.write();
        for secret in secrets {
            if !secret.is_empty() && !values.iter().any(|value| value.raw() == secret) {
                values.push(ProtectedSecret::new(SecretText::Owned(secret.to_owned())));
            }
        }
        values.sort_unstable_by_key(|value| std::cmp::Reverse(value.raw().len()));
    }

    pub fn is_empty(&self) -> bool {
        self.0.read().is_empty()
    }

    /// 已注册明文的稳定指纹；用于内容端点 ETag，映射新增或消失都会改变结果。
    pub fn version(&self) -> [u8; 32] {
        let values = self.0.read();
        let mut raws: Vec<&str> = values.iter().map(ProtectedSecret::raw).collect();
        raws.sort_unstable();
        let mut hasher = Sha256::new();
        for raw in raws {
            hasher.update(raw.as_bytes());
            hasher.update([0]);
        }
        hasher.finalize().into()
    }

    pub fn text(&self, text: &mut String) {
        if self.0.read().is_empty() {
            return;
        }
        self.text_inner(text, 0);
    }

    fn text_inner(&self, text: &mut String, depth: usize) {
        if depth < 16 && text.contains('\\') {
            // Only objects, arrays and strings can contain a backslash in valid JSON;
            // skip parsing large escaped payloads that cannot be JSON.
            let trimmed = text.trim_start();
            let json_shaped =
                trimmed.starts_with('{') || trimmed.starts_with('[') || trimmed.starts_with('"');
            if json_shaped && let Ok(mut value) = serde_json::from_str::<Value>(text) {
                self.value_inner(&mut value, depth + 1);
                *text = serde_json::to_string(&value).expect("diagnostic JSON serialization");
            } else if !json_shaped && text.starts_with("data:") {
                *text = text
                    .split_inclusive('\n')
                    .map(|line| {
                        if let Some(data) = line.strip_prefix("data:") {
                            let mut data = data.trim_end_matches(['\r', '\n']).to_owned();
                            self.text_inner(&mut data, depth + 1);
                            format!(
                                "data:{data}{}",
                                &line[line.trim_end_matches(['\r', '\n']).len()..]
                            )
                        } else {
                            line.to_owned()
                        }
                    })
                    .collect();
            }
        }
        let values = self.0.read();
        redact_protected_literals(text, &values);
    }

    pub fn value(&self, value: &mut Value) {
        if !self.0.read().is_empty() {
            self.value_inner(value, 0);
        }
    }

    fn value_inner(&self, value: &mut Value, depth: usize) {
        match value {
            Value::String(text) => self.text_inner(text, depth),
            Value::Array(values) => values
                .iter_mut()
                .for_each(|value| self.value_inner(value, depth)),
            Value::Object(values) => values
                .values_mut()
                .for_each(|value| self.value_inner(value, depth)),
            _ => {}
        }
    }
}

fn redact_protected_literals(text: &mut String, values: &[ProtectedSecret]) {
    let Some(first_marker) = marker::find_reference(text) else {
        for secret in values {
            redact_protected_literal(text, secret.raw(), secret.weak);
            // Wire and tool argument strings may contain another serialized JSON layer.
            if let Some(json) = &secret.json {
                redact_protected_literal(text, json, secret.weak);
            }
        }
        return;
    };

    let mut output = String::with_capacity(text.len());
    let mut cursor = 0usize;
    let mut next_marker = Some(first_marker);
    while let Some((offset, reference)) = next_marker {
        let marker_start = cursor + offset;
        let mut unprotected = text[cursor..marker_start].to_owned();
        for secret in values {
            redact_protected_literal(&mut unprotected, secret.raw(), secret.weak);
            if let Some(json) = &secret.json {
                redact_protected_literal(&mut unprotected, json, secret.weak);
            }
        }
        output.push_str(&unprotected);
        output.push_str(reference);
        cursor = marker_start + reference.len();
        next_marker = marker::find_reference(&text[cursor..]);
    }

    let mut unprotected = text[cursor..].to_owned();
    for secret in values {
        redact_protected_literal(&mut unprotected, secret.raw(), secret.weak);
        if let Some(json) = &secret.json {
            redact_protected_literal(&mut unprotected, json, secret.weak);
        }
    }
    output.push_str(&unprotected);
    *text = output;
}

fn redact_protected_literal(text: &mut String, secret: &str, weak: bool) {
    if !text.contains(secret) {
        return;
    }
    if !weak {
        *text = text.replace(secret, REDACTED);
        return;
    }
    let mut output = String::with_capacity(text.len());
    let mut copied = 0;
    let mut search = 0;
    while let Some(offset) = text[search..].find(secret) {
        let start = search + offset;
        let end = start + secret.len();
        if stravia_credential_protection::strength::at_word_boundary(text, start, end) {
            output.push_str(&text[copied..start]);
            output.push_str(REDACTED);
            copied = end;
            search = end;
        } else {
            // 只越过首字符：越过整个未命中的位置会漏掉与它重叠的合法命中。
            search = start + text[start..].chars().next().map_or(1, char::len_utf8);
        }
    }
    output.push_str(&text[copied..]);
    *text = output;
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RedactionKind {
    CredentialHeader,
    UrlUserinfo,
    CredentialQuery,
    CredentialField,
    CredentialText,
    MediaExternalized,
    MediaUnrecoverable,
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct RedactionReport {
    kinds: BTreeSet<RedactionKind>,
}

impl RedactionReport {
    pub fn merge(&mut self, other: Self) {
        self.kinds.extend(other.kinds);
    }

    fn record(&mut self, kind: RedactionKind) {
        self.kinds.insert(kind);
    }
}

pub fn redact_value(value: &mut Value) -> RedactionReport {
    let mut report = RedactionReport::default();
    redact_value_node(value, &mut report);
    report
}

const CONNECT_PROMPT_PREFIX: &str = "/api/v1/connect-clients/prompts/";

/// 脱敏绝对或相对 URL 中的凭据及临时票据，保留后续路径和非敏感参数。
pub fn redact_url(value: &str) -> (String, RedactionReport) {
    let mut report = RedactionReport::default();
    let (mut url, relative) = match reqwest::Url::parse(value) {
        Ok(url) => (url, false),
        Err(_) if value.starts_with('/') => {
            let Ok(url) = reqwest::Url::parse(&format!("http://redaction.invalid{value}")) else {
                return (value.to_owned(), report);
            };
            (url, true)
        }
        Err(_) => return (value.to_owned(), report),
    };

    for prefix in [
        "/v1/artifacts/downloads/",
        CONNECT_PROMPT_PREFIX,
        "/worker/v1/streams/",
        "/worker/v1/transfers/",
    ] {
        if let Some(start) = url.path().find(prefix) {
            let prefix_end = start + prefix.len();
            if url.path().len() > prefix_end {
                let tail = &url.path()[prefix_end..];
                let path = match tail.find('/') {
                    Some(slash) => {
                        format!("{}{REDACTED}{}", &url.path()[..prefix_end], &tail[slash..])
                    }
                    None => format!("{}{REDACTED}", &url.path()[..prefix_end]),
                };
                url.set_path(&path);
                report.record(RedactionKind::CredentialText);
            }
        }
    }
    let scrubbed = crate::seam::scrub_upload_grants(url.as_str());
    if scrubbed != url.as_str()
        && let Ok(scrubbed_url) = reqwest::Url::parse(&scrubbed)
    {
        url = scrubbed_url;
        report.record(RedactionKind::CredentialText);
    }
    if !url.username().is_empty() || url.password().is_some() {
        let _ = url.set_username(REDACTED);
        if url.password().is_some() {
            let _ = url.set_password(Some(REDACTED));
        }
        report.record(RedactionKind::UrlUserinfo);
    }

    let pairs: Vec<(String, String)> = url
        .query_pairs()
        .map(|(key, value)| (key.into_owned(), value.into_owned()))
        .collect();
    if pairs.iter().any(|(key, _)| is_credential_key(key)) {
        let mut query = url.query_pairs_mut();
        query.clear();
        for (key, value) in pairs {
            if is_credential_key(&key) {
                query.append_pair(&key, REDACTED);
                report.record(RedactionKind::CredentialQuery);
            } else {
                query.append_pair(&key, &value);
            }
        }
    }

    let output = if relative {
        let mut output = url.path().to_owned();
        if let Some(query) = url.query() {
            output.push('?');
            output.push_str(query);
        }
        if let Some(fragment) = url.fragment() {
            output.push('#');
            output.push_str(fragment);
        }
        output
    } else {
        url.into()
    };
    let output = redact_standalone_secrets(Cow::Owned(output), &mut report).into_owned();
    (output, report)
}

pub fn redact_text(message: &str) -> String {
    redact_text_with_report(message).0.into_owned()
}

fn redact_structured_text(text: &mut String, report: &mut RedactionReport) {
    if let Some((redacted, embedded_report)) =
        redact_embedded_json(text).or_else(|| redact_sse_json(text))
    {
        *text = redacted;
        report.merge(embedded_report);
        return;
    }
    let (redacted_url, url_report) = redact_url(text);
    if !url_report.kinds.is_empty() {
        *text = redacted_url;
        report.merge(url_report);
    } else {
        let (redacted, text_report) = redact_text_with_report(text);
        if let Cow::Owned(redacted) = redacted {
            *text = redacted;
        }
        report.merge(text_report);
    }
}

fn redact_text_with_report(message: &str) -> (Cow<'_, str>, RedactionReport) {
    let mut redacted = crate::seam::scrub_upload_grants(message);
    let mut report = RedactionReport::default();
    if redacted != message {
        report.record(RedactionKind::CredentialText);
    }
    let (quoted, quoted_report) = redact_quoted_credential_fields(&redacted);
    report.merge(quoted_report);
    if let Cow::Owned(quoted) = quoted {
        redacted = Cow::Owned(quoted);
    }
    if let Cow::Owned(credentials) = redact_credential_text(&redacted, &mut report) {
        redacted = Cow::Owned(credentials);
    }
    let (form, form_report) = redact_form_encoded(&redacted);
    report.merge(form_report);
    if let Cow::Owned(form) = form {
        redacted = Cow::Owned(form);
    }
    (redacted, report)
}

fn redact_quoted_credential_fields(message: &str) -> (Cow<'_, str>, RedactionReport) {
    let bytes = message.as_bytes();
    let mut report = RedactionReport::default();
    let mut output = String::new();
    let mut copied_through = 0usize;
    let mut cursor = 0usize;

    while cursor < bytes.len() {
        if bytes[cursor] != b'"' {
            cursor += 1;
            continue;
        }
        let Some(key_end) = quoted_value_end(bytes, cursor, b'"') else {
            break;
        };
        let Ok(key) = serde_json::from_str::<String>(&message[cursor..key_end]) else {
            cursor = key_end;
            continue;
        };
        if !is_credential_key(&key) {
            cursor = key_end;
            continue;
        }

        let mut separator = key_end;
        while separator < bytes.len() && bytes[separator].is_ascii_whitespace() {
            separator += 1;
        }
        if bytes.get(separator) != Some(&b':') {
            cursor = key_end;
            continue;
        }
        let mut value_start = separator + 1;
        while value_start < bytes.len() && bytes[value_start].is_ascii_whitespace() {
            value_start += 1;
        }
        if value_start == bytes.len() {
            break;
        }

        let (replacement_start, replacement_end, replacement) = match bytes[value_start] {
            quote @ (b'"' | b'\'') => match quoted_value_end(bytes, value_start, quote) {
                Some(end) => (
                    value_start,
                    end,
                    if quote == b'"' { "\"***\"" } else { "'***'" },
                ),
                None => (
                    value_start,
                    bytes.len(),
                    if quote == b'"' { "\"***" } else { "'***" },
                ),
            },
            b'{' | b'[' => (
                value_start,
                structured_value_end(bytes, value_start),
                REDACTED,
            ),
            _ => {
                let end = bytes[value_start..]
                    .iter()
                    .position(|byte| {
                        byte.is_ascii_whitespace() || matches!(*byte, b',' | b'}' | b']')
                    })
                    .map_or(bytes.len(), |offset| value_start + offset);
                (value_start, end, REDACTED)
            }
        };

        if output.capacity() == 0 {
            output.reserve_exact(message.len());
        }
        output.push_str(&message[copied_through..replacement_start]);
        output.push_str(replacement);
        copied_through = replacement_end;
        cursor = replacement_end;
        report.record(RedactionKind::CredentialField);
    }

    if report.kinds.is_empty() {
        return (Cow::Borrowed(message), report);
    }
    output.push_str(&message[copied_through..]);
    (Cow::Owned(output), report)
}

pub(crate) fn quoted_value_end(bytes: &[u8], start: usize, quote: u8) -> Option<usize> {
    let mut cursor = start + 1;
    while cursor < bytes.len() {
        match bytes[cursor] {
            b'\\' => cursor = (cursor + 2).min(bytes.len()),
            byte if byte == quote => return Some(cursor + 1),
            _ => cursor += 1,
        }
    }
    None
}

fn structured_value_end(bytes: &[u8], start: usize) -> usize {
    let mut delimiters = Vec::with_capacity(4);
    delimiters.push(if bytes[start] == b'{' { b'}' } else { b']' });
    let mut cursor = start + 1;
    while cursor < bytes.len() {
        match bytes[cursor] {
            quote @ (b'"' | b'\'') => {
                let Some(end) = quoted_value_end(bytes, cursor, quote) else {
                    return bytes.len();
                };
                cursor = end;
            }
            b'{' => {
                delimiters.push(b'}');
                cursor += 1;
            }
            b'[' => {
                delimiters.push(b']');
                cursor += 1;
            }
            byte if delimiters.last() == Some(&byte) => {
                delimiters.pop();
                cursor += 1;
                if delimiters.is_empty() {
                    return cursor;
                }
            }
            _ => cursor += 1,
        }
    }
    bytes.len()
}

fn redact_form_encoded(value: &str) -> (Cow<'_, str>, RedactionReport) {
    let report = RedactionReport::default();
    if !value.contains('=') {
        return (Cow::Borrowed(value), report);
    }
    if marker::find_reference(value).is_some() {
        if has_whitespace_outside_markers(value) {
            return (Cow::Borrowed(value), report);
        }
        return redact_form_encoded_with_markers(value);
    }
    if value.contains(char::is_whitespace) {
        return (Cow::Borrowed(value), report);
    }
    redact_form_encoded_without_markers(value)
}

fn has_whitespace_outside_markers(value: &str) -> bool {
    let mut cursor = 0usize;
    while let Some((offset, reference)) = marker::find_reference(&value[cursor..]) {
        let marker_start = cursor + offset;
        if value[cursor..marker_start].contains(char::is_whitespace) {
            return true;
        }
        cursor = marker_start + reference.len();
    }
    value[cursor..].contains(char::is_whitespace)
}

fn redact_form_encoded_without_markers(value: &str) -> (Cow<'_, str>, RedactionReport) {
    let mut report = RedactionReport::default();
    let Ok(mut url) = reqwest::Url::parse(&format!("http://redaction.invalid/?{value}")) else {
        return (Cow::Borrowed(value), report);
    };
    let pairs: Vec<(String, String)> = url
        .query_pairs()
        .map(|(key, value)| (key.into_owned(), value.into_owned()))
        .collect();
    if !pairs.iter().any(|(key, _)| is_credential_key(key)) {
        return (Cow::Borrowed(value), report);
    }
    {
        let mut query = url.query_pairs_mut();
        query.clear();
        for (key, field_value) in pairs {
            if is_credential_key(&key) {
                query.append_pair(&key, REDACTED);
                report.record(RedactionKind::CredentialField);
            } else {
                query.append_pair(&key, &field_value);
            }
        }
    }
    (
        Cow::Owned(url.query().unwrap_or_default().to_owned()),
        report,
    )
}

fn redact_form_encoded_with_markers(value: &str) -> (Cow<'_, str>, RedactionReport) {
    let mut output = String::new();
    let mut report = RedactionReport::default();
    let mut position = 0;
    let mut copied_through = 0;
    for part in value.split_inclusive('&') {
        let component = part.strip_suffix('&').unwrap_or(part);
        let (redacted, component_report) = redact_form_component_with_markers(component);
        if let Cow::Owned(redacted) = redacted {
            if output.capacity() == 0 {
                output.reserve_exact(value.len());
            }
            output.push_str(&value[copied_through..position]);
            output.push_str(&redacted);
            copied_through = position + component.len();
        }
        position += part.len();
        report.merge(component_report);
    }
    if copied_through == 0 {
        (Cow::Borrowed(value), report)
    } else {
        output.push_str(&value[copied_through..]);
        (Cow::Owned(output), report)
    }
}

fn redact_form_component_with_markers(component: &str) -> (Cow<'_, str>, RedactionReport) {
    if marker::find_reference(component).is_none() {
        return redact_form_encoded_without_markers(component);
    }
    let mut report = RedactionReport::default();
    let Some((raw_key, raw_value)) = component.split_once('=') else {
        return (Cow::Borrowed(component), report);
    };
    let Ok(url) = reqwest::Url::parse(&format!("http://redaction.invalid/?{raw_key}=")) else {
        return (Cow::Borrowed(component), report);
    };
    let Some((key, _)) = url.query_pairs().next() else {
        return (Cow::Borrowed(component), report);
    };
    if !is_credential_key(&key) {
        return (Cow::Borrowed(component), report);
    }

    let redacted = redact_credential_value_with_markers(
        raw_value,
        &mut report,
        RedactionKind::CredentialField,
    );
    if redacted == raw_value {
        (Cow::Borrowed(component), report)
    } else {
        (Cow::Owned(format!("{raw_key}={redacted}")), report)
    }
}

fn redact_credential_value_with_markers(
    value: &str,
    report: &mut RedactionReport,
    kind: RedactionKind,
) -> String {
    let Some((first_offset, first_reference)) = marker::find_reference(value) else {
        return REDACTED.to_owned();
    };
    let mut output = String::with_capacity(value.len());
    append_redacted_credential_fragment(&mut output, &value[..first_offset], report, kind);
    output.push_str(first_reference);
    let mut cursor = first_offset + first_reference.len();

    while cursor < value.len() {
        let next_marker = marker::find_reference(&value[cursor..]);
        let segment_end = next_marker.map_or(value.len(), |(offset, _)| cursor + offset);
        let segment = &value[cursor..segment_end];
        let adjacent = credential_adjacent_fragment_len(segment);
        append_redacted_credential_fragment(&mut output, &segment[..adjacent], report, kind);
        output.push_str(&segment[adjacent..]);
        cursor = segment_end;
        let Some((_, reference)) = next_marker else {
            break;
        };
        output.push_str(reference);
        cursor += reference.len();
    }
    output
}

fn credential_adjacent_fragment_len(value: &str) -> usize {
    let mut cursor = 0usize;
    while cursor < value.len() {
        if marker::reference_prefix(&value[cursor..]).is_some() {
            break;
        }
        let character = value[cursor..]
            .chars()
            .next()
            .expect("credential value character");
        if character.is_whitespace()
            || matches!(
                character,
                '/' | '?' | '#' | '&' | ',' | ';' | '}' | ']' | ')' | '"' | '\''
            )
        {
            break;
        }
        cursor += character.len_utf8();
    }
    cursor
}

fn append_redacted_credential_fragment(
    output: &mut String,
    fragment: &str,
    report: &mut RedactionReport,
    kind: RedactionKind,
) {
    if fragment.is_empty() || fragment == REDACTED {
        output.push_str(fragment);
    } else {
        output.push_str(REDACTED);
        report.record(kind);
    }
}

fn redact_value_node(value: &mut Value, report: &mut RedactionReport) {
    let mut pending = vec![value];
    while let Some(value) = pending.pop() {
        if value
            .as_object()
            .is_some_and(|object| object.keys().any(|key| key.contains("stravia_upload_")))
        {
            crate::seam::scrub_upload_grant_value(value);
            report.record(RedactionKind::CredentialText);
        }
        match value {
            Value::Object(object) => {
                for (key, value) in object {
                    if is_credential_key(key) {
                        *value = Value::String(REDACTED.to_owned());
                        report.record(RedactionKind::CredentialField);
                    } else {
                        pending.push(value);
                    }
                }
            }
            Value::Array(values) => pending.extend(values.iter_mut()),
            Value::String(text) => redact_structured_text(text, report),
            _ => {}
        }
    }
}

fn redact_embedded_json(text: &str) -> Option<(String, RedactionReport)> {
    let first = text.bytes().find(|byte| !byte.is_ascii_whitespace())?;
    if !matches!(first, b'{' | b'[' | b'"') {
        return None;
    }
    let mut parsed: Value = serde_json::from_str(text).ok()?;
    let report = redact_value(&mut parsed);
    if report.kinds.is_empty() {
        return None;
    }
    let redacted = serde_json::to_string(&parsed).ok()?;
    Some((redacted, report))
}

fn redact_sse_json(text: &str) -> Option<(String, RedactionReport)> {
    if !text.starts_with("data:") && !text.contains("\ndata:") {
        return None;
    }
    let mut output = String::new();
    let mut report = RedactionReport::default();
    let mut offset = 0;
    let mut copied_through = 0;
    for line in text.split_inclusive('\n') {
        if let Some(data) = line.strip_prefix("data:") {
            let json = data.trim();
            if let Some((redacted, json_report)) = redact_embedded_json(json) {
                let start = offset + line.len() - data.trim_start().len();
                output.push_str(&text[copied_through..start]);
                output.push_str(&redacted);
                copied_through = start + json.len();
                report.merge(json_report);
            }
        }
        offset += line.len();
    }
    if report.kinds.is_empty() {
        return None;
    }
    output.push_str(&text[copied_through..]);
    Some((output, report))
}

const CREDENTIAL_KEY_NAMES: &[&str] = &[
    "key",
    "uploadkey",
    "uploadgrant",
    "straviauploadkey",
    "apikey",
    "accesskey",
    "accesskeyid",
    "awsaccesskeyid",
    "secretkey",
    "secretaccesskey",
    "privatekey",
    "token",
    "accesstoken",
    "refreshtoken",
    "idtoken",
    "password",
    "passwd",
    "pwd",
    "secret",
    "clientsecret",
    "credential",
    "credentials",
    "signature",
    "sig",
    "xamzsignature",
    "xgoogsignature",
    "authorization",
    "proxyauthorization",
    "cookie",
    "setcookie",
];

pub fn is_credential_key(key: &str) -> bool {
    let normalized = normalize(key);
    CREDENTIAL_KEY_NAMES.contains(&normalized.as_str())
        || normalized.ends_with("apikey")
        || normalized.ends_with("token")
        || normalized.ends_with("secret")
        || normalized.ends_with("password")
        || normalized.ends_with("credential")
        || normalized.ends_with("signature")
        || has_credential_key_suffix(key)
}

fn has_credential_key_suffix(key: &str) -> bool {
    let lower = key.to_ascii_lowercase();
    lower == "privatekey"
        || lower.ends_with("_key")
        || lower.ends_with("-key")
        || lower.ends_with(".key")
        || lower.ends_with(" key")
}

fn normalize(value: &str) -> String {
    value
        .chars()
        .filter(|character| character.is_ascii_alphanumeric())
        .flat_map(char::to_lowercase)
        .collect()
}

fn redact_credential_text<'a>(input: &'a str, report: &mut RedactionReport) -> Cow<'a, str> {
    let mut output = String::new();
    let mut copied_through = 0;
    let mut cursor = 0usize;
    let mut redact_next_token = false;

    while cursor < input.len() {
        let whitespace = input[cursor..]
            .find(|character: char| !character.is_whitespace())
            .unwrap_or(input.len() - cursor);
        cursor += whitespace;
        if cursor == input.len() {
            break;
        }
        let token_len = credential_text_token_len(&input[cursor..]);
        let token = &input[cursor..cursor + token_len];

        let replacement = if redact_next_token {
            if marker::find_reference(token).is_some() {
                redact_next_token = false;
                Some(Cow::Owned(redact_header_credential_with_marker(
                    token, report,
                )))
            } else if token.eq_ignore_ascii_case("bearer") || token.eq_ignore_ascii_case("basic") {
                None
            } else if token.trim_matches(text_wrapper) == REDACTED {
                redact_next_token = false;
                None
            } else {
                report.record(RedactionKind::CredentialText);
                redact_next_token = token.trim_matches(text_wrapper).starts_with(REDACTED);
                Some(Cow::Borrowed(REDACTED))
            }
        } else if token.eq_ignore_ascii_case("bearer")
            || token.eq_ignore_ascii_case("basic")
            || credential_header_scheme(token)
            || (token.ends_with(':') && is_credential_key(token[..token.len() - 1].trim()))
        {
            redact_next_token = true;
            None
        } else {
            match redact_text_token(token, report) {
                Cow::Borrowed(_) => None,
                Cow::Owned(redacted) => Some(Cow::Owned(redacted)),
            }
        };
        if let Some(replacement) = replacement
            && replacement != token
        {
            if output.capacity() == 0 {
                output.reserve_exact(input.len());
            }
            output.push_str(&input[copied_through..cursor]);
            output.push_str(&replacement);
            copied_through = cursor + token_len;
        }
        cursor += token_len;
    }
    if copied_through == 0 {
        Cow::Borrowed(input)
    } else {
        output.push_str(&input[copied_through..]);
        Cow::Owned(output)
    }
}

fn redact_header_credential_with_marker(token: &str, report: &mut RedactionReport) -> String {
    let Some((offset, _)) = marker::find_reference(token) else {
        return REDACTED.to_owned();
    };
    let mut output = String::with_capacity(token.len());
    let prefix = &token[..offset];
    if prefix.trim_matches(text_wrapper).is_empty() {
        output.push_str(prefix);
    } else {
        output.push_str(REDACTED);
        report.record(RedactionKind::CredentialText);
    }
    output.push_str(&redact_credential_value_with_markers(
        &token[offset..],
        report,
        RedactionKind::CredentialText,
    ));
    output
}

fn credential_text_token_len(input: &str) -> usize {
    let mut cursor = 0usize;
    while cursor < input.len() {
        if let Some(reference) = marker::reference_prefix(&input[cursor..]) {
            cursor += reference.len();
            continue;
        }
        let character = input[cursor..]
            .chars()
            .next()
            .expect("credential token character");
        if character.is_whitespace() {
            break;
        }
        cursor += character.len_utf8();
    }
    cursor
}

fn credential_header_scheme(token: &str) -> bool {
    let Some(separator) = token.find(['=', ':']) else {
        return false;
    };
    is_credential_key(token[..separator].trim_matches(text_wrapper))
        && (token[separator + 1..].eq_ignore_ascii_case("bearer")
            || token[separator + 1..].eq_ignore_ascii_case("basic"))
}

fn redact_text_token<'a>(token: &'a str, report: &mut RedactionReport) -> Cow<'a, str> {
    let Some(first_marker) = marker::find_reference(token) else {
        return redact_text_token_without_markers(token, report);
    };

    let mut output = String::with_capacity(token.len());
    let mut cursor = 0usize;
    let mut marker_is_credential_value = false;
    let mut next_marker = Some(first_marker);
    while let Some((offset, reference)) = next_marker {
        let marker_start = cursor + offset;
        let before = &token[cursor..marker_start];
        if let Some(component_start) = credential_marker_component_start(before) {
            output.push_str(&redact_text_token_without_markers(
                &before[..component_start],
                report,
            ));
            output.push_str(&before[component_start..]);
            marker_is_credential_value = true;
        } else {
            output.push_str(&redact_text_token_without_markers(before, report));
        }
        output.push_str(reference);
        cursor = marker_start + reference.len();
        if marker_is_credential_value {
            let adjacent = credential_adjacent_fragment_len(&token[cursor..]);
            append_redacted_credential_fragment(
                &mut output,
                &token[cursor..cursor + adjacent],
                report,
                RedactionKind::CredentialText,
            );
            cursor += adjacent;
            marker_is_credential_value = marker::reference_prefix(&token[cursor..]).is_some();
        }
        next_marker = marker::find_reference(&token[cursor..]);
    }
    output.push_str(&redact_text_token_without_markers(&token[cursor..], report));
    if output == token {
        Cow::Borrowed(token)
    } else {
        Cow::Owned(output)
    }
}

fn credential_marker_component_start(value: &str) -> Option<usize> {
    let trimmed = value.trim_end_matches(text_wrapper);
    let separator = trimmed.len().checked_sub(1)?;
    if !matches!(trimmed.as_bytes()[separator], b'=' | b':') {
        return None;
    }
    let component_start = trimmed[..separator]
        .char_indices()
        .rev()
        .find(|(_, character)| matches!(character, '&' | ',' | ';' | '?' | '{' | '['))
        .map_or(0, |(index, character)| index + character.len_utf8());
    is_credential_key(trimmed[component_start..separator].trim_matches(text_wrapper))
        .then_some(component_start)
}

fn redact_text_token_without_markers<'a>(
    token: &'a str,
    report: &mut RedactionReport,
) -> Cow<'a, str> {
    let trimmed_start = token.trim_start_matches(text_wrapper);
    let leading = token.len() - trimmed_start.len();
    let trimmed = trimmed_start.trim_end_matches(text_wrapper);
    if let Some(marker) = trimmed.find("://") {
        let url_start = trimmed[..marker]
            .char_indices()
            .rev()
            .find(|(_, character)| {
                !(character.is_ascii_alphanumeric() || matches!(character, '+' | '-' | '.'))
            })
            .map_or(0, |(index, character)| index + character.len_utf8());
        let candidate = &trimmed[url_start..];
        let (redacted, url_report) = redact_url(candidate);
        if !url_report.kinds.is_empty() {
            let mut output = String::with_capacity(token.len());
            output.push_str(&token[..leading + url_start]);
            output.push_str(&redacted);
            output.push_str(&token[leading + trimmed.len()..]);
            report.merge(url_report);
            return redact_standalone_secrets(Cow::Owned(output), report);
        }
    } else if let Some(path_start) = trimmed
        .find("/worker/v1/streams/")
        .or_else(|| trimmed.find("/worker/v1/transfers/"))
        .or_else(|| trimmed.find(CONNECT_PROMPT_PREFIX))
    {
        let candidate = &trimmed[path_start..];
        let (redacted, url_report) = redact_url(candidate);
        if !url_report.kinds.is_empty() {
            let mut output = String::with_capacity(token.len());
            output.push_str(&token[..leading + path_start]);
            output.push_str(&redacted);
            output.push_str(&token[leading + trimmed.len()..]);
            report.merge(url_report);
            return redact_standalone_secrets(Cow::Owned(output), report);
        }
    }

    let mut output = String::new();
    let mut copied_through = 0usize;
    let mut scanned_through = 0usize;
    let mut component_start = 0usize;
    for (index, character) in token.char_indices() {
        if index < scanned_through {
            continue;
        }
        if matches!(character, '&' | ',' | ';' | '{' | '[') {
            component_start = index + character.len_utf8();
            continue;
        }
        if !matches!(character, '=' | ':')
            || !is_credential_key(token[component_start..index].trim_matches(text_wrapper))
        {
            continue;
        }
        let value_start = index + character.len_utf8();
        let value_end = token[value_start..]
            .find(['&', ',', ';', '}', ']'])
            .map_or(token.len(), |offset| value_start + offset);
        scanned_through = value_end;
        component_start = value_end;
        if token[value_start..value_end].trim_matches(text_wrapper) == REDACTED {
            continue;
        }
        if output.capacity() == 0 {
            output.reserve_exact(token.len());
        }
        output.push_str(&token[copied_through..value_start]);
        output.push_str(REDACTED);
        report.record(RedactionKind::CredentialText);
        copied_through = value_end;
    }
    let result = if copied_through == 0 {
        Cow::Borrowed(token)
    } else {
        output.push_str(&token[copied_through..]);
        Cow::Owned(output)
    };
    redact_standalone_secrets(result, report)
}

fn is_secret_body_byte(b: u8) -> bool {
    b.is_ascii_alphanumeric() || matches!(b, b'_' | b'-')
}

fn standalone_secret_len(bytes: &[u8], i: usize) -> Option<usize> {
    let rest = &bytes[i..];
    let b = bytes[i];
    if b == b'g' {
        if rest.starts_with(b"github_pat_")
            && rest
                .get(11..93)
                .is_some_and(|s| s.iter().all(|c| c.is_ascii_alphanumeric() || *c == b'_'))
        {
            let total = 11
                + rest[11..]
                    .iter()
                    .take_while(|&&c| c.is_ascii_alphanumeric() || c == b'_')
                    .count();
            return Some(total);
        }
        if [b"ghp_", b"gho_", b"ghu_", b"ghs_", b"ghr_"]
            .iter()
            .any(|prefix| rest.starts_with(*prefix))
            && rest
                .get(4..40)
                .is_some_and(|s| s.iter().all(u8::is_ascii_alphanumeric))
        {
            let total = 4 + rest[4..]
                .iter()
                .take_while(|&&c| c.is_ascii_alphanumeric())
                .count();
            return Some(total);
        }
    }
    if i > 0 && bytes[i - 1].is_ascii_alphanumeric() {
        return None;
    }
    if b == b's' && rest.starts_with(b"sk-") {
        for subprefix in [
            b"sk-ant-".as_slice(),
            b"sk-proj-",
            b"sk-live-",
            b"sk-test-",
            b"sk-svcacct-",
            b"sk-admin-",
            b"sk-or-",
        ] {
            if let Some(tail) = rest.strip_prefix(subprefix) {
                let tail_len = tail.iter().take_while(|&&c| is_secret_body_byte(c)).count();
                if tail_len >= 6 {
                    return Some(subprefix.len() + tail_len);
                }
            }
        }
        let body_len = rest[3..]
            .iter()
            .take_while(|&&c| is_secret_body_byte(c))
            .count();
        if body_len >= 16 {
            return Some(3 + body_len);
        }
    }
    if b == b'A' {
        if let Some(tail) = rest.strip_prefix(b"AIza") {
            let tail_len = tail.iter().take_while(|&&c| is_secret_body_byte(c)).count();
            if tail_len >= 16 {
                return Some(4 + tail_len);
            }
        }
        if (rest.starts_with(b"AKIA") || rest.starts_with(b"ASIA"))
            && rest.get(4..20).is_some_and(|body| {
                body.iter()
                    .all(|c| c.is_ascii_uppercase() || c.is_ascii_digit())
            })
            && rest.get(20).is_none_or(|c| !c.is_ascii_alphanumeric())
        {
            return Some(20);
        }
    }
    if b == b'x' {
        for prefix in [b"xoxb-", b"xoxa-", b"xoxp-", b"xoxr-", b"xoxs-"] {
            if let Some(tail) = rest.strip_prefix(prefix) {
                let tail_len = tail
                    .iter()
                    .take_while(|&&c| c.is_ascii_alphanumeric() || c == b'-')
                    .count();
                if tail_len >= 10 {
                    return Some(prefix.len() + tail_len);
                }
            }
        }
    }
    if b == b'e' && (i == 0 || !is_secret_body_byte(bytes[i - 1])) && rest.starts_with(b"eyJ") {
        const MAX_JWT_HEADER_LEN: usize = 512;
        const MAX_JWT_PAYLOAD_LEN: usize = 16_384;
        const MAX_JWT_SIG_LEN: usize = 1024;
        let seg1 = rest
            .iter()
            .take(MAX_JWT_HEADER_LEN + 1)
            .take_while(|&&c| is_secret_body_byte(c))
            .count();
        if (10..=MAX_JWT_HEADER_LEN).contains(&seg1) && rest.get(seg1) == Some(&b'.') {
            let after1 = &rest[seg1 + 1..];
            let seg2 = after1
                .iter()
                .take(MAX_JWT_PAYLOAD_LEN + 1)
                .take_while(|&&c| is_secret_body_byte(c))
                .count();
            if (4..=MAX_JWT_PAYLOAD_LEN).contains(&seg2) && after1.get(seg2) == Some(&b'.') {
                let after2 = &after1[seg2 + 1..];
                let seg3 = after2
                    .iter()
                    .take(MAX_JWT_SIG_LEN + 1)
                    .take_while(|&&c| is_secret_body_byte(c))
                    .count();
                if (4..=MAX_JWT_SIG_LEN).contains(&seg3) {
                    return Some(seg1 + 1 + seg2 + 1 + seg3);
                }
            }
        }
    }
    None
}

fn redact_standalone_secrets<'a>(
    input: Cow<'a, str>,
    report: &mut RedactionReport,
) -> Cow<'a, str> {
    let bytes = input.as_bytes();
    let mut output = String::new();
    let mut copied_through = 0usize;
    let mut i = 0usize;
    while i < bytes.len() {
        if let Some(len) = standalone_secret_len(bytes, i) {
            if output.capacity() == 0 {
                output.reserve(input.len());
            }
            output.push_str(&input[copied_through..i]);
            output.push_str(REDACTED);
            report.record(RedactionKind::CredentialText);
            i += len;
            copied_through = i;
        } else {
            i += 1;
        }
    }
    if copied_through == 0 {
        input
    } else {
        output.push_str(&input[copied_through..]);
        Cow::Owned(output)
    }
}

fn text_wrapper(character: char) -> bool {
    matches!(
        character,
        '(' | ')' | '[' | ']' | '{' | '}' | ',' | ';' | '"' | '\''
    )
}

#[cfg(test)]
mod tests {
    fn user_text_items(text: &str) -> Vec<stravia_runtime_contract::protocol::ir::AiItem> {
        use stravia_runtime_contract::protocol::ir::{AiItem, MessageContent, Role};
        vec![AiItem {
            role: Role::User,
            content: MessageContent::Text(std::sync::Arc::new(text.to_owned())),
            tool_calls: None,
            tool_call_id: None,
            meta: None,
        }]
    }

    #[test]
    fn input_units_select_latest_user_text_without_history_or_tool_payloads() {
        let items: Vec<stravia_runtime_contract::protocol::ir::AiItem> =
            serde_json::from_value(serde_json::json!([
                {"role":"system","content":"system-secret"},
                {"role":"user","content":"old-user"},
                {"role":"assistant","content":"assistant-secret"},
                {"role":"user","content":[
                    {"type":"text","text":"first"},
                    {"type":"text","text":"second"}
                ]},
                {"role":"tool","content":"tool-secret","tool_call_id":"call"}
            ]))
            .unwrap();
        assert_eq!(
            super::user_input_units(&items),
            Some(vec!["first".to_owned(), "second".to_owned()])
        );
        let items: Vec<stravia_runtime_contract::protocol::ir::AiItem> =
            serde_json::from_value(serde_json::json!([
                {"role":"user","content":"old-user"},
                {"role":"assistant","content":"assistant-reply"},
                {"role":"user","content":[]}
            ]))
            .unwrap();
        assert_eq!(super::user_input_units(&items), None);
        // 同一轮中连续多条 user item（如真实请求后追加 time-context）按原序保留，不被尾部空块或尾条覆盖。
        let items: Vec<stravia_runtime_contract::protocol::ir::AiItem> =
            serde_json::from_value(serde_json::json!([
                {"role":"system","content":"system-secret"},
                {"role":"user","content":"turn-1"},
                {"role":"assistant","content":"reply-1"},
                {"role":"user","content":"real-user-prompt"},
                {"role":"user","content":"Time sampled while preparing turn 2, step 1"}
            ]))
            .unwrap();
        assert_eq!(
            super::user_input_units(&items),
            Some(vec![
                "real-user-prompt".to_owned(),
                "Time sampled while preparing turn 2, step 1".to_owned(),
            ])
        );
        // Anthropic 风格的纯 tool_result user 项作为边界，不并入本轮用户输入。
        let items: Vec<stravia_runtime_contract::protocol::ir::AiItem> =
            serde_json::from_value(serde_json::json!([
                {"role":"user","content":"turn-1"},
                {"role":"assistant","content":"tool-call"},
                {"role":"user","content":[
                    {"type":"tool_result","tool_use_id":"call_1","content":"tool-secret"}
                ]},
                {"role":"user","content":"followup"},
                {"role":"user","content":"time-context"}
            ]))
            .unwrap();
        assert_eq!(
            super::user_input_units(&items),
            Some(vec!["followup".to_owned(), "time-context".to_owned()])
        );
        // 同轮用户输入之间夹杂 system/developer 上下文注入（如 DSH 的 runtime-context、skill-catalog）：
        // 跳过注入文本而不截断本轮，同时仍在上一轮 assistant 处止步。
        let items: Vec<stravia_runtime_contract::protocol::ir::AiItem> =
            serde_json::from_value(serde_json::json!([
                {"role":"system","content":"system-secret"},
                {"role":"user","content":"turn-1"},
                {"role":"assistant","content":"reply-1"},
                {"role":"user","content":"请检查当前仓库"},
                {"role":"developer","content":"runtime-context-secret"},
                {"role":"system","content":"skill-catalog-secret"},
                {"role":"user","content":"Time sampled while preparing turn 2, step 1"}
            ]))
            .unwrap();
        assert_eq!(
            super::user_input_units(&items),
            Some(vec![
                "请检查当前仓库".to_owned(),
                "Time sampled while preparing turn 2, step 1".to_owned(),
            ])
        );
        // 同轮末尾跟空块 user item 时仍保留前面的用户正文。
        let items: Vec<stravia_runtime_contract::protocol::ir::AiItem> =
            serde_json::from_value(serde_json::json!([
                {"role":"user","content":"old-user"},
                {"role":"user","content":[]}
            ]))
            .unwrap();
        assert_eq!(
            super::user_input_units(&items),
            Some(vec!["old-user".to_owned()])
        );
        let items: Vec<stravia_runtime_contract::protocol::ir::AiItem> =
            serde_json::from_value(serde_json::json!([
                {"role":"user","content":[{"type":"text","text":""}]}
            ]))
            .unwrap();
        assert_eq!(super::user_input_units(&items), Some(vec![String::new()]));
        let items: Vec<stravia_runtime_contract::protocol::ir::AiItem> =
            serde_json::from_value(serde_json::json!([
                {"role":"user","content":[
                    {"type":"text","text":""},
                    {"type":"text","text":""}
                ]}
            ]))
            .unwrap();
        assert_eq!(
            super::user_input_units(&items),
            Some(vec![String::new(), String::new()])
        );
    }

    #[test]
    fn input_units_keep_the_complete_text_without_truncation() {
        let long = "a".repeat(8192);
        let items: Vec<stravia_runtime_contract::protocol::ir::AiItem> =
            serde_json::from_value(serde_json::json!([
                {"role":"user","content":[
                    {"type":"text","text":long},
                    {"type":"text","text":"b"}
                ]}
            ]))
            .unwrap();
        assert_eq!(
            super::user_input_units(&items),
            Some(vec![long, "b".to_owned()])
        );
    }

    use super::*;

    #[test]
    fn input_units_preserve_unicode_urls_and_credentials() {
        let text = concat!(
            "接口https://example.test/cb?api_key=never-persist&safe=yes ",
            "🔗https://example.test/public ",
            "éhttps://user:never-persist@example.test/private ",
            "地址：https://example.test/path?token=never-persist"
        );

        let units = user_input_units(&user_text_items(text)).unwrap();

        assert_eq!(units, vec![text.to_owned()]);
    }

    #[test]
    fn input_units_preserve_header_schemes_in_semantic_text() {
        let text = "safe prose bEaReR bearer-sentinel BaSiC basic-sentinel";
        let units = user_input_units(&user_text_items(text)).unwrap();

        assert_eq!(units, vec![text.to_owned()]);
    }

    #[test]
    fn credentials_are_removed_from_every_supported_location() {
        let sentinel = "never-persist-this";
        let mut headers = serde_json::json!({
            "Authorization": format!("Bearer {sentinel}"),
            "set-cookie": format!("session={sentinel}"),
            "x-request-id": "business-value"
        });
        let mut body = serde_json::json!({
            "nested": [{"client_secret": sentinel}],
            "callback": format!("https://user:{sentinel}@example.test/cb?signature={sentinel}&safe=yes"),
            "form": format!("name=visible&access_token={sentinel}"),
            "serialized": format!(r#"{{"outer":{{"api_key":"{sentinel}"}},"content":"preserve"}}"#),
            "prompt": "keep this business content"
        });
        redact_value(&mut headers);
        redact_value(&mut body);
        let error = redact_text(&format!(
            "upstream https://user:{sentinel}@example.test/path?api_key={sentinel} Authorization: Bearer {sentinel}"
        ));

        let artifacts = format!("{headers}{body}{error}");
        assert!(!artifacts.contains(sentinel));
        assert!(artifacts.contains("business-value"));
        assert!(artifacts.contains("keep this business content"));
        assert!(artifacts.contains("preserve"));
        assert!(artifacts.contains("visible"));
    }

    #[test]
    fn nonsecret_raw_application_payloads_are_unchanged() {
        let raw_json = " {\n  \"z\": 1,\n  \"a\": \"business value\"\n}\n";
        let raw_form = "name=Alice%20Smith&redirect=%2faccount%3Ftab%3Done";

        for original in [raw_json, raw_form] {
            let mut payload = Value::String(original.to_owned());
            let report = redact_value(&mut payload);

            assert_eq!(payload, Value::String(original.to_owned()));
            assert!(report.kinds.is_empty());
        }
    }

    #[test]
    fn nested_structured_credentials_are_redacted_without_erasing_business_data() {
        let mut payload = Value::String(
            r#"{
  "customer": {"name": "Ada", "sessions": [{"access_token": "never-persist"}]},
  "request": {"prompt": "retain this", "options": {"temperature": 0.2}}
}"#
            .to_owned(),
        );

        let report = redact_value(&mut payload);
        let Value::String(redacted) = payload else {
            panic!("string payload changed type");
        };
        let parsed: Value = serde_json::from_str(&redacted).expect("redacted JSON remains valid");

        assert_eq!(parsed["customer"]["name"], "Ada");
        assert_eq!(parsed["customer"]["sessions"][0]["access_token"], REDACTED);
        assert_eq!(parsed["request"]["prompt"], "retain this");
        assert!(!redacted.contains("never-persist"));
        assert_eq!(
            report.kinds.into_iter().collect::<Vec<_>>(),
            vec![RedactionKind::CredentialField]
        );
    }

    #[test]
    fn malformed_quoted_credential_fields_do_not_leak() {
        let cases = [
            (
                r#"{"safe":"keep","api_key": "never-persist"#,
                r#"{"safe":"keep","api_key": "***"#,
            ),
            (
                r#"{"password":"never-persist", "safe":"keep"#,
                r#"{"password":"***", "safe":"keep"#,
            ),
            (
                r#"{"credentials":{"secret":"never-persist"#,
                r#"{"credentials":***"#,
            ),
        ];

        for (original, expected) in cases {
            let mut payload = Value::String(original.to_owned());
            let report = redact_value(&mut payload);

            assert_eq!(payload, Value::String(expected.to_owned()));
            assert!(!expected.contains("never-persist"));
            assert_eq!(
                report.kinds.into_iter().collect::<Vec<_>>(),
                vec![RedactionKind::CredentialField]
            );
        }
    }

    #[test]
    fn safe_diagnostic_text_uses_the_shared_credential_policy() {
        let sentinel = "VISIBLE_SECRET_5f1e";
        let safe = "retain-visible-business-output";
        let input = format!(
            "{safe} Authorization: Bearer {sentinel} callback=https://user:{sentinel}@example.test/path?signature={sentinel} metadata={{\"api_key\":\"{sentinel}\"}} form=name=Ada&access_token={sentinel}"
        );
        let (text, report) = redact_text_with_report(&input);

        assert!(!text.contains(sentinel));
        assert!(text.contains(safe));
        assert!(text.contains("name=Ada"));
        assert!(text.contains(REDACTED));
        assert!(!report.kinds.is_empty());
    }

    #[test]
    fn lazy_redaction_preserves_masked_prefixes_delimiters_and_whitespace() {
        let reference = redaction_marker();
        for (input, expected) in [
            (
                "  safe\r\napi_key=***;token=secret&name=Ada\t尾部  ".to_owned(),
                "  safe\r\napi_key=***;token=***&name=Ada\t尾部  ".to_owned(),
            ),
            (
                "BEARER BASIC secret  public\n".to_owned(),
                "BEARER BASIC ***  public\n".to_owned(),
            ),
            (
                format!("&api_key={reference}&name=Ada&token=secret&&tail=yes&"),
                format!("&api_key={reference}&name=Ada&token=***&&tail=yes&"),
            ),
        ] {
            assert_eq!(redact_text(&input), expected);
        }
    }

    #[test]
    fn safe_diagnostic_prose_redacts_bare_credential_schemes_without_losing_suffix() {
        let (text, report) = redact_text_with_report(
            "ordinary prefix bearer candidate ordinary middle basic another ordinary suffix",
        );

        assert_eq!(
            text,
            "ordinary prefix bearer *** ordinary middle basic *** ordinary suffix"
        );
        assert_eq!(
            report.kinds.into_iter().collect::<Vec<_>>(),
            vec![RedactionKind::CredentialText]
        );
    }

    #[test]
    fn snapshot_masking_preserves_escaped_and_weak_secret_behavior() {
        use stravia_credential_protection::{policy::RuleScope, store::Mapping};

        let now = chrono::Utc::now().timestamp_millis();
        let mappings = std::sync::Arc::new(vec![
            Mapping {
                reference: "first".into(),
                secret: "private\"mapped\nvalue".into(),
                rule_ids: vec!["github-pat".into()].into(),
                last_detected_at: now,
            },
            Mapping {
                reference: "second".into(),
                secret: "pass".into(),
                rule_ids: vec!["github-pat".into()].into(),
                last_detected_at: now,
            },
            Mapping {
                reference: "unattributed".into(),
                secret: "unattributed-value".into(),
                rule_ids: Default::default(),
                last_detected_at: now,
            },
        ]);
        let protected = ProtectedSecrets::from_snapshot(mappings, &RuleScope::default());
        let mut payload = serde_json::json!({
            "arguments": "{\"value\":\"before private\\u0022mapped\\nvalue after\"}",
            "text": "pass password",
            "unattributed": "unattributed-value"
        });
        protected.value(&mut payload);
        let arguments: Value =
            serde_json::from_str(payload["arguments"].as_str().unwrap()).unwrap();
        assert_eq!(arguments["value"], "before *** after");
        assert_eq!(payload["text"], "*** password");
        assert_eq!(payload["unattributed"], "unattributed-value");
    }

    #[test]
    fn mapped_nested_json_escapes_are_scrubbed_without_cross_run_state() {
        let protected = ProtectedSecrets::default();
        protected.register(["private\"mapped\nvalue"]);
        let mut payload = serde_json::json!({
            "arguments": "{\"value\":\"before private\\u0022mapped\\nvalue after\"}"
        });
        protected.value(&mut payload);
        let arguments: Value =
            serde_json::from_str(payload["arguments"].as_str().unwrap()).unwrap();
        assert_eq!(arguments["value"], "before *** after");
        let mut unrelated = "private\"mapped\nvalue".to_owned();
        ProtectedSecrets::default().text(&mut unrelated);
        assert_eq!(unrelated, "private\"mapped\nvalue");
    }

    #[test]
    fn weak_protected_secrets_are_masked_only_at_word_boundaries() {
        let protected = ProtectedSecrets::default();
        protected.register(["pass", "Xk9mQ2vLp7Rt4Zw8"]);
        let mut text =
            "pass password bypass pass_1 (pass) 请用pass登录 \"pass\" aXk9mQ2vLp7Rt4Zw8b"
                .to_owned();
        protected.text(&mut text);
        assert_eq!(
            text,
            "*** password bypass pass_1 (***) 请用***登录 \"***\" a***b"
        );
        // 重叠候选：首个位置不在边界上时仍要继续向后找。
        let overlapping = ProtectedSecrets::default();
        overlapping.register(["aaaa"]);
        let mut text = "aaaaa aaaa".to_owned();
        overlapping.text(&mut text);
        assert_eq!(text, "aaaaa ***");
        // JSON 转义形式同样按边界判断。
        let escaped = ProtectedSecrets::default();
        escaped.register(["a\"b"]);
        let mut value = serde_json::json!({ "arguments": "{\"value\":\"x a\\\"b y\"}" });
        escaped.value(&mut value);
        let arguments: Value = serde_json::from_str(value["arguments"].as_str().unwrap()).unwrap();
        assert_eq!(arguments["value"], "x *** y");
    }

    const TEST_MARKER_BODY: &str = "ability above access account ace across actions";

    fn redaction_marker() -> String {
        format!("{}{}{}", marker::PREFIX, TEST_MARKER_BODY, marker::SUFFIX)
    }

    #[test]
    fn protected_literals_preserve_only_complete_redaction_markers() {
        let marker = redaction_marker();
        let id = TEST_MARKER_BODY;
        let legacy_id = "0123456789abcdef0123456789abcdef";
        let protected = ProtectedSecrets::default();
        protected.register(["Stravia", "sr", id, "stravia", legacy_id, "REAL_SECRET"]);
        let mut text = format!("before/{marker}/after sr {id} {marker}REAL_SECRET");

        protected.text(&mut text);

        assert_eq!(text, format!("before/{marker}/after *** *** {marker}***"));

        let nested_value = format!(r#"{{"message":"before/{marker}/after"}}"#);
        let mut nested = serde_json::to_string(&nested_value).unwrap();
        protected.text(&mut nested);
        assert_eq!(
            serde_json::from_str::<String>(&nested).unwrap(),
            nested_value
        );

        for candidate in [
            format!("{}{}", marker::PREFIX, id),
            format!(
                "{}{}{}",
                marker::PREFIX,
                id.to_ascii_uppercase(),
                marker::SUFFIX
            ),
            format!("<!-- stravia-redaction-marker:rm_{legacy_id} -->"),
            format!("~stravia-secret:{legacy_id}~"),
        ] {
            let mut invalid = candidate.clone();
            protected.text(&mut invalid);
            assert_ne!(invalid, candidate);
            assert!(!invalid.contains("Stravia") && !invalid.contains("stravia"));
        }
    }

    #[test]
    fn redaction_markers_survive_plain_nested_json_and_sse_text() {
        let marker = redaction_marker();
        let plain = format!(
            "before/{marker}/after api_key={marker}/models Authorization: Bearer {marker} https://example.test/before/{marker}/after?api_key={marker}/models"
        );
        assert_eq!(redact_text(&plain), plain);

        let mut nested = Value::String(format!(
            r#"{{"message":"before/{marker}/after","detail":"api_key={marker}/models"}}"#
        ));
        redact_value(&mut nested);
        let parsed: Value = serde_json::from_str(nested.as_str().unwrap()).unwrap();
        assert_eq!(parsed["message"], format!("before/{marker}/after"));
        assert_eq!(parsed["detail"], format!("api_key={marker}/models"));

        let sse =
            format!("data:{{\"message\":\"before/{marker}/after api_key={marker}/models\"}}\n\n");
        assert_eq!(redact_text(&sse), sse);

        let adjacent = format!(
            "api_key=LEADING{marker}/models&token={marker}TRAILING/tail Authorization: Bearer {marker}HEADER/path"
        );
        assert_eq!(
            redact_text(&adjacent),
            format!(
                "api_key=***{marker}/models&token={marker}***/tail Authorization: Bearer {marker}***/path"
            )
        );
        let encoded = format!("api%5Fkey={marker}ENCODED/end");
        assert_eq!(redact_text(&encoded), format!("api%5Fkey={marker}***/end"));
    }

    #[test]
    fn structured_credential_fields_remain_redacted_with_marker_values() {
        let marker = redaction_marker();
        let mut value = serde_json::json!({
            "api_key": marker,
            "authorization": format!("Bearer {}", redaction_marker()),
            "safe": format!("before/{}/after", redaction_marker()),
        });

        let report = redact_value(&mut value);

        assert_eq!(value["api_key"], REDACTED);
        assert_eq!(value["authorization"], REDACTED);
        assert_eq!(
            value["safe"],
            format!("before/{}/after", redaction_marker())
        );
        assert_eq!(
            report.kinds.into_iter().collect::<Vec<_>>(),
            vec![RedactionKind::CredentialField]
        );
    }

    #[test]
    fn incomplete_and_legacy_markers_receive_no_credential_exemption() {
        let id = TEST_MARKER_BODY;
        let legacy_id = "0123456789abcdef0123456789abcdef";
        for candidate in [
            format!("{}{}", marker::PREFIX, id),
            format!("<!-- stravia-redaction-marker:rm_{legacy_id} -->"),
            format!("~stravia-secret:{legacy_id}~"),
        ] {
            let redacted = redact_text(&format!("api_key={candidate}"));
            assert_ne!(redacted, format!("api_key={candidate}"));
            assert!(redacted.contains(REDACTED));
        }
    }

    #[test]
    fn credential_key_split_across_transport_chunks_is_redacted_after_reconstruction() {
        let raw_body = [
            r#"{"customer":"Ada","client_"#,
            r#"secret":"never-persist","prompt":"keep"}"#,
        ]
        .concat();
        let mut payload = Value::String(raw_body);

        let report = redact_value(&mut payload);
        let Value::String(redacted) = payload else {
            panic!("string payload changed type");
        };

        assert!(!redacted.contains("never-persist"));
        assert!(redacted.contains(r#""customer":"Ada""#));
        assert!(redacted.contains(r#""client_secret":"***""#));
        assert!(redacted.contains(r#""prompt":"keep""#));
        assert_eq!(
            report.kinds.into_iter().collect::<Vec<_>>(),
            vec![RedactionKind::CredentialField]
        );
    }

    #[test]
    fn redact_url_masks_agent_setup_capabilities_in_instructions() {
        for suffix in ["", "/files/1", "/key"] {
            let path = format!("/api/v1/connect-clients/prompts/private-ticket{suffix}");
            let masked = format!("/api/v1/connect-clients/prompts/***{suffix}");
            assert_eq!(redact_text(&format!("GET {path}")), format!("GET {masked}"));
            assert_eq!(
                redact_text(&format!("POST 'https://example.test{path}'")),
                format!("POST 'https://example.test{masked}'")
            );
        }
    }

    #[test]
    fn redact_url_redacts_worker_stream_and_transfer_tokens() {
        let (stream_abs, report1) =
            redact_url("https://platform.example/worker/v1/streams/sws_secret_token?token=abc");
        assert_eq!(
            stream_abs,
            "https://platform.example/worker/v1/streams/***?token=***"
        );
        assert!(report1.kinds.contains(&RedactionKind::CredentialText));
        assert!(report1.kinds.contains(&RedactionKind::CredentialQuery));

        let (stream_rel, _) = redact_url("/worker/v1/streams/sws_rel_secret");
        assert_eq!(stream_rel, "/worker/v1/streams/***");

        let (transfer_abs, report2) =
            redact_url("https://platform.example/worker/v1/transfers/swt_secret_token");
        assert_eq!(
            transfer_abs,
            "https://platform.example/worker/v1/transfers/***"
        );
        assert!(report2.kinds.contains(&RedactionKind::CredentialText));

        let (transfer_rel, _) = redact_url("/worker/v1/transfers/swt_rel_secret");
        assert_eq!(transfer_rel, "/worker/v1/transfers/***");

        let text_stream = redact_text("GET /worker/v1/streams/sws_text_secret HTTP/1.1");
        assert_eq!(text_stream, "GET /worker/v1/streams/*** HTTP/1.1");

        let text_transfer = redact_text("uploading to /worker/v1/transfers/swt_text_secret failed");
        assert_eq!(
            text_transfer,
            "uploading to /worker/v1/transfers/*** failed"
        );
    }

    #[test]
    fn standalone_secret_prefixes_are_redacted_while_preserving_benign_diagnostics() {
        let ghp = format!("ghp_{}", "a1".repeat(18));
        let fine = format!("github_pat_{}_{}", "X".repeat(22), "B".repeat(59));
        for (input, secret) in [
            (
                "Invalid API key provided: sk-ant-api03-REALKEY1234567890",
                "sk-ant-api03-REALKEY1234567890",
            ),
            ("Rejected sk-ant-REALKEY in upstream", "sk-ant-REALKEY"),
            (
                "Rejected sk-live-REALKEY1234567890",
                "sk-live-REALKEY1234567890",
            ),
            (
                "Legacy key sk-1234567890abcdef1234 failed",
                "sk-1234567890abcdef1234",
            ),
            (
                "Google error AIzaSyREALGOOGLEKEY123456789.",
                "AIzaSyREALGOOGLEKEY123456789",
            ),
            (
                "Slack token xoxb-123456789012-1234567890123-AbCdEfGhIjKl",
                "xoxb-123456789012-1234567890123-AbCdEfGhIjKl",
            ),
            ("AWS AKIAIOSFODNN7EXAMPLE denied", "AKIAIOSFODNN7EXAMPLE"),
            (
                "Token eyJhbGciOiJIUzI1NiJ9.REAL_PAYLOAD.REAL_SIG expired",
                "eyJhbGciOiJIUzI1NiJ9.REAL_PAYLOAD.REAL_SIG",
            ),
            (&format!("GitHub {ghp} rejected"), ghp.as_str()),
            (&format!("Fine-grained {fine} rejected"), fine.as_str()),
        ] {
            let redacted = redact_text(input);
            assert!(!redacted.contains(secret), "leaked {secret} in {redacted}");
            assert!(redacted.contains(REDACTED), "{redacted}");
        }
        for benign in [
            "retry",
            "vision upstream down",
            "Compaction capacity is exhausted.",
            "locale=sk-SK",
            "status_code=503",
        ] {
            assert_eq!(redact_text(benign), benign);
        }
    }

    #[test]
    fn url_redaction_also_scrubs_standalone_secrets_without_corrupting_placeholders() {
        let secret = "sk-ant-api03-REALKEY1234567890";
        for input in [
            format!("https://alice:hunter2@example.com/v1/{secret}"),
            format!("https://example.com/x?api_key=1&debug={secret}"),
            format!("upstream failed at https://alice:hunter2@example.com/v1/{secret}"),
            format!("upstream failed at https://example.com/x?api_key=1&debug={secret}"),
        ] {
            let text_out = redact_text(&input);
            assert!(
                !text_out.contains(secret) && !text_out.contains("hunter2"),
                "leaked in redact_text: {text_out}"
            );
            assert!(text_out.contains(REDACTED), "{text_out}");

            let mut value = Value::String(input.clone());
            redact_value(&mut value);
            let rendered = value.as_str().expect("string value");
            assert!(
                !rendered.contains(secret) && !rendered.contains("hunter2"),
                "leaked in redact_value: {rendered}"
            );
            assert!(rendered.contains(REDACTED), "{rendered}");
        }

        let (direct_url, report) =
            redact_url(&format!("https://alice:hunter2@example.com/v1/{secret}"));
        assert!(!direct_url.contains(secret), "{direct_url}");
        assert!(!direct_url.contains("hunter2"), "{direct_url}");
        assert!(report.kinds.contains(&RedactionKind::UrlUserinfo));
        assert!(report.kinds.contains(&RedactionKind::CredentialText));
    }

    #[test]
    fn repeated_eyj_prefix_stays_linear_time_while_valid_jwt_is_redacted() {
        let jwt_dos = "eyJ_".repeat(50_000);
        let started = std::time::Instant::now();
        assert_eq!(redact_text(&jwt_dos), jwt_dos);
        assert!(
            started.elapsed() < std::time::Duration::from_secs(1),
            "jwt scan took too long: {:?}",
            started.elapsed()
        );
        let valid_jwt = "eyJhbGciOiJIUzI1NiJ9.REAL_PAYLOAD.REAL_SIG";
        let redacted = redact_text(&format!("token {valid_jwt}"));
        assert_eq!(redacted, "token ***");
    }
}
