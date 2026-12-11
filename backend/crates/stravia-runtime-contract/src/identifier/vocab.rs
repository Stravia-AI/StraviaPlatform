//! 面向 LLM 的紧凑词表对齐标识编码（`v1`，2048 词 × 7 词 = 77 bit 熵）。
//!
//! 共享同一 77-bit 底层值与冻结词表，提供两种无损可逆形态：
//! - `CamelCase`（无分隔 7 词）：用于 `stravia://...` URI、History Marker 与签名载体；
//! - 空格分隔小写（7 词）：用于可逆脱敏 Redaction Marker 内部。

use rand::RngExt;
use sha2::{Digest, Sha256};

use super::vocab_v1;

pub const VOCAB_VERSION: &str = "v1";
pub const VOCAB_SIZE: usize = 2048;
pub const VOCAB_BITS_PER_WORD: usize = 11;
pub const COMPACT_ID_WORDS: usize = 7;
pub const COMPACT_ID_BITS: usize = COMPACT_ID_WORDS * VOCAB_BITS_PER_WORD; // 77
pub const COMPACT_ID_MIN_WORD_LEN: usize = 3;
pub const COMPACT_ID_MAX_WORD_LEN: usize = 7;
pub const COMPACT_ID_MIN_CAMEL_LEN: usize = COMPACT_ID_WORDS * COMPACT_ID_MIN_WORD_LEN; // 21
pub const COMPACT_ID_MAX_CAMEL_LEN: usize = COMPACT_ID_WORDS * COMPACT_ID_MAX_WORD_LEN; // 49
pub const COMPACT_ID_MIN_SPACED_LEN: usize =
    COMPACT_ID_WORDS * COMPACT_ID_MIN_WORD_LEN + (COMPACT_ID_WORDS - 1); // 27
pub const COMPACT_ID_MAX_SPACED_LEN: usize =
    COMPACT_ID_WORDS * COMPACT_ID_MAX_WORD_LEN + (COMPACT_ID_WORDS - 1); // 55

pub static VOCAB_V1: &[&str; VOCAB_SIZE] = &vocab_v1::VOCAB_V1;

/// 二分查找冻结 `v1` 词表中的词条索引（`0..2048`）。
#[inline]
pub fn vocab_index(word: &str) -> Option<u16> {
    VOCAB_V1.binary_search(&word).ok().map(|idx| idx as u16)
}

/// 将 7 个 11-bit 词表索引编码为无分隔 `CamelCase` 标识。
pub fn encode_compact_camel(indices: [u16; COMPACT_ID_WORDS]) -> String {
    let mut out = String::with_capacity(COMPACT_ID_MAX_CAMEL_LEN);
    for idx in indices {
        let word = VOCAB_V1[usize::from(idx) & (VOCAB_SIZE - 1)];
        let bytes = word.as_bytes();
        out.push(char::from(bytes[0].to_ascii_uppercase()));
        out.push_str(&word[1..]);
    }
    out
}

/// 将 7 个 11-bit 词表索引编码为空格分隔小写词串。
pub fn encode_compact_spaced(indices: [u16; COMPACT_ID_WORDS]) -> String {
    let mut out = String::with_capacity(COMPACT_ID_MAX_SPACED_LEN);
    for (pos, idx) in indices.into_iter().enumerate() {
        if pos > 0 {
            out.push(' ');
        }
        out.push_str(VOCAB_V1[usize::from(idx) & (VOCAB_SIZE - 1)]);
    }
    out
}

