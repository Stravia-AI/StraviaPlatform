use std::fmt;

use serde::{Deserialize, Serialize};

use crate::constants::STREAM_TOKEN_TTL_MS;
use crate::error::TaskError;
use crate::ids::{StreamId, TaskId};
use crate::transfer::{ResolvedWorkerUrl, UrlResolutionError, redact_url, resolve_stream_url};

pub const STREAM_NAMESPACE_CORE_TTS: &str = "core.tts";
pub const BINARY_STREAM_HEADER_VERSION: u8 = 1;
pub const BINARY_STREAM_HEADER_LEN: usize = 20;
pub const MAX_BINARY_FRAME_PAYLOAD_BYTES: u32 = 16 * 1024 * 1024;

pub const BINARY_FLAG_COMPRESSED: u16 = 0x0001;
pub const BINARY_FLAG_FINAL: u16 = 0x0002;
pub const BINARY_FLAG_DISCONTINUITY: u16 = 0x0004;

const fn default_stream_expires_in_ms() -> u64 {
    STREAM_TOKEN_TTL_MS
}

/// Control-plane directive instructing the Worker to open an on-demand binary
/// WebSocket data stream at `stream_path`.
///
/// The raw `/worker/v1/streams/{stream_token}` connection is handed off zero-copy
/// without imposing an outer binary wrapper.
#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct OpenStream {
    pub stream_id: StreamId,
    pub namespace: String,
    pub stream_path: String,
    #[serde(default = "default_stream_expires_in_ms")]
    pub expires_in_ms: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub task_id: Option<TaskId>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub params: Option<serde_json::Value>,
}

impl OpenStream {
    pub fn resolve_url(
        &self,
        platform_base_url: &str,
    ) -> Result<ResolvedWorkerUrl, UrlResolutionError> {
        resolve_stream_url(platform_base_url, &self.stream_path)
    }
}

impl fmt::Debug for OpenStream {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("OpenStream")
            .field("stream_id", &self.stream_id)
            .field("namespace", &self.namespace)
            .field("stream_path", &redact_url(&self.stream_path))
            .field("expires_in_ms", &self.expires_in_ms)
            .field("task_id", &self.task_id)
            .field("params", &self.params)
            .finish()
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct OpenStreamAck {
    pub stream_id: StreamId,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct OpenStreamRejected {
    pub stream_id: StreamId,
    pub error: TaskError,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AudioFormat {
    Mp3,
    Wav,
    Pcm,
    Opus,
    Flac,
    Aac,
    #[serde(other)]
    Unknown,
}

impl AudioFormat {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Mp3 => "mp3",
            Self::Wav => "wav",
            Self::Pcm => "pcm",
            Self::Opus => "opus",
            Self::Flac => "flac",
            Self::Aac => "aac",
            Self::Unknown => "unknown",
        }
    }

    pub const fn mime_type(self) -> &'static str {
        match self {
            Self::Mp3 => "audio/mpeg",
            Self::Wav => "audio/wav",
            Self::Pcm => "application/octet-stream",
            Self::Opus => "audio/ogg",
            Self::Flac => "audio/flac",
            Self::Aac => "audio/aac",
            Self::Unknown => "application/octet-stream",
        }
    }
}

