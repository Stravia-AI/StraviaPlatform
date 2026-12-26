use std::time::Duration;

use stravia_worker_contract::{
    ActiveDownloadJobSnapshot, DeploymentMode, DownloadJobState, HardwareSnapshot, Hello, HelloAck,
    HubKind, JobId, MirrorPreference, NodePolicy, NodeSnapshot, PlatformToWorkerMessage,
    ProtocolVersion, RuntimeId, RuntimeSnapshot, StorageSnapshot, WorkerAdminState, WorkerEngineId,
    WorkerModelId, WorkerToPlatformMessage, decode_platform_message, encode_worker_message,
};

use crate::storage::memory::MemoryStorage;
use std::sync::Arc;
use stravia_worker::auth::WorkerAuthService;
use stravia_worker::bootstrap::SidecarBootstrapManager;
use stravia_worker::download_scheduler::*;
use stravia_worker::in_memory::InMemoryWorkerConnectionRegistry;
use stravia_worker::registry::{
    ControlFrame, WorkerConnectionRegistry, WorkerControlPlaneConfig, WorkerControlSeams,
    WorkerControlStream,
};
use stravia_worker::seams::{
    CeSingleWorkerAdmissionPolicy, CeWorkerEntitlementProvider, WorkerExtensionRegistry,
};
use stravia_worker::types::{CreateWorker, CreateWorkerModelDownloadJob, TransitionDownloadJob};
use stravia_worker::{DynWorkerStorage, WorkerDownloadJobStage, WorkerDownloadJobStatus};

#[tokio::test]
async fn reconnect_with_active_download_preserves_retry_count_and_avoids_duplicate_start()
-> anyhow::Result<()> {
    let storage: DynWorkerStorage =
        Arc::new(MemoryStorage::new(Vec::new(), Vec::new(), Vec::new()));
    let bootstrap = SidecarBootstrapManager::new();
    let auth = WorkerAuthService::new(Arc::clone(&storage), Arc::from("inst-dl"), bootstrap);
    let seams = WorkerControlSeams {
        admission_policy: Arc::new(arc_swap::ArcSwap::from_pointee(Arc::new(
            CeSingleWorkerAdmissionPolicy,
        ))),
        entitlement_provider: Arc::new(arc_swap::ArcSwap::from_pointee(Arc::new(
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
    let extra = tokio::time::timeout(Duration::from_millis(80), client_stream.source.recv()).await;
    assert!(
        extra.is_err(),
        "expected no duplicate ModelDownloadStart frame, got {extra:?}"
    );

    drop(client_stream);
    task.await??;
    Ok(())
}
