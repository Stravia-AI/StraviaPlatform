//! 紧凑二进制帧编解码、流式 Chunk 归并（StreamBlock）与数据库 Content Store 摘要回指替换。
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
use super::fastcdc::{ChunkCodec, compress_chunk, decompress_chunk};
use super::redaction::{
    RedactionMode, redact_oauth_body_bytes, redact_oauth_json_value, redact_oauth_url,
};

/// 二进制帧魔数与版本号。
pub(crate) const FRAME_MAGIC: [u8; 2] = *b"SF";
pub(crate) const FRAME_VERSION: u8 = 1;

/// 触发数据库 `Content Store` 摘要回指替换的最小文本/JSON 块字节数（512 B）。
pub(crate) const CONTENT_REF_MIN_BYTES: usize = 512;
/// 摘要回指占位符中保留的短前缀预览最大字符数。
const CONTENT_REF_PREVIEW_CHARS: usize = 64;
/// 流式 Chunk 归并单块上限（256 KiB），保证后台内存有界。
pub(crate) const STREAM_COALESCE_MAX_BYTES: usize = 256 * 1024;
/// 归并槽位中单块最多聚合的 chunk 条数。
const STREAM_COALESCE_MAX_CHUNKS: usize = 4096;

/// JSON 帧中的数据库正文回指哨兵键名。
pub(crate) const CONTENT_REF_KEY: &str = "$stravia_content_ref";

/// 热路径紧凑 HTTP Header 表示：优先零 Value 树的字节对，同时兼容既有 JSON 形态调用方。
#[derive(Debug, Clone)]
pub(crate) enum WireHeaders {
    Empty,
    Pairs(Vec<(String, Vec<u8>)>),
    Json(Value),
}

