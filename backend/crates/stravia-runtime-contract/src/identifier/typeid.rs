//! 平台内部实体标识：时间有序 TypeID（`{prefix}_{26-char Crockford Base32 UUIDv7}`）。
//!
//! 遵循 TypeID 规范：
//! - 前缀由 [`TypeIdPrefix`] 枚举在编译期穷举约束（1..=8 位小写 ASCII）；
//! - 每个实体提供独立强类型包装 [`TypeId<P>`]（如 [`ApiKeyId`]、[`ProviderId`]、[`GenerationChainId`]），
//!   在编译期阻止跨实体 ID 混用，并在反序列化与解析时校验前缀与 26 位 Crockford Base32 负载；
//! - 后缀为 128-bit UUIDv7 的 26 字符 Crockford Base32 编码（首字符 0..=7，高位补 2 bit 零）；
//! - 严格字典序单调递增，B-Tree 索引局部性与创建时间排序开箱即用。

use std::fmt;
use std::hash::Hash;
use std::marker::PhantomData;
use std::ops::Deref;
use std::str::FromStr;
use std::sync::{Arc, LazyLock, Mutex};

use serde::{Deserialize, Deserializer, Serialize, Serializer, de};
use uuid::{ContextV7, Timestamp, Uuid};

pub const TYPEID_SUFFIX_LEN: usize = 26;

pub(super) const BASE32_ALPHABET: &[u8; 32] = b"0123456789abcdefghjkmnpqrstvwxyz";

/// TypeID 规范前缀表（编译期穷举，消除裸字符串前缀拼写错误）。
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum TypeIdPrefix {
    // 身份与配置
    Key,
    Provider,
    WebProvider,
    Admin,
    OAuth,
    OutboundProxy,
    Rule,
    Route,
    Target,
    // 推理与观测
    Interaction,
    Run,
    Turn,
    Attempt,
    Request,
    Compaction,
    // 诊断、后台与内部状态
    Trace,
    Crash,
    Operation,
    Job,
    Task,
    Upload,
    GenerationChain,
    Plugin,
    Worker,
}

impl TypeIdPrefix {
    /// 返回规范小写 ASCII 前缀字符串。
    #[inline]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Key => "key",
            Self::Provider => "prv",
            Self::WebProvider => "wprv",
            Self::Admin => "adm",
            Self::OAuth => "oau",
            Self::OutboundProxy => "pxy",
            Self::Rule => "rul",
            Self::Route => "rte",
            Self::Target => "tgt",
            Self::Interaction => "int",
            Self::Run => "run",
            Self::Turn => "trn",
            Self::Attempt => "att",
            Self::Request => "req",
            Self::Compaction => "cmp",
            Self::Trace => "trc",
            Self::Crash => "crsh",
            Self::Operation => "op",
            Self::Job => "job",
            Self::Task => "tsk",
            Self::Upload => "upl",
            Self::GenerationChain => "gch",
            Self::Plugin => "plg",
            Self::Worker => "wrk",
        }
    }

    /// 解析已知规范前缀字符串。
    #[inline]
    pub fn parse(raw: &str) -> Option<Self> {
        match raw {
            "key" => Some(Self::Key),
            "prv" => Some(Self::Provider),
            "wprv" => Some(Self::WebProvider),
            "adm" => Some(Self::Admin),
            "oau" => Some(Self::OAuth),
            "pxy" => Some(Self::OutboundProxy),
            "rul" => Some(Self::Rule),
            "rte" => Some(Self::Route),
            "tgt" => Some(Self::Target),
            "int" => Some(Self::Interaction),
            "run" => Some(Self::Run),
            "trn" => Some(Self::Turn),
            "att" => Some(Self::Attempt),
            "req" => Some(Self::Request),
            "cmp" => Some(Self::Compaction),
            "trc" => Some(Self::Trace),
            "crsh" => Some(Self::Crash),
            "op" => Some(Self::Operation),
            "job" => Some(Self::Job),
            "tsk" => Some(Self::Task),
            "upl" => Some(Self::Upload),
            "gch" => Some(Self::GenerationChain),
            "plg" => Some(Self::Plugin),
            "wrk" => Some(Self::Worker),
            _ => None,
        }
    }
}

