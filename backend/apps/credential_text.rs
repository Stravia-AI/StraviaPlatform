// 固定长度前缀检查；不能对每个候选反复搜索剩余的全文。
fn github_token(bytes: &[u8]) -> bool {
    let (prefix, length) = if bytes.starts_with(b"github_pat_") {
        (11, 82)
    } else if [b"ghp_", b"gho_", b"ghu_", b"ghs_", b"ghr_"]
        .iter()
        .any(|p| bytes.starts_with(*p))
    {
        (4, 36)
    } else {
        return false;
    };
    bytes.get(prefix..prefix + length).is_some_and(|s| {
        s.iter()
            .all(|b| b.is_ascii_alphanumeric() || (prefix == 11 && *b == b'_'))
    })
}

fn is_secret_body_byte(b: u8) -> bool {
    b.is_ascii_alphanumeric() || matches!(b, b'_' | b'-')
}

fn has_secret_body_prefix(bytes: &[u8], min_len: usize) -> bool {
    bytes
        .get(..min_len)
        .is_some_and(|head| head.iter().all(|&b| is_secret_body_byte(b)))
}

fn sk_api_key(rest: &[u8]) -> bool {
    if !rest.starts_with(b"sk-") {
        return false;
    }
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
            return has_secret_body_prefix(tail, 6);
        }
    }
    has_secret_body_prefix(&rest[3..], 16)
}

fn google_api_key(rest: &[u8]) -> bool {
    rest.strip_prefix(b"AIza")
        .is_some_and(|tail| has_secret_body_prefix(tail, 16))
}

fn slack_token(rest: &[u8]) -> bool {
    [b"xoxb-", b"xoxa-", b"xoxp-", b"xoxr-", b"xoxs-"]
        .iter()
        .any(|prefix| {
            rest.strip_prefix(*prefix).is_some_and(|tail| {
                tail.get(..10).is_some_and(|head| {
                    head.iter().all(|&b| b.is_ascii_alphanumeric() || b == b'-')
                })
            })
        })
}

fn aws_access_key_id(rest: &[u8]) -> bool {
    (rest.starts_with(b"AKIA") || rest.starts_with(b"ASIA"))
        && rest.get(4..20).is_some_and(|body| {
            body.iter()
                .all(|b| b.is_ascii_uppercase() || b.is_ascii_digit())
        })
        && rest.get(20).is_none_or(|b| !b.is_ascii_alphanumeric())
}

const MAX_JWT_HEADER_LEN: usize = 512;
const MAX_JWT_PAYLOAD_LEN: usize = 16_384;

fn jwt_token(rest: &[u8]) -> bool {
    if !rest.starts_with(b"eyJ") {
        return false;
    }
    let seg1 = rest
        .iter()
        .take(MAX_JWT_HEADER_LEN + 1)
        .take_while(|&&b| is_secret_body_byte(b))
        .count();
    if !(10..=MAX_JWT_HEADER_LEN).contains(&seg1) || rest.get(seg1) != Some(&b'.') {
        return false;
    }
    let after1 = &rest[seg1 + 1..];
    let seg2 = after1
        .iter()
        .take(MAX_JWT_PAYLOAD_LEN + 1)
        .take_while(|&&b| is_secret_body_byte(b))
        .count();
    if !(4..=MAX_JWT_PAYLOAD_LEN).contains(&seg2) || after1.get(seg2) != Some(&b'.') {
        return false;
    }
    has_secret_body_prefix(&after1[seg2 + 1..], 4)
}

// Basic 的 Base64 载荷必须含 user:password 分隔符；不解出或保存凭据。
fn basic_credentials(input: &[u8]) -> bool {
    let mut bits = 0;
    let mut chunk = 0u16;
    for &byte in input.iter().skip_while(|b| b.is_ascii_whitespace()) {
        let sextet = match byte {
            b'A'..=b'Z' => byte - b'A',
            b'a'..=b'z' => byte - b'a' + 26,
            b'0'..=b'9' => byte - b'0' + 52,
            b'+' => 62,
            b'/' => 63,
            _ => break,
        };
        chunk = (chunk << 6) | u16::from(sextet);
        bits += 6;
        if bits >= 8 {
            bits -= 8;
            if (chunk >> bits) as u8 == b':' {
                return true;
            }
        }
    }
    false
}

/// 结构化凭据名和显式赋值共用归一化后缀；不把孤立的普通单词当作凭据。
pub(super) fn secret_name(name: &str) -> bool {
    let reversed = name
        .bytes()
        .rev()
        .filter(u8::is_ascii_alphanumeric)
        .map(|b| b.to_ascii_lowercase());
    [
        "apikey",
        "accesskey",
        "accesskeyid",
        "privatekey",
        "authkey",
        "secretkey",
        "signingkey",
        "sessionkey",
        "rawkey",
        "token",
        "password",
        "secret",
        "credential",
        "credentials",
        "authorization",
        "cookie",
        "cookies",
        "ticket",
        "signature",
        "proxypass",
        "proxyuser",
        "proxyauth",
        "apikeyvalue",
    ]
    .iter()
    .any(|suffix| reversed.clone().take(suffix.len()).eq(suffix.bytes().rev()))
}

