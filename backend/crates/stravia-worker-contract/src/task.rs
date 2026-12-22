//! Core inference task lifecycle DTOs (`TaskSubmit`, `TaskProgress`,
//! `TaskCancel`, `TaskFinished`, `TaskAck`) and inline payload size validators.

use std::collections::BTreeMap;
use std::fmt;

use serde::{Deserialize, Serialize};

use crate::constants::{
    MAX_COMPRESSED_TEXT_INLINE_BYTES, MAX_DECOMPRESSED_TEXT_PAYLOAD_BYTES, MAX_INLINE_PAYLOAD_BYTES,
};
use crate::error::{TaskCancelReason, TaskError};
use crate::ids::{StreamId, TaskId, UploadReceipt, WorkerEngineId, WorkerModelId};
use crate::stream::AudioFormat;
use crate::transfer::TransferGrant;

/// Validation error returned when an inline task or extension payload exceeds
/// the protocol size ceiling.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum InlinePayloadError {
    #[error("inline payload size {actual_bytes} exceeds limit {max_bytes}")]
    InlinePayloadTooLarge {
        actual_bytes: usize,
        max_bytes: usize,
    },
    #[error("compressed text inline payload size {actual_bytes} exceeds limit {max_bytes}")]
    CompressedPayloadTooLarge {
        actual_bytes: usize,
        max_bytes: usize,
    },
    #[error("decompressed text payload size {actual_bytes} exceeds limit {max_bytes}")]
    DecompressedPayloadTooLarge {
        actual_bytes: usize,
        max_bytes: usize,
    },
}

/// Validates that a generic inline task or extension payload does not exceed
/// the 2 MiB (`MAX_INLINE_PAYLOAD_BYTES`) limit.
pub fn validate_inline_payload_bytes(actual_bytes: usize) -> Result<(), InlinePayloadError> {
    if actual_bytes > MAX_INLINE_PAYLOAD_BYTES {
        return Err(InlinePayloadError::InlinePayloadTooLarge {
            actual_bytes,
            max_bytes: MAX_INLINE_PAYLOAD_BYTES,
        });
    }
    Ok(())
}

/// Validates compressed text inline payload limits: at most 4 MiB compressed
/// (`MAX_COMPRESSED_TEXT_INLINE_BYTES`) and, when known, at most 10 MiB
/// decompressed (`MAX_DECOMPRESSED_TEXT_PAYLOAD_BYTES`).
pub fn validate_compressed_text_payload_bytes(
    compressed_bytes: usize,
    decompressed_bytes: Option<usize>,
) -> Result<(), InlinePayloadError> {
    if compressed_bytes > MAX_COMPRESSED_TEXT_INLINE_BYTES {
        return Err(InlinePayloadError::CompressedPayloadTooLarge {
            actual_bytes: compressed_bytes,
            max_bytes: MAX_COMPRESSED_TEXT_INLINE_BYTES,
        });
    }
    if let Some(decompressed) = decompressed_bytes
        && decompressed > MAX_DECOMPRESSED_TEXT_PAYLOAD_BYTES
    {
        return Err(InlinePayloadError::DecompressedPayloadTooLarge {
            actual_bytes: decompressed,
            max_bytes: MAX_DECOMPRESSED_TEXT_PAYLOAD_BYTES,
        });
    }
    Ok(())
}

/// Requested output serialization format for speech-to-text transcription tasks.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SttResponseFormat {
    Json,
    Text,
    VerboseJson,
    Srt,
    Vtt,
    DiarizedJson,
    #[serde(other)]
    Unknown,
}

impl SttResponseFormat {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Json => "json",
            Self::Text => "text",
            Self::VerboseJson => "verbose_json",
            Self::Srt => "srt",
            Self::Vtt => "vtt",
            Self::DiarizedJson => "diarized_json",
            Self::Unknown => "unknown",
        }
    }
}

impl fmt::Display for SttResponseFormat {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

/// Timestamp alignment granularity requested for speech-to-text outputs.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TimestampGranularity {
    Segment,
    Word,
    #[serde(other)]
    Unknown,
}