impl WireHeaders {
    /// 入队前原地执行凭据头脱敏。返回是否发生脱敏。
    pub(crate) fn redact_in_place(&mut self, mode: RedactionMode) -> bool {
        match self {
            Self::Empty => false,
            Self::Pairs(pairs) => super::redaction::redact_header_pairs_with_mode(pairs, mode),
            Self::Json(value) => super::redaction::redact_headers_json_with_mode(value, mode),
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

/// 序列化落盘用的 Header 表示（保留原始字节序）。
#[derive(Debug, Clone, Serialize, Deserialize)]
pub(crate) enum StoredHeaders {
    Empty,
    Pairs(Vec<(String, Vec<u8>)>),
    Json(Value),
}

impl From<WireHeaders> for StoredHeaders {
    fn from(headers: WireHeaders) -> Self {
        match headers {
            WireHeaders::Empty => Self::Empty,
            WireHeaders::Pairs(pairs) => Self::Pairs(pairs),
            WireHeaders::Json(value) => Self::Json(value),
        }
    }
}

impl StoredHeaders {
    pub(crate) fn to_export_value(&self) -> Value {
        match self {
            Self::Empty => Value::Object(serde_json::Map::new()),
            Self::Pairs(pairs) => header_pairs_to_export_value(pairs),
            Self::Json(value) => value.clone(),
        }
    }
}

/// 热路径零序列化传递到后台写入线程的轻量事件。
#[derive(Debug, Clone)]
pub(crate) enum RawTraceEvent {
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
    pub(crate) fn fast_payload_len(&self) -> usize {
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
    pub(crate) fn redact_before_queue(&mut self, mode: RedactionMode) {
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
        if headers.redact_in_place(mode) {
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

    pub(crate) fn set_sequence(&mut self, seq: i64) {
        match self {
            Self::Wire { sequence, .. }
            | Self::Checkpoint { sequence, .. }
            | Self::ErrorChain { sequence, .. } => *sequence = seq,
        }
    }

    pub(crate) fn sequence(&self) -> i64 {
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
pub(crate) struct CasChunkRef {
    pub digest_hex: String,
    pub raw_len: u32,
    pub codec: u8,
}

/// 数据库 `Content Store` 正文回指元数据。
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub(crate) struct ContentRefMeta {
    pub digest_hex: String,
    /// `"text"` 或 `"json"`
    pub format: String,
    pub raw_len: usize,
}

/// 帧内载荷的落盘表示。
#[derive(Debug, Clone, Serialize, Deserialize)]
pub(crate) enum StoredPayload {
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
    /// 合法 JSON 中命中数据库 `Content Store` 的大文本/JSON 槽位已替换为 `$stravia_content_ref` 占位。
    ContentRefJson {
        codec: u8,
        raw_len: u32,
        #[serde(default = "default_json_bytes_encoding")]
        encoding: String,
        data: Vec<u8>,
        refs: Vec<ContentRefMeta>,
    },
}

fn default_json_bytes_encoding() -> String {
    "json_bytes".to_owned()
}

/// 单个流式归并 Chunk 的轻量时序/边界边车项（delta 编码）。
#[derive(Debug, Clone, Serialize, Deserialize)]
pub(crate) struct StreamChunkSidecar {
    pub byte_len: u32,
    pub dt_ms: i64,
    pub seq_delta: i64,
}

/// 磁盘上存储的紧凑帧枚举（使用 `zstd(level=1)` 压缩或二进制打包，无明文 JSONL 二次转义）。
#[derive(Debug, Clone, Serialize, Deserialize)]
pub(crate) enum StoredFrame {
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
    pub(crate) fn sequence(&self) -> i64 {
        match self {
            Self::Wire { sequence, .. }
            | Self::Checkpoint { sequence, .. }
            | Self::ErrorChain { sequence, .. } => *sequence,
            Self::StreamBlock { first_sequence, .. } => *first_sequence,
        }
    }

    pub(crate) fn max_sequence(&self) -> i64 {
        match self {
            Self::Wire { sequence, .. }
            | Self::Checkpoint { sequence, .. }
            | Self::ErrorChain { sequence, .. } => *sequence,
            Self::StreamBlock { last_sequence, .. } => *last_sequence,
        }
    }

    pub(crate) fn cas_digests(&self, out: &mut BTreeSet<String>) {
        let payload = match self {
            Self::Wire { payload, .. } | Self::StreamBlock { payload, .. } => payload,
            Self::Checkpoint { .. } | Self::ErrorChain { .. } => return,
        };
        if let StoredPayload::CasChunks { chunks, .. } = payload {
            for chunk in chunks {
                out.insert(chunk.digest_hex.clone());
            }
        }
    }

    pub(crate) fn content_refs(&self) -> &[ContentRefMeta] {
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

/// 帧编码：
/// `[magic: 2B ("SF")][version: 1B (1)][codec: 1B (0=Raw, 1=Zstd)][raw_len: 4B LE][stored_len: 4B LE][trace_id_len: 2B LE][trace_id][body]`
pub(crate) fn encode_binary_frame(trace_id: &str, frame: &StoredFrame) -> io::Result<Vec<u8>> {
    let raw =
        serde_json::to_vec(frame).map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e))?;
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
pub(crate) fn decode_binary_frame<R: Read>(
    reader: &mut R,
) -> io::Result<Option<(String, StoredFrame)>> {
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
    if header[2] != FRAME_VERSION {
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
    let frame: StoredFrame =
        serde_json::from_slice(&raw).map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e))?;
    Ok(Some((trace_id, frame)))
}

/// 尝试在合法 JSON 中将长度 `>= 512B` 且命中 `known_digests`（数据库 Content Store 摘要集合）的
/// 文本或 JSON 子树替换为标准 `$stravia_content_ref` 占位。
///
/// 若 `raw` 不是合法 JSON（如损坏报文、二进制或流式片段），返回 `None` 以退回原始字节 CAS，
/// 保证极端协议 Bug 的 100% 逐字节保真。
pub(crate) fn substitute_known_content_refs(
    raw: &[u8],
    known_digests: &HashSet<ContentDigest>,
) -> Option<(Vec<u8>, Vec<ContentRefMeta>)> {
    if known_digests.is_empty() || raw.len() < CONTENT_REF_MIN_BYTES {
        return None;
    }
    let mut value: Value = serde_json::from_slice(raw).ok()?;
    let mut refs = Vec::new();
    substitute_value(&mut value, known_digests, &mut refs, 0);
    if refs.is_empty() {
        return None;
    }
    let encoded = serde_json::to_vec(&value).ok()?;
    Some((encoded, refs))
}

fn substitute_value(
    value: &mut Value,
    known_digests: &HashSet<ContentDigest>,
    refs: &mut Vec<ContentRefMeta>,
    depth: usize,
) {
    if depth > 48 {
        return;
    }
    match value {
        Value::String(text) => {
            if text.len() >= CONTENT_REF_MIN_BYTES {
                let digest = content_digest(ContentFormat::Text, text.as_bytes());
                if known_digests.contains(&digest) {
                    let digest_hex = crate::interaction_observation::hex(&digest);
                    let preview: String = text.chars().take(CONTENT_REF_PREVIEW_CHARS).collect();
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
                }
            }
        }
        Value::Object(map) => {
            // 先检查整个对象是否直接命中 JSON Content Store 摘要（避免破坏已被替换的占位）。
            if !map.contains_key(CONTENT_REF_KEY)
                && let Ok(compact) = serde_json::to_vec(&*map)
                && compact.len() >= CONTENT_REF_MIN_BYTES
            {
                let digest = content_digest(ContentFormat::Json, &compact);
                if known_digests.contains(&digest) {
                    let digest_hex = crate::interaction_observation::hex(&digest);
                    let preview: String = String::from_utf8_lossy(&compact)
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
                    return;
                }
            }
            for child in map.values_mut() {
                substitute_value(child, known_digests, refs, depth + 1);
            }
        }
        Value::Array(items) => {
            if let Ok(compact) = serde_json::to_vec(&*items)
                && compact.len() >= CONTENT_REF_MIN_BYTES
            {
                let digest = content_digest(ContentFormat::Json, &compact);
                if known_digests.contains(&digest) {
                    let digest_hex = crate::interaction_observation::hex(&digest);
                    let preview: String = String::from_utf8_lossy(&compact)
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
                    return;
                }
            }
            for item in items {
                substitute_value(item, known_digests, refs, depth + 1);
            }
        }
        _ => {}
    }
}

/// 导出或固化回填时，将 JSON 中的所有 `$stravia_content_ref` 透明还原为原始内容。
pub(crate) fn restore_content_refs<F>(value: &mut Value, resolver: &mut F) -> io::Result<()>
where
    F: FnMut(&str, ContentFormat) -> io::Result<Option<Vec<u8>>>,
{
    restore_value(value, resolver, 0)
}

fn restore_value<F>(value: &mut Value, resolver: &mut F, depth: usize) -> io::Result<()>
where
    F: FnMut(&str, ContentFormat) -> io::Result<Option<Vec<u8>>>,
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
            for child in map.values_mut() {
                restore_value(child, resolver, depth + 1)?;
            }
        }
        Value::Array(items) => {
            for item in items {
                restore_value(item, resolver, depth + 1)?;
            }
        }
        _ => {}
    }
    Ok(())
}

/// 流式 Chunk 归并键：同一 `(trace_id, direction, attempt_id, message_type)` 连续到达的流片段归入同一 `StreamBlock`。
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub(crate) struct StreamCoalesceKey {
    pub trace_id: String,
    pub direction: String,
    pub attempt_id: Option<String>,
    pub message_type: String,
}

pub(crate) struct PendingStreamBlock {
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
pub(crate) struct StreamCoalescer {
    pending: HashMap<StreamCoalesceKey, PendingStreamBlock>,
}

impl StreamCoalescer {
    /// 判断是否为适合流归并的 HTTP/SSE body chunk（原始字节流片段，不含头或状态码）。
    pub(crate) fn is_coalesceable(event: &RawTraceEvent) -> bool {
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
    pub(crate) fn push(
        &mut self,
        trace_id: &str,
        event: RawTraceEvent,
    ) -> Option<PendingStreamBlock> {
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
    pub(crate) fn drain_trace(&mut self, trace_id: &str) -> Vec<PendingStreamBlock> {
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
    pub(crate) fn drain_all(&mut self) -> Vec<PendingStreamBlock> {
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
    fn invalid_json_skips_content_ref_substitution_for_byte_fidelity() {
        let big_digest = content_digest(ContentFormat::Text, b"x");
        let known = HashSet::from([big_digest]);
        let broken = format!("{{\"broken\": \"{}\"", "a".repeat(600));
        assert!(substitute_known_content_refs(broken.as_bytes(), &known).is_none());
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
