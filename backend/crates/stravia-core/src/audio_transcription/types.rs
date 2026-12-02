//! Transport-agnostic DTOs for `POST /v1/audio/transcriptions` and hidden
//! internal STT bridge execution (Ticket 11).

use std::fmt;
use std::pin::Pin;
use std::task::{Context, Poll};

use bytes::Bytes;
use futures::Stream;
use serde::{Deserialize, Serialize};
use serde_json::json;
use stravia_runtime_contract::artifact::ArtifactId;
use stravia_runtime_contract::{CancellationToken, Deadline};
use stravia_worker_contract::{SttResponseFormat, TimestampGranularity};

use crate::interaction_observation::RunObserver;
use crate::rpm::RootRequest;

/// Structured metadata for an uploaded multipart audio file.
///
/// Recorded in Wire observation logs instead of raw audio binary bytes.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AudioPartMetadata {
    pub field_name: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub filename: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub declared_mime: Option<String>,
    pub sniffed_mime: String,
    pub size_bytes: u64,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub estimated_duration_ms: Option<i64>,
}

/// Parsed form fields for OpenAI-compatible `/v1/audio/transcriptions`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct AudioTranscriptionFormFields {
    pub model: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub language: Option<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub languages: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub prompt: Option<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub keywords: Vec<String>,
    pub response_format: SttResponseFormat,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub temperature: Option<f32>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub timestamp_granularities: Vec<TimestampGranularity>,
    #[serde(default)]
    pub stream: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub chunking_strategy: Option<serde_json::Value>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub include: Vec<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub known_speaker_names: Vec<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub known_speaker_references: Vec<String>,
}

impl Default for AudioTranscriptionFormFields {
    fn default() -> Self {
        Self {
            model: String::new(),
            language: None,
            languages: Vec::new(),
            prompt: None,
            keywords: Vec::new(),
            response_format: SttResponseFormat::Json,
            temperature: None,
            timestamp_granularities: Vec::new(),
            stream: false,
            chunking_strategy: None,
            include: Vec::new(),
            known_speaker_names: Vec::new(),
            known_speaker_references: Vec::new(),
        }
    }
}

impl AudioTranscriptionFormFields {
    /// Builds a structured JSON snapshot for Wire observation that strictly
    /// contains ONLY audio part metadata (never raw binary bytes) plus text form fields.
    pub fn to_redacted_wire_payload(&self, audio: &AudioPartMetadata) -> serde_json::Value {
        let mut fields = serde_json::Map::new();
        fields.insert("model".into(), json!(self.model));
        if let Some(language) = &self.language {
            fields.insert("language".into(), json!(language));
        }
        if !self.languages.is_empty() {
            fields.insert("languages".into(), json!(self.languages));
        }
        if let Some(prompt) = &self.prompt {
            fields.insert("prompt".into(), json!(prompt));
        }
        if !self.keywords.is_empty() {
            fields.insert("keywords".into(), json!(self.keywords));
        }
        fields.insert(
            "response_format".into(),
            json!(self.response_format.as_str()),
        );
        if let Some(temperature) = self.temperature {
            fields.insert("temperature".into(), json!(temperature));
        }
        if !self.timestamp_granularities.is_empty() {
            let grans: Vec<&str> = self
                .timestamp_granularities
                .iter()
                .map(|g| g.as_str())
                .collect();
            fields.insert("timestamp_granularities".into(), json!(grans));
        }
        fields.insert("stream".into(), json!(self.stream));
        if let Some(chunking_strategy) = &self.chunking_strategy {
            fields.insert("chunking_strategy".into(), chunking_strategy.clone());
        }
        if !self.include.is_empty() {
            fields.insert("include".into(), json!(self.include));
        }
        if !self.known_speaker_names.is_empty() {
            fields.insert(
                "known_speaker_names".into(),
                json!(self.known_speaker_names),
            );
        }
        if !self.known_speaker_references.is_empty() {
            // Never log raw speaker reference payloads; only count.
            fields.insert(
                "known_speaker_references_count".into(),
                json!(self.known_speaker_references.len()),
            );
        }

        json!({
            "multipart_audio_redacted": true,
            "file": audio,
            "fields": fields,
        })
    }
}

