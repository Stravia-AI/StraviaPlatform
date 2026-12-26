//! Strict Platform-side whitelist sanitizer for untrusted remote Model Card `README.md` content.
//!
//! Security invariants:
//! - Strips `<script>`, `<style>`, `<iframe>`, `<object>`, `<embed>`, `<svg>` blocks with their bodies.
//! - Strips all remaining raw HTML tags (including `<img onerror=...>`, `<a href="javascript:...">`,
//!   event handler attributes, and HTML comments).
//! - Blocks external Markdown images (`![alt](url)`) by default to prevent leaking Admin IP/Referer
//!   to third-party hosts, replacing them with a safe text notice.
//! - Neutralizes dangerous Markdown link schemes (`javascript:`, `vbscript:`, `data:`, `file:`),
//!   allowing only `https://`, `http://`, and relative/fragment links.

use serde::{Deserialize, Serialize};

/// Sanitized Model Card output returned by [`sanitize_model_card_markdown`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SanitizedModelCard {
    pub markdown: String,
    pub blocked_external_images: usize,
    pub stripped_html_tags: usize,
}

const DANGEROUS_BLOCK_TAGS: &[&str] = &[
    "script", "style", "iframe", "object", "embed", "svg", "noscript", "template",
];

/// Sanitize untrusted third-party Model Card Markdown using a strict whitelist policy.
pub fn sanitize_model_card_markdown(raw: &str) -> SanitizedModelCard {
    let normalized = raw.replace("\r\n", "\n").replace('\r', "\n");
    let mut stripped_html_tags = 0usize;
    let mut blocked_external_images = 0usize;

    // 1. Strip dangerous HTML blocks (tag + inner content) case-insensitively across the entire text.
    let without_blocks = strip_dangerous_html_blocks(&normalized, &mut stripped_html_tags);

    // 2. Strip HTML comments `<!-- ... -->`.
    let without_comments = strip_html_comments(&without_blocks, &mut stripped_html_tags);

    // 3. Partition into fenced code blocks vs non-fenced text segments so multi-line raw HTML
    //    tags outside fences are stripped while fenced code examples remain readable.
    let mut out_lines = Vec::new();
    let mut non_fenced_lines: Vec<&str> = Vec::new();
    let mut in_fence = false;
    let mut fence_char = '`';
    let mut fence_len = 0usize;

    let flush_non_fenced = |lines: &mut Vec<&str>,
                            out: &mut Vec<String>,
                            stripped_html_tags: &mut usize,
                            blocked_external_images: &mut usize| {
        if lines.is_empty() {
            return;
        }
        let segment = lines.join("\n");
        lines.clear();
        let segment_no_html = strip_raw_html_tags(&segment, stripped_html_tags);
        let mut lines = segment_no_html.split('\n').peekable();
        while let Some(line) = lines.next() {
            let Some(target) = reference_target(line) else {
                out.push(sanitize_markdown_inline(line, blocked_external_images));
                continue;
            };
            // 标签与次行目标必须一起保留或一起移除，避免下游将地址当作普通正文。
            let continuation = if target.is_empty() {
                lines.next_if(|next| is_reference_continuation(next))
            } else {
                None
            };
            let destination = continuation.map(str::trim_start).unwrap_or(target);
            let (raw_url, rest) = destination.split_at(
                destination
                    .find(char::is_whitespace)
                    .unwrap_or(destination.len()),
            );
            if is_safe_markdown_link_url(raw_url.trim_matches(['<', '>'])) {
                if continuation.is_some() {
                    out.push(line.to_owned());
                }
                // 原样保留前缀和目标（含尖括号），只解析余文，避免将查询串中的图片语法
                // 改写成含空格的占位文本，导致下游提前结束地址脱敏。
                let source = continuation.unwrap_or(line);
                out.push(sanitize_markdown_inline_from(
                    source,
                    source.len() - rest.len(),
                    blocked_external_images,
                ));
            } else {
                out.push(String::new());
            }
        }
    };

    for line in without_comments.split('\n') {
        let trimmed = line.trim_start();
        if let Some((ch, len)) = detect_fence(trimmed) {
            if !in_fence {
                flush_non_fenced(
                    &mut non_fenced_lines,
                    &mut out_lines,
                    &mut stripped_html_tags,
                    &mut blocked_external_images,
                );
                in_fence = true;
                fence_char = ch;
                fence_len = len;
                out_lines.push(line.to_owned());
                continue;
            } else if ch == fence_char && len >= fence_len && trimmed[len..].trim().is_empty() {
                in_fence = false;
                out_lines.push(line.to_owned());
                continue;
            }
        }

        if in_fence {
            // Inside fenced code blocks, never interpret Markdown images/links; keep literal text.
            out_lines.push(line.to_owned());
            continue;
        }

        non_fenced_lines.push(line);
    }

    flush_non_fenced(
        &mut non_fenced_lines,
        &mut out_lines,
        &mut stripped_html_tags,
        &mut blocked_external_images,
    );

    SanitizedModelCard {
        markdown: out_lines.join("\n").trim().to_owned(),
        blocked_external_images,
        stripped_html_tags,
    }
}

