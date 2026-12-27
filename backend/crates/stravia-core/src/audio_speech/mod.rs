//! Transport-agnostic Text-to-Speech (TTS) gateway & artifact execution service.
//!
//! Shared between:
//! - OpenAI-compatible `POST /v1/audio/speech` (mounted in `stravia-server` outside
//!   `CompressionLayer`, supporting both `stream_format = "audio"` and `"sse"`), and
//! - `StraviaGenerate(type: "speech")` (non-streaming execution into `ArtifactStore`
//!   via `PUT /worker/v1/transfers/{token}` with `ADR-0082` cancellation hooks).

use std::collections::{BTreeMap, HashSet};
use std::pin::Pin;
use std::sync::Arc;
use std::task::{Context, Poll};
use std::time::Duration;

use base64::Engine as _;
use base64::engine::general_purpose::STANDARD as BASE64_STANDARD;
use bytes::Bytes;
use futures::Stream;
use serde::{Deserialize, Serialize};
use stravia_runtime_contract::artifact::{ArtifactId, ArtifactSource};
use stravia_runtime_contract::model_turn::ModelTurnError;
use stravia_runtime_contract::protocol::ir::AiRequest;
use stravia_runtime_contract::{CancellationToken, Deadline, Principal};
use stravia_worker_contract::{
    AudioFormat, ModelCapabilityMetadata, STREAM_NAMESPACE_CORE_TTS, StreamControlMessage,
    TaskCancelReason, TaskError, TaskErrorCode, TaskId, TaskOutcome, TaskPayload, TaskResultOutput,
    TaskSubmit, TaskUsageMetrics, TtsTaskPayload,
};
use tokio::sync::mpsc;

use crate::Gateway;
use crate::db::models::{RouteConfig, RoutePurpose};
use crate::error::{GatewayError, project_media_gateway_error};
use crate::interaction_observation::{
    AdmissionFacts, ConfirmedUsage, FailureDiagnostic, IngressStart, RejectedOutcome, RunEvent,
    RunObserver, RunOutcome, RunStart,
};
use crate::model_turn::provider::{AttemptCostContext, AttemptObservation};
use crate::policy::PolicyRequestContext;
use crate::pricing::WorkerCostConfig;
use crate::proxy::security::{ClientCredential, Security};
use crate::router::RouteSelector;
use crate::router::selector::{
    AttemptFailureDisposition, RouteAttemptPolicy, SelectedTarget, selected_target_key,
};
use crate::rpm::RootRequest;
use stravia_worker::{
    IssueUploadGrantRequest, OpenStreamRequest, OpenedCoreStream, WorkerControlPlane,
    WorkerRuntimeView, WorkerStreamFrame, WorkerStreamOpenError,
};

pub const MAX_SPEECH_INPUT_CHARS: usize = 4096;
pub const MAX_SPEECH_INSTRUCTIONS_CHARS: usize = 4096;
pub const MIN_SPEECH_SPEED: f32 = 0.25;
pub const MAX_SPEECH_SPEED: f32 = 4.0;
const DEFAULT_STREAM_OPEN_ACK_TIMEOUT: Duration = Duration::from_secs(10);
const DEFAULT_STREAM_CONNECT_TIMEOUT: Duration = Duration::from_secs(15);
const DEFAULT_TASK_TIMEOUT_MS: u64 = 120_000;
const MAX_TASK_TIMEOUT_MS: u64 = 3_600_000;
const STREAM_FINISHED_JOIN_TIMEOUT: Duration = Duration::from_secs(5);
const STREAM_CHANNEL_CAPACITY: usize = 32;
const OUTPUT_TRANSFER_GRANT_KEY: &str = "output";

/// Accepts OpenAI's string voice (`"alloy"`) or object form (`{ "id": "alloy" }`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(untagged)]
pub enum VoiceInput {
    String(String),
    Object { id: String },
}

impl VoiceInput {
    pub fn as_str(&self) -> &str {
        match self {
            Self::String(s) => s.as_str(),
            Self::Object { id } => id.as_str(),
        }
    }
}

/// Output framing mode for `POST /v1/audio/speech`.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SpeechStreamFormat {
    #[default]
    Audio,
    Sse,
}

impl SpeechStreamFormat {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Audio => "audio",
            Self::Sse => "sse",
        }
    }
}

/// OpenAI-compatible `POST /v1/audio/speech` JSON request body.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct SpeechRequest {
    pub model: String,
    pub input: String,
    #[serde(default)]
    pub voice: Option<VoiceInput>,
    #[serde(default)]
    pub instructions: Option<String>,
    #[serde(default)]
    pub speed: Option<f32>,
    #[serde(default)]
    pub response_format: Option<String>,
    #[serde(default)]
    pub stream_format: Option<String>,
}

/// Reusable input contract for `StraviaGenerate(type: "speech")` (Ticket 09).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct SpeechArtifactRequest {
    pub text: String,
    #[serde(default)]
    pub voice: Option<VoiceInput>,
    #[serde(default)]
    pub instructions: Option<String>,
    #[serde(default)]
    pub speed: Option<f32>,
    #[serde(default)]
    pub format: Option<String>,
}

/// Completed artifact synthesis result returned to `StraviaGenerate(type: "speech")`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SpeechArtifactResult {
    pub artifact_id: ArtifactId,
    pub mime_type: String,
    pub size_bytes: u64,
    pub audio_duration_ms: Option<u64>,
    pub input_characters: i64,
    pub voice_used: String,
}

/// Operational voice routing defaults parsed from `worker_models.defaults_json`.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct WorkerTtsVoiceDefaults {
    #[serde(default)]
    pub default_voice: Option<String>,
    #[serde(default)]
    pub voice_aliases: BTreeMap<String, String>,
    #[serde(default)]
    pub fallback_unknown_voice_to_default: bool,
}

impl WorkerTtsVoiceDefaults {
    pub fn from_defaults_json(value: &serde_json::Value) -> Self {
        serde_json::from_value::<Self>(value.clone()).unwrap_or_default()
    }
}

/// Transport-agnostic structured error for TTS gateway & tool callers.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
#[error("{message}")]
pub struct AudioSpeechError {
    pub status_code: u16,
    pub error_type: &'static str,
    pub code: &'static str,
    pub param: Option<String>,
    pub message: String,
}

impl AudioSpeechError {
    pub fn unsupported_parameter(param: impl Into<String>, message: impl Into<String>) -> Self {
        Self {
            status_code: 400,
            error_type: "invalid_request_error",
            code: "unsupported_parameter",
            param: Some(param.into()),
            message: message.into(),
        }
    }

    pub fn invalid_request(param: Option<&str>, message: impl Into<String>) -> Self {
        Self {
            status_code: 400,
            error_type: "invalid_request_error",
            code: "invalid_request_error",
            param: param.map(str::to_owned),
            message: message.into(),
        }
    }

    pub fn unauthorized(code: &'static str, message: impl Into<String>) -> Self {
        Self {
            status_code: 401,
            error_type: "authentication_error",
            code,
            param: None,
            message: message.into(),
        }
    }

    pub fn forbidden(code: &'static str, message: impl Into<String>) -> Self {
        Self {
            status_code: 403,
            error_type: "permission_error",
            code,
            param: None,
            message: message.into(),
        }
    }

    pub fn not_found(code: &'static str, message: impl Into<String>) -> Self {
        Self {
            status_code: 404,
            error_type: "invalid_request_error",
            code,
            param: Some("model".to_owned()),
            message: message.into(),
        }
    }

    pub fn rate_limited(code: &'static str, message: impl Into<String>) -> Self {
        Self {
            status_code: 429,
            error_type: "rate_limit_error",
            code,
            param: None,
            message: message.into(),
        }
    }

    pub fn service_unavailable(code: &'static str, message: impl Into<String>) -> Self {
        Self {
            status_code: 503,
            error_type: "server_error",
            code,
            param: None,
            message: message.into(),
        }
    }

    pub fn bad_gateway(code: &'static str, message: impl Into<String>) -> Self {
        Self {
            status_code: 502,
            error_type: "server_error",
            code,
            param: None,
            message: message.into(),
        }
    }

    pub fn internal(message: impl Into<String>) -> Self {
        Self {
            status_code: 500,
            error_type: "server_error",
            code: "internal_error",
            param: None,
            message: message.into(),
        }
    }

    pub fn from_gateway_error(error: GatewayError) -> Self {
        let projection = project_media_gateway_error(error);
        Self {
            status_code: projection.status_code,
            error_type: projection.error_type,
            code: projection.code,
            param: None,
            message: projection.message,
        }
    }

    pub fn from_model_turn_error(error: ModelTurnError) -> Self {
        match error.code.as_str() {
            "worker_slot_busy" => Self::service_unavailable("worker_slot_busy", error.message),
            "worker_queue_full" => Self::rate_limited("worker_queue_full", error.message),
            "model_unavailable" | "no_eligible_target" => {
                Self::service_unavailable("model_unavailable", error.message)
            }
            "cancelled" => Self {
                status_code: 499,
                error_type: "invalid_request_error",
                code: "cancelled",
                param: None,
                message: error.message,
            },
            "deadline_exceeded" => Self {
                status_code: 504,
                error_type: "server_error",
                code: "deadline_exceeded",
                param: None,
                message: error.message,
            },
            _ => Self::bad_gateway("upstream_error", error.message),
        }
    }

    pub fn from_task_error(error: &TaskError) -> Self {
        match error.code {
            TaskErrorCode::UnsupportedParameter => Self {
                status_code: 400,
                error_type: "invalid_request_error",
                code: "unsupported_parameter",
                param: None,
                message: error.message.clone(),
            },
            TaskErrorCode::InvalidInput | TaskErrorCode::ContentRejected => {
                Self::invalid_request(None, error.message.clone())
            }
            TaskErrorCode::PayloadTooLarge => Self {
                status_code: 413,
                error_type: "invalid_request_error",
                code: "payload_too_large",
                param: None,
                message: error.message.clone(),
            },
            TaskErrorCode::SlotBusy | TaskErrorCode::QueueTimeout => {
                Self::service_unavailable("worker_slot_busy", error.message.clone())
            }
            TaskErrorCode::WorkerDraining | TaskErrorCode::ModelUnavailable => {
                Self::service_unavailable("model_unavailable", error.message.clone())
            }
            TaskErrorCode::EntitlementDenied | TaskErrorCode::CapabilityDisabled => {
                Self::forbidden("capability_disabled", error.message.clone())
            }
            TaskErrorCode::Cancelled => Self {
                status_code: 499,
                error_type: "invalid_request_error",
                code: "cancelled",
                param: None,
                message: error.message.clone(),
            },
            TaskErrorCode::EngineCrashed
            | TaskErrorCode::Oom
            | TaskErrorCode::ExecutionFailed
            | TaskErrorCode::TransferFailed
            | TaskErrorCode::InternalError
            | TaskErrorCode::Unknown => {
                Self::bad_gateway("worker_execution_failed", error.message.clone())
            }
        }
    }
}

/// Validated, normalized request shared by HTTP and artifact TTS paths.
#[derive(Debug, Clone, PartialEq)]
pub struct ValidatedSpeechRequest {
    pub model: String,
    pub input: String,
    pub input_characters: i64,
    pub voice: Option<VoiceInput>,
    pub require_voice: bool,
    pub instructions: Option<String>,
    pub speed: f32,
    pub response_format: AudioFormat,
    pub stream_format: SpeechStreamFormat,
}

/// Streaming byte source yielded by `SpeechDelivery::Stream`.
///
/// Dropping this stream immediately closes the bounded channel, causing the
/// background producer task to send `TaskCancel { reason: CallerDisconnected }`
/// and close the `core.tts` data stream without waiting for the next chunk.
pub struct SpeechByteStream {
    rx: mpsc::Receiver<Result<Bytes, AudioSpeechError>>,
}