impl TimestampGranularity {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Segment => "segment",
            Self::Word => "word",
            Self::Unknown => "unknown",
        }
    }
}

impl fmt::Display for TimestampGranularity {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

/// Deserializes `Option<f32>` safely inside internally-tagged enums even when
/// Cargo feature unification enables `serde_json/arbitrary_precision`.
fn deserialize_opt_f32<'de, D>(deserializer: D) -> Result<Option<f32>, D::Error>
where
    D: serde::Deserializer<'de>,
{
    let opt = Option::<serde_json::Number>::deserialize(deserializer)?;
    match opt {
        None => Ok(None),
        Some(num) => num
            .as_f64()
            .map(|v| Some(v as f32))
            .ok_or_else(|| serde::de::Error::custom("invalid float value")),
    }
}

/// Text-to-speech task parameters dispatched inside [`TaskPayload::Tts`].
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct TtsTaskPayload {
    pub text: String,
    pub voice: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub instructions: Option<String>,
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "deserialize_opt_f32"
    )]
    pub speed: Option<f32>,
    pub response_format: AudioFormat,
    #[serde(default)]
    pub stream: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub engine_params: Option<serde_json::Value>,
}

/// Speech-to-text task parameters dispatched inside [`TaskPayload::Stt`].
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct SttTaskPayload {
    pub input_transfer_key: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub input_mime_type: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub filename: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub language: Option<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub languages: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub prompt: Option<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub keywords: Vec<String>,
    pub response_format: SttResponseFormat,
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "deserialize_opt_f32"
    )]
    pub temperature: Option<f32>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub timestamp_granularities: Vec<TimestampGranularity>,
    #[serde(default)]
    pub stream: bool,
    #[serde(default)]
    pub include_logprobs: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub chunking_strategy: Option<serde_json::Value>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub known_speaker_names: Vec<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub known_speaker_reference_keys: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub engine_params: Option<serde_json::Value>,
}

/// Generic media preprocessing task skeleton dispatched inside [`TaskPayload::MediaPreprocess`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct MediaPreprocessTaskPayload {
    pub operation: String,
    pub input_transfer_key: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub output_transfer_key: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub params: Option<serde_json::Value>,
}

/// Engine-extensible task payload tagged by `kind`.
#[derive(Debug, Clone, PartialEq, Serialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum TaskPayload {
    Tts(TtsTaskPayload),
    Stt(SttTaskPayload),
    Embedding(crate::EmbeddingTaskPayload),
    Rerank(crate::RerankTaskPayload),
    MediaPreprocess(MediaPreprocessTaskPayload),
    Custom {
        operation: String,
        #[serde(default)]
        params: serde_json::Value,
    },
}

impl<'de> Deserialize<'de> for TaskPayload {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: serde::Deserializer<'de>,
    {
        // Decode through `serde_json::Map` instead of serde's internally-tagged
        // `Content` buffer: when any workspace crate enables
        // `serde_json/arbitrary_precision`, `Content` stores JSON floats as
        // `{"$serde_json::private::Number": "..."}` maps, breaking `Option<f32>`
        // fields (`speed`, `temperature`) during wire deserialization.
        let mut map = serde_json::Map::<String, serde_json::Value>::deserialize(deserializer)?;
        let kind = match map.remove("kind") {
            Some(serde_json::Value::String(kind)) => kind,
            Some(_) => {
                return Err(serde::de::Error::invalid_type(
                    serde::de::Unexpected::Other("non-string"),
                    &"a string tag for field `kind`",
                ));
            }
            None => return Err(serde::de::Error::missing_field("kind")),
        };
        let rest = serde_json::Value::Object(map);
        match kind.as_str() {
            "tts" => serde_json::from_value(rest)
                .map(Self::Tts)
                .map_err(serde::de::Error::custom),
            "stt" => serde_json::from_value(rest)
                .map(Self::Stt)
                .map_err(serde::de::Error::custom),
            "embedding" => serde_json::from_value(rest)
                .map(Self::Embedding)
                .map_err(serde::de::Error::custom),
            "rerank" => serde_json::from_value(rest)
                .map(Self::Rerank)
                .map_err(serde::de::Error::custom),
            "media_preprocess" => serde_json::from_value(rest)
                .map(Self::MediaPreprocess)
                .map_err(serde::de::Error::custom),
            "custom" => {
                #[derive(Deserialize)]
                struct CustomPayload {
                    operation: String,
                    #[serde(default)]
                    params: serde_json::Value,
                }
                let CustomPayload { operation, params } =
                    serde_json::from_value(rest).map_err(serde::de::Error::custom)?;
                Ok(Self::Custom { operation, params })
            }
            other => Err(serde::de::Error::unknown_variant(
                other,
                &[
                    "tts",
                    "stt",
                    "embedding",
                    "rerank",
                    "media_preprocess",
                    "custom",
                ],
            )),
        }
    }
}

