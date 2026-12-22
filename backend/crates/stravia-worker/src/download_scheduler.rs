//! Persistent single-worker serial model download scheduler & reconnect auto-resume.
//!
//! Invariants:
//! - At most ONE `running` download job per worker at any time; additional jobs remain `queued`
//!   and auto-start when the active job completes, pauses, fails, or is cancelled.
//! - On worker reconnect (`WorkerEvent::WorkerState` Online), a previously `running` job is
//!   paused if its engine lacks a negotiated feature. Otherwise it is
//!   automatically resumed up to [`MAX_DOWNLOAD_RETRY_ATTEMPTS`] (5) consecutive attempts;
//!   reaching 5 failures transitions the job to `failed` while retaining `.part` files for manual retry.
//! - Gated/private Hub credentials are NEVER persisted in `request_spec_json`; they are transiently
//!   decrypted from encrypted settings right at WS `ModelDownloadStart` dispatch time.

use std::collections::HashMap;
use std::sync::Arc;

use parking_lot::Mutex as SyncMutex;
use serde::{Deserialize, Serialize};
use stravia_runtime_contract::CancellationToken;
use stravia_worker_contract::{
    ENGINE_ID_LLAMA_CPP, HubGatedCredential, HubKind, JobId, MirrorCandidate, MirrorPreference,
    ModelDownloadFile, ModelDownloadStart, ModelSourceKind, ModelSourceMetadata, TaskErrorCode,
    WorkerEngineId, WorkerModelId,
};
use tokio::sync::{Mutex as AsyncMutex, broadcast};

use crate::registry::{
    WorkerConnectionRegistry, WorkerDispatchError, WorkerEvent, WorkerRuntimeConnectionState,
    WorkerRuntimeSnapshot,
};
use crate::settings::get_hub_credential_secret;
use crate::store::DynWorkerStorage;
use crate::types::{
    TransitionDownloadJob, WorkerDownloadJobStage, WorkerDownloadJobStatus,
    WorkerModelDownloadJobRecord,
};

/// Maximum consecutive auto-resume attempts before a download job transitions to `failed`
/// (preserving `.part` staging files for manual retry).
pub const MAX_DOWNLOAD_RETRY_ATTEMPTS: u32 = 5;

/// Non-secret persisted download specification stored in `worker_model_download_jobs.request_spec_json`.
///
/// Secret keys (`hf_token`, `modelscope_token`, `gated_credential`, `authorization`) are strictly
/// absent from this structure and rejected by storage validation.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PersistedDownloadRequestSpec {
    #[serde(default)]
    pub files: Vec<ModelDownloadFile>,
    #[serde(default)]
    pub mirror_preference: MirrorPreference,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub candidate_mirrors: Vec<MirrorCandidate>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub concurrency: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_download_bytes_per_sec: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub source_metadata: Option<ModelSourceMetadata>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub hub: Option<HubKind>,
    #[serde(default)]
    pub gated: bool,
    #[serde(default)]
    pub private_repo: bool,
}

impl PersistedDownloadRequestSpec {
    pub fn requires_gated_credential(&self) -> bool {
        self.gated || self.private_repo || self.source_metadata.as_ref().is_some_and(|s| s.gated)
    }

    pub fn effective_hub(&self) -> HubKind {
        if let Some(hub) = self.hub {
            return hub;
        }
        match self.source_metadata.as_ref().map(|s| s.source_kind) {
            Some(ModelSourceKind::ModelScope) => HubKind::ModelScope,
            _ => HubKind::HuggingFace,
        }
    }
}

pub fn official_hosts_for_hub(hub: HubKind) -> Vec<String> {
    match hub {
        HubKind::HuggingFace => vec!["huggingface.co".to_owned()],
        HubKind::ModelScope => vec!["modelscope.cn".to_owned()],
        HubKind::Custom => Vec::new(),
    }
}

fn supports_text_downloads(runtime: &WorkerRuntimeSnapshot) -> bool {
    runtime
        .negotiated_protocol
        .as_ref()
        .is_some_and(crate::in_memory::text_negotiated)
}

// 快照检查之后可能发生连接替换；以控制面入队时持锁复查的拒绝为准。
fn text_feature_rejected(job: &WorkerModelDownloadJobRecord, error: &WorkerDispatchError) -> bool {
    job.engine_id == ENGINE_ID_LLAMA_CPP
        && matches!(error, WorkerDispatchError::Rejected(err) if err.code == TaskErrorCode::CapabilityDisabled)
}

