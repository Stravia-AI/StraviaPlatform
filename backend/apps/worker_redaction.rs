//! CLI 不依赖节点协议 crate；两端共用模型文本的凭据边界，分别投影 URL。

fn hf_tokens(text: &str) -> impl Iterator<Item = std::ops::Range<usize>> + '_ {
    text.match_indices("hf_").filter_map(|(start, prefix)| {
        if start > 0 && text.as_bytes()[start - 1].is_ascii_alphanumeric() {
            return None;
        }
        // 下划线可以是 Markdown 强调符；只计算前缀之后连续的字母数字。
        let body = start + prefix.len();
        let len = text[body..]
            .bytes()
            .take_while(u8::is_ascii_alphanumeric)
            .count();
        (len >= 30).then_some(start..body + len)
    })
}

pub(super) fn contains_hf_token(text: &str) -> bool {
    hf_tokens(text).next().is_some()
}

// 只解码 URL 语义，输出仍按原文的字节范围拼接。实体中的引号不能关闭 HTML 属性。
// 日志也遮蔽缺分号的数字引用和任意大小写的分隔符，不能直接套用标准实体解码。
fn html_entity(text: &str) -> Option<(usize, char)> {
    let body = text.strip_prefix('&')?;
    if let Some(number) = body.strip_prefix('#') {
        let (digits, radix) = match number.strip_prefix(['x', 'X']) {
            Some(hex) => (hex, 16),
            None => (number, 10),
        };
        let len = digits
            .bytes()
            .take(17)
            .take_while(|b| (*b as char).is_digit(radix))
            .count();
        if !(1..=16).contains(&len) {
            return None;
        }
        let decoded = char::from_u32(u32::from_str_radix(&digits[..len], radix).ok()?)?;
        let end = text.len() - digits.len() + len + usize::from(digits[len..].starts_with(';'));
        return Some((end, decoded));
    }
    let len = body
        .bytes()
        .take(16)
        .take_while(u8::is_ascii_alphabetic)
        .count();
    if len < 2 || !body[len..].starts_with(';') {
        return None;
    }
    let name = &body[..len];
    let decoded = [
        ("commat", '@'),
        ("quest", '?'),
        ("num", '#'),
        ("sol", '/'),
        ("bsol", '\\'),
        ("colon", ':'),
        ("amp", '&'),
        ("quot", '"'),
        ("apos", '\''),
        ("lt", '<'),
        ("gt", '>'),
        ("tab", '\t'),
        ("newline", '\n'),
    ]
    .into_iter()
    .find(|(key, _)| name.eq_ignore_ascii_case(key))
    .map_or(char::REPLACEMENT_CHARACTER, |(_, c)| c);
    Some((len + 2, decoded))
}

fn url_attribute(prefix: &str) -> bool {
    let Some(left) = prefix.trim_end().strip_suffix('=') else {
        return false;
    };
    let left = left.trim_end();
    let name = left
        .rsplit(|c: char| !c.is_ascii_alphanumeric() && !matches!(c, '_' | '-'))
        .next()
        .unwrap_or_default();
    [
        "href",
        "src",
        "action",
        "formaction",
        "cite",
        "poster",
        "data",
    ]
    .iter()
    .any(|key| name.eq_ignore_ascii_case(key))
}

// 与模型卡 sanitize_reference_definition 的非空、无嵌套标签及 trim_start 对齐。
// 只在 ]: 处回看，遇到上一个方括号或行界即停；相邻候选不会反复扫描整行。
fn reference_label(prefix: &str) -> bool {
    let Some(before_close) = prefix.strip_suffix(']') else {
        return false;
    };
    let Some(open) = before_close.rfind(['[', ']', '\r', '\n']) else {
        return false;
    };
    if before_close.as_bytes()[open] != b'[' || open + 1 == before_close.len() {
        return false;
    }
    let before_label = before_close[..open]
        .trim_end_matches(|c: char| c.is_whitespace() && !matches!(c, '\r' | '\n'));
    before_label.is_empty() || before_label.ends_with(['\r', '\n'])
}

