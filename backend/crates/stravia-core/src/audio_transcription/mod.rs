//! Transport-agnostic core Speech-to-Text (STT) transcription service.
//!
//! Used directly by:
//! 1. `POST /v1/audio/transcriptions` (OpenAI-compatible gateway endpoint)
//! 2. Ticket 11 `audio-understanding(stt_bridge)` via [`transcribe_artifact_hidden`],
//!    sharing an outer `RootRequest` without double-counting API Key Root RPM.

pub mod container;
pub mod types;
pub mod validation;

use std::collections::{BTreeMap, HashSet};
use std::sync::Arc;
use std::time::Duration;

use bytes::Bytes;
use serde_json::json;
use stravia_runtime_contract::artifact::ArtifactId;
use stravia_runtime_contract::protocol::ir::AiRequest;
use stravia_runtime_contract::{CancellationToken, Deadline, Principal};
use stravia_worker_contract::{
    MAX_TRANSFER_OBJECT_BYTES, SttResponseFormat, SttTaskPayload, TaskCancelReason, TaskError,
    TaskErrorCode, TaskId, TaskOutcome, TaskPayload, TaskResultOutput, TaskSubmit,
    TranscriptStreamEvent, WorkerEngineId, WorkerModelId,
};
use tokio::sync::mpsc;

use crate::Gateway;
use crate::db::models::RoutePurpose;
use crate::error::GatewayError;
use crate::interaction_observation::{
    AdmissionFacts, ConfirmedUsage, FailureDiagnostic, IngressStart, RejectedOutcome, RunEvent,
    RunObserver, RunOutcome, RunStart,
};
use crate::model_turn::provider::{AttemptCostContext, AttemptObservation};
use crate::pricing::WorkerCostConfig;
use crate::proxy::security::{ClientCredential, Security};
use crate::router::selection::RouteSelector;
use crate::router::selector::{AttemptFailureDisposition, selected_target_key};
use crate::rpm::RootRequest;
use stravia_worker::crypto::new_uuid_v7;
use stravia_worker::transfers::{IssueDownloadGrantRequest, IssueUploadGrantRequest};
use stravia_worker::types::DownloadTransferSource;

pub use container::{
    AudioSniffError, MAX_AUDIO_TRANSCRIPTION_BYTES, SniffedAudio, SttAudioContainer,
    sniff_audio_duration_ms, sniff_audio_duration_ms_with_tail, validate_and_sniff_audio,
};
pub use types::{
    AudioPartMetadata, AudioTranscriptionDelivery, AudioTranscriptionError,
    AudioTranscriptionFormFields, AudioTranscriptionRequest, CompletedTranscription,
    HiddenTranscriptionRequest, HiddenTranscriptionResult, TranscriptionSseEvent,
    TranscriptionSseStream,
};
pub use validation::{validate_request_syntax, validate_worker_model_capabilities};

pub const AUDIO_TRANSCRIPTIONS_PROTOCOL: &str = "openai.audio.transcriptions.v1";
const DEFAULT_TRANSCRIPTION_TIMEOUT_SECS: u64 = 300;
const INPUT_TRANSFER_KEY: &str = "input_audio";
const OUTPUT_TRANSFER_KEY: &str = "output_transcript";
const TEMP_UPLOAD_ARTIFACT_RETENTION: Duration = Duration::from_secs(300);

/// Guard guaranteeing immediate cleanup of the request-scoped ephemeral audio file
/// and revocation of every issued Worker transfer grant on ALL terminal paths
/// (success, error, failover exhaustion, cancel, or drop).
struct TranscriptionCleanupGuard {
    transfer_service: stravia_worker::WorkerTransferService,
    ephemeral_store: stravia_worker::EphemeralTransferStore,
    ephemeral_key: Option<String>,
    dispatched_tasks: Vec<(String, String)>,
}

impl TranscriptionCleanupGuard {
    fn new(gateway: Gateway, ephemeral_key: Option<String>) -> Self {
        Self {
            transfer_service: gateway.worker_transfer_service().clone(),
            ephemeral_store: gateway.ephemeral_transfer_store().clone(),
            ephemeral_key,
            dispatched_tasks: Vec::new(),
        }
    }

    fn record_task(&mut self, worker_id: String, task_id: String) {
        self.dispatched_tasks.push((worker_id, task_id));
    }

    async fn cleanup_now(&mut self) {
        if let Some(task) = self.spawn_cleanup()
            && let Err(err) = task.await
        {
            tracing::warn!(error = %err, "transcription cleanup task failed");
        }
    }

    // Transfer all pending work before the caller can suspend. Cancelling the
    // waiter detaches the task, and Drop sees no work left to dispatch.
    fn spawn_cleanup(&mut self) -> Option<tokio::task::JoinHandle<()>> {
        let ephemeral_key = self.ephemeral_key.take();
        let tasks = std::mem::take(&mut self.dispatched_tasks);
        if tasks.is_empty() && ephemeral_key.is_none() {
            return None;
        }
        let handle = match tokio::runtime::Handle::try_current() {
            Ok(handle) => handle,
            Err(err) => {
                tracing::warn!(error = %err, "cannot run transcription cleanup without a Tokio runtime");
                return None;
            }
        };
        let transfer_service = self.transfer_service.clone();
        let ephemeral_store = self.ephemeral_store.clone();
        Some(handle.spawn(async move {
            for (worker_id, task_id) in tasks {
                if let Err(err) = transfer_service
                    .revoke_task_grants(&worker_id, &task_id)
                    .await
                {
                    tracing::warn!(
                        worker_id = %worker_id,
                        task_id = %task_id,
                        error = ?err,
                        "failed to revoke transcription task transfer grants on cleanup"
                    );
                }
            }
            if let Some(key) = ephemeral_key
                && let Err(err) = ephemeral_store.delete_key(&key).await
            {
                tracing::warn!(
                    ephemeral_key = %key,
                    error = ?err,
                    "failed to delete ephemeral transcription payload on cleanup"
                );
            }
        }))
    }
}

impl Drop for TranscriptionCleanupGuard {
    fn drop(&mut self) {
        drop(self.spawn_cleanup());
    }
}

/// Active streaming task cancellation guard: if the SSE stream is dropped before
/// reaching terminal state (e.g. HTTP client disconnect), immediately sends
/// `TaskCancel { reason: CallerDisconnected }` and runs terminal cleanup.
struct ActiveStreamCancelGuard {
    gateway: Gateway,
    worker_id: String,
    task_id: TaskId,
    model_turn_id: String,
    armed: bool,
    cleanup: Option<Box<TranscriptionCleanupGuard>>,
    attempt: Option<AttemptObservation>,
    observer: Option<RunObserver>,
}

impl ActiveStreamCancelGuard {
    fn disarm(&mut self) {
        self.armed = false;
    }

    async fn finish_cleanup(&mut self) {
        if let Some(mut cleanup) = self.cleanup.take() {
            cleanup.cleanup_now().await;
        }
    }
}

impl Drop for ActiveStreamCancelGuard {
    fn drop(&mut self) {
        if !self.armed {
            return;
        }
        self.armed = false;
        let gateway = self.gateway.clone();
        let worker_id = self.worker_id.clone();
        let task_id = self.task_id.clone();
        let cleanup = self.cleanup.take();
        if let Some(attempt) = self.attempt.take() {
            attempt.finish(
                "cancelled",
                None,
                Some("caller_disconnected".to_owned()),
                None,
                Some(&FailureDiagnostic {
                    source: Some("client".to_owned()),
                    code: Some("caller_disconnected".to_owned()),
                    message: Some("Client disconnected during SSE transcription stream".to_owned()),
                    status_code: None,
                    upstream_code: None,
                }),
            );
        }
        if let Some(observer) = self.observer.take() {
            observer.record(RunEvent::ModelTurnFinished {
                retention_detached: false,
                model_turn_id: self.model_turn_id.clone(),
                status: "cancelled".to_owned(),
            });
            observer.finish(RunOutcome {
                client_output_committed: true,
                delivery: None,
                delivery_completed_at: None,
                status: "cancelled".to_owned(),
                terminal_reason: Some("caller_disconnected".to_owned()),
                generation_node_id: None,
                generation_root_id: None,
            });
        }
        if let Ok(handle) = tokio::runtime::Handle::try_current() {
            handle.spawn(async move {
                let _ = gateway
                    .worker_control_plane()
                    .cancel_task(&worker_id, &task_id, TaskCancelReason::CallerDisconnected)
                    .await;
                if let Some(mut cleanup) = cleanup {
                    cleanup.cleanup_now().await;
                }
            });
        }
    }
}