impl Stream for SpeechByteStream {
    type Item = Result<Bytes, AudioSpeechError>;

    fn poll_next(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Option<Self::Item>> {
        self.rx.poll_recv(cx)
    }
}

/// Delivery payload returned by [`AudioSpeechService::execute_http_speech`].
pub enum SpeechDelivery {
    Stream {
        content_type: &'static str,
        stream: SpeechByteStream,
    },
    Buffered {
        content_type: &'static str,
        bytes: Bytes,
    },
}

impl SpeechDelivery {
    pub const fn content_type(&self) -> &'static str {
        match self {
            Self::Stream { content_type, .. } | Self::Buffered { content_type, .. } => content_type,
        }
    }
}

/// Parses `response_format` strictly; rejects unknown formats with `400 unsupported_parameter`.
pub fn parse_audio_format(raw: &str) -> Result<AudioFormat, AudioSpeechError> {
    match raw.trim() {
        "mp3" => Ok(AudioFormat::Mp3),
        "wav" => Ok(AudioFormat::Wav),
        "pcm" => Ok(AudioFormat::Pcm),
        "opus" => Ok(AudioFormat::Opus),
        "flac" => Ok(AudioFormat::Flac),
        "aac" => Ok(AudioFormat::Aac),
        other => Err(AudioSpeechError::unsupported_parameter(
            "response_format",
            format!("Unsupported response_format '{other}'"),
        )),
    }
}

/// Parses `stream_format` strictly; rejects unknown values with `400 unsupported_parameter`.
pub fn parse_stream_format(raw: &str) -> Result<SpeechStreamFormat, AudioSpeechError> {
    match raw.trim() {
        "audio" => Ok(SpeechStreamFormat::Audio),
        "sse" => Ok(SpeechStreamFormat::Sse),
        other => Err(AudioSpeechError::unsupported_parameter(
            "stream_format",
            format!("Unsupported stream_format '{other}'"),
        )),
    }
}

fn validate_speech_options(
    instructions: Option<&str>,
    speed: Option<f32>,
    format: Option<&str>,
) -> Result<(f32, AudioFormat), AudioSpeechError> {
    if let Some(instructions) = instructions {
        let count = instructions.chars().count();
        if count > MAX_SPEECH_INSTRUCTIONS_CHARS {
            return Err(AudioSpeechError::invalid_request(
                Some("instructions"),
                format!(
                    "instructions must be at most {MAX_SPEECH_INSTRUCTIONS_CHARS} characters (got {count})"
                ),
            ));
        }
    }
    let speed = speed.unwrap_or(1.0);
    if !speed.is_finite() || !(MIN_SPEECH_SPEED..=MAX_SPEECH_SPEED).contains(&speed) {
        return Err(AudioSpeechError::invalid_request(
            Some("speed"),
            format!("speed must be between {MIN_SPEECH_SPEED} and {MAX_SPEECH_SPEED}"),
        ));
    }
    let response_format = format.map_or(Ok(AudioFormat::Mp3), parse_audio_format)?;
    Ok((speed, response_format))
}

/// Validates an OpenAI `POST /v1/audio/speech` request before route/target dispatch.
pub fn validate_speech_request(
    req: &SpeechRequest,
) -> Result<ValidatedSpeechRequest, AudioSpeechError> {
    let model = req.model.trim();
    if model.is_empty() {
        return Err(AudioSpeechError::invalid_request(
            Some("model"),
            "model must not be empty",
        ));
    }
    let char_count = req.input.chars().count();
    if char_count == 0 {
        return Err(AudioSpeechError::invalid_request(
            Some("input"),
            "input must not be empty",
        ));
    }
    if char_count > MAX_SPEECH_INPUT_CHARS {
        return Err(AudioSpeechError::invalid_request(
            Some("input"),
            format!("input must be at most {MAX_SPEECH_INPUT_CHARS} characters (got {char_count})"),
        ));
    }
    let voice = req
        .voice
        .as_ref()
        .ok_or_else(|| AudioSpeechError::invalid_request(Some("voice"), "voice is required"))?;
    if voice.as_str().trim().is_empty() {
        return Err(AudioSpeechError::invalid_request(
            Some("voice"),
            "voice must not be empty",
        ));
    }
    let (speed, response_format) = validate_speech_options(
        req.instructions.as_deref(),
        req.speed,
        req.response_format.as_deref(),
    )?;
    let stream_format = match req.stream_format.as_deref() {
        Some(raw) => parse_stream_format(raw)?,
        None => SpeechStreamFormat::Audio,
    };

    Ok(ValidatedSpeechRequest {
        model: model.to_owned(),
        input: req.input.clone(),
        input_characters: char_count as i64,
        voice: Some(voice.clone()),
        require_voice: true,
        instructions: req.instructions.clone(),
        speed,
        response_format,
        stream_format,
    })
}

/// Validates a `StraviaGenerate(type: "speech")` artifact request (omitted `voice`
/// allowed, headless `pcm` forbidden).
pub fn validate_speech_artifact_request(
    route_id: &str,
    req: &SpeechArtifactRequest,
) -> Result<ValidatedSpeechRequest, AudioSpeechError> {
    let model = route_id.trim();
    if model.is_empty() {
        return Err(AudioSpeechError::invalid_request(
            Some("model"),
            "route_id must not be empty",
        ));
    }
    let char_count = req.text.chars().count();
    if req.text.trim().is_empty() {
        return Err(AudioSpeechError::invalid_request(
            Some("text"),
            "text must not be empty or whitespace",
        ));
    }
    if char_count > MAX_SPEECH_INPUT_CHARS {
        return Err(AudioSpeechError::invalid_request(
            Some("text"),
            format!("text must be at most {MAX_SPEECH_INPUT_CHARS} characters (got {char_count})"),
        ));
    }
    if req
        .voice
        .as_ref()
        .is_some_and(|voice| voice.as_str().trim().is_empty())
    {
        return Err(AudioSpeechError::invalid_request(
            Some("voice"),
            "voice must not be empty when provided",
        ));
    }
    let (speed, response_format) = validate_speech_options(
        req.instructions.as_deref(),
        req.speed,
        req.format.as_deref(),
    )?;
    if !matches!(
        response_format,
        AudioFormat::Mp3 | AudioFormat::Wav | AudioFormat::Opus | AudioFormat::Flac
    ) {
        return Err(AudioSpeechError::unsupported_parameter(
            "format",
            format!(
                "Format '{}' is not permitted for persisted speech artifacts; use mp3, wav, opus, or flac",
                response_format.as_str()
            ),
        ));
    }

    Ok(ValidatedSpeechRequest {
        model: model.to_owned(),
        input: req.text.clone(),
        input_characters: char_count as i64,
        voice: req.voice.clone(),
        require_voice: false,
        instructions: req.instructions.clone(),
        speed,
        response_format,
        stream_format: SpeechStreamFormat::Audio,
    })
}

/// Resolves the requested voice against a Worker model's native voices and operational defaults:
/// 1. Exact match in `capabilities.builtin_voices`
/// 2. Match in `defaults.voice_aliases`
/// 3. ONLY if `defaults.fallback_unknown_voice_to_default == true`: fallback to effective `default_voice`
/// 4. Otherwise Strict `400 unsupported_parameter`.
///
/// When `requested` is `None` and `!require_voice` (e.g. `StraviaGenerate(type: "speech")`),
/// resolves directly to effective `default_voice`.
pub fn resolve_voice(
    requested: Option<&VoiceInput>,
    require_voice: bool,
    capabilities: &ModelCapabilityMetadata,
    defaults: &WorkerTtsVoiceDefaults,
) -> Result<String, AudioSpeechError> {
    let effective_default = defaults
        .default_voice
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .or_else(|| {
            capabilities
                .default_voice
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty())
        });

    let Some(voice_input) = requested else {
        if require_voice {
            return Err(AudioSpeechError::invalid_request(
                Some("voice"),
                "voice is required",
            ));
        }
        return effective_default.map(str::to_owned).ok_or_else(|| {
            AudioSpeechError::unsupported_parameter(
                "voice",
                "Target TTS model has no default_voice configured",
            )
        });
    };

    let raw = voice_input.as_str().trim();
    if raw.is_empty() {
        return Err(AudioSpeechError::invalid_request(
            Some("voice"),
            "voice must not be empty",
        ));
    }

    // 1. Exact match in model's native voice list.
    if capabilities.builtin_voices.iter().any(|v| v == raw) {
        return Ok(raw.to_owned());
    }

    // 2. Match in worker_models.defaults_json.voice_aliases.
    if let Some(mapped) = defaults
        .voice_aliases
        .get(raw)
        .map(String::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        return Ok(mapped.to_owned());
    }

    // 3. Fallback to default_voice ONLY when explicitly opted in.
    if defaults.fallback_unknown_voice_to_default
        && let Some(default_voice) = effective_default
    {
        return Ok(default_voice.to_owned());
    }

    // 4. Strict 400 unsupported_parameter.
    Err(AudioSpeechError::unsupported_parameter(
        "voice",
        format!("Voice '{raw}' is not supported by the target model"),
    ))
}

/// Validates all strict Worker target capability constraints and returns the resolved voice ID.
pub fn validate_worker_target_capabilities(
    req: &ValidatedSpeechRequest,
    capabilities: &ModelCapabilityMetadata,
    defaults: &WorkerTtsVoiceDefaults,
) -> Result<String, AudioSpeechError> {
    if req.response_format == AudioFormat::Aac {
        return Err(AudioSpeechError::unsupported_parameter(
            "response_format",
            "Worker TTS targets do not support 'aac' response_format; supported formats are mp3, wav, pcm, opus, flac",
        ));
    }
    if req.response_format == AudioFormat::Unknown {
        return Err(AudioSpeechError::unsupported_parameter(
            "response_format",
            "Unsupported response_format",
        ));
    }
    if req.instructions.is_some() && !capabilities.supports_instructions {
        return Err(AudioSpeechError::unsupported_parameter(
            "instructions",
            "Target TTS model does not support style instructions",
        ));
    }
    if (req.speed - 1.0).abs() > f32::EPSILON && !capabilities.supports_speed {
        return Err(AudioSpeechError::unsupported_parameter(
            "speed",
            "Target TTS model does not support speed control",
        ));
    }
    if req.stream_format == SpeechStreamFormat::Sse && !capabilities.supports_streaming {
        return Err(AudioSpeechError::unsupported_parameter(
            "stream_format",
            "Target TTS model does not support streaming ('sse' stream_format requires a streaming model)",
        ));
    }
    resolve_voice(
        req.voice.as_ref(),
        req.require_voice,
        capabilities,
        defaults,
    )
}

/// Base64-encodes raw audio bytes (standard alphabet) for SSE deltas / inline payloads.
pub fn encode_audio_base64(bytes: &[u8]) -> String {
    BASE64_STANDARD.encode(bytes)
}

/// Base64-decodes standard-alphabet audio bytes.
pub fn decode_audio_base64(encoded: &str) -> Result<Vec<u8>, AudioSpeechError> {
    BASE64_STANDARD
        .decode(encoded)
        .map_err(|e| AudioSpeechError::internal(format!("Invalid base64 audio payload: {e}")))
}

/// Formats one binary audio chunk as an OpenAI-standard SSE `speech.audio.delta` event.
pub fn format_sse_audio_delta(chunk: &[u8]) -> Bytes {
    let encoded = encode_audio_base64(chunk);
    let payload = serde_json::json!({
        "type": "speech.audio.delta",
        "audio": encoded,
    });
    Bytes::from(format!("event: speech.audio.delta\ndata: {payload}\n\n"))
}