/// 零堆分配解码与校验 `CamelCase` 7 词紧凑标识。
pub fn decode_compact_camel(id: &str) -> Option<[u16; COMPACT_ID_WORDS]> {
    let bytes = id.as_bytes();
    if !(COMPACT_ID_MIN_CAMEL_LEN..=COMPACT_ID_MAX_CAMEL_LEN).contains(&bytes.len()) {
        return None;
    }
    if !bytes[0].is_ascii_uppercase() {
        return None;
    }

    let mut indices = [0u16; COMPACT_ID_WORDS];
    let mut word_count = 0usize;
    let mut pos = 0usize;

    while pos < bytes.len() {
        if word_count >= COMPACT_ID_WORDS || !bytes[pos].is_ascii_uppercase() {
            return None;
        }
        let start = pos;
        pos += 1;
        while pos < bytes.len() && bytes[pos].is_ascii_lowercase() {
            pos += 1;
        }
        if pos < bytes.len() && !bytes[pos].is_ascii_uppercase() {
            return None;
        }
        let word_len = pos - start;
        if !(COMPACT_ID_MIN_WORD_LEN..=COMPACT_ID_MAX_WORD_LEN).contains(&word_len) {
            return None;
        }
        let mut lower = [0u8; COMPACT_ID_MAX_WORD_LEN];
        lower[0] = bytes[start].to_ascii_lowercase();
        lower[1..word_len].copy_from_slice(&bytes[start + 1..pos]);
        let word = std::str::from_utf8(&lower[..word_len]).ok()?;
        indices[word_count] = vocab_index(word)?;
        word_count += 1;
    }

    (word_count == COMPACT_ID_WORDS).then_some(indices)
}

/// 零堆分配解码与校验空格分隔小写 7 词紧凑标识。
pub fn decode_compact_spaced(id: &str) -> Option<[u16; COMPACT_ID_WORDS]> {
    let bytes = id.as_bytes();
    if !(COMPACT_ID_MIN_SPACED_LEN..=COMPACT_ID_MAX_SPACED_LEN).contains(&bytes.len()) {
        return None;
    }
    let mut indices = [0u16; COMPACT_ID_WORDS];
    let mut word_count = 0usize;
    for part in id.split(' ') {
        if word_count >= COMPACT_ID_WORDS {
            return None;
        }
        let len = part.len();
        if !(COMPACT_ID_MIN_WORD_LEN..=COMPACT_ID_MAX_WORD_LEN).contains(&len)
            || !part.bytes().all(|b| b.is_ascii_lowercase())
        {
            return None;
        }
        indices[word_count] = vocab_index(part)?;
        word_count += 1;
    }
    (word_count == COMPACT_ID_WORDS).then_some(indices)
}

pub fn random_compact_indices() -> [u16; COMPACT_ID_WORDS] {
    let mut rng = rand::rng();
    // 2048 是 2 的幂，11-bit 掩码零偏差且无需拒绝采样。
    let mut indices = [0u16; COMPACT_ID_WORDS];
    for slot in &mut indices {
        *slot = rng.random::<u16>() & ((VOCAB_SIZE - 1) as u16);
    }
    indices
}

/// 生成 77-bit 随机熵的 7 词 `CamelCase` 标识。
pub fn new_compact_id() -> String {
    encode_compact_camel(random_compact_indices())
}

/// 生成 77-bit 随机熵的 7 词空格分隔小写标识。
pub fn new_compact_spaced_id() -> String {
    encode_compact_spaced(random_compact_indices())
}

#[inline]
pub fn is_valid_compact_id(id: &str) -> bool {
    decode_compact_camel(id).is_some()
}

#[inline]
pub fn is_valid_compact_spaced_id(id: &str) -> bool {
    decode_compact_spaced(id).is_some()
}

/// 将前 10 字节（高 77 bit 大端）无损解包为 7 个 11-bit 词表索引。
pub fn indices_from_digest_prefix(digest: &[u8; 32]) -> [u16; COMPACT_ID_WORDS] {
    let mut raw = [0u8; 16];
    raw[6..16].copy_from_slice(&digest[..10]);
    // 10 字节 = 80 bit，右移 3 位取高 77 bit。
    let value = u128::from_be_bytes(raw) >> 3;
    let mut indices = [0u16; COMPACT_ID_WORDS];
    for (idx, slot) in indices.iter_mut().enumerate() {
        let shift = (COMPACT_ID_WORDS - 1 - idx) * VOCAB_BITS_PER_WORD;
        *slot = ((value >> shift) & ((VOCAB_SIZE - 1) as u128)) as u16;
    }
    indices
}