enum AudioInputSource {
    Ephemeral {
        ephemeral_key: String,
        sha256: String,
        filename: Option<String>,
        mime_type: String,
        estimated_duration_ms: Option<i64>,
    },
    Artifact {
        artifact_id: ArtifactId,
        filename: Option<String>,
        mime_type: String,
        estimated_duration_ms: Option<i64>,
    },
}

impl AudioInputSource {
    fn filename(&self) -> Option<&str> {
        match self {
            Self::Ephemeral { filename, .. } | Self::Artifact { filename, .. } => {
                filename.as_deref()
            }
        }
    }

    fn mime_type(&self) -> &str {
        match self {
            Self::Ephemeral { mime_type, .. } | Self::Artifact { mime_type, .. } => mime_type,
        }
    }

    fn estimated_duration_ms(&self) -> Option<i64> {
        match self {
            Self::Ephemeral {
                estimated_duration_ms,
                ..
            }
            | Self::Artifact {
                estimated_duration_ms,
                ..
            } => *estimated_duration_ms,
        }
    }
}

fn redacted_headers_json(headers: &[(String, String)]) -> serde_json::Value {
    let mut map = serde_json::Map::new();
    for (name, value) in headers {
        let lower = name.to_ascii_lowercase();
        let redacted = if matches!(
            lower.as_str(),
            "authorization" | "x-api-key" | "cookie" | "proxy-authorization" | "set-cookie"
        ) {
            "[REDACTED]".to_owned()
        } else {
            value.clone()
        };
        map.insert(lower, json!(redacted));
    }
    serde_json::Value::Object(map)
}

fn map_gateway_auth_error(err: GatewayError) -> AudioTranscriptionError {
    match err {
        GatewayError::Unauthorized { .. } => AudioTranscriptionError::Unauthorized {
            code: "unauthorized",
            message: err.to_string(),
        },
        GatewayError::Forbidden {
            reason: crate::error::AccessDenial::ProjectDisabled,
        } => AudioTranscriptionError::Forbidden {
            code: "project_disabled",
            message: "Project disabled".to_owned(),
        },
        GatewayError::Forbidden { .. } => AudioTranscriptionError::Forbidden {
            code: "forbidden",
            message: err.to_string(),
        },
        GatewayError::PrincipalRpmExceeded { retry_after_secs } => {
            AudioTranscriptionError::RateLimited {
                code: "rate_limit_exceeded",
                message: "API key rate limit exceeded".to_owned(),
                retry_after_secs: Some(retry_after_secs),
            }
        }
        GatewayError::ProjectRpmExceeded { retry_after_secs } => {
            AudioTranscriptionError::RateLimited {
                code: "STRAVIA_PROJECT_RPM_LIMIT",
                message: "Project RPM limit exceeded.".to_owned(),
                retry_after_secs: Some(retry_after_secs),
            }
        }
        GatewayError::UserRpmExceeded { retry_after_secs } => {
            AudioTranscriptionError::RateLimited {
                code: err.stable_code(),
                message: err.message(),
                retry_after_secs: Some(retry_after_secs),
            }
        }
        GatewayError::ApiKeySpendLimitReached => AudioTranscriptionError::RateLimited {
            code: "STRAVIA_SPEND_LIMIT",
            message: "API key spend limit reached.".to_owned(),
            retry_after_secs: None,
        },
        GatewayError::UserSpendLimitReached => AudioTranscriptionError::RateLimited {
            code: "STRAVIA_USER_SPEND_LIMIT",
            message: "User spend limit reached.".to_owned(),
            retry_after_secs: None,
        },
        GatewayError::ProjectSpendLimitReached => AudioTranscriptionError::RateLimited {
            code: "STRAVIA_PROJECT_SPEND_LIMIT",
            message: "Project spend limit reached.".to_owned(),
            retry_after_secs: None,
        },
        other => AudioTranscriptionError::Internal(other.to_string()),
    }
}

fn map_task_error(err: &TaskError) -> AudioTranscriptionError {
    match err.code {
        TaskErrorCode::UnsupportedParameter => AudioTranscriptionError::UnsupportedParameter {
            param: None,
            message: err.message.clone(),
        },
        TaskErrorCode::InvalidInput | TaskErrorCode::ContentRejected => {
            AudioTranscriptionError::InvalidRequest {
                param: None,
                code: "invalid_request_error",
                message: err.message.clone(),
            }
        }
        TaskErrorCode::PayloadTooLarge => AudioTranscriptionError::PayloadTooLarge {
            max_bytes: MAX_AUDIO_TRANSCRIPTION_BYTES,
            message: err.message.clone(),
        },
        TaskErrorCode::EntitlementDenied | TaskErrorCode::CapabilityDisabled => {
            AudioTranscriptionError::Forbidden {
                code: "capability_disabled",
                message: err.message.clone(),
            }
        }
        TaskErrorCode::QueueTimeout => AudioTranscriptionError::GatewayTimeout {
            code: "worker_timeout",
            message: err.message.clone(),
        },
        TaskErrorCode::SlotBusy
        | TaskErrorCode::WorkerDraining
        | TaskErrorCode::ModelUnavailable => AudioTranscriptionError::ServiceUnavailable {
            code: "worker_unavailable",
            message: err.message.clone(),
        },
        _ => AudioTranscriptionError::ServiceUnavailable {
            code: "worker_execution_failed",
            message: err.message.clone(),
        },
    }
}

fn default_content_type_for_format(format: SttResponseFormat) -> &'static str {
    match format {
        SttResponseFormat::Json
        | SttResponseFormat::VerboseJson
        | SttResponseFormat::DiarizedJson
        | SttResponseFormat::Unknown => "application/json",
        SttResponseFormat::Text | SttResponseFormat::Srt | SttResponseFormat::Vtt => {
            "text/plain; charset=utf-8"
        }
    }
}

fn render_inline_output(
    format: SttResponseFormat,
    payload: serde_json::Value,
    worker_content_type: Option<String>,
) -> (String, Bytes, String) {
    match format {
        SttResponseFormat::Text | SttResponseFormat::Srt | SttResponseFormat::Vtt => {
            let text = match &payload {
                serde_json::Value::String(s) => s.clone(),
                serde_json::Value::Object(map) => map
                    .get("text")
                    .and_then(|v| v.as_str())
                    .map(ToOwned::to_owned)
                    .unwrap_or_else(|| payload.to_string()),
                other => other.to_string(),
            };
            let ct = worker_content_type
                .filter(|c| c.starts_with("text/"))
                .unwrap_or_else(|| default_content_type_for_format(format).to_owned());
            let body = Bytes::from(text.clone().into_bytes());
            (ct, body, text)
        }
        SttResponseFormat::Json
        | SttResponseFormat::VerboseJson
        | SttResponseFormat::DiarizedJson
        | SttResponseFormat::Unknown => {
            let text = payload
                .get("text")
                .and_then(|v| v.as_str())
                .unwrap_or_default()
                .to_owned();
            let body_bytes = serde_json::to_vec(&payload).unwrap_or_else(|_| b"{}".to_vec());
            let ct = worker_content_type
                .filter(|c| c.starts_with("application/json"))
                .unwrap_or_else(|| "application/json".to_owned());
            (ct, Bytes::from(body_bytes), text)
        }
    }
}

fn extract_text_from_bytes(format: SttResponseFormat, body: &[u8]) -> String {
    match format {
        SttResponseFormat::Text | SttResponseFormat::Srt | SttResponseFormat::Vtt => {
            String::from_utf8_lossy(body).into_owned()
        }
        _ => serde_json::from_slice::<serde_json::Value>(body)
            .ok()
            .and_then(|v| {
                v.get("text")
                    .and_then(|t| t.as_str())
                    .map(ToOwned::to_owned)
            })
            .unwrap_or_else(|| String::from_utf8_lossy(body).into_owned()),
    }
}

