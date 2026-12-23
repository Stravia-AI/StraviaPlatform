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
    if rest.starts_with(b"sk-proj-") && rest.len() >= 28 {
        return true;
    }
    if i == 0 || !bytes[i - 1].is_ascii_alphanumeric() {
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
        {
            if basic_credentials(&rest[6..]) {
                return true;
            }
        }
    }
    false
}