fn detect_fence(trimmed: &str) -> Option<(char, usize)> {
    let first = trimmed.chars().next()?;
    if first != '`' && first != '~' {
        return None;
    }
    let count = trimmed.chars().take_while(|&c| c == first).count();
    if count >= 3 {
        Some((first, count))
    } else {
        None
    }
}

fn strip_dangerous_html_blocks(input: &str, stripped_count: &mut usize) -> String {
    let mut current = input.to_owned();
    for tag in DANGEROUS_BLOCK_TAGS {
        let open_needle = format!("<{tag}");
        let close_needle = format!("</{tag}");
        loop {
            let lower = current.to_ascii_lowercase();
            let Some(start) = find_html_tag_start(&lower, &open_needle) else {
                break;
            };
            *stripped_count += 1;
            let after_open = match lower[start..].find('>') {
                Some(rel) => start + rel + 1,
                None => {
                    current.truncate(start);
                    break;
                }
            };
            // Check if self-closing `<iframe ... />`.
            if current[start..after_open].trim_end().ends_with("/>") {
                current.replace_range(start..after_open, "");
                continue;
            }
            if let Some(close_rel) = lower[after_open..].find(&close_needle) {
                let close_start = after_open + close_rel;
                let close_end = match lower[close_start..].find('>') {
                    Some(rel) => close_start + rel + 1,
                    None => current.len(),
                };
                current.replace_range(start..close_end, "");
            } else {
                // Unclosed dangerous block: remove from opening tag to end of input.
                current.truncate(start);
                break;
            }
        }
    }
    current
}

fn find_html_tag_start(lower: &str, open_needle: &str) -> Option<usize> {
    let mut offset = 0usize;
    while let Some(rel) = lower[offset..].find(open_needle) {
        let idx = offset + rel;
        let next_idx = idx + open_needle.len();
        let valid_boundary = lower
            .as_bytes()
            .get(next_idx)
            .is_none_or(|b| matches!(b, b'>' | b'/' | b' ' | b'\t' | b'\n' | b'\r'));
        if valid_boundary {
            return Some(idx);
        }
        offset = next_idx;
    }
    None
}

fn strip_html_comments(input: &str, stripped_count: &mut usize) -> String {
    let mut out = String::with_capacity(input.len());
    let mut rest = input;
    while let Some(start) = rest.find("<!--") {
        out.push_str(&rest[..start]);
        *stripped_count += 1;
        let after = &rest[start + 4..];
        if let Some(end) = after.find("-->") {
            rest = &after[end + 3..];
        } else {
            return out;
        }
    }
    out.push_str(rest);
    out
}

