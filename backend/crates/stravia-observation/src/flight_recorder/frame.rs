//! 紧凑二进制帧编解码（v2 定长帧头 + 段内字符串表 + 原始字节载荷）、流式 Chunk 归并（StreamBlock）、
//! 数据库 Content Store 摘要回指替换与内嵌 Base64 媒体直存 CAS。
//!
//! 热路径只构造零拷贝轻量值对象 [`RawTraceEvent`]，所有 JSON 扫描、流归并、FastCDC、
//! SHA-256、Zstd 压缩与二进制帧编码都在后台工作线程执行。

use std::collections::{BTreeSet, HashMap, HashSet};
use std::io::{self, Read};

use bytes::Bytes;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use stravia_runtime_contract::protocol::ir::content::ContentFormat;

use crate::content_store::{ContentDigest, content_digest};
use crate::interaction_observation::WirePayload;

use super::checkpoints::{DecisionCheckpoint, ErrorCause};
use super::fastcdc::{ChunkCodec, compress_chunk, decompress_chunk, is_high_entropy_base64};
use super::redaction::{
    RedactionMode, redact_header_pairs, redact_oauth_body_bytes, redact_oauth_json_value,
    redact_oauth_url,
};

/// 二进制帧魔数与版本号（v1 为兼容旧 JSON 帧解码，v2 为段内字符串表紧凑二进制帧）。
pub const FRAME_MAGIC: [u8; 2] = *b"SF";
pub const FRAME_VERSION_V1: u8 = 1;
pub const FRAME_VERSION: u8 = 2;

/// 触发数据库 `Content Store` 摘要回指替换的最小文本/JSON 块字节数（512 B）。
pub const CONTENT_REF_MIN_BYTES: usize = 512;
/// JSON 内嵌高熵 Base64 媒体字段触发前置直存 CAS（跳过 Zstd）的最小字符串字节数（4 KiB）。
pub const EMBEDDED_BASE64_MIN_BYTES: usize = 4 * 1024;
/// 摘要回指占位符中保留的短前缀预览最大字符数。
const CONTENT_REF_PREVIEW_CHARS: usize = 64;
/// 流式 Chunk 归并单块上限（256 KiB），保证后台内存有界。
pub const STREAM_COALESCE_MAX_BYTES: usize = 256 * 1024;
/// 归并槽位中单块最多聚合的 chunk 条数。
const STREAM_COALESCE_MAX_CHUNKS: usize = 4096;

/// JSON 帧中的数据库正文回指哨兵键名。
pub const CONTENT_REF_KEY: &str = "$stravia_content_ref";
/// JSON 帧中的本地 CAS 内嵌大 Base64 媒体回指哨兵键名。
pub const CAS_REF_KEY: &str = "$stravia_cas_ref";
/// JSON 帧中的已登记 Artifact 引用回指哨兵键名。
pub const ARTIFACT_REF_KEY: &str = "$stravia_artifact_ref";

/// 热路径零 Value 树的紧凑 HTTP Header 表示。
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub enum WireHeaders {
    #[default]
    Empty,
    Pairs(Vec<(String, Vec<u8>)>),
}

impl WireHeaders {
    /// 将遗留/跨 crate 边界传入的 JSON Header 对象转换为零 Value 树的字节对。
    pub fn from_json_value(value: Value) -> Self {
        let mut pairs = Vec::new();
        match value {
            Value::Null => return Self::Empty,
            Value::Object(map) => {
                for (name, val) in map {
                    push_json_header_values(&name, val, &mut pairs);
                }
            }
            Value::Array(items) => {
                for item in items {
                    if let Value::Object(obj) = item
                        && let Some(name) = obj.get("name").and_then(Value::as_str)
                    {
                        if let Some(arr) = obj.get("bytes").and_then(Value::as_array) {
                            let bytes: Vec<u8> = arr
                                .iter()
                                .filter_map(|v| v.as_u64().and_then(|n| u8::try_from(n).ok()))
                                .collect();
                            pairs.push((name.to_owned(), bytes));
                        } else if let Some(val) = obj.get("value").cloned() {
                            push_json_header_values(name, val, &mut pairs);
                        }
                    }
                }
            }
            _ => return Self::Empty,
        }
        if pairs.is_empty() {
            Self::Empty
        } else {
            Self::Pairs(pairs)
        }
    }

    /// 入队前原地执行凭据头确定性脱敏。返回是否发生脱敏。
    pub fn redact_in_place(&mut self) -> bool {
        match self {
            Self::Empty => false,
            Self::Pairs(pairs) => redact_header_pairs(pairs),
        }
    }

    /// 估算内存占用字节数（供背压计量，不序列化 JSON）。
    pub fn approx_byte_len(&self) -> usize {
        match self {
            Self::Empty => 0,
            Self::Pairs(pairs) => pairs.iter().map(|(k, v)| k.len() + v.len()).sum(),
        }
    }

    /// 转换为导出/测试断言用的 JSON 对象表示。
    #[cfg(test)]
    pub fn to_export_value(&self) -> Value {
        match self {
            Self::Empty => Value::Object(serde_json::Map::new()),
            Self::Pairs(pairs) => header_pairs_to_export_value(pairs),
        }
    }
}

fn push_json_header_values(name: &str, value: Value, out: &mut Vec<(String, Vec<u8>)>) {
    match value {
        Value::Array(items) => {
            for item in items {
                push_json_header_values(name, item, out);
            }
        }
        Value::String(text) => {
            out.push((name.to_owned(), text.into_bytes()));
        }
        Value::Object(ref obj)
            if obj.get("encoding").and_then(Value::as_str) == Some("base64")
                && obj.get("data").and_then(Value::as_str).is_some() =>
        {
            let data = obj.get("data").and_then(Value::as_str).unwrap_or_default();
            if let Ok(bytes) =
                base64::Engine::decode(&base64::engine::general_purpose::STANDARD, data)
            {
                out.push((name.to_owned(), bytes));
            } else {
                out.push((name.to_owned(), data.as_bytes().to_vec()));
            }
        }
        Value::Null => {}
        other => {
            out.push((name.to_owned(), other.to_string().into_bytes()));
        }
    }
}

fn header_pairs_to_export_value(pairs: &[(String, Vec<u8>)]) -> Value {
    let mut encoded = serde_json::Map::new();
    for (name, bytes) in pairs {
        let value = std::str::from_utf8(bytes)
            .map(|text| Value::String(text.to_owned()))
            .unwrap_or_else(|_| {
                serde_json::json!({
                    "encoding": "base64",
                    "data": base64::Engine::encode(
                        &base64::engine::general_purpose::STANDARD,
                        bytes,
                    ),
                })
            });
        match encoded.entry(name.to_ascii_lowercase()) {
            serde_json::map::Entry::Vacant(entry) => {
                entry.insert(value);
            }
            serde_json::map::Entry::Occupied(mut entry) => match entry.get_mut() {
                Value::Array(values) => values.push(value),
                existing => {
                    let first = std::mem::replace(existing, Value::Null);
                    *existing = Value::Array(vec![first, value]);
                }
            },
        }
    }
    Value::Object(encoded)
}

/// 落盘用的 Header 表示（保留原始字节序）。
#[derive(Debug, Clone, Serialize, Deserialize)]
pub enum StoredHeaders {
    Empty,
    Pairs(Vec<(String, Vec<u8>)>),
}

impl From<WireHeaders> for StoredHeaders {
    fn from(headers: WireHeaders) -> Self {
        match headers {
            WireHeaders::Empty => Self::Empty,
            WireHeaders::Pairs(pairs) => Self::Pairs(pairs),
        }
    }
}

impl StoredHeaders {
    pub fn to_export_value(&self) -> Value {
        match self {
            Self::Empty => Value::Object(serde_json::Map::new()),
            Self::Pairs(pairs) => header_pairs_to_export_value(pairs),
        }
    }
}

/// 热路径零序列化传递到后台写入线程的轻量事件。
#[derive(Debug, Clone)]
pub enum RawTraceEvent {
    Wire {
        sequence: i64,
        recorded_at: i64,
        run_id: Option<String>,
        rejection_id: Option<String>,
        model_turn_id: Option<String>,
        attempt_id: Option<String>,
        direction: String,
        transport: String,
        protocol: String,
        message_type: String,
        status_code: Option<u16>,
        url: Option<String>,
        headers: WireHeaders,
        payload_encoding: &'static str,
        payload: WirePayload,
        redactions: Vec<String>,
    },
    Checkpoint {
        sequence: i64,
        recorded_at: i64,
        run_id: Option<String>,
        model_turn_id: Option<String>,
        attempt_id: Option<String>,
        checkpoint: DecisionCheckpoint,
    },
    ErrorChain {
        sequence: i64,
        recorded_at: i64,
        run_id: Option<String>,
        causes: Vec<ErrorCause>,
    },
}

