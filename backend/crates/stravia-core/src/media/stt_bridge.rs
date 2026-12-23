//! `audio-understanding(stt_bridge)` runtime bridge, settings persistence,
//! and `audio_transcript_derivatives` write-once cache integration.

use std::time::Instant;

use async_trait::async_trait;
use bytes::Bytes;
use sha2::{Digest, Sha256};
use stravia_media::admin::{AudioUnderstandingConfig, AudioUnderstandingMode};
use stravia_media::host::{
    AudioSttBridgeHost, AudioTranscriptEvidenceHost, SttBridgeAudioConfig, SttTranscriptResult,
};
use stravia_media::{DERIVATIVE_STAGING_RETENTION, MediaUnderstandingError};
use stravia_runtime_contract::artifact::{ArtifactId, ArtifactRef};
use stravia_runtime_contract::{CancellationToken, Deadline, Principal};
use stravia_worker_contract::SttResponseFormat;

use crate::Gateway;
use crate::audio_transcription::container::{AudioSniffError, validate_and_sniff_audio};
use crate::audio_transcription::{
    AudioTranscriptionError, AudioTranscriptionFormFields, HiddenTranscriptionRequest,
    transcribe_artifact_hidden,
};
use crate::db::models::RoutePurpose;
use crate::interaction_observation::PlatformToolDiagnostics;
use crate::storage::DynStorage;
use stravia_worker::UpsertAudioTranscriptDerivative;

pub const AUDIO_UNDERSTANDING_CONFIG_SETTINGS_KEY: &str = "media_understanding_audio_config";

/// Maximum transcript derivative size read back from cache (2 MiB).
const MAX_TRANSCRIPT_DERIVATIVE_BYTES: usize = 2 * 1024 * 1024;
/// Bounded head prefix read for container sniffing & header duration estimation.
const SNIFF_HEAD_BYTES: usize = 64 * 1024;

pub async fn load_audio_config(storage: &DynStorage) -> anyhow::Result<AudioUnderstandingConfig> {
    Ok(read_audio_config(storage).await?.unwrap_or_default())
}

// 未配置可使用默认值；准入方还须区分解析失败，不能将损坏的桥接配置降级为原生推理。
pub(crate) async fn read_audio_config(
    storage: &DynStorage,
) -> anyhow::Result<serde_json::Result<AudioUnderstandingConfig>> {
    let raw = storage
        .settings()
        .get(AUDIO_UNDERSTANDING_CONFIG_SETTINGS_KEY)
        .await?;
    Ok(raw
        .as_deref()
        .map(serde_json::from_str)
        .transpose()
        .map(Option::unwrap_or_default))
}

#[cfg(test)]
pub(crate) async fn save_audio_config(
    storage: &DynStorage,
    config: &AudioUnderstandingConfig,
) -> anyhow::Result<()> {
    let serialized = serde_json::to_string(config)?;
    storage
        .settings()
        .set(AUDIO_UNDERSTANDING_CONFIG_SETTINGS_KEY, &serialized)
        .await?;
    Ok(())
}

/// Deterministic SHA-256 hex digest of normalized STT request parameters used
/// as part of the `audio_transcript_derivatives` cache key.
pub(crate) fn compute_stt_params_hash(
    language: Option<&str>,
    prompt: Option<&str>,
    response_format: SttResponseFormat,
) -> String {
    let canonical = serde_json::json!({
        "language": language.map(str::trim).filter(|s| !s.is_empty()),
        "prompt": prompt.map(str::trim).filter(|s| !s.is_empty()),
        "response_format": response_format_key(response_format),
    });
    let mut hasher = Sha256::new();
    hasher.update(canonical.to_string().as_bytes());
    let digest = hasher.finalize();
    let mut hex = String::with_capacity(digest.len() * 2);
    for byte in digest {
        use std::fmt::Write;
        let _ = write!(&mut hex, "{byte:02x}");
    }
    hex
}