/// Complete validated gateway request referencing an ephemeral staged audio file.
#[derive(Debug, Clone)]
pub struct AudioTranscriptionRequest {
    pub request_id: String,
    pub fields: AudioTranscriptionFormFields,
    pub audio: AudioPartMetadata,
    pub ephemeral_key: String,
    pub sha256: String,
    pub request_headers: Vec<(String, String)>,
}

/// Request for hidden non-streaming transcription of an existing Principal artifact
/// (reused by Ticket 11 `audio-understanding(stt_bridge)`).
pub struct HiddenTranscriptionRequest {
    pub route_id: String,
    pub artifact_id: ArtifactId,
    pub input_mime_type: String,
    pub filename: Option<String>,
    pub estimated_duration_ms: Option<i64>,
    pub fields: AudioTranscriptionFormFields,
    pub(crate) root_request: RootRequest,
    pub(crate) observer: Option<RunObserver>,
    pub cancellation: CancellationToken,
    pub deadline: Deadline,
}

impl HiddenTranscriptionRequest {
    pub fn new(
        route_id: impl Into<String>,
        artifact_id: ArtifactId,
        input_mime_type: impl Into<String>,
        fields: AudioTranscriptionFormFields,
        cancellation: CancellationToken,
        deadline: Deadline,
    ) -> Self {
        Self {
            route_id: route_id.into(),
            artifact_id,
            input_mime_type: input_mime_type.into(),
            filename: None,
            estimated_duration_ms: None,
            fields,
            root_request: crate::rpm::current_root_request(),
            observer: None,
            cancellation,
            deadline,
        }
    }

    pub fn with_filename(mut self, filename: Option<String>) -> Self {
        self.filename = filename;
        self
    }

    pub fn with_estimated_duration_ms(mut self, duration_ms: Option<i64>) -> Self {
        self.estimated_duration_ms = duration_ms;
        self
    }

    #[allow(dead_code)] // Consumed by Ticket 11 audio-understanding(stt_bridge).
    pub(crate) fn with_root_request(mut self, root_request: RootRequest) -> Self {
        self.root_request = root_request;
        self
    }

    #[allow(dead_code)] // Consumed by Ticket 11 audio-understanding(stt_bridge).
    pub(crate) fn with_observer(mut self, observer: Option<RunObserver>) -> Self {
        self.observer = observer;
        self
    }
}

/// Result of a hidden non-streaming transcription.
#[derive(Debug, Clone)]
pub struct HiddenTranscriptionResult {
    pub text: String,
    pub raw_body: Bytes,
    pub content_type: String,
    pub audio_duration_ms: Option<i64>,
    pub worker_id: String,
    pub model_id: String,
}

/// Non-streaming transcription delivery payload.
#[derive(Debug, Clone)]
pub struct CompletedTranscription {
    pub content_type: String,
    pub body: Bytes,
    pub audio_duration_ms: Option<i64>,
}

/// OpenAI standard SSE events emitted when `stream = true`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "type")]
pub enum TranscriptionSseEvent {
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
        start: f64,
        end: f64,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        speaker: Option<String>,
    },
    #[serde(rename = "transcript.text.done")]
    Done {
        text: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        usage: Option<serde_json::Value>,
    },
}

impl TranscriptionSseEvent {
    pub fn event_name(&self) -> &'static str {
        match self {
            Self::Delta { .. } => "transcript.text.delta",
            Self::Segment { .. } => "transcript.text.segment",
            Self::Done { .. } => "transcript.text.done",
        }
    }

    pub fn to_sse_frame(&self) -> String {
        let data = serde_json::to_string(self).unwrap_or_else(|_| "{}".to_owned());
        format!("event: {}\ndata: {data}\n\n", self.event_name())
    }
}

/// Boxed SSE event stream carrying task cancellation and ephemeral cleanup on drop.
pub struct TranscriptionSseStream {
    inner:
        Pin<Box<dyn Stream<Item = Result<TranscriptionSseEvent, AudioTranscriptionError>> + Send>>,
}

impl TranscriptionSseStream {
    pub(crate) fn new<S>(stream: S) -> Self
    where
        S: Stream<Item = Result<TranscriptionSseEvent, AudioTranscriptionError>> + Send + 'static,
    {
        Self {
            inner: Box::pin(stream),
        }
    }
}