impl RawTraceEvent {
    /// 快速 O(1) 载荷字节长度估算（仅用于 64 MiB 单条载荷上限防护，不做 JSON 序列化）。
    pub fn fast_payload_len(&self) -> usize {
        match self {
            Self::Wire { payload, .. } => match payload {
                WirePayload::Bytes(b) => b.len(),
                WirePayload::Base64(b) => b.len().div_ceil(3).saturating_mul(4),
                WirePayload::Json(v) => fast_json_len(v, 0),
            },
            Self::Checkpoint { .. } | Self::ErrorChain { .. } => 0,
        }
    }

    /// 入队前脱敏（必须在发送进 MPSC 通道前调用！）。
    pub fn redact_before_queue(&mut self, mode: RedactionMode) {
        let Self::Wire {
            transport,
            message_type,
            url,
            headers,
            payload_encoding,
            payload,
            redactions,
            ..
        } = self
        else {
            return;
        };
        let mut kinds: BTreeSet<String> = redactions.drain(..).collect();
        if headers.redact_in_place() {
            kinds.insert("credential_header".to_owned());
        }
        if transport == "websocket" && matches!(message_type.as_str(), "ping" | "pong") {
            *payload_encoding = "json";
            *payload = serde_json::json!({
                "original_wire_bytes": false,
                "content_capture": "omitted",
                "reason": "control_frame_payload_omitted"
            })
            .into();
        } else if mode == RedactionMode::OAuthAuth {
            if let Some(raw_url) = url.as_mut() {
                let (redacted_url, changed) = redact_oauth_url(raw_url);
                if changed {
                    *raw_url = redacted_url;
                    kinds.insert("oauth_query".to_owned());
                }
            }
            match payload {
                WirePayload::Bytes(bytes) => {
                    let (redacted, changed) = redact_oauth_body_bytes(bytes);
                    if changed {
                        *bytes = Bytes::from(redacted);
                        kinds.insert("oauth_body".to_owned());
                    }
                }
                WirePayload::Json(value) => {
                    if redact_oauth_json_value(value) {
                        kinds.insert("oauth_body".to_owned());
                    }
                }
                WirePayload::Base64(bytes) => {
                    let (redacted, changed) = redact_oauth_body_bytes(bytes);
                    if changed {
                        *bytes = Bytes::from(redacted);
                        kinds.insert("oauth_body".to_owned());
                    }
                }
            }
        }
        *redactions = kinds.into_iter().collect();
    }

    pub fn set_sequence(&mut self, seq: i64) {
        match self {
            Self::Wire { sequence, .. }
            | Self::Checkpoint { sequence, .. }
            | Self::ErrorChain { sequence, .. } => *sequence = seq,
        }
    }

    pub fn sequence(&self) -> i64 {
        match self {
            Self::Wire { sequence, .. }
            | Self::Checkpoint { sequence, .. }
            | Self::ErrorChain { sequence, .. } => *sequence,
        }
    }
}

fn fast_json_len(value: &Value, depth: usize) -> usize {
    if depth > 64 {
        return 64;
    }
    match value {
        Value::Null | Value::Bool(_) | Value::Number(_) => 16,
        Value::String(s) => s.len(),
        Value::Array(items) => items
            .iter()
            .map(|v| fast_json_len(v, depth + 1))
            .fold(0, usize::saturating_add),
        Value::Object(map) => map.iter().fold(0, |acc, (k, v)| {
            acc.saturating_add(k.len())
                .saturating_add(fast_json_len(v, depth + 1))
        }),
    }
}

/// CAS 块引用（记录在帧内，实际块字节存放在 Rolling 桶或 `pinned/cas/`）。
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct CasChunkRef {
    pub digest_hex: String,
    pub raw_len: u32,
    pub codec: u8,
}

/// 数据库 `Content Store` 正文回指元数据。
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct ContentRefMeta {
    pub digest_hex: String,
    /// `"text"` 或 `"json"`
    pub format: String,
    pub raw_len: usize,
}

/// `ContentRefJson` 骨架存储体：小骨架内联压缩，大骨架（>= 4 KiB）继续走 FastCDC + CAS。
#[derive(Debug, Clone, Serialize, Deserialize)]
pub enum ContentRefBody {
    Inline {
        codec: u8,
        raw_len: u32,
        data: Vec<u8>,
    },
    CasChunks {
        raw_len: u64,
        chunks: Vec<CasChunkRef>,
    },
}

/// 帧内载荷的落盘表示。
#[derive(Debug, Clone, Serialize, Deserialize)]
pub enum StoredPayload {
    /// 空载荷或直接 JSON 小值。
    InlineJson(Value),
    /// 小载荷整块压缩（或 RAW）内联在帧中。
    InlineBytes {
        codec: u8,
        raw_len: u32,
        encoding: String, // "utf8" | "base64" | "json_bytes"
        data: Vec<u8>,
    },
    /// 大载荷经 FastCDC 切分后存入本地 CAS（或 Base64 高熵媒体直存 CAS）。
    CasChunks {
        raw_len: u64,
        encoding: String, // "utf8" | "base64" | "json_bytes"
        chunks: Vec<CasChunkRef>,
    },
    /// 合法 JSON 中命中数据库 `Content Store`、已登记 `Artifact` 或内嵌 Base64 媒体直存 CAS 的结构化帧。
    ContentRefJson {
        body: ContentRefBody,
        #[serde(default = "default_json_bytes_encoding")]
        encoding: String,
        refs: Vec<ContentRefMeta>,
        #[serde(default)]
        embedded_cas_chunks: Vec<CasChunkRef>,
    },
}

fn default_json_bytes_encoding() -> String {
    "json_bytes".to_owned()
}

/// 单个流式归并 Chunk 的轻量时序/边界边车项（delta 编码）。
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct StreamChunkSidecar {
    pub byte_len: u32,
    pub dt_ms: i64,
    pub seq_delta: i64,
}

/// 磁盘上存储的紧凑帧枚举（v2 采用定长二进制头 + 段内字符串表 + 原始字节载荷，无明文 JSONL 二次转义）。
#[derive(Debug, Clone, Serialize, Deserialize)]
pub enum StoredFrame {
    Wire {
        sequence: i64,
        recorded_at: i64,
        run_id: Option<String>,
        rejection_id: Option<String>,
        model_turn_id: Option<String>,
        attempt_id: Option<String>,
        direction: String,
        transport: String,
        protocol: String,
        message_type: String,
        status_code: Option<u16>,
        url: Option<String>,
        headers: StoredHeaders,
        payload_encoding: String,
        payload: StoredPayload,
        redactions: Vec<String>,
    },
    StreamBlock {
        first_sequence: i64,
        last_sequence: i64,
        first_byte_at: i64,
        last_byte_at: i64,
        run_id: Option<String>,
        rejection_id: Option<String>,
        model_turn_id: Option<String>,
        attempt_id: Option<String>,
        direction: String,
        transport: String,
        protocol: String,
        message_type: String,
        total_bytes: u64,
        /// 轻量 delta 时序与边界表，用于在导出 Bundle 时 100% 无损还原原始分片边界。
        chunks: Vec<StreamChunkSidecar>,
        payload: StoredPayload,
        redactions: Vec<String>,
    },
    Checkpoint {
        sequence: i64,
        recorded_at: i64,
        run_id: Option<String>,
        model_turn_id: Option<String>,
        attempt_id: Option<String>,
        checkpoint: DecisionCheckpoint,
    },
    ErrorChain {
        sequence: i64,
        recorded_at: i64,
        run_id: Option<String>,
        causes: Vec<ErrorCause>,
    },
}

impl StoredFrame {
    pub fn sequence(&self) -> i64 {
        match self {
            Self::Wire { sequence, .. }
            | Self::Checkpoint { sequence, .. }
            | Self::ErrorChain { sequence, .. } => *sequence,
            Self::StreamBlock { first_sequence, .. } => *first_sequence,
        }
    }

    pub fn max_sequence(&self) -> i64 {
        match self {
            Self::Wire { sequence, .. }
            | Self::Checkpoint { sequence, .. }
            | Self::ErrorChain { sequence, .. } => *sequence,
            Self::StreamBlock { last_sequence, .. } => *last_sequence,
        }
    }

    pub fn cas_digests(&self, out: &mut BTreeSet<String>) {
        let payload = match self {
            Self::Wire { payload, .. } | Self::StreamBlock { payload, .. } => payload,
            Self::Checkpoint { .. } | Self::ErrorChain { .. } => return,
        };
        match payload {
            StoredPayload::CasChunks { chunks, .. } => {
                for chunk in chunks {
                    out.insert(chunk.digest_hex.clone());
                }
            }
            StoredPayload::ContentRefJson {
                body,
                embedded_cas_chunks,
                ..
            } => {
                if let ContentRefBody::CasChunks { chunks, .. } = body {
                    for chunk in chunks {
                        out.insert(chunk.digest_hex.clone());
                    }
                }
                for chunk in embedded_cas_chunks {
                    out.insert(chunk.digest_hex.clone());
                }
            }
            StoredPayload::InlineJson(_) | StoredPayload::InlineBytes { .. } => {}
        }
    }