/// Formats the terminal OpenAI-standard SSE `speech.audio.done` event.
///
/// Local Worker TTS models have no token semantics, so token `usage` is omitted
/// on the wire while Platform observation records `input_characters` and
/// `audio_duration_ms`.
pub fn format_sse_audio_done() -> Bytes {
    Bytes::from_static(b"event: speech.audio.done\ndata: {\"type\":\"speech.audio.done\"}\n\n")
}

/// Owns the `ModelTurnStarted` / `ModelTurnFinished` lifecycle for one speech request.
struct SpeechTurnObservation {
    observer: Option<RunObserver>,
    model_turn_id: String,
    finished: bool,
}

impl SpeechTurnObservation {
    fn new(observer: Option<RunObserver>, route: &RouteConfig) -> Self {
        let id = observer
            .as_ref()
            .map(|_| {
                stravia_runtime_contract::identifier::new_type_id(
                    stravia_runtime_contract::identifier::prefix::TRN,
                )
            })
            .unwrap_or_default();
        if let Some(observer) = &observer {
            observer.record(RunEvent::ModelTurnStarted {
                retention_detached: false,
                model_turn_id: id.clone(),
                route_id: route.id.clone().into(),
                model_display_name: route.display_name.clone(),
                route_purpose: route.purpose,
                estimated_input_tokens: None,
            });
        }
        Self {
            observer,
            model_turn_id: id,
            finished: false,
        }
    }

    fn finish(&mut self, status: &str) {
        if self.finished {
            return;
        }
        self.finished = true;
        if let Some(observer) = &self.observer {
            observer.record(RunEvent::ModelTurnFinished {
                retention_detached: false,
                model_turn_id: self.model_turn_id.clone(),
                status: status.to_owned(),
            });
        }
    }
}

impl Drop for SpeechTurnObservation {
    fn drop(&mut self) {
        self.finish("failed");
    }
}

struct OwnedRunFinalizer {
    observer: Option<RunObserver>,
    finished: bool,
}

impl OwnedRunFinalizer {
    fn new(observer: Option<RunObserver>) -> Self {
        Self {
            observer,
            finished: false,
        }
    }

    fn finish(&mut self, status: &str, client_output_committed: bool, reason: Option<String>) {
        if self.finished {
            return;
        }
        self.finished = true;
        if let Some(observer) = &self.observer {
            observer.finish(RunOutcome {
                client_output_committed,
                delivery: None,
                delivery_completed_at: if status == "completed" {
                    Some(chrono::Utc::now().timestamp_millis())
                } else {
                    None
                },
                status: status.to_owned(),
                terminal_reason: reason,
                generation_node_id: None,
                generation_root_id: None,
            });
        }
    }
}

impl Drop for OwnedRunFinalizer {
    fn drop(&mut self) {
        self.finish("failed", false, Some("aborted".to_owned()));
    }
}

struct WorkerTargetContext {
    worker_id: String,
    worker_name: String,
    engine_id: String,
    model_id: String,
    capabilities: ModelCapabilityMetadata,
    defaults: WorkerTtsVoiceDefaults,
    worker_cost: WorkerCostConfig,
}

/// Core reusable TTS gateway and artifact execution service.
#[derive(Clone)]
pub struct AudioSpeechService {
    gateway: Gateway,
}

impl AudioSpeechService {
    pub fn new(gateway: Gateway) -> Self {
        Self { gateway }
    }

    /// Executes an OpenAI-compatible `POST /v1/audio/speech` request through the
    /// lightweight single-shot gateway pipeline (without `GenerationChain` / `InferenceRun`).
    pub async fn execute_http_speech(
        &self,
        raw_api_key: Option<&str>,
        request: SpeechRequest,
        cancellation: CancellationToken,
    ) -> Result<SpeechDelivery, AudioSpeechError> {
        let request_id = stravia_runtime_contract::identifier::new_type_id(
            stravia_runtime_contract::identifier::prefix::REQ,
        );
        let mut ingress_observer = self.gateway.observation.observe_ingress(IngressStart {
            id: request_id.clone(),
            method: "POST".to_owned(),
            path: "/v1/audio/speech".to_owned(),
            protocol: "openai_audio_speech_v1".to_owned(),
        });

        let validated = match validate_speech_request(&request) {
            Ok(v) => v,
            Err(err) => {
                ingress_observer.reject_pending(RejectedOutcome {
                    stage: "validation".to_owned(),
                    code: err.code.to_owned(),
                    status_code: err.status_code,
                    failure: Some(FailureDiagnostic::platform(
                        err.code,
                        &err.message,
                        err.status_code,
                    )),
                });
                return Err(err);
            }
        };
        ingress_observer.set_model(&validated.model);

        // 1. Authenticate Principal via Security.
        let credential = ClientCredential::from_secret(raw_api_key.map(str::to_owned));
        let security = Security::new(self.gateway.storage.auth());
        let authenticated = match security.authenticated_principal(&credential).await {
            Ok(auth) => auth,
            Err(err) => {
                let speech_err = AudioSpeechError::from_gateway_error(err);
                ingress_observer.reject_pending(RejectedOutcome {
                    stage: "auth".to_owned(),
                    code: speech_err.code.to_owned(),
                    status_code: speech_err.status_code,
                    failure: Some(FailureDiagnostic::platform(
                        speech_err.code,
                        &speech_err.message,
                        speech_err.status_code,
                    )),
                });
                return Err(speech_err);
            }
        };
        let principal = authenticated.principal.clone();
        let key_id = principal.api_key_id().expect("authenticated API key");
        ingress_observer.set_authenticated_source(key_id, &authenticated.api_key_name);
        ingress_observer
            .set_authenticated_project(&authenticated.project_id, &authenticated.project_name);

        // 2. Execution policy check (`PolicyResolver`).
        let policy_ctx =
            PolicyRequestContext::inference(key_id, &authenticated.project_id, &validated.model);
        let execution_policy = match self.gateway.policy_resolver.resolve(&policy_ctx).await {
            Ok(policy) => {
                if !policy.allows_route(&validated.model) {
                    let err = AudioSpeechError::forbidden(
                        "policy_route_denied",
                        "Requested route is denied by execution policy",
                    );
                    ingress_observer.reject_pending(RejectedOutcome {
                        stage: "policy".to_owned(),
                        code: err.code.to_owned(),
                        status_code: err.status_code,
                        failure: None,
                    });
                    return Err(err);
                }
                policy
            }
            Err(denial) => {
                let err = AudioSpeechError {
                    status_code: denial.status_code().as_u16(),
                    error_type: "permission_error",
                    code: "policy_denied",
                    param: None,
                    message: denial.message,
                };
                ingress_observer.reject_pending(RejectedOutcome {
                    stage: "policy".to_owned(),
                    code: denial.code,
                    status_code: err.status_code,
                    failure: None,
                });
                return Err(err);
            }
        };

        // 3. SpendLimit pre-check & Dual-Layer Root RPM admission.
        let rpm_limit = execution_policy.tighten_rpm_limit(authenticated.rpm_limit);
        let spend_limit_nanos =
            execution_policy.tighten_spend_limit(authenticated.spend_limit_nanos);

        if let Err(err) = self
            .gateway
            .check_spend_limits(
                authenticated.owner_user_id.as_deref(),
                &authenticated.project_id,
                authenticated.project_spend_limit_nanos,
                key_id,
                spend_limit_nanos,
            )
            .await
        {
            let code = match &err {
                GatewayError::ProjectSpendLimitReached => "project_spend_limit",
                GatewayError::UserSpendLimitReached => "user_spend_limit",
                _ => "spend_limit",
            };
            let speech_err = AudioSpeechError::from_gateway_error(err);
            ingress_observer.reject_pending(RejectedOutcome {
                stage: "admission".to_owned(),
                code: code.to_owned(),
                status_code: speech_err.status_code,
                failure: None,
            });
            return Err(speech_err);
        }
        if let Err(err) = self.gateway.acquire_root_rpm(
            authenticated.owner_user_id.as_deref(),
            authenticated.user_rpm_limit,
            &authenticated.project_id,
            authenticated.project_rpm_limit,
            &principal,
            rpm_limit,
        ) {
            let code = match &err {
                GatewayError::ProjectRpmExceeded { .. } => "project_rpm_limit",
                GatewayError::UserRpmExceeded { .. } => "user_rpm_limit",
                _ => "rpm_limit",
            };
            let speech_err = AudioSpeechError::from_gateway_error(err);
            ingress_observer.reject_pending(RejectedOutcome {
                stage: "admission".to_owned(),
                code: code.to_owned(),
                status_code: speech_err.status_code,
                failure: None,
            });
            return Err(speech_err);
        }

        // 4. Route lookup, authorization & strict RoutePurpose::AudioSpeech check.
        let route = {
            let guard = self.gateway.model_cache.load();
            guard
                .models()
                .iter()
                .find(|r| r.model_id == validated.model && r.is_enabled)
                .cloned()
        };
        let Some(route) = route else {
            let err = AudioSpeechError::not_found(
                "model_not_found",
                format!("Model '{}' not found", validated.model),
            );
            ingress_observer.reject_pending(RejectedOutcome {
                stage: "routing".to_owned(),
                code: err.code.to_owned(),
                status_code: err.status_code,
                failure: None,
            });
            return Err(err);
        };
        if let Err(err) = security.authorize_principal_model(&principal, &route).await {
            let speech_err = AudioSpeechError::from_gateway_error(err);
            ingress_observer.reject_pending(RejectedOutcome {
                stage: "auth".to_owned(),
                code: speech_err.code.to_owned(),
                status_code: speech_err.status_code,
                failure: None,
            });
            return Err(speech_err);
        }
        if route.purpose != Some(RoutePurpose::AudioSpeech) {
            let actual = route.purpose.map(|p| p.as_str()).unwrap_or("unspecified");
            let err = AudioSpeechError::invalid_request(
                Some("model"),
                format!(
                    "Route '{}' has purpose '{actual}', expected 'audio_speech'",
                    route.id
                ),
            );
            ingress_observer.reject_pending(RejectedOutcome {
                stage: "validation".to_owned(),
                code: err.code.to_owned(),
                status_code: err.status_code,
                failure: None,
            });
            return Err(err);
        }

        if let Err(error) = self.gateway.instance_window.admit_http().await {
            ingress_observer.reject_pending(RejectedOutcome {
                stage: "admission".into(),
                code: error.code().into(),
                status_code: error.status(),
                failure: None,
            });
            return Err(if error.status() == 429 {
                AudioSpeechError::rate_limited(error.code(), error.to_string())
            } else {
                AudioSpeechError::service_unavailable(error.code(), error.to_string())
            });
        }

        // 5. Admit lightweight single-shot RunObserver (no GenerationChain / InferenceRun).
        let run_observer = ingress_observer.admit(
            RunStart {
                id: request_id,
                principal: key_id.to_owned(),
                api_key_id: Some(key_id.to_owned()),
                api_key_name: Some(authenticated.api_key_name),
                route_id: route.id.to_string(),
                model_display_name: route.display_name.clone(),
                ingress_protocol: "openai_audio_speech_v1".to_owned(),
            },
            AdmissionFacts {
                client_request: Arc::new(AiRequest::new(route.id.to_string(), Vec::new())),
                has_new_user: false,
                has_matching_pending_tool_result: false,
                generation_root_id: None,
                generation_parent_id: None,
            },
        );
        let run_finalizer = OwnedRunFinalizer::new(Some(run_observer.clone()));
        let root_request = RootRequest::default();
        let deadline = Deadline::from_now(Duration::from_millis(DEFAULT_TASK_TIMEOUT_MS));

        self.execute_validated_http(
            &principal,
            &route,
            validated,
            Some(run_observer),
            Some(run_finalizer),
            &root_request,
            cancellation,
            deadline,
        )
        .await
    }