async fn resolve_task_output(
    gateway: &Gateway,
    principal: &Principal,
    worker_id: &str,
    task_id: &str,
    format: SttResponseFormat,
    output: TaskResultOutput,
) -> Result<(String, Bytes, String), AudioTranscriptionError> {
    match output {
        TaskResultOutput::Inline {
            payload,
            content_type,
        } => Ok(render_inline_output(format, payload, content_type)),
        TaskResultOutput::UploadReceipt {
            upload_receipt,
            content_type,
            ..
        } => {
            let record = gateway
                .storage
                .workers()
                .get_transfer_grant_by_upload_receipt(upload_receipt.as_str())
                .await
                .map_err(|e| AudioTranscriptionError::Internal(e.to_string()))?
                .ok_or_else(|| {
                    AudioTranscriptionError::Internal(
                        "worker upload receipt could not be found".to_owned(),
                    )
                })?;

            if record.worker_id != worker_id || record.task_id != task_id {
                return Err(AudioTranscriptionError::Internal(
                    "worker upload receipt does not match task or worker".to_owned(),
                ));
            }
            let artifact_id = record.result_artifact_id.ok_or_else(|| {
                AudioTranscriptionError::Internal(
                    "worker upload receipt is missing result artifact id".to_owned(),
                )
            })?;
            let store = gateway.artifact_store().ok_or_else(|| {
                AudioTranscriptionError::Internal(
                    "artifact storage unavailable to read uploaded transcript".to_owned(),
                )
            })?;
            let (artifact_ref, bytes) = store
                .read_bytes(
                    principal,
                    &ArtifactId::new(&artifact_id),
                    TEMP_UPLOAD_ARTIFACT_RETENTION,
                )
                .await
                .map_err(|e| {
                    AudioTranscriptionError::Internal(format!(
                        "failed to read uploaded transcript bytes: {e}"
                    ))
                })?;

            let ct = content_type
                .filter(|c| !c.trim().is_empty())
                .unwrap_or_else(|| {
                    if artifact_ref.mime_type.is_empty() {
                        default_content_type_for_format(format).to_owned()
                    } else {
                        artifact_ref.mime_type
                    }
                });
            let text = extract_text_from_bytes(format, &bytes);
            Ok((ct, bytes, text))
        }
        TaskResultOutput::Streamed { .. } => Err(AudioTranscriptionError::Internal(
            "unexpected streamed output for non-streaming transcription".to_owned(),
        )),
    }
}

fn convert_transcript_stream_event(ev: TranscriptStreamEvent) -> TranscriptionSseEvent {
    match ev {
        TranscriptStreamEvent::Delta { delta, logprobs } => {
            TranscriptionSseEvent::Delta { delta, logprobs }
        }
        TranscriptStreamEvent::Segment {
            id,
            text,
            start_ms,
            end_ms,
            speaker,
        } => TranscriptionSseEvent::Segment {
            id,
            text,
            start: (start_ms as f64) / 1000.0,
            end: (end_ms as f64) / 1000.0,
            speaker,
        },
    }
}

/// Public gateway entry point for `POST /v1/audio/transcriptions`.
///
/// Handles authentication, `PolicyResolver`, route purpose validation, `SpendLimit`,
/// API Key Root RPM, redacted Wire observation (metadata-only for audio part),
/// Worker dispatch / failover, non-streaming & SSE delivery, billing, and guaranteed
/// ephemeral file + transfer grant cleanup.
pub async fn execute_gateway_transcription(
    gateway: &Gateway,
    raw_credential: Option<String>,
    request: AudioTranscriptionRequest,
    cancellation: CancellationToken,
) -> Result<AudioTranscriptionDelivery, AudioTranscriptionError> {
    let mut cleanup = Box::new(TranscriptionCleanupGuard::new(
        gateway.clone(),
        Some(request.ephemeral_key.clone()),
    ));

    let mut ingress_observer = gateway.observation.observe_ingress(IngressStart {
        id: request.request_id.clone(),
        method: "POST".to_owned(),
        path: "/v1/audio/transcriptions".to_owned(),
        protocol: AUDIO_TRANSCRIPTIONS_PROTOCOL.to_owned(),
    });

    // Record redacted request head and metadata-only multipart body (NEVER raw audio bytes!).
    let redacted_headers = redacted_headers_json(&request.request_headers);
    ingress_observer.record_debug(|| RunEvent::Wire {
        direction: "client_to_platform".into(),
        transport: "http".into(),
        protocol: AUDIO_TRANSCRIPTIONS_PROTOCOL.into(),
        message_type: "request_head".into(),
        model_turn_id: None,
        attempt_id: None,
        status_code: None,
        url: Some("/v1/audio/transcriptions".into()),
        headers: crate::flight_recorder::WireHeaders::from_json_value(redacted_headers),
        payload: serde_json::Value::Null.into(),
    });

    let redacted_body = request.fields.to_redacted_wire_payload(&request.audio);
    ingress_observer.record_debug(|| RunEvent::Wire {
        direction: "client_to_platform".into(),
        transport: "http".into(),
        protocol: AUDIO_TRANSCRIPTIONS_PROTOCOL.into(),
        message_type: "request_body".into(),
        model_turn_id: None,
        attempt_id: None,
        status_code: None,
        url: None,
        headers: crate::flight_recorder::WireHeaders::Empty,
        payload: redacted_body.into(),
    });

    macro_rules! reject_early {
        ($stage:expr, $err:expr) => {{
            let err: AudioTranscriptionError = $err;
            ingress_observer.reject_pending(RejectedOutcome {
                stage: $stage.to_owned(),
                code: err.error_code().to_owned(),
                status_code: err.http_status_code(),
                failure: Some(FailureDiagnostic {
                    source: Some("platform".to_owned()),
                    code: Some(err.error_code().to_owned()),
                    message: Some(err.to_string()),
                    status_code: Some(err.http_status_code()),
                    upstream_code: None,
                }),
            });
            cleanup.cleanup_now().await;
            return Err(err);
        }};
    }

    // 1. Syntax validation
    if let Err(err) = validate_request_syntax(&request.fields) {
        reject_early!("validation", err);
    }

    // 2. Authentication
    let credential = ClientCredential::from_secret(raw_credential);
    let authenticated = match Security::new(gateway.storage.auth())
        .authenticated_principal(&credential)
        .await
    {
        Ok(auth) => auth,
        Err(err) => reject_early!("auth", map_gateway_auth_error(err)),
    };
    let principal = authenticated.principal;
    let key_id = principal.api_key_id().expect("authenticated API key");
    let api_key_name = authenticated.api_key_name;
    let project_id = authenticated.project_id;
    let project_name = authenticated.project_name;
    ingress_observer.set_authenticated_source(key_id, &api_key_name);
    ingress_observer.set_authenticated_project(&project_id, &project_name);

    // 3. PolicyResolver
    let execution_policy = match gateway
        .policy_resolver
        .resolve(&crate::policy::PolicyRequestContext::inference(
            key_id,
            &project_id,
            &request.fields.model,
        ))
        .await
    {
        Ok(policy) => {
            if !policy.allows_route(&request.fields.model) {
                reject_early!(
                    "policy",
                    AudioTranscriptionError::Forbidden {
                        code: "policy_route_denied",
                        message: "Requested route is denied by execution policy".to_owned(),
                    }
                );
            }
            policy
        }
        Err(denial) => reject_early!(
            "policy",
            AudioTranscriptionError::Forbidden {
                code: "policy_denied",
                message: denial.message,
            }
        ),
    };

    // 4. Route lookup & purpose enforcement
    let route = {
        let guard = gateway.model_cache.load();
        guard
            .models()
            .iter()
            .find(|r| r.model_id == request.fields.model && r.is_enabled)
            .cloned()
    };
    let Some(route) = route else {
        reject_early!(
            "routing",
            AudioTranscriptionError::InvalidRequest {
                param: Some("model".to_owned()),
                code: "model_not_found",
                message: format!("Model '{}' not found", request.fields.model),
            }
        );
    };

    if let Err(err) = Security::new(gateway.storage.auth())
        .authorize_principal_model(&principal, &route)
        .await
    {
        reject_early!("auth", map_gateway_auth_error(err));
    }

    if route.purpose != Some(RoutePurpose::AudioTranscription) {
        reject_early!(
            "routing",
            AudioTranscriptionError::InvalidRequest {
                param: Some("model".to_owned()),
                code: "route_purpose_mismatch",
                message: format!(
                    "Route '{}' is not configured for audio_transcription",
                    route.id
                ),
            }
        );
    }

    // 5. SpendLimit & Dual-Layer Root RPM
    let rpm_limit = execution_policy.tighten_rpm_limit(authenticated.rpm_limit);
    let spend_limit_nanos = execution_policy.tighten_spend_limit(authenticated.spend_limit_nanos);

    if let Err(err) = gateway
        .check_spend_limits(
            authenticated.owner_user_id.as_deref(),
            &project_id,
            authenticated.project_spend_limit_nanos,
            key_id,
            spend_limit_nanos,
        )
        .await
    {
        reject_early!("admission", map_gateway_auth_error(err));
    }

    if let Err(err) = gateway.acquire_root_rpm(
        authenticated.owner_user_id.as_deref(),
        authenticated.user_rpm_limit,
        &project_id,
        authenticated.project_rpm_limit,
        &principal,
        rpm_limit,
    ) {
        reject_early!("admission", map_gateway_auth_error(err));
    }

    if let Err(error) = gateway.instance_window.admit_http().await {
        let code = error.code();
        let message = error.to_string();
        reject_early!(
            "admission",
            match error {
                crate::instance_window::WindowError::Exhausted { retry_after, .. } =>
                    AudioTranscriptionError::RateLimited {
                        code,
                        message,
                        retry_after_secs: Some(retry_after)
                    },
                _ => AudioTranscriptionError::ServiceUnavailable { code, message },
            }
        );
    }

    // 6. Admit RunObserver (standalone non-conversation run, no GenerationChain/InferenceRun)
    let observer = ingress_observer.admit(
        RunStart {
            id: request.request_id.clone(),
            principal: key_id.to_owned(),
            api_key_id: Some(key_id.to_owned()),
            api_key_name: Some(api_key_name),
            route_id: route.id.to_string(),
            model_display_name: route.display_name.clone(),
            ingress_protocol: AUDIO_TRANSCRIPTIONS_PROTOCOL.to_owned(),
        },
        AdmissionFacts {
            client_request: Arc::new(AiRequest::new(route.id.to_string(), Vec::new())),
            has_new_user: false,
            has_matching_pending_tool_result: false,
            generation_root_id: None,
            generation_parent_id: None,
        },
    );

    let root_request = RootRequest::default();
    let deadline = Deadline::from_now(Duration::from_secs(DEFAULT_TRANSCRIPTION_TIMEOUT_SECS));
    let input = AudioInputSource::Ephemeral {
        ephemeral_key: request.ephemeral_key,
        sha256: request.sha256,
        filename: request.audio.filename,
        mime_type: request.audio.sniffed_mime,
        estimated_duration_ms: request.audio.estimated_duration_ms,
    };

    let result = execute_transcription_on_route(
        gateway,
        &principal,
        &route.id,
        request.fields,
        input,
        root_request,
        Some(observer.clone()),
        cancellation,
        deadline,
        cleanup,
        true,
    )
    .await;

    match result {
        Ok(RouteExecutionOutcome::Complete {
            completed,
            mut cleanup,
            ..
        }) => {
            observer.finish(RunOutcome {
                client_output_committed: true,
                delivery: None,
                delivery_completed_at: Some(chrono::Utc::now().timestamp_millis()),
                status: "completed".to_owned(),
                terminal_reason: None,
                generation_node_id: None,
                generation_root_id: None,
            });
            cleanup.cleanup_now().await;
            Ok(AudioTranscriptionDelivery::Complete(completed))
        }
        Ok(RouteExecutionOutcome::Stream(stream)) => Ok(AudioTranscriptionDelivery::Stream(stream)),
        Err((err, mut cleanup)) => {
            observer.finish(RunOutcome {
                client_output_committed: false,
                delivery: None,
                delivery_completed_at: None,
                status: "failed".to_owned(),
                terminal_reason: Some(err.error_code().to_owned()),
                generation_node_id: None,
                generation_root_id: None,
            });
            cleanup.cleanup_now().await;
            Err(err)
        }
    }
}