    pub fn content_refs(&self) -> &[ContentRefMeta] {
        match self {
            Self::Wire {
                payload: StoredPayload::ContentRefJson { refs, .. },
                ..
            }
            | Self::StreamBlock {
                payload: StoredPayload::ContentRefJson { refs, .. },
                ..
            } => refs,
            _ => &[],
        }
    }
}

// ---------------------------------------------------------------------------
// 紧凑二进制帧 v2 编解码（定长帧头 + 段内字符串表 + 原始字节载荷）
// ---------------------------------------------------------------------------

#[derive(Default)]
struct StringTableBuilder {
    index: HashMap<String, u16>,
    entries: Vec<String>,
}

impl StringTableBuilder {
    fn intern(&mut self, value: &str) -> io::Result<u16> {
        if let Some(&idx) = self.index.get(value) {
            return Ok(idx);
        }
        let idx = u16::try_from(self.entries.len())
            .map_err(|_| io::Error::new(io::ErrorKind::InvalidData, "string table overflow"))?;
        self.entries.push(value.to_owned());
        self.index.insert(value.to_owned(), idx);
        Ok(idx)
    }

    fn write_to(&self, out: &mut Vec<u8>) -> io::Result<()> {
        let count = u16::try_from(self.entries.len())
            .map_err(|_| io::Error::new(io::ErrorKind::InvalidData, "string table overflow"))?;
        out.extend_from_slice(&count.to_le_bytes());
        for s in &self.entries {
            let bytes = s.as_bytes();
            let len = u32::try_from(bytes.len())
                .map_err(|_| io::Error::new(io::ErrorKind::InvalidData, "string entry too long"))?;
            out.extend_from_slice(&len.to_le_bytes());
            out.extend_from_slice(bytes);
        }
        Ok(())
    }
}

fn write_opt_str(
    out: &mut Vec<u8>,
    table: &mut StringTableBuilder,
    value: &Option<String>,
) -> io::Result<()> {
    match value {
        None => out.push(0),
        Some(s) => {
            out.push(1);
            let idx = table.intern(s)?;
            out.extend_from_slice(&idx.to_le_bytes());
        }
    }
    Ok(())
}

fn write_str(out: &mut Vec<u8>, table: &mut StringTableBuilder, value: &str) -> io::Result<()> {
    let idx = table.intern(value)?;
    out.extend_from_slice(&idx.to_le_bytes());
    Ok(())
}

fn write_str_vec(
    out: &mut Vec<u8>,
    table: &mut StringTableBuilder,
    values: &[String],
) -> io::Result<()> {
    let count = u16::try_from(values.len())
        .map_err(|_| io::Error::new(io::ErrorKind::InvalidData, "string vec too large"))?;
    out.extend_from_slice(&count.to_le_bytes());
    for v in values {
        write_str(out, table, v)?;
    }
    Ok(())
}

fn write_bytes(out: &mut Vec<u8>, bytes: &[u8]) -> io::Result<()> {
    let len = u32::try_from(bytes.len())
        .map_err(|_| io::Error::new(io::ErrorKind::InvalidData, "byte slice too large"))?;
    out.extend_from_slice(&len.to_le_bytes());
    out.extend_from_slice(bytes);
    Ok(())
}

fn write_headers_v2(
    out: &mut Vec<u8>,
    table: &mut StringTableBuilder,
    headers: &StoredHeaders,
) -> io::Result<()> {
    match headers {
        StoredHeaders::Empty => out.push(0),
        StoredHeaders::Pairs(pairs) => {
            out.push(1);
            let count = u16::try_from(pairs.len())
                .map_err(|_| io::Error::new(io::ErrorKind::InvalidData, "too many headers"))?;
            out.extend_from_slice(&count.to_le_bytes());
            for (name, val) in pairs {
                write_str(out, table, name)?;
                write_bytes(out, val)?;
            }
        }
    }
    Ok(())
}

fn write_cas_chunks_v2(
    out: &mut Vec<u8>,
    table: &mut StringTableBuilder,
    chunks: &[CasChunkRef],
) -> io::Result<()> {
    let count = u32::try_from(chunks.len())
        .map_err(|_| io::Error::new(io::ErrorKind::InvalidData, "too many cas chunks"))?;
    out.extend_from_slice(&count.to_le_bytes());
    for chunk in chunks {
        write_str(out, table, &chunk.digest_hex)?;
        out.extend_from_slice(&chunk.raw_len.to_le_bytes());
        out.push(chunk.codec);
    }
    Ok(())
}

fn write_payload_v2(
    out: &mut Vec<u8>,
    table: &mut StringTableBuilder,
    payload: &StoredPayload,
) -> io::Result<()> {
    match payload {
        StoredPayload::InlineJson(val) => {
            out.push(0);
            let raw = serde_json::to_vec(val)
                .map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e))?;
            write_bytes(out, &raw)?;
        }
        StoredPayload::InlineBytes {
            codec,
            raw_len,
            encoding,
            data,
        } => {
            out.push(1);
            out.push(*codec);
            out.extend_from_slice(&raw_len.to_le_bytes());
            write_str(out, table, encoding)?;
            write_bytes(out, data)?;
        }
        StoredPayload::CasChunks {
            raw_len,
            encoding,
            chunks,
        } => {
            out.push(2);
            out.extend_from_slice(&raw_len.to_le_bytes());
            write_str(out, table, encoding)?;
            write_cas_chunks_v2(out, table, chunks)?;
        }
        StoredPayload::ContentRefJson {
            body,
            encoding,
            refs,
            embedded_cas_chunks,
        } => {
            out.push(3);
            match body {
                ContentRefBody::Inline {
                    codec,
                    raw_len,
                    data,
                } => {
                    out.push(0);
                    out.push(*codec);
                    out.extend_from_slice(&raw_len.to_le_bytes());
                    write_bytes(out, data)?;
                }
                ContentRefBody::CasChunks { raw_len, chunks } => {
                    out.push(1);
                    out.extend_from_slice(&raw_len.to_le_bytes());
                    write_cas_chunks_v2(out, table, chunks)?;
                }
            }
            write_str(out, table, encoding)?;
            let ref_count = u32::try_from(refs.len())
                .map_err(|_| io::Error::new(io::ErrorKind::InvalidData, "too many content refs"))?;
            out.extend_from_slice(&ref_count.to_le_bytes());
            for r in refs {
                write_str(out, table, &r.digest_hex)?;
                write_str(out, table, &r.format)?;
                let raw_len = u64::try_from(r.raw_len).unwrap_or(u64::MAX);
                out.extend_from_slice(&raw_len.to_le_bytes());
            }
            write_cas_chunks_v2(out, table, embedded_cas_chunks)?;
        }
    }
    Ok(())
}