fn response_format_key(format: SttResponseFormat) -> &'static str {
    match format {
        SttResponseFormat::Json => "json",
        SttResponseFormat::Text => "text",
        SttResponseFormat::VerboseJson => "verbose_json",
        SttResponseFormat::Srt => "srt",
        SttResponseFormat::Vtt => "vtt",
        SttResponseFormat::DiarizedJson => "diarized_json",
        SttResponseFormat::Unknown => "unknown",
    }
}

fn now_unix_ms() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis()
        .min(i64::MAX as u128) as i64
}

/// Formats `verbose_json` segment timestamps when available to preserve
/// temporal structure for the downstream text inference route.
fn format_transcript_text(
    response_format: SttResponseFormat,
    plain_text: &str,
    raw_body: &Bytes,
) -> String {
    if response_format == SttResponseFormat::VerboseJson
        && let Ok(value) = serde_json::from_slice::<serde_json::Value>(raw_body)
        && let Some(segments) = value.get("segments").and_then(|v| v.as_array())
        && !segments.is_empty()
    {
        let mut lines = Vec::with_capacity(segments.len());
        for seg in segments {
            let text = seg
                .get("text")
                .and_then(|v| v.as_str())
                .map(str::trim)
                .unwrap_or_default();
            if text.is_empty() {
                continue;
            }
            if let (Some(start), Some(end)) = (
                seg.get("start").and_then(|v| v.as_f64()),
                seg.get("end").and_then(|v| v.as_f64()),
            ) {
                lines.push(format!(
                    "[{} - {}] {}",
                    format_timestamp(start),
                    format_timestamp(end),
                    text
                ));
            } else {
                lines.push(text.to_owned());
            }
        }
        if !lines.is_empty() {
            return lines.join("\n");
        }
    }
    plain_text.trim().to_owned()
}

fn format_timestamp(seconds: f64) -> String {
    let total_secs = seconds.max(0.0).floor() as u64;
    let mins = total_secs / 60;
    let secs = total_secs % 60;
    format!("{mins:02}:{secs:02}")
}

/// Reads up to `SNIFF_HEAD_BYTES` from the start and optionally `SNIFF_TAIL_BYTES`
/// from the end of an artifact for container magic & duration sniffing.
async fn read_head_and_tail(
    gateway: &Gateway,
    principal: &Principal,
    artifact_id: &ArtifactId,
    total_size: u64,
) -> Result<(Vec<u8>, Option<Vec<u8>>), MediaUnderstandingError> {
    let store = gateway.media_derivatives.as_ref().ok_or_else(|| {
        MediaUnderstandingError::new("media_artifact_unavailable", "Media storage is unavailable")
    })?;
    if total_size <= SNIFF_HEAD_BYTES as u64 {
        let (_, bytes) = store
            .read_artifact_bounded(principal, artifact_id, SNIFF_HEAD_BYTES as u64)
            .await
            .map_err(|error| {
                tracing::warn!(
                    artifact_id = artifact_id.as_str(),
                    %error,
                    "failed to read audio artifact for container sniffing"
                );
                MediaUnderstandingError::new(
                    "media_artifact_unavailable",
                    "Audio Artifact is unavailable",
                )
            })?;
        return Ok((bytes.to_vec(), None));
    }
    let (_, head) = store
        .read_artifact_prefix(principal, artifact_id, SNIFF_HEAD_BYTES)
        .await
        .map_err(|error| {
            tracing::warn!(
                artifact_id = artifact_id.as_str(),
                %error,
                "failed to read audio artifact prefix for container sniffing"
            );
            MediaUnderstandingError::new(
                "media_artifact_unavailable",
                "Audio Artifact is unavailable",
            )
        })?;
    Ok((head.to_vec(), None))
}

async fn read_transcript_artifact(
    gateway: &Gateway,
    principal: &Principal,
    derivative_id: &ArtifactId,
) -> Option<String> {
    let store = gateway.media_derivatives.as_ref()?;
    let (_, bytes) = store
        .read_artifact_bounded(
            principal,
            derivative_id,
            MAX_TRANSCRIPT_DERIVATIVE_BYTES as u64,
        )
        .await
        .ok()?;
    String::from_utf8(bytes.to_vec()).ok()
}