impl fmt::Display for TypeIdPrefix {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

/// 平台实体前缀常量表（强类型 [`TypeIdPrefix`]）。
pub mod prefix {
    use super::TypeIdPrefix;

    // 身份与配置
    pub const KEY: TypeIdPrefix = TypeIdPrefix::Key;
    pub const PRV: TypeIdPrefix = TypeIdPrefix::Provider;
    pub const WPRV: TypeIdPrefix = TypeIdPrefix::WebProvider;
    pub const ADM: TypeIdPrefix = TypeIdPrefix::Admin;
    pub const OAU: TypeIdPrefix = TypeIdPrefix::OAuth;
    pub const PXY: TypeIdPrefix = TypeIdPrefix::OutboundProxy;
    pub const RUL: TypeIdPrefix = TypeIdPrefix::Rule;
    pub const RTE: TypeIdPrefix = TypeIdPrefix::Route;
    pub const TGT: TypeIdPrefix = TypeIdPrefix::Target;
    // 推理与观测
    pub const INT: TypeIdPrefix = TypeIdPrefix::Interaction;
    pub const RUN: TypeIdPrefix = TypeIdPrefix::Run;
    pub const TRN: TypeIdPrefix = TypeIdPrefix::Turn;
    pub const ATT: TypeIdPrefix = TypeIdPrefix::Attempt;
    pub const REQ: TypeIdPrefix = TypeIdPrefix::Request;
    pub const CMP: TypeIdPrefix = TypeIdPrefix::Compaction;
    // 诊断、后台与内部状态
    pub const TRC: TypeIdPrefix = TypeIdPrefix::Trace;
    pub const CRSH: TypeIdPrefix = TypeIdPrefix::Crash;
    pub const OP: TypeIdPrefix = TypeIdPrefix::Operation;
    pub const JOB: TypeIdPrefix = TypeIdPrefix::Job;
    pub const TSK: TypeIdPrefix = TypeIdPrefix::Task;
    pub const UPL: TypeIdPrefix = TypeIdPrefix::Upload;
    pub const GCH: TypeIdPrefix = TypeIdPrefix::GenerationChain;
    pub const PLG: TypeIdPrefix = TypeIdPrefix::Plugin;
    pub const WRK: TypeIdPrefix = TypeIdPrefix::Worker;
}

/// 零开销实体前缀标记 trait，与 [`TypeId<P>`] 搭配提供编译期强类型实体 ID。
pub trait EntityPrefix:
    Copy + Clone + Eq + PartialEq + Ord + PartialOrd + Hash + fmt::Debug + Default
{
    const PREFIX: TypeIdPrefix;
}

/// 强类型 TypeID 解析错误。
#[derive(Clone, Debug, PartialEq, Eq, thiserror::Error)]
pub enum TypeIdError {
    #[error("invalid TypeID syntax or base32 suffix")]
    InvalidFormat,
    #[error("unexpected TypeID prefix: expected `{expected}`, got `{actual}`")]
    PrefixMismatch {
        expected: TypeIdPrefix,
        actual: String,
    },
}

/// 编译期带实体前缀标记的强类型 TypeID 包装。
///
/// 内部仅持有规范 `{prefix}_{26-char base32}` 字符串，零额外运行期开销；
/// 不同 `P` 之间无法隐式互转，反序列化和解析严格校验前缀与后缀合法性。
#[derive(Clone, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct TypeId<P: EntityPrefix> {
    raw: String,
    _marker: PhantomData<P>,
}

impl<P: EntityPrefix> TypeId<P> {
    /// 生成新的单调递增 TypeID（UUIDv7）。
    #[inline]
    pub fn new() -> Self {
        Self {
            raw: new_type_id(P::PREFIX),
            _marker: PhantomData,
        }
    }