fn encode_frame_v2_body(frame: &StoredFrame) -> io::Result<Vec<u8>> {
    let mut table = StringTableBuilder::default();
    let mut payload_buf = Vec::with_capacity(256);

    match frame {
        StoredFrame::Wire {
            sequence,
            recorded_at,
            run_id,
            rejection_id,
            model_turn_id,
            attempt_id,
            direction,
            transport,
            protocol,
            message_type,
            status_code,
            url,
            headers,
            payload_encoding,
            payload,
            redactions,
        } => {
            payload_buf.push(0);
            payload_buf.extend_from_slice(&sequence.to_le_bytes());
            payload_buf.extend_from_slice(&recorded_at.to_le_bytes());
            write_opt_str(&mut payload_buf, &mut table, run_id)?;
            write_opt_str(&mut payload_buf, &mut table, rejection_id)?;
            write_opt_str(&mut payload_buf, &mut table, model_turn_id)?;
            write_opt_str(&mut payload_buf, &mut table, attempt_id)?;
            write_str(&mut payload_buf, &mut table, direction)?;
            write_str(&mut payload_buf, &mut table, transport)?;
            write_str(&mut payload_buf, &mut table, protocol)?;
            write_str(&mut payload_buf, &mut table, message_type)?;
            match status_code {
                None => payload_buf.push(0),
                Some(code) => {
                    payload_buf.push(1);
                    payload_buf.extend_from_slice(&code.to_le_bytes());
                }
            }
            write_opt_str(&mut payload_buf, &mut table, url)?;
            write_headers_v2(&mut payload_buf, &mut table, headers)?;
            write_str(&mut payload_buf, &mut table, payload_encoding)?;
            write_payload_v2(&mut payload_buf, &mut table, payload)?;
            write_str_vec(&mut payload_buf, &mut table, redactions)?;
        }
        StoredFrame::StreamBlock {
            first_sequence,
            last_sequence,
            first_byte_at,
            last_byte_at,
            run_id,
            rejection_id,
            model_turn_id,
            attempt_id,
            direction,
            transport,
            protocol,
            message_type,
            total_bytes,
            chunks,
            payload,
            redactions,
        } => {
            payload_buf.push(1);
            payload_buf.extend_from_slice(&first_sequence.to_le_bytes());
            payload_buf.extend_from_slice(&last_sequence.to_le_bytes());
            payload_buf.extend_from_slice(&first_byte_at.to_le_bytes());
            payload_buf.extend_from_slice(&last_byte_at.to_le_bytes());
            write_opt_str(&mut payload_buf, &mut table, run_id)?;
            write_opt_str(&mut payload_buf, &mut table, rejection_id)?;
            write_opt_str(&mut payload_buf, &mut table, model_turn_id)?;
            write_opt_str(&mut payload_buf, &mut table, attempt_id)?;
            write_str(&mut payload_buf, &mut table, direction)?;
            write_str(&mut payload_buf, &mut table, transport)?;
            write_str(&mut payload_buf, &mut table, protocol)?;
            write_str(&mut payload_buf, &mut table, message_type)?;
            payload_buf.extend_from_slice(&total_bytes.to_le_bytes());
            let chunk_count = u32::try_from(chunks.len()).map_err(|_| {
                io::Error::new(io::ErrorKind::InvalidData, "too many stream sidecar chunks")
            })?;
            payload_buf.extend_from_slice(&chunk_count.to_le_bytes());
            for c in chunks {
                payload_buf.extend_from_slice(&c.byte_len.to_le_bytes());
                payload_buf.extend_from_slice(&c.dt_ms.to_le_bytes());
                payload_buf.extend_from_slice(&c.seq_delta.to_le_bytes());
            }
            write_payload_v2(&mut payload_buf, &mut table, payload)?;
            write_str_vec(&mut payload_buf, &mut table, redactions)?;
        }
        StoredFrame::Checkpoint {
            sequence,
            recorded_at,
            run_id,
            model_turn_id,
            attempt_id,
            checkpoint,
        } => {
            payload_buf.push(2);
            payload_buf.extend_from_slice(&sequence.to_le_bytes());
            payload_buf.extend_from_slice(&recorded_at.to_le_bytes());
            write_opt_str(&mut payload_buf, &mut table, run_id)?;
            write_opt_str(&mut payload_buf, &mut table, model_turn_id)?;
            write_opt_str(&mut payload_buf, &mut table, attempt_id)?;
            let raw = serde_json::to_vec(checkpoint)
                .map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e))?;
            write_bytes(&mut payload_buf, &raw)?;
        }
        StoredFrame::ErrorChain {
            sequence,
            recorded_at,
            run_id,
            causes,
        } => {
            payload_buf.push(3);
            payload_buf.extend_from_slice(&sequence.to_le_bytes());
            payload_buf.extend_from_slice(&recorded_at.to_le_bytes());
            write_opt_str(&mut payload_buf, &mut table, run_id)?;
            let raw = serde_json::to_vec(causes)
                .map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e))?;
            write_bytes(&mut payload_buf, &raw)?;
        }
    }

    let mut out = Vec::with_capacity(payload_buf.len() + 64);
    table.write_to(&mut out)?;
    out.extend_from_slice(&payload_buf);
    Ok(out)
}

struct BinaryCursor<'a> {
    data: &'a [u8],
    pos: usize,
}

impl<'a> BinaryCursor<'a> {
    fn new(data: &'a [u8]) -> Self {
        Self { data, pos: 0 }
    }

    fn read_exact(&mut self, n: usize) -> io::Result<&'a [u8]> {
        if self.pos.saturating_add(n) > self.data.len() {
            return Err(io::Error::new(
                io::ErrorKind::UnexpectedEof,
                "truncated v2 binary frame",
            ));
        }
        let slice = &self.data[self.pos..self.pos + n];
        self.pos += n;
        Ok(slice)
    }

    fn read_u8(&mut self) -> io::Result<u8> {
        Ok(self.read_exact(1)?[0])
    }

    fn read_u16(&mut self) -> io::Result<u16> {
        Ok(u16::from_le_bytes(self.read_exact(2)?.try_into().unwrap()))
    }

    fn read_u32(&mut self) -> io::Result<u32> {
        Ok(u32::from_le_bytes(self.read_exact(4)?.try_into().unwrap()))
    }

    fn read_u64(&mut self) -> io::Result<u64> {
        Ok(u64::from_le_bytes(self.read_exact(8)?.try_into().unwrap()))
    }

    fn read_i64(&mut self) -> io::Result<i64> {
        Ok(i64::from_le_bytes(self.read_exact(8)?.try_into().unwrap()))
    }

    fn read_bytes(&mut self) -> io::Result<Vec<u8>> {
        let len = self.read_u32()? as usize;
        Ok(self.read_exact(len)?.to_vec())
    }

    fn read_string_table(&mut self) -> io::Result<Vec<String>> {
        let count = self.read_u16()? as usize;
        let mut table = Vec::with_capacity(count);
        for _ in 0..count {
            let bytes = self.read_bytes()?;
            let s = String::from_utf8(bytes)
                .map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e))?;
            table.push(s);
        }
        Ok(table)
    }

    fn read_str(&mut self, table: &[String]) -> io::Result<String> {
        let idx = self.read_u16()? as usize;
        table
            .get(idx)
            .cloned()
            .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidData, "invalid string table index"))
    }

    fn read_opt_str(&mut self, table: &[String]) -> io::Result<Option<String>> {
        match self.read_u8()? {
            0 => Ok(None),
            1 => Ok(Some(self.read_str(table)?)),
            _ => Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "invalid optional string tag",
            )),
        }
    }

    fn read_str_vec(&mut self, table: &[String]) -> io::Result<Vec<String>> {
        let count = self.read_u16()? as usize;
        let mut out = Vec::with_capacity(count);
        for _ in 0..count {
            out.push(self.read_str(table)?);
        }
        Ok(out)
    }

    fn read_headers(&mut self, table: &[String]) -> io::Result<StoredHeaders> {
        match self.read_u8()? {
            0 => Ok(StoredHeaders::Empty),
            1 => {
                let count = self.read_u16()? as usize;
                let mut pairs = Vec::with_capacity(count);
                for _ in 0..count {
                    let name = self.read_str(table)?;
                    let val = self.read_bytes()?;
                    pairs.push((name, val));
                }
                Ok(StoredHeaders::Pairs(pairs))
            }
            _ => Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "invalid headers tag",
            )),
        }
    }

    fn read_cas_chunks(&mut self, table: &[String]) -> io::Result<Vec<CasChunkRef>> {
        let count = self.read_u32()? as usize;
        let mut chunks = Vec::with_capacity(count);
        for _ in 0..count {
            let digest_hex = self.read_str(table)?;
            let raw_len = self.read_u32()?;
            let codec = self.read_u8()?;
            chunks.push(CasChunkRef {
                digest_hex,
                raw_len,
                codec,
            });
        }
        Ok(chunks)
    }

    fn read_payload(&mut self, table: &[String]) -> io::Result<StoredPayload> {
        match self.read_u8()? {
            0 => {
                let raw = self.read_bytes()?;
                let val: Value = serde_json::from_slice(&raw)
                    .map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e))?;
                Ok(StoredPayload::InlineJson(val))
            }
            1 => {
                let codec = self.read_u8()?;
                let raw_len = self.read_u32()?;
                let encoding = self.read_str(table)?;
                let data = self.read_bytes()?;
                Ok(StoredPayload::InlineBytes {
                    codec,
                    raw_len,
                    encoding,
                    data,
                })
            }
            2 => {
                let raw_len = self.read_u64()?;
                let encoding = self.read_str(table)?;
                let chunks = self.read_cas_chunks(table)?;
                Ok(StoredPayload::CasChunks {
                    raw_len,
                    encoding,
                    chunks,
                })
            }
            3 => {
                let body = match self.read_u8()? {
                    0 => {
                        let codec = self.read_u8()?;
                        let raw_len = self.read_u32()?;
                        let data = self.read_bytes()?;
                        ContentRefBody::Inline {
                            codec,
                            raw_len,
                            data,
                        }
                    }
                    1 => {
                        let raw_len = self.read_u64()?;
                        let chunks = self.read_cas_chunks(table)?;
                        ContentRefBody::CasChunks { raw_len, chunks }
                    }
                    _ => {
                        return Err(io::Error::new(
                            io::ErrorKind::InvalidData,
                            "invalid content ref body tag",
                        ));
                    }
                };
                let encoding = self.read_str(table)?;
                let ref_count = self.read_u32()? as usize;
                let mut refs = Vec::with_capacity(ref_count);
                for _ in 0..ref_count {
                    let digest_hex = self.read_str(table)?;
                    let format = self.read_str(table)?;
                    let raw_len = self.read_u64()? as usize;
                    refs.push(ContentRefMeta {
                        digest_hex,
                        format,
                        raw_len,
                    });
                }
                let embedded_cas_chunks = self.read_cas_chunks(table)?;
                Ok(StoredPayload::ContentRefJson {
                    body,
                    encoding,
                    refs,
                    embedded_cas_chunks,
                })
            }
            _ => Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "invalid payload tag",
            )),
        }
    }
}