    /// Reusable non-streaming TTS execution into `ArtifactStore` for
    /// `StraviaGenerate(type: "speech")` (Ticket 09).
    ///
    /// Uses `PUT /worker/v1/transfers/{token}` so audio bytes stream directly from
    /// Worker to `ArtifactStore`, honors `ADR-0082` cancellation & deadlines, and
    /// records `AttemptObservation` + physical unit billing.
    pub async fn execute_speech_to_artifact(
        &self,
        principal: &Principal,
        route_id: &str,
        request: SpeechArtifactRequest,
        cancellation: CancellationToken,
        deadline: Deadline,
    ) -> Result<SpeechArtifactResult, AudioSpeechError> {
        self.execute_speech_to_artifact_observed(
            principal,
            route_id,
            request,
            None,
            None,
            cancellation,
            deadline,
        )
        .await
    }

    /// Crate-internal variant of [`Self::execute_speech_to_artifact`] accepting
    /// an outer `RunObserver` and `RootRequest` (for `StraviaGenerate(type: "speech")`).
    #[allow(clippy::too_many_arguments)]
    pub(crate) async fn execute_speech_to_artifact_observed(
        &self,
        principal: &Principal,
        route_id: &str,
        request: SpeechArtifactRequest,
        observer: Option<RunObserver>,
        root_request: Option<&RootRequest>,
        cancellation: CancellationToken,
        deadline: Deadline,
    ) -> Result<SpeechArtifactResult, AudioSpeechError> {
        let validated = validate_speech_artifact_request(route_id, &request)?;
        let route = {
            let guard = self.gateway.model_cache.load();
            guard
                .models()
                .iter()
                .find(|r| {
                    (r.id == validated.model || r.model_id == validated.model) && r.is_enabled
                })
                .cloned()
        }
        .ok_or_else(|| {
            AudioSpeechError::not_found(
                "model_not_found",
                format!("Route '{}' not found or disabled", validated.model),
            )
        })?;

        if route.purpose != Some(RoutePurpose::AudioSpeech) {
            let actual = route.purpose.map(|p| p.as_str()).unwrap_or("unspecified");
            return Err(AudioSpeechError::invalid_request(
                Some("model"),
                format!(
                    "Route '{}' has purpose '{actual}', expected 'audio_speech'",
                    route.id
                ),
            ));
        }

        let owned_root;
        let root = match root_request {
            Some(r) => r,
            None => {
                owned_root = RootRequest::default();
                &owned_root
            }
        };

        let mut turn_obs = SpeechTurnObservation::new(observer.clone(), &route);
        let selector = self.build_selector();
        let mut excluded = HashSet::new();
        let mut saw_non_worker_target = false;

        'targets: loop {
            let mut policy = match selector
                .select_independent_with_worker_queue(
                    &self.gateway.model_cache,
                    &self.gateway.rpm_admission,
                    root,
                    principal,
                    &route.id,
                    0,
                    false,
                    observer.as_ref(),
                    &excluded,
                    &HashSet::new(),
                    &cancellation,
                    &deadline,
                )
                .await
            {
                Ok(policy) => policy,
                Err(_) if saw_non_worker_target => {
                    return Err(AudioSpeechError::unsupported_parameter(
                        "model",
                        "Non-worker audio_speech targets are not yet supported by this gateway endpoint",
                    ));
                }
                Err(err) => return Err(AudioSpeechError::from_model_turn_error(err)),
            };

            let Some(selected) = policy.next_healthy() else {
                if saw_non_worker_target {
                    return Err(AudioSpeechError::unsupported_parameter(
                        "model",
                        "Non-worker audio_speech targets are not yet supported by this gateway endpoint",
                    ));
                }
                return Err(AudioSpeechError::service_unavailable(
                    "no_eligible_target",
                    "No eligible target available for audio_speech route",
                ));
            };
            let target_key = selected_target_key(&selected);
            if selected.destination.as_worker().is_none() {
                saw_non_worker_target = true;
                policy.skip_current();
                excluded.insert(target_key);
                continue 'targets;
            }

            let target_ctx = self.load_worker_target_context(&selected).await?;
            let resolved_voice = validate_worker_target_capabilities(
                &validated,
                &target_ctx.capabilities,
                &target_ctx.defaults,
            )?;

            loop {
                if self
                    .gateway
                    .rpm_admission
                    .try_record_worker_send_if_limited(&selected.destination)
                    .is_err()
                {
                    policy.skip_current();
                    excluded.insert(target_key);
                    continue 'targets;
                }

                let attempt = self.start_worker_attempt(
                    observer.clone(),
                    &turn_obs.model_turn_id,
                    &selected,
                    &target_ctx,
                    &route,
                    "worker_tts_artifact",
                );

                match self
                    .run_non_streaming_worker_task(
                        principal,
                        &target_ctx,
                        &validated,
                        &resolved_voice,
                        &cancellation,
                        &deadline,
                    )
                    .await
                {
                    Ok(NonStreamingOutcome::Uploaded {
                        artifact_id,
                        mime_type,
                        size_bytes,
                        usage,
                    }) => {
                        let audio_duration_ms = match usage.audio_duration_ms {
                            Some(ms) => Some(ms),
                            None => match self.read_artifact_bytes(principal, &artifact_id).await {
                                Ok(bytes) => {
                                    crate::audio_transcription::container::sniff_audio_duration_ms(
                                        &bytes, size_bytes,
                                    )
                                    .and_then(|ms| u64::try_from(ms).ok())
                                }
                                Err(err) => {
                                    tracing::debug!(
                                        artifact_id = %artifact_id.as_str(),
                                        error = %err.message,
                                        "failed to read speech artifact bytes for duration sniffing"
                                    );
                                    None
                                }
                            },
                        };
                        let confirmed = ConfirmedUsage {
                            input_characters: Some(validated.input_characters),
                            audio_duration_ms: audio_duration_ms
                                .map(|v| i64::try_from(v).unwrap_or(i64::MAX)),
                            ..Default::default()
                        };
                        attempt.confirm_confirmed_usage(confirmed);
                        attempt.finish("completed", Some(200), None, None, None);
                        record_worker_success(&mut policy, &selected).await;
                        turn_obs.finish("completed");
                        return Ok(SpeechArtifactResult {
                            artifact_id,
                            mime_type,
                            size_bytes,
                            audio_duration_ms,
                            input_characters: validated.input_characters,
                            voice_used: resolved_voice,
                        });
                    }
                    Ok(NonStreamingOutcome::Inline { .. }) => {
                        let err = TaskError::new(
                            TaskErrorCode::TransferFailed,
                            "Worker returned inline payload instead of upload_receipt for artifact speech task",
                        );
                        attempt.finish(
                            "failed",
                            Some(502),
                            Some(err.code.as_str().to_owned()),
                            None,
                            None,
                        );
                        match record_worker_fail(&mut policy, &selected, &err, false) {
                            AttemptFailureDisposition::RetrySame { delay } => {
                                wait_retry_delay(delay, &cancellation, &deadline).await?;
                                continue;
                            }
                            AttemptFailureDisposition::TryNextTarget => {
                                excluded.insert(target_key);
                                continue 'targets;
                            }
                            AttemptFailureDisposition::Stop => {
                                return Err(AudioSpeechError::from_task_error(&err));
                            }
                        }
                    }
                    Err(task_err) => {
                        let status = AudioSpeechError::from_task_error(&task_err).status_code;
                        attempt.finish(
                            if task_err.code == TaskErrorCode::Cancelled {
                                "cancelled"
                            } else {
                                "failed"
                            },
                            Some(status),
                            Some(task_err.code.as_str().to_owned()),
                            None,
                            None,
                        );
                        match record_worker_fail(&mut policy, &selected, &task_err, false) {
                            AttemptFailureDisposition::RetrySame { delay } => {
                                wait_retry_delay(delay, &cancellation, &deadline).await?;
                                continue;
                            }
                            AttemptFailureDisposition::TryNextTarget => {
                                excluded.insert(target_key);
                                continue 'targets;
                            }
                            AttemptFailureDisposition::Stop => {
                                return Err(AudioSpeechError::from_task_error(&task_err));
                            }
                        }
                    }
                }
            }
        }
    }

    #[allow(clippy::too_many_arguments)]
    async fn execute_validated_http(
        &self,
        principal: &Principal,
        route: &RouteConfig,
        validated: ValidatedSpeechRequest,
        observer: Option<RunObserver>,
        mut run_finalizer: Option<OwnedRunFinalizer>,
        root: &RootRequest,
        cancellation: CancellationToken,
        deadline: Deadline,
    ) -> Result<SpeechDelivery, AudioSpeechError> {
        let mut turn_obs = SpeechTurnObservation::new(observer.clone(), route);
        let selector = self.build_selector();
        let mut excluded = HashSet::new();
        let mut saw_non_worker_target = false;

        'targets: loop {
            let mut policy = match selector
                .select_independent_with_worker_queue(
                    &self.gateway.model_cache,
                    &self.gateway.rpm_admission,
                    root,
                    principal,
                    &route.id,
                    0,
                    false,
                    observer.as_ref(),
                    &excluded,
                    &HashSet::new(),
                    &cancellation,
                    &deadline,
                )
                .await
            {
                Ok(policy) => policy,
                Err(_) if saw_non_worker_target => {
                    return Err(AudioSpeechError::unsupported_parameter(
                        "model",
                        "Non-worker audio_speech targets are not yet supported by this gateway endpoint",
                    ));
                }
                Err(err) => return Err(AudioSpeechError::from_model_turn_error(err)),
            };

            let Some(selected) = policy.next_healthy() else {
                if saw_non_worker_target {
                    return Err(AudioSpeechError::unsupported_parameter(
                        "model",
                        "Non-worker audio_speech targets are not yet supported by this gateway endpoint",
                    ));
                }
                return Err(AudioSpeechError::service_unavailable(
                    "no_eligible_target",
                    "No eligible target available for audio_speech route",
                ));
            };
            let target_key = selected_target_key(&selected);
            if selected.destination.as_worker().is_none() {
                saw_non_worker_target = true;
                policy.skip_current();
                excluded.insert(target_key);
                continue 'targets;
            }

            let target_ctx = self.load_worker_target_context(&selected).await?;
            let resolved_voice = validate_worker_target_capabilities(
                &validated,
                &target_ctx.capabilities,
                &target_ctx.defaults,
            )?;

            loop {
                if self
                    .gateway
                    .rpm_admission
                    .try_record_worker_send_if_limited(&selected.destination)
                    .is_err()
                {
                    policy.skip_current();
                    excluded.insert(target_key);
                    continue 'targets;
                }

                let attempt = self.start_worker_attempt(
                    observer.clone(),
                    &turn_obs.model_turn_id,
                    &selected,
                    &target_ctx,
                    route,
                    if validated.stream_format == SpeechStreamFormat::Sse {
                        "worker_tts_sse"
                    } else if target_ctx.capabilities.supports_streaming {
                        "worker_tts_stream"
                    } else {
                        "worker_tts_transfer"
                    },
                );

                if target_ctx.capabilities.supports_streaming {
                    match self
                        .try_start_streaming_attempt(
                            &target_ctx,
                            &validated,
                            &resolved_voice,
                            &cancellation,
                            &deadline,
                        )
                        .await
                    {
                        Ok(StartedStreamingAttempt {
                            task_id,
                            first_chunk,
                            eof_audio_duration_ms,
                            stream_already_eof,
                            opened_stream,
                            task_handle,
                        }) => {
                            // First audio chunk received -> Client Output Commit boundary!
                            let first_chunk_ms = Some(attempt.elapsed_ms());
                            attempt.record_first_token();
                            if let Some(obs) = &observer {
                                obs.record(RunEvent::ClientOutputCommitted);
                            }

                            let content_type = match validated.stream_format {
                                SpeechStreamFormat::Audio => validated.response_format.mime_type(),
                                SpeechStreamFormat::Sse => "text/event-stream",
                            };

                            let (tx, rx) = mpsc::channel(STREAM_CHANNEL_CAPACITY);
                            let registry = self.gateway.worker_control_plane.clone();
                            let worker_id = target_ctx.worker_id.clone();
                            let stream_format = validated.stream_format;
                            let input_characters = validated.input_characters;
                            let finalizer = run_finalizer.take();

                            tokio::spawn(async move {
                                drive_committed_tts_stream(
                                    tx,
                                    registry,
                                    worker_id,
                                    task_id,
                                    stream_format,
                                    input_characters,
                                    first_chunk,
                                    eof_audio_duration_ms,
                                    stream_already_eof,
                                    opened_stream,
                                    task_handle,
                                    cancellation,
                                    policy,
                                    selected,
                                    attempt,
                                    turn_obs,
                                    finalizer,
                                    first_chunk_ms,
                                )
                                .await;
                            });

                            return Ok(SpeechDelivery::Stream {
                                content_type,
                                stream: SpeechByteStream { rx },
                            });
                        }
                        Err(task_err) => {
                            // Failed BEFORE first byte committed to client -> eligible for retry/failover!
                            let status = AudioSpeechError::from_task_error(&task_err).status_code;
                            attempt.finish(
                                if task_err.code == TaskErrorCode::Cancelled {
                                    "cancelled"
                                } else {
                                    "failed"
                                },
                                Some(status),
                                Some(task_err.code.as_str().to_owned()),
                                None,
                                None,
                            );
                            match record_worker_fail(&mut policy, &selected, &task_err, false) {
                                AttemptFailureDisposition::RetrySame { delay } => {
                                    wait_retry_delay(delay, &cancellation, &deadline).await?;
                                    continue;
                                }
                                AttemptFailureDisposition::TryNextTarget => {
                                    excluded.insert(target_key);
                                    continue 'targets;
                                }
                                AttemptFailureDisposition::Stop => {
                                    if let Some(mut fin) = run_finalizer.take() {
                                        fin.finish(
                                            if task_err.code == TaskErrorCode::Cancelled {
                                                "cancelled"
                                            } else {
                                                "failed"
                                            },
                                            false,
                                            Some(task_err.code.as_str().to_owned()),
                                        );
                                    }
                                    return Err(AudioSpeechError::from_task_error(&task_err));
                                }
                            }
                        }
                    }
                } else {
                    // Non-streaming Worker model (`stream_format == "audio"` guaranteed by validation).
                    match self
                        .run_non_streaming_worker_task(
                            principal,
                            &target_ctx,
                            &validated,
                            &resolved_voice,
                            &cancellation,
                            &deadline,
                        )
                        .await
                    {
                        Ok(outcome) => {
                            let (bytes, usage) = match outcome {
                                NonStreamingOutcome::Uploaded {
                                    artifact_id, usage, ..
                                } => {
                                    let bytes =
                                        self.read_artifact_bytes(principal, &artifact_id).await?;
                                    (bytes, usage)
                                }
                                NonStreamingOutcome::Inline { bytes, usage } => (bytes, usage),
                            };

                            let first_byte_ms = Some(attempt.elapsed_ms());
                            attempt.record_first_token();
                            if let Some(obs) = &observer {
                                obs.record(RunEvent::ClientOutputCommitted);
                            }
                            let confirmed = ConfirmedUsage {
                                input_characters: Some(validated.input_characters),
                                audio_duration_ms: usage
                                    .audio_duration_ms
                                    .map(|v| i64::try_from(v).unwrap_or(i64::MAX)),
                                ..Default::default()
                            };
                            attempt.confirm_confirmed_usage(confirmed);
                            attempt.finish("completed", Some(200), None, first_byte_ms, None);
                            record_worker_success(&mut policy, &selected).await;
                            turn_obs.finish("completed");
                            if let Some(mut fin) = run_finalizer.take() {
                                fin.finish("completed", true, None);
                            }

                            return Ok(SpeechDelivery::Buffered {
                                content_type: validated.response_format.mime_type(),
                                bytes,
                            });
                        }
                        Err(task_err) => {
                            let status = AudioSpeechError::from_task_error(&task_err).status_code;
                            attempt.finish(
                                if task_err.code == TaskErrorCode::Cancelled {
                                    "cancelled"
                                } else {
                                    "failed"
                                },
                                Some(status),
                                Some(task_err.code.as_str().to_owned()),
                                None,
                                None,
                            );
                            match record_worker_fail(&mut policy, &selected, &task_err, false) {
                                AttemptFailureDisposition::RetrySame { delay } => {
                                    wait_retry_delay(delay, &cancellation, &deadline).await?;
                                    continue;
                                }
                                AttemptFailureDisposition::TryNextTarget => {
                                    excluded.insert(target_key);
                                    continue 'targets;
                                }
                                AttemptFailureDisposition::Stop => {
                                    if let Some(mut fin) = run_finalizer.take() {
                                        fin.finish(
                                            if task_err.code == TaskErrorCode::Cancelled {
                                                "cancelled"
                                            } else {
                                                "failed"
                                            },
                                            false,
                                            Some(task_err.code.as_str().to_owned()),
                                        );
                                    }
                                    return Err(AudioSpeechError::from_task_error(&task_err));
                                }
                            }
                        }
                    }
                }
            }
        }
    }

    fn build_selector(&self) -> RouteSelector {
        RouteSelector::new(
            self.gateway.storage.clone(),
            self.gateway.cache_affinity.clone(),
            self.gateway.generation_chains.continuation_lookup(),
            self.gateway.route_policy_state.clone(),
            self.gateway.custom_currency.clone(),
        )
        .with_worker_runtime_view(self.gateway.worker_control_plane.clone())
    }

    async fn load_worker_target_context(
        &self,
        selected: &SelectedTarget,
    ) -> Result<WorkerTargetContext, AudioSpeechError> {
        let Some((worker_id, engine_id, model_id)) = selected.destination.as_worker() else {
            return Err(AudioSpeechError::unsupported_parameter(
                "model",
                "Non-worker audio_speech targets are not yet supported by this gateway endpoint",
            ));
        };

        let worker = self
            .gateway
            .storage
            .workers()
            .get_worker(worker_id.as_str())
            .await
            .map_err(|e| AudioSpeechError::internal(format!("failed to load worker: {e}")))?
            .ok_or_else(|| {
                AudioSpeechError::service_unavailable(
                    "model_unavailable",
                    format!("Worker '{}' not found", worker_id.as_str()),
                )
            })?;

        let persisted_model = self
            .gateway
            .storage
            .workers()
            .get_worker_model(worker_id.as_str(), engine_id.as_str(), model_id.as_str())
            .await
            .map_err(|e| AudioSpeechError::internal(format!("failed to load worker model: {e}")))?;

        let runtime_snapshot = self
            .gateway
            .worker_control_plane
            .worker_runtime_state(worker_id.as_str());

        let live_caps = runtime_snapshot.as_ref().and_then(|snap| {
            snap.models
                .iter()
                .find(|m| {
                    m.engine_id.as_str() == engine_id.as_str()
                        && m.model_id.as_str() == model_id.as_str()
                })
                .map(|m| m.capabilities.clone())
        });

        let capabilities = live_caps
            .or_else(|| persisted_model.as_ref().map(|m| m.capabilities.clone()))
            .ok_or_else(|| {
                AudioSpeechError::service_unavailable(
                    "model_unavailable",
                    format!(
                        "Worker model '{}/{}' metadata unavailable",
                        engine_id.as_str(),
                        model_id.as_str()
                    ),
                )
            })?;

        let defaults = persisted_model
            .as_ref()
            .map(|m| WorkerTtsVoiceDefaults::from_defaults_json(&m.defaults_json))
            .unwrap_or_default();

        let model_cost_str = persisted_model
            .as_ref()
            .and_then(|m| m.cost_config_json.as_ref())
            .map(|v| v.to_string());
        let worker_cost_str = worker.cost_config_json.as_ref().map(|v| v.to_string());
        let worker_cost =
            WorkerCostConfig::resolve(model_cost_str.as_deref(), worker_cost_str.as_deref())
                .unwrap_or(WorkerCostConfig::Untracked);

        Ok(WorkerTargetContext {
            worker_id: worker_id.as_str().to_owned(),
            worker_name: worker.name,
            engine_id: engine_id.as_str().to_owned(),
            model_id: model_id.as_str().to_owned(),
            capabilities,
            defaults,
            worker_cost,
        })
    }

    #[allow(clippy::too_many_arguments)]
    fn start_worker_attempt(
        &self,
        observer: Option<RunObserver>,
        model_turn_id: &str,
        selected: &SelectedTarget,
        target_ctx: &WorkerTargetContext,
        route: &RouteConfig,
        protocol: &str,
    ) -> AttemptObservation {
        let cost_basis = target_ctx.worker_cost.cost_basis();
        AttemptObservation::new_worker(
            observer,
            model_turn_id.to_owned(),
            selected_target_key(selected),
            target_ctx.worker_id.clone(),
            target_ctx.worker_name.clone(),
            target_ctx.engine_id.clone(),
            target_ctx.model_id.clone(),
            protocol.to_owned(),
            format!("worker://{}", target_ctx.worker_id),
            AttemptCostContext {
                pricing: None,
                worker_cost: Some(target_ctx.worker_cost.clone()),
                cost_basis,
                billing: route.billing.clone(),
                billable: true,
                currency: self.gateway.custom_currency_snapshot(),
                route_purpose: route.purpose,
            },
        )
    }

    async fn try_start_streaming_attempt(
        &self,
        target_ctx: &WorkerTargetContext,
        validated: &ValidatedSpeechRequest,
        resolved_voice: &str,
        cancellation: &CancellationToken,
        deadline: &Deadline,
    ) -> Result<StartedStreamingAttempt, TaskError> {
        if cancellation.is_cancelled() {
            return Err(TaskError::new(
                TaskErrorCode::Cancelled,
                "Request cancelled",
            ));
        }

        let task_id = TaskId::new(stravia_runtime_contract::identifier::new_type_id(
            stravia_runtime_contract::identifier::prefix::TSK,
        ));
        let timeout_ms = remaining_timeout_ms(deadline);

        let open_req = OpenStreamRequest {
            namespace: STREAM_NAMESPACE_CORE_TTS.to_owned(),
            stream_id: None,
            task_id: Some(task_id.clone()),
            ttl_ms: None,
            params: Some(serde_json::json!({
                "response_format": validated.response_format.as_str(),
            })),
            metadata: None,
        };

        let mut opened_stream = self
            .gateway
            .worker_stream_broker
            .open_core_stream(
                self.gateway.worker_control_plane.as_ref(),
                &target_ctx.worker_id,
                open_req,
                DEFAULT_STREAM_OPEN_ACK_TIMEOUT,
                DEFAULT_STREAM_CONNECT_TIMEOUT,
            )
            .await
            .map_err(stream_open_error_to_task_error)?;

        let submit = TaskSubmit {
            task_id: task_id.clone(),
            engine_id: target_ctx.engine_id.clone().into(),
            model_id: target_ctx.model_id.clone().into(),
            timeout_ms,
            transfer_grants: BTreeMap::new(),
            stream_id: Some(opened_stream.stream_id.clone()),
            payload: TaskPayload::Tts(TtsTaskPayload {
                text: validated.input.clone(),
                voice: resolved_voice.to_owned(),
                instructions: validated.instructions.clone(),
                speed: Some(validated.speed),
                response_format: validated.response_format,
                stream: true,
                engine_params: None,
            }),
        };

        let mut task_handle = match self
            .gateway
            .worker_control_plane
            .submit_task(&target_ctx.worker_id, submit)
            .await
        {
            Ok(h) => h,
            Err(err) => {
                let _ = opened_stream.stream.sink.close().await;
                return Err(err.to_task_error());
            }
        };

        // Wait for the first binary audio chunk BEFORE committing to the client.
        // Any failure before the first byte leaves `client_output_committed == false`
        // so the router can fail over cleanly to another Worker target.
        let mut eof_audio_duration_ms: Option<u64> = None;
        loop {
            tokio::select! {
                biased;
                _ = cancellation.cancelled() => {
                    let _ = self
                        .gateway
                        .worker_control_plane
                        .cancel_task(&target_ctx.worker_id, &task_id, TaskCancelReason::CallerDisconnected)
                        .await;
                    let _ = opened_stream.stream.sink.close().await;
                    return Err(TaskError::new(TaskErrorCode::Cancelled, "Caller disconnected"));
                }
                () = deadline.wait() => {
                    let _ = self
                        .gateway
                        .worker_control_plane
                        .cancel_task(&target_ctx.worker_id, &task_id, TaskCancelReason::ExecutionTimeout)
                        .await;
                    let _ = opened_stream.stream.sink.close().await;
                    return Err(TaskError::new(TaskErrorCode::QueueTimeout, "Speech task deadline exceeded"));
                }
                outcome = &mut task_handle.finished => {
                    let _ = opened_stream.stream.sink.close().await;
                    match outcome {
                        Ok(TaskOutcome::Failed { error }) => return Err(error),
                        Ok(TaskOutcome::Succeeded { .. }) => {
                            return Err(TaskError::new(
                                TaskErrorCode::ExecutionFailed,
                                "Worker finished streaming TTS task without producing audio chunks",
                            ));
                        }
                        Err(_) => {
                            return Err(TaskError::new(
                                TaskErrorCode::ExecutionFailed,
                                "Worker control channel closed before first audio chunk",
                            ));
                        }
                    }
                }
                frame = opened_stream.stream.source.recv() => {
                    match frame {
                        Ok(Some(WorkerStreamFrame::Binary(chunk))) if !chunk.is_empty() => {
                            return Ok(StartedStreamingAttempt {
                                task_id,
                                first_chunk: Some(chunk),
                                eof_audio_duration_ms,
                                stream_already_eof: false,
                                opened_stream,
                                task_handle,
                            });
                        }
                        Ok(Some(WorkerStreamFrame::Binary(_))) => {
                            // Ignore empty binary keepalive frames.
                        }
                        Ok(Some(WorkerStreamFrame::Text(text))) => {
                            if let Ok(ctrl) = serde_json::from_str::<StreamControlMessage>(&text) {
                                match ctrl {
                                    StreamControlMessage::StreamMeta(_) => {}
                                    StreamControlMessage::StreamError(err) => {
                                        let _ = opened_stream.stream.sink.close().await;
                                        return Err(err.error);
                                    }
                                    StreamControlMessage::StreamEof(eof) => {
                                        eof_audio_duration_ms = eof.audio_duration_ms;
                                        return Ok(StartedStreamingAttempt {
                                            task_id,
                                            first_chunk: None,
                                            eof_audio_duration_ms,
                                            stream_already_eof: true,
                                            opened_stream,
                                            task_handle,
                                        });
                                    }
                                }
                            }
                        }
                        Ok(None) => {
                            // Stream closed before first audio chunk; check if TaskFinished carries the exact error.
                            let _ = opened_stream.stream.sink.close().await;
                            if let Ok(Ok(TaskOutcome::Failed { error })) =
                                tokio::time::timeout(Duration::from_secs(2), &mut task_handle.finished).await
                            {
                                return Err(error);
                            }
                            return Err(TaskError::new(
                                TaskErrorCode::ExecutionFailed,
                                "Worker closed core.tts stream before sending audio data",
                            ));
                        }
                        Err(err) => {
                            let _ = opened_stream.stream.sink.close().await;
                            return Err(TaskError::new(
                                TaskErrorCode::ExecutionFailed,
                                format!("core.tts stream read error before first chunk: {err}"),
                            ));
                        }
                    }
                }
            }
        }
    }

    async fn run_non_streaming_worker_task(
        &self,
        principal: &Principal,
        target_ctx: &WorkerTargetContext,
        validated: &ValidatedSpeechRequest,
        resolved_voice: &str,
        cancellation: &CancellationToken,
        deadline: &Deadline,
    ) -> Result<NonStreamingOutcome, TaskError> {
        if cancellation.is_cancelled() {
            return Err(TaskError::new(
                TaskErrorCode::Cancelled,
                "Request cancelled",
            ));
        }

        let task_id = TaskId::new(stravia_runtime_contract::identifier::new_type_id(
            stravia_runtime_contract::identifier::prefix::TSK,
        ));
        let timeout_ms = remaining_timeout_ms(deadline);
        let allowed_mime_prefixes = if validated.response_format == AudioFormat::Pcm {
            vec!["audio/".to_owned(), "application/octet-stream".to_owned()]
        } else {
            vec!["audio/".to_owned()]
        };

        let issued_upload = self
            .gateway
            .worker_transfer_service
            .issue_upload_grant(IssueUploadGrantRequest {
                worker_id: target_ctx.worker_id.clone(),
                task_id: task_id.as_str().to_owned(),
                principal: principal.continuation_key(),
                max_bytes: None,
                allowed_mime_prefixes,
                ttl_ms: None,
            })
            .await
            .map_err(|err| {
                TaskError::new(
                    TaskErrorCode::TransferFailed,
                    format!("failed to issue upload transfer grant: {err}"),
                )
            })?;

        let mut transfer_grants = BTreeMap::new();
        transfer_grants.insert(OUTPUT_TRANSFER_GRANT_KEY.to_owned(), issued_upload.grant);

        let submit = TaskSubmit {
            task_id: task_id.clone(),
            engine_id: target_ctx.engine_id.clone().into(),
            model_id: target_ctx.model_id.clone().into(),
            timeout_ms,
            transfer_grants,
            stream_id: None,
            payload: TaskPayload::Tts(TtsTaskPayload {
                text: validated.input.clone(),
                voice: resolved_voice.to_owned(),
                instructions: validated.instructions.clone(),
                speed: Some(validated.speed),
                response_format: validated.response_format,
                stream: false,
                engine_params: None,
            }),
        };

        let task_handle = self
            .gateway
            .worker_control_plane
            .submit_task(&target_ctx.worker_id, submit)
            .await
            .map_err(|e| e.to_task_error())?;

        let outcome = tokio::select! {
            biased;
            _ = cancellation.cancelled() => {
                let _ = self
                    .gateway
                    .worker_control_plane
                    .cancel_task(&target_ctx.worker_id, &task_id, TaskCancelReason::CallerDisconnected)
                    .await;
                return Err(TaskError::new(TaskErrorCode::Cancelled, "Caller disconnected"));
            }
            () = deadline.wait() => {
                let _ = self
                    .gateway
                    .worker_control_plane
                    .cancel_task(&target_ctx.worker_id, &task_id, TaskCancelReason::ExecutionTimeout)
                    .await;
                return Err(TaskError::new(TaskErrorCode::QueueTimeout, "Speech task deadline exceeded"));
            }
            res = task_handle.finished => {
                res.map_err(|_| TaskError::new(
                    TaskErrorCode::ExecutionFailed,
                    "Worker control channel closed while awaiting task result",
                ))?
            }
        };

        match outcome {
            TaskOutcome::Failed { error } => Err(error),
            TaskOutcome::Succeeded { output, usage } => match output {
                TaskResultOutput::UploadReceipt {
                    upload_receipt,
                    content_type,
                    size_bytes,
                } => {
                    let grant = self
                        .gateway
                        .storage
                        .workers()
                        .get_transfer_grant_by_upload_receipt(upload_receipt.as_str())
                        .await
                        .map_err(|e| {
                            TaskError::new(
                                TaskErrorCode::TransferFailed,
                                format!("failed to look up upload receipt: {e}"),
                            )
                        })?
                        .ok_or_else(|| {
                            TaskError::new(
                                TaskErrorCode::TransferFailed,
                                "upload_receipt not found",
                            )
                        })?;

                    if grant.worker_id != target_ctx.worker_id || grant.task_id != task_id.as_str()
                    {
                        return Err(TaskError::new(
                            TaskErrorCode::TransferFailed,
                            "upload_receipt does not match worker/task",
                        ));
                    }

                    let artifact_id =
                        grant
                            .result_artifact_id
                            .map(ArtifactId::new)
                            .ok_or_else(|| {
                                TaskError::new(
                                    TaskErrorCode::TransferFailed,
                                    "upload_receipt has no associated artifact_id",
                                )
                            })?;

                    let (resolved_mime, resolved_size) = if let Some(store) =
                        self.gateway.artifact_store.as_ref()
                        && let Ok(Some(meta)) =
                            store.inspect_metadata(principal, &artifact_id).await
                    {
                        (meta.mime_type, meta.size)
                    } else {
                        (
                            content_type.unwrap_or_else(|| {
                                validated.response_format.mime_type().to_owned()
                            }),
                            size_bytes.unwrap_or(0),
                        )
                    };

                    Ok(NonStreamingOutcome::Uploaded {
                        artifact_id,
                        mime_type: resolved_mime,
                        size_bytes: resolved_size,
                        usage,
                    })
                }
                TaskResultOutput::Inline { payload, .. } => {
                    let b64 = payload
                        .get("audio_base64")
                        .and_then(serde_json::Value::as_str)
                        .or_else(|| payload.as_str())
                        .ok_or_else(|| {
                            TaskError::new(
                                TaskErrorCode::ExecutionFailed,
                                "Inline TTS payload missing base64 audio data",
                            )
                        })?;
                    let decoded = BASE64_STANDARD.decode(b64).map_err(|e| {
                        TaskError::new(
                            TaskErrorCode::ExecutionFailed,
                            format!("Invalid base64 in inline TTS payload: {e}"),
                        )
                    })?;
                    Ok(NonStreamingOutcome::Inline {
                        bytes: Bytes::from(decoded),
                        usage,
                    })
                }
                TaskResultOutput::Streamed { .. } => Err(TaskError::new(
                    TaskErrorCode::ExecutionFailed,
                    "Non-streaming TTS task returned unexpected Streamed output",
                )),
            },
        }
    }

    async fn read_artifact_bytes(
        &self,
        principal: &Principal,
        artifact_id: &ArtifactId,
    ) -> Result<Bytes, AudioSpeechError> {
        let store = self
            .gateway
            .artifact_store
            .as_ref()
            .ok_or_else(|| AudioSpeechError::internal("ArtifactStore is unavailable"))?;
        let opened = store.open(principal, artifact_id).await.map_err(|e| {
            AudioSpeechError::internal(format!("Failed to open audio artifact: {e}"))
        })?;
        let _guard = opened.guard;
        match opened.source {
            ArtifactSource::LocalPath(path) => {
                let bytes = tokio::fs::read(&path).await.map_err(|e| {
                    AudioSpeechError::internal(format!("Failed to read local audio artifact: {e}"))
                })?;
                Ok(Bytes::from(bytes))
            }
            ArtifactSource::HttpsUrl(url) => {
                let resp = self
                    .gateway
                    .http_client
                    .get(&url)
                    .send()
                    .await
                    .map_err(|e| {
                        AudioSpeechError::internal(format!(
                            "Failed to fetch remote audio artifact: {e}"
                        ))
                    })?;
                if !resp.status().is_success() {
                    return Err(AudioSpeechError::internal(format!(
                        "Remote audio artifact fetch returned status {}",
                        resp.status()
                    )));
                }
                resp.bytes().await.map_err(|e| {
                    AudioSpeechError::internal(format!(
                        "Failed to read remote audio artifact body: {e}"
                    ))
                })
            }
        }
    }
}