/// Reusable hidden non-streaming transcription entry point for Ticket 11
/// (`audio-understanding(stt_bridge)`).
///
/// Shares the outer `RootRequest` (NEVER double-counts API Key Root RPM) while
/// still enforcing Destination RPM, Worker queue/failover, `AttemptObservation`,
/// and `PerAudioMinute` billing.
pub async fn transcribe_artifact_hidden(
    gateway: &Gateway,
    principal: &Principal,
    mut req: HiddenTranscriptionRequest,
) -> Result<HiddenTranscriptionResult, AudioTranscriptionError> {
    req.fields.stream = false;
    req.fields.model = req.route_id.clone();
    validate_request_syntax(&req.fields)?;

    let route = {
        let guard = gateway.model_cache.load();
        guard
            .models()
            .iter()
            .find(|r| (r.id == req.route_id || r.model_id == req.route_id) && r.is_enabled)
            .cloned()
    }
    .ok_or_else(|| AudioTranscriptionError::InvalidRequest {
        param: Some("model".to_owned()),
        code: "model_not_found",
        message: format!("Audio transcription route '{}' not found", req.route_id),
    })?;

    if route.purpose != Some(RoutePurpose::AudioTranscription) {
        return Err(AudioTranscriptionError::InvalidRequest {
            param: Some("model".to_owned()),
            code: "route_purpose_mismatch",
            message: format!(
                "Route '{}' is not configured for audio_transcription",
                route.id
            ),
        });
    }

    let cleanup = Box::new(TranscriptionCleanupGuard::new(gateway.clone(), None));
    let input = AudioInputSource::Artifact {
        artifact_id: req.artifact_id,
        filename: req.filename,
        mime_type: req.input_mime_type,
        estimated_duration_ms: req.estimated_duration_ms,
    };

    let result = execute_transcription_on_route(
        gateway,
        principal,
        &route.id,
        req.fields,
        input,
        req.root_request,
        req.observer,
        req.cancellation,
        req.deadline,
        cleanup,
        false,
    )
    .await;

    match result {
        Ok(RouteExecutionOutcome::Complete {
            completed,
            text,
            worker_id,
            model_id,
            mut cleanup,
        }) => {
            cleanup.cleanup_now().await;
            Ok(HiddenTranscriptionResult {
                text,
                raw_body: completed.body,
                content_type: completed.content_type,
                audio_duration_ms: completed.audio_duration_ms,
                worker_id,
                model_id,
            })
        }
        Ok(RouteExecutionOutcome::Stream(_)) => Err(AudioTranscriptionError::Internal(
            "unexpected streaming delivery in hidden transcription".to_owned(),
        )),
        Err((err, mut cleanup)) => {
            cleanup.cleanup_now().await;
            Err(err)
        }
    }
}

enum RouteExecutionOutcome {
    Complete {
        completed: CompletedTranscription,
        text: String,
        worker_id: String,
        model_id: String,
        cleanup: Box<TranscriptionCleanupGuard>,
    },
    Stream(TranscriptionSseStream),
}