/// Find the end byte index (exclusive) of a matching inline code span starting at `start`
/// on the same line (does not cross `\n`). Returns `None` if the backtick run is unmatched.
fn find_inline_code_span_end(s: &str, start: usize) -> Option<usize> {
    let bytes = s.as_bytes();
    if bytes.get(start) != Some(&b'`') {
        return None;
    }
    let mut tick_count = 0usize;
    while bytes.get(start + tick_count) == Some(&b'`') {
        tick_count += 1;
    }
    let mut i = start + tick_count;
    while i < bytes.len() {
        if bytes[i] == b'\n' {
            return None;
        }
        if bytes[i] == b'`' {
            let run_start = i;
            while bytes.get(i) == Some(&b'`') {
                i += 1;
            }
            if i - run_start == tick_count {
                return Some(i);
            }
            continue;
        }
        i += 1;
    }
    None
}

fn strip_raw_html_tags(input: &str, stripped_count: &mut usize) -> String {
    let mut out = String::with_capacity(input.len());
    let bytes = input.as_bytes();
    let mut i = 0usize;
    let mut angle_target = None;

    while i < bytes.len() {
        // 在通用 HTML 剥离前定位引用的尖括号目标；不豁免标签、标题中的 HTML。
        if (i == 0 || bytes[i - 1] == b'\n')
            && let Some(offset) = reference_angle_offset(&input[i..])
        {
            angle_target = Some(i + offset);
        }
        if angle_target == Some(i) {
            let token = input[i..].split_whitespace().next().unwrap();
            if let Some(url) = token.strip_prefix('<').and_then(|s| s.strip_suffix('>'))
                && !url.contains(['<', '>'])
            {
                // 与 HTML 标签形状冲突的目标只保留地址，不重新引入裸标签。
                let name = url.trim_start_matches('/');
                let suffix =
                    name.trim_start_matches(|c: char| c.is_ascii_alphanumeric() || c == '-');
                if suffix.is_empty() || suffix.starts_with(['/', '=', '!']) {
                    out.push_str(url);
                } else {
                    out.push_str(token);
                }
                i += token.len();
                continue;
            }
        }
        if bytes[i] == b'`' {
            if let Some(span_end) = find_inline_code_span_end(input, i) {
                out.push_str(&input[i..span_end]);
                i = span_end;
                continue;
            }
            // Unmatched backtick run: copy verbatim without entering inline-code mode.
            while bytes.get(i) == Some(&b'`') {
                out.push('`');
                i += 1;
            }
            continue;
        }
        if bytes[i] == b'<' {
            // Check if this looks like an HTML tag: `</tag`, `<tag`, or `<!...`
            let next = bytes.get(i + 1).copied();
            let looks_like_tag =
                matches!(next, Some(b'a'..=b'z' | b'A'..=b'Z' | b'/' | b'!' | b'?'));
            if looks_like_tag && let Some(end_rel) = find_tag_close(&input[i + 1..]) {
                *stripped_count += 1;
                i = i + 1 + end_rel + 1;
                continue;
            }
        }
        let ch = input[i..].chars().next().unwrap();
        out.push(ch);
        i += ch.len_utf8();
    }
    out
}

fn find_tag_close(s: &str) -> Option<usize> {
    let mut in_single = false;
    let mut in_double = false;
    for (idx, ch) in s.char_indices() {
        match ch {
            '\'' if !in_double => in_single = !in_single,
            '"' if !in_single => in_double = !in_double,
            '>' if !in_single && !in_double => return Some(idx),
            _ => {}
        }
    }
    None
}

fn reference_target(line: &str) -> Option<&str> {
    let (label, target) = line.trim_start().strip_prefix('[')?.split_once("]:")?;
    if label.is_empty() || label.contains(['[', ']']) {
        return None;
    }
    Some(target.trim_start())
}

fn reference_angle_offset(input: &str) -> Option<usize> {
    let mut lines = input.split('\n');
    let line = lines.next()?;
    let target = reference_target(line)?;
    if target.is_empty() {
        let next = lines.next()?;
        let value = next.trim_start();
        return value
            .starts_with('<')
            .then_some(line.len() + 1 + next.len() - value.len());
    }
    target.starts_with('<').then_some(line.len() - target.len())
}

