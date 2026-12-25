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
