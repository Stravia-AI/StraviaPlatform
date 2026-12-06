//! CE-neutral media preprocessing offload seam and three-tier offload policy.
//!
//! Lightweight image normalization (Lanczos3) and Office document extraction
//! remain local to the Platform process by default (`OffloadPolicy::LocalOnly`).
//! Heavy media capabilities without a local Platform implementation (e.g. audio
//! transcoding, PDF page rendering, video frame extraction) always fail closed
//! when no eligible remote worker backend is available.

use std::time::Instant;

use async_trait::async_trait;
use serde::{Deserialize, Serialize};
use stravia_runtime_contract::artifact::ArtifactId;
use stravia_runtime_contract::{CancellationToken, Principal};

/// Three-tier offload preference for media preprocessing capabilities.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum OffloadPolicy {
    /// Execute locally in the Platform process (default for lightweight media).
    #[default]
    LocalOnly,
    /// Prefer offloading to an available remote worker; fall back to local
    /// execution (with visible diagnostics) when no worker is available.
    PreferWorker,
    /// Require remote worker execution; fail closed if no worker is available.
    WorkerOnly,
}

/// Preprocessing capability category routed through the offload seam.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum MediaPreprocessCapability {
    ImageNormalize,
    OfficeExtract,
    AudioTranscode,
    PdfRender,
    VideoFrameExtract,
}

impl MediaPreprocessCapability {
    /// Whether the Platform has an equivalent in-process local implementation.
    /// Capabilities without a local implementation always fail closed when no
    /// remote worker is available, regardless of `OffloadPolicy`.
    pub const fn has_local_implementation(self) -> bool {
        matches!(self, Self::ImageNormalize | Self::OfficeExtract)
    }

    pub const fn as_str(self) -> &'static str {
        match self {
            Self::ImageNormalize => "image_normalize",
            Self::OfficeExtract => "office_extract",
            Self::AudioTranscode => "audio_transcode",
            Self::PdfRender => "pdf_render",
            Self::VideoFrameExtract => "video_frame_extract",
        }
    }
}

/// Where a preprocessing operation actually executed.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ExecutionLocation {
    Local,
    RemoteWorker,
}

impl ExecutionLocation {
    pub const fn as_diagnostic_str(self) -> &'static str {
        match self {
            Self::Local => "local",
            Self::RemoteWorker => "remote_worker",
        }
    }
}

/// Request handed to a [`MediaPreprocessorBackend`] for remote worker offload.
#[derive(Debug, Clone)]
pub struct MediaPreprocessRequest {
    pub principal: Principal,
    pub capability: MediaPreprocessCapability,
    pub source_artifact_id: ArtifactId,
    pub mime_type: String,
    pub size_bytes: u64,
    pub options: serde_json::Value,
}

/// Structured outcome returned by a remote worker or policy executor.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct MediaPreprocessOutcome {
    pub execution_location: ExecutionLocation,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub worker_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub fallback_reason: Option<String>,
    pub payload: serde_json::Value,
}

#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum MediaOffloadError {
    #[error("worker unavailable: {reason}")]
    WorkerUnavailable { reason: String },
    #[error("media offload failed ({code}): {message}")]
    Failed { code: String, message: String },
    #[error("media offload cancelled")]
    Cancelled,
}

impl MediaOffloadError {
    pub fn worker_unavailable(reason: impl Into<String>) -> Self {
        Self::WorkerUnavailable {
            reason: reason.into(),
        }
    }

    pub fn failed(code: impl Into<String>, message: impl Into<String>) -> Self {
        Self::Failed {
            code: code.into(),
            message: message.into(),
        }
    }
}

/// CE-neutral seam for offloading media preprocessing to a remote worker.
#[async_trait]
pub trait MediaPreprocessorBackend: Send + Sync {
    async fn is_worker_available(&self, capability: MediaPreprocessCapability) -> bool;

    async fn offload(
        &self,
        request: MediaPreprocessRequest,
        cancellation: CancellationToken,
        deadline: Instant,
    ) -> Result<MediaPreprocessOutcome, MediaOffloadError>;
}