/// Coordinates single-worker serial download scheduling and reconnect auto-resume.
pub struct WorkerDownloadScheduler {
    storage: DynWorkerStorage,
    registry: Arc<dyn WorkerConnectionRegistry>,
    worker_locks: SyncMutex<HashMap<String, Arc<AsyncMutex<()>>>>,
}

impl WorkerDownloadScheduler {
    pub fn new(storage: DynWorkerStorage, registry: Arc<dyn WorkerConnectionRegistry>) -> Self {
        Self {
            storage,
            registry,
            worker_locks: SyncMutex::new(HashMap::new()),
        }
    }

    pub fn worker_lock(&self, worker_id: &str) -> Arc<AsyncMutex<()>> {
        let mut guard = self.worker_locks.lock();
        Arc::clone(
            guard
                .entry(worker_id.to_owned())
                .or_insert_with(|| Arc::new(AsyncMutex::new(()))),
        )
    }

    /// Build a WS [`ModelDownloadStart`] frame from a persisted DB job, transiently decrypting
    /// the hub credential ONLY when the target repo is gated or private.
    pub async fn build_start_command(
        &self,
        job: &WorkerModelDownloadJobRecord,
    ) -> anyhow::Result<ModelDownloadStart> {
        let spec: PersistedDownloadRequestSpec =
            serde_json::from_value(job.request_spec_json.clone())?;
        let gated_credential = if spec.requires_gated_credential() {
            let hub = spec.effective_hub();
            let allowed_official_hosts = official_hosts_for_hub(hub);
            if allowed_official_hosts.is_empty() {
                None
            } else {
                get_hub_credential_secret(self.storage.settings(), hub)
                    .await?
                    .map(|token| HubGatedCredential {
                        token,
                        allowed_official_hosts,
                    })
            }
        } else {
            None
        };

        Ok(ModelDownloadStart {
            job_id: JobId::new(job.id.clone()),
            engine_id: WorkerEngineId::new(job.engine_id.clone()),
            worker_model_id: WorkerModelId::new(job.worker_model_id.clone()),
            files: spec.files,
            mirror_preference: spec.mirror_preference,
            candidate_mirrors: spec.candidate_mirrors,
            concurrency: spec.concurrency,
            max_download_bytes_per_sec: spec.max_download_bytes_per_sec,
            gated_credential,
            source_metadata: spec.source_metadata,
        })
    }

    /// Enforce single-worker serial scheduling: if `worker_id` is online and has no `running` job,
    /// promote the oldest compatible `queued` job to `running` and dispatch `ModelDownloadStart`.
    /// Incompatible text jobs stay queued without blocking other engines.
    pub async fn schedule_next_for_worker(
        &self,
        worker_id: &str,
    ) -> anyhow::Result<Option<WorkerModelDownloadJobRecord>> {
        let lock = self.worker_lock(worker_id);
        let _guard = lock.lock().await;
        self.schedule_next_locked(worker_id).await
    }

    // Running 不能直接退回 Queued。暂停保留暂存进度，不把能力降级计入重试预算。
    async fn pause_unsupported_text(&self, job_id: &str) -> anyhow::Result<()> {
        self.storage
            .workers()
            .transition_download_job(
                job_id,
                TransitionDownloadJob {
                    expected_statuses: vec![WorkerDownloadJobStatus::Running],
                    next_status: WorkerDownloadJobStatus::Paused,
                    stage: None,
                    downloaded_bytes: None,
                    total_bytes: None,
                    selected_mirror: None,
                    increment_retry_count: false,
                    error_code: Some(Some("worker_feature_unavailable".to_owned())),
                    error_message: Some(Some(
                        "Reconnect a worker with text retrieval support, then resume the download."
                            .to_owned(),
                    )),
                },
                chrono::Utc::now().timestamp_millis(),
            )
            .await?;
        Ok(())
    }