fn decode_frame_v2_body(raw: &[u8]) -> io::Result<StoredFrame> {
    let mut c = BinaryCursor::new(raw);
    let table = c.read_string_table()?;
    match c.read_u8()? {
        0 => {
            let sequence = c.read_i64()?;
            let recorded_at = c.read_i64()?;
            let run_id = c.read_opt_str(&table)?;
            let rejection_id = c.read_opt_str(&table)?;
            let model_turn_id = c.read_opt_str(&table)?;
            let attempt_id = c.read_opt_str(&table)?;
            let direction = c.read_str(&table)?;
            let transport = c.read_str(&table)?;
            let protocol = c.read_str(&table)?;
            let message_type = c.read_str(&table)?;
            let status_code = match c.read_u8()? {
                0 => None,
                1 => Some(c.read_u16()?),
                _ => {
                    return Err(io::Error::new(
                        io::ErrorKind::InvalidData,
                        "invalid status_code tag",
                    ));
                }
            };
            let url = c.read_opt_str(&table)?;
            let headers = c.read_headers(&table)?;
            let payload_encoding = c.read_str(&table)?;
            let payload = c.read_payload(&table)?;
            let redactions = c.read_str_vec(&table)?;
            Ok(StoredFrame::Wire {
                sequence,
                recorded_at,
                run_id,
                rejection_id,
                model_turn_id,
                attempt_id,
                direction,
                transport,
                protocol,
                message_type,
                status_code,
                url,
                headers,
                payload_encoding,
                payload,
                redactions,
            })
        }
        1 => {
            let first_sequence = c.read_i64()?;
            let last_sequence = c.read_i64()?;
            let first_byte_at = c.read_i64()?;
            let last_byte_at = c.read_i64()?;
            let run_id = c.read_opt_str(&table)?;
            let rejection_id = c.read_opt_str(&table)?;
            let model_turn_id = c.read_opt_str(&table)?;
            let attempt_id = c.read_opt_str(&table)?;
            let direction = c.read_str(&table)?;
            let transport = c.read_str(&table)?;
            let protocol = c.read_str(&table)?;
            let message_type = c.read_str(&table)?;
            let total_bytes = c.read_u64()?;
            let chunk_count = c.read_u32()? as usize;
            let mut chunks = Vec::with_capacity(chunk_count);
            for _ in 0..chunk_count {
                chunks.push(StreamChunkSidecar {
                    byte_len: c.read_u32()?,
                    dt_ms: c.read_i64()?,
                    seq_delta: c.read_i64()?,
                });
            }
            let payload = c.read_payload(&table)?;
            let redactions = c.read_str_vec(&table)?;
            Ok(StoredFrame::StreamBlock {
                first_sequence,
                last_sequence,
                first_byte_at,
                last_byte_at,
                run_id,
                rejection_id,
                model_turn_id,
                attempt_id,
                direction,
                transport,
                protocol,
                message_type,
                total_bytes,
                chunks,
                payload,
                redactions,
            })
        }
        2 => {
            let sequence = c.read_i64()?;
            let recorded_at = c.read_i64()?;
            let run_id = c.read_opt_str(&table)?;
            let model_turn_id = c.read_opt_str(&table)?;
            let attempt_id = c.read_opt_str(&table)?;
            let raw_cp = c.read_bytes()?;
            let checkpoint: DecisionCheckpoint = serde_json::from_slice(&raw_cp)
                .map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e))?;
            Ok(StoredFrame::Checkpoint {
                sequence,
                recorded_at,
                run_id,
                model_turn_id,
                attempt_id,
                checkpoint,
            })
        }
        3 => {
            let sequence = c.read_i64()?;
            let recorded_at = c.read_i64()?;
            let run_id = c.read_opt_str(&table)?;
            let raw_causes = c.read_bytes()?;
            let causes: Vec<ErrorCause> = serde_json::from_slice(&raw_causes)
                .map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e))?;
            Ok(StoredFrame::ErrorChain {
                sequence,
                recorded_at,
                run_id,
                causes,
            })
        }
        _ => Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "invalid v2 frame kind",
        )),
    }
}

/// 帧编码：
/// `[magic: 2B ("SF")][version: 1B (2)][codec: 1B (0=Raw, 1=Zstd)][raw_len: 4B LE][stored_len: 4B LE][trace_id_len: 2B LE][trace_id][body]`
///
/// v2 body 为紧凑二进制编码（段内字符串表 + 定长标量 + 原始字节载荷直写），再经外层可选 Zstd 压缩。
pub fn encode_binary_frame(trace_id: &str, frame: &StoredFrame) -> io::Result<Vec<u8>> {
    let raw = encode_frame_v2_body(frame)?;
    let (codec, body) = compress_chunk(&raw, false);
    let trace_bytes = trace_id.as_bytes();
    let trace_len = u16::try_from(trace_bytes.len())
        .map_err(|_| io::Error::new(io::ErrorKind::InvalidInput, "trace_id too long"))?;
    let raw_len = u32::try_from(raw.len())
        .map_err(|_| io::Error::new(io::ErrorKind::InvalidInput, "frame too large"))?;
    let stored_len = u32::try_from(body.len())
        .map_err(|_| io::Error::new(io::ErrorKind::InvalidInput, "encoded frame too large"))?;

    let mut out = Vec::with_capacity(14 + trace_bytes.len() + body.len());
    out.extend_from_slice(&FRAME_MAGIC);
    out.push(FRAME_VERSION);
    out.push(codec as u8);
    out.extend_from_slice(&raw_len.to_le_bytes());
    out.extend_from_slice(&stored_len.to_le_bytes());
    out.extend_from_slice(&trace_len.to_le_bytes());
    out.extend_from_slice(trace_bytes);
    out.extend_from_slice(&body);
    Ok(out)
}

/// 从字节流读取单帧，返回 `(trace_id, StoredFrame)`；EOF 返回 `Ok(None)`。
/// 同时兼容 v2 紧凑二进制帧与历史 v1 JSON 帧。
pub fn decode_binary_frame<R: Read>(reader: &mut R) -> io::Result<Option<(String, StoredFrame)>> {
    let mut header = [0u8; 14];
    match reader.read_exact(&mut header) {
        Ok(()) => {}
        Err(e) if e.kind() == io::ErrorKind::UnexpectedEof => return Ok(None),
        Err(e) => return Err(e),
    }
    if header[0..2] != FRAME_MAGIC {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "invalid flight recorder frame magic",
        ));
    }
    let version = header[2];
    if version != FRAME_VERSION && version != FRAME_VERSION_V1 {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "unsupported flight recorder frame version",
        ));
    }
    let codec = ChunkCodec::from_byte(header[3])
        .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidData, "invalid frame codec"))?;
    let raw_len = u32::from_le_bytes(header[4..8].try_into().unwrap()) as usize;
    let stored_len = u32::from_le_bytes(header[8..12].try_into().unwrap()) as usize;
    let trace_len = u16::from_le_bytes(header[12..14].try_into().unwrap()) as usize;

    let mut trace_buf = vec![0u8; trace_len];
    reader.read_exact(&mut trace_buf)?;
    let trace_id =
        String::from_utf8(trace_buf).map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e))?;

    let mut body = vec![0u8; stored_len];
    reader.read_exact(&mut body)?;
    let raw = decompress_chunk(codec, &body, raw_len)?;
    let frame = if version == FRAME_VERSION {
        decode_frame_v2_body(&raw)?
    } else {
        serde_json::from_slice(&raw).map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e))?
    };
    Ok(Some((trace_id, frame)))
}

// ---------------------------------------------------------------------------
// JSON 结构化去重：Content Store 摘要回指 + Artifact 复用 + 内嵌 Base64 直存 CAS
// ---------------------------------------------------------------------------

/// 结构化 JSON 替换结果。
pub struct JsonSubstitutionResult {
    pub skeleton_bytes: Vec<u8>,
    pub content_refs: Vec<ContentRefMeta>,
    pub embedded_cas_chunks: Vec<CasChunkRef>,
    pub changed: bool,
}