fn is_reference_continuation(line: &str) -> bool {
    let line = line.trim();
    // 不跨段、另一个定义或行内代码。围栏由外层分段，绝不跨越。
    if line.is_empty() || line.starts_with(['[', '`', '"', '\'']) || line.starts_with("![") {
        return false;
    }
    let (url, rest) = line.split_once(char::is_whitespace).unwrap_or((line, ""));
    // ATX 标题以及 Note: "why?" 一类无地址的正文仍走行内清洗。
    if url.bytes().all(|b| b == b'#')
        || url
            .strip_suffix(':')
            .is_some_and(|word| word.chars().all(char::is_alphabetic))
    {
        return false;
    }
    // 开头的括号也可能属于文件名；转义的括号不参与配对。
    if url.starts_with('(') {
        let mut depth = 0usize;
        let mut chars = url.chars();
        while let Some(c) = chars.next() {
            match c {
                '\\' => {
                    chars.next();
                }
                '(' => depth += 1,
                ')' if depth == 0 => return false,
                ')' => depth -= 1,
                _ => {}
            }
        }
        if depth != 0 {
            return false;
        }
    }
    // 地址在首个空白处已结束。可选标题可另起一行或跨行，不能以本行是否
    // 闭合来决定是否保留地址的标签。后续行仍逐行清洗，不预读或吞掉正文。
    rest.is_empty() || rest.trim_start().starts_with(['"', '\'', '('])
}

fn sanitize_markdown_inline(line: &str, blocked_external_images: &mut usize) -> String {
    sanitize_markdown_inline_from(line, 0, blocked_external_images)
}

fn sanitize_markdown_inline_from(
    line: &str,
    start: usize,
    blocked_external_images: &mut usize,
) -> String {
    let mut out = String::with_capacity(line.len());
    out.push_str(&line[..start]);
    let bytes = line.as_bytes();
    let mut i = start;

    while i < bytes.len() {
        if bytes[i] == b'`' {
            if let Some(span_end) = find_inline_code_span_end(line, i) {
                out.push_str(&line[i..span_end]);
                i = span_end;
                continue;
            }
            // Unmatched backtick run: copy verbatim without suppressing sanitization.
            while bytes.get(i) == Some(&b'`') {
                out.push('`');
                i += 1;
            }
            continue;
        }

        // Markdown image: `![alt](url ...)`
        if bytes[i] == b'!'
            && bytes.get(i + 1) == Some(&b'[')
            && let Some((alt, _url, end_idx)) = parse_md_bracket_paren(line, i + 1)
        {
            *blocked_external_images += 1;
            let clean_alt = alt.trim();
            if clean_alt.is_empty() {
                out.push_str("[External image blocked]");
            } else {
                out.push_str(&format!("[External image blocked: {clean_alt}]"));
            }
            i = end_idx;
            continue;
        }

        // Markdown link: `[text](url ...)`
        if bytes[i] == b'['
            && let Some((text, url, end_idx)) = parse_md_bracket_paren(line, i)
        {
            // Recursively sanitize inner text (e.g. linked badge image `[![alt](img)](href)`).
            let inner = sanitize_markdown_inline(text, blocked_external_images);
            if is_safe_markdown_link_url(url) {
                out.push('[');
                out.push_str(&inner);
                out.push_str("](");
                out.push_str(url.trim());
                out.push(')');
            } else {
                out.push_str(&inner);
            }
            i = end_idx;
            continue;
        }

        let ch = line[i..].chars().next().unwrap();
        out.push(ch);
        i += ch.len_utf8();
    }
    out
}