impl fmt::Debug for TranscriptionSseStream {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("TranscriptionSseStream").finish()
    }
}

impl Stream for TranscriptionSseStream {
    type Item = Result<TranscriptionSseEvent, AudioTranscriptionError>;

    fn poll_next(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Option<Self::Item>> {
        self.inner.as_mut().poll_next(cx)
    }
}

/// Transport-agnostic output of an audio transcription execution.
#[derive(Debug)]
pub enum AudioTranscriptionDelivery {
    Complete(CompletedTranscription),
    Stream(TranscriptionSseStream),
}

/// Typed, transport-agnostic errors for audio transcription.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum AudioTranscriptionError {
    #[error("{message}")]
    InvalidRequest {
        param: Option<String>,
        code: &'static str,
        message: String,
    },
    #[error("{message}")]
    UnsupportedParameter {
        param: Option<String>,
        message: String,
    },
    #[error("{message}")]
    PayloadTooLarge { max_bytes: u64, message: String },
    #[error("{message}")]
    Unauthorized { code: &'static str, message: String },
    #[error("{message}")]
    Forbidden { code: &'static str, message: String },
    #[error("{message}")]
    RateLimited {
        code: &'static str,
        message: String,
        retry_after_secs: Option<u64>,
    },
    #[error("{message}")]
    ServiceUnavailable { code: &'static str, message: String },
    #[error("{message}")]
    GatewayTimeout { code: &'static str, message: String },
    #[error("{0}")]
    Internal(String),
}

impl AudioTranscriptionError {
    pub fn unsupported_parameter(
        param: impl Into<Option<String>>,
        message: impl Into<String>,
    ) -> Self {
        Self::UnsupportedParameter {
            param: param.into(),
            message: message.into(),
        }
    }

    pub fn invalid_request(
        param: impl Into<Option<String>>,
        code: &'static str,
        message: impl Into<String>,
    ) -> Self {
        Self::InvalidRequest {
            param: param.into(),
            code,
            message: message.into(),
        }
    }

    pub const fn http_status_code(&self) -> u16 {
        match self {
            Self::InvalidRequest { .. } | Self::UnsupportedParameter { .. } => 400,
            Self::Unauthorized { .. } => 401,
            Self::Forbidden { .. } => 403,
            Self::PayloadTooLarge { .. } => 413,
            Self::RateLimited { .. } => 429,
            Self::ServiceUnavailable { .. } => 503,
            Self::GatewayTimeout { .. } => 504,
            Self::Internal(_) => 500,
        }
    }

    pub const fn error_type(&self) -> &'static str {
        match self {
            Self::InvalidRequest { .. }
            | Self::UnsupportedParameter { .. }
            | Self::PayloadTooLarge { .. } => "invalid_request_error",
            Self::Unauthorized { .. } => "authentication_error",
            Self::Forbidden { .. } => "permission_error",
            Self::RateLimited { .. } => "rate_limit_error",
            Self::ServiceUnavailable { .. } | Self::GatewayTimeout { .. } | Self::Internal(_) => {
                "server_error"
            }
        }
    }

    pub const fn error_code(&self) -> &'static str {
        match self {
            Self::InvalidRequest { code, .. } => code,
            Self::UnsupportedParameter { .. } => "unsupported_parameter",
            Self::PayloadTooLarge { .. } => "payload_too_large",
            Self::Unauthorized { code, .. } => code,
            Self::Forbidden { code, .. } => code,
            Self::RateLimited { code, .. } => code,
            Self::ServiceUnavailable { code, .. } => code,
            Self::GatewayTimeout { code, .. } => code,
            Self::Internal(_) => "internal_error",
        }
    }

    pub fn param(&self) -> Option<&str> {
        match self {
            Self::InvalidRequest { param, .. } | Self::UnsupportedParameter { param, .. } => {
                param.as_deref()
            }
            _ => None,
        }
    }

    pub fn retry_after_secs(&self) -> Option<u64> {
        match self {
            Self::RateLimited {
                retry_after_secs, ..
            } => *retry_after_secs,
            _ => None,
        }
    }

    pub fn to_openai_error_json(&self) -> serde_json::Value {
        json!({
            "error": {
                "message": self.to_string(),
                "type": self.error_type(),
                "param": self.param(),
                "code": self.error_code(),
            }
        })
    }
}