/// Determines whether the bound STT route's active worker targets support
/// `verbose_json` timestamps; falls back to `json` when timestamps are not
/// advertised so strict validation never rejects the hidden STT call.
async fn preferred_stt_response_format(
    gateway: &Gateway,
    route: &crate::db::models::RouteConfig,
) -> SttResponseFormat {
    for target in route.targets.iter().filter(|t| t.enabled) {
        if let Some((worker_id, engine_id, model_id)) = target.destination.as_worker()
            && let Ok(models) = gateway
                .storage
                .workers()
                .list_worker_models(Some(worker_id.as_str()), Some(engine_id.as_str()))
                .await
            && let Some(model) = models
                .into_iter()
                .find(|m| *engine_id == m.engine_id && m.model_id == model_id.as_str())
            && model.capabilities.supports_timestamps
        {
            return SttResponseFormat::VerboseJson;
        }
    }
    SttResponseFormat::Json
}

fn map_sniff_error(error: AudioSniffError) -> MediaUnderstandingError {
    match error {
        AudioSniffError::UnsupportedMime { .. }
        | AudioSniffError::UnsupportedExtension { .. }
        | AudioSniffError::UnrecognizedMagic
        | AudioSniffError::ContainerMismatch { .. } => {
            MediaUnderstandingError::new("stt_format_unsupported", error.to_string())
        }
        AudioSniffError::EmptyFile | AudioSniffError::PayloadTooLarge { .. } => {
            MediaUnderstandingError::new("media_source_too_large", error.to_string())
        }
    }
}

fn map_stt_error(error: AudioTranscriptionError) -> MediaUnderstandingError {
    match error {
        AudioTranscriptionError::InvalidRequest { code, message, .. } => {
            MediaUnderstandingError::new(code, message)
        }
        AudioTranscriptionError::UnsupportedParameter { message, .. } => {
            MediaUnderstandingError::new("stt_unsupported_parameter", message)
        }
        AudioTranscriptionError::PayloadTooLarge { message, .. } => {
            MediaUnderstandingError::new("media_source_too_large", message)
        }
        AudioTranscriptionError::Unauthorized { message, .. }
        | AudioTranscriptionError::Forbidden { message, .. } => {
            MediaUnderstandingError::new("media_authorization_failed", message)
        }
        AudioTranscriptionError::RateLimited { message, .. } => {
            MediaUnderstandingError::new("rate_limited", message)
        }
        AudioTranscriptionError::ServiceUnavailable { code, message } => {
            MediaUnderstandingError::new(code, message)
        }
        AudioTranscriptionError::GatewayTimeout { message, .. } => {
            MediaUnderstandingError::new("deadline_exceeded", message)
        }
        AudioTranscriptionError::Internal(message) => {
            MediaUnderstandingError::new("stt_transcription_failed", message)
        }
    }
}

pub(crate) struct GatewayAudioSttBridgeHost(pub Gateway);

#[async_trait]
impl AudioSttBridgeHost for GatewayAudioSttBridgeHost {
    async fn audio_config(&self) -> Result<SttBridgeAudioConfig, MediaUnderstandingError> {
        let cfg = load_audio_config(&self.0.storage).await.map_err(|error| {
            tracing::warn!(%error, "failed to load global audio understanding config");
            MediaUnderstandingError::new(
                "media_understanding_unavailable",
                "Audio Understanding configuration is unavailable",
            )
        })?;
        Ok(cfg.into())
    }

    async fn audio_config_for_principal(
        &self,
        principal: &Principal,
    ) -> Result<SttBridgeAudioConfig, MediaUnderstandingError> {
        let cfg = self
            .0
            .effective_project_config()
            .resolve_audio_config_for_principal(principal)
            .await
            .map_err(|error| {
                tracing::warn!(
                    api_key_id = principal.api_key_id(),
                    %error,
                    "failed to resolve effective audio understanding config for principal"
                );
                MediaUnderstandingError::new(
                    "media_understanding_unavailable",
                    "Audio Understanding configuration is unavailable",
                )
            })?;
        Ok(cfg.into())
    }