#[derive(Default)]
enum Link {
    #[default]
    None,
    Markdown(usize),
    Reference {
        continued: bool,
    },
    Angle,
}

#[derive(Default)]
struct Context {
    quote: Option<char>,
    attribute: bool,
    link: Link,
    escaped: bool,
    parens: usize,
    brackets: usize,
}

impl Context {
    fn explicit_target(&self) -> bool {
        self.attribute || !matches!(self.link, Link::None)
    }

    fn quoted_attribute(&self) -> bool {
        self.attribute && self.quote.is_some()
    }

    // 外层引号与链接目的地分别进出。只有源文本中的定界符属于容器语法。
    fn boundary(&mut self, prefix: &str, c: char, in_url: bool) -> bool {
        let escaped = self.escaped;
        self.escaped = !self.attribute && !escaped && c == '\\';
        if escaped {
            return false;
        }
        if c == ':' && !self.attribute && reference_label(prefix) {
            self.link = Link::Reference { continued: false };
            return true;
        }
        // 内联链接和引用定义都允许 <目标>。标题不属于目标；在第一个原文空白处
        // 结束显式地址，防止标题中的问号被当成另一个相对地址的查询串。
        if matches!(self.link, Link::Markdown(_) | Link::Reference { .. }) {
            if !in_url && c == '<' {
                self.link = Link::Angle;
                return true;
            }
            if in_url && c.is_whitespace() {
                self.link = Link::None;
                return true;
            }
        }
        match &mut self.link {
            Link::Reference { continued } => {
                // 允许目标另起一行，但不越过空行进入下一段。
                if c == '\r' || (c == '\n' && !prefix.ends_with('\r')) {
                    if *continued {
                        self.link = Link::None;
                    } else {
                        *continued = true;
                    }
                }
                return false;
            }
            Link::Markdown(depth) => {
                match c {
                    '(' => *depth += 1,
                    ')' if *depth > 0 => *depth -= 1,
                    ')' => {
                        self.link = Link::None;
                        return true;
                    }
                    _ => {}
                }
                return false;
            }
            Link::Angle => {
                // <a href=...> 在标签名后的空白退出，交还给属性扫描。
                if c == '>' || c.is_whitespace() {
                    self.link = Link::None;
                    return true;
                }
                return false;
            }
            Link::None => {}
        }
        if self.quote == Some(c)
            || (self.attribute && self.quote.is_none() && (c.is_whitespace() || c == '>'))
        {
            self.quote = None;
            self.attribute = false;
            return true;
        }
        if self.attribute {
            return false;
        }
        if c == '(' && prefix.ends_with(']') {
            self.link = Link::Markdown(0);
            return true;
        }
        if c == '<' {
            self.link = Link::Angle;
            return true;
        }
        if self.quote.is_some() {
            return false;
        }
        if !in_url
            && matches!(c, '"' | '\'')
            && prefix
                .chars()
                .next_back()
                .is_none_or(|p| p.is_whitespace() || matches!(p, '=' | ':' | '[' | '{' | ',' | '('))
        {
            self.quote = Some(c);
            self.attribute = url_attribute(prefix);
            return true;
        }
        // 无引号值的首字符仍是 URL 数据，不消费它。只在首个非空白字符回看属性名。
        if !in_url
            && !c.is_whitespace()
            && c != '>'
            && prefix
                .chars()
                .next_back()
                .is_some_and(|p| p == '=' || p.is_whitespace())
            && url_attribute(prefix)
        {
            self.attribute = true;
            self.escaped = false;
        }
        if in_url {
            match c {
                '(' => self.parens += 1,
                '[' => self.brackets += 1,
                ')' if self.parens > 0 => self.parens -= 1,
                ']' if self.brackets > 0 => self.brackets -= 1,
                ')' | ']' | '>' | '"' | '`' => return true,
                _ => {}
            }
        }
        false
    }
}

