//! 可逆引用的保留语法。完整标记是协议原子，不代表持有者获得了还原权限。
//!
//! 新写入统一使用语义自描述的词表对齐标记 `<!-- Stravia Secret · <7 lowercase words> -->`；
//! 短期兼容窗口内双读旧 28 位标记 `<!--sr:<28 lowercase>-->`。

use stravia_runtime_contract::identifier::{
    COMPACT_ID_MAX_SPACED_LEN, COMPACT_ID_MAX_WORD_LEN, COMPACT_ID_MIN_SPACED_LEN,
    COMPACT_ID_WORDS, LEGACY_ID_LEN, is_valid_compact_spaced_id, is_valid_legacy_id,
    new_llm_spaced_id, vocab_index,
};

pub const PREFIX: &str = "<!-- Stravia Secret · ";
pub const SUFFIX: &str = " -->";

pub const LEGACY_PREFIX: &str = "<!--sr:";
pub const LEGACY_SUFFIX: &str = "-->";
pub const LEGACY_IDENTIFIER_LEN: usize = LEGACY_ID_LEN;
pub const LEGACY_REFERENCE_LEN: usize =
    LEGACY_PREFIX.len() + LEGACY_IDENTIFIER_LEN + LEGACY_SUFFIX.len();

pub const MIN_NEW_REFERENCE_LEN: usize = PREFIX.len() + COMPACT_ID_MIN_SPACED_LEN + SUFFIX.len();
pub const MAX_NEW_REFERENCE_LEN: usize = PREFIX.len() + COMPACT_ID_MAX_SPACED_LEN + SUFFIX.len();

/// 任意合法标记（新或旧）的最大字节长度，流式扫描缓冲区严格受此上界约束。
pub const MAX_REFERENCE_LEN: usize = MAX_NEW_REFERENCE_LEN;

/// 流式逐字符前缀匹配状态。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PrefixState {
    /// 仍是合法新/旧标记的真前缀，继续缓冲。
    Continue,
    /// 已形成完整合法的新或旧标记。
    Complete,
    /// 不可能成为任何合法标记，立即冲洗。
    Invalid,
}

/// 判断流式累计候选串的状态（接受完整 UTF-8 字符串，包括多字节 `·` 与 JSON 解码字符）。
pub fn check_prefix(candidate: &str) -> PrefixState {
    if candidate.is_empty() {
        return PrefixState::Continue;
    }
    if candidate.len() > MAX_REFERENCE_LEN {
        return PrefixState::Invalid;
    }
    // 新格式：`<!-- Stravia Secret · <7 lowercase words> -->`
    if PREFIX.starts_with(candidate) {
        return PrefixState::Continue;
    }
    if let Some(rest) = candidate.strip_prefix(PREFIX) {
        if let Some(body) = rest.strip_suffix(SUFFIX) {
            return if is_valid_compact_spaced_id(body) {
                PrefixState::Complete
            } else {
                PrefixState::Invalid
            };
        }
        return check_new_body_prefix(rest);
    }
    // 旧格式：`<!--sr:<28 lowercase>-->`
    if LEGACY_PREFIX.starts_with(candidate) {
        return PrefixState::Continue;
    }
    if let Some(rest) = candidate.strip_prefix(LEGACY_PREFIX) {
        if rest.len() <= LEGACY_IDENTIFIER_LEN {
            return if rest.bytes().all(|b| b.is_ascii_lowercase()) {
                PrefixState::Continue
            } else {
                PrefixState::Invalid
            };
        }
        if rest.len() <= LEGACY_IDENTIFIER_LEN + LEGACY_SUFFIX.len() {
            let (id_part, suffix_part) = rest.split_at(LEGACY_IDENTIFIER_LEN);
            if !id_part.bytes().all(|b| b.is_ascii_lowercase()) {
                return PrefixState::Invalid;
            }
            if suffix_part == LEGACY_SUFFIX {
                return PrefixState::Complete;
            }
            if LEGACY_SUFFIX.starts_with(suffix_part) {
                return PrefixState::Continue;
            }
        }
        return PrefixState::Invalid;
    }
    PrefixState::Invalid
}

fn check_new_body_prefix(rest: &str) -> PrefixState {
    if rest.is_empty() {
        return PrefixState::Continue;
    }
    if let Some(dash_pos) = rest.find('-') {
        // 一旦进入后缀 `-`，前面必须是 `<7 valid words> `，后面必须是 `" -->"` 的前缀。
        if dash_pos == 0 || rest.as_bytes()[dash_pos - 1] != b' ' {
            return PrefixState::Invalid;
        }
        let body = &rest[..dash_pos - 1];
        let tail = &rest[dash_pos - 1..];
        if !is_valid_compact_spaced_id(body) {
            return PrefixState::Invalid;
        }
        return if SUFFIX.starts_with(tail) {
            PrefixState::Continue
        } else {
            PrefixState::Invalid
        };
    }
    // 尚在 7 词体内：只允许 ASCII 小写字母与单个空格。
    if !rest.bytes().all(|b| b.is_ascii_lowercase() || b == b' ')
        || rest.starts_with(' ')
        || rest.contains("  ")
    {
        return PrefixState::Invalid;
    }
    let trailing_space = rest.ends_with(' ');
    let trimmed = if trailing_space {
        &rest[..rest.len() - 1]
    } else {
        rest
    };
    let mut words = trimmed.split(' ').peekable();
    let mut count = 0usize;
    while let Some(word) = words.next() {
        count += 1;
        if count > COMPACT_ID_WORDS {
            return PrefixState::Invalid;
        }
        let is_complete_word = trailing_space || words.peek().is_some();
        if is_complete_word {
            if vocab_index(word).is_none() {
                return PrefixState::Invalid;
            }
        } else if word.len() > COMPACT_ID_MAX_WORD_LEN {
            return PrefixState::Invalid;
        }
    }
    PrefixState::Continue
}