    async fn transcribe_source(
        &self,
        principal: &Principal,
        source: &ArtifactRef,
        config: &SttBridgeAudioConfig,
        cancellation: CancellationToken,
        deadline: Instant,
    ) -> Result<SttTranscriptResult, MediaUnderstandingError> {
        if config.mode != AudioUnderstandingMode::SttBridge {
            return Err(MediaUnderstandingError::new(
                "media_understanding_unavailable",
                "Audio Understanding is not configured for STT bridge mode",
            ));
        }
        let stt_route_id = config.stt_route_id.as_deref().ok_or_else(|| {
            MediaUnderstandingError::new(
                "media_understanding_unavailable",
                "Audio Understanding STT route is not configured",
            )
        })?;

        let route = {
            let guard = self.0.model_cache.read().await;
            guard
                .models
                .iter()
                .find(|r| (r.id == stt_route_id || r.model_id == stt_route_id) && r.is_enabled)
                .cloned()
        }
        .ok_or_else(|| {
            MediaUnderstandingError::new(
                "stt_route_unavailable",
                format!("Audio transcription route '{stt_route_id}' is unavailable"),
            )
        })?;

        if route.purpose != Some(RoutePurpose::AudioTranscription) {
            return Err(MediaUnderstandingError::new(
                "stt_route_unavailable",
                format!(
                    "Route '{}' does not have purpose audio_transcription",
                    route.id
                ),
            ));
        }

        // Validate container magic + format compatibility with STT and estimate duration.
        let (head, tail) = read_head_and_tail(&self.0, principal, &source.id, source.size).await?;
        let sniffed = validate_and_sniff_audio(
            None,
            Some(&source.mime_type),
            &head,
            tail.as_deref(),
            source.size,
        )
        .map_err(map_sniff_error)?;

        if let (Some(max_sec), Some(est_ms)) =
            (config.max_audio_duration_sec, sniffed.estimated_duration_ms)
            && est_ms > i64::from(max_sec) * 1000
        {
            return Err(MediaUnderstandingError::new(
                "audio_duration_exceeded",
                format!(
                    "Audio duration ({}ms) exceeds configured maximum ({max_sec}s)",
                    est_ms
                ),
            ));
        }

        let response_format = preferred_stt_response_format(&self.0, &route).await;
        let params_hash = compute_stt_params_hash(
            config.default_language.as_deref(),
            config.default_prompt.as_deref(),
            response_format,
        );
        let principal_key = principal.continuation_key();

        // 1. Check write-once `audio_transcript_derivatives` cache.
        if let Ok(Some(cached)) = self
            .0
            .storage
            .audio_transcript_derivatives()
            .find_derivative(
                &principal_key,
                source.id.as_str(),
                route.id.as_str(),
                &params_hash,
            )
            .await
        {
            let derivative_id = ArtifactId::new(&cached.derivative_artifact_id);
            if let Some(text) = read_transcript_artifact(&self.0, principal, &derivative_id).await {
                crate::tool_execution::record_platform_tool_diagnostics(PlatformToolDiagnostics {
                    execution_location: Some("local".into()),
                    worker_id: None,
                    web_provider_id: None,
                    fetch_stage: Some("audio_stt_bridge".into()),
                    fallback_reason: Some("stt_cache_hit".into()),
                    attempts: Some(0),
                    transferred_bytes: Some(0),
                    extension_metadata: None,
                });
                return Ok(SttTranscriptResult {
                    text,
                    derivative_artifact_id: derivative_id,
                    audio_duration_ms: cached
                        .audio_duration_ms
                        .map(|v| i64::try_from(v).unwrap_or(i64::MAX)),
                    cache_hit: true,
                    worker_id: None,
                    stt_model_id: None,
                });
            }
        }

        // 2. Cache MISS: execute hidden non-streaming transcription sharing outer RootRequest.
        let fields = AudioTranscriptionFormFields {
            model: route.id.clone().into(),
            language: config.default_language.clone(),
            prompt: config.default_prompt.clone(),
            response_format,
            stream: false,
            ..Default::default()
        };

        let hidden_req = HiddenTranscriptionRequest::new(
            route.id.as_str(),
            source.id.clone(),
            sniffed.sniffed_mime,
            fields,
            cancellation,
            Deadline::fixed(deadline),
        )
        .with_estimated_duration_ms(sniffed.estimated_duration_ms)
        .with_root_request(crate::rpm::current_root_request())
        .with_observer(crate::interaction_observation::scope::current());

        let result = transcribe_artifact_hidden(&self.0, principal, hidden_req)
            .await
            .map_err(map_stt_error)?;

        let audio_duration_ms = result.audio_duration_ms.or(sniffed.estimated_duration_ms);
        if let (Some(max_sec), Some(dur_ms)) = (config.max_audio_duration_sec, audio_duration_ms)
            && dur_ms > i64::from(max_sec) * 1000
        {
            return Err(MediaUnderstandingError::new(
                "audio_duration_exceeded",
                format!("Audio duration ({dur_ms}ms) exceeds configured maximum ({max_sec}s)"),
            ));
        }

        let transcript_text =
            format_transcript_text(response_format, &result.text, &result.raw_body);
        let transcript_bytes = Bytes::from(transcript_text.clone().into_bytes());
        let transferred_bytes = source.size.saturating_add(transcript_bytes.len() as u64);

        // 3. Persist internal `text/plain; charset=utf-8` derivative Artifact.
        let artifact_store = self.0.artifact_store.as_ref().ok_or_else(|| {
            MediaUnderstandingError::new("media_storage_failed", "Artifact storage is unavailable")
        })?;
        let derivative_ref = artifact_store
            .ingest(
                principal,
                "text/plain; charset=utf-8",
                Some(transcript_bytes.len() as u64),
                stravia_runtime_contract::artifact::bytes_stream(transcript_bytes),
                DERIVATIVE_STAGING_RETENTION,
            )
            .await
            .map_err(|_| {
                MediaUnderstandingError::new(
                    "media_storage_failed",
                    "Failed to store audio transcript derivative Artifact",
                )
            })?;

        // 4. Write-once insert into `audio_transcript_derivatives`.
        if let Err(err) = self
            .0
            .storage
            .audio_transcript_derivatives()
            .insert_ignore(UpsertAudioTranscriptDerivative {
                source_artifact_id: source.id.as_str().to_owned(),
                stt_route_id: route.id.as_str().to_owned(),
                params_hash,
                principal: principal_key,
                derivative_artifact_id: derivative_ref.id.as_str().to_owned(),
                audio_duration_ms: audio_duration_ms.and_then(|v| u64::try_from(v).ok()),
                created_at: now_unix_ms(),
            })
            .await
        {
            tracing::warn!(
                source_artifact_id = %source.id.as_str(),
                stt_route_id = %route.id.as_str(),
                error = ?err,
                "failed to persist audio transcript derivative cache entry"
            );
        }

        crate::tool_execution::record_platform_tool_diagnostics(PlatformToolDiagnostics {
            execution_location: Some("remote_worker".into()),
            worker_id: Some(result.worker_id.clone()),
            web_provider_id: None,
            fetch_stage: Some("audio_stt_bridge".into()),
            fallback_reason: None,
            attempts: Some(1),
            transferred_bytes: Some(transferred_bytes),
            extension_metadata: None,
        });

        Ok(SttTranscriptResult {
            text: transcript_text,
            derivative_artifact_id: derivative_ref.id,
            audio_duration_ms,
            cache_hit: false,
            worker_id: Some(result.worker_id),
            stt_model_id: Some(result.model_id),
        })
    }
}

pub(crate) struct GatewayAudioTranscriptEvidenceHost(pub Gateway);

#[async_trait]
impl AudioTranscriptEvidenceHost for GatewayAudioTranscriptEvidenceHost {
    async fn find_verified_transcript_derivative(
        &self,
        principal: &Principal,
        source_id: &ArtifactId,
    ) -> Result<Option<ArtifactId>, ()> {
        let principal_key = principal.continuation_key();
        let row = self
            .0
            .storage
            .audio_transcript_derivatives()
            .find_latest_for_source(&principal_key, source_id.as_str())
            .await
            .map_err(|_| ())?;
        Ok(row.map(|r| ArtifactId::new(r.derivative_artifact_id)))
    }
}