fn url_char(text: &str, raw: char) -> (usize, char) {
    if raw == '&'
        && let Some(entity) = html_entity(text)
    {
        return entity;
    }
    (raw.len_utf8(), raw)
}

fn ignored_control(c: char) -> bool {
    matches!(c, '\t' | '\n' | '\r')
}

fn is_slash(c: char) -> bool {
    matches!(c, '/' | '\\')
}

// 与 URL 扫描使用相同的字符视图，避免编码斜杠或换行打断授权路径。
fn worker_path(mut text: &str, quoted_attribute: bool) -> bool {
    let mut chars = std::iter::from_fn(|| {
        loop {
            let raw = text.chars().next()?;
            let (len, c) = url_char(text, raw);
            text = &text[len..];
            if !ignored_control(c) || !(quoted_attribute || raw == '&') {
                return Some(if is_slash(c) { '/' } else { c });
            }
        }
    });
    if !"worker/v1/".chars().all(|c| chars.next() == Some(c)) {
        return false;
    }
    let suffix = match chars.next() {
        Some('t') => "ransfers/",
        Some('s') => "treams/",
        _ => return false,
    };
    suffix.chars().all(|c| chars.next() == Some(c))
}

// 一个容器内可以有多个 URL。以下状态只属于当前 URL，不跨空白或控制字符。
struct UrlSpan {
    start: usize,
    host_start: usize,
    authority: bool,
    after_at: Option<usize>,
    sensitive: Option<usize>,
}

impl UrlSpan {
    fn begin(start: usize, end: usize, after_colon: bool) -> Self {
        Self {
            start,
            host_start: end,
            authority: after_colon,
            after_at: None,
            sensitive: None,
        }
    }

    // 显式目标的首段还没出现斜杠时，也要识别查询、片段和意外的 userinfo。
    fn relative(start: usize) -> Self {
        Self::begin(start, start, true)
    }

    fn is_relative(&self) -> bool {
        self.start == self.host_start
    }

    fn project(
        self,
        text: &str,
        end: usize,
        cursor: &mut usize,
        masked: &mut String,
        redact_url: fn(&str) -> String,
    ) {
        if let Some(after_at) = self.after_at {
            masked.push_str(&text[*cursor..self.start]);
            // WHATWG 特殊 scheme 接受多余斜杠及反斜杠。只向协议层传递规范的 //userinfo@。
            let userinfo = &text[self.start..after_at];
            if self.is_relative() {
                masked.push_str("[redacted]");
            } else if userinfo.starts_with("//")
                && self.host_start == self.start + 2
                && !userinfo.contains('&')
            {
                masked.push_str(redact_url(userinfo).trim_end_matches('@'));
            } else {
                masked.push_str("//[redacted]");
            }
            masked.push('@');
            *cursor = after_at;
        }
        if let Some(from) = self.sensitive {
            masked.push_str(&text[*cursor..from]);
            masked.push_str("[redacted]");
            *cursor = end;
        }
    }
}