    /// Handle a worker transitioning to `Online`: auto-resume any previously `running` job
    /// (up to [`MAX_DOWNLOAD_RETRY_ATTEMPTS`] consecutive failures before marking `failed`
    /// while preserving `.part` staging files), then schedule the next queued job if idle.
    /// A downgraded worker pauses incompatible text downloads without consuming a retry.
    pub async fn handle_worker_online(&self, worker_id: &str) -> anyhow::Result<()> {
        let lock = self.worker_lock(worker_id);
        let _guard = lock.lock().await;

        let Some(runtime_state) = self.registry.worker_runtime_state(worker_id).await else {
            return Ok(());
        };
        if runtime_state.connection_state != WorkerRuntimeConnectionState::Online {
            return Ok(());
        }

        let workers = self.storage.workers();
        let active = workers
            .list_download_jobs(
                Some(worker_id),
                Some(&[
                    WorkerDownloadJobStatus::Running,
                    WorkerDownloadJobStatus::Queued,
                ]),
            )
            .await?;

        let now_ms = chrono::Utc::now().timestamp_millis();
        if let Some(running_job) = active
            .iter()
            .find(|j| j.status == WorkerDownloadJobStatus::Running)
        {
            let text = running_job.engine_id == ENGINE_ID_LLAMA_CPP;
            if text && !supports_text_downloads(&runtime_state) {
                self.pause_unsupported_text(&running_job.id).await?;
                self.schedule_next_locked(worker_id).await?;
                return Ok(());
            }
            // If the Worker already reported this job active during `Hello` reconciliation,
            // leave it running seamlessly without burning a retry attempt or sending a duplicate Start.
            if runtime_state
                .active_download_job_ids
                .iter()
                .any(|id| id.as_str() == running_job.id)
            {
                return Ok(());
            }

            if running_job.retry_count.saturating_add(1) >= MAX_DOWNLOAD_RETRY_ATTEMPTS {
                // Reached 5 consecutive failures: mark `failed` while preserving `.part` for manual retry.
                let _ = workers
                    .transition_download_job(
                        &running_job.id,
                        TransitionDownloadJob {
                            expected_statuses: vec![WorkerDownloadJobStatus::Running],
                            next_status: WorkerDownloadJobStatus::Failed,
                            stage: None,
                            downloaded_bytes: None,
                            total_bytes: None,
                            selected_mirror: None,
                            increment_retry_count: true,
                            error_code: Some(Some("max_retries_exceeded".to_owned())),
                            error_message: Some(Some(format!(
                                "Download failed after {MAX_DOWNLOAD_RETRY_ATTEMPTS} consecutive reconnect attempts; partial files retained for manual retry."
                            ))),
                        },
                        now_ms,
                    )
                    .await?;
            } else {
                // 文本重派先确认任务仍在运行，等控制面完成同锁能力检查后再记重试。
                let resume = |increment_retry_count| TransitionDownloadJob {
                    expected_statuses: vec![WorkerDownloadJobStatus::Running],
                    next_status: WorkerDownloadJobStatus::Running,
                    stage: None,
                    downloaded_bytes: None,
                    total_bytes: None,
                    selected_mirror: None,
                    increment_retry_count,
                    error_code: None,
                    error_message: None,
                };
                let updated = workers
                    .transition_download_job(&running_job.id, resume(!text), now_ms)
                    .await?;
                if let Some(job) = updated {
                    let start = self.build_start_command(&job).await?;
                    let result = self.registry.start_model_download(worker_id, start).await;
                    if let Err(err) = &result
                        && text_feature_rejected(&job, err)
                    {
                        self.pause_unsupported_text(&job.id).await?;
                        self.schedule_next_locked(worker_id).await?;
                        return Ok(());
                    }
                    if text {
                        workers
                            .transition_download_job(
                                &job.id,
                                resume(true),
                                chrono::Utc::now().timestamp_millis(),
                            )
                            .await?;
                    }
                    match result {
                        Ok(())
                        | Err(WorkerDispatchError::WorkerOffline { .. })
                        | Err(WorkerDispatchError::WorkerInReconnectGrace { .. }) => {}
                        Err(err) => {
                            tracing::warn!(
                                worker_id = %worker_id,
                                job_id = %job.id,
                                error = %err,
                                "failed to auto-resume model download on worker reconnect"
                            );
                        }
                    }
                }
                return Ok(());
            }
        }

        let _ = self.schedule_next_locked(worker_id).await?;
        Ok(())
    }

    /// Handle a terminal `ModelDownloadFinished` event by scheduling the next queued job.
    pub async fn handle_download_finished(&self, worker_id: &str) -> anyhow::Result<()> {
        let _ = self.schedule_next_for_worker(worker_id).await?;
        Ok(())
    }