enum NonStreamingOutcome {
    Uploaded {
        artifact_id: ArtifactId,
        mime_type: String,
        size_bytes: u64,
        usage: TaskUsageMetrics,
    },
    Inline {
        bytes: Bytes,
        usage: TaskUsageMetrics,
    },
}

struct StartedStreamingAttempt {
    task_id: TaskId,
    first_chunk: Option<Bytes>,
    eof_audio_duration_ms: Option<u64>,
    stream_already_eof: bool,
    opened_stream: OpenedCoreStream,
    task_handle: stravia_worker::WorkerTaskHandle,
}

#[allow(clippy::too_many_arguments)]
async fn drive_committed_tts_stream(
    tx: mpsc::Sender<Result<Bytes, AudioSpeechError>>,
    registry: Arc<WorkerControlPlane>,
    worker_id: String,
    task_id: TaskId,
    stream_format: SpeechStreamFormat,
    input_characters: i64,
    first_chunk: Option<Bytes>,
    mut eof_audio_duration_ms: Option<u64>,
    stream_already_eof: bool,
    mut opened_stream: OpenedCoreStream,
    mut task_handle: stravia_worker::WorkerTaskHandle,
    cancellation: CancellationToken,
    mut policy: RouteAttemptPolicy,
    selected: SelectedTarget,
    attempt: AttemptObservation,
    mut turn_obs: SpeechTurnObservation,
    mut run_finalizer: Option<OwnedRunFinalizer>,
    first_chunk_ms: Option<i64>,
) {
    // Send the already-received first audio chunk immediately.
    if let Some(chunk) = first_chunk {
        let out = match stream_format {
            SpeechStreamFormat::Audio => chunk,
            SpeechStreamFormat::Sse => format_sse_audio_delta(&chunk),
        };
        if tx.send(Ok(out)).await.is_err() {
            cancel_committed_stream(
                &registry,
                &worker_id,
                &task_id,
                &mut opened_stream,
                attempt,
                &mut turn_obs,
                &mut run_finalizer,
            )
            .await;
            return;
        }
    }

    let mut stream_err: Option<TaskError> = None;

    if !stream_already_eof {
        loop {
            tokio::select! {
                biased;
                _ = tx.closed() => {
                    cancel_committed_stream(
                        &registry,
                        &worker_id,
                        &task_id,
                        &mut opened_stream,
                        attempt,
                        &mut turn_obs,
                        &mut run_finalizer,
                    )
                    .await;
                    return;
                }
                _ = cancellation.cancelled() => {
                    cancel_committed_stream(
                        &registry,
                        &worker_id,
                        &task_id,
                        &mut opened_stream,
                        attempt,
                        &mut turn_obs,
                        &mut run_finalizer,
                    )
                    .await;
                    return;
                }
                frame = opened_stream.stream.source.recv() => {
                    match frame {
                        Ok(Some(WorkerStreamFrame::Binary(chunk))) => {
                            if chunk.is_empty() {
                                continue;
                            }
                            let out = match stream_format {
                                SpeechStreamFormat::Audio => chunk,
                                SpeechStreamFormat::Sse => format_sse_audio_delta(&chunk),
                            };
                            if tx.send(Ok(out)).await.is_err() {
                                cancel_committed_stream(
                                    &registry,
                                    &worker_id,
                                    &task_id,
                                    &mut opened_stream,
                                    attempt,
                                    &mut turn_obs,
                                    &mut run_finalizer,
                                )
                                .await;
                                return;
                            }
                        }
                        Ok(Some(WorkerStreamFrame::Text(text))) => {
                            if let Ok(ctrl) = serde_json::from_str::<StreamControlMessage>(&text) {
                                match ctrl {
                                    StreamControlMessage::StreamMeta(_) => {}
                                    StreamControlMessage::StreamEof(eof) => {
                                        eof_audio_duration_ms = eof.audio_duration_ms;
                                        break;
                                    }
                                    StreamControlMessage::StreamError(err) => {
                                        stream_err = Some(err.error);
                                        break;
                                    }
                                }
                            }
                        }
                        Ok(None) => break,
                        Err(err) => {
                            stream_err = Some(TaskError::new(
                                TaskErrorCode::ExecutionFailed,
                                format!("core.tts stream read error: {err}"),
                            ));
                            break;
                        }
                    }
                }
            }
        }
    }

    let _ = opened_stream.stream.sink.close().await;

    if let Some(err) = stream_err {
        let speech_err = AudioSpeechError::from_task_error(&err);
        attempt.finish(
            "failed",
            Some(speech_err.status_code),
            Some(err.code.as_str().to_owned()),
            first_chunk_ms,
            None,
        );
        // Client output was already committed: record failure for cooldown tracking, never failover.
        let _ = record_worker_fail(&mut policy, &selected, &err, true);
        turn_obs.finish("failed");
        if let Some(mut fin) = run_finalizer.take() {
            fin.finish("failed", true, Some(err.code.as_str().to_owned()));
        }
        let _ = tx.send(Err(speech_err)).await;
        return;
    }

    // Join TaskFinished to capture final TaskUsageMetrics (`audio_duration_ms`).
    let mut final_audio_duration_ms = eof_audio_duration_ms;
    if let Ok(Ok(outcome)) =
        tokio::time::timeout(STREAM_FINISHED_JOIN_TIMEOUT, &mut task_handle.finished).await
    {
        match outcome {
            TaskOutcome::Succeeded { usage, .. } => {
                if usage.audio_duration_ms.is_some() {
                    final_audio_duration_ms = usage.audio_duration_ms;
                }
            }
            TaskOutcome::Failed { error } => {
                let speech_err = AudioSpeechError::from_task_error(&error);
                attempt.finish(
                    "failed",
                    Some(speech_err.status_code),
                    Some(error.code.as_str().to_owned()),
                    first_chunk_ms,
                    None,
                );
                let _ = record_worker_fail(&mut policy, &selected, &error, true);
                turn_obs.finish("failed");
                if let Some(mut fin) = run_finalizer.take() {
                    fin.finish("failed", true, Some(error.code.as_str().to_owned()));
                }
                let _ = tx.send(Err(speech_err)).await;
                return;
            }
        }
    }

    let confirmed = ConfirmedUsage {
        input_characters: Some(input_characters),
        audio_duration_ms: final_audio_duration_ms.map(|v| i64::try_from(v).unwrap_or(i64::MAX)),
        ..Default::default()
    };
    attempt.confirm_confirmed_usage(confirmed);
    attempt.finish("completed", Some(200), None, first_chunk_ms, None);
    record_worker_success(&mut policy, &selected).await;
    turn_obs.finish("completed");
    if let Some(mut fin) = run_finalizer.take() {
        fin.finish("completed", true, None);
    }

    if stream_format == SpeechStreamFormat::Sse {
        let _ = tx.send(Ok(format_sse_audio_done())).await;
    }
}