/// Platform-to-Worker task dispatch message.
///
/// Always carries a relative `timeout_ms` budget (never an absolute deadline)
/// so cross-host clock skew cannot prematurely expire tasks.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct TaskSubmit {
    pub task_id: TaskId,
    pub engine_id: WorkerEngineId,
    pub model_id: WorkerModelId,
    pub timeout_ms: u64,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub transfer_grants: BTreeMap<String, TransferGrant>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub stream_id: Option<StreamId>,
    pub payload: TaskPayload,
}

/// Coarse execution stage reported in [`TaskProgress`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TaskProgressStage {
    LoadingModel,
    Running,
    Uploading,
    #[serde(other)]
    Unknown,
}

impl TaskProgressStage {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::LoadingModel => "loading_model",
            Self::Running => "running",
            Self::Uploading => "uploading",
            Self::Unknown => "unknown",
        }
    }
}

impl fmt::Display for TaskProgressStage {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

/// Streaming transcription delta or finalized segment event carried in [`TaskProgress`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "type")]
pub enum TranscriptStreamEvent {
    #[serde(rename = "transcript.text.delta")]
    Delta {
        delta: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        logprobs: Option<serde_json::Value>,
    },
    #[serde(rename = "transcript.text.segment")]
    Segment {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        id: Option<String>,
        text: String,
        start_ms: u64,
        end_ms: u64,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        speaker: Option<String>,
    },
}

/// Worker-to-Platform incremental task execution progress update.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TaskProgress {
    pub task_id: TaskId,
    pub stage: TaskProgressStage,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub completed: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub total: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub transcript_event: Option<TranscriptStreamEvent>,
}

/// Platform-to-Worker task cancellation directive.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TaskCancel {
    pub task_id: TaskId,
    pub reason: TaskCancelReason,
}

/// Optional physical metering counters returned alongside a succeeded task.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct TaskUsageMetrics {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub audio_duration_ms: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub input_characters: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub image_count: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub compute_duration_ms: Option<u64>,
}

/// Delivery representation of a completed task's output artifact or payload.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "delivery", rename_all = "snake_case")]
pub enum TaskResultOutput {
    Inline {
        payload: serde_json::Value,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        content_type: Option<String>,
    },
    UploadReceipt {
        upload_receipt: UploadReceipt,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        content_type: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        size_bytes: Option<u64>,
    },
    Streamed {
        stream_id: StreamId,
        total_bytes: u64,
    },
}

/// Terminal outcome reported inside [`TaskFinished`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "status", rename_all = "snake_case")]
pub enum TaskOutcome {
    Succeeded {
        output: TaskResultOutput,
        #[serde(default)]
        usage: TaskUsageMetrics,
    },
    Failed {
        error: TaskError,
    },
}

/// Worker-to-Platform terminal task completion message.
///
/// Worker retains the result in memory during the 60s reconnect grace window
/// until Platform confirms receipt with [`TaskAck`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TaskFinished {
    pub task_id: TaskId,
    pub outcome: TaskOutcome,
}