#[derive(Clone, Copy)]
pub(super) struct ContentLookup<'a> {
    pub digests: &'a HashSet<ContentDigest>,
    pub artifacts: &'a HashMap<[u8; 32], String>,
    /// 仅文本为 0，格式未知为 usize::MAX；长度只用于排除不可能命中的子树。
    pub max_json_bytes: usize,
}

struct JsonCandidate {
    bytes: Vec<u8>,
    limit: usize,
}

impl io::Write for JsonCandidate {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        if buf.len() > self.limit - self.bytes.len() {
            return Err(io::ErrorKind::FileTooLarge.into());
        }
        self.bytes.extend_from_slice(buf);
        Ok(buf.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

/// 尝试在合法 JSON 中执行三类结构化去重：
/// 1. 长度 `>= 512B` 且命中 `known_digests`（数据库 Content Store 摘要集合）的文本或 JSON 子树 → `$stravia_content_ref`；
/// 2. 命中已登记 `known_artifacts`（`sha256 -> stravia-artifact://...`）的大内联字段 → `$stravia_artifact_ref`；
/// 3. 长度 `>= 4 KiB` 的内嵌高熵 Base64 媒体字符串（含 `data:...;base64,...` data URI）→ 通过 `store_raw_cas`
///    跳过 Zstd 直存本地 CAS 并替换为 `$stravia_cas_ref`（导出时透明还原原始字符串）。
///
/// 若 `raw` 不是合法 JSON（如损坏报文、二进制或流式片段），返回 `Ok(None)` 以退回原始字节 CAS，
/// 保证极端协议 Bug 的 100% 逐字节保真。
pub fn substitute_json_refs_and_media<F>(
    raw: &[u8],
    known_digests: &HashSet<ContentDigest>,
    known_artifacts: &HashMap<[u8; 32], String>,
    store_raw_cas: &mut F,
) -> io::Result<Option<JsonSubstitutionResult>>
where
    F: FnMut(&[u8]) -> io::Result<CasChunkRef>,
{
    substitute_with_lookup(
        raw,
        ContentLookup {
            digests: known_digests,
            artifacts: known_artifacts,
            max_json_bytes: usize::MAX,
        },
        store_raw_cas,
    )
}

pub(super) fn substitute_with_lookup<F>(
    raw: &[u8],
    lookup: ContentLookup<'_>,
    store_raw_cas: &mut F,
) -> io::Result<Option<JsonSubstitutionResult>>
where
    F: FnMut(&[u8]) -> io::Result<CasChunkRef>,
{
    if raw.len() < CONTENT_REF_MIN_BYTES {
        return Ok(None);
    }
    let Ok(mut value) = serde_json::from_slice::<Value>(raw) else {
        return Ok(None);
    };
    let mut content_refs = Vec::new();
    let mut embedded_cas_chunks = Vec::new();
    let mut artifact_hits = 0usize;
    substitute_value_inner(
        &mut value,
        lookup,
        &mut JsonCandidate {
            bytes: Vec::new(),
            limit: lookup.max_json_bytes,
        },
        &mut content_refs,
        &mut embedded_cas_chunks,
        &mut artifact_hits,
        store_raw_cas,
        0,
    )?;
    if content_refs.is_empty() && embedded_cas_chunks.is_empty() && artifact_hits == 0 {
        return Ok(None);
    }
    let Ok(skeleton_bytes) = serde_json::to_vec(&value) else {
        return Ok(None);
    };
    Ok(Some(JsonSubstitutionResult {
        skeleton_bytes,
        content_refs,
        embedded_cas_chunks,
        changed: true,
    }))
}

/// 仅测试用的 Content Store 摘要回指简化入口。
#[cfg(test)]
pub fn substitute_known_content_refs(
    raw: &[u8],
    known_digests: &HashSet<ContentDigest>,
) -> Option<(Vec<u8>, Vec<ContentRefMeta>)> {
    if known_digests.is_empty() {
        return None;
    }
    let res = substitute_json_refs_and_media(raw, known_digests, &HashMap::new(), &mut |_| {
        Err(io::Error::other("unexpected cas store"))
    })
    .ok()??;
    if res.content_refs.is_empty() {
        return None;
    }
    Some((res.skeleton_bytes, res.content_refs))
}

fn is_embedded_base64_media_string(text: &str) -> bool {
    if text.len() < EMBEDDED_BASE64_MIN_BYTES {
        return false;
    }
    if let Some(rest) = text.strip_prefix("data:")
        && let Some((meta, body)) = rest.split_once(',')
        && meta.contains(";base64")
        && body.len() >= EMBEDDED_BASE64_MIN_BYTES / 2
    {
        return true;
    }
    is_high_entropy_base64(text.as_bytes())
}

#[allow(clippy::too_many_arguments)]
fn substitute_value_inner<F>(
    value: &mut Value,
    lookup: ContentLookup<'_>,
    candidate: &mut JsonCandidate,
    refs: &mut Vec<ContentRefMeta>,
    embedded_cas: &mut Vec<CasChunkRef>,
    artifact_hits: &mut usize,
    store_raw_cas: &mut F,
    depth: usize,
) -> io::Result<()>
where
    F: FnMut(&[u8]) -> io::Result<CasChunkRef>,
{
    if depth > 48 {
        return Ok(());
    }
    // 父节点优先；本层超出已登记正文上限时仍递归查找子节点、文本和媒体。
    if candidate.limit >= CONTENT_REF_MIN_BYTES
        && !lookup.digests.is_empty()
        && match value {
            Value::Object(map) => {
                !map.contains_key(CONTENT_REF_KEY)
                    && !map.contains_key(CAS_REF_KEY)
                    && !map.contains_key(ARTIFACT_REF_KEY)
            }
            Value::Array(_) => true,
            _ => false,
        }
    {
        candidate.bytes.clear();
        if serde_json::to_writer(&mut *candidate, &*value).is_ok()
            && candidate.bytes.len() >= CONTENT_REF_MIN_BYTES
        {
            let compact = &candidate.bytes;
            let digest = content_digest(ContentFormat::Json, compact);
            if lookup.digests.contains(&digest) {
                let digest_hex = crate::interaction_observation::hex(&digest);
                let preview: String = String::from_utf8_lossy(compact)
                    .chars()
                    .take(CONTENT_REF_PREVIEW_CHARS)
                    .collect();
                let raw_len = compact.len();
                refs.push(ContentRefMeta {
                    digest_hex: digest_hex.clone(),
                    format: "json".to_owned(),
                    raw_len,
                });
                *value = serde_json::json!({
                    CONTENT_REF_KEY: {
                        "digest": digest_hex,
                        "format": "json",
                        "raw_len": raw_len,
                        "preview": preview,
                    }
                });
                return Ok(());
            }
        }
    }
    match value {
        Value::String(text) => {
            if text.len() >= CONTENT_REF_MIN_BYTES {
                // 1. 优先命中数据库 Content Store 摘要回指
                if !lookup.digests.is_empty() || !lookup.artifacts.is_empty() {
                    let digest = content_digest(ContentFormat::Text, text.as_bytes());
                    if lookup.digests.contains(&digest) {
                        let digest_hex = crate::interaction_observation::hex(&digest);
                        let preview: String =
                            text.chars().take(CONTENT_REF_PREVIEW_CHARS).collect();
                        let raw_len = text.len();
                        refs.push(ContentRefMeta {
                            digest_hex: digest_hex.clone(),
                            format: "text".to_owned(),
                            raw_len,
                        });
                        *value = serde_json::json!({
                            CONTENT_REF_KEY: {
                                "digest": digest_hex,
                                "format": "text",
                                "raw_len": raw_len,
                                "preview": preview,
                            }
                        });
                        return Ok(());
                    }
                    // 2. Artifact 与正文使用同一文本摘要。
                    if let Some(artifact_ref) = lookup.artifacts.get(&digest) {
                        *artifact_hits += 1;
                        let raw_len = text.len();
                        *value = serde_json::json!({
                            ARTIFACT_REF_KEY: {
                                "reference": artifact_ref,
                                "raw_len": raw_len,
                            }
                        });
                        return Ok(());
                    }
                }
                // 3. 内嵌高熵 Base64 媒体字段：跳过 Zstd 直存本地 CAS
                if is_embedded_base64_media_string(text) {
                    let chunk = store_raw_cas(text.as_bytes())?;
                    let raw_len = text.len();
                    let digest_hex = chunk.digest_hex.clone();
                    let codec = chunk.codec;
                    embedded_cas.push(chunk);
                    *value = serde_json::json!({
                        CAS_REF_KEY: {
                            "digest": digest_hex,
                            "raw_len": raw_len,
                            "codec": codec,
                        }
                    });
                }
            }
        }
        Value::Object(map) => {
            for child in map.values_mut() {
                substitute_value_inner(
                    child,
                    lookup,
                    candidate,
                    refs,
                    embedded_cas,
                    artifact_hits,
                    store_raw_cas,
                    depth + 1,
                )?;
            }
        }
        Value::Array(items) => {
            for item in items {
                substitute_value_inner(
                    item,
                    lookup,
                    candidate,
                    refs,
                    embedded_cas,
                    artifact_hits,
                    store_raw_cas,
                    depth + 1,
                )?;
            }
        }
        _ => {}
    }
    Ok(())
}

/// 导出或固化回填时，将 JSON 中的所有 `$stravia_content_ref` 与 `$stravia_cas_ref` 透明还原为原始内容。
pub fn restore_content_refs_and_cas<F, C>(
    value: &mut Value,
    content_resolver: &mut F,
    cas_resolver: &mut C,
) -> io::Result<()>
where
    F: FnMut(&str, ContentFormat) -> io::Result<Option<Vec<u8>>>,
    C: FnMut(&str) -> io::Result<Option<Vec<u8>>>,
{
    restore_value(value, content_resolver, cas_resolver, 0)
}

/// 仅回填 `$stravia_content_ref`（不展开本地 CAS 内嵌媒体）。
pub fn restore_content_refs<F>(value: &mut Value, resolver: &mut F) -> io::Result<()>
where
    F: FnMut(&str, ContentFormat) -> io::Result<Option<Vec<u8>>>,
{
    restore_value(value, resolver, &mut |_| Ok(None), 0)
}

fn restore_value<F, C>(
    value: &mut Value,
    resolver: &mut F,
    cas_resolver: &mut C,
    depth: usize,
) -> io::Result<()>
where
    F: FnMut(&str, ContentFormat) -> io::Result<Option<Vec<u8>>>,
    C: FnMut(&str) -> io::Result<Option<Vec<u8>>>,
{
    if depth > 48 {
        return Ok(());
    }
    match value {
        Value::Object(map) => {
            if map.len() == 1
                && let Some(Value::Object(ref_obj)) = map.get(CONTENT_REF_KEY)
                && let Some(digest_hex) = ref_obj.get("digest").and_then(Value::as_str)
                && let Some(format_str) = ref_obj.get("format").and_then(Value::as_str)
            {
                let format = match format_str {
                    "text" => ContentFormat::Text,
                    "json" => ContentFormat::Json,
                    _ => return Ok(()),
                };
                if let Some(raw) = resolver(digest_hex, format)? {
                    match format {
                        ContentFormat::Text => {
                            let text = String::from_utf8(raw)
                                .map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e))?;
                            *value = Value::String(text);
                        }
                        ContentFormat::Json => {
                            let parsed: Value = serde_json::from_slice(&raw)
                                .map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e))?;
                            *value = parsed;
                        }
                    }
                }
                return Ok(());
            }
            if map.len() == 1
                && let Some(Value::Object(cas_obj)) = map.get(CAS_REF_KEY)
                && let Some(digest_hex) = cas_obj.get("digest").and_then(Value::as_str)
            {
                if let Some(raw) = cas_resolver(digest_hex)? {
                    let text = String::from_utf8(raw)
                        .map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e))?;
                    *value = Value::String(text);
                }
                return Ok(());
            }
            for child in map.values_mut() {
                restore_value(child, resolver, cas_resolver, depth + 1)?;
            }
        }
        Value::Array(items) => {
            for item in items {
                restore_value(item, resolver, cas_resolver, depth + 1)?;
            }
        }
        _ => {}
    }
    Ok(())
}