// 日志可能在任意字节边界截断；不能等 Markdown 链接或 HTML 标签闭合后才识别目标。
fn scrub_urls(text: &str, redact_url: fn(&str) -> String) -> Option<String> {
    let mut masked = String::new();
    let mut cursor = 0;
    let mut pos = 0;
    let mut context = Context::default();
    let mut url = None::<UrlSpan>;
    let mut after_colon = false;
    while pos < text.len() {
        let start = pos;
        let tail = &text[start..];
        let raw = tail.chars().next().unwrap();
        let (len, c) = url_char(tail, raw);
        pos += len;
        // 只有原文空白才能结束地址；实体解码得到的空白不是容器语法。
        let separator = !context.quoted_attribute() && (raw.is_whitespace() || raw.is_control());
        let boundary = context.boundary(&text[..start], raw, url.is_some());
        if !boundary && ignored_control(c) && (context.quoted_attribute() || raw == '&') {
            if let Some(current) = &mut url
                && current.host_start == start
                && !current.is_relative()
            {
                current.host_start = pos;
            }
            continue;
        }
        let escaped_punctuation = raw == '\\'
            && !context.attribute
            && tail[len..].starts_with(['"', '\'', '(', ')', '[', ']']);
        let slash = is_slash(c) && !escaped_punctuation;
        let next_scheme = slash
            && after_colon
            && !context.attribute
            && context.quote.is_none()
            && matches!(context.link, Link::None)
            && url.as_ref().is_some_and(|u| u.sensitive.is_none());
        if separator || boundary || next_scheme {
            if let Some(current) = url.take() {
                current.project(text, start, &mut cursor, &mut masked, redact_url);
            }
            context.parens = 0;
            context.brackets = 0;
            context.escaped = false;
            if !next_scheme {
                after_colon = false;
                continue;
            }
        }
        if url.is_none() && !slash && context.explicit_target() {
            url = Some(UrlSpan::relative(start));
        }
        let ambiguous = raw == '&' && len == 1 && tail.starts_with("&#");
        if c == 'w'
            && url.as_ref().is_none_or(|u| u.sensitive.is_none())
            && worker_path(tail, context.quoted_attribute())
        {
            url.get_or_insert_with(|| UrlSpan::begin(start, pos, false))
                .sensitive = Some(start);
        } else if slash
            && url
                .as_ref()
                .is_none_or(|u| u.is_relative() && u.after_at.is_none() && u.sensitive.is_none())
        {
            url = Some(UrlSpan::begin(start, pos, after_colon));
        } else if let Some(current) = url.as_mut().filter(|u| u.sensitive.is_none()) {
            if ambiguous {
                // 无法安全解码或超长的数字引用可能隐藏任意分隔符。
                current.after_at = None;
                current.sensitive = Some(current.host_start);
            } else if matches!(c, '?' | '#') {
                current.sensitive = Some(pos);
            } else if slash {
                current.authority = current.host_start == start;
                if current.authority {
                    current.host_start = pos;
                }
            } else if current.authority && c == '@' {
                current.after_at = Some(pos);
            }
        }
        after_colon = c == ':';
    }
    if let Some(current) = url {
        current.project(text, pos, &mut cursor, &mut masked, redact_url);
    }
    if cursor == 0 {
        return None;
    }
    masked.push_str(&text[cursor..]);
    Some(masked)
}

pub(super) fn scrub(text: &mut String, redact_url: fn(&str) -> String) {
    if (text.contains(['@', '?', '#', '&', '\\']) || text.contains("worker/v1/"))
        && let Some(masked) = scrub_urls(text, redact_url)
    {
        *text = masked;
    }
    if !contains_hf_token(text) {
        return;
    }
    let mut masked = String::with_capacity(text.len());
    let mut cursor = 0;
    for token in hf_tokens(text) {
        masked.push_str(&text[cursor..token.start]);
        masked.push_str("[redacted]");
        cursor = token.end;
    }
    masked.push_str(&text[cursor..]);
    *text = masked;
}

#[cfg(test)]
mod tests {
    use super::*;

    fn project(input: &str) -> String {
        let mut output = input.to_owned();
        scrub(&mut output, |_| "//[redacted]".into());
        output
    }

    #[test]
    fn truncated_destinations_still_mask_nonstandard_entities() {
        for (input, expected) in [
            ("[doc](relative&#63PRIVATE", "[doc](relative&#63[redacted]"),
            (
                "[doc]:\n<relative&QuEsT;PRIVATE",
                "[doc]:\n<relative&QuEsT;[redacted]",
            ),
            (
                "<a href='relative&#x23PRIVATE",
                "<a href='relative&#x23[redacted]",
            ),
            (
                "<img src=relative&NuM;PRIVATE",
                "<img src=relative&NuM;[redacted]",
            ),
            ("[doc](relative&#x", "[doc]([redacted]"),
        ] {
            assert_eq!(project(input), expected);
        }
    }