/// 非词边界后的协议相对链接；组合标记只能延续已有的词。只扫描一次，避免对密集的 // 反复搜索后缀。
pub(super) fn relative_url(segment: &str) -> bool {
    let mut previous_word = false;
    for (i, ch) in segment.char_indices() {
        if !previous_word && ch == '/' && segment[i + 1..].starts_with('/') {
            return segment[i + 2..].contains(['?', '@', ':', '.', '#']);
        }
        // U+0345 同时也是 Alphabetic，必须先判断延续标记。
        if !ch.is_ascii() && ch.escape_debug().next() == Some('\\') {
            previous_word &= ch.is_alphabetic()
                || matches!(ch,'\u{0300}'..='\u{036f}'|'\u{1ab0}'..='\u{1aff}'|'\u{1dc0}'..='\u{1dff}'|'\u{20d0}'..='\u{20ff}'|'\u{fe20}'..='\u{fe2f}');
        } else {
            previous_word = ch.is_alphanumeric();
        }
    }
    false
}

pub(super) fn protected_field(name: &str) -> bool {
    secret_name(name)
        || matches!(
            name.to_ascii_lowercase().as_str(),
            "key"
                | "headers"
                | "callback_url"
                | "authorization_code"
                | "vendor_options"
                | "proxy_url"
                | "error"
                | "error_message"
                | "details"
        )
}

pub(super) fn compound_label(label: &str) -> bool {
    let lower = label.to_ascii_lowercase();
    secret_name(label)
        && (label.contains(['-', '_', '.'])
            || lower.ends_with("key")
            || (lower != "token" && lower.ends_with("token") && assignment_key(label)))
}

// 不递归解析不可信重定向。只允许一层 URL 解码后的简单标量，混合分隔符、嵌套链接和二次编码全部拒绝。
pub(super) fn sensitive_query(query: &str, masked: Option<fn(&str) -> bool>) -> bool {
    fn scalar(s: &str, limit: usize) -> bool {
        !s.is_empty()
            && s.len() <= limit
            && s.bytes()
                .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b'-'))
    }
    query.is_empty()
        || query.contains([';', '?', '#', '\\'])
        || url::form_urlencoded::parse(query.as_bytes()).any(|(key, value)| {
            if !scalar(&key, 48) || contains_credential(&key) {
                return true;
            }
            let name = key.to_ascii_lowercase().replace('-', "_");
            if matches!(
                name.as_str(),
                "code"
                    | "code_verifier"
                    | "access_token"
                    | "refresh_token"
                    | "id_token"
                    | "client_secret"
            ) && masked.is_some_and(|valid| valid(&value))
            {
                return false;
            }
            !scalar(&value, if masked.is_some() { 20 } else { 48 })
                || contains_credential(&value)
                || secret_name(&name)
                || matches!(
                    name.as_str(),
                    "key"
                        | "sig"
                        | "auth"
                        | "code"
                        | "code_verifier"
                        | "session"
                        | "jwt"
                        | "pwd"
                        | "pass"
                        | "sas"
                        | "sid"
                        | "session_id"
                        | "auth_code"
                        | "oauth_code"
                        | "hmac"
                )
        })
}

pub(super) fn contains_credential(text: &str) -> bool {
    super::worker_redaction::contains_hf_token(text)
        || (0..text.len()).any(|i| credential_at(text.as_bytes(), i, true))
}

/// 不把自然词的 token 词尾（如 notoken）当成赋值键；保留分隔符和常见驼峰形式。
fn assignment_key(key: &str) -> bool {
    let last = key.rsplit(['-', '_', '.']).next().unwrap_or_default();
    let last = last.to_ascii_lowercase();
    if last.ends_with("token") {
        return matches!(
            last.as_str(),
            "token"
                | "accesstoken"
                | "refreshtoken"
                | "idtoken"
                | "authtoken"
                | "sessiontoken"
                | "apitoken"
                | "csrftoken"
                | "bearertoken"
                | "oauthtoken"
                | "clienttoken"
        );
    }
    secret_name(key) || matches!(last.as_str(), "key" | "auth" | "sig")
}

/// 自由文本保留链接、邮箱和普通术语，只检查凭据格式、赋值和链接中的敏感部分。
pub(super) fn sensitive(text: &str) -> bool {
    sensitive_inner(text, false)
}

/// 仅用于公开展示文字。对象键、预览、外部诊断仍使用严格判定。
pub(super) fn public_text(text: &str) -> bool {
    sensitive_inner(text, true)
}

// 仅允许独立的文档引用句跟在术语说明之后。完整链接仍由下方 URL 检查处理。
fn description(text: &str) -> &str {
    if let Some((sentence, link)) = text.split_once(". See https://")
        && link.contains('#')
        && link
            .bytes()
            .all(|b| b.is_ascii_lowercase() || matches!(b, b'.' | b'/' | b'-' | b'#'))
    {
        return sentence;
    }
    text
}