/// 从完整 256-bit Artifact `content_digest` 与域计数器确定性派生 7 词 `CamelCase` 外显 ID。
/// 正常使用 `attempt = 0`；若极低概率发生 77-bit 碰撞且 `content_digest` 不同，递增 `attempt` 重试。
pub fn derive_artifact_id(content_digest: &[u8; 32], attempt: u32) -> String {
    let mut hasher = Sha256::new();
    hasher.update(b"stravia-artifact-id-v1\0");
    hasher.update(content_digest);
    hasher.update(attempt.to_be_bytes());
    let derived: [u8; 32] = hasher.finalize().into();
    encode_compact_camel(indices_from_digest_prefix(&derived))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn vocab_v1_invariants_hold() {
        assert_eq!(VOCAB_V1.len(), VOCAB_SIZE);
        for (idx, &word) in VOCAB_V1.iter().enumerate() {
            assert!(
                (COMPACT_ID_MIN_WORD_LEN..=COMPACT_ID_MAX_WORD_LEN).contains(&word.len()),
                "word length out of bounds: {word:?}"
            );
            assert!(
                word.bytes().all(|b| b.is_ascii_lowercase()),
                "non-lowercase word: {word:?}"
            );
            if idx > 0 {
                assert!(
                    VOCAB_V1[idx - 1] < word,
                    "vocab must be strictly sorted and unique at {idx}: {} vs {}",
                    VOCAB_V1[idx - 1],
                    word
                );
            }
            assert_eq!(vocab_index(word), Some(idx as u16));
        }

        for forbidden in [
            "system", "ignore", "admin", "secret", "token", "delete", "exec", "script", "eval",
            "prompt", "stravia",
        ] {
            assert!(
                vocab_index(forbidden).is_none(),
                "forbidden control word leaked into vocab: {forbidden}"
            );
        }
    }

    #[test]
    fn camel_and_spaced_roundtrip_extremes_and_samples() {
        let cases = [
            [0u16; 7],
            [2047u16; 7],
            [0, 1, 2, 1023, 1024, 2046, 2047],
            [17, 512, 999, 1234, 1500, 1888, 42],
        ];
        for indices in cases {
            let camel = encode_compact_camel(indices);
            let spaced = encode_compact_spaced(indices);
            assert_eq!(decode_compact_camel(&camel), Some(indices));
            assert_eq!(decode_compact_spaced(&spaced), Some(indices));
            assert!(is_valid_compact_id(&camel));
            assert!(is_valid_compact_spaced_id(&spaced));
            // Disjoint syntax between forms
            assert!(!is_valid_compact_id(&spaced));
            assert!(!is_valid_compact_spaced_id(&camel));
        }

        // Reject wrong word count, non-vocab words, extra spaces, non-alpha
        let valid = encode_compact_camel([0, 1, 2, 3, 4, 5, 6]);
        assert!(!is_valid_compact_id(&format!("{valid}Extra")));
        assert!(!is_valid_compact_id("AbcDefGhiJklMnoPqr")); // 6 words
        assert!(!is_valid_compact_id("ZzzZzzZzzZzzZzzZzzZzz"));
        assert!(!is_valid_compact_id(&valid.to_ascii_lowercase()));

        let valid_sp = encode_compact_spaced([0, 1, 2, 3, 4, 5, 6]);
        assert!(!is_valid_compact_spaced_id(&format!(" {valid_sp}")));
        assert!(!is_valid_compact_spaced_id(&format!("{valid_sp} ")));
        assert!(!is_valid_compact_spaced_id(&valid_sp.replace(' ', "  ")));
        assert!(!is_valid_compact_spaced_id(&valid_sp.to_ascii_uppercase()));
    }

    #[test]
    fn derive_artifact_id_is_deterministic_and_varies_with_attempt() {
        let digest = [0x42u8; 32];
        let a0 = derive_artifact_id(&digest, 0);
        let a0_again = derive_artifact_id(&digest, 0);
        let a1 = derive_artifact_id(&digest, 1);
        assert_eq!(a0, a0_again);
        assert_ne!(a0, a1);
        assert!(is_valid_compact_id(&a0));
        assert!(is_valid_compact_id(&a1));
    }
}