async fn cancel_committed_stream(
    registry: &Arc<WorkerControlPlane>,
    worker_id: &str,
    task_id: &TaskId,
    opened_stream: &mut OpenedCoreStream,
    attempt: AttemptObservation,
    turn_obs: &mut SpeechTurnObservation,
    run_finalizer: &mut Option<OwnedRunFinalizer>,
) {
    let _ = registry
        .cancel_task(worker_id, task_id, TaskCancelReason::CallerDisconnected)
        .await;
    let _ = opened_stream.stream.sink.close().await;
    attempt.finish(
        "cancelled",
        Some(499),
        Some("caller_disconnected".to_owned()),
        None,
        None,
    );
    turn_obs.finish("cancelled");
    if let Some(mut fin) = run_finalizer.take() {
        fin.finish("cancelled", true, Some("caller_disconnected".to_owned()));
    }
}

async fn wait_retry_delay(
    delay: Duration,
    cancellation: &CancellationToken,
    deadline: &Deadline,
) -> Result<(), AudioSpeechError> {
    if delay.is_zero() {
        return Ok(());
    }
    tokio::select! {
        biased;
        _ = cancellation.cancelled() => Err(AudioSpeechError {
            status_code: 499,
            error_type: "invalid_request_error",
            code: "cancelled",
            param: None,
            message: "Request cancelled".to_owned(),
        }),
        () = deadline.wait() => Err(AudioSpeechError {
            status_code: 504,
            error_type: "server_error",
            code: "deadline_exceeded",
            param: None,
            message: "Request deadline exceeded".to_owned(),
        }),
        () = tokio::time::sleep(delay) => Ok(()),
    }
}