/// 流式 Chunk 归并键：同一 `(trace_id, direction, attempt_id, message_type)` 连续到达的流片段归入同一 `StreamBlock`。
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct StreamCoalesceKey {
    pub trace_id: String,
    pub direction: String,
    pub attempt_id: Option<String>,
    pub message_type: String,
}

pub struct PendingStreamBlock {
    pub key: StreamCoalesceKey,
    pub first_sequence: i64,
    pub last_sequence: i64,
    pub first_byte_at: i64,
    pub last_byte_at: i64,
    pub run_id: Option<String>,
    pub rejection_id: Option<String>,
    pub model_turn_id: Option<String>,
    pub transport: String,
    pub protocol: String,
    pub buffer: Vec<u8>,
    pub chunks: Vec<StreamChunkSidecar>,
    pub redactions: BTreeSet<String>,
}

/// 后台编码线程持有的流式 Chunk 归并器。
#[derive(Default)]
pub struct StreamCoalescer {
    pending: HashMap<StreamCoalesceKey, PendingStreamBlock>,
}

impl StreamCoalescer {
    /// 判断是否为适合流归并的 HTTP/SSE body chunk（原始字节流片段，不含头或状态码）。
    pub fn is_coalesceable(event: &RawTraceEvent) -> bool {
        matches!(
            event,
            RawTraceEvent::Wire {
                message_type,
                status_code: None,
                url: None,
                headers: WireHeaders::Empty,
                payload: WirePayload::Bytes(_),
                ..
            } if matches!(message_type.as_str(), "body_chunk" | "sse_chunk" | "stream_chunk")
        )
    }

    /// 吸收一个流式 chunk；如果该槽位达到内存/条数上限则吐出待落盘的 `PendingStreamBlock`。
    pub fn push(&mut self, trace_id: &str, event: RawTraceEvent) -> Option<PendingStreamBlock> {
        let RawTraceEvent::Wire {
            sequence,
            recorded_at,
            run_id,
            rejection_id,
            model_turn_id,
            attempt_id,
            direction,
            transport,
            protocol,
            message_type,
            payload: WirePayload::Bytes(bytes),
            redactions,
            ..
        } = event
        else {
            return None;
        };
        let key = StreamCoalesceKey {
            trace_id: trace_id.to_owned(),
            direction,
            attempt_id,
            message_type,
        };
        let mut flushed = None;
        if let Some(existing) = self.pending.get(&key)
            && (existing.buffer.len().saturating_add(bytes.len()) > STREAM_COALESCE_MAX_BYTES
                || existing.chunks.len() >= STREAM_COALESCE_MAX_CHUNKS)
        {
            flushed = self.pending.remove(&key);
        }
        let entry = self
            .pending
            .entry(key.clone())
            .or_insert_with(|| PendingStreamBlock {
                key,
                first_sequence: sequence,
                last_sequence: sequence,
                first_byte_at: recorded_at,
                last_byte_at: recorded_at,
                run_id,
                rejection_id,
                model_turn_id,
                transport,
                protocol,
                buffer: Vec::with_capacity(bytes.len().max(4096)),
                chunks: Vec::new(),
                redactions: BTreeSet::new(),
            });
        let dt_ms = recorded_at.saturating_sub(entry.last_byte_at);
        let seq_delta = sequence.saturating_sub(entry.last_sequence);
        entry.last_byte_at = recorded_at;
        entry.last_sequence = sequence;
        entry.buffer.extend_from_slice(&bytes);
        entry.chunks.push(StreamChunkSidecar {
            byte_len: bytes.len() as u32,
            dt_ms,
            seq_delta,
        });
        for r in redactions {
            entry.redactions.insert(r);
        }
        flushed
    }

    /// 刷出指定 `trace_id` 的所有在途归并块。
    pub fn drain_trace(&mut self, trace_id: &str) -> Vec<PendingStreamBlock> {
        let keys: Vec<_> = self
            .pending
            .keys()
            .filter(|k| k.trace_id == trace_id)
            .cloned()
            .collect();
        let mut out = Vec::with_capacity(keys.len());
        for key in keys {
            if let Some(block) = self.pending.remove(&key) {
                out.push(block);
            }
        }
        out
    }