    /// 使用给定 128-bit UUID 编码为对应实体的 TypeID。
    #[inline]
    pub fn from_uuid(uuid: Uuid) -> Self {
        Self {
            raw: encode_type_id(P::PREFIX, uuid),
            _marker: PhantomData,
        }
    }

    /// 解析并严格校验给定字符串是否匹配 `P::PREFIX` 及合法 26 位 Crockford Base32 后缀。
    pub fn parse(raw: &str) -> Result<Self, TypeIdError> {
        let Some((prefix_str, suffix)) = raw.split_once('_') else {
            return Err(TypeIdError::InvalidFormat);
        };
        if decode_uuid_base32(suffix).is_none() {
            return Err(TypeIdError::InvalidFormat);
        }
        if prefix_str != P::PREFIX.as_str() {
            return Err(TypeIdError::PrefixMismatch {
                expected: P::PREFIX,
                actual: prefix_str.to_owned(),
            });
        }
        Ok(Self {
            raw: raw.to_owned(),
            _marker: PhantomData,
        })
    }

    /// 校验字符串是否为当前实体的合法 TypeID。
    #[inline]
    pub fn is_valid(raw: &str) -> bool {
        is_valid_type_id_with_prefix(raw, P::PREFIX)
    }

    /// 返回编译期实体前缀。
    #[inline]
    pub const fn prefix(&self) -> TypeIdPrefix {
        P::PREFIX
    }

    /// 提取底层 128-bit UUID。
    #[inline]
    pub fn uuid(&self) -> Uuid {
        let (_, suffix) = self.raw.split_once('_').expect("validated TypeId");
        decode_uuid_base32(suffix).expect("validated TypeId")
    }

    #[inline]
    pub fn as_str(&self) -> &str {
        &self.raw
    }

    #[inline]
    pub fn into_string(self) -> String {
        self.raw
    }
}

impl<P: EntityPrefix> Default for TypeId<P> {
    fn default() -> Self {
        Self::new()
    }
}

impl<P: EntityPrefix> Deref for TypeId<P> {
    type Target = str;

    #[inline]
    fn deref(&self) -> &Self::Target {
        &self.raw
    }
}

impl<P: EntityPrefix> AsRef<str> for TypeId<P> {
    #[inline]
    fn as_ref(&self) -> &str {
        &self.raw
    }
}

impl<P: EntityPrefix> fmt::Display for TypeId<P> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.raw)
    }
}

impl<P: EntityPrefix> fmt::Debug for TypeId<P> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "TypeId<{:?}>({:?})", P::PREFIX, self.raw)
    }
}

impl<P: EntityPrefix> From<TypeId<P>> for String {
    #[inline]
    fn from(id: TypeId<P>) -> Self {
        id.raw
    }
}

impl<P: EntityPrefix> From<TypeId<P>> for Arc<str> {
    #[inline]
    fn from(id: TypeId<P>) -> Self {
        Arc::from(id.raw)
    }
}

impl<P: EntityPrefix> FromStr for TypeId<P> {
    type Err = TypeIdError;

    #[inline]
    fn from_str(s: &str) -> Result<Self, Self::Err> {
        Self::parse(s)
    }
}

impl<P: EntityPrefix> TryFrom<&str> for TypeId<P> {
    type Error = TypeIdError;

    #[inline]
    fn try_from(value: &str) -> Result<Self, Self::Error> {
        Self::parse(value)
    }
}

impl<P: EntityPrefix> TryFrom<String> for TypeId<P> {
    type Error = TypeIdError;