/// Default CE passthrough/no-op backend: reports no remote worker available so
/// lightweight capabilities stay local and heavy capabilities fail closed.
#[derive(Debug, Default, Clone, Copy)]
pub struct NoopMediaPreprocessorBackend;

#[async_trait]
impl MediaPreprocessorBackend for NoopMediaPreprocessorBackend {
    async fn is_worker_available(&self, _capability: MediaPreprocessCapability) -> bool {
        false
    }

    async fn offload(
        &self,
        request: MediaPreprocessRequest,
        _cancellation: CancellationToken,
        _deadline: Instant,
    ) -> Result<MediaPreprocessOutcome, MediaOffloadError> {
        Err(MediaOffloadError::worker_unavailable(format!(
            "no remote media preprocessor worker available for {}",
            request.capability.as_str()
        )))
    }
}

/// Diagnostic reason emitted when `PreferWorker` falls back to local execution.
pub const FALLBACK_WORKER_UNAVAILABLE_TO_LOCAL: &str = "worker_unavailable_fallback_to_local";

/// Executes a media preprocessing step under the configured [`OffloadPolicy`].
///
/// - Heavy capabilities (`!capability.has_local_implementation()`) ALWAYS
///   require the remote worker backend and fail closed on `WorkerUnavailable`.
/// - Capabilities with a local implementation obey `LocalOnly`, `PreferWorker`
///   (falling back to `local_fn` with explicit `fallback_reason`), and
///   `WorkerOnly` (failing closed when no worker is available).
pub async fn execute_with_offload_policy<F, Fut>(
    backend: &dyn MediaPreprocessorBackend,
    policy: OffloadPolicy,
    request: MediaPreprocessRequest,
    cancellation: CancellationToken,
    deadline: Instant,
    local_fn: F,
) -> Result<MediaPreprocessOutcome, MediaOffloadError>
where
    F: FnOnce() -> Fut,
    Fut: Future<Output = Result<serde_json::Value, MediaOffloadError>>,
{
    let capability = request.capability;
    if !capability.has_local_implementation() {
        return backend.offload(request, cancellation, deadline).await;
    }

    match policy {
        OffloadPolicy::LocalOnly => {
            let payload = local_fn().await?;
            Ok(MediaPreprocessOutcome {
                execution_location: ExecutionLocation::Local,
                worker_id: None,
                fallback_reason: None,
                payload,
            })
        }
        OffloadPolicy::PreferWorker => {
            match backend.offload(request, cancellation, deadline).await {
                Ok(mut outcome) => {
                    outcome.execution_location = ExecutionLocation::RemoteWorker;
                    Ok(outcome)
                }
                Err(MediaOffloadError::WorkerUnavailable { .. }) => {
                    let payload = local_fn().await?;
                    Ok(MediaPreprocessOutcome {
                        execution_location: ExecutionLocation::Local,
                        worker_id: None,
                        fallback_reason: Some(FALLBACK_WORKER_UNAVAILABLE_TO_LOCAL.to_owned()),
                        payload,
                    })
                }
                Err(other) => Err(other),
            }
        }
        OffloadPolicy::WorkerOnly => backend.offload(request, cancellation, deadline).await,
    }
}

#[cfg(test)]
mod tests {
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::time::Duration;

    use super::*;

    struct MockWorkerBackend {
        available: bool,
        calls: AtomicUsize,
    }

    #[async_trait]
    impl MediaPreprocessorBackend for MockWorkerBackend {
        async fn is_worker_available(&self, _capability: MediaPreprocessCapability) -> bool {
            self.available
        }

        async fn offload(
            &self,
            request: MediaPreprocessRequest,
            _cancellation: CancellationToken,
            _deadline: Instant,
        ) -> Result<MediaPreprocessOutcome, MediaOffloadError> {
            self.calls.fetch_add(1, Ordering::SeqCst);
            if !self.available {
                return Err(MediaOffloadError::worker_unavailable("mock offline"));
            }
            Ok(MediaPreprocessOutcome {
                execution_location: ExecutionLocation::RemoteWorker,
                worker_id: Some("wrk-mock-1".into()),
                fallback_reason: None,
                payload: serde_json::json!({ "capability": request.capability.as_str() }),
            })
        }
    }