    /// 刷出全部在途归并块（如桶轮转或关闭时）。
    pub fn drain_all(&mut self) -> Vec<PendingStreamBlock> {
        self.pending.drain().map(|(_, block)| block).collect()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn content_ref_substitution_replaces_known_large_slots_and_restores_losslessly() {
        let big_prompt = "You are a helpful coding assistant. ".repeat(30); // > 512B
        let big_digest = content_digest(ContentFormat::Text, big_prompt.as_bytes());
        let big_digest_hex = crate::interaction_observation::hex(&big_digest);
        let known = HashSet::from([big_digest]);

        let body = serde_json::json!({
            "model": "gpt-5",
            "messages": [
                { "role": "system", "content": big_prompt },
                { "role": "user", "content": "hi" }
            ]
        });
        let raw = serde_json::to_vec(&body).unwrap();
        let (substituted, refs) = substitute_known_content_refs(&raw, &known).unwrap();
        assert_eq!(refs.len(), 1);
        assert_eq!(refs[0].digest_hex, big_digest_hex);
        assert!(substituted.len() < raw.len() / 2);

        let mut restored: Value = serde_json::from_slice(&substituted).unwrap();
        restore_content_refs(&mut restored, &mut |digest, format| {
            if digest == big_digest_hex && format == ContentFormat::Text {
                Ok(Some(big_prompt.as_bytes().to_vec()))
            } else {
                Ok(None)
            }
        })
        .unwrap();
        assert_eq!(restored, body);
    }

    #[test]
    fn mixed_refs_prefer_json_parents_and_text_over_artifacts() {
        let text = "引号\"换行\n".repeat(128);
        let artifact = "attachment".repeat(60);
        let nested = serde_json::json!([{"content": text}]);
        let json = serde_json::to_vec(&nested).unwrap();
        let json_digest = content_digest(ContentFormat::Json, &json);
        let text_digest = content_digest(ContentFormat::Text, text.as_bytes());
        let artifact_digest = content_digest(ContentFormat::Text, artifact.as_bytes());
        let raw = serde_json::to_vec(&serde_json::json!([nested, text, artifact])).unwrap();
        let digests = HashSet::from([json_digest, text_digest]);
        let artifacts = HashMap::from([
            (text_digest, "stravia-artifact://other".to_owned()),
            (artifact_digest, "stravia-artifact://file".to_owned()),
        ]);
        let sub = substitute_json_refs_and_media(&raw, &digests, &artifacts, &mut |_| {
            Err(io::Error::other("unexpected media"))
        })
        .unwrap()
        .unwrap();
        let skeleton: Value = serde_json::from_slice(&sub.skeleton_bytes).unwrap();
        assert_eq!(skeleton[0][CONTENT_REF_KEY]["format"], "json");
        assert_eq!(skeleton[1][CONTENT_REF_KEY]["format"], "text");
        assert_eq!(
            skeleton[2][ARTIFACT_REF_KEY]["reference"],
            "stravia-artifact://file"
        );
    }

    #[test]
    fn embedded_base64_data_uri_stores_directly_to_cas_and_restores_losslessly() {
        use base64::Engine as _;
        let mut raw_img = vec![0u8; 6 * 1024];
        for (i, b) in raw_img.iter_mut().enumerate() {
            *b = ((i.wrapping_mul(251) ^ (i >> 3).wrapping_mul(173)) & 0xff) as u8;
        }
        let data_uri = format!(
            "data:image/png;base64,{}",
            base64::engine::general_purpose::STANDARD.encode(&raw_img)
        );
        let body = serde_json::json!({
            "model": "gpt-5",
            "messages": [
                {
                    "role": "user",
                    "content": [{ "type": "image_url", "image_url": { "url": data_uri } }]
                }
            ]
        });
        let raw = serde_json::to_vec(&body).unwrap();
        let mut cas_store: HashMap<String, Vec<u8>> = HashMap::new();
        let sub =
            substitute_json_refs_and_media(&raw, &HashSet::new(), &HashMap::new(), &mut |slice| {
                let digest = crate::interaction_observation::hex(&content_digest(
                    ContentFormat::Text,
                    slice,
                ));
                cas_store.insert(digest.clone(), slice.to_vec());
                Ok(CasChunkRef {
                    digest_hex: digest,
                    raw_len: slice.len() as u32,
                    codec: ChunkCodec::Raw as u8,
                })
            })
            .unwrap()
            .expect("embedded base64 must be substituted");
        assert_eq!(sub.embedded_cas_chunks.len(), 1);
        assert_eq!(sub.embedded_cas_chunks[0].codec, ChunkCodec::Raw as u8);
        assert!(sub.skeleton_bytes.len() < 512);

        let mut restored: Value = serde_json::from_slice(&sub.skeleton_bytes).unwrap();
        restore_content_refs_and_cas(&mut restored, &mut |_, _| Ok(None), &mut |digest| {
            Ok(cas_store.get(digest).cloned())
        })
        .unwrap();
        assert_eq!(restored, body);
    }

    #[test]
    fn invalid_json_skips_content_ref_substitution_for_byte_fidelity() {
        let big_digest = content_digest(ContentFormat::Text, b"x");
        let known = HashSet::from([big_digest]);
        let broken = format!("{{\"broken\": \"{}\"", "a".repeat(600));
        assert!(substitute_known_content_refs(broken.as_bytes(), &known).is_none());
    }

    #[test]
    fn binary_frame_v2_uses_string_table_and_round_trips_all_variants() {
        let wire = StoredFrame::Wire {
            sequence: 42,
            recorded_at: 1_700_000_001_000,
            run_id: Some("run-1".into()),
            rejection_id: None,
            model_turn_id: Some("turn-1".into()),
            attempt_id: Some("att-1".into()),
            direction: "client_to_platform".into(),
            transport: "http".into(),
            protocol: "openai_compatible".into(),
            message_type: "request_head".into(),
            status_code: Some(200),
            url: Some("https://api.example.com/v1/responses".into()),
            headers: StoredHeaders::Pairs(vec![
                ("content-type".into(), b"application/json".to_vec()),
                ("x-opaque".into(), vec![0xff, 0x00, 0x42]),
            ]),
            payload_encoding: "json".into(),
            payload: StoredPayload::InlineBytes {
                codec: ChunkCodec::Raw as u8,
                raw_len: 4,
                encoding: "utf8".into(),
                data: b"{}\n\0".to_vec(),
            },
            redactions: vec!["credential_header".into()],
        };
        let encoded = encode_binary_frame("trace-v2", &wire).unwrap();
        assert_eq!(encoded[2], FRAME_VERSION);
        let mut cursor = std::io::Cursor::new(encoded);
        let (tid, decoded) = decode_binary_frame(&mut cursor).unwrap().unwrap();
        assert_eq!(tid, "trace-v2");
        assert_eq!(decoded.sequence(), 42);
        match decoded {
            StoredFrame::Wire {
                headers,
                status_code,
                url,
                payload,
                ..
            } => {
                assert_eq!(status_code, Some(200));
                assert_eq!(url.as_deref(), Some("https://api.example.com/v1/responses"));
                let exported = headers.to_export_value();
                assert_eq!(exported["content-type"], "application/json");
                assert_eq!(exported["x-opaque"]["encoding"], "base64");
                assert!(
                    matches!(payload, StoredPayload::InlineBytes { data, .. } if data == b"{}\n\0")
                );
            }
            _ => panic!("expected Wire frame"),
        }
    }

    #[test]
    fn binary_frame_round_trips_and_stream_coalescer_preserves_chunk_boundaries() {
        let mut coalescer = StreamCoalescer::default();
        for i in 0..5 {
            let chunk = format!("data: {{\"delta\":{i}}}\n\n");
            let event = RawTraceEvent::Wire {
                sequence: i + 1,
                recorded_at: 1000 + i * 10,
                run_id: Some("run-1".into()),
                rejection_id: None,
                model_turn_id: Some("turn-1".into()),
                attempt_id: Some("att-1".into()),
                direction: "upstream_to_platform".into(),
                transport: "http".into(),
                protocol: "openai_compatible".into(),
                message_type: "body_chunk".into(),
                status_code: None,
                url: None,
                headers: WireHeaders::Empty,
                payload_encoding: "json",
                payload: WirePayload::Bytes(Bytes::from(chunk)),
                redactions: Vec::new(),
            };
            assert!(StreamCoalescer::is_coalesceable(&event));
            assert!(coalescer.push("trace-1", event).is_none());
        }
        let blocks = coalescer.drain_trace("trace-1");
        assert_eq!(blocks.len(), 1);
        let b = &blocks[0];
        assert_eq!(b.chunks.len(), 5);
        assert_eq!(b.first_byte_at, 1000);
        assert_eq!(b.last_byte_at, 1040);

        let (codec, compressed) = compress_chunk(&b.buffer, false);
        let frame = StoredFrame::StreamBlock {
            first_sequence: b.first_sequence,
            last_sequence: b.last_sequence,
            first_byte_at: b.first_byte_at,
            last_byte_at: b.last_byte_at,
            run_id: b.run_id.clone(),
            rejection_id: None,
            model_turn_id: b.model_turn_id.clone(),
            attempt_id: b.key.attempt_id.clone(),
            direction: b.key.direction.clone(),
            transport: b.transport.clone(),
            protocol: b.protocol.clone(),
            message_type: b.key.message_type.clone(),
            total_bytes: b.buffer.len() as u64,
            chunks: b.chunks.clone(),
            payload: StoredPayload::InlineBytes {
                codec: codec as u8,
                raw_len: b.buffer.len() as u32,
                encoding: "utf8".into(),
                data: compressed,
            },
            redactions: Vec::new(),
        };

        let encoded = encode_binary_frame("trace-1", &frame).unwrap();
        let mut cursor = std::io::Cursor::new(encoded);
        let (tid, decoded) = decode_binary_frame(&mut cursor).unwrap().unwrap();
        assert_eq!(tid, "trace-1");
        assert_eq!(decoded.sequence(), 1);
        assert_eq!(decoded.max_sequence(), 5);
    }
}