    fn try_from(value: String) -> Result<Self, Self::Error> {
        let Some((prefix_str, suffix)) = value.split_once('_') else {
            return Err(TypeIdError::InvalidFormat);
        };
        if decode_uuid_base32(suffix).is_none() {
            return Err(TypeIdError::InvalidFormat);
        }
        if prefix_str != P::PREFIX.as_str() {
            return Err(TypeIdError::PrefixMismatch {
                expected: P::PREFIX,
                actual: prefix_str.to_owned(),
            });
        }
        Ok(Self {
            raw: value,
            _marker: PhantomData,
        })
    }
}

impl<P: EntityPrefix> Serialize for TypeId<P> {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.serialize_str(&self.raw)
    }
}

impl<'de, P: EntityPrefix> Deserialize<'de> for TypeId<P> {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let raw = String::deserialize(deserializer)?;
        Self::try_from(raw).map_err(de::Error::custom)
    }
}

macro_rules! define_entity_type_id {
    ($($marker:ident => $alias:ident ($variant:ident)),* $(,)?) => {
        $(
            #[derive(Clone, Copy, Debug, Default, PartialEq, Eq, PartialOrd, Ord, Hash)]
            pub struct $marker;

            impl EntityPrefix for $marker {
                const PREFIX: TypeIdPrefix = TypeIdPrefix::$variant;
            }

            pub type $alias = TypeId<$marker>;
        )*
    };
}

define_entity_type_id!(
    KeyPrefix => ApiKeyId(Key),
    ProviderPrefix => ProviderId(Provider),
    WebProviderPrefix => WebProviderId(WebProvider),
    AdminPrefix => AdminSessionId(Admin),
    OAuthPrefix => OAuthSessionId(OAuth),
    OutboundProxyPrefix => OutboundProxyId(OutboundProxy),
    RulePrefix => CustomRuleId(Rule),
    RoutePrefix => RouteRecordId(Route),
    TargetPrefix => TargetRecordId(Target),
    InteractionPrefix => InteractionId(Interaction),
    RunPrefix => InferenceRunId(Run),
    TurnPrefix => ModelTurnId(Turn),
    AttemptPrefix => TargetAttemptId(Attempt),
    RequestPrefix => PlatformRequestId(Request),
    CompactionPrefix => CompactionId(Compaction),
    TracePrefix => TraceId(Trace),
    CrashPrefix => CrashId(Crash),
    OperationPrefix => OperationId(Operation),
    JobPrefix => WorkerJobId(Job),
    TaskPrefix => BackgroundTaskId(Task),
    UploadPrefix => UploadId(Upload),
    GenerationChainPrefix => GenerationChainId(GenerationChain),
    PluginPrefix => PluginRecordId(Plugin),
    WorkerPrefix => WorkerRecordId(Worker),
);

static V7_CONTEXT: LazyLock<Mutex<ContextV7>> = LazyLock::new(|| Mutex::new(ContextV7::new()));

/// 生成同进程内严格单调递增的 UUIDv7。
pub fn new_uuid_v7() -> Uuid {
    let ts = {
        let ctx = V7_CONTEXT.lock().unwrap_or_else(|e| e.into_inner());
        Timestamp::now(&*ctx)
    };
    Uuid::new_v7(ts)
}

/// 生成新的单调递增 TypeID（UUIDv7，同一毫秒内由共享 [`ContextV7`] 递增序列号）。
#[inline]
pub fn new_type_id(prefix: TypeIdPrefix) -> String {
    encode_type_id(prefix, new_uuid_v7())
}

/// 将指定 [`TypeIdPrefix`] 与 128-bit UUID 编码为 TypeID 字符串。
pub fn encode_type_id(prefix: TypeIdPrefix, uuid: Uuid) -> String {
    let prefix_str = prefix.as_str();
    let suffix = encode_uuid_base32(uuid);
    let mut out = String::with_capacity(prefix_str.len() + 1 + TYPEID_SUFFIX_LEN);
    out.push_str(prefix_str);
    out.push('_');
    out.push_str(&suffix);
    out
}