/// 校验完整新格式或旧格式凭据标记，不接受周围空白。
pub fn valid_reference(value: &str) -> bool {
    if let Some(body) = value
        .strip_prefix(PREFIX)
        .and_then(|rest| rest.strip_suffix(SUFFIX))
    {
        return is_valid_compact_spaced_id(body);
    }
    if value.len() == LEGACY_REFERENCE_LEN
        && let Some(body) = value
            .strip_prefix(LEGACY_PREFIX)
            .and_then(|rest| rest.strip_suffix(LEGACY_SUFFIX))
    {
        return is_valid_legacy_id(body);
    }
    false
}

/// 借用输入开头的完整标记（新格式或旧格式）；后续路径、文本和空白均不属于引用。
pub fn reference_prefix(value: &str) -> Option<&str> {
    if let Some(rest) = value.strip_prefix(PREFIX) {
        let search_cap =
            rest.floor_char_boundary(rest.len().min(COMPACT_ID_MAX_SPACED_LEN + SUFFIX.len()));
        let end_rel = rest[..search_cap].find(SUFFIX)?;
        let candidate = &value[..PREFIX.len() + end_rel + SUFFIX.len()];
        return valid_reference(candidate).then_some(candidate);
    }
    if value.starts_with(LEGACY_PREFIX) {
        let candidate = value.get(..LEGACY_REFERENCE_LEN)?;
        return valid_reference(candidate).then_some(candidate);
    }
    None
}

/// 返回下一完整标记（新或旧）的字节偏移和原文，跳过不合法的同名前缀。
pub fn find_reference(value: &str) -> Option<(usize, &str)> {
    let mut cursor = 0;
    while cursor < value.len() {
        let rest = &value[cursor..];
        let next_new = rest.find(PREFIX);
        let next_legacy = rest.find(LEGACY_PREFIX);
        let offset = match (next_new, next_legacy) {
            (Some(a), Some(b)) => a.min(b),
            (Some(a), None) => a,
            (None, Some(b)) => b,
            (None, None) => return None,
        };
        let pos = cursor + offset;
        if let Some(reference) = reference_prefix(&value[pos..]) {
            return Some((pos, reference));
        }
        cursor = pos + 1;
    }
    None
}

/// 新写入只生成词表对齐的新格式标记。
pub fn new_reference() -> String {
    format!("{PREFIX}{}{SUFFIX}", new_llm_spaced_id())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn new_and_legacy_references_validate_and_scan() {
        let fresh = new_reference();
        assert!(fresh.starts_with(PREFIX));
        assert!(fresh.ends_with(SUFFIX));
        assert!(valid_reference(&fresh));
        assert_eq!(
            reference_prefix(&format!("{fresh}/tail")),
            Some(fresh.as_str())
        );
        assert_eq!(
            find_reference(&format!("prefix {fresh} suffix")),
            Some((7, fresh.as_str()))
        );

        let legacy = format!("{LEGACY_PREFIX}{}{LEGACY_SUFFIX}", "a".repeat(28));
        assert!(valid_reference(&legacy));
        assert_eq!(
            reference_prefix(&format!("{legacy}-x")),
            Some(legacy.as_str())
        );
        assert_eq!(
            find_reference(&format!("before {legacy} after")),
            Some((7, legacy.as_str()))
        );

        // Incremental prefix check for both formats
        for reference in [&fresh, &legacy] {
            let mut acc = String::new();
            let chars: Vec<char> = reference.chars().collect();
            for (idx, ch) in chars.iter().enumerate() {
                acc.push(*ch);
                let expected = if idx + 1 == chars.len() {
                    PrefixState::Complete
                } else {
                    PrefixState::Continue
                };
                assert_eq!(check_prefix(&acc), expected, "at prefix {acc:?}");
            }
        }
        assert_eq!(check_prefix("<!-- foo"), PrefixState::Invalid);
        assert_eq!(
            check_prefix("<!-- Stravia Secret · notawordzzzz "),
            PrefixState::Invalid
        );

        // Multi-byte UTF-8 right after PREFIX must never panic on char boundaries.
        let multibyte = format!("{PREFIX}{}", "中文测试文本".repeat(12));
        assert_eq!(reference_prefix(&multibyte), None);
        assert_eq!(find_reference(&multibyte), None);
    }
}