    fn sample_request(capability: MediaPreprocessCapability) -> MediaPreprocessRequest {
        MediaPreprocessRequest {
            principal: Principal::new("test-key"),
            capability,
            source_artifact_id: ArtifactId::new("art_sample"),
            mime_type: "image/png".into(),
            size_bytes: 128,
            options: serde_json::json!({}),
        }
    }

    #[tokio::test]
    async fn local_only_never_calls_worker_backend() {
        let backend = MockWorkerBackend {
            available: true,
            calls: AtomicUsize::new(0),
        };
        let outcome = execute_with_offload_policy(
            &backend,
            OffloadPolicy::LocalOnly,
            sample_request(MediaPreprocessCapability::ImageNormalize),
            CancellationToken::new(),
            Instant::now() + Duration::from_secs(10),
            || async { Ok(serde_json::json!({ "ran": "local" })) },
        )
        .await
        .expect("local_only succeeds");
        assert_eq!(backend.calls.load(Ordering::SeqCst), 0);
        assert_eq!(outcome.execution_location, ExecutionLocation::Local);
        assert_eq!(outcome.fallback_reason, None);
    }

    #[tokio::test]
    async fn prefer_worker_uses_worker_when_online_and_falls_back_with_diagnostics_when_offline() {
        let online = MockWorkerBackend {
            available: true,
            calls: AtomicUsize::new(0),
        };
        let remote = execute_with_offload_policy(
            &online,
            OffloadPolicy::PreferWorker,
            sample_request(MediaPreprocessCapability::OfficeExtract),
            CancellationToken::new(),
            Instant::now() + Duration::from_secs(10),
            || async { panic!("local fallback should not run when worker is online") },
        )
        .await
        .expect("remote offload succeeds");
        assert_eq!(remote.execution_location, ExecutionLocation::RemoteWorker);
        assert_eq!(remote.worker_id.as_deref(), Some("wrk-mock-1"));
        assert_eq!(remote.fallback_reason, None);

        let offline = MockWorkerBackend {
            available: false,
            calls: AtomicUsize::new(0),
        };
        let fallback = execute_with_offload_policy(
            &offline,
            OffloadPolicy::PreferWorker,
            sample_request(MediaPreprocessCapability::OfficeExtract),
            CancellationToken::new(),
            Instant::now() + Duration::from_secs(10),
            || async { Ok(serde_json::json!({ "ran": "local" })) },
        )
        .await
        .expect("fallback succeeds");
        assert_eq!(fallback.execution_location, ExecutionLocation::Local);
        assert_eq!(
            fallback.fallback_reason.as_deref(),
            Some(FALLBACK_WORKER_UNAVAILABLE_TO_LOCAL)
        );
    }

    #[tokio::test]
    async fn worker_only_and_heavy_capabilities_fail_closed() {
        let noop = NoopMediaPreprocessorBackend;
        let err = execute_with_offload_policy(
            &noop,
            OffloadPolicy::WorkerOnly,
            sample_request(MediaPreprocessCapability::ImageNormalize),
            CancellationToken::new(),
            Instant::now() + Duration::from_secs(10),
            || async { panic!("local_fn must not run for worker_only") },
        )
        .await
        .expect_err("worker_only fails closed");
        assert!(matches!(err, MediaOffloadError::WorkerUnavailable { .. }));

        // Heavy media (no local implementation) always fails closed even under PreferWorker/LocalOnly.
        for policy in [
            OffloadPolicy::LocalOnly,
            OffloadPolicy::PreferWorker,
            OffloadPolicy::WorkerOnly,
        ] {
            let err = execute_with_offload_policy(
                &noop,
                policy,
                sample_request(MediaPreprocessCapability::AudioTranscode),
                CancellationToken::new(),
                Instant::now() + Duration::from_secs(10),
                || async { panic!("heavy capability must never run local_fn") },
            )
            .await
            .expect_err("heavy capability fails closed");
            assert!(matches!(err, MediaOffloadError::WorkerUnavailable { .. }));
        }
    }
}