/// 校验前缀是否符合 TypeID 语法（1..=8 位小写 ASCII）。
#[inline]
pub fn is_valid_prefix(prefix: &str) -> bool {
    (1..=8).contains(&prefix.len()) && prefix.bytes().all(|b| b.is_ascii_lowercase())
}

/// 解析 TypeID 字符串为 `(known_prefix, uuid)`。
pub fn parse_type_id(id: &str) -> Option<(TypeIdPrefix, Uuid)> {
    let (prefix_str, suffix) = id.split_once('_')?;
    let prefix = TypeIdPrefix::parse(prefix_str)?;
    let uuid = decode_uuid_base32(suffix)?;
    Some((prefix, uuid))
}

/// 兼容解析 TypeID（任意已知前缀）或标准 UUID 字符串为 128-bit UUID。
pub fn parse_type_id_or_uuid(id: &str) -> Option<Uuid> {
    parse_type_id(id)
        .map(|(_, uuid)| uuid)
        .or_else(|| Uuid::parse_str(id).ok())
}

/// 校验字符串是否为合法已知前缀 TypeID。
#[inline]
pub fn is_valid_type_id(id: &str) -> bool {
    parse_type_id(id).is_some()
}

/// 校验字符串是否为具有指定 [`TypeIdPrefix`] 的合法 TypeID。
#[inline]
pub fn is_valid_type_id_with_prefix(id: &str, expected_prefix: TypeIdPrefix) -> bool {
    parse_type_id(id).is_some_and(|(prefix, _)| prefix == expected_prefix)
}

/// 将 128-bit UUID 编码为 26 字符小写 Crockford Base32（高位补 2 bit 零，首字符必在 `0..=7`）。
pub fn encode_uuid_base32(uuid: Uuid) -> String {
    let b = uuid.as_bytes();
    let mut out = [0u8; TYPEID_SUFFIX_LEN];
    // 10 bits padding (2 zero bits) + 128 bits = 130 bits = 26 * 5 bits.
    out[0] = BASE32_ALPHABET[(b[0] >> 5) as usize];
    out[1] = BASE32_ALPHABET[(b[0] & 0x1f) as usize];
    out[2] = BASE32_ALPHABET[(b[1] >> 3) as usize];
    out[3] = BASE32_ALPHABET[(((b[1] & 0x07) << 2) | (b[2] >> 6)) as usize];
    out[4] = BASE32_ALPHABET[((b[2] >> 1) & 0x1f) as usize];
    out[5] = BASE32_ALPHABET[(((b[2] & 0x01) << 4) | (b[3] >> 4)) as usize];
    out[6] = BASE32_ALPHABET[(((b[3] & 0x0f) << 1) | (b[4] >> 7)) as usize];
    out[7] = BASE32_ALPHABET[((b[4] >> 2) & 0x1f) as usize];
    out[8] = BASE32_ALPHABET[(((b[4] & 0x03) << 3) | (b[5] >> 5)) as usize];
    out[9] = BASE32_ALPHABET[(b[5] & 0x1f) as usize];
    out[10] = BASE32_ALPHABET[(b[6] >> 3) as usize];
    out[11] = BASE32_ALPHABET[(((b[6] & 0x07) << 2) | (b[7] >> 6)) as usize];
    out[12] = BASE32_ALPHABET[((b[7] >> 1) & 0x1f) as usize];
    out[13] = BASE32_ALPHABET[(((b[7] & 0x01) << 4) | (b[8] >> 4)) as usize];
    out[14] = BASE32_ALPHABET[(((b[8] & 0x0f) << 1) | (b[9] >> 7)) as usize];
    out[15] = BASE32_ALPHABET[((b[9] >> 2) & 0x1f) as usize];
    out[16] = BASE32_ALPHABET[(((b[9] & 0x03) << 3) | (b[10] >> 5)) as usize];
    out[17] = BASE32_ALPHABET[(b[10] & 0x1f) as usize];
    out[18] = BASE32_ALPHABET[(b[11] >> 3) as usize];
    out[19] = BASE32_ALPHABET[(((b[11] & 0x07) << 2) | (b[12] >> 6)) as usize];
    out[20] = BASE32_ALPHABET[((b[12] >> 1) & 0x1f) as usize];
    out[21] = BASE32_ALPHABET[(((b[12] & 0x01) << 4) | (b[13] >> 4)) as usize];
    out[22] = BASE32_ALPHABET[(((b[13] & 0x0f) << 1) | (b[14] >> 7)) as usize];
    out[23] = BASE32_ALPHABET[((b[14] >> 2) & 0x1f) as usize];
    out[24] = BASE32_ALPHABET[(((b[14] & 0x03) << 3) | (b[15] >> 5)) as usize];
    out[25] = BASE32_ALPHABET[(b[15] & 0x1f) as usize];
    String::from_utf8(out.to_vec()).expect("base32 alphabet is ASCII")
}

