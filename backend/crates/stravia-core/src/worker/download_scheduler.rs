//! Persistent single-worker serial model download scheduler & reconnect auto-resume.
//!
//! Invariants:
//! - At most ONE `running` download job per worker at any time; additional jobs remain `queued`
//!   and auto-start when the active job completes, pauses, fails, or is cancelled.
//! - On worker reconnect (`WorkerEvent::WorkerState` Online), any previously `running` job is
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
    HubGatedCredential, HubKind, JobId, MirrorCandidate, MirrorPreference, ModelDownloadFile,
    ModelDownloadStart, ModelSourceKind, ModelSourceMetadata, WorkerEngineId, WorkerModelId,
};
use tokio::sync::{Mutex as AsyncMutex, broadcast};

use crate::storage::DynStorage;
use crate::worker::registry::{
    WorkerConnectionRegistry, WorkerDispatchError, WorkerEvent, WorkerRuntimeConnectionState,
};
use crate::worker::settings::get_hub_credential_secret;
use crate::worker::types::{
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

/// Coordinates single-worker serial download scheduling and reconnect auto-resume.
pub struct WorkerDownloadScheduler {
    storage: DynStorage,
    registry: Arc<dyn WorkerConnectionRegistry>,
    worker_locks: SyncMutex<HashMap<String, Arc<AsyncMutex<()>>>>,
}

impl WorkerDownloadScheduler {
    pub fn new(storage: DynStorage, registry: Arc<dyn WorkerConnectionRegistry>) -> Self {
        Self {
            storage,
            registry,
            worker_locks: SyncMutex::new(HashMap::new()),
        }
    }

    pub(crate) fn worker_lock(&self, worker_id: &str) -> Arc<AsyncMutex<()>> {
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
    /// promote the oldest `queued` job to `running` and dispatch `ModelDownloadStart`.
    pub async fn schedule_next_for_worker(
        &self,
        worker_id: &str,
    ) -> anyhow::Result<Option<WorkerModelDownloadJobRecord>> {
        let lock = self.worker_lock(worker_id);
        let _guard = lock.lock().await;
        self.schedule_next_locked(worker_id).await
    }

    /// Handle a worker transitioning to `Online`: auto-resume any previously `running` job
    /// (up to [`MAX_DOWNLOAD_RETRY_ATTEMPTS`] consecutive failures before marking `failed`
    /// while preserving `.part` staging files), then schedule the next queued job if idle.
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
                // Auto-resume: increment retry counter and re-dispatch `ModelDownloadStart`
                // (re-delivering any ephemeral gated token in memory).
                let updated = workers
                    .transition_download_job(
                        &running_job.id,
                        TransitionDownloadJob {
                            expected_statuses: vec![WorkerDownloadJobStatus::Running],
                            next_status: WorkerDownloadJobStatus::Running,
                            stage: None,
                            downloaded_bytes: None,
                            total_bytes: None,
                            selected_mirror: None,
                            increment_retry_count: true,
                            error_code: None,
                            error_message: None,
                        },
                        now_ms,
                    )
                    .await?;
                if let Some(job) = updated {
                    let start = self.build_start_command(&job).await?;
                    match self.registry.start_model_download(worker_id, start).await {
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
        let is_online = self
            .registry
            .worker_runtime_state(worker_id)
            .await
            .is_some_and(|s| s.connection_state == WorkerRuntimeConnectionState::Online);
        if !is_online {
            return Ok(None);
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

        // Strict single-worker serial limit: never run more than 1 download job simultaneously.
        if active
            .iter()
            .any(|j| j.status == WorkerDownloadJobStatus::Running)
        {
            return Ok(None);
        }

        let mut queued: Vec<&WorkerModelDownloadJobRecord> = active
            .iter()
            .filter(|j| j.status == WorkerDownloadJobStatus::Queued)
            .collect();
        queued.sort_by(|a, b| {
            a.created_at
                .cmp(&b.created_at)
                .then_with(|| a.id.cmp(&b.id))
        });
        let Some(next_job) = queued.first().copied() else {
            return Ok(None);
        };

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
            Ok(()) => Ok(Some(running)),
            Err(WorkerDispatchError::WorkerOffline { .. })
            | Err(WorkerDispatchError::WorkerInReconnectGrace { .. }) => {
                // Worker dropped while transitioning: revert to queued so reconnect starts cleanly.
                let _ = workers
                    .transition_download_job(
                        &running.id,
                        TransitionDownloadJob {
                            expected_statuses: vec![WorkerDownloadJobStatus::Running],
                            next_status: WorkerDownloadJobStatus::Queued,
                            stage: Some(None),
                            downloaded_bytes: None,
                            total_bytes: None,
                            selected_mirror: None,
                            increment_retry_count: false,
                            error_code: None,
                            error_message: None,
                        },
                        chrono::Utc::now().timestamp_millis(),
                    )
                    .await;
                Ok(None)
            }
            Err(err) => {
                let _ = workers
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
                    .await;
                Err(err.into())
            }
        }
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

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use stravia_worker_contract::{
        ActiveDownloadJobSnapshot, DeploymentMode, DownloadJobState, HardwareSnapshot, Hello,
        HelloAck, NodePolicy, NodeSnapshot, PlatformToWorkerMessage, ProtocolVersion, RuntimeId,
        RuntimeSnapshot, StorageSnapshot, WorkerAdminState, WorkerToPlatformMessage,
        decode_platform_message, encode_worker_message,
    };

    use super::*;
    use crate::storage::memory::MemoryStorage;
    use crate::worker::auth::WorkerAuthService;
    use crate::worker::bootstrap::SidecarBootstrapManager;
    use crate::worker::in_memory::InMemoryWorkerConnectionRegistry;
    use crate::worker::registry::{
        ControlFrame, WorkerControlPlaneConfig, WorkerControlSeams, WorkerControlStream,
    };
    use crate::worker::seams::{
        CeSingleWorkerAdmissionPolicy, CeWorkerEntitlementProvider, WorkerExtensionRegistry,
    };
    use crate::worker::types::{CreateWorker, CreateWorkerModelDownloadJob};

    #[tokio::test]
    async fn reconnect_with_active_download_preserves_retry_count_and_avoids_duplicate_start()
    -> anyhow::Result<()> {
        let storage: DynStorage = Arc::new(MemoryStorage::new(Vec::new(), Vec::new(), Vec::new()));
        let bootstrap = SidecarBootstrapManager::new();
        let auth = WorkerAuthService::new(Arc::clone(&storage), Arc::from("inst-dl"), bootstrap);
        let seams = WorkerControlSeams {
            admission_policy: Arc::new(parking_lot::RwLock::new(Arc::new(
                CeSingleWorkerAdmissionPolicy,
            ))),
            entitlement_provider: Arc::new(parking_lot::RwLock::new(Arc::new(
                CeWorkerEntitlementProvider,
            ))),
            extension_registry: Arc::new(parking_lot::RwLock::new(WorkerExtensionRegistry::new(
                Vec::new(),
            )?)),
        };
        let registry: Arc<dyn WorkerConnectionRegistry> =
            Arc::new(InMemoryWorkerConnectionRegistry::new(
                Arc::clone(&storage),
                Arc::from("inst-dl"),
                seams,
                WorkerControlPlaneConfig::default(),
            ));
        let scheduler = WorkerDownloadScheduler::new(Arc::clone(&storage), Arc::clone(&registry));

        let worker = storage
            .workers()
            .create_worker(CreateWorker {
                name: "w-dl".to_owned(),
                deployment_mode: DeploymentMode::Remote,
                notes: String::new(),
                tags: Vec::new(),
                admin_state: WorkerAdminState::Pending,
                node_policy: NodePolicy::default(),
                cost_config_json: None,
            })
            .await?;
        let tok = storage
            .workers()
            .issue_enrollment_token(&worker.id, 60_000, 1_000)
            .await?;
        let enrolled = auth
            .enroll_worker_at(tok.token.expose_secret(), None, 1_001)
            .await?;
        let auth_w = auth
            .authenticate_worker_bearer(enrolled.worker_credential.expose_secret())
            .await?;

        // Create a DB download job already in `running` state (retry_count = 0).
        let spec = PersistedDownloadRequestSpec {
            files: Vec::new(),
            mirror_preference: MirrorPreference::Auto,
            candidate_mirrors: Vec::new(),
            concurrency: None,
            max_download_bytes_per_sec: None,
            source_metadata: None,
            hub: Some(HubKind::HuggingFace),
            gated: false,
            private_repo: false,
        };
        let created = storage
            .workers()
            .create_download_job(
                CreateWorkerModelDownloadJob {
                    worker_id: worker.id.clone(),
                    engine_id: "audio.cpp".to_owned(),
                    worker_model_id: "kokoro-v1".to_owned(),
                    request_spec_json: serde_json::to_value(&spec)?,
                    total_bytes: 1024,
                    selected_mirror: None,
                },
                1_000,
            )
            .await?;
        storage
            .workers()
            .transition_download_job(
                &created.id,
                TransitionDownloadJob {
                    expected_statuses: vec![WorkerDownloadJobStatus::Queued],
                    next_status: WorkerDownloadJobStatus::Running,
                    stage: Some(Some(WorkerDownloadJobStage::Downloading)),
                    downloaded_bytes: Some(256),
                    total_bytes: None,
                    selected_mirror: None,
                    increment_retry_count: false,
                    error_code: None,
                    error_message: None,
                },
                1_010,
            )
            .await?;

        // Worker reconnects and reports the job active in `Hello.active_download_jobs`.
        let (server_stream, mut client_stream) = WorkerControlStream::duplex(16);
        let reg_c = Arc::clone(&registry);
        let task = tokio::spawn(async move { reg_c.serve_connection(auth_w, server_stream).await });

        let hello = WorkerToPlatformMessage::Hello(Box::new(Hello {
            protocol_version: ProtocolVersion::CURRENT,
            runtime_id: RuntimeId::new("rt-dl-1"),
            worker_software_version: "0.1.0".to_owned(),
            supported_features: Vec::new(),
            snapshot: NodeSnapshot {
                hardware: HardwareSnapshot {
                    os: "linux".to_owned(),
                    arch: "x86_64".to_owned(),
                    hostname: Some("test-node".to_owned()),
                    cpu_model: "test-cpu".to_owned(),
                    cpu_cores: 8,
                    total_memory_bytes: 16 * 1024 * 1024 * 1024,
                    available_memory_bytes: 12 * 1024 * 1024 * 1024,
                    gpu_devices: Vec::new(),
                    storage: StorageSnapshot {
                        runtime_root_total_bytes: 100 * 1024 * 1024 * 1024,
                        runtime_root_available_bytes: 80 * 1024 * 1024 * 1024,
                        state_dir_available_bytes: None,
                    },
                },
                runtime: RuntimeSnapshot {
                    worker_software_version: "0.1.0".to_owned(),
                    protocol_version: ProtocolVersion::CURRENT,
                    supported_features: Vec::new(),
                    installed_components: Vec::new(),
                    installed_engines: Vec::new(),
                },
                models: Vec::new(),
                capability_slots: Vec::new(),
                available_capabilities: Vec::new(),
            },
            active_task_ids: Vec::new(),
            completed_unacked_task_ids: Vec::new(),
            active_download_jobs: vec![ActiveDownloadJobSnapshot {
                job_id: JobId::new(created.id.clone()),
                engine_id: WorkerEngineId::new("audio.cpp"),
                worker_model_id: WorkerModelId::new("kokoro-v1"),
                state: DownloadJobState::Running,
                stage: Some(stravia_worker_contract::ModelDownloadStage::Downloading),
                downloaded_bytes: 256,
                total_bytes: 1024,
                selected_mirror: None,
            }],
            active_ext_sessions: Vec::new(),
        }));
        client_stream
            .sink
            .send(ControlFrame::Text(encode_worker_message(&hello)?))
            .await?;

        let ack_frame = client_stream.source.recv().await?.expect("hello ack");
        let ControlFrame::Text(ack_text) = ack_frame else {
            panic!("expected text HelloAck");
        };
        match decode_platform_message(&ack_text)? {
            PlatformToWorkerMessage::HelloAck(ack) => match *ack {
                HelloAck::Accepted { reconcile, .. } => {
                    assert_eq!(
                        reconcile.resume_download_job_ids,
                        vec![JobId::new(created.id.clone())]
                    );
                }
                other => panic!("expected Accepted, got {other:?}"),
            },
            other => panic!("expected HelloAck, got {other:?}"),
        }

        // Now trigger scheduler's `handle_worker_online` (as the event loop does).
        scheduler.handle_worker_online(&worker.id).await?;

        // Job must remain Running with retry_count == 0 (no retry burned!).
        let job_after = storage
            .workers()
            .get_download_job(&created.id)
            .await?
            .expect("job exists");
        assert_eq!(job_after.status, WorkerDownloadJobStatus::Running);
        assert_eq!(job_after.retry_count, 0);

        // No duplicate `ModelDownloadStart` frame should be sent to the worker.
        let extra =
            tokio::time::timeout(Duration::from_millis(80), client_stream.source.recv()).await;
        assert!(
            extra.is_err(),
            "expected no duplicate ModelDownloadStart frame, got {extra:?}"
        );

        drop(client_stream);
        task.await??;
        Ok(())
    }
}