#[allow(clippy::too_many_arguments)]
async fn execute_transcription_on_route(
    gateway: &Gateway,
    principal: &Principal,
    route_id: &str,
    fields: AudioTranscriptionFormFields,
    input: AudioInputSource,
    root_request: RootRequest,
    observer: Option<RunObserver>,
    cancellation: CancellationToken,
    deadline: Deadline,
    mut cleanup: Box<TranscriptionCleanupGuard>,
    finish_observer_on_stream: bool,
) -> Result<RouteExecutionOutcome, (AudioTranscriptionError, Box<TranscriptionCleanupGuard>)> {
    let selector = RouteSelector::new(
        gateway.storage.clone(),
        gateway.cache_affinity.clone(),
        gateway.generation_chains.continuation_lookup(),
        gateway.route_policy_state.clone(),
        gateway.custom_currency.clone(),
    )
    .with_worker_runtime_view(gateway.worker_control_plane().clone());

    let (route_billing, route_display_name) = {
        let guard = gateway.model_cache.load();
        guard
            .get_by_id(route_id)
            .map(|r| (r.billing.clone(), r.display_name.clone()))
            .unwrap_or((None, None))
    };
    let currency = gateway.custom_currency_snapshot();
    let model_turn_id = new_uuid_v7();
    struct TranscriptionTurnGuard {
        observer: Option<RunObserver>,
        model_turn_id: String,
        finished: bool,
    }
    impl TranscriptionTurnGuard {
        fn finish(&mut self, status: &str) {
            if self.finished {
                return;
            }
            self.finished = true;
            if let Some(obs) = &self.observer {
                obs.record(RunEvent::ModelTurnFinished {
                    retention_detached: false,
                    model_turn_id: self.model_turn_id.clone(),
                    status: status.to_owned(),
                });
            }
        }
        fn disarm(&mut self) {
            self.finished = true;
        }
    }
    impl Drop for TranscriptionTurnGuard {
        fn drop(&mut self) {
            self.finish("failed");
        }
    }

    if let Some(obs) = &observer {
        obs.record(RunEvent::ModelTurnStarted {
            retention_detached: false,
            model_turn_id: model_turn_id.clone(),
            route_id: route_id.to_owned(),
            model_display_name: route_display_name,
            route_purpose: Some(RoutePurpose::AudioTranscription),
            estimated_input_tokens: None,
        });
    }
    let mut turn_guard = TranscriptionTurnGuard {
        observer: observer.clone(),
        model_turn_id: model_turn_id.clone(),
        finished: false,
    };
    let mut excluded: HashSet<String> = HashSet::new();
    let mut last_error: Option<AudioTranscriptionError> = None;

    'targets: loop {
        if cancellation.is_cancelled() {
            turn_guard.finish("cancelled");
            return Err((
                AudioTranscriptionError::ServiceUnavailable {
                    code: "cancelled",
                    message: "Request cancelled".to_owned(),
                },
                cleanup,
            ));
        }
        if deadline.is_exceeded() {
            return Err((
                AudioTranscriptionError::GatewayTimeout {
                    code: "deadline_exceeded",
                    message: "Transcription deadline exceeded".to_owned(),
                },
                cleanup,
            ));
        }

        let mut policy = match selector
            .select_independent_with_worker_queue(
                &gateway.model_cache,
                &gateway.rpm_admission,
                &root_request,
                principal,
                route_id,
                0,
                false,
                observer.as_ref(),
                &excluded,
                &std::collections::HashSet::new(),
                &cancellation,
                &deadline,
            )
            .await
        {
            Ok(policy) => policy,
            Err(err) => {
                if let Some(prev) = last_error {
                    return Err((prev, cleanup));
                }
                let mapped = match err.code.as_str() {
                    "deadline_exceeded" => AudioTranscriptionError::GatewayTimeout {
                        code: "deadline_exceeded",
                        message: err.message,
                    },
                    "worker_slot_busy" | "worker_queue_full" => {
                        AudioTranscriptionError::ServiceUnavailable {
                            code: "worker_slot_busy",
                            message: err.message,
                        }
                    }
                    _ => AudioTranscriptionError::ServiceUnavailable {
                        code: "model_unavailable",
                        message: err.message,
                    },
                };
                return Err((mapped, cleanup));
            }
        };

        let Some(target) = policy.next_healthy() else {
            break 'targets;
        };
        let target_key = selected_target_key(&target);

        let Some((worker_id, engine_id, model_id)) = target.destination.as_worker() else {
            excluded.insert(target_key);
            continue 'targets;
        };
        let worker_id = worker_id.as_str().to_owned();
        let engine_id = engine_id.as_str().to_owned();
        let model_id = model_id.as_str().to_owned();

        // Load Worker & WorkerModel records for strict capability matrix and cost resolution
        let worker_record = match gateway.storage.workers().get_worker(&worker_id).await {
            Ok(Some(rec)) => rec,
            Ok(None) => {
                excluded.insert(target_key);
                continue 'targets;
            }
            Err(err) => {
                return Err((AudioTranscriptionError::Internal(err.to_string()), cleanup));
            }
        };

        let worker_model = match gateway
            .storage
            .workers()
            .get_worker_model(&worker_id, &engine_id, &model_id)
            .await
        {
            Ok(Some(rec)) => rec,
            Ok(None) => {
                excluded.insert(target_key);
                continue 'targets;
            }
            Err(err) => {
                return Err((AudioTranscriptionError::Internal(err.to_string()), cleanup));
            }
        };

        // Strict capability validation BEFORE dispatching or consuming retry budget
        if let Err(err) = validate_worker_model_capabilities(&fields, &worker_model.capabilities) {
            return Err((err, cleanup));
        }

        // Resolve Worker cost configuration (model override > worker default > Untracked)
        let model_cost_str = worker_model
            .cost_config_json
            .as_ref()
            .map(serde_json::Value::to_string);
        let worker_cost_str = worker_record
            .cost_config_json
            .as_ref()
            .map(serde_json::Value::to_string);
        let worker_cost =
            WorkerCostConfig::resolve(model_cost_str.as_deref(), worker_cost_str.as_deref())
                .unwrap_or(WorkerCostConfig::Untracked);

        // Retry loop on the same worker target
        loop {
            if cancellation.is_cancelled() {
                return Err((
                    AudioTranscriptionError::ServiceUnavailable {
                        code: "cancelled",
                        message: "Request cancelled".to_owned(),
                    },
                    cleanup,
                ));
            }
            if !policy.retry_current() {
                excluded.insert(target_key.clone());
                continue 'targets;
            }

            // Enforce Destination RPM
            if let Err(_retry_at) = gateway
                .rpm_admission
                .try_record_worker_send_if_limited(&target.destination)
            {
                policy.release_unsent_exception();
                excluded.insert(target_key.clone());
                last_error = Some(AudioTranscriptionError::RateLimited {
                    code: "target_rpm_exceeded",
                    message: "Destination RPM limit reached".to_owned(),
                    retry_after_secs: Some(1),
                });
                continue 'targets;
            }

            let cost_ctx = AttemptCostContext {
                pricing: None,
                worker_cost: Some(worker_cost.clone()),
                cost_basis: worker_cost.cost_basis(),
                billing: route_billing.clone(),
                billable: true,
                currency: currency.clone(),
                route_purpose: Some(RoutePurpose::AudioTranscription),
            };

            let attempt = AttemptObservation::new_worker(
                observer.clone(),
                model_turn_id.clone(),
                target_key.clone(),
                worker_id.clone(),
                worker_record.name.clone(),
                engine_id.clone(),
                model_id.clone(),
                AUDIO_TRANSCRIPTIONS_PROTOCOL.to_owned(),
                format!("worker://{worker_id}/{engine_id}/{model_id}"),
                cost_ctx,
            );

            let task_id_str = new_uuid_v7();
            let task_id = TaskId::new(task_id_str.clone());
            cleanup.record_task(worker_id.clone(), task_id_str.clone());

            // Issue GET download grant for input audio
            let (download_source, expected_sha256) = match &input {
                AudioInputSource::Ephemeral {
                    ephemeral_key,
                    sha256,
                    ..
                } => (
                    DownloadTransferSource::EphemeralFile {
                        ephemeral_key: ephemeral_key.clone(),
                    },
                    Some(sha256.clone()),
                ),
                AudioInputSource::Artifact { artifact_id, .. } => (
                    DownloadTransferSource::Artifact {
                        artifact_id: artifact_id.as_str().to_owned(),
                    },
                    None,
                ),
            };

            let download_grant = match gateway
                .worker_transfer_service()
                .issue_download_grant(IssueDownloadGrantRequest {
                    worker_id: worker_id.clone(),
                    task_id: task_id_str.clone(),
                    principal: Some(principal.continuation_key()),
                    source: download_source,
                    ttl_ms: None,
                    expected_sha256,
                })
                .await
            {
                Ok(issued) => issued.grant,
                Err(err) => {
                    attempt.finish(
                        "failed",
                        None,
                        Some("transfer_grant_failed".to_owned()),
                        None,
                        Some(&FailureDiagnostic {
                            source: Some("platform".to_owned()),
                            code: Some("transfer_grant_failed".to_owned()),
                            message: Some(err.to_string()),
                            status_code: None,
                            upstream_code: None,
                        }),
                    );
                    return Err((AudioTranscriptionError::Internal(err.to_string()), cleanup));
                }
            };

            let mut transfer_grants = BTreeMap::new();
            transfer_grants.insert(INPUT_TRANSFER_KEY.to_owned(), download_grant);

            // For non-streaming requests, also issue a PUT upload grant for > 2 MiB transcript fallback
            if !fields.stream {
                match gateway
                    .worker_transfer_service()
                    .issue_upload_grant(IssueUploadGrantRequest {
                        worker_id: worker_id.clone(),
                        task_id: task_id_str.clone(),
                        principal: principal.continuation_key(),
                        max_bytes: Some(MAX_TRANSFER_OBJECT_BYTES),
                        allowed_mime_prefixes: vec![
                            "application/json".to_owned(),
                            "text/".to_owned(),
                        ],
                        ttl_ms: None,
                    })
                    .await
                {
                    Ok(issued) => {
                        transfer_grants.insert(OUTPUT_TRANSFER_KEY.to_owned(), issued.grant);
                    }
                    Err(err) => {
                        tracing::warn!(
                            worker_id = %worker_id,
                            task_id = %task_id_str,
                            error = %err,
                            "unable to issue optional transcript fallback upload grant"
                        );
                    }
                }
            }

            let remaining_ms = u64::try_from(deadline.remaining().as_millis())
                .unwrap_or(u64::MAX)
                .max(1_000);

            let submit = TaskSubmit {
                task_id: task_id.clone(),
                engine_id: WorkerEngineId::new(engine_id.clone()),
                model_id: WorkerModelId::new(model_id.clone()),
                timeout_ms: remaining_ms,
                transfer_grants,
                stream_id: None,
                payload: TaskPayload::Stt(SttTaskPayload {
                    input_transfer_key: INPUT_TRANSFER_KEY.to_owned(),
                    input_mime_type: Some(input.mime_type().to_owned()),
                    filename: input.filename().map(ToOwned::to_owned),
                    language: fields.language.clone(),
                    languages: fields.languages.clone(),
                    prompt: fields.prompt.clone(),
                    keywords: fields.keywords.clone(),
                    response_format: fields.response_format,
                    temperature: fields.temperature,
                    timestamp_granularities: fields.timestamp_granularities.clone(),
                    stream: fields.stream,
                    include_logprobs: fields.include.iter().any(|v| v == "logprobs"),
                    chunking_strategy: fields.chunking_strategy.clone(),
                    known_speaker_names: fields.known_speaker_names.clone(),
                    known_speaker_reference_keys: fields.known_speaker_references.clone(),
                    engine_params: None,
                }),
            };

            let handle = match gateway
                .worker_control_plane()
                .submit_task(&worker_id, submit)
                .await
            {
                Ok(h) => h,
                Err(dispatch_err) => {
                    let task_err = dispatch_err.to_task_error();
                    attempt.finish(
                        "failed",
                        None,
                        Some(task_err.code.as_str().to_owned()),
                        None,
                        Some(&FailureDiagnostic {
                            source: Some("worker".to_owned()),
                            code: Some(task_err.code.as_str().to_owned()),
                            message: Some(task_err.message.clone()),
                            status_code: None,
                            upstream_code: Some(task_err.code.as_str().to_owned()),
                        }),
                    );
                    let now_ms = chrono::Utc::now().timestamp_millis().max(0) as u64;
                    let disp = policy.record_worker_failure(&target, &task_err, false, now_ms, 0.5);
                    last_error = Some(map_task_error(&task_err));
                    match disp {
                        AttemptFailureDisposition::RetrySame { delay } => {
                            tokio::time::sleep(delay).await;
                            continue;
                        }
                        AttemptFailureDisposition::TryNextTarget => {
                            excluded.insert(target_key.clone());
                            continue 'targets;
                        }
                        AttemptFailureDisposition::Stop => {
                            return Err((map_task_error(&task_err), cleanup));
                        }
                    }
                }
            };

            let estimated_duration_ms = input.estimated_duration_ms();

            if !fields.stream {
                // Non-streaming path: wait for terminal TaskOutcome
                let outcome = tokio::select! {
                    biased;
                    _ = cancellation.cancelled() => {
                        let _ = gateway
                            .worker_control_plane()
                            .cancel_task(&worker_id, &task_id, TaskCancelReason::CallerDisconnected)
                            .await;
                        attempt.finish("cancelled", None, Some("caller_disconnected".to_owned()), None, None);
                        return Err((
                            AudioTranscriptionError::ServiceUnavailable {
                                code: "cancelled",
                                message: "Request cancelled".to_owned(),
                            },
                            cleanup,
                        ));
                    }
                    res = handle.finished => match res {
                        Ok(outcome) => outcome,
                        Err(_) => TaskOutcome::Failed {
                            error: TaskError::new(
                                TaskErrorCode::ExecutionFailed,
                                "worker task channel closed unexpectedly",
                            ),
                        },
                    },
                };

                match outcome {
                    TaskOutcome::Succeeded { output, usage } => {
                        let (content_type, body, text) = match resolve_task_output(
                            gateway,
                            principal,
                            &worker_id,
                            &task_id_str,
                            fields.response_format,
                            output,
                        )
                        .await
                        {
                            Ok(resolved) => resolved,
                            Err(err) => {
                                attempt.finish(
                                    "failed",
                                    None,
                                    Some(err.error_code().to_owned()),
                                    None,
                                    None,
                                );
                                return Err((err, cleanup));
                            }
                        };

                        let effective_duration_ms = usage
                            .audio_duration_ms
                            .and_then(|v| i64::try_from(v).ok())
                            .or(estimated_duration_ms);

                        if effective_duration_ms.is_some() {
                            attempt.confirm_confirmed_usage(ConfirmedUsage {
                                audio_duration_ms: effective_duration_ms,
                                ..Default::default()
                            });
                        } else {
                            attempt.record_unreported_usage();
                        }
                        attempt.finish("completed", Some(200), None, None, None);
                        turn_guard.finish("completed");
                        policy
                            .state()
                            .record_success(policy.context(), &target_key, policy.current_epoch())
                            .await;
                        policy.accept_current();

                        return Ok(RouteExecutionOutcome::Complete {
                            completed: CompletedTranscription {
                                content_type,
                                body,
                                audio_duration_ms: effective_duration_ms,
                            },
                            text,
                            worker_id,
                            model_id,
                            cleanup,
                        });
                    }
                    TaskOutcome::Failed { error } => {
                        attempt.finish(
                            "failed",
                            None,
                            Some(error.code.as_str().to_owned()),
                            None,
                            Some(&FailureDiagnostic {
                                source: Some("worker".to_owned()),
                                code: Some(error.code.as_str().to_owned()),
                                message: Some(error.message.clone()),
                                status_code: None,
                                upstream_code: Some(error.code.as_str().to_owned()),
                            }),
                        );
                        let now_ms = chrono::Utc::now().timestamp_millis().max(0) as u64;
                        let disp =
                            policy.record_worker_failure(&target, &error, false, now_ms, 0.5);
                        last_error = Some(map_task_error(&error));
                        match disp {
                            AttemptFailureDisposition::RetrySame { delay } => {
                                if let Err(err) =
                                    wait_retry_backoff(delay, &cancellation, &deadline).await
                                {
                                    if matches!(
                                        err,
                                        AudioTranscriptionError::ServiceUnavailable {
                                            code: "cancelled",
                                            ..
                                        }
                                    ) {
                                        turn_guard.finish("cancelled");
                                    }
                                    return Err((err, cleanup));
                                }
                                continue;
                            }
                            AttemptFailureDisposition::TryNextTarget => {
                                excluded.insert(target_key.clone());
                                continue 'targets;
                            }
                            AttemptFailureDisposition::Stop => {
                                return Err((map_task_error(&error), cleanup));
                            }
                        }
                    }
                }
            } else {
                // Streaming path (`stream = true`): wait for FIRST transcript event or terminal outcome
                // BEFORE committing client output (so pre-first-event failures can still failover!).
                let mut progress_rx = handle.progress;
                let mut finished_rx = handle.finished;
                let mut first_event: Option<TranscriptionSseEvent> = None;
                let mut immediate_outcome: Option<TaskOutcome> = None;

                loop {
                    tokio::select! {
                        biased;
                        _ = cancellation.cancelled() => {
                            let _ = gateway
                                .worker_control_plane()
                                .cancel_task(&worker_id, &task_id, TaskCancelReason::CallerDisconnected)
                                .await;
                            attempt.finish("cancelled", None, Some("caller_disconnected".to_owned()), None, None);
                            turn_guard.finish("cancelled");
                            return Err((
                                AudioTranscriptionError::ServiceUnavailable {
                                    code: "cancelled",
                                    message: "Request cancelled".to_owned(),
                                },
                                cleanup,
                            ));
                        }
                        maybe_prog = progress_rx.recv() => {
                            match maybe_prog {
                                Some(prog) => {
                                    if let Some(ev) = prog.transcript_event {
                                        first_event = Some(convert_transcript_stream_event(ev));
                                        break;
                                    }
                                }
                                None => {
                                    // Progress closed; wait for finished
                                    immediate_outcome = Some(match (&mut finished_rx).await {
                                        Ok(o) => o,
                                        Err(_) => TaskOutcome::Failed {
                                            error: TaskError::new(
                                                TaskErrorCode::ExecutionFailed,
                                                "worker task closed before producing output",
                                            ),
                                        },
                                    });
                                    break;
                                }
                            }
                        }
                        res = &mut finished_rx => {
                            immediate_outcome = Some(match res {
                                Ok(o) => o,
                                Err(_) => TaskOutcome::Failed {
                                    error: TaskError::new(
                                        TaskErrorCode::ExecutionFailed,
                                        "worker task closed unexpectedly",
                                    ),
                                },
                            });
                            break;
                        }
                    }
                }

                // If worker failed before emitting any SSE event -> allow failover!
                if let Some(TaskOutcome::Failed { error }) = immediate_outcome {
                    attempt.finish(
                        "failed",
                        None,
                        Some(error.code.as_str().to_owned()),
                        None,
                        Some(&FailureDiagnostic {
                            source: Some("worker".to_owned()),
                            code: Some(error.code.as_str().to_owned()),
                            message: Some(error.message.clone()),
                            status_code: None,
                            upstream_code: Some(error.code.as_str().to_owned()),
                        }),
                    );
                    let now_ms = chrono::Utc::now().timestamp_millis().max(0) as u64;
                    let disp = policy.record_worker_failure(&target, &error, false, now_ms, 0.5);
                    last_error = Some(map_task_error(&error));
                    match disp {
                        AttemptFailureDisposition::RetrySame { delay } => {
                            tokio::time::sleep(delay).await;
                            continue;
                        }
                        AttemptFailureDisposition::TryNextTarget => {
                            excluded.insert(target_key.clone());
                            continue 'targets;
                        }
                        AttemptFailureDisposition::Stop => {
                            return Err((map_task_error(&error), cleanup));
                        }
                    }
                }

                // Client Output Commit! No failover allowed from this point onward.
                policy
                    .state()
                    .record_success(policy.context(), &target_key, policy.current_epoch())
                    .await;
                policy.accept_current();

                let (sse_tx, sse_rx) =
                    mpsc::channel::<Result<TranscriptionSseEvent, AudioTranscriptionError>>(64);
                let gw_clone = gateway.clone();
                let principal_clone = principal.clone();
                let worker_id_clone = worker_id.clone();
                let task_id_clone = task_id.clone();
                let task_id_str_clone = task_id_str.clone();
                let format = fields.response_format;
                let observer_for_stream = if finish_observer_on_stream {
                    observer.clone()
                } else {
                    None
                };

                let model_turn_id_for_stream = model_turn_id.clone();
                // Ownership of `ModelTurnFinished` transfers to the spawned stream pump & `ActiveStreamCancelGuard`.
                turn_guard.disarm();

                // Spawn background pump; stream drop drops `sse_rx`, which causes `sse_tx.send().await`
                // (or `sse_tx.closed()`) to wake immediately and trigger `ActiveStreamCancelGuard`!
                tokio::spawn(async move {
                    let mut guard = ActiveStreamCancelGuard {
                        gateway: gw_clone.clone(),
                        worker_id: worker_id_clone.clone(),
                        task_id: task_id_clone.clone(),
                        model_turn_id: model_turn_id_for_stream,
                        armed: true,
                        cleanup: Some(cleanup),
                        attempt: Some(attempt),
                        observer: observer_for_stream,
                    };
                    let mut accumulated = String::new();

                    if let Some(ev) = first_event {
                        accumulate_transcript_event(&mut accumulated, &ev);
                        if sse_tx.send(Ok(ev)).await.is_err() {
                            return; // Guard drops -> sends TaskCancel(CallerDisconnected) & cleans up!
                        }
                    }

                    // Drain any remaining progress events and await terminal outcome
                    let terminal = if let Some(outcome) = immediate_outcome {
                        // Drain any buffered progress events first
                        while let Ok(prog) = progress_rx.try_recv() {
                            if let Some(ev) = prog.transcript_event {
                                let sse = convert_transcript_stream_event(ev);
                                accumulate_transcript_event(&mut accumulated, &sse);
                                if sse_tx.send(Ok(sse)).await.is_err() {
                                    return;
                                }
                            }
                        }
                        outcome
                    } else {
                        let outcome_opt;
                        loop {
                            tokio::select! {
                                biased;
                                _ = sse_tx.closed() => {
                                    return; // Client disconnected -> guard drops & sends TaskCancel!
                                }
                                maybe_prog = progress_rx.recv() => {
                                    match maybe_prog {
                                        Some(prog) => {
                                            if let Some(ev) = prog.transcript_event {
                                                let sse = convert_transcript_stream_event(ev);
                                                accumulate_transcript_event(&mut accumulated, &sse);
                                                if sse_tx.send(Ok(sse)).await.is_err() {
                                                    return;
                                                }
                                            }
                                        }
                                        None => {
                                            outcome_opt = match (&mut finished_rx).await {
                                                Ok(o) => o,
                                                Err(_) => TaskOutcome::Failed {
                                                    error: TaskError::new(
                                                        TaskErrorCode::ExecutionFailed,
                                                        "worker disconnected mid-stream",
                                                    ),
                                                },
                                            };
                                            break;
                                        }
                                    }
                                }
                                res = &mut finished_rx => {
                                    // Drain any remaining buffered progress before terminal
                                    while let Ok(prog) = progress_rx.try_recv() {
                                        if let Some(ev) = prog.transcript_event {
                                            let sse = convert_transcript_stream_event(ev);
                                            accumulate_transcript_event(&mut accumulated, &sse);
                                            if sse_tx.send(Ok(sse)).await.is_err() {
                                                return;
                                            }
                                        }
                                    }
                                    outcome_opt = match res {
                                        Ok(o) => o,
                                        Err(_) => TaskOutcome::Failed {
                                            error: TaskError::new(
                                                TaskErrorCode::ExecutionFailed,
                                                "worker disconnected mid-stream",
                                            ),
                                        },
                                    };
                                    break;
                                }
                            }
                        }
                        outcome_opt
                    };

                    match terminal {
                        TaskOutcome::Succeeded { output, usage } => {
                            let final_text = match resolve_task_output(
                                &gw_clone,
                                &principal_clone,
                                &worker_id_clone,
                                &task_id_str_clone,
                                format,
                                output,
                            )
                            .await
                            {
                                Ok((_, _, text)) if !text.is_empty() => text,
                                _ => accumulated,
                            };

                            let effective_duration_ms = usage
                                .audio_duration_ms
                                .and_then(|v| i64::try_from(v).ok())
                                .or(estimated_duration_ms);

                            let usage_json = effective_duration_ms.map(|ms| {
                                json!({
                                    "type": "duration",
                                    "seconds": (ms as f64) / 1000.0,
                                })
                            });

                            let _ = sse_tx
                                .send(Ok(TranscriptionSseEvent::Done {
                                    text: final_text,
                                    usage: usage_json,
                                }))
                                .await;

                            if let Some(attempt) = guard.attempt.take() {
                                if effective_duration_ms.is_some() {
                                    attempt.confirm_confirmed_usage(ConfirmedUsage {
                                        audio_duration_ms: effective_duration_ms,
                                        ..Default::default()
                                    });
                                } else {
                                    attempt.record_unreported_usage();
                                }
                                attempt.finish("completed", Some(200), None, None, None);
                            }
                            if let Some(obs) = guard.observer.take() {
                                obs.record(RunEvent::ModelTurnFinished {
                                    retention_detached: false,
                                    model_turn_id: guard.model_turn_id.clone(),
                                    status: "completed".to_owned(),
                                });
                                obs.finish(RunOutcome {
                                    client_output_committed: true,
                                    delivery: None,
                                    delivery_completed_at: Some(
                                        chrono::Utc::now().timestamp_millis(),
                                    ),
                                    status: "completed".to_owned(),
                                    terminal_reason: None,
                                    generation_node_id: None,
                                    generation_root_id: None,
                                });
                            }
                            guard.disarm();
                            guard.finish_cleanup().await;
                        }
                        TaskOutcome::Failed { error } => {
                            let mapped = map_task_error(&error);
                            let _ = sse_tx.send(Err(mapped.clone())).await;
                            if let Some(attempt) = guard.attempt.take() {
                                attempt.finish(
                                    "failed",
                                    None,
                                    Some(error.code.as_str().to_owned()),
                                    None,
                                    Some(&FailureDiagnostic {
                                        source: Some("worker".to_owned()),
                                        code: Some(error.code.as_str().to_owned()),
                                        message: Some(error.message.clone()),
                                        status_code: None,
                                        upstream_code: Some(error.code.as_str().to_owned()),
                                    }),
                                );
                            }
                            if let Some(obs) = guard.observer.take() {
                                obs.record(RunEvent::ModelTurnFinished {
                                    retention_detached: false,
                                    model_turn_id: guard.model_turn_id.clone(),
                                    status: "failed".to_owned(),
                                });
                                obs.finish(RunOutcome {
                                    client_output_committed: true,
                                    delivery: None,
                                    delivery_completed_at: None,
                                    status: "failed".to_owned(),
                                    terminal_reason: Some(error.code.as_str().to_owned()),
                                    generation_node_id: None,
                                    generation_root_id: None,
                                });
                            }
                            guard.disarm();
                            guard.finish_cleanup().await;
                        }
                    }
                });

                let stream = tokio_stream::wrappers::ReceiverStream::new(sse_rx);
                return Ok(RouteExecutionOutcome::Stream(TranscriptionSseStream::new(
                    stream,
                )));
            }
        }
    }

    Err((
        last_error.unwrap_or_else(|| AudioTranscriptionError::ServiceUnavailable {
            code: "model_unavailable",
            message: "No eligible Worker target available for audio transcription".to_owned(),
        }),
        cleanup,
    ))
}