/// 将 26 字符严格小写 Crockford Base32 解码为 128-bit UUID（拒绝大写、溢出首字符与非法字符）。
pub fn decode_uuid_base32(suffix: &str) -> Option<Uuid> {
    let bytes = suffix.as_bytes();
    if bytes.len() != TYPEID_SUFFIX_LEN {
        return None;
    }
    let mut v = [0u8; TYPEID_SUFFIX_LEN];
    for (slot, &ch) in v.iter_mut().zip(bytes.iter()) {
        *slot = decode_base32_char(ch)?;
    }
    // 130 bits 中最高 2 bit 必须为 0（首字符 <= 7），防止 128-bit 溢出。
    if v[0] > 7 {
        return None;
    }
    let out = [
        (v[0] << 5) | v[1],
        (v[2] << 3) | (v[3] >> 2),
        (v[3] << 6) | (v[4] << 1) | (v[5] >> 4),
        (v[5] << 4) | (v[6] >> 1),
        (v[6] << 7) | (v[7] << 2) | (v[8] >> 3),
        (v[8] << 5) | v[9],
        (v[10] << 3) | (v[11] >> 2),
        (v[11] << 6) | (v[12] << 1) | (v[13] >> 4),
        (v[13] << 4) | (v[14] >> 1),
        (v[14] << 7) | (v[15] << 2) | (v[16] >> 3),
        (v[16] << 5) | v[17],
        (v[18] << 3) | (v[19] >> 2),
        (v[19] << 6) | (v[20] << 1) | (v[21] >> 4),
        (v[21] << 4) | (v[22] >> 1),
        (v[22] << 7) | (v[23] << 2) | (v[24] >> 3),
        (v[24] << 5) | v[25],
    ];
    Some(Uuid::from_bytes(out))
}