    #[test]
    fn embedded_authorities_include_extra_slashes_and_html_entities() {
        for slashes in ["///", "////", r"\\", r"/\/", r"\"] {
            let link = format!("[d](https:{slashes}USER:PASS@repo.invalid/x)");
            assert_eq!(project(&link), "[d](https://[redacted]@repo.invalid/x)");
        }
        for at in ["&#64;", "&#x40;", "&#X40;", "&#00064;", "&commat;"] {
            let html = format!(r#"<a href="https://USER:PASS{at}repo.invalid/x">d</a>"#);
            assert_eq!(
                project(&html),
                r#"<a href="https://[redacted]@repo.invalid/x">d</a>"#
            );
        }
    }

    #[test]
    fn markdown_emphasis_does_not_hide_tokens_or_destroy_hub_ids() {
        let token = format!("hf_{}", "a7".repeat(17));
        for marker in ["__", "*", "`", ""] {
            let input = format!("{marker}{token}{marker}");
            assert!(contains_hf_token(&input));
            assert_eq!(project(&input), format!("{marker}[redacted]{marker}"));
        }
        let plain = format!("hf_hub_download org/repo@main my{token} hf_name");
        assert!(!contains_hf_token(&plain));
        assert_eq!(project(&plain), plain);
    }

    #[test]
    fn only_the_opening_context_can_end_a_url() {
        for (input, expected) in [
            (
                "[d](https://a.invalid/?q=O'Reilly&sig=PRIVATE)",
                "[d](https://a.invalid/?[redacted])",
            ),
            (
                "[d](https://a.invalid/a:/b?q=O'Reilly&sig=PRIVATE)",
                "[d](https://a.invalid/a:/b?[redacted])",
            ),
            (
                r#"href="https://USER:PA)SS&#64;repo.invalid/x""#,
                r#"href="https://[redacted]@repo.invalid/x""#,
            ),
            (
                r#"href="https://USER:P')SS@repo.invalid/x?q=O'Reilly&sig=PRIVATE""#,
                r#"href="https://[redacted]@repo.invalid/x?[redacted]""#,
            ),
            (
                r#"href='https://USER:P")SS&#x40;repo.invalid/x#fragment")PRIVATE'"#,
                r#"href='https://[redacted]@repo.invalid/x#[redacted]'"#,
            ),
            (
                r#"<https://USER:P)SS@repo.invalid/x?q="')PRIVATE>"#,
                "<https://[redacted]@repo.invalid/x?[redacted]>",
            ),
            (
                r#"{"url":"https://a.invalid/?q=\"quoted\"&sig=PRIVATE","ok":true}"#,
                r#"{"url":"https://a.invalid/?[redacted]","ok":true}"#,
            ),
        ] {
            let suffix = "[next](https://b.invalid/)";
            assert_eq!(
                project(&format!("{input}{suffix}")),
                format!("{expected}{suffix}")
            );
        }
    }

    #[test]
    fn bare_apostrophe_is_data_but_a_matching_quote_closes_the_container() {
        assert_eq!(
            project("https://a.invalid/?q=O'Reilly&sig=PRIVATE"),
            "https://a.invalid/?[redacted]"
        );
        assert_eq!(
            project("https://USER:O'Reilly@repo.invalid/x"),
            "https://[redacted]@repo.invalid/x"
        );
        assert_eq!(
            project("'https://a.invalid/?key=PRIVATE'[ok](https://b.invalid/)"),
            "'https://a.invalid/?[redacted]'[ok](https://b.invalid/)"
        );
    }

    #[test]
    fn separate_urls_share_only_the_outer_delimiter() {
        assert_eq!(
            project(r#"{"msg":"https://a.invalid/ https://USER:PASS@repo.invalid/x"}"#),
            r#"{"msg":"https://a.invalid/ https://[redacted]@repo.invalid/x"}"#
        );
        assert_eq!(
            project(r#"{"msg":"https://a.invalid/?q=1 https://USER:PASS@repo.invalid/?k=2"}"#),
            r#"{"msg":"https://a.invalid/?[redacted] https://[redacted]@repo.invalid/?[redacted]"}"#
        );
        for separator in [" ", "\n", "\t", "\u{1f}", "\u{3000}"] {
            let input = format!(
                r#""see https://a.invalid/#private{separator}and https://USER:P')SS@repo.invalid/x?private" end"#
            );
            let expected = format!(
                r#""see https://a.invalid/#[redacted]{separator}and https://[redacted]@repo.invalid/x?[redacted]" end"#
            );
            assert_eq!(project(&input), expected);
        }
    }

    #[test]
    fn html_character_references_in_authority_are_atomic() {
        for punctuation in ["&#33;", "&#x21;", "&#X0021;", "&amp;", "&#33;&#x21;"] {
            for at in ["@", "&#64;", "&#000064;", "&#x40;", "&#X40;", "&commat;"] {
                let input = format!(r#"href="https://USER:PASS{punctuation}{at}repo.invalid/x""#);
                assert_eq!(
                    project(&input),
                    r#"href="https://[redacted]@repo.invalid/x""#
                );
            }
        }
        assert_eq!(
            project("https://a.invalid/&#33;file#private"),
            "https://a.invalid/&#33;file#[redacted]"
        );
        let long = format!("https://USER:PASS&#{}64;repo.invalid/x", "0".repeat(1000));
        assert_eq!(project(&long), "https://[redacted]");
    }

    #[test]
    fn links_in_closed_and_unclosed_quotes_have_independent_urls() {
        for quote in ["\"", "'"] {
            for end in [quote, ""] {
                for (links, masked) in [
                    (
                        "[a](https://a.invalid/)[b](https://USER:PASS@repo.invalid/x)",
                        "[a](https://a.invalid/)[b](https://[redacted]@repo.invalid/x)",
                    ),
                    (
                        "[a](https://a.invalid/?q=1)[b](https://USER:PASS@repo.invalid/?k=2)",
                        "[a](https://a.invalid/?[redacted])[b](https://[redacted]@repo.invalid/?[redacted])",
                    ),
                    (
                        "<https://a.invalid/?q=1><https://USER:PASS@repo.invalid/#private>",
                        "<https://a.invalid/?[redacted]><https://[redacted]@repo.invalid/#[redacted]>",
                    ),
                    (
                        "[a](https://a.invalid/(path)?q=(x))[b](https://USER:PASS@repo.invalid/x)<https://b.invalid/#private>",
                        "[a](https://a.invalid/(path)?[redacted])[b](https://[redacted]@repo.invalid/x)<https://b.invalid/#[redacted]>",
                    ),
                ] {
                    assert_eq!(
                        project(&format!("{quote}{links}{end}")),
                        format!("{quote}{masked}{end}")
                    );
                }
            }
        }
    }

    #[test]
    fn url_attributes_remove_browser_ignored_controls_before_parsing() {
        for attr in [
            "href",
            "SrC",
            "ACTION",
            "formAction",
            "cite",
            "poster",
            "data",
        ] {
            for quote in ["\"", "'"] {
                for gap in [
                    "\t",
                    "\n",
                    "\r",
                    "&#9;",
                    "&#10;",
                    "&#13;",
                    "&#x0a;",
                    "&TAB;",
                    "&NewLine;",
                ] {
                    let open = format!("<a {attr} =  {quote}");
                    let input = format!(
                        "{open}https://USER:PA{gap}SS@repo.invalid/x?q=foo{gap}PRIVATE{quote} rel=next>"
                    );
                    assert_eq!(
                        project(&input),
                        format!(
                            "{open}https://[redacted]@repo.invalid/x?[redacted]{quote} rel=next>"
                        )
                    );
                }
            }
        }
        assert_eq!(
            project("href='https:/&#9;/USER:PASS@repo.invalid/x'"),
            "href='https://[redacted]@repo.invalid/x'"
        );
    }

    #[test]
    fn decoded_url_structure_does_not_change_html_boundaries() {
        for separator in ["&#63;", "&#x3f;", "&#35;", "&#x23;", "&Quest;", "&NUM;"] {
            let input = format!(r#"href="https://a.invalid/x{separator}sig=PRIVATE" next"#);
            assert_eq!(
                project(&input),
                format!(r#"href="https://a.invalid/x{separator}[redacted]" next"#)
            );
        }
        for slash in ["&#47;", "&#92;", "&sol;", "&bsol;"] {
            let input = format!(
                "href='https&colon;{slash}{slash}USER:&quot;&apos;&lt;&gt;&amp;&copy;&CoMMat;repo.invalid{slash}x&quest;PRIVATE'"
            );
            assert_eq!(
                project(&input),
                format!("href='https&colon;//[redacted]@repo.invalid{slash}x&quest;[redacted]'")
            );
        }
        let clean = r#"href="https&colon;&sol;&sol;repo.invalid/a&#x1F41D;&copy;/b""#;
        assert_eq!(project(clean), clean);
        assert_eq!(
            project("href='file&num;PRIVATE'"),
            "href='file&num;[redacted]'"
        );
        assert_eq!(
            project("href='/worker&#47;v1/stre&Tab;ams/PRIVATE'"),
            "href='/[redacted]'"
        );
    }

    #[test]
    fn decoded_whitespace_is_url_data_not_a_text_boundary() {
        for gap in ["&#9;", "&#10;", "&#13;", "&#32;", "&tab;", "&newline;"] {
            assert_eq!(
                project(&format!("<a href=https://USER:PA{gap}SS@repo.invalid/x>")),
                "<a href=https://[redacted]@repo.invalid/x>"
            );
            assert_eq!(
                project(&format!(
                    "[d](https://a.invalid/x?q=one{gap}two&sig=PRIVATE)[next](ok)"
                )),
                "[d](https://a.invalid/x?[redacted])[next](ok)"
            );
            assert_eq!(
                project(&format!(
                    "<img SrC = https://a.invalid/?q=x{gap}PRIVATE alt=image>"
                )),
                "<img SrC = https://a.invalid/?[redacted] alt=image>"
            );
        }
        assert_eq!(
            project("<a href=file?q=PRIVATE\tsrc=image#PRIVATE>"),
            "<a href=file?[redacted]\tsrc=image#[redacted]>"
        );
    }

    #[test]
    fn explicit_relative_destinations_hide_secrets_but_plain_questions_do_not() {
        for marker in ["?", "#", "&#63;", "&#35;", "&quest;", "&num;"] {
            let input = format!("[download](weights.gguf{marker}token=PRIVATE)[ok](readme)");
            assert_eq!(
                project(&input),
                format!("[download](weights.gguf{marker}[redacted])[ok](readme)")
            );
            let html = format!("<a href=weights.gguf{marker}token=PRIVATE title=ok>");
            assert_eq!(
                project(&html),
                format!("<a href=weights.gguf{marker}[redacted] title=ok>")
            );
        }
        assert_eq!(
            project("[x](USER:PASS@host?secret)"),
            "[x]([redacted]@host?[redacted])"
        );
        assert_eq!(
            project("href='USER:PASS&#64;host'"),
            "href='[redacted]@host'"
        );
        let plain = "Where? weights.gguf? What next? [hub](org/repo@main) hf_hub_download";
        assert_eq!(project(plain), plain);
    }

    #[test]
    fn worker_grants_use_decoded_path_separators() {
        for slash in ["/", "\\", "&#47;", "&#92;", "&sol;", "&bsol;"] {
            for kind in ["streams", "transfers"] {
                assert_eq!(
                    project(&format!(
                        "https://host.invalid/worker/v1/{kind}{slash}PRIVATE"
                    )),
                    "https://host.invalid/[redacted]"
                );
                assert_eq!(
                    project(&format!("worker{slash}v1{slash}{kind}{slash}PRIVATE")),
                    "[redacted]"
                );
            }
        }
    }

    #[test]
    fn reference_definitions_mask_only_the_destination() {
        for indent in ["", " ", "  ", "   ", "\t"] {
            for marker in ["?", "&#63;", "&#x3f;", "&quest;", "#", "&num;"] {
                let label = format!("{indent}[download]: ");
                for (open, close) in [("", ""), ("<", "> \"title\"")] {
                    let input = format!("{label}{open}weights.gguf{marker}token=PRIVATE{close}");
                    assert_eq!(
                        project(&input),
                        format!("{label}{open}weights.gguf{marker}[redacted]{close}")
                    );
                }
            }
        }
        let input = "[下载]:\r\n  <权重.gguf?secret>\r\n  \"可选标题?\"\n [b]:model#private 'why?'\nNote: why?";
        assert_eq!(
            project(input),
            "[下载]:\r\n  <权重.gguf?[redacted]>\r\n  \"可选标题?\"\n [b]:model#[redacted] 'why?'\nNote: why?"
        );
        let plain = "Note: why?\n[]: why?\n[a[b]]: why?\ntext [link]: why?\n[empty]:\n\nwhy?\n[hub]: org/repo@main \"hf_hub_download\"";
        assert_eq!(project(plain), plain);
    }

    #[test]
    fn relative_angle_destinations_and_inline_titles_are_preserved() {
        assert_eq!(
            project("[x](<a?PRIVATE> \"why?\")[y](b#PRIVATE 'what?') <c&quest;PRIVATE>"),
            "[x](<a?[redacted]> \"why?\")[y](b#[redacted] 'what?') <c&quest;[redacted]>"
        );
    }

    #[test]
    fn repeated_references_preserve_line_boundaries() {
        let input = "[a]: b\n[b]: c?private \"why?\"\n".repeat(10_000);
        assert_eq!(
            project(&input),
            "[a]: b\n[b]: c?[redacted] \"why?\"\n".repeat(10_000)
        );
    }

    #[test]
    fn repeated_attributes_and_entities_preserve_every_boundary() {
        let input = "href='https://a.invalid/&amp;&quest;private' ".repeat(10_000);
        let started = std::time::Instant::now();
        let output = project(&input);
        eprintln!("10,000 attributes: {:?}", started.elapsed());
        assert_eq!(
            output,
            "href='https://a.invalid/&amp;&quest;[redacted]' ".repeat(10_000)
        );
    }

    #[test]
    fn repeated_scheme_candidates_advance_without_rescanning_the_tail() {
        let prefix = "a:/".repeat(10_000);
        let input = format!("{prefix}?q=1");
        let started = std::time::Instant::now();
        let output = project(&input);
        eprintln!("10,000 scheme candidates: {:?}", started.elapsed());
        assert_eq!(output, format!("{prefix}?[redacted]"));
    }

    #[test]
    fn query_and_fragment_stop_at_link_boundaries() {
        assert_eq!(
            project("[a](https://a.invalid?q=1)[b](https://b.invalid/)"),
            "[a](https://a.invalid?[redacted])[b](https://b.invalid/)"
        );
        assert_eq!(
            project(r"[a](https://a.invalid/f(x)?q=(a)\)hidden)[b](https://b.invalid/f(y)#secret)"),
            "[a](https://a.invalid/f(x)?[redacted])[b](https://b.invalid/f(y)#[redacted])"
        );
        assert_eq!(
            project("worker/v1/transfers/private [x](/worker/v1/streams/private)"),
            "[redacted] [x](/[redacted])"
        );
        for delimiter in ["]", ">", "\"", " ", "\n"] {
            let suffix = format!("{delimiter}[ok](https://b.invalid/)");
            assert_eq!(
                project(&format!("https://a.invalid?private{suffix}")),
                format!("https://a.invalid?[redacted]{suffix}")
            );
        }
    }
}