/// Platform-to-Worker acknowledgment releasing Worker's buffered terminal task result.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TaskAck {
    pub task_id: TaskId,
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;

    use serde_json::json;

    use super::*;
    use crate::constants::ENGINE_ID_AUDIO_CPP;
    use crate::error::TaskErrorCode;
    use crate::secret::REDACTED_PLACEHOLDER;
    use crate::transfer::{TransferAuthMode, TransferMethod};

    fn sample_bearer_grant() -> TransferGrant {
        TransferGrant {
            url: "/worker/v1/transfers/secret_transfer_tok_999".to_owned(),
            method: TransferMethod::Get,
            auth_mode: TransferAuthMode::WorkerBearer,
            expires_in_ms: 900_000,
            expires_at_unix_ms: None,
            expected_sha256: Some("abc123".to_owned()),
            max_bytes: Some(26_214_400),
            allowed_mime_prefixes: vec!["audio/".to_owned()],
        }
    }

    fn sample_presigned_grant() -> TransferGrant {
        TransferGrant {
            url: "https://storage.example.com/bucket/clip.wav?X-Amz-Signature=sig_secret_abc"
                .to_owned(),
            method: TransferMethod::Get,
            auth_mode: TransferAuthMode::PresignedUrl,
            expires_in_ms: 900_000,
            expires_at_unix_ms: Some(1_764_547_200_000),
            expected_sha256: None,
            max_bytes: None,
            allowed_mime_prefixes: Vec::new(),
        }
    }

    #[test]
    fn inline_payload_validator_enforces_exact_2_mib_boundary() {
        const TWO_MIB: usize = 2 * 1024 * 1024;

        assert_eq!(validate_inline_payload_bytes(0), Ok(()));
        assert_eq!(validate_inline_payload_bytes(TWO_MIB - 1), Ok(()));
        assert_eq!(validate_inline_payload_bytes(TWO_MIB), Ok(()));
        assert_eq!(
            validate_inline_payload_bytes(TWO_MIB + 1),
            Err(InlinePayloadError::InlinePayloadTooLarge {
                actual_bytes: TWO_MIB + 1,
                max_bytes: TWO_MIB,
            })
        );
    }

    #[test]
    fn compressed_text_payload_validator_enforces_exact_4_mib_and_10_mib_boundaries() {
        const FOUR_MIB: usize = 4 * 1024 * 1024;
        const TEN_MIB: usize = 10 * 1024 * 1024;

        assert_eq!(validate_compressed_text_payload_bytes(0, None), Ok(()));
        assert_eq!(
            validate_compressed_text_payload_bytes(FOUR_MIB, None),
            Ok(())
        );
        assert_eq!(
            validate_compressed_text_payload_bytes(FOUR_MIB, Some(TEN_MIB)),
            Ok(())
        );
        assert_eq!(
            validate_compressed_text_payload_bytes(FOUR_MIB - 1, Some(TEN_MIB - 1)),
            Ok(())
        );

        assert_eq!(
            validate_compressed_text_payload_bytes(FOUR_MIB + 1, None),
            Err(InlinePayloadError::CompressedPayloadTooLarge {
                actual_bytes: FOUR_MIB + 1,
                max_bytes: FOUR_MIB,
            })
        );
        assert_eq!(
            validate_compressed_text_payload_bytes(FOUR_MIB + 1, Some(TEN_MIB + 1)),
            Err(InlinePayloadError::CompressedPayloadTooLarge {
                actual_bytes: FOUR_MIB + 1,
                max_bytes: FOUR_MIB,
            })
        );
        assert_eq!(
            validate_compressed_text_payload_bytes(FOUR_MIB, Some(TEN_MIB + 1)),
            Err(InlinePayloadError::DecompressedPayloadTooLarge {
                actual_bytes: TEN_MIB + 1,
                max_bytes: TEN_MIB,
            })
        );
    }

    #[test]
    fn audio_task_enums_roundtrip_and_unknown_fallback() {
        let formats = [
            (SttResponseFormat::Json, "json"),
            (SttResponseFormat::Text, "text"),
            (SttResponseFormat::VerboseJson, "verbose_json"),
            (SttResponseFormat::Srt, "srt"),
            (SttResponseFormat::Vtt, "vtt"),
            (SttResponseFormat::DiarizedJson, "diarized_json"),
        ];
        for (variant, expected) in formats {
            let value = serde_json::to_value(variant).unwrap();
            assert_eq!(value, json!(expected));
            assert_eq!(variant.as_str(), expected);
            assert_eq!(variant.to_string(), expected);
            assert_eq!(
                serde_json::from_value::<SttResponseFormat>(value).unwrap(),
                variant
            );
        }
        assert_eq!(
            serde_json::from_value::<SttResponseFormat>(json!("future_caption_fmt")).unwrap(),
            SttResponseFormat::Unknown
        );

        let granularities = [
            (TimestampGranularity::Segment, "segment"),
            (TimestampGranularity::Word, "word"),
        ];
        for (variant, expected) in granularities {
            let value = serde_json::to_value(variant).unwrap();
            assert_eq!(value, json!(expected));
            assert_eq!(variant.as_str(), expected);
            assert_eq!(variant.to_string(), expected);
            assert_eq!(
                serde_json::from_value::<TimestampGranularity>(value).unwrap(),
                variant
            );
        }
        assert_eq!(
            serde_json::from_value::<TimestampGranularity>(json!("phoneme")).unwrap(),
            TimestampGranularity::Unknown
        );

        let stages = [
            (TaskProgressStage::LoadingModel, "loading_model"),
            (TaskProgressStage::Running, "running"),
            (TaskProgressStage::Uploading, "uploading"),
        ];
        for (variant, expected) in stages {
            let value = serde_json::to_value(variant).unwrap();
            assert_eq!(value, json!(expected));
            assert_eq!(variant.as_str(), expected);
            assert_eq!(variant.to_string(), expected);
            assert_eq!(
                serde_json::from_value::<TaskProgressStage>(value).unwrap(),
                variant
            );
        }
        assert_eq!(
            serde_json::from_value::<TaskProgressStage>(json!("post_processing")).unwrap(),
            TaskProgressStage::Unknown
        );
    }

    #[test]
    fn task_submit_all_payload_variants_json_roundtrip() {
        let mut tts_grants = BTreeMap::new();
        tts_grants.insert("output".to_owned(), sample_bearer_grant());

        let tts_submit = TaskSubmit {
            task_id: TaskId::new("01960000-0000-7000-8000-000000000001"),
            engine_id: WorkerEngineId::new(ENGINE_ID_AUDIO_CPP),
            model_id: WorkerModelId::new("audiocpp/kokoro_82m_q8_0"),
            timeout_ms: 45_000,
            transfer_grants: tts_grants,
            stream_id: Some(StreamId::new("01960000-0000-7000-8000-000000000010")),
            payload: TaskPayload::Tts(TtsTaskPayload {
                text: "Hello from StraviaWorker".to_owned(),
                voice: "af_heart".to_owned(),
                instructions: Some("Speak calmly".to_owned()),
                speed: Some(1.25),
                response_format: AudioFormat::Mp3,
                stream: true,
                engine_params: Some(json!({ "pitch": 0 })),
            }),
        };
        let tts_val = serde_json::to_value(&tts_submit).unwrap();
        assert_eq!(tts_val["timeout_ms"], json!(45_000));
        assert!(tts_val.get("deadline_at").is_none());
        assert_eq!(tts_val["payload"]["kind"], json!("tts"));
        assert_eq!(tts_val["payload"]["response_format"], json!("mp3"));
        assert_eq!(
            serde_json::from_value::<TaskSubmit>(tts_val).unwrap(),
            tts_submit
        );
        let tts_wire = serde_json::to_string(&tts_submit).unwrap();
        assert_eq!(
            serde_json::from_str::<TaskSubmit>(&tts_wire).unwrap(),
            tts_submit
        );

        let mut stt_grants = BTreeMap::new();
        stt_grants.insert("input".to_owned(), sample_presigned_grant());
        let stt_submit = TaskSubmit {
            task_id: TaskId::new("01960000-0000-7000-8000-000000000002"),
            engine_id: WorkerEngineId::new(ENGINE_ID_AUDIO_CPP),
            model_id: WorkerModelId::new("audiocpp/whisper_large_v3_turbo_q5_0"),
            timeout_ms: 120_000,
            transfer_grants: stt_grants,
            stream_id: None,
            payload: TaskPayload::Stt(SttTaskPayload {
                input_transfer_key: "input".to_owned(),
                input_mime_type: Some("audio/wav".to_owned()),
                filename: Some("meeting.wav".to_owned()),
                language: Some("en".to_owned()),
                languages: vec!["en".to_owned(), "zh".to_owned()],
                prompt: Some("Technical architecture review".to_owned()),
                keywords: vec!["Stravia".to_owned()],
                response_format: SttResponseFormat::VerboseJson,
                temperature: Some(0.25),
                timestamp_granularities: vec![
                    TimestampGranularity::Segment,
                    TimestampGranularity::Word,
                ],
                stream: true,
                include_logprobs: true,
                chunking_strategy: Some(json!({ "type": "server_vad", "silence_ms": 500 })),
                known_speaker_names: vec!["Alice".to_owned()],
                known_speaker_reference_keys: vec!["speaker_ref_0".to_owned()],
                engine_params: Some(json!({ "beam_size": 5 })),
            }),
        };
        let stt_val = serde_json::to_value(&stt_submit).unwrap();
        assert_eq!(stt_val["payload"]["kind"], json!("stt"));
        assert_eq!(stt_val["payload"]["response_format"], json!("verbose_json"));
        assert_eq!(
            serde_json::from_value::<TaskSubmit>(stt_val).unwrap(),
            stt_submit
        );
        let stt_wire = serde_json::to_string(&stt_submit).unwrap();
        assert_eq!(
            serde_json::from_str::<TaskSubmit>(&stt_wire).unwrap(),
            stt_submit
        );

        let media_submit = TaskSubmit {
            task_id: TaskId::new("01960000-0000-7000-8000-000000000003"),
            engine_id: WorkerEngineId::new("media.core"),
            model_id: WorkerModelId::new("local/ffmpeg_norm"),
            timeout_ms: 30_000,
            transfer_grants: BTreeMap::new(),
            stream_id: None,
            payload: TaskPayload::MediaPreprocess(MediaPreprocessTaskPayload {
                operation: "transcode_pcm16".to_owned(),
                input_transfer_key: "src".to_owned(),
                output_transfer_key: Some("dst".to_owned()),
                params: Some(json!({ "sample_rate_hz": 16_000, "channels": 1 })),
            }),
        };
        let media_val = serde_json::to_value(&media_submit).unwrap();
        assert_eq!(media_val["payload"]["kind"], json!("media_preprocess"));
        assert!(media_val.get("transfer_grants").is_none());
        assert_eq!(
            serde_json::from_value::<TaskSubmit>(media_val).unwrap(),
            media_submit
        );

        let custom_submit = TaskSubmit {
            task_id: TaskId::new("01960000-0000-7000-8000-000000000004"),
            engine_id: WorkerEngineId::new("vendor.custom"),
            model_id: WorkerModelId::new("local/custom_v1"),
            timeout_ms: 60_000,
            transfer_grants: BTreeMap::new(),
            stream_id: None,
            payload: TaskPayload::Custom {
                operation: "extract_features".to_owned(),
                params: json!({ "normalize": true }),
            },
        };
        let custom_val = serde_json::to_value(&custom_submit).unwrap();
        assert_eq!(custom_val["payload"]["kind"], json!("custom"));
        assert_eq!(
            serde_json::from_value::<TaskSubmit>(custom_val).unwrap(),
            custom_submit
        );
    }

    #[test]
    fn task_progress_cancel_finished_and_ack_roundtrip() {
        let delta_progress = TaskProgress {
            task_id: TaskId::new("task_1"),
            stage: TaskProgressStage::Running,
            completed: Some(3),
            total: Some(10),
            transcript_event: Some(TranscriptStreamEvent::Delta {
                delta: "hello ".to_owned(),
                logprobs: Some(json!([{ "token": "hello", "logprob": -0.05 }])),
            }),
        };
        let delta_val = serde_json::to_value(&delta_progress).unwrap();
        assert_eq!(
            delta_val["transcript_event"]["type"],
            json!("transcript.text.delta")
        );
        assert_eq!(
            serde_json::from_value::<TaskProgress>(delta_val).unwrap(),
            delta_progress
        );

        let segment_progress = TaskProgress {
            task_id: TaskId::new("task_1"),
            stage: TaskProgressStage::Running,
            completed: None,
            total: None,
            transcript_event: Some(TranscriptStreamEvent::Segment {
                id: Some("seg_0".to_owned()),
                text: "hello world".to_owned(),
                start_ms: 0,
                end_ms: 1_250,
                speaker: Some("Alice".to_owned()),
            }),
        };
        let seg_val = serde_json::to_value(&segment_progress).unwrap();
        assert_eq!(
            seg_val["transcript_event"]["type"],
            json!("transcript.text.segment")
        );
        assert_eq!(
            serde_json::from_value::<TaskProgress>(seg_val).unwrap(),
            segment_progress
        );

        let cancel = TaskCancel {
            task_id: TaskId::new("task_1"),
            reason: TaskCancelReason::CallerDisconnected,
        };
        let cancel_val = serde_json::to_value(&cancel).unwrap();
        assert_eq!(cancel_val["reason"], json!("caller_disconnected"));
        assert_eq!(
            serde_json::from_value::<TaskCancel>(cancel_val).unwrap(),
            cancel
        );

        let inline_finished = TaskFinished {
            task_id: TaskId::new("task_1"),
            outcome: TaskOutcome::Succeeded {
                output: TaskResultOutput::Inline {
                    payload: json!({ "text": "hello world" }),
                    content_type: Some("application/json".to_owned()),
                },
                usage: TaskUsageMetrics {
                    audio_duration_ms: Some(1_250),
                    input_characters: None,
                    image_count: None,
                    compute_duration_ms: Some(320),
                },
            },
        };
        let inline_val = serde_json::to_value(&inline_finished).unwrap();
        assert_eq!(inline_val["outcome"]["status"], json!("succeeded"));
        assert_eq!(inline_val["outcome"]["output"]["delivery"], json!("inline"));
        assert_eq!(
            serde_json::from_value::<TaskFinished>(inline_val).unwrap(),
            inline_finished
        );

        let upload_finished = TaskFinished {
            task_id: TaskId::new("task_2"),
            outcome: TaskOutcome::Succeeded {
                output: TaskResultOutput::UploadReceipt {
                    upload_receipt: UploadReceipt::new("01960000-0000-7000-8000-000000000099"),
                    content_type: Some("audio/mpeg".to_owned()),
                    size_bytes: Some(81_920),
                },
                usage: TaskUsageMetrics {
                    audio_duration_ms: Some(4_500),
                    input_characters: Some(128),
                    image_count: Some(0),
                    compute_duration_ms: Some(410),
                },
            },
        };
        let upload_val = serde_json::to_value(&upload_finished).unwrap();
        assert_eq!(
            upload_val["outcome"]["output"]["delivery"],
            json!("upload_receipt")
        );
        assert_eq!(
            serde_json::from_value::<TaskFinished>(upload_val).unwrap(),
            upload_finished
        );

        let streamed_finished = TaskFinished {
            task_id: TaskId::new("task_3"),
            outcome: TaskOutcome::Succeeded {
                output: TaskResultOutput::Streamed {
                    stream_id: StreamId::new("stream_42"),
                    total_bytes: 262_144,
                },
                usage: TaskUsageMetrics::default(),
            },
        };
        let streamed_val = serde_json::to_value(&streamed_finished).unwrap();
        assert_eq!(
            streamed_val["outcome"]["output"]["delivery"],
            json!("streamed")
        );
        assert_eq!(
            serde_json::from_value::<TaskFinished>(streamed_val).unwrap(),
            streamed_finished
        );

        let failed_finished = TaskFinished {
            task_id: TaskId::new("task_4"),
            outcome: TaskOutcome::Failed {
                error: TaskError::new(TaskErrorCode::SlotBusy, "all audio slots busy"),
            },
        };
        let failed_val = serde_json::to_value(&failed_finished).unwrap();
        assert_eq!(failed_val["outcome"]["status"], json!("failed"));
        assert_eq!(failed_val["outcome"]["error"]["code"], json!("slot_busy"));
        assert_eq!(
            serde_json::from_value::<TaskFinished>(failed_val).unwrap(),
            failed_finished
        );

        let ack = TaskAck {
            task_id: TaskId::new("task_4"),
        };
        let ack_val = serde_json::to_value(&ack).unwrap();
        assert_eq!(ack_val, json!({ "task_id": "task_4" }));
        assert_eq!(serde_json::from_value::<TaskAck>(ack_val).unwrap(), ack);
    }

    #[test]
    fn task_messages_ignore_unknown_future_fields() {
        let submit: TaskSubmit = serde_json::from_value(json!({
            "task_id": "task_future",
            "engine_id": "audio.cpp",
            "model_id": "audiocpp/kokoro",
            "timeout_ms": 15000,
            "future_priority": 10,
            "payload": {
                "kind": "tts",
                "text": "hi",
                "voice": "af_heart",
                "response_format": "future_codec",
                "future_pitch_curve": [1.0, 1.1]
            }
        }))
        .unwrap();
        assert_eq!(submit.timeout_ms, 15_000);
        match submit.payload {
            TaskPayload::Tts(tts) => {
                assert_eq!(tts.response_format, AudioFormat::Unknown);
                assert!(!tts.stream);
            }
            other => panic!("expected Tts payload, got {other:?}"),
        }

        let finished: TaskFinished = serde_json::from_value(json!({
            "task_id": "task_future",
            "future_trace_id": "trace_123",
            "outcome": {
                "status": "succeeded",
                "output": {
                    "delivery": "inline",
                    "payload": { "ok": true },
                    "future_checksum": "sha256:0000"
                }
            }
        }))
        .unwrap();
        match finished.outcome {
            TaskOutcome::Succeeded { usage, .. } => assert_eq!(usage, TaskUsageMetrics::default()),
            other => panic!("expected Succeeded outcome, got {other:?}"),
        }
    }

    #[test]
    fn task_submit_debug_redacts_embedded_transfer_grants() {
        let mut grants = BTreeMap::new();
        grants.insert("bearer_input".to_owned(), sample_bearer_grant());
        grants.insert("presigned_input".to_owned(), sample_presigned_grant());

        let submit = TaskSubmit {
            task_id: TaskId::new("task_secret_check"),
            engine_id: WorkerEngineId::new(ENGINE_ID_AUDIO_CPP),
            model_id: WorkerModelId::new("audiocpp/whisper"),
            timeout_ms: 30_000,
            transfer_grants: grants,
            stream_id: None,
            payload: TaskPayload::Custom {
                operation: "noop".to_owned(),
                params: json!({}),
            },
        };

        let debug_str = format!("{submit:?}");
        assert!(
            !debug_str.contains("secret_transfer_tok_999"),
            "bearer transfer token leaked in TaskSubmit Debug: {debug_str}"
        );
        assert!(
            !debug_str.contains("sig_secret_abc"),
            "presigned query signature leaked in TaskSubmit Debug: {debug_str}"
        );
        assert!(
            debug_str.contains(REDACTED_PLACEHOLDER),
            "expected redacted placeholder in TaskSubmit Debug: {debug_str}"
        );
    }
}
