//! 三层平台标识契约：
//! 1. 平台内部实体 ID：时间有序 TypeID（`{prefix}_{26-char Crockford Base32 UUIDv7}`）；
//! 2. 面向 LLM 的紧凑词表对齐 ID（7 词 `CamelCase` 或空格分隔小写，77-bit 熵）；
//! 3. 短期双读兼容（legacy 28 位随机 `[a-z]` 与 55 位 SHA-256 base26 摘要）。
//!
//! 标识本身不授予资源访问权限。

pub mod typeid;
pub mod vocab;
mod vocab_v1;

use rand::distr::{Distribution, Uniform};

pub use typeid::{
    AdminSessionId, ApiKeyId, BackgroundTaskId, CompactionId, CrashId, CustomRuleId, EntityPrefix,
    GenerationChainId, InferenceRunId, InteractionId, ModelTurnId, OAuthSessionId, OperationId,
    OutboundProxyId, PlatformRequestId, PluginRecordId, ProviderId, RouteRecordId,
    TYPEID_SUFFIX_LEN, TargetAttemptId, TargetRecordId, TraceId, TypeId, TypeIdError, TypeIdPrefix,
    UploadId, WebProviderId, WorkerJobId, WorkerRecordId, decode_uuid_base32, encode_type_id,
    encode_uuid_base32, is_valid_prefix, is_valid_type_id, is_valid_type_id_with_prefix,
    new_type_id, new_uuid_v7, parse_type_id, parse_type_id_or_uuid, prefix,
};
pub use vocab::{
    COMPACT_ID_BITS, COMPACT_ID_MAX_CAMEL_LEN, COMPACT_ID_MAX_SPACED_LEN, COMPACT_ID_MAX_WORD_LEN,
    COMPACT_ID_MIN_CAMEL_LEN, COMPACT_ID_MIN_SPACED_LEN, COMPACT_ID_MIN_WORD_LEN, COMPACT_ID_WORDS,
    VOCAB_BITS_PER_WORD, VOCAB_SIZE, VOCAB_V1, VOCAB_VERSION, decode_compact_camel,
    decode_compact_spaced, derive_artifact_id, encode_compact_camel, encode_compact_spaced,
    is_valid_compact_id, is_valid_compact_spaced_id, new_compact_id, new_compact_spaced_id,
    vocab_index,
};

pub const LEGACY_ID_LEN: usize = 28;
pub const LEGACY_DIGEST_ID_LEN: usize = 55;
pub const ID_LEN: usize = LEGACY_ID_LEN;
pub const DIGEST_ID_LEN: usize = 52;

/// 生成新的 LLM 可见紧凑标识（7 词 `CamelCase`，77-bit 熵）。
#[inline]
pub fn new_llm_id() -> String {
    vocab::new_compact_id()
}

/// 生成新的 LLM 可见空格分隔小写标识（7 词，77-bit 熵），用于 Redaction Marker。
#[inline]
pub fn new_llm_spaced_id() -> String {
    vocab::new_compact_spaced_id()
}

/// 仅接受新格式 7 词 `CamelCase` 标识。
#[inline]
pub fn is_valid_llm_id(id: &str) -> bool {
    vocab::is_valid_compact_id(id)
}

/// 仅接受新格式 7 词空格分隔小写标识。
#[inline]
pub fn is_valid_llm_spaced_id(id: &str) -> bool {
    vocab::is_valid_compact_spaced_id(id)
}

/// 短期双读：仅识别旧 28 位 `[a-z]` 标识。
#[inline]
pub fn is_valid_legacy_id(id: &str) -> bool {
    id.len() == LEGACY_ID_LEN && id.bytes().all(|byte| byte.is_ascii_lowercase())
}

/// 短期双读：仅识别旧 55 位 `[a-z]` 摘要标识。
#[inline]
pub fn is_valid_legacy_digest_id(id: &str) -> bool {
    id.len() == LEGACY_DIGEST_ID_LEN && id.bytes().all(|byte| byte.is_ascii_lowercase())
}

/// 短期双读：Turn / Tool Execution / History Marker 等 LLM 可见引用（新 7 词 `CamelCase` 或旧 28 位）。
#[inline]
pub fn is_accepted_llm_id(id: &str) -> bool {
    is_valid_llm_id(id) || is_valid_legacy_id(id)
}

/// 短期双读：Artifact 外显引用（新 7 词 `CamelCase` 或旧 55 位摘要）。
#[inline]
pub fn is_accepted_artifact_id(id: &str) -> bool {
    is_valid_llm_id(id) || is_valid_legacy_digest_id(id)
}

/// 短期双读：Artifact Upload 会话 ID（新 `upl_` TypeID 或旧 28 位）。
#[inline]
pub fn is_accepted_upload_id(id: &str) -> bool {
    UploadId::is_valid(id) || is_valid_legacy_id(id)
}

/// 短期双读：平台内部实体 ID（新 TypeID 或旧 28 位）。
#[inline]
pub fn is_accepted_internal_id(id: &str) -> bool {
    is_valid_type_id(id) || is_valid_legacy_id(id)
}