/// Parse `[text](target)` starting at `open_bracket_idx`, supporting one level of nested brackets
/// (such as `[![badge](https://...)](https://...)`).
fn parse_md_bracket_paren(s: &str, open_bracket_idx: usize) -> Option<(&str, &str, usize)> {
    let bytes = s.as_bytes();
    if bytes.get(open_bracket_idx) != Some(&b'[') {
        return None;
    }
    let mut depth = 0usize;
    let mut close_bracket = None;
    let mut i = open_bracket_idx;
    while i < bytes.len() {
        match bytes[i] {
            b'\\' => {
                i += 2;
                continue;
            }
            b'[' => depth += 1,
            b']' => {
                depth = depth.saturating_sub(1);
                if depth == 0 {
                    close_bracket = Some(i);
                    break;
                }
            }
            _ => {}
        }
        i += 1;
    }
    let close_bracket = close_bracket?;
    if bytes.get(close_bracket + 1) != Some(&b'(') {
        return None;
    }
    let mut paren_depth = 0usize;
    let mut close_paren = None;
    let mut j = close_bracket + 1;
    while j < bytes.len() {
        match bytes[j] {
            b'\\' => {
                j += 2;
                continue;
            }
            b'(' => paren_depth += 1,
            b')' => {
                paren_depth = paren_depth.saturating_sub(1);
                if paren_depth == 0 {
                    close_paren = Some(j);
                    break;
                }
            }
            _ => {}
        }
        j += 1;
    }
    let close_paren = close_paren?;
    let text = &s[open_bracket_idx + 1..close_bracket];
    let raw_target = s[close_bracket + 2..close_paren].trim();
    // Strip optional Markdown link title: `(https://example.com "title")`.
    let url = raw_target
        .split_whitespace()
        .next()
        .unwrap_or_default()
        .trim_matches(|c| c == '<' || c == '>');
    Some((text, url, close_paren + 1))
}

/// Decode numeric (`&#58;`, `&#x3a;`) and common named HTML entities for URL scheme checking.
fn decode_html_entities(input: &str) -> String {
    let mut out = String::with_capacity(input.len());
    let bytes = input.as_bytes();
    let mut i = 0usize;
    while i < bytes.len() {
        if bytes[i] == b'&' {
            let rest = &input[i + 1..];
            if let Some(hex_rest) = rest.strip_prefix("#x").or_else(|| rest.strip_prefix("#X")) {
                let digits_len = hex_rest
                    .bytes()
                    .take_while(|b| b.is_ascii_hexdigit())
                    .count();
                if digits_len > 0
                    && let Ok(code) = u32::from_str_radix(&hex_rest[..digits_len], 16)
                    && let Some(ch) = char::from_u32(code)
                {
                    out.push(ch);
                    i += 1 + 2 + digits_len;
                    if bytes.get(i) == Some(&b';') {
                        i += 1;
                    }
                    continue;
                }
            } else if let Some(dec_rest) = rest.strip_prefix('#') {
                let digits_len = dec_rest.bytes().take_while(|b| b.is_ascii_digit()).count();
                if digits_len > 0
                    && let Ok(code) = dec_rest[..digits_len].parse::<u32>()
                    && let Some(ch) = char::from_u32(code)
                {
                    out.push(ch);
                    i += 1 + 1 + digits_len;
                    if bytes.get(i) == Some(&b';') {
                        i += 1;
                    }
                    continue;
                }
            } else if let Some(semi) = rest.bytes().take(8).position(|b| b == b';') {
                let name = &rest[..semi];
                let decoded = match name.to_ascii_lowercase().as_str() {
                    "colon" => Some(':'),
                    "tab" => Some('\t'),
                    "newline" => Some('\n'),
                    "sol" => Some('/'),
                    "amp" => Some('&'),
                    _ => None,
                };
                if let Some(ch) = decoded {
                    out.push(ch);
                    i += 1 + semi + 1;
                    continue;
                }
            }
        }
        let ch = input[i..].chars().next().unwrap();
        out.push(ch);
        i += ch.len_utf8();
    }
    out
}