async fn record_worker_success(policy: &mut RouteAttemptPolicy, selected: &SelectedTarget) {
    let target_key = selected_target_key(selected);
    policy
        .state()
        .record_success(policy.context(), &target_key, policy.current_epoch())
        .await;
    policy.accept_current();
}

fn record_worker_fail(
    policy: &mut RouteAttemptPolicy,
    selected: &SelectedTarget,
    error: &TaskError,
    client_output_committed: bool,
) -> AttemptFailureDisposition {
    let now_ms = chrono::Utc::now().timestamp_millis().max(0) as u64;
    let jitter_sample: f64 = rand::random();
    policy.record_worker_failure(
        selected,
        error,
        client_output_committed,
        now_ms,
        jitter_sample,
    )
}

fn remaining_timeout_ms(deadline: &Deadline) -> u64 {
    deadline
        .remaining()
        .as_millis()
        .clamp(1, MAX_TASK_TIMEOUT_MS as u128) as u64
}

fn stream_open_error_to_task_error(err: WorkerStreamOpenError) -> TaskError {
    match err {
        WorkerStreamOpenError::Dispatch(dispatch) => dispatch.to_task_error(),
        WorkerStreamOpenError::StreamConnectTimeout { .. } => {
            TaskError::new(TaskErrorCode::QueueTimeout, err.to_string())
        }
        WorkerStreamOpenError::InvalidInput(msg) => {
            TaskError::new(TaskErrorCode::InvalidInput, msg)
        }
        WorkerStreamOpenError::UnsupportedNamespace(ns) => TaskError::new(
            TaskErrorCode::CapabilityDisabled,
            format!("Unsupported stream namespace '{ns}'"),
        ),
        WorkerStreamOpenError::ConsumerClosed { .. } => {
            TaskError::new(TaskErrorCode::ExecutionFailed, err.to_string())
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::pricing::{BillingConfig, BillingOutcome, CurrencyKind, bill};
    use rust_decimal::Decimal;

    #[test]
    fn speech_options_match_across_direct_and_artifact_requests() {
        let mut request = SpeechRequest {
            model: "tts".into(),
            input: "hello".into(),
            voice: Some(VoiceInput::String("alloy".into())),
            instructions: None,
            speed: None,
            response_format: None,
            stream_format: None,
        };
        let validate_both = |req: &SpeechRequest| {
            let artifact = SpeechArtifactRequest {
                text: req.input.clone(),
                voice: req.voice.clone(),
                instructions: req.instructions.clone(),
                speed: req.speed,
                format: req.response_format.clone(),
            };
            [
                validate_speech_request(req),
                validate_speech_artifact_request(&req.model, &artifact),
            ]
        };
        for result in validate_both(&request) {
            let validated = result.unwrap();
            assert_eq!(validated.speed, 1.0);
            assert_eq!(validated.response_format, AudioFormat::Mp3);
        }
        request.instructions = Some("声".repeat(MAX_SPEECH_INSTRUCTIONS_CHARS));
        request.speed = Some(MAX_SPEECH_SPEED);
        request.response_format = Some(" wav ".into());
        for result in validate_both(&request) {
            let validated = result.unwrap();
            assert_eq!(validated.instructions, request.instructions);
            assert_eq!(validated.speed, MAX_SPEECH_SPEED);
            assert_eq!(validated.response_format, AudioFormat::Wav);
        }

        request.response_format = Some("invalid".into());
        request.speed = Some(MAX_SPEECH_SPEED + 1.0);
        request.instructions.as_mut().unwrap().push('声');
        for result in validate_both(&request) {
            assert_eq!(result.unwrap_err().param.as_deref(), Some("instructions"));
        }
        request.instructions = None;
        for result in validate_both(&request) {
            assert_eq!(result.unwrap_err().param.as_deref(), Some("speed"));
        }
        request.speed = None;
        for result in validate_both(&request) {
            assert_eq!(
                result.unwrap_err().param.as_deref(),
                Some("response_format")
            );
        }
    }

    fn sample_caps(
        streaming: bool,
        instructions: bool,
        speed: bool,
        voices: &[&str],
        default_voice: Option<&str>,
    ) -> ModelCapabilityMetadata {
        ModelCapabilityMetadata {
            supports_streaming: streaming,
            supports_instructions: instructions,
            supports_speed: speed,
            builtin_voices: voices.iter().map(|s| (*s).to_owned()).collect(),
            default_voice: default_voice.map(str::to_owned),
            ..Default::default()
        }
    }

    #[test]
    fn voice_resolution_priority_native_then_alias_then_fallback_flag() {
        let caps = sample_caps(
            true,
            false,
            false,
            &["af_heart", "af_bella"],
            Some("af_heart"),
        );
        let mut aliases = BTreeMap::new();
        aliases.insert("alloy".to_owned(), "af_bella".to_owned());
        // Alias with same name as native voice must NOT override native voice.
        aliases.insert("af_heart".to_owned(), "af_bella".to_owned());

        let defaults_strict = WorkerTtsVoiceDefaults {
            default_voice: Some("af_heart".to_owned()),
            voice_aliases: aliases.clone(),
            fallback_unknown_voice_to_default: false,
        };

        // 1. Native exact match wins over alias.
        assert_eq!(
            resolve_voice(
                Some(&VoiceInput::String("af_heart".to_owned())),
                true,
                &caps,
                &defaults_strict
            )
            .unwrap(),
            "af_heart"
        );

        // 2. Alias match (both string and `{ id }` object form).
        assert_eq!(
            resolve_voice(
                Some(&VoiceInput::String("alloy".to_owned())),
                true,
                &caps,
                &defaults_strict
            )
            .unwrap(),
            "af_bella"
        );
        assert_eq!(
            resolve_voice(
                Some(&VoiceInput::Object {
                    id: "alloy".to_owned()
                }),
                true,
                &caps,
                &defaults_strict
            )
            .unwrap(),
            "af_bella"
        );

        // 3. Unknown voice with fallback=false -> Strict 400 unsupported_parameter.
        let err = resolve_voice(
            Some(&VoiceInput::String("unknown_voice".to_owned())),
            true,
            &caps,
            &defaults_strict,
        )
        .unwrap_err();
        assert_eq!(err.status_code, 400);
        assert_eq!(err.code, "unsupported_parameter");
        assert_eq!(err.param.as_deref(), Some("voice"));

        // 4. Unknown voice with fallback=true -> falls back to default_voice.
        let defaults_fallback = WorkerTtsVoiceDefaults {
            default_voice: Some("af_bella".to_owned()),
            voice_aliases: aliases,
            fallback_unknown_voice_to_default: true,
        };
        assert_eq!(
            resolve_voice(
                Some(&VoiceInput::String("unknown_voice".to_owned())),
                true,
                &caps,
                &defaults_fallback
            )
            .unwrap(),
            "af_bella"
        );

        // 5. Omitted voice when require_voice=false (Ticket 09 StraviaGenerate) -> default_voice.
        assert_eq!(
            resolve_voice(None, false, &caps, &defaults_strict).unwrap(),
            "af_heart"
        );
        // Omitted voice when require_voice=true (/v1/audio/speech) -> 400 invalid_request_error.
        let err = resolve_voice(None, true, &caps, &defaults_strict).unwrap_err();
        assert_eq!(err.status_code, 400);
        assert_eq!(err.code, "invalid_request_error");
    }

    #[test]
    fn strict_request_and_capability_validation_matrix() {
        // Empty input rejected.
        let base = SpeechRequest {
            model: "tts-route".to_owned(),
            input: "".to_owned(),
            voice: Some(VoiceInput::String("alloy".to_owned())),
            instructions: None,
            speed: None,
            response_format: None,
            stream_format: None,
        };
        let err = validate_speech_request(&base).unwrap_err();
        assert_eq!(err.status_code, 400);
        assert_eq!(err.param.as_deref(), Some("input"));

        // > 4096 Unicode scalar characters rejected, 4096 accepted.
        let mut exact_4096 = base.clone();
        exact_4096.input = "你".repeat(4096);
        let validated = validate_speech_request(&exact_4096).unwrap();
        assert_eq!(validated.input_characters, 4096);
        assert_eq!(validated.response_format, AudioFormat::Mp3);
        assert_eq!(validated.stream_format, SpeechStreamFormat::Audio);

        let mut over_4096 = base.clone();
        over_4096.input = "你".repeat(4097);
        assert_eq!(
            validate_speech_request(&over_4096).unwrap_err().status_code,
            400
        );

        // Speed out of range rejected.
        let mut bad_speed = exact_4096.clone();
        bad_speed.speed = Some(4.5);
        assert_eq!(
            validate_speech_request(&bad_speed)
                .unwrap_err()
                .param
                .as_deref(),
            Some("speed")
        );

        // Target capability checks:
        let caps = sample_caps(false, false, false, &["alloy"], Some("alloy"));
        let defaults = WorkerTtsVoiceDefaults::default();

        // aac rejected on Worker target.
        let mut aac_req = exact_4096.clone();
        aac_req.response_format = Some("aac".to_owned());
        let v_aac = validate_speech_request(&aac_req).unwrap();
        let err = validate_worker_target_capabilities(&v_aac, &caps, &defaults).unwrap_err();
        assert_eq!(err.status_code, 400);
        assert_eq!(err.code, "unsupported_parameter");
        assert_eq!(err.param.as_deref(), Some("response_format"));

        // instructions rejected when supports_instructions == false.
        let mut inst_req = exact_4096.clone();
        inst_req.instructions = Some("Speak cheerfully".to_owned());
        let v_inst = validate_speech_request(&inst_req).unwrap();
        let err = validate_worker_target_capabilities(&v_inst, &caps, &defaults).unwrap_err();
        assert_eq!(err.code, "unsupported_parameter");
        assert_eq!(err.param.as_deref(), Some("instructions"));

        // speed != 1.0 rejected when supports_speed == false.
        let mut spd_req = exact_4096.clone();
        spd_req.speed = Some(1.25);
        let v_spd = validate_speech_request(&spd_req).unwrap();
        let err = validate_worker_target_capabilities(&v_spd, &caps, &defaults).unwrap_err();
        assert_eq!(err.code, "unsupported_parameter");
        assert_eq!(err.param.as_deref(), Some("speed"));

        // sse rejected when supports_streaming == false.
        let mut sse_req = exact_4096.clone();
        sse_req.stream_format = Some("sse".to_owned());
        let v_sse = validate_speech_request(&sse_req).unwrap();
        let err = validate_worker_target_capabilities(&v_sse, &caps, &defaults).unwrap_err();
        assert_eq!(err.code, "unsupported_parameter");
        assert_eq!(err.param.as_deref(), Some("stream_format"));

        // Artifact request rejects headless pcm.
        let art_pcm = SpeechArtifactRequest {
            text: "hello".to_owned(),
            voice: None,
            instructions: None,
            speed: None,
            format: Some("pcm".to_owned()),
        };
        let err = validate_speech_artifact_request("tts-route", &art_pcm).unwrap_err();
        assert_eq!(err.status_code, 400);
        assert_eq!(err.code, "unsupported_parameter");
        assert_eq!(err.param.as_deref(), Some("format"));
    }

    #[test]
    fn mime_mapping_and_sse_event_formatting() {
        assert_eq!(AudioFormat::Mp3.mime_type(), "audio/mpeg");
        assert_eq!(AudioFormat::Wav.mime_type(), "audio/wav");
        assert_eq!(AudioFormat::Opus.mime_type(), "audio/ogg");
        assert_eq!(AudioFormat::Flac.mime_type(), "audio/flac");
        assert_eq!(AudioFormat::Aac.mime_type(), "audio/aac");
        assert_eq!(AudioFormat::Pcm.mime_type(), "application/octet-stream");

        let delta = format_sse_audio_delta(b"hello-audio");
        let delta_str = std::str::from_utf8(&delta).unwrap();
        assert!(delta_str.starts_with("event: speech.audio.delta\ndata: "));
        assert!(delta_str.ends_with("\n\n"));
        let json_line = delta_str
            .lines()
            .nth(1)
            .unwrap()
            .strip_prefix("data: ")
            .unwrap();
        let parsed: serde_json::Value = serde_json::from_str(json_line).unwrap();
        assert_eq!(parsed["type"], "speech.audio.delta");
        assert_eq!(
            BASE64_STANDARD
                .decode(parsed["audio"].as_str().unwrap())
                .unwrap(),
            b"hello-audio"
        );

        let done = format_sse_audio_done();
        let done_str = std::str::from_utf8(&done).unwrap();
        assert_eq!(
            done_str,
            "event: speech.audio.done\ndata: {\"type\":\"speech.audio.done\"}\n\n"
        );
    }

    #[test]
    fn physical_usage_drives_per_million_characters_and_per_audio_minute_billing() {
        let usage = ConfirmedUsage {
            input_characters: Some(20_000),
            audio_duration_ms: Some(30_000), // 0.5 minute
            ..Default::default()
        };
        let now = chrono::Utc::now();

        // $15 / 1M chars * 20,000 chars = $0.30 = 300_000_000 nanos.
        let per_chars = BillingConfig::PerMillionCharacters {
            amount: Decimal::new(15, 0),
            currency: CurrencyKind::Usd,
            peak: None,
        };
        match bill(&per_chars, Some(&usage), now, None) {
            BillingOutcome::Charged(amount) => {
                assert_eq!(amount.usd_nanos, 300_000_000);
            }
            other => panic!("expected Charged, got {other:?}"),
        }

        // $0.06 / audio minute * 0.5 minute = $0.03 = 30_000_000 nanos.
        let per_min = BillingConfig::PerAudioMinute {
            amount: Decimal::new(6, 2),
            currency: CurrencyKind::Usd,
            peak: None,
        };
        match bill(&per_min, Some(&usage), now, None) {
            BillingOutcome::Charged(amount) => {
                assert_eq!(amount.usd_nanos, 30_000_000);
            }
            other => panic!("expected Charged, got {other:?}"),
        }
    }

    #[test]
    fn remaining_timeout_ms_preserves_900s_explicit_deadline() {
        let deadline = Deadline::from_now(Duration::from_secs(900));
        let ms = remaining_timeout_ms(&deadline);
        assert!(
            ms > 890_000 && ms <= 900_000,
            "expected ~900_000ms without clamping to 120s, got {ms}"
        );
    }

    #[test]
    fn whitespace_instructions_rejected_when_model_does_not_support_instructions() {
        let req = SpeechRequest {
            model: "tts-1".to_owned(),
            input: "hello".to_owned(),
            voice: Some(VoiceInput::String("alloy".to_owned())),
            response_format: None,
            speed: None,
            instructions: Some("   ".to_owned()),
            stream_format: None,
        };
        let validated = validate_speech_request(&req).expect("request parses");
        let caps = sample_caps(false, false, true, &["alloy"], Some("alloy"));
        let err = validate_worker_target_capabilities(&validated, &caps, &Default::default())
            .expect_err("whitespace-only instructions must still be rejected on unsupported model");
        assert_eq!(err.code, "unsupported_parameter");
        assert_eq!(err.param.as_deref(), Some("instructions"));
    }
}