#[inline]
pub(super) fn decode_base32_char(ch: u8) -> Option<u8> {
    match ch {
        b'0'..=b'9' => Some(ch - b'0'),
        b'a'..=b'h' => Some(ch - b'a' + 10),
        b'j'..=b'k' => Some(ch - b'j' + 18),
        b'm'..=b'n' => Some(ch - b'm' + 20),
        b'p'..=b't' => Some(ch - b'p' + 22),
        b'v'..=b'z' => Some(ch - b'v' + 27),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn typeid_round_trips_arbitrary_uuid_bytes() {
        let uuid = Uuid::from_bytes([
            0x01, 0x89, 0x0a, 0x5d, 0xac, 0x96, 0x77, 0x4b, 0xbc, 0xce, 0xb3, 0x02, 0x09, 0x9a,
            0x80, 0x57,
        ]);
        let encoded = encode_type_id(prefix::KEY, uuid);
        assert_eq!(encoded, "key_01h455vb4pex5vsknk084sn02q");
        assert_eq!(parse_type_id(&encoded), Some((prefix::KEY, uuid)));
        assert!(is_valid_type_id_with_prefix(&encoded, prefix::KEY));
        assert!(!is_valid_type_id_with_prefix(&encoded, prefix::PRV));
    }

    #[test]
    fn typeid_boundary_values_zero_and_max() {
        let zero = Uuid::from_bytes([0u8; 16]);
        assert_eq!(
            encode_type_id(prefix::OP, zero),
            "op_00000000000000000000000000"
        );
        assert_eq!(
            parse_type_id("op_00000000000000000000000000"),
            Some((prefix::OP, zero))
        );

        let max = Uuid::from_bytes([0xff; 16]);
        assert_eq!(
            encode_type_id(prefix::OP, max),
            "op_7zzzzzzzzzzzzzzzzzzzzzzzzz"
        );
        assert_eq!(
            parse_type_id("op_7zzzzzzzzzzzzzzzzzzzzzzzzz"),
            Some((prefix::OP, max))
        );
        // 首字符 >= '8' 溢出 128-bit 必须拒绝
        assert!(parse_type_id("op_80000000000000000000000000").is_none());
    }

    #[test]
    fn typeid_rejects_malformed_inputs() {
        assert!(!is_valid_type_id(""));
        assert!(!is_valid_type_id("01h455vb4pex5vsknk084sn02q"));
        assert!(!is_valid_type_id("KEY_01h455vb4pex5vsknk084sn02q"));
        assert!(!is_valid_type_id("key_01h455vb4pex5vsknk084sn02")); // 25 chars
        assert!(!is_valid_type_id("key_01h455vb4pex5vsknk084sn02qq")); // 27 chars
        assert!(!is_valid_type_id("key_01h455vb4pex5vsknk084sn02i")); // 'i' excluded
        assert!(!is_valid_type_id("key_01h455vb4pex5vsknk084sn02l")); // 'l' excluded
        assert!(!is_valid_type_id("key_01h455vb4pex5vsknk084sn02o")); // 'o' excluded
        assert!(!is_valid_type_id("key_01h455vb4pex5vsknk084sn02u")); // 'u' excluded
        assert!(!is_valid_type_id("unknown_01h455vb4pex5vsknk084sn02q"));
        assert!(!is_valid_type_id(
            "toolongprefix_01h455vb4pex5vsknk084sn02q"
        ));
    }

    #[test]
    fn new_type_ids_are_monotonically_increasing() {
        let ids: Vec<String> = (0..64).map(|_| new_type_id(prefix::RUN)).collect();
        for pair in ids.windows(2) {
            assert!(
                pair[0] < pair[1],
                "expected {} < {} for monotonic UUIDv7 TypeID",
                pair[0],
                pair[1]
            );
        }
    }

    #[test]
    fn strongly_typed_newtypes_enforce_prefix_on_parse_and_serde() {
        let key_id = ApiKeyId::new();
        assert!(key_id.starts_with("key_"));
        assert_eq!(key_id.prefix(), TypeIdPrefix::Key);
        assert!(ApiKeyId::is_valid(key_id.as_str()));
        assert!(!ProviderId::is_valid(key_id.as_str()));

        let json = serde_json::to_string(&key_id).unwrap();
        let parsed: ApiKeyId = serde_json::from_str(&json).unwrap();
        assert_eq!(parsed, key_id);
        assert_eq!(parsed.uuid(), key_id.uuid());

        let mismatch = serde_json::from_str::<ProviderId>(&json);
        assert!(mismatch.is_err());

        let err = ProviderId::parse(key_id.as_str()).unwrap_err();
        assert_eq!(
            err,
            TypeIdError::PrefixMismatch {
                expected: TypeIdPrefix::Provider,
                actual: "key".to_owned(),
            }
        );

        let gch = GenerationChainId::new();
        assert_eq!(parse_type_id_or_uuid(gch.as_str()), Some(gch.uuid()));
        let legacy = Uuid::new_v4();
        assert_eq!(parse_type_id_or_uuid(&legacy.to_string()), Some(legacy));
        assert_eq!(parse_type_id_or_uuid("not-an-id"), None);
    }
}