/// 文件系统路径段 / 锁文件名安全校验（仅允许已定义合法格式，无路径穿越字符）。
#[inline]
pub fn is_safe_storage_id(id: &str) -> bool {
    is_valid_llm_id(id)
        || is_valid_type_id(id)
        || is_valid_legacy_id(id)
        || is_valid_legacy_digest_id(id)
}

/// 旧随机 28 位 `[a-z]` 标识生成器（过渡期保留，供遗留测试与未迁移边界使用）。
pub fn new_id() -> String {
    let mut rng = rand::rng();
    let letters = Uniform::new_inclusive(b'a', b'z').expect("nonempty ASCII alphabet");
    let mut id = String::with_capacity(ID_LEN);
    for _ in 0..ID_LEN {
        id.push(char::from(letters.sample(&mut rng)));
    }
    id
}

/// 校验旧 28 位全小写 `[a-z]` 标识。新代码应按分层语义调用 [`is_accepted_llm_id`] 或 [`is_accepted_internal_id`]。
pub fn valid_id(id: &str) -> bool {
    is_valid_legacy_id(id)
}

/// 按大端整数编码完整 256 位摘要；最高位左补 4 个零，与 TypeID 共用小写 Crockford 字母表。
pub fn encode_digest(digest: &[u8; 32]) -> String {
    let mut encoded = String::with_capacity(DIGEST_ID_LEN);
    let mut bits = 4;
    let mut buffer = 0u16;
    for byte in digest {
        buffer = (buffer << 8) | u16::from(*byte);
        bits += 8;
        while bits >= 5 {
            bits -= 5;
            encoded.push(char::from(
                typeid::BASE32_ALPHABET[((buffer >> bits) & 31) as usize],
            ));
        }
    }
    encoded
}

pub fn valid_digest_id(id: &str) -> bool {
    id.len() == DIGEST_ID_LEN
        && matches!(id.as_bytes()[0], b'0' | b'1')
        && id
            .bytes()
            .all(|byte| typeid::decode_base32_char(byte).is_some())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn digest_encoding_preserves_leading_zeroes_and_full_width() {
        assert_eq!(encode_digest(&[0; 32]), "0".repeat(DIGEST_ID_LEN));
        assert_eq!(
            encode_digest(&[u8::MAX; 32]),
            format!("1{}", "z".repeat(51))
        );
        assert_eq!(
            encode_digest(&std::array::from_fn(|index| index as u8)),
            "0001081g81860w40j2gb1g6gw3rg2491650n2rbhg68t3ce1t7gz"
        );
    }

    #[test]
    fn id_formats_are_mutually_disjoint_and_dual_read_accepts_expected_sets() {
        let llm = new_llm_id();
        let spaced = new_llm_spaced_id();
        let tid = new_type_id(prefix::KEY);
        let upl = new_type_id(prefix::UPL);
        let legacy28 = new_id();
        let legacy55 = "a".repeat(LEGACY_DIGEST_ID_LEN);
        let digest = encode_digest(&[7; 32]);
        assert!(valid_digest_id(&digest));
        assert!(!valid_digest_id(&legacy55));
        assert!(!valid_digest_id(&"2".repeat(52)));
        for invalid in ['i', 'l', 'o', 'u', 'A', '/'] {
            assert!(!valid_digest_id(&format!("{}{invalid}", &digest[..51])));
        }
        assert!(!is_accepted_artifact_id(&digest));

        assert!(is_valid_llm_id(&llm));
        assert!(!is_valid_legacy_id(&llm));
        assert!(!is_valid_legacy_digest_id(&llm));
        assert!(!is_valid_type_id(&llm));

        assert!(is_valid_llm_spaced_id(&spaced));
        assert!(!is_valid_llm_id(&spaced));
        assert!(!is_valid_type_id(&spaced));

        assert!(is_valid_type_id(&tid));
        assert!(!is_valid_llm_id(&tid));
        assert!(!is_valid_legacy_id(&tid));

        assert!(is_accepted_llm_id(&llm));
        assert!(is_accepted_llm_id(&legacy28));
        assert!(!is_accepted_llm_id(&legacy55));
        assert!(!is_accepted_llm_id(&tid));

        assert!(is_accepted_artifact_id(&llm));
        assert!(is_accepted_artifact_id(&legacy55));
        assert!(!is_accepted_artifact_id(&legacy28));
        assert!(!is_accepted_artifact_id(&tid));

        assert!(is_accepted_upload_id(&upl));
        assert!(is_accepted_upload_id(&legacy28));
        assert!(!is_accepted_upload_id(&tid));

        assert!(is_accepted_internal_id(&tid));
        assert!(is_accepted_internal_id(&legacy28));
        assert!(!is_accepted_internal_id(&llm));
        assert!(!is_accepted_internal_id(&legacy55));

        assert!(is_safe_storage_id(&llm));
        assert!(is_safe_storage_id(&tid));
        assert!(is_safe_storage_id(&legacy28));
        assert!(is_safe_storage_id(&legacy55));
        assert!(!is_safe_storage_id("../etc/passwd"));
        assert!(!is_safe_storage_id(&spaced));
    }
}