fn bearer_term(text: &str) -> bool {
    // 只识别明确的术语搭配，不按长度豁免任意短令牌。
    let Some(rest) = text
        .get(6..)
        .filter(|_| text.as_bytes()[..6].eq_ignore_ascii_case(b"bearer"))
    else {
        return false;
    };
    let mut words = description(rest).split_ascii_whitespace();
    match (words.next(), words.next(), words.next()) {
        (Some("Search" | "authentication" | "authentication." | "authentication,"), None, None) => {
            true
        }
        (Some("auth" | "token"), Some(noun), None) => matches!(
            noun.trim_end_matches(['.', ',', ';', ')']),
            "header"
                | "headers"
                | "forwarding"
                | "flow"
                | "refresh"
                | "handling"
                | "support"
                | "guide"
                | "setup"
                | "scheme"
                | "mode"
                | "format"
                | "policy"
                | "rotation"
                | "exchange"
                | "validation"
                | "error"
                | "failure"
        ),
        _ => false,
    }
}

fn prose_label(key: &str, suffix: &str) -> bool {
    if !(key.eq_ignore_ascii_case("key") || key.eq_ignore_ascii_case("auth"))
        || !suffix.starts_with(": ")
    {
        return false;
    }
    let mut words = description(&suffix[2..]).split_ascii_whitespace();
    words.clone().nth(1).is_some()
        && words.all(|word| {
            (2..=14).contains(&word.len()) && word.bytes().all(|b| b.is_ascii_lowercase())
        })
}

fn sensitive_inner(text: &str, public: bool) -> bool {
    if super::worker_redaction::contains_hf_token(text)
        || text.char_indices().any(|(i, _)| {
            credential_at(text.as_bytes(), i, true) && !(public && bearer_term(&text[i..]))
        })
    {
        return true;
    }
    for (i, _) in text.match_indices([':', '=']) {
        let prefix = text[..i]
            .trim_end_matches(|c: char| c.is_whitespace() || matches!(c, '\'' | '"' | '\\'));
        let key = prefix
            .rsplit(|c: char| !c.is_ascii_alphanumeric() && !matches!(c, '_' | '-' | '.'))
            .next()
            .unwrap_or_default();
        if assignment_key(key)
            && !(public
                && text[..i].ends_with(key)
                && prefix.len() == key.len()
                && prose_label(key, &text[i..]))
        {
            return true;
        }
    }
    text.split_whitespace().any(|part| {
        // 兼容协议相对地址、浏览器接受的单斜杠与反斜杠，以及无协议的 user:pass@host。
        if let Some((prefix, _)) = part.rsplit_once('@')
            && (prefix.contains("//") || prefix.contains('\\') || prefix.contains(':'))
        {
            return true;
        }
        if let Some((path, query)) = part.split_once('?')
            && (path.contains(['/', '\\']) || query.contains('='))
            && sensitive_query(query, None)
        {
            return true;
        }
        part.split_once('#').is_some_and(|(path, fragment)| {
            if public
                && let Some((before, rest)) = path.split_once("://")
                && !before.contains(['/', '\\', ':'])
                && matches!(
                    before.trim_start_matches(['(', '[', '<', '"', '\'']),
                    "http" | "https"
                )
            {
                // 公共文档短锚点；不豁免赋值、协议相对链接或不透明长片段。
                let anchor = fragment.trim_end_matches([')', ']', '.']);
                return relative_url(rest)
                    || anchor.is_empty()
                    || anchor.len() > 20
                    || !anchor.bytes().all(|b| b.is_ascii_lowercase() || b == b'-');
            }
            path.contains(":/")
                || path.contains(":\\")
                || relative_url(part)
                || fragment.contains('=')
        })
    })
}

pub(super) fn credential_at(bytes: &[u8], i: usize, check_assignment: bool) -> bool {
    let b = bytes[i];
    let rest = &bytes[i..];
    if b == b'g' && github_token(rest) {
        return true;
    }
    if i == 0 || !bytes[i - 1].is_ascii_alphanumeric() {
        if (b == b's' && sk_api_key(rest))
            || (b == b'A' && (google_api_key(rest) || aws_access_key_id(rest)))
            || (b == b'x' && slack_token(rest))
            || (b == b'e' && (i == 0 || !is_secret_body_byte(bytes[i - 1])) && jwt_token(rest))
        {
            return true;
        }
        if check_assignment
            && [
                "password=",
                "token=",
                "access_token=",
                "api_key=",
                "refresh_token=",
            ]
            .iter()
            .any(|key| {
                rest.get(..key.len())
                    .is_some_and(|head| head.eq_ignore_ascii_case(key.as_bytes()))
            })
        {
            return true;
        }
        if rest
            .get(..6)
            .is_some_and(|prefix| prefix.eq_ignore_ascii_case(b"bearer"))
            && rest.get(6).is_some_and(u8::is_ascii_whitespace)
        {
            return true;
        }
        if rest
            .get(..5)
            .is_some_and(|prefix| prefix.eq_ignore_ascii_case(b"basic"))
            && rest.get(5).is_some_and(u8::is_ascii_whitespace)
            && basic_credentials(&rest[6..])
        {
            return true;
        }
    }
    false
}