/// Whitelist check for Markdown link URLs: only `https://`, `http://`, or fragment/relative paths.
pub fn is_safe_markdown_link_url(raw_url: &str) -> bool {
    // Decode HTML character references first so `javascript&#58;` / `javascript&colon;` / `&#x3a;`
    // are exposed before scheme inspection, then strip ASCII control chars & whitespace.
    let decoded = decode_html_entities(raw_url);
    let cleaned: String = decoded
        .chars()
        .filter(|c| !c.is_ascii_control() && !c.is_whitespace())
        .collect();
    if cleaned.is_empty() {
        return false;
    }
    let lower = cleaned.to_ascii_lowercase();
    let raw_cleaned: String = raw_url
        .chars()
        .filter(|c| !c.is_ascii_control() && !c.is_whitespace())
        .collect();
    let raw_lower = raw_cleaned.to_ascii_lowercase();

    if lower.starts_with("https://") || lower.starts_with("http://") || lower.starts_with('#') {
        // Ensure the raw URL itself was not entity-obfuscating the scheme prefix.
        return raw_lower.starts_with("https://")
            || raw_lower.starts_with("http://")
            || raw_lower.starts_with('#');
    }
    // Reject protocol-relative `//evil.example` and any explicit unknown/dangerous scheme `foo:`.
    if lower.starts_with("//") {
        return false;
    }
    // Allow relative paths that do not contain a scheme colon or HTML entity before the first `/`.
    let first_slash = lower.find('/').unwrap_or(lower.len());
    let raw_first_slash = raw_lower.find('/').unwrap_or(raw_lower.len());
    !lower[..first_slash].contains(':')
        && !raw_lower[..raw_first_slash].contains(':')
        && !raw_lower[..raw_first_slash].contains('&')
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reference_continuations_keep_the_label_and_apply_the_same_url_policy() {
        for gap in [" ", "\n  ", " \t\r\n\t"] {
            for (left, right) in [("", ""), ("<", "> \"title\"")] {
                let input = format!("[下载]:{gap}{left}weights.gguf?token=PRIVATE{right}");
                assert_eq!(
                    sanitize_model_card_markdown(&input).markdown,
                    input.replace("\r\n", "\n")
                );
                for target in [
                    "javascript:alert(1)",
                    "weights.gguf&#63;token=PRIVATE",
                    "//blocked.invalid/x",
                ] {
                    let input = format!("[x]:{gap}{left}{target}{right}\nNote: why?");
                    assert_eq!(sanitize_model_card_markdown(&input).markdown, "Note: why?");
                }
            }
        }
    }

    #[test]
    fn continuation_destination_is_independent_of_title_line_breaks() {
        for target in [
            "(fp16)weights.gguf?token=PRIVATE",
            r"(a\(b)模型.gguf?token=PRIVATE",
            "weights.gguf?token=PRIVATE",
        ] {
            for title in [
                "",
                " \"first\nsecond\"",
                " 'first\nsecond'",
                " (first\nsecond)",
                "\n  \"next line\"",
                "\n  (first\nsecond)",
            ] {
                let input = format!("[download]:\n  {target}{title}\nNote: why?");
                assert_eq!(sanitize_model_card_markdown(&input).markdown, input);
            }
        }
        let unsafe_target = "[bad]:\n  javascript:alert(1) \"first\nsecond\"\nNote: why?";
        let result = sanitize_model_card_markdown(unsafe_target);
        assert!(!result.markdown.contains("javascript:"));
        assert!(result.markdown.ends_with("Note: why?"));
    }

    #[test]
    fn reference_query_is_not_inline_markdown() {
        let url = "https://repo.invalid/file?preview=![p](thumb)&token=PRIVATE";
        for gap in [" ", "\n  "] {
            for target in [url.to_owned(), format!("<{url}>")] {
                let prefix = format!("[下载]:{gap}{target}");
                let result = sanitize_model_card_markdown(&prefix);
                assert_eq!(result.markdown, prefix);
                assert_eq!(result.blocked_external_images, 0);
                let result = sanitize_model_card_markdown(&format!("{prefix} \"![cover](thumb)\""));
                assert_eq!(
                    result.markdown,
                    format!("{prefix} \"[External image blocked: cover]\"")
                );
                assert_eq!(result.blocked_external_images, 1);
            }
        }
    }

    #[test]
    fn reference_titles_and_trailing_prose_share_inline_safety_and_image_counts() {
        for prefix in [
            "[empty]:\nSee",
            "[same]: weights.gguf",
            "[download]:\n  weights.gguf?token=PRIVATE",
        ] {
            for suffix in ["\" for details.", " first\nsecond\""] {
                let input = format!(
                    "{prefix} \"[bad](javascript:alert(1)) ![pixel](https://repo.invalid/p){suffix}"
                );
                let result = sanitize_model_card_markdown(&input);
                assert_eq!(
                    result.markdown,
                    format!("{prefix} \"bad [External image blocked: pixel]{suffix}")
                );
                assert_eq!(result.blocked_external_images, 1);
            }
        }
    }

    #[test]
    fn empty_reference_cannot_consume_a_new_block_or_bypass_inline_sanitizing() {
        for body in [
            "\nNext paragraph",
            "# Heading",
            "\"title\"",
            "Note: why?",
            "Note: \"why?\"",
            "Reminder: (more details)",
            "(ordinary multiword paragraph)",
            "```md\nNote: why?\n```",
            "[next]: file.txt",
            "ordinary multiword paragraph",
        ] {
            let input = format!("[empty]:\n{body}");
            assert_eq!(sanitize_model_card_markdown(&input).markdown, body.trim());
        }
        let input = "[empty]:\n[bad](javascript:alert(1))\n[x]:\n<img src=x onerror=alert(1)>\n[end]: <br>\n[img]:\n![pixel](https://example.invalid/pixel)";
        let result = sanitize_model_card_markdown(input);
        assert_eq!(result.blocked_external_images, 1);
        assert!(result.markdown.contains("[External image blocked: pixel]"));
        assert!(result.markdown.contains("bad"));
        assert!(!result.markdown.contains("alert") && !result.markdown.contains('<'));
    }

    #[test]
    fn strips_scripts_iframes_raw_html_and_event_handlers() {
        let raw = r#"
# Kokoro TTS

<script>alert('xss')</script>
<SCRIPT type="text/javascript">fetch('https://evil.example/steal')</SCRIPT>
<iframe src="https://evil.example/frame"></iframe>
<img src="x" onerror="alert(1)" />
<div onclick="steal()">Safe text inside div</div>
<!-- hidden comment -->
<a href="javascript:alert(2)">Bad HTML link</a>

Safe paragraph with **bold** and [docs](https://huggingface.co/audio-cpp/audio.cpp-gguf).
"#;

        let sanitized = sanitize_model_card_markdown(raw);
        assert!(!sanitized.markdown.contains("<script"));
        assert!(!sanitized.markdown.contains("alert("));
        assert!(!sanitized.markdown.contains("<iframe"));
        assert!(!sanitized.markdown.contains("<img"));
        assert!(!sanitized.markdown.contains("onerror"));
        assert!(!sanitized.markdown.contains("onclick"));
        assert!(!sanitized.markdown.contains("<div"));
        assert!(!sanitized.markdown.contains("javascript:"));
        assert!(!sanitized.markdown.contains("hidden comment"));
        assert!(sanitized.markdown.contains("# Kokoro TTS"));
        assert!(sanitized.markdown.contains("Safe text inside div"));
        assert!(
            sanitized
                .markdown
                .contains("[docs](https://huggingface.co/audio-cpp/audio.cpp-gguf)")
        );
        assert!(sanitized.stripped_html_tags >= 6);
    }

    #[test]
    fn blocks_external_markdown_images_and_dangerous_link_schemes() {
        let raw = r#"
![tracker](https://evil.example/track.png)
![](https://evil.example/pixel.gif)
[![build badge](https://img.shields.io/badge.svg)](https://github.com/0xShug0/audio.cpp)
[click me](javascript:alert(1))
[obfuscated](java	script:alert(2))
[data link](data:text/html,<script>alert(3)</script>)
[anchor](#usage)
[ref-bad]: javascript:void(0)
[ref-ok]: https://example.com/license
"#;

        let sanitized = sanitize_model_card_markdown(raw);
        assert_eq!(sanitized.blocked_external_images, 3);
        assert!(
            !sanitized
                .markdown
                .contains("https://evil.example/track.png")
        );
        assert!(
            !sanitized
                .markdown
                .contains("https://evil.example/pixel.gif")
        );
        assert!(!sanitized.markdown.contains("img.shields.io"));
        assert!(
            sanitized
                .markdown
                .contains("[External image blocked: tracker]")
        );
        assert!(sanitized.markdown.contains("[External image blocked]"));
        assert!(sanitized.markdown.contains(
            "[[External image blocked: build badge]](https://github.com/0xShug0/audio.cpp)"
        ));
        assert!(!sanitized.markdown.contains("javascript:"));
        assert!(!sanitized.markdown.contains("data:text/html"));
        assert!(sanitized.markdown.contains("click me"));
        assert!(sanitized.markdown.contains("[anchor](#usage)"));
        assert!(!sanitized.markdown.contains("[ref-bad]"));
        assert!(
            sanitized
                .markdown
                .contains("[ref-ok]: https://example.com/license")
        );
    }

    #[test]
    fn blocks_unmatched_backtick_multiline_html_and_entity_encoded_schemes() {
        // 1. Unmatched backtick must not disable HTML stripping or link sanitization for rest of line.
        let unmatched =
            "Here is a lone ` backtick <img src=x onerror=alert(1)> and [xss](javascript:alert(2))";
        let res1 = sanitize_model_card_markdown(unmatched);
        assert!(!res1.markdown.contains("<img"), "got: {}", res1.markdown);
        assert!(!res1.markdown.contains("onerror"), "got: {}", res1.markdown);
        assert!(
            !res1.markdown.contains("javascript:"),
            "got: {}",
            res1.markdown
        );
        // Paired inline code spans remain intact.
        let paired = "Use `<img src=x>` safely and `code` here.";
        let res_paired = sanitize_model_card_markdown(paired);
        assert!(res_paired.markdown.contains("`<img src=x>`"));

        // 2. Multi-line raw HTML tags outside fenced code blocks must be stripped.
        let multiline = "Hello\n<img\nsrc=x\nonerror=alert(1)>\nWorld";
        let res2 = sanitize_model_card_markdown(multiline);
        assert!(!res2.markdown.contains("<img"), "got: {}", res2.markdown);
        assert!(!res2.markdown.contains("onerror"), "got: {}", res2.markdown);
        assert!(res2.markdown.contains("Hello"));
        assert!(res2.markdown.contains("World"));

        // 3. Entity-encoded schemes in Markdown links must be rejected.
        let entity_links = r#"
[dec](javascript&#58;alert(1))
[hex](javascript&#x3a;alert(2))
[named](javascript&colon;alert(3))
[vbs](vbscript&#58;msgbox(1))
[data](data&colon;text/html,hi)
[lead](&#106;avascript:alert(4))
[ok](docs/readme.md?a=1&b=2)
"#;
        let res3 = sanitize_model_card_markdown(entity_links);
        assert!(!res3.markdown.contains("alert("), "got: {}", res3.markdown);
        assert!(!res3.markdown.contains("msgbox("), "got: {}", res3.markdown);
        assert!(
            !res3.markdown.contains("text/html"),
            "got: {}",
            res3.markdown
        );
        assert!(
            res3.markdown.contains("[ok](docs/readme.md?a=1&b=2)"),
            "got: {}",
            res3.markdown
        );
    }
}