impl fmt::Display for AudioFormat {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

/// Text JSON control messages carried on reliable ordered core data streams
/// (such as `core.tts`) alongside sequential raw Binary audio chunks.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum StreamControlMessage {
    StreamMeta(StreamMeta),
    StreamEof(StreamEof),
    StreamError(StreamError),
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct StreamMeta {
    pub stream_id: StreamId,
    pub content_type: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub format: Option<AudioFormat>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub sample_rate_hz: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub channels: Option<u16>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub bits_per_sample: Option<u16>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub extra: Option<serde_json::Value>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct StreamEof {
    pub stream_id: StreamId,
    pub total_bytes: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub audio_duration_ms: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub sha256: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct StreamError {
    pub stream_id: StreamId,
    pub error: TaskError,
}

/// Frame kind discriminator for the opt-in namespace-neutral [`BinaryStreamHeader`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
#[repr(u8)]
pub enum BinaryFrameKind {
    Data = 1,
    Sync = 2,
    Control = 3,
    EndOfStream = 4,
}

impl BinaryFrameKind {
    pub const fn as_u8(self) -> u8 {
        self as u8
    }

    pub const fn from_u8(raw: u8) -> Result<Self, BinaryHeaderError> {
        match raw {
            1 => Ok(Self::Data),
            2 => Ok(Self::Sync),
            3 => Ok(Self::Control),
            4 => Ok(Self::EndOfStream),
            other => Err(BinaryHeaderError::UnknownFrameKind(other)),
        }
    }
}

impl TryFrom<u8> for BinaryFrameKind {
    type Error = BinaryHeaderError;

    fn try_from(value: u8) -> Result<Self, Self::Error> {
        Self::from_u8(value)
    }
}

impl From<BinaryFrameKind> for u8 {
    fn from(kind: BinaryFrameKind) -> Self {
        kind.as_u8()
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
pub enum BinaryHeaderError {
    #[error("truncated binary stream header: got {actual} bytes, expected at least {expected}")]
    TruncatedHeader { actual: usize, expected: usize },
    #[error("unsupported binary stream header version {actual} (supported: {supported})")]
    UnsupportedVersion { actual: u8, supported: u8 },
    #[error("unknown binary stream frame kind: {0}")]
    UnknownFrameKind(u8),
    #[error("binary stream payload length {payload_len} exceeds max {max_bytes} bytes")]
    PayloadTooLarge { payload_len: u32, max_bytes: u32 },
    #[error("binary stream payload length mismatch: declared {declared} bytes, actual {actual}")]
    PayloadLengthMismatch { declared: usize, actual: usize },
}

/// Opt-in namespace-neutral fixed-length (20-byte) big-endian binary stream header.
///
/// `/worker/v1/streams/{stream_token}` handoff stays zero-copy and raw; streams
/// that need structured binary framing may opt in to this header explicitly.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct BinaryStreamHeader {
    pub version: u8,
    pub frame_kind: BinaryFrameKind,
    pub flags: u16,
    pub channel_id: u32,
    pub timestamp_or_seq: u64,
    pub payload_len: u32,
}

impl BinaryStreamHeader {
    pub const fn new(
        frame_kind: BinaryFrameKind,
        flags: u16,
        channel_id: u32,
        timestamp_or_seq: u64,
        payload_len: u32,
    ) -> Self {
        Self {
            version: BINARY_STREAM_HEADER_VERSION,
            frame_kind,
            flags,
            channel_id,
            timestamp_or_seq,
            payload_len,
        }
    }

    pub const fn has_flag(self, flag: u16) -> bool {
        (self.flags & flag) == flag
    }

    pub fn encode(&self) -> Result<[u8; BINARY_STREAM_HEADER_LEN], BinaryHeaderError> {
        if self.version != BINARY_STREAM_HEADER_VERSION {
            return Err(BinaryHeaderError::UnsupportedVersion {
                actual: self.version,
                supported: BINARY_STREAM_HEADER_VERSION,
            });
        }
        if self.payload_len > MAX_BINARY_FRAME_PAYLOAD_BYTES {
            return Err(BinaryHeaderError::PayloadTooLarge {
                payload_len: self.payload_len,
                max_bytes: MAX_BINARY_FRAME_PAYLOAD_BYTES,
            });
        }

        let mut buf = [0u8; BINARY_STREAM_HEADER_LEN];
        buf[0] = self.version;
        buf[1] = self.frame_kind.as_u8();
        buf[2..4].copy_from_slice(&self.flags.to_be_bytes());
        buf[4..8].copy_from_slice(&self.channel_id.to_be_bytes());
        buf[8..16].copy_from_slice(&self.timestamp_or_seq.to_be_bytes());
        buf[16..20].copy_from_slice(&self.payload_len.to_be_bytes());
        Ok(buf)
    }

    pub fn decode(bytes: &[u8]) -> Result<Self, BinaryHeaderError> {
        if bytes.len() < BINARY_STREAM_HEADER_LEN {
            return Err(BinaryHeaderError::TruncatedHeader {
                actual: bytes.len(),
                expected: BINARY_STREAM_HEADER_LEN,
            });
        }

        let version = bytes[0];
        if version != BINARY_STREAM_HEADER_VERSION {
            return Err(BinaryHeaderError::UnsupportedVersion {
                actual: version,
                supported: BINARY_STREAM_HEADER_VERSION,
            });
        }

        let frame_kind = BinaryFrameKind::from_u8(bytes[1])?;
        let flags = u16::from_be_bytes([bytes[2], bytes[3]]);
        let channel_id = u32::from_be_bytes([bytes[4], bytes[5], bytes[6], bytes[7]]);
        let timestamp_or_seq = u64::from_be_bytes([
            bytes[8], bytes[9], bytes[10], bytes[11], bytes[12], bytes[13], bytes[14], bytes[15],
        ]);
        let payload_len = u32::from_be_bytes([bytes[16], bytes[17], bytes[18], bytes[19]]);

        if payload_len > MAX_BINARY_FRAME_PAYLOAD_BYTES {
            return Err(BinaryHeaderError::PayloadTooLarge {
                payload_len,
                max_bytes: MAX_BINARY_FRAME_PAYLOAD_BYTES,
            });
        }

        Ok(Self {
            version,
            frame_kind,
            flags,
            channel_id,
            timestamp_or_seq,
            payload_len,
        })
    }

    pub fn encode_frame(&self, payload: &[u8]) -> Result<Vec<u8>, BinaryHeaderError> {
        let header_bytes = self.encode()?;
        let declared = self.payload_len as usize;
        if payload.len() != declared {
            return Err(BinaryHeaderError::PayloadLengthMismatch {
                declared,
                actual: payload.len(),
            });
        }

        let mut frame = Vec::with_capacity(BINARY_STREAM_HEADER_LEN + payload.len());
        frame.extend_from_slice(&header_bytes);
        frame.extend_from_slice(payload);
        Ok(frame)
    }

    pub fn decode_frame(frame: &[u8]) -> Result<(Self, &[u8]), BinaryHeaderError> {
        let header = Self::decode(frame)?;
        let payload = &frame[BINARY_STREAM_HEADER_LEN..];
        let declared = header.payload_len as usize;
        if payload.len() != declared {
            return Err(BinaryHeaderError::PayloadLengthMismatch {
                declared,
                actual: payload.len(),
            });
        }
        Ok((header, payload))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::error::{TaskErrorCategory, TaskErrorCode};

    #[test]
    fn open_stream_json_roundtrip_default_ttl_resolve_and_redacted_debug() {
        let secret_token = "st_secret_onetime_token_999";
        let open = OpenStream {
            stream_id: StreamId::new("01960000-0000-7000-8000-000000000010"),
            namespace: STREAM_NAMESPACE_CORE_TTS.to_owned(),
            stream_path: format!("/worker/v1/streams/{secret_token}"),
            expires_in_ms: STREAM_TOKEN_TTL_MS,
            task_id: Some(TaskId::new("01960000-0000-7000-8000-000000000011")),
            params: Some(serde_json::json!({ "voice": "speaker_1" })),
        };

        let json = serde_json::to_string(&open).unwrap();
        let parsed: OpenStream = serde_json::from_str(&json).unwrap();
        assert_eq!(parsed, open);

        // Omitting expires_in_ms falls back to STREAM_TOKEN_TTL_MS; unknown fields ignored.
        let minimal: OpenStream = serde_json::from_str(
            r#"{
                "stream_id": "01960000-0000-7000-8000-000000000010",
                "namespace": "core.tts",
                "stream_path": "/worker/v1/streams/st_tok_min",
                "future_flag": true
            }"#,
        )
        .unwrap();
        assert_eq!(minimal.expires_in_ms, STREAM_TOKEN_TTL_MS);
        assert!(minimal.task_id.is_none());
        assert!(minimal.params.is_none());

        // Debug must redact stream token (and any accidental query string).
        let debug_out = format!("{open:?}");
        assert!(!debug_out.contains(secret_token));
        assert!(debug_out.contains("/worker/v1/streams/[REDACTED]"));

        let open_with_query = OpenStream {
            stream_path: format!("/worker/v1/streams/{secret_token}?sig=leak_me#frag"),
            ..open.clone()
        };
        let query_debug = format!("{open_with_query:?}");
        assert!(!query_debug.contains(secret_token));
        assert!(!query_debug.contains("leak_me"));
        assert!(!query_debug.contains("frag"));
        assert!(query_debug.contains("/worker/v1/streams/[REDACTED]?[REDACTED]"));

        // resolve_url converts https:// to wss:// and attaches worker bearer.
        let resolved = open.resolve_url("https://platform.example.com/").unwrap();
        assert_eq!(
            resolved.expose_url(),
            format!("wss://platform.example.com/worker/v1/streams/{secret_token}")
        );
        assert!(resolved.attach_worker_bearer());
        assert!(!format!("{resolved:?}").contains(secret_token));

        // Ack and Rejected round-trips.
        let ack = OpenStreamAck {
            stream_id: open.stream_id.clone(),
        };
        assert_eq!(
            serde_json::from_str::<OpenStreamAck>(&serde_json::to_string(&ack).unwrap()).unwrap(),
            ack
        );

        let rejected = OpenStreamRejected {
            stream_id: open.stream_id,
            error: TaskError::new(TaskErrorCode::SlotBusy, "no audio slots available"),
        };
        let rej_json = serde_json::to_string(&rejected).unwrap();
        let rej_parsed: OpenStreamRejected = serde_json::from_str(&rej_json).unwrap();
        assert_eq!(rej_parsed, rejected);
    }

    #[test]
    fn audio_format_mime_types_and_forward_compat() {
        let cases = [
            (AudioFormat::Mp3, "mp3", "audio/mpeg"),
            (AudioFormat::Wav, "wav", "audio/wav"),
            (AudioFormat::Pcm, "pcm", "application/octet-stream"),
            (AudioFormat::Opus, "opus", "audio/ogg"),
            (AudioFormat::Flac, "flac", "audio/flac"),
            (AudioFormat::Aac, "aac", "audio/aac"),
            (AudioFormat::Unknown, "unknown", "application/octet-stream"),
        ];

        for (fmt, wire, mime) in cases {
            assert_eq!(fmt.as_str(), wire);
            assert_eq!(fmt.to_string(), wire);
            assert_eq!(fmt.mime_type(), mime);
            let encoded = serde_json::to_string(&fmt).unwrap();
            assert_eq!(encoded, format!(r#""{wire}""#));
            let decoded: AudioFormat = serde_json::from_str(&encoded).unwrap();
            assert_eq!(decoded, fmt);
        }

        let unknown: AudioFormat = serde_json::from_str(r#""alac""#).unwrap();
        assert_eq!(unknown, AudioFormat::Unknown);
    }

    #[test]
    fn stream_control_messages_json_roundtrip_and_tags() {
        let stream_id = StreamId::new("01960000-0000-7000-8000-000000000020");

        let meta = StreamControlMessage::StreamMeta(StreamMeta {
            stream_id: stream_id.clone(),
            content_type: AudioFormat::Wav.mime_type().to_owned(),
            format: Some(AudioFormat::Wav),
            sample_rate_hz: Some(24_000),
            channels: Some(1),
            bits_per_sample: Some(16),
            extra: Some(serde_json::json!({ "codec": "pcm_s16le" })),
        });
        let meta_json = serde_json::to_string(&meta).unwrap();
        assert!(meta_json.contains(r#""type":"stream_meta""#));
        assert_eq!(
            serde_json::from_str::<StreamControlMessage>(&meta_json).unwrap(),
            meta
        );

        let eof = StreamControlMessage::StreamEof(StreamEof {
            stream_id: stream_id.clone(),
            total_bytes: 96_000,
            audio_duration_ms: Some(2_000),
            sha256: Some("0123456789abcdef".to_owned()),
        });
        let eof_json = serde_json::to_string(&eof).unwrap();
        assert!(eof_json.contains(r#""type":"stream_eof""#));
        assert_eq!(
            serde_json::from_str::<StreamControlMessage>(&eof_json).unwrap(),
            eof
        );

        let err_msg = StreamControlMessage::StreamError(StreamError {
            stream_id,
            error: TaskError::new(TaskErrorCode::EngineCrashed, "audio runner exited"),
        });
        let err_json = serde_json::to_string(&err_msg).unwrap();
        assert!(err_json.contains(r#""type":"stream_error""#));
        let parsed_err: StreamControlMessage = serde_json::from_str(&err_json).unwrap();
        assert_eq!(parsed_err, err_msg);
        if let StreamControlMessage::StreamError(se) = parsed_err {
            assert_eq!(
                se.error.effective_category(),
                TaskErrorCategory::ExecutionFailure
            );
        } else {
            panic!("expected StreamError variant");
        }

        // Forward-compatible deserialization with extra unknown fields.
        let forward: StreamControlMessage = serde_json::from_str(
            r#"{
                "type": "stream_eof",
                "stream_id": "01960000-0000-7000-8000-000000000020",
                "total_bytes": 512,
                "future_metric": 42
            }"#,
        )
        .unwrap();
        assert!(matches!(
            forward,
            StreamControlMessage::StreamEof(StreamEof {
                total_bytes: 512,
                audio_duration_ms: None,
                sha256: None,
                ..
            })
        ));
    }

    #[test]
    fn binary_stream_header_golden_vectors_roundtrip() {
        // Golden vector 1: Data frame with COMPRESSED | FINAL flags and 5-byte payload.
        let header = BinaryStreamHeader::new(
            BinaryFrameKind::Data,
            BINARY_FLAG_COMPRESSED | BINARY_FLAG_FINAL,
            0x1122_3344,
            0x0102_0304_0506_0708,
            5,
        );
        assert!(header.has_flag(BINARY_FLAG_COMPRESSED));
        assert!(header.has_flag(BINARY_FLAG_FINAL));
        assert!(!header.has_flag(BINARY_FLAG_DISCONTINUITY));

        let expected_bytes: [u8; BINARY_STREAM_HEADER_LEN] = [
            0x01, // version = 1
            0x01, // frame_kind = Data
            0x00, 0x03, // flags = 0x0003
            0x11, 0x22, 0x33, 0x44, // channel_id
            0x01, 0x02, 0x03, 0x04, 0x05, 0x06, 0x07, 0x08, // timestamp_or_seq
            0x00, 0x00, 0x00, 0x05, // payload_len = 5
        ];

        assert_eq!(header.encode().unwrap(), expected_bytes);
        assert_eq!(BinaryStreamHeader::decode(&expected_bytes).unwrap(), header);

        let payload = b"hello";
        let frame = header.encode_frame(payload).unwrap();
        assert_eq!(frame.len(), BINARY_STREAM_HEADER_LEN + payload.len());
        assert_eq!(&frame[..BINARY_STREAM_HEADER_LEN], &expected_bytes);
        assert_eq!(&frame[BINARY_STREAM_HEADER_LEN..], payload);

        let (decoded_header, decoded_payload) = BinaryStreamHeader::decode_frame(&frame).unwrap();
        assert_eq!(decoded_header, header);
        assert_eq!(decoded_payload, payload);

        // `decode` accepts a slice longer than 20 bytes by reading the leading header.
        assert_eq!(BinaryStreamHeader::decode(&frame).unwrap(), header);

        // Golden vector 2: EndOfStream with DISCONTINUITY and zero-length payload.
        let eos = BinaryStreamHeader::new(
            BinaryFrameKind::EndOfStream,
            BINARY_FLAG_DISCONTINUITY,
            0xDEAD_BEEF,
            0xFEDC_BA98_7654_3210,
            0,
        );
        let expected_eos: [u8; BINARY_STREAM_HEADER_LEN] = [
            0x01, // version = 1
            0x04, // frame_kind = EndOfStream
            0x00, 0x04, // flags = DISCONTINUITY
            0xDE, 0xAD, 0xBE, 0xEF, // channel_id
            0xFE, 0xDC, 0xBA, 0x98, 0x76, 0x54, 0x32, 0x10, // timestamp_or_seq
            0x00, 0x00, 0x00, 0x00, // payload_len = 0
        ];
        assert_eq!(eos.encode().unwrap(), expected_eos);
        let eos_frame = eos.encode_frame(&[]).unwrap();
        assert_eq!(eos_frame.as_slice(), &expected_eos);
        let (decoded_eos, empty_payload) = BinaryStreamHeader::decode_frame(&eos_frame).unwrap();
        assert_eq!(decoded_eos, eos);
        assert!(empty_payload.is_empty());

        // Golden vector 3: Sync frame at exact 16 MiB payload_len boundary (header only).
        let max_boundary = BinaryStreamHeader::new(
            BinaryFrameKind::Sync,
            0,
            7,
            42,
            MAX_BINARY_FRAME_PAYLOAD_BYTES,
        );
        let expected_max: [u8; BINARY_STREAM_HEADER_LEN] = [
            0x01, 0x02, 0x00, 0x00, 0x00, 0x00, 0x00, 0x07, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00,
            0x00, 0x2A, 0x01, 0x00, 0x00, 0x00,
        ];
        assert_eq!(max_boundary.encode().unwrap(), expected_max);
        assert_eq!(
            BinaryStreamHeader::decode(&expected_max).unwrap(),
            max_boundary
        );

        // Golden vector 4: Control frame round-trip.
        let ctrl = BinaryStreamHeader::new(BinaryFrameKind::Control, 0xFFFF, 1, 256, 3);
        let ctrl_frame = ctrl.encode_frame(&[0xAA, 0xBB, 0xCC]).unwrap();
        assert_eq!(ctrl_frame[1], 0x03);
        assert_eq!(
            BinaryStreamHeader::decode_frame(&ctrl_frame).unwrap(),
            (ctrl, &[0xAA, 0xBB, 0xCC][..])
        );
    }

    #[test]
    fn binary_stream_header_rejects_truncation_bad_version_kind_oversized_and_mismatch() {
        // Truncated headers (0, 1, 19 bytes).
        for len in [0usize, 1, 10, 19] {
            let short = vec![0u8; len];
            assert_eq!(
                BinaryStreamHeader::decode(&short),
                Err(BinaryHeaderError::TruncatedHeader {
                    actual: len,
                    expected: BINARY_STREAM_HEADER_LEN,
                })
            );
            assert_eq!(
                BinaryStreamHeader::decode_frame(&short),
                Err(BinaryHeaderError::TruncatedHeader {
                    actual: len,
                    expected: BINARY_STREAM_HEADER_LEN,
                })
            );
        }

        // Unsupported versions (0, 2, 255).
        for bad_ver in [0u8, 2, 255] {
            let mut raw = [0u8; BINARY_STREAM_HEADER_LEN];
            raw[0] = bad_ver;
            raw[1] = BinaryFrameKind::Data.as_u8();
            assert_eq!(
                BinaryStreamHeader::decode(&raw),
                Err(BinaryHeaderError::UnsupportedVersion {
                    actual: bad_ver,
                    supported: BINARY_STREAM_HEADER_VERSION,
                })
            );
            assert_eq!(
                BinaryStreamHeader::decode_frame(&raw),
                Err(BinaryHeaderError::UnsupportedVersion {
                    actual: bad_ver,
                    supported: BINARY_STREAM_HEADER_VERSION,
                })
            );

            let bad_header = BinaryStreamHeader {
                version: bad_ver,
                frame_kind: BinaryFrameKind::Data,
                flags: 0,
                channel_id: 0,
                timestamp_or_seq: 0,
                payload_len: 0,
            };
            assert_eq!(
                bad_header.encode(),
                Err(BinaryHeaderError::UnsupportedVersion {
                    actual: bad_ver,
                    supported: BINARY_STREAM_HEADER_VERSION,
                })
            );
            assert_eq!(
                bad_header.encode_frame(&[]),
                Err(BinaryHeaderError::UnsupportedVersion {
                    actual: bad_ver,
                    supported: BINARY_STREAM_HEADER_VERSION,
                })
            );
        }

        // Unknown frame kinds (0, 5, 255).
        for bad_kind in [0u8, 5, 99, 255] {
            assert_eq!(
                BinaryFrameKind::try_from(bad_kind),
                Err(BinaryHeaderError::UnknownFrameKind(bad_kind))
            );
            let mut raw = [0u8; BINARY_STREAM_HEADER_LEN];
            raw[0] = BINARY_STREAM_HEADER_VERSION;
            raw[1] = bad_kind;
            assert_eq!(
                BinaryStreamHeader::decode(&raw),
                Err(BinaryHeaderError::UnknownFrameKind(bad_kind))
            );
        }

        // Oversized payload (> 16 MiB).
        for oversized in [MAX_BINARY_FRAME_PAYLOAD_BYTES + 1, u32::MAX] {
            let bad_header = BinaryStreamHeader::new(BinaryFrameKind::Data, 0, 1, 1, oversized);
            assert_eq!(
                bad_header.encode(),
                Err(BinaryHeaderError::PayloadTooLarge {
                    payload_len: oversized,
                    max_bytes: MAX_BINARY_FRAME_PAYLOAD_BYTES,
                })
            );

            let mut raw = [0u8; BINARY_STREAM_HEADER_LEN];
            raw[0] = BINARY_STREAM_HEADER_VERSION;
            raw[1] = BinaryFrameKind::Data.as_u8();
            raw[16..20].copy_from_slice(&oversized.to_be_bytes());
            assert_eq!(
                BinaryStreamHeader::decode(&raw),
                Err(BinaryHeaderError::PayloadTooLarge {
                    payload_len: oversized,
                    max_bytes: MAX_BINARY_FRAME_PAYLOAD_BYTES,
                })
            );
            assert_eq!(
                BinaryStreamHeader::decode_frame(&raw),
                Err(BinaryHeaderError::PayloadTooLarge {
                    payload_len: oversized,
                    max_bytes: MAX_BINARY_FRAME_PAYLOAD_BYTES,
                })
            );
        }

        // Payload length mismatch on encode_frame and decode_frame.
        let hdr = BinaryStreamHeader::new(BinaryFrameKind::Data, 0, 1, 1, 5);
        assert_eq!(
            hdr.encode_frame(b"1234"),
            Err(BinaryHeaderError::PayloadLengthMismatch {
                declared: 5,
                actual: 4,
            })
        );
        assert_eq!(
            hdr.encode_frame(b"123456"),
            Err(BinaryHeaderError::PayloadLengthMismatch {
                declared: 5,
                actual: 6,
            })
        );

        let mut short_frame = hdr.encode().unwrap().to_vec();
        short_frame.extend_from_slice(b"123");
        assert_eq!(
            BinaryStreamHeader::decode_frame(&short_frame),
            Err(BinaryHeaderError::PayloadLengthMismatch {
                declared: 5,
                actual: 3,
            })
        );

        let mut long_frame = hdr.encode().unwrap().to_vec();
        long_frame.extend_from_slice(b"1234567");
        assert_eq!(
            BinaryStreamHeader::decode_frame(&long_frame),
            Err(BinaryHeaderError::PayloadLengthMismatch {
                declared: 5,
                actual: 7,
            })
        );
    }
}