async fn wait_retry_backoff(
    delay: Duration,
    cancellation: &CancellationToken,
    deadline: &Deadline,
) -> Result<(), AudioTranscriptionError> {
    tokio::select! {
        biased;
        _ = cancellation.cancelled() => Err(AudioTranscriptionError::ServiceUnavailable {
            code: "cancelled",
            message: "Request cancelled".to_owned(),
        }),
        _ = tokio::time::sleep(deadline.remaining()) => Err(AudioTranscriptionError::GatewayTimeout {
            code: "deadline_exceeded",
            message: "Transcription deadline exceeded".to_owned(),
        }),
        _ = tokio::time::sleep(delay) => Ok(()),
    }
}

fn accumulate_transcript_event(accumulated: &mut String, ev: &TranscriptionSseEvent) {
    match ev {
        TranscriptionSseEvent::Delta { delta, .. } => {
            accumulated.push_str(delta);
        }
        TranscriptionSseEvent::Segment { text, .. } => {
            if !accumulated.is_empty() {
                accumulated.push(' ');
            }
            accumulated.push_str(text);
        }
        TranscriptionSseEvent::Done { .. } => {}
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn transcription_cleanup_survives_caller_cancellation() -> anyhow::Result<()> {
        use stravia_worker::{CreateWorker, DynWorkerStorage, OrphanEphemeralFileCleaner};
        use stravia_worker_contract::{DeploymentMode, WorkerAdminState};
        use tokio::sync::Notify;

        struct BlockingCleaner {
            revoked: mpsc::UnboundedSender<String>,
            resume: Arc<Notify>,
        }

        #[async_trait::async_trait]
        impl OrphanEphemeralFileCleaner for BlockingCleaner {
            async fn delete_ephemeral_file(&self, key: &str) -> anyhow::Result<()> {
                self.revoked.send(key.to_owned())?;
                self.resume.notified().await;
                Ok(())
            }
        }

        let storage: DynWorkerStorage =
            Arc::new(crate::storage::MemoryStorage::new(vec![], vec![], vec![]));
        let worker = storage
            .workers()
            .create_worker(CreateWorker {
                deployment_mode: DeploymentMode::Remote,
                name: "cleanup-test".to_owned(),
                notes: String::new(),
                tags: vec![],
                admin_state: WorkerAdminState::Active,
                node_policy: Default::default(),
                cost_config_json: None,
            })
            .await?;
        let dir = tempfile::tempdir()?;
        let store = stravia_worker::EphemeralTransferStore::new(dir.path());
        // Keep the request file distinct so grant revocation cannot delete it for us.
        let request = store.put_bytes(b"request", 64).await?;
        let path = store.resolve_key_path(&request.ephemeral_key)?;
        let (revoked, mut events) = mpsc::unbounded_channel();
        let resume = Arc::new(Notify::new());
        let cleaner: Arc<dyn OrphanEphemeralFileCleaner> = Arc::new(BlockingCleaner {
            revoked,
            resume: resume.clone(),
        });
        let mut guard = TranscriptionCleanupGuard {
            transfer_service: stravia_worker::WorkerTransferService::new(
                storage,
                None,
                store.clone(),
                Arc::new(arc_swap::ArcSwap::from_pointee(cleaner)),
            ),
            ephemeral_store: store.clone(),
            ephemeral_key: Some(request.ephemeral_key),
            dispatched_tasks: vec![],
        };
        let mut keys = Vec::new();
        for task in ["first", "second"] {
            let key = store.put_bytes(task.as_bytes(), 64).await?.ephemeral_key;
            guard
                .transfer_service
                .issue_download_grant(IssueDownloadGrantRequest {
                    worker_id: worker.id.clone(),
                    task_id: task.to_owned(),
                    principal: None,
                    source: DownloadTransferSource::EphemeralFile {
                        ephemeral_key: key.clone(),
                    },
                    ttl_ms: None,
                    expected_sha256: None,
                })
                .await?;
            guard.record_task(worker.id.clone(), task.to_owned());
            keys.push(key);
        }

        let caller = tokio::spawn(async move { guard.cleanup_now().await });
        assert_eq!(events.recv().await.as_ref(), Some(&keys[0]));
        caller.abort();
        assert!(caller.await.unwrap_err().is_cancelled());
        resume.notify_one();
        assert_eq!(events.recv().await.as_ref(), Some(&keys[1]));
        resume.notify_one();
        // The cleanup task owns the only sender through the transfer service.
        assert_eq!(events.recv().await, None);
        assert!(!path.try_exists()?);
        Ok(())
    }

    #[tokio::test(start_paused = true)]
    async fn wait_retry_backoff_exits_immediately_on_cancellation_and_deadline() {
        let retry = Duration::from_secs(30);
        let cancel = CancellationToken::new();
        let deadline = Deadline::fixed_after(Duration::from_secs(60));
        cancel.cancel();
        let started = tokio::time::Instant::now();
        let err = wait_retry_backoff(retry, &cancel, &deadline)
            .await
            .expect_err("cancelled backoff must abort immediately");
        assert_eq!(started.elapsed(), Duration::ZERO);
        assert!(matches!(
            err,
            AudioTranscriptionError::ServiceUnavailable {
                code: "cancelled",
                ..
            }
        ));

        let cancel2 = CancellationToken::new();
        let short_deadline = Deadline::fixed_after(Duration::from_millis(10));
        let err2 = wait_retry_backoff(retry, &cancel2, &short_deadline)
            .await
            .expect_err("deadline-exceeded backoff must abort promptly");
        assert_eq!(short_deadline.remaining(), Duration::ZERO);
        assert!(started.elapsed() < retry);
        assert!(matches!(
            err2,
            AudioTranscriptionError::GatewayTimeout {
                code: "deadline_exceeded",
                ..
            }
        ));
    }

    #[test]
    fn accumulate_transcript_event_preserves_segment_only_transcripts() {
        let mut acc = String::new();
        accumulate_transcript_event(
            &mut acc,
            &TranscriptionSseEvent::Segment {
                id: Some("seg-1".to_owned()),
                start: 0.0,
                end: 1.5,
                text: "Hello world".to_owned(),
                speaker: None,
            },
        );
        accumulate_transcript_event(
            &mut acc,
            &TranscriptionSseEvent::Segment {
                id: Some("seg-2".to_owned()),
                start: 1.5,
                end: 3.0,
                text: "from segment drain".to_owned(),
                speaker: None,
            },
        );
        assert_eq!(acc, "Hello world from segment drain");
    }

    #[test]
    fn wire_metadata_redaction_never_contains_raw_audio_bytes() {
        let fields = AudioTranscriptionFormFields {
            model: "whisper-local".to_owned(),
            language: Some("zh".to_owned()),
            prompt: Some("Technical meeting".to_owned()),
            response_format: SttResponseFormat::VerboseJson,
            known_speaker_names: vec!["Alice".to_owned()],
            known_speaker_references: vec!["secret_raw_base64_reference_audio_bytes".to_owned()],
            ..Default::default()
        };
        let meta = AudioPartMetadata {
            field_name: "file".to_owned(),
            filename: Some("recording.wav".to_owned()),
            declared_mime: Some("audio/wav".to_owned()),
            sniffed_mime: "audio/wav".to_owned(),
            size_bytes: 123_456,
            estimated_duration_ms: Some(3850),
        };
        let payload = fields.to_redacted_wire_payload(&meta);
        let serialized = serde_json::to_string(&payload).unwrap();

        assert_eq!(payload["multipart_audio_redacted"], true);
        assert_eq!(payload["file"]["field_name"], "file");
        assert_eq!(payload["file"]["filename"], "recording.wav");
        assert_eq!(payload["file"]["declared_mime"], "audio/wav");
        assert_eq!(payload["file"]["sniffed_mime"], "audio/wav");
        assert_eq!(payload["file"]["size_bytes"], 123_456);
        assert_eq!(payload["file"]["estimated_duration_ms"], 3850);
        assert_eq!(payload["fields"]["model"], "whisper-local");
        assert_eq!(payload["fields"]["language"], "zh");
        assert_eq!(payload["fields"]["prompt"], "Technical meeting");
        assert_eq!(payload["fields"]["known_speaker_references_count"], 1);
        assert!(!serialized.contains("secret_raw_base64_reference_audio_bytes"));
    }
}