    async fn schedule_next_locked(
        &self,
        worker_id: &str,
    ) -> anyhow::Result<Option<WorkerModelDownloadJobRecord>> {
        let Some(runtime) = self.registry.worker_runtime_state(worker_id).await else {
            return Ok(None);
        };
        if runtime.connection_state != WorkerRuntimeConnectionState::Online {
            return Ok(None);
        }
        let mut allow_text = supports_text_downloads(&runtime);

        let workers = self.storage.workers();
        let active = workers
            .list_download_jobs(
                Some(worker_id),
                Some(&[
                    WorkerDownloadJobStatus::Running,
                    WorkerDownloadJobStatus::Queued,
                ]),
            )
            .await?;

        // Strict single-worker serial limit: never run more than 1 download job simultaneously.
        if active
            .iter()
            .any(|j| j.status == WorkerDownloadJobStatus::Running)
        {
            return Ok(None);
        }

        while let Some(next_job) = active
            .iter()
            .filter(|job| {
                job.status == WorkerDownloadJobStatus::Queued
                    && (allow_text || job.engine_id != ENGINE_ID_LLAMA_CPP)
            })
            .min_by(|a, b| {
                a.created_at
                    .cmp(&b.created_at)
                    .then_with(|| a.id.cmp(&b.id))
            })
        {
            let start = self.build_start_command(next_job).await?;
            let now_ms = chrono::Utc::now().timestamp_millis();
            let Some(running) = workers
                .transition_download_job(
                    &next_job.id,
                    TransitionDownloadJob {
                        expected_statuses: vec![WorkerDownloadJobStatus::Queued],
                        next_status: WorkerDownloadJobStatus::Running,
                        stage: Some(Some(WorkerDownloadJobStage::Preflight)),
                        downloaded_bytes: None,
                        total_bytes: None,
                        selected_mirror: None,
                        increment_retry_count: false,
                        error_code: Some(None),
                        error_message: Some(None),
                    },
                    now_ms,
                )
                .await?
            else {
                return Ok(None);
            };

            match self.registry.start_model_download(worker_id, start).await {
                Ok(()) => return Ok(Some(running)),
                Err(err) if text_feature_rejected(&running, &err) => {
                    self.pause_unsupported_text(&running.id).await?;
                    allow_text = false;
                }
                Err(WorkerDispatchError::WorkerOffline { .. })
                | Err(WorkerDispatchError::WorkerInReconnectGrace { .. }) => {
                    // Running 不能直接回退为 Queued；重连时由 handle_worker_online 对账恢复。
                    return Ok(None);
                }
                Err(err) => {
                    workers
                        .transition_download_job(
                            &running.id,
                            TransitionDownloadJob {
                                expected_statuses: vec![WorkerDownloadJobStatus::Running],
                                next_status: WorkerDownloadJobStatus::Failed,
                                stage: None,
                                downloaded_bytes: None,
                                total_bytes: None,
                                selected_mirror: None,
                                increment_retry_count: true,
                                error_code: Some(Some("dispatch_failed".to_owned())),
                                error_message: Some(Some(err.to_string())),
                            },
                            chrono::Utc::now().timestamp_millis(),
                        )
                        .await?;
                    return Err(err.into());
                }
            }
        }
        Ok(None)
    }

    /// Background event loop driving reconnect auto-resume and serial next-job dispatch.
    pub async fn run_event_loop(self: Arc<Self>, cancellation: CancellationToken) {
        let mut rx = self.registry.subscribe_events();
        loop {
            let event = tokio::select! {
                _ = cancellation.cancelled() => return,
                recv = rx.recv() => match recv {
                    Ok(ev) => ev,
                    Err(broadcast::error::RecvError::Lagged(_)) => continue,
                    Err(broadcast::error::RecvError::Closed) => return,
                },
            };

            match event {
                WorkerEvent::WorkerState {
                    worker_id,
                    connection_state: WorkerRuntimeConnectionState::Online,
                    ..
                } => {
                    if let Err(err) = self.handle_worker_online(&worker_id).await {
                        tracing::warn!(
                            worker_id = %worker_id,
                            error = ?err,
                            "worker download scheduler failed to handle worker online event"
                        );
                    }
                }
                WorkerEvent::ModelDownload {
                    worker_id,
                    finished: Some(_),
                    ..
                } => {
                    if let Err(err) = self.handle_download_finished(&worker_id).await {
                        tracing::warn!(
                            worker_id = %worker_id,
                            error = ?err,
                            "worker download scheduler failed to schedule next job after completion"
                        );
                    }
                }
                _ => {}
            }
        }
    }
}
