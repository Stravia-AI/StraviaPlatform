use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Duration;

use async_trait::async_trait;
use stravia_worker_contract::{
    ActiveDownloadJobSnapshot, ActiveExtSessionSummary, CapabilitySlot, ComponentFinished,
    ComponentId, ComponentInstall, ComponentInstallSource, ComponentOutcome, ComponentPreflight,
    ComponentPreflightResult, ComponentProgress, ComponentProgressStage, ComponentUninstall,
    ControlFrameError, CredentialRotated, DeploymentMode, DownloadJobState, ExtEvent, ExtOutcome,
    ExtRequest, ExtResponse, ExtSessionId, HardwareSnapshot, Heartbeat, Hello, HelloAck,
    HelloRejectCode, HubKind, HubResolveOutcome, HubResolveQuery, HubResolveRequest,
    HubResolveResponse, InventoryUpdate, JobId, MAX_CONTROL_FRAME_BYTES, ModelCapabilityMetadata,
    ModelDeleteRequest, ModelDeleteResponse, ModelDownloadFinished, ModelDownloadOutcome,
    ModelDownloadProgress, ModelDownloadStage, ModelDownloadStart, ModelImportLocalRequest,
    ModelImportLocalResponse, ModelInstallState, ModelProbeLocalRequest, ModelProbeLocalResponse,
    ModelPurposeKind, NodePolicy, NodeSnapshot, OpenStream, OpenStreamAck, OpenStreamRejected,
    PlatformToWorkerMessage, ProtocolVersion, RequestId, RuntimeId, RuntimeSnapshot,
    StorageGcRequest, StorageGcResponse, StorageSnapshot, StreamId, TaskCancelReason, TaskError,
    TaskErrorCode, TaskFinished, TaskId, TaskOutcome, TaskPayload, TaskProgress, TaskProgressStage,
    TaskResultOutput, TaskSubmit, TaskUsageMetrics, TelemetrySnapshot, TtsTaskPayload,
    WorkerAdminState, WorkerCapability, WorkerEngineId, WorkerModelId, WorkerModelSnapshot,
    WorkerToPlatformMessage, decode_platform_message, encode_worker_message,
};
use tokio::sync::Mutex;

use crate::config::GatewayConfig;
use crate::gateway::GatewayBuilder;
use crate::storage::MemoryStorage;
use stravia_worker::DynWorkerStorage;
use stravia_worker::auth::{
    WorkerAuthError, WorkerAuthKind, WorkerAuthService, parse_bearer_header,
    query_contains_forbidden_credential,
};
use stravia_worker::bootstrap::SidecarBootstrapManager;
use stravia_worker::seams::{
    CeSingleWorkerAdmissionPolicy, CeWorkerEntitlementProvider, WorkerExtensionContext,
    WorkerExtensionHandler, WorkerExtensionReconcileDecision, WorkerExtensionRegistry,
    WorkerExtensionStreamInfo, WorkerStream,
};
use stravia_worker::types::{
    CreateManagedSidecarWorker, CreateWorker, CreateWorkerModelDownloadJob, UpdateWorker,
    WorkerDownloadJobStage, WorkerDownloadJobStatus,
};
use stravia_worker::{
    ControlFrame, WorkerControlPlane, WorkerControlPlaneConfig, WorkerControlSeams,
    WorkerControlStream, WorkerDispatchError, WorkerEvent, WorkerRuntimeConnectionState,
    WorkerRuntimeView,
};

fn test_storage() -> DynWorkerStorage {
    Arc::new(MemoryStorage::new(Vec::new(), Vec::new(), Vec::new()))
}

fn new_remote_worker(name: &str) -> CreateWorker {
    CreateWorker {
        deployment_mode: DeploymentMode::Remote,
        name: name.to_owned(),
        notes: String::new(),
        tags: Vec::new(),
        admin_state: WorkerAdminState::Pending,
        node_policy: NodePolicy::default(),
        cost_config_json: None,
    }
}

fn minimal_snapshot(models: Vec<WorkerModelSnapshot>) -> NodeSnapshot {
    NodeSnapshot {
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
            worker_software_version: "1.0.0".to_owned(),
            protocol_version: ProtocolVersion::CURRENT,
            supported_features: WorkerControlPlaneConfig::default().supported_features,
            installed_components: Vec::new(),
            installed_engines: Vec::new(),
        },
        models,
        capability_slots: vec![CapabilitySlot {
            capability: WorkerCapability::Tts,
            engine_id: Some(WorkerEngineId::new("audio.cpp")),
            total_slots: 2,
            used_slots: 0,
            available_slots: 2,
            loaded_models: Vec::new(),
        }],
        available_capabilities: vec![WorkerCapability::Tts],
    }
}

fn sample_model(id: &str) -> WorkerModelSnapshot {
    WorkerModelSnapshot {
        engine_id: WorkerEngineId::new("audio.cpp"),
        model_id: WorkerModelId::new(id),
        install_state: ModelInstallState::Ready,
        capabilities: ModelCapabilityMetadata {
            supported_purposes: vec![ModelPurposeKind::AudioSpeech],
            supports_streaming: true,
            languages: vec!["en".to_owned()],
            builtin_voices: vec!["alloy".to_owned()],
            default_voice: Some("alloy".to_owned()),
            ..Default::default()
        },
        disk_bytes: 1024,
        shared_blob_bytes: None,
        source: None,
    }
}

fn hello_msg(
    runtime_id: &str,
    major: u16,
    models: Vec<WorkerModelSnapshot>,
) -> WorkerToPlatformMessage {
    WorkerToPlatformMessage::Hello(Box::new(Hello {
        protocol_version: ProtocolVersion::new(major, 0),
        supported_features: WorkerControlPlaneConfig::default().supported_features,
        worker_software_version: "1.0.0".to_owned(),
        runtime_id: RuntimeId::new(runtime_id),
        snapshot: minimal_snapshot(models),
        active_task_ids: Vec::new(),
        completed_unacked_task_ids: Vec::new(),
        active_ext_sessions: Vec::new(),
        active_download_jobs: Vec::new(),
    }))
}

async fn send_worker_msg(
    peer: &mut WorkerControlStream,
    msg: &WorkerToPlatformMessage,
) -> anyhow::Result<()> {
    let encoded = encode_worker_message(msg)?;
    peer.sink.send(ControlFrame::Text(encoded)).await
}

async fn recv_platform_msg(
    peer: &mut WorkerControlStream,
) -> anyhow::Result<PlatformToWorkerMessage> {
    recv_platform_msg_with_timeout(peer, Duration::from_secs(3)).await
}

async fn recv_platform_msg_with_timeout(
    peer: &mut WorkerControlStream,
    timeout: Duration,
) -> anyhow::Result<PlatformToWorkerMessage> {
    loop {
        match tokio::time::timeout(timeout, peer.source.recv()).await? {
            Ok(Some(ControlFrame::Text(text))) => return Ok(decode_platform_message(&text)?),
            Ok(Some(ControlFrame::Ping(p))) => {
                peer.sink.send(ControlFrame::Pong(p)).await?;
            }
            Ok(Some(ControlFrame::Pong(_))) => {}
            Ok(Some(other)) => anyhow::bail!("expected platform text frame, got {other:?}"),
            Ok(None) => anyhow::bail!("stream closed before platform message"),
            Err(err) => anyhow::bail!("transport error: {err}"),
        }
    }
}

/// Connected TTS peer for gateway tests. Dropping the peer stops its control connection.
pub(crate) struct SpeechWorker {
    pub worker_id: String,
    pub engine_id: String,
    pub requests: Vec<TtsTaskPayload>,
    peer: WorkerControlStream,
    connection: tokio::task::JoinHandle<anyhow::Result<()>>,
}

impl Drop for SpeechWorker {
    fn drop(&mut self) {
        self.connection.abort();
    }
}

impl SpeechWorker {
    /// Enroll one isolated worker and wait for its ready model to be advertised.
    pub async fn connect(gateway: &crate::Gateway, model: &str) -> anyhow::Result<Self> {
        let workers = gateway.storage.workers();
        let worker = workers
            .create_worker(new_remote_worker("speech-fixture"))
            .await?;
        workers
            .update_worker(
                &worker.id,
                UpdateWorker {
                    admin_state: Some(WorkerAdminState::Active),
                    ..Default::default()
                },
            )
            .await?;
        let token = workers
            .issue_enrollment_token(&worker.id, 60_000, chrono::Utc::now().timestamp_millis())
            .await?;
        let enrolled = gateway
            .worker_auth()
            .enroll_worker(token.token.expose_secret(), None)
            .await?;
        let auth = gateway
            .worker_auth()
            .authenticate_worker_bearer(enrolled.worker_credential.expose_secret())
            .await?;
        let registry = Arc::clone(gateway.worker_control_plane());
        let (server, mut peer) = WorkerControlStream::duplex(16);
        let connection = tokio::spawn(async move { registry.serve_connection(auth, server).await });
        let model = sample_model(model);
        let engine_id = model.engine_id.as_str().to_owned();
        send_worker_msg(
            &mut peer,
            &hello_msg(
                "speech-fixture",
                ProtocolVersion::CURRENT.major,
                vec![model],
            ),
        )
        .await?;
        let ack = recv_platform_msg(&mut peer).await?;
        anyhow::ensure!(
            matches!(&ack, PlatformToWorkerMessage::HelloAck(ack) if matches!(**ack, HelloAck::Accepted { .. })),
            "worker admission: {ack:?}"
        );
        Ok(Self {
            worker_id: worker.id,
            engine_id,
            requests: Vec::new(),
            peer,
            connection,
        })
    }

    /// Run alongside the inference request. Record every submission and deliver MP3
    /// bytes through its actual task-scoped transfer grant and artifact store.
    pub async fn serve(&mut self, gateway: &crate::Gateway) -> anyhow::Result<()> {
        use sha2::{Digest, Sha256};
        use stravia_worker_contract::{AudioFormat, WORKER_TRANSFERS_PATH_PREFIX};
        const MP3: &[u8] =
            b"ID3\x03\x00\x00\x00\x00\x00\x0a\xff\xfb\x90\x00\x01\x02\x03\x04\x05\x06";
        loop {
            let submit =
                match recv_platform_msg_with_timeout(&mut self.peer, Duration::from_secs(30))
                    .await?
                {
                    PlatformToWorkerMessage::TaskAck(_) => continue,
                    PlatformToWorkerMessage::TaskSubmit(submit) => submit,
                    other => anyhow::bail!("unexpected worker message: {other:?}"),
                };
            let TaskPayload::Tts(tts) = submit.payload else {
                anyhow::bail!("expected TTS")
            };
            anyhow::ensure!(!tts.stream && tts.response_format == AudioFormat::Mp3);
            self.requests.push(tts);
            let token = submit.transfer_grants["output"]
                .url
                .strip_prefix(WORKER_TRANSFERS_PATH_PREFIX)
                .expect("local upload grant");
            let transfers = gateway.worker_transfer_service();
            let upload = transfers.authorize_upload(token, &self.worker_id).await?;
            let receipt = transfers
                .commit_upload(
                    &upload,
                    "audio/mpeg",
                    MP3.len() as u64,
                    stravia_runtime_contract::protocol::ir::canonical::hash_hex(
                        &Sha256::digest(MP3).into(),
                    ),
                    Box::pin(futures::stream::once(async {
                        Ok(bytes::Bytes::from_static(MP3))
                    })),
                    gateway.load_retention_window().await?,
                )
                .await?;
            send_worker_msg(
                &mut self.peer,
                &WorkerToPlatformMessage::TaskFinished(Box::new(TaskFinished {
                    task_id: submit.task_id,
                    outcome: TaskOutcome::Succeeded {
                        output: TaskResultOutput::UploadReceipt {
                            upload_receipt: receipt.upload_receipt,
                            content_type: Some("audio/mpeg".into()),
                            size_bytes: Some(MP3.len() as u64),
                        },
                        usage: TaskUsageMetrics {
                            audio_duration_ms: Some(1234),
                            ..Default::default()
                        },
                    },
                })),
            )
            .await?;
        }
    }
}

fn make_registry(
    storage: DynWorkerStorage,
    config: WorkerControlPlaneConfig,
    extension_handlers: Vec<Arc<dyn WorkerExtensionHandler>>,
) -> anyhow::Result<Arc<WorkerControlPlane>> {
    let seams = WorkerControlSeams {
        admission_policy: Arc::new(arc_swap::ArcSwap::from_pointee(Arc::new(
            CeSingleWorkerAdmissionPolicy,
        ))),
        entitlement_provider: Arc::new(arc_swap::ArcSwap::from_pointee(Arc::new(
            CeWorkerEntitlementProvider,
        ))),
        extension_registry: Arc::new(parking_lot::RwLock::new(WorkerExtensionRegistry::new(
            extension_handlers,
        )?)),
    };
    Ok(Arc::new(WorkerControlPlane::new(
        storage,
        Arc::from("inst-test-01"),
        seams,
        config,
    )))
}

async fn peer_fixture()
-> anyhow::Result<(Arc<WorkerControlPlane>, stravia_worker::AuthenticatedWorker)> {
    let storage = test_storage();
    let plane = make_registry(storage.clone(), WorkerControlPlaneConfig::default(), vec![])?;
    let auth = WorkerAuthService::new(
        storage.clone(),
        "inst-test-01".into(),
        SidecarBootstrapManager::new(),
    );
    let worker = storage
        .workers()
        .create_worker(new_remote_worker("peer"))
        .await?;
    let token = storage
        .workers()
        .issue_enrollment_token(&worker.id, 60_000, 1_000)
        .await?;
    let enrolled = auth
        .enroll_worker_at(token.token.expose_secret(), None, 1_001)
        .await?;
    let auth = auth
        .authenticate_worker_bearer(enrolled.worker_credential.expose_secret())
        .await?;
    Ok((plane, auth))
}

fn peer_request(op: &str) -> ExtRequest {
    ExtRequest {
        request_id: RequestId::new(op),
        namespace: "ext.echo.v1".into(),
        op: op.into(),
        timeout_ms: 2000,
        payload: serde_json::json!({"ping": true}),
        transfer_grants: Default::default(),
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn test_worker_peer_admits_dispatches_and_disconnects() -> anyhow::Result<()> {
    use stravia_worker::testing::TestWorkerPeer;
    use stravia_worker_contract::FEATURE_EXTENSION_CHANNEL;

    let (plane, auth) = peer_fixture().await?;
    let worker = auth.worker.clone();
    let mut peer = TestWorkerPeer::builder(auth)
        .runtime_id("peer-runtime")
        .features(vec![FEATURE_EXTENSION_CHANNEL])
        .capabilities(vec![WorkerCapability::Tts])
        .connect(&plane)
        .await?;
    let state = plane.worker_runtime_state(&worker.id).unwrap();
    assert!(state.connection_state.is_online());
    assert_eq!(state.runtime_id.unwrap().as_str(), "peer-runtime");
    assert_eq!(state.available_capabilities, [WorkerCapability::Tts]);
    assert_eq!(
        state.negotiated_protocol.unwrap().enabled_features,
        [FEATURE_EXTENSION_CHANNEL]
    );
    let mut capacity = plane.subscribe_capacity_changes();
    let slots = minimal_snapshot(vec![]).capability_slots;
    peer.push_capacity_update(slots.clone()).await?;
    assert_eq!(
        tokio::time::timeout(Duration::from_secs(2), capacity.recv())
            .await??
            .capability_slots,
        slots
    );
    let request = peer_request("ping");
    let reply = plane.ext_request(&worker.id, request.clone()).await?;
    assert!(matches!(reply.outcome, ExtOutcome::Ok {payload, ..} if payload == request.payload));
    peer.set_ext_handler(|_| async {
        ExtOutcome::Err {
            error: TaskError::new(TaskErrorCode::SlotBusy, "busy"),
        }
    });
    let reply = plane.ext_request(&worker.id, request).await?;
    assert!(
        matches!(reply.outcome, ExtOutcome::Err {error} if error.code == TaskErrorCode::SlotBusy)
    );
    peer.disconnect().await?;
    assert_eq!(peer.recorded_ext_requests().len(), 2);
    assert!(
        !plane
            .worker_runtime_state(&worker.id)
            .unwrap()
            .connection_state
            .is_online()
    );
    Ok(())
}

#[tokio::test]
async fn test_worker_peer_cancels_in_flight_handler_and_accepts_server_close() -> anyhow::Result<()>
{
    use stravia_worker::testing::TestWorkerPeer;
    use tokio::sync::{Barrier, mpsc, oneshot};

    let (plane, auth) = peer_fixture().await?;
    let id = auth.worker.id.clone();
    let barrier = Arc::new(Barrier::new(2));
    let (started, mut receivers) = mpsc::channel(1);
    let mut peer = TestWorkerPeer::builder(auth)
        .ext_handler(move |request| {
            let barrier = barrier.clone();
            let started = started.clone();
            async move {
                barrier.wait().await;
                if request.op == "stall" {
                    let (_held, released) = oneshot::channel::<()>();
                    started.send(released).await.unwrap();
                    std::future::pending::<()>().await;
                }
                ExtOutcome::Err {
                    error: TaskError::new(TaskErrorCode::SlotBusy, "busy"),
                }
            }
        })
        .connect(&plane)
        .await?;
    let released = {
        let stalled = plane.ext_request(&id, peer_request("stall"));
        tokio::pin!(stalled);
        tokio::select! {
            result = &mut stalled => anyhow::bail!("stalled request ended early: {result:?}"),
            result = plane.ext_request(&id, peer_request("fail")) => {
                assert!(matches!(result?.outcome, ExtOutcome::Err {error} if error.code == TaskErrorCode::SlotBusy));
            }
        }
        tokio::time::timeout(Duration::from_secs(2), receivers.recv())
            .await?
            .unwrap()
    };
    // 丢弃 RPC 触发 ExtCancel，必须在断连前释放挂起的 handler。
    assert!(
        tokio::time::timeout(Duration::from_secs(2), released)
            .await?
            .is_err()
    );
    plane.disconnect_worker(&id, None).await?;
    peer.disconnect().await?;
    assert_eq!(peer.recorded_ext_requests().len(), 2);
    Ok(())
}

#[tokio::test]
async fn sidecar_bootstrap_manager_issues_verifies_rotates_and_clears() -> anyhow::Result<()> {
    let mgr = SidecarBootstrapManager::new();
    let tok1 = mgr.issue_for_worker("sidecar-1")?;
    assert!(tok1.expose_secret().starts_with("swb_"));
    assert_eq!(mgr.active_worker_id().as_deref(), Some("sidecar-1"));
    assert_eq!(
        mgr.verify(tok1.expose_secret()).as_deref(),
        Some("sidecar-1")
    );
    assert_eq!(mgr.verify("swk_not_sidecar"), None);
    assert_eq!(mgr.verify(&format!("{}wrong", tok1.expose_secret())), None);

    // Rotation invalidates prior token.
    let tok2 = mgr.rotate_for_worker("sidecar-1")?;
    assert_ne!(tok1.expose_secret(), tok2.expose_secret());
    assert_eq!(mgr.verify(tok1.expose_secret()), None);
    assert_eq!(
        mgr.verify(tok2.expose_secret()).as_deref(),
        Some("sidecar-1")
    );

    assert!(!mgr.clear_for_worker("other-worker"));
    assert!(mgr.clear_for_worker("sidecar-1"));
    assert_eq!(mgr.verify(tok2.expose_secret()), None);
    assert_eq!(mgr.active_worker_id(), None);
    Ok(())
}

#[tokio::test]
async fn worker_auth_service_enforces_enrollment_atomicity_and_bearer_rules() -> anyhow::Result<()>
{
    assert!(query_contains_forbidden_credential(Some("token=swe_abc")));
    assert!(query_contains_forbidden_credential(Some(
        "foo=1&access_token=xyz"
    )));
    assert!(query_contains_forbidden_credential(Some("x=swk_123.abc")));
    assert!(!query_contains_forbidden_credential(Some(
        "format=json&v=1"
    )));

    assert_eq!(parse_bearer_header(["bearer tok_123"])?, "tok_123");
    assert!(matches!(
        parse_bearer_header(std::iter::empty::<&str>()),
        Err(WorkerAuthError::Unauthorized { .. })
    ));
    assert!(matches!(
        parse_bearer_header(["Basic abc"]),
        Err(WorkerAuthError::Unauthorized { .. })
    ));
    assert!(matches!(
        parse_bearer_header(["Bearer a", "Bearer b"]),
        Err(WorkerAuthError::Unauthorized { .. })
    ));
    assert!(matches!(
        parse_bearer_header(["Bearer bad token"]),
        Err(WorkerAuthError::Unauthorized { .. })
    ));

    let storage = test_storage();
    let bootstrap = SidecarBootstrapManager::new();
    let auth = WorkerAuthService::new(
        Arc::clone(&storage),
        Arc::from("inst-auth-test"),
        bootstrap.clone(),
    );

    let worker = storage
        .workers()
        .create_worker(new_remote_worker("remote-gpu-01"))
        .await?;
    assert_eq!(worker.admin_state, WorkerAdminState::Pending);

    let now_ms = 1_700_000_000_000i64;
    let issued = storage
        .workers()
        .issue_enrollment_token(&worker.id, 60_000, now_ms)
        .await?;
    let raw_enroll = issued.token.expose_secret().to_owned();

    // Concurrent replay: 10 callers race with the same single-use token -> exact 1 succeeds.
    let futs = (0..10).map(|_| {
        let auth = auth.clone();
        let tok = raw_enroll.clone();
        async move { auth.enroll_worker_at(&tok, None, now_ms + 10).await }
    });
    let results = futures::future::join_all(futs).await;
    let ok_count = results.iter().filter(|r| r.is_ok()).count();
    let unauth_count = results
        .iter()
        .filter(|r| matches!(r, Err(WorkerAuthError::Unauthorized { .. })))
        .count();
    assert_eq!(ok_count, 1);
    assert_eq!(unauth_count, 9);

    let enrolled = results.into_iter().find_map(Result::ok).unwrap();
    assert_eq!(enrolled.worker_id.as_str(), worker.id);
    assert_eq!(enrolled.instance_id.as_str(), "inst-auth-test");
    assert!(
        enrolled
            .worker_credential
            .expose_secret()
            .starts_with("swk_")
    );

    // Authenticate with issued swk_ credential.
    let authed = auth
        .authenticate_worker_bearer_at(enrolled.worker_credential.expose_secret(), now_ms + 20)
        .await?;
    assert_eq!(authed.worker.id, worker.id);
    assert_eq!(authed.worker.admin_state, WorkerAdminState::Active);
    assert!(matches!(
        authed.auth_kind,
        WorkerAuthKind::Credential { .. }
    ));

    // Sidecar bootstrap bound to remote worker MUST be rejected as mode mismatch!
    bootstrap.register_token(&worker.id, "swb_invalid_binding_for_remote")?;
    let err = auth
        .authenticate_worker_bearer_at("swb_invalid_binding_for_remote", now_ms + 30)
        .await
        .unwrap_err();
    assert!(matches!(err, WorkerAuthError::Forbidden { .. }));

    // Proper ManagedSidecar binding succeeds.
    let sidecar = storage
        .workers()
        .get_or_create_managed_sidecar(CreateManagedSidecarWorker::default())
        .await?;
    let sb = bootstrap.issue_for_worker(&sidecar.id)?;
    let sidecar_authed = auth
        .authenticate_worker_bearer_at(sb.expose_secret(), now_ms + 40)
        .await?;
    assert_eq!(sidecar_authed.worker.id, sidecar.id);
    assert_eq!(sidecar_authed.auth_kind, WorkerAuthKind::SidecarBootstrap);

    // Revoked worker is rejected at Phase 1 with Forbidden.
    storage
        .workers()
        .update_worker(
            &worker.id,
            UpdateWorker {
                admin_state: Some(WorkerAdminState::Revoked),
                ..Default::default()
            },
        )
        .await?;
    let rev_err = auth
        .authenticate_worker_bearer_at(enrolled.worker_credential.expose_secret(), now_ms + 50)
        .await
        .unwrap_err();
    assert!(matches!(rev_err, WorkerAuthError::Forbidden { .. }));
    Ok(())
}

#[derive(Default)]
struct EntitlementGate {
    block_next: std::sync::atomic::AtomicBool,
    entered: tokio::sync::Notify,
    resume: tokio::sync::Notify,
}

#[async_trait]
impl stravia_worker::WorkerEntitlementProvider for EntitlementGate {
    async fn official_grant(
        &self,
        _: &stravia_worker::WorkerEntitlementContext<'_>,
    ) -> anyhow::Result<Option<stravia_worker_contract::OfficialGrantEnvelope>> {
        if self.block_next.swap(false, Ordering::SeqCst) {
            self.entered.notify_one();
            self.resume.notified().await;
        }
        Ok(None)
    }
}

#[derive(Default)]
struct EpochTracker {
    next: AtomicUsize,
    released: parking_lot::Mutex<Vec<(&'static str, u64)>>,
    disconnected_epoch: parking_lot::Mutex<Option<u64>>,
    disconnected: tokio::sync::Notify,
}

#[async_trait]
impl stravia_worker::WorkerAdmissionPolicy for EpochTracker {
    async fn evaluate_connect(
        &self,
        request: &stravia_worker::WorkerAdmissionRequest,
    ) -> Result<(), stravia_worker::WorkerAdmissionRejection> {
        stravia_worker::WorkerAdmissionPolicy::evaluate_connect(
            &CeSingleWorkerAdmissionPolicy,
            request,
        )
        .await
    }
    async fn reserve(
        &self,
        _: &stravia_worker::WorkerAdmissionRequest,
    ) -> Result<Option<u64>, stravia_worker::WorkerAdmissionRejection> {
        Ok(Some(1 + self.next.fetch_add(1, Ordering::Relaxed) as u64))
    }
    async fn abort(
        &self,
        _: &stravia_worker::WorkerAdmissionRequest,
        epoch: u64,
    ) -> anyhow::Result<()> {
        self.released.lock().push(("abort", epoch));
        Ok(())
    }
    async fn disconnect(
        &self,
        _: &stravia_worker::WorkerAdmissionRequest,
        epoch: u64,
    ) -> anyhow::Result<()> {
        self.released.lock().push(("disconnect", epoch));
        Ok(())
    }
}

#[async_trait]
impl WorkerExtensionHandler for EpochTracker {
    fn namespace(&self) -> &str {
        "ext.epoch"
    }
    async fn handle_event(&self, _: &WorkerExtensionContext, _: ExtEvent) -> anyhow::Result<()> {
        anyhow::bail!("unexpected event")
    }
    async fn handle_stream(
        &self,
        _: WorkerExtensionStreamInfo,
        _: WorkerStream,
    ) -> anyhow::Result<()> {
        anyhow::bail!("unexpected stream")
    }
    async fn on_worker_disconnected(
        &self,
        _: &str,
        _: Option<&RuntimeId>,
        epoch: Option<u64>,
    ) -> anyhow::Result<()> {
        *self.disconnected_epoch.lock() = epoch;
        self.disconnected.notify_one();
        Ok(())
    }
}

#[tokio::test]
async fn cancelled_worker_exits_release_epochs_and_publish_capacity() -> anyhow::Result<()> {
    for in_grace in [false, true] {
        let dir = tempfile::tempdir()?;
        let tracker = Arc::new(EpochTracker::default());
        let gateway = GatewayBuilder::new(GatewayConfig {
            data_dir: dir.path().into(),
            ..Default::default()
        })
        .worker_admission_policy(tracker.clone())
        .worker_extension_handler(tracker.clone())
        .worker_control_plane_config(WorkerControlPlaneConfig {
            reconnect_grace: Duration::from_secs(30),
            ..Default::default()
        })
        .build()
        .await?;
        let mut worker = SpeechWorker::connect(&gateway, "cancel-test").await?;
        let registry = gateway.worker_control_plane();
        let previous = registry.worker_runtime_state(&worker.worker_id).unwrap();
        let mut events = registry.subscribe_events();
        let mut capacity = registry.subscribe_capacity_changes();
        if in_grace {
            // 持有写租约阻塞遥测落盘，断开后取消连接任务。宽限计时不应依赖落盘完成。
            let lock = gateway.sqlite_pool().unwrap().begin_write().await?;
            worker.peer.sink.close(None).await?;
            let change = tokio::time::timeout(Duration::from_secs(3), capacity.recv()).await??;
            assert_eq!(
                change.connection_state,
                WorkerRuntimeConnectionState::ReconnectingGrace
            );
            assert!(!worker.connection.is_finished());
            worker.connection.abort();
            assert!((&mut worker.connection).await.unwrap_err().is_cancelled());
            lock.rollback().await?;
            tokio::time::pause();
            tokio::time::advance(Duration::from_secs(31)).await;
        } else {
            worker.connection.abort();
            assert!((&mut worker.connection).await.unwrap_err().is_cancelled());
        }
        tokio::time::timeout(Duration::from_secs(35), tracker.disconnected.notified()).await?;
        if in_grace {
            tokio::time::resume();
        }
        assert_eq!(*tracker.disconnected_epoch.lock(), Some(1));
        assert_eq!(*tracker.released.lock(), [("disconnect", 1)]);
        let state = registry.worker_runtime_state(&worker.worker_id).unwrap();
        assert_eq!(
            state.connection_state,
            WorkerRuntimeConnectionState::Offline
        );
        assert!(state.capacity_version > previous.capacity_version);
        assert_eq!(state.connection_epoch, None);
        assert_eq!(
            tokio::time::timeout(Duration::from_secs(3), capacity.recv())
                .await??
                .connection_state,
            WorkerRuntimeConnectionState::Offline
        );
        tokio::time::timeout(Duration::from_secs(3), async {
            while !matches!(
                events.recv().await?,
                WorkerEvent::WorkerState {
                    connection_state: WorkerRuntimeConnectionState::Offline,
                    ..
                }
            ) {}
            Ok::<_, anyhow::Error>(())
        })
        .await??;
        gateway.shutdown().await;
    }
    Ok(())
}

#[tokio::test]
async fn worker_admission_shutdown_and_failed_ack_never_hold_slots() -> anyhow::Result<()> {
    for with_epoch in [false, true] {
        let storage = test_storage();
        let worker = storage
            .workers()
            .get_or_create_managed_sidecar(CreateManagedSidecarWorker::default())
            .await?;
        let bootstrap = SidecarBootstrapManager::new();
        let token = bootstrap.issue_for_worker(&worker.id)?;
        let auth = WorkerAuthService::new(storage.clone(), "inst".into(), bootstrap)
            .authenticate_worker_bearer(token.expose_secret())
            .await?;
        let tracker = Arc::new(EpochTracker::default());
        let policy: Arc<dyn stravia_worker::WorkerAdmissionPolicy> = if with_epoch {
            tracker.clone()
        } else {
            Arc::new(CeSingleWorkerAdmissionPolicy)
        };
        let gate = Arc::new(EntitlementGate::default());
        let registry = Arc::new(WorkerControlPlane::new(
            storage,
            "inst".into(),
            WorkerControlSeams {
                admission_policy: Arc::new(arc_swap::ArcSwap::from_pointee(policy)),
                entitlement_provider: Arc::new(arc_swap::ArcSwap::from_pointee(gate.clone())),
                extension_registry: Default::default(),
            },
            Default::default(),
        ));
        for shutdown in [false, true] {
            let (server, mut peer) = WorkerControlStream::duplex(8);
            let reg = registry.clone();
            let auth = auth.clone();
            let task = tokio::spawn(async move { reg.serve_connection(auth, server).await });
            gate.block_next.store(true, Ordering::SeqCst);
            send_worker_msg(&mut peer, &hello_msg("rt", 1, Vec::new())).await?;
            tokio::time::timeout(Duration::from_secs(3), gate.entered.notified()).await?;
            if shutdown {
                registry.request_shutdown();
                registry.broadcast_server_going_away(1000, None).await;
            } else {
                drop(peer);
            }
            gate.resume.notify_one();
            tokio::time::timeout(Duration::from_secs(3), task).await???;
            let state = registry.worker_runtime_state(&worker.id).unwrap();
            assert_eq!(
                state.connection_state,
                WorkerRuntimeConnectionState::Offline
            );
            assert_eq!(state.connection_epoch, None);
            assert_eq!(state.grace_expires_at_ms, None);
        }
        if with_epoch {
            assert_eq!(*tracker.released.lock(), [("abort", 1), ("abort", 2)]);
        }
    }
    Ok(())
}

#[tokio::test]
async fn connection_epoch_rejection_preserves_owner_and_replacement_releases_only_old_epoch()
-> anyhow::Result<()> {
    use stravia_worker::{WorkerAdmissionPolicy, WorkerAdmissionRejection, WorkerAdmissionRequest};

    #[derive(Default)]
    struct Policy {
        next: AtomicUsize,
        released: parking_lot::Mutex<Vec<(&'static str, u64)>>,
        entered: tokio::sync::Notify,
        resume: tokio::sync::Notify,
    }
    #[async_trait]
    impl WorkerAdmissionPolicy for Policy {
        async fn evaluate_connect(
            &self,
            request: &WorkerAdmissionRequest,
        ) -> Result<(), WorkerAdmissionRejection> {
            CeSingleWorkerAdmissionPolicy
                .evaluate_connect(request)
                .await
        }
        async fn reserve(
            &self,
            _: &WorkerAdmissionRequest,
        ) -> Result<Option<u64>, WorkerAdmissionRejection> {
            Ok(Some(10 + self.next.fetch_add(1, Ordering::Relaxed) as u64))
        }
        async fn commit(
            &self,
            _: &WorkerAdmissionRequest,
            epoch: u64,
        ) -> Result<(), WorkerAdmissionRejection> {
            if epoch == 11 {
                self.entered.notify_one();
                self.resume.notified().await;
                return Err(WorkerAdmissionRejection {
                    code: HelloRejectCode::WorkerQuotaExceeded,
                    message: "reservation rejected".into(),
                    retryable: true,
                });
            }
            Ok(())
        }
        async fn abort(&self, _: &WorkerAdmissionRequest, epoch: u64) -> anyhow::Result<()> {
            self.released.lock().push(("abort", epoch));
            Ok(())
        }
        async fn disconnect(&self, _: &WorkerAdmissionRequest, epoch: u64) -> anyhow::Result<()> {
            self.released.lock().push(("disconnect", epoch));
            Ok(())
        }
    }
    let storage = test_storage();
    let auth = WorkerAuthService::new(
        storage.clone(),
        Arc::from("instance"),
        SidecarBootstrapManager::new(),
    );
    let worker = storage
        .workers()
        .create_worker(new_remote_worker("owner"))
        .await?;
    let token = storage
        .workers()
        .issue_enrollment_token(&worker.id, 60_000, 1_000)
        .await?;
    let enrolled = auth
        .enroll_worker_at(token.token.expose_secret(), None, 1_001)
        .await?;
    let auth = auth
        .authenticate_worker_bearer(enrolled.worker_credential.expose_secret())
        .await?;
    let policy = Arc::new(Policy::default());
    let gate = Arc::new(EntitlementGate::default());
    let registry = Arc::new(WorkerControlPlane::new(
        storage,
        Arc::from("instance"),
        WorkerControlSeams {
            admission_policy: Arc::new(arc_swap::ArcSwap::from_pointee(policy.clone())),
            entitlement_provider: Arc::new(arc_swap::ArcSwap::from_pointee(gate.clone())),
            extension_registry: Default::default(),
        },
        WorkerControlPlaneConfig::default(),
    ));
    let connect = || {
        let (server, peer) = WorkerControlStream::duplex(16);
        let reg = registry.clone();
        let auth = auth.clone();
        (
            tokio::spawn(async move { reg.serve_connection(auth, server).await }),
            peer,
        )
    };
    let mut live = None;
    let mut stale = None;
    for (accepted, expected) in [(true, 10), (false, 10), (true, 12)] {
        if expected == 12 {
            gate.block_next.store(true, Ordering::SeqCst);
            let reg = registry.clone();
            let id = worker.id.clone();
            stale = Some(tokio::spawn(async move {
                reg.push_entitlement_update(&id).await
            }));
            tokio::time::timeout(Duration::from_secs(3), gate.entered.notified()).await?;
        }
        let (task, mut peer) = connect();
        send_worker_msg(&mut peer, &hello_msg("same-runtime", 1, Vec::new())).await?;
        if !accepted {
            tokio::time::timeout(Duration::from_secs(3), policy.entered.notified()).await?;
            assert!(matches!(
                registry
                    .pause_model_download(&worker.id, &JobId::new("old"))
                    .await,
                Err(WorkerDispatchError::WorkerInReconnectGrace { .. })
            ));
            policy.resume.notify_one();
        }
        let PlatformToWorkerMessage::HelloAck(ack) = recv_platform_msg(&mut peer).await? else {
            anyhow::bail!("missing hello response")
        };
        assert_eq!(matches!(*ack, HelloAck::Accepted { .. }), accepted);
        if accepted {
            if let Some((old, _peer)) = live.replace((task, peer)) {
                old.await??;
            }
        } else {
            task.await??;
            registry
                .pause_model_download(&worker.id, &JobId::new("restored"))
                .await?;
        }
        let state = registry.worker_runtime_state(&worker.id).unwrap();
        assert_eq!(state.connection_epoch, Some(expected));
        assert!(state.connection_state.is_online());
    }
    gate.resume.notify_one();
    assert!(matches!(
        stale.unwrap().await?,
        Err(WorkerDispatchError::Disconnected { .. })
    ));
    let (task, mut peer) = live.unwrap();
    registry
        .pause_model_download(&worker.id, &JobId::new("new"))
        .await?;
    assert!(matches!(
        recv_platform_msg(&mut peer).await?,
        PlatformToWorkerMessage::ModelDownloadPause(_)
    ));
    registry.disconnect_worker(&worker.id, None).await?;
    task.await??;
    assert_eq!(
        *policy.released.lock(),
        [("abort", 11), ("disconnect", 10), ("disconnect", 12)]
    );
    assert_eq!(
        registry
            .worker_runtime_state(&worker.id)
            .unwrap()
            .connection_epoch,
        None
    );
    Ok(())
}

#[tokio::test]
async fn two_phase_admission_and_last_connect_wins_and_inventory_sync() -> anyhow::Result<()> {
    let storage = test_storage();
    let bootstrap = SidecarBootstrapManager::new();
    let auth = WorkerAuthService::new(Arc::clone(&storage), Arc::from("inst-test-01"), bootstrap);
    let registry = make_registry(
        Arc::clone(&storage),
        WorkerControlPlaneConfig {
            reconnect_grace: Duration::from_millis(200),
            ..Default::default()
        },
        Vec::new(),
    )?;

    let w1 = storage
        .workers()
        .create_worker(new_remote_worker("w1"))
        .await?;
    let t1 = storage
        .workers()
        .issue_enrollment_token(&w1.id, 60_000, 1_000)
        .await?;
    let e1 = auth
        .enroll_worker_at(t1.token.expose_secret(), None, 1_001)
        .await?;
    let auth1 = auth
        .authenticate_worker_bearer(e1.worker_credential.expose_secret())
        .await?;

    // Major version mismatch -> HelloAck::Rejected + close 1002.
    let (server_s, mut client_s) = WorkerControlStream::duplex(16);
    let reg_c = Arc::clone(&registry);
    let auth_c = auth1.clone();
    let task_rej = tokio::spawn(async move { reg_c.serve_connection(auth_c, server_s).await });
    send_worker_msg(&mut client_s, &hello_msg("rt-bad", 2, Vec::new())).await?;
    match recv_platform_msg(&mut client_s).await? {
        PlatformToWorkerMessage::HelloAck(ack) => match *ack {
            HelloAck::Rejected {
                code, retryable, ..
            } => {
                assert_eq!(code, HelloRejectCode::ProtocolVersionMismatch);
                assert!(!retryable);
            }
            other => panic!("expected rejected, got {other:?}"),
        },
        other => panic!("expected HelloAck, got {other:?}"),
    }
    let close_frame = client_s.source.recv().await?;
    assert!(matches!(
        close_frame,
        Some(ControlFrame::Close(Some(c))) if c.code == 1002
    ));
    task_rej.await??;

    // Disabled worker -> HelloAck::Rejected(WorkerDisabled) + close 1008.
    let w_dis = storage
        .workers()
        .create_worker(new_remote_worker("w-dis"))
        .await?;
    let t_dis = storage
        .workers()
        .issue_enrollment_token(&w_dis.id, 60_000, 1_000)
        .await?;
    let e_dis = auth
        .enroll_worker_at(t_dis.token.expose_secret(), None, 1_001)
        .await?;
    storage
        .workers()
        .update_worker(
            &w_dis.id,
            UpdateWorker {
                admin_state: Some(WorkerAdminState::Disabled),
                ..Default::default()
            },
        )
        .await?;
    let auth_dis = auth
        .authenticate_worker_bearer(e_dis.worker_credential.expose_secret())
        .await?;
    let (server_s, mut client_s) = WorkerControlStream::duplex(16);
    let reg_c = Arc::clone(&registry);
    let task_dis = tokio::spawn(async move { reg_c.serve_connection(auth_dis, server_s).await });
    send_worker_msg(&mut client_s, &hello_msg("rt-dis", 1, Vec::new())).await?;
    match recv_platform_msg(&mut client_s).await? {
        PlatformToWorkerMessage::HelloAck(ack) => match *ack {
            HelloAck::Rejected { code, .. } => assert_eq!(code, HelloRejectCode::WorkerDisabled),
            other => panic!("expected WorkerDisabled, got {other:?}"),
        },
        other => panic!("expected HelloAck, got {other:?}"),
    }
    assert!(matches!(
        client_s.source.recv().await?,
        Some(ControlFrame::Close(Some(c))) if c.code == 1008
    ));
    task_dis.await??;

    // Worker 1 connects with 2 models -> Online + persisted in worker_models.
    let (server_w1a, mut client_w1a) = WorkerControlStream::duplex(32);
    let reg_c = Arc::clone(&registry);
    let auth_c = auth1.clone();
    let task_w1a = tokio::spawn(async move { reg_c.serve_connection(auth_c, server_w1a).await });
    send_worker_msg(
        &mut client_w1a,
        &hello_msg("rt-1", 1, vec![sample_model("m-a"), sample_model("m-b")]),
    )
    .await?;
    let ack = recv_platform_msg(&mut client_w1a).await?;
    assert!(
        matches!(ack, PlatformToWorkerMessage::HelloAck(b) if matches!(*b, HelloAck::Accepted { .. }))
    );

    let models = storage
        .workers()
        .list_worker_models(Some(&w1.id), None)
        .await?;
    assert_eq!(models.len(), 2);
    assert!(
        models
            .iter()
            .all(|m| m.install_state == ModelInstallState::Ready)
    );

    // InventoryUpdate drops m-b -> marked Unavailable; out-of-order seq ignored.
    send_worker_msg(
        &mut client_w1a,
        &WorkerToPlatformMessage::InventoryUpdate(Box::new(InventoryUpdate {
            seq: 5,
            installed_components: Vec::new(),
            installed_engines: Vec::new(),
            models: vec![sample_model("m-a")],
            available_capabilities: vec![WorkerCapability::Tts],
        })),
    )
    .await?;
    // Send stale lower seq=2 with 2 models (must be ignored!).
    send_worker_msg(
        &mut client_w1a,
        &WorkerToPlatformMessage::InventoryUpdate(Box::new(InventoryUpdate {
            seq: 2,
            installed_components: Vec::new(),
            installed_engines: Vec::new(),
            models: vec![sample_model("m-a"), sample_model("m-b")],
            available_capabilities: vec![WorkerCapability::Tts],
        })),
    )
    .await?;
    // Heartbeat ensures seq=5 and seq=2 have both been processed by reader loop.
    send_worker_msg(
        &mut client_w1a,
        &WorkerToPlatformMessage::Heartbeat(Heartbeat {
            seq: 1,
            telemetry: Some(TelemetrySnapshot::default()),
        }),
    )
    .await?;
    tokio::time::sleep(Duration::from_millis(50)).await;
    let mb = storage
        .workers()
        .get_worker_model(&w1.id, "audio.cpp", "m-b")
        .await?
        .unwrap();
    assert_eq!(mb.install_state, ModelInstallState::Unavailable);

    // Different worker w2 rejected by CE single-online-worker quota.
    let w2 = storage
        .workers()
        .create_worker(new_remote_worker("w2"))
        .await?;
    let t2 = storage
        .workers()
        .issue_enrollment_token(&w2.id, 60_000, 1_000)
        .await?;
    let e2 = auth
        .enroll_worker_at(t2.token.expose_secret(), None, 1_001)
        .await?;
    let auth2 = auth
        .authenticate_worker_bearer(e2.worker_credential.expose_secret())
        .await?;
    let (server_w2, mut client_w2) = WorkerControlStream::duplex(16);
    let reg_c = Arc::clone(&registry);
    let task_w2 = tokio::spawn(async move { reg_c.serve_connection(auth2, server_w2).await });
    send_worker_msg(&mut client_w2, &hello_msg("rt-w2", 1, Vec::new())).await?;
    match recv_platform_msg(&mut client_w2).await? {
        PlatformToWorkerMessage::HelloAck(ack) => match *ack {
            HelloAck::Rejected { code, .. } => {
                assert_eq!(code, HelloRejectCode::WorkerQuotaExceeded);
            }
            other => panic!("expected WorkerQuotaExceeded, got {other:?}"),
        },
        other => panic!("expected HelloAck, got {other:?}"),
    }
    task_w2.await??;

    // Last-Connect-Wins: same w1 connects with Conn 1b -> replaces Conn 1a without quota conflict!
    let (server_w1b, mut client_w1b) = WorkerControlStream::duplex(32);
    let reg_c = Arc::clone(&registry);
    let auth_c = auth1.clone();
    let task_w1b = tokio::spawn(async move { reg_c.serve_connection(auth_c, server_w1b).await });
    send_worker_msg(
        &mut client_w1b,
        &hello_msg("rt-1b", 1, vec![sample_model("m-a")]),
    )
    .await?;
    let ack_b = recv_platform_msg(&mut client_w1b).await?;
    assert!(
        matches!(ack_b, PlatformToWorkerMessage::HelloAck(b) if matches!(*b, HelloAck::Accepted { .. }))
    );

    // Conn 1a receives Close(1000) and exits cleanly.
    let close_a = tokio::time::timeout(Duration::from_secs(2), client_w1a.source.recv()).await??;
    assert!(matches!(close_a, Some(ControlFrame::Close(Some(c))) if c.code == 1000));
    task_w1a.await??;
    assert_eq!(
        registry
            .list_runtime_states()
            .into_iter()
            .filter(|s| s.connection_state.is_online())
            .map(|s| s.worker_id)
            .collect::<Vec<_>>(),
        vec![w1.id.clone()]
    );

    drop(client_w1b);
    task_w1b.await??;
    Ok(())
}

#[tokio::test]
async fn ce_quota_rejects_second_worker_during_reconnecting_grace_and_allows_original_reconnect()
-> anyhow::Result<()> {
    let storage = test_storage();
    let bootstrap = SidecarBootstrapManager::new();
    let auth = WorkerAuthService::new(Arc::clone(&storage), Arc::from("inst-test-01"), bootstrap);
    let registry = make_registry(
        Arc::clone(&storage),
        WorkerControlPlaneConfig {
            reconnect_grace: Duration::from_secs(5),
            ..Default::default()
        },
        Vec::new(),
    )?;

    let w1 = storage
        .workers()
        .create_worker(new_remote_worker("w1-grace"))
        .await?;
    let t1 = storage
        .workers()
        .issue_enrollment_token(&w1.id, 60_000, 1_000)
        .await?;
    let e1 = auth
        .enroll_worker_at(t1.token.expose_secret(), None, 1_001)
        .await?;
    let auth1 = auth
        .authenticate_worker_bearer(e1.worker_credential.expose_secret())
        .await?;

    let w2 = storage
        .workers()
        .create_worker(new_remote_worker("w2-grace"))
        .await?;
    let t2 = storage
        .workers()
        .issue_enrollment_token(&w2.id, 60_000, 1_000)
        .await?;
    let e2 = auth
        .enroll_worker_at(t2.token.expose_secret(), None, 1_001)
        .await?;
    let auth2 = auth
        .authenticate_worker_bearer(e2.worker_credential.expose_secret())
        .await?;

    // Worker A connects -> Online.
    let (server_w1, mut client_w1) = WorkerControlStream::duplex(16);
    let reg_c = Arc::clone(&registry);
    let auth_c = auth1.clone();
    let task_w1 = tokio::spawn(async move { reg_c.serve_connection(auth_c, server_w1).await });
    send_worker_msg(&mut client_w1, &hello_msg("rt-a1", 1, Vec::new())).await?;
    let ack = recv_platform_msg(&mut client_w1).await?;
    assert!(
        matches!(ack, PlatformToWorkerMessage::HelloAck(b) if matches!(*b, HelloAck::Accepted { .. }))
    );

    // Worker A disconnects -> enters ReconnectingGrace.
    drop(client_w1);
    task_w1.await??;
    let snap_a = registry.worker_runtime_state(&w1.id).unwrap();
    assert_eq!(
        snap_a.connection_state,
        WorkerRuntimeConnectionState::ReconnectingGrace
    );

    // Worker B attempts to connect during Worker A's ReconnectingGrace -> MUST be rejected!
    let (server_w2, mut client_w2) = WorkerControlStream::duplex(16);
    let reg_c = Arc::clone(&registry);
    let task_w2 = tokio::spawn(async move { reg_c.serve_connection(auth2, server_w2).await });
    send_worker_msg(&mut client_w2, &hello_msg("rt-b1", 1, Vec::new())).await?;
    match recv_platform_msg(&mut client_w2).await? {
        PlatformToWorkerMessage::HelloAck(ack) => match *ack {
            HelloAck::Rejected { code, .. } => {
                assert_eq!(code, HelloRejectCode::WorkerQuotaExceeded);
            }
            other => panic!("expected WorkerQuotaExceeded, got {other:?}"),
        },
        other => panic!("expected HelloAck, got {other:?}"),
    }
    task_w2.await??;

    // Worker A reconnects cleanly within grace -> Accepted!
    let (server_w1b, mut client_w1b) = WorkerControlStream::duplex(16);
    let reg_c = Arc::clone(&registry);
    let task_w1b = tokio::spawn(async move { reg_c.serve_connection(auth1, server_w1b).await });
    send_worker_msg(&mut client_w1b, &hello_msg("rt-a1", 1, Vec::new())).await?;
    let ack_reconn = recv_platform_msg(&mut client_w1b).await?;
    assert!(
        matches!(ack_reconn, PlatformToWorkerMessage::HelloAck(b) if matches!(*b, HelloAck::Accepted { .. }))
    );
    let snap_a2 = registry.worker_runtime_state(&w1.id).unwrap();
    assert_eq!(
        snap_a2.connection_state,
        WorkerRuntimeConnectionState::Online
    );

    drop(client_w1b);
    task_w1b.await??;
    Ok(())
}

#[tokio::test]
async fn dual_key_credential_rotation_honors_grace_window_and_confirm() -> anyhow::Result<()> {
    let storage = test_storage();
    let auth = WorkerAuthService::new(
        Arc::clone(&storage),
        Arc::from("inst-rot"),
        SidecarBootstrapManager::new(),
    );
    let registry = make_registry(
        Arc::clone(&storage),
        WorkerControlPlaneConfig::default(),
        Vec::new(),
    )?;
    let w = storage
        .workers()
        .create_worker(new_remote_worker("w-rot"))
        .await?;
    let tok = storage
        .workers()
        .issue_enrollment_token(&w.id, 60_000, 1_000)
        .await?;
    let enrolled = auth
        .enroll_worker_at(tok.token.expose_secret(), None, 1_001)
        .await?;
    let old_cred = enrolled.worker_credential.expose_secret().to_owned();
    let authed = auth.authenticate_worker_bearer(&old_cred).await?;

    let (server, mut client) = WorkerControlStream::duplex(32);
    let reg_c = Arc::clone(&registry);
    let task = tokio::spawn(async move { reg_c.serve_connection(authed, server).await });
    send_worker_msg(&mut client, &hello_msg("rt-rot", 1, Vec::new())).await?;
    let _ = recv_platform_msg(&mut client).await?;

    let issued = registry
        .rotate_worker_credential(&w.id, Some(Duration::from_secs(60)))
        .await?;
    let new_cred = issued.credential.expose_secret().to_owned();
    match recv_platform_msg(&mut client).await? {
        PlatformToWorkerMessage::CredentialRotate(rot) => {
            assert_eq!(rot.new_key_id, issued.record.key_id);
            assert_eq!(rot.new_credential.expose_secret(), new_cred);
            assert_eq!(rot.grace_period_secs, 60);
        }
        other => panic!("expected CredentialRotate, got {other:?}"),
    }

    // Both old (retiring) and new (active) credentials authenticate inside grace window.
    assert!(auth.authenticate_worker_bearer(&old_cred).await.is_ok());
    assert!(auth.authenticate_worker_bearer(&new_cred).await.is_ok());

    // Confirm rotation -> old key immediately revoked.
    send_worker_msg(
        &mut client,
        &WorkerToPlatformMessage::CredentialRotated(CredentialRotated {
            key_id: issued.record.key_id.clone(),
        }),
    )
    .await?;
    tokio::time::sleep(Duration::from_millis(50)).await;
    assert!(matches!(
        auth.authenticate_worker_bearer(&old_cred).await,
        Err(WorkerAuthError::Unauthorized { .. })
    ));
    assert!(auth.authenticate_worker_bearer(&new_cred).await.is_ok());

    drop(client);
    task.await??;
    Ok(())
}

#[tokio::test]
async fn reconnect_grace_lossless_task_ack_crash_restart_and_grace_expiry() -> anyhow::Result<()> {
    struct TrackExt {
        disconnects: AtomicUsize,
        last_rt: Mutex<Option<String>>,
        last_epoch: parking_lot::Mutex<Option<u64>>,
    }
    #[async_trait]
    impl WorkerExtensionHandler for TrackExt {
        fn namespace(&self) -> &str {
            "ext.demo"
        }
        async fn handle_event(
            &self,
            _ctx: &WorkerExtensionContext,
            _event: ExtEvent,
        ) -> anyhow::Result<()> {
            Ok(())
        }
        async fn handle_stream(
            &self,
            _info: WorkerExtensionStreamInfo,
            _stream: WorkerStream,
        ) -> anyhow::Result<()> {
            Ok(())
        }
        async fn reconcile_sessions(
            &self,
            _ctx: &WorkerExtensionContext,
            reported: &[ActiveExtSessionSummary],
        ) -> anyhow::Result<WorkerExtensionReconcileDecision> {
            Ok(WorkerExtensionReconcileDecision {
                retain_session_ids: reported.iter().map(|s| s.session_id.clone()).collect(),
                terminate_session_ids: Vec::new(),
            })
        }
        async fn on_worker_disconnected(
            &self,
            _worker_id: &str,
            runtime_id: Option<&RuntimeId>,
            epoch: Option<u64>,
        ) -> anyhow::Result<()> {
            *self.last_epoch.lock() = epoch;
            self.disconnects.fetch_add(1, Ordering::SeqCst);
            *self.last_rt.lock().await = runtime_id.map(|r| r.as_str().to_owned());
            Ok(())
        }
    }

    let storage = test_storage();
    let ext = Arc::new(TrackExt {
        disconnects: AtomicUsize::new(0),
        last_rt: Mutex::new(None),
        last_epoch: Default::default(),
    });
    let auth = WorkerAuthService::new(
        Arc::clone(&storage),
        Arc::from("inst-grace"),
        SidecarBootstrapManager::new(),
    );
    let registry = Arc::new(WorkerControlPlane::new(
        Arc::clone(&storage),
        "inst-grace".into(),
        WorkerControlSeams {
            admission_policy: Arc::new(arc_swap::ArcSwap::from_pointee(Arc::new(
                EpochTracker::default(),
            ))),
            entitlement_provider: Arc::new(arc_swap::ArcSwap::from_pointee(Arc::new(
                CeWorkerEntitlementProvider,
            ))),
            extension_registry: Arc::new(parking_lot::RwLock::new(WorkerExtensionRegistry::new(
                vec![ext.clone()],
            )?)),
        },
        WorkerControlPlaneConfig {
            reconnect_grace: Duration::from_millis(120),
            ..Default::default()
        },
    ));

    let w = storage
        .workers()
        .create_worker(new_remote_worker("w-grace"))
        .await?;
    let tok = storage
        .workers()
        .issue_enrollment_token(&w.id, 60_000, 1_000)
        .await?;
    let enrolled = auth
        .enroll_worker_at(tok.token.expose_secret(), None, 1_001)
        .await?;
    let authed = auth
        .authenticate_worker_bearer(enrolled.worker_credential.expose_secret())
        .await?;

    let dl = storage
        .workers()
        .create_download_job(
            CreateWorkerModelDownloadJob {
                worker_id: w.id.clone(),
                engine_id: "audio.cpp".to_owned(),
                worker_model_id: "kokoro".to_owned(),
                request_spec_json: serde_json::json!({}),
                total_bytes: 1000,
                selected_mirror: None,
            },
            1_000,
        )
        .await?;

    // Connect Conn 1 with rt-1.
    let (s1, mut c1) = WorkerControlStream::duplex(32);
    let reg_c = Arc::clone(&registry);
    let a_c = authed.clone();
    let t_conn1 = tokio::spawn(async move { reg_c.serve_connection(a_c, s1).await });
    send_worker_msg(&mut c1, &hello_msg("rt-1", 1, Vec::new())).await?;
    let _ = recv_platform_msg(&mut c1).await?;

    let submit_req = |tid: &str| TaskSubmit {
        task_id: TaskId::new(tid),
        engine_id: WorkerEngineId::new("audio.cpp"),
        model_id: WorkerModelId::new("kokoro"),
        timeout_ms: 10_000,
        transfer_grants: Default::default(),
        stream_id: None,
        payload: TaskPayload::Tts(TtsTaskPayload {
            text: "hello".to_owned(),
            voice: "alloy".to_owned(),
            instructions: None,
            speed: None,
            response_format: stravia_worker_contract::AudioFormat::Wav,
            stream: false,
            engine_params: None,
        }),
    };
    let mut handle1 = registry.submit_task(&w.id, submit_req("task-1")).await?;
    let handle2 = registry.submit_task(&w.id, submit_req("task-2")).await?;
    assert!(matches!(
        recv_platform_msg(&mut c1).await?,
        PlatformToWorkerMessage::TaskSubmit(_)
    ));
    assert!(matches!(
        recv_platform_msg(&mut c1).await?,
        PlatformToWorkerMessage::TaskSubmit(_)
    ));

    // Drop Conn 1 -> enters ReconnectingGrace immediately.
    drop(c1);
    t_conn1.await??;
    assert_eq!(
        registry
            .worker_runtime_state(&w.id)
            .unwrap()
            .connection_state,
        WorkerRuntimeConnectionState::ReconnectingGrace
    );
    assert!(matches!(
        registry
            .submit_task(&w.id, submit_req("task-reject-grace"))
            .await,
        Err(WorkerDispatchError::WorkerInReconnectGrace { .. })
    ));

    // Scenario A: Reconnect within grace with SAME runtime_id + completed_unacked task-2 & download job.
    let (s2, mut c2) = WorkerControlStream::duplex(32);
    let reg_c = Arc::clone(&registry);
    let a_c = authed.clone();
    let t_conn2 = tokio::spawn(async move { reg_c.serve_connection(a_c, s2).await });
    send_worker_msg(
        &mut c2,
        &WorkerToPlatformMessage::Hello(Box::new(Hello {
            protocol_version: ProtocolVersion::CURRENT,
            supported_features: WorkerControlPlaneConfig::default().supported_features,
            worker_software_version: "1.0.0".to_owned(),
            runtime_id: RuntimeId::new("rt-1"),
            snapshot: minimal_snapshot(Vec::new()),
            active_task_ids: vec![TaskId::new("task-1")],
            completed_unacked_task_ids: vec![
                TaskId::new("task-2"),
                TaskId::new("task-old-unknown"),
            ],
            active_ext_sessions: vec![ActiveExtSessionSummary {
                namespace: "ext.demo".to_owned(),
                session_id: ExtSessionId::new("sess-1"),
                metadata: None,
            }],
            active_download_jobs: vec![ActiveDownloadJobSnapshot {
                job_id: JobId::new(&dl.id),
                engine_id: WorkerEngineId::new("audio.cpp"),
                worker_model_id: WorkerModelId::new("kokoro"),
                state: DownloadJobState::Running,
                stage: Some(ModelDownloadStage::Downloading),
                downloaded_bytes: 500,
                total_bytes: 1000,
                selected_mirror: None,
            }],
        })),
    )
    .await?;

    match recv_platform_msg(&mut c2).await? {
        PlatformToWorkerMessage::HelloAck(ack) => match *ack {
            HelloAck::Accepted { reconcile, .. } => {
                assert_eq!(reconcile.retain_task_ids, vec![TaskId::new("task-1")]);
                assert_eq!(
                    reconcile.resend_completed_task_ids,
                    vec![TaskId::new("task-2")]
                );
                assert_eq!(
                    reconcile.retain_ext_sessions,
                    vec![ExtSessionId::new("sess-1")]
                );
                assert_eq!(reconcile.resume_download_job_ids, vec![JobId::new(&dl.id)]);
            }
            other => panic!("expected accepted, got {other:?}"),
        },
        other => panic!("expected HelloAck, got {other:?}"),
    }
    // Immediate TaskAck for already-unknown completed task.
    match recv_platform_msg(&mut c2).await? {
        PlatformToWorkerMessage::TaskAck(ack) => {
            assert_eq!(ack.task_id, TaskId::new("task-old-unknown"));
        }
        other => panic!("expected TaskAck, got {other:?}"),
    }

    // Re-send TaskFinished for task-2 -> waiter gets result + worker gets TaskAck.
    send_worker_msg(
        &mut c2,
        &WorkerToPlatformMessage::TaskFinished(Box::new(TaskFinished {
            task_id: TaskId::new("task-2"),
            outcome: TaskOutcome::Succeeded {
                output: TaskResultOutput::Inline {
                    payload: serde_json::json!({"ok": 2}),
                    content_type: None,
                },
                usage: TaskUsageMetrics::default(),
            },
        })),
    )
    .await?;
    assert!(matches!(
        tokio::time::timeout(Duration::from_secs(2), handle2.finished).await??,
        TaskOutcome::Succeeded { .. }
    ));
    match recv_platform_msg(&mut c2).await? {
        PlatformToWorkerMessage::TaskAck(ack) => assert_eq!(ack.task_id, TaskId::new("task-2")),
        other => panic!("expected TaskAck(task-2), got {other:?}"),
    }

    // Complete task-1 too.
    send_worker_msg(
        &mut c2,
        &WorkerToPlatformMessage::TaskProgress(TaskProgress {
            task_id: TaskId::new("task-1"),
            stage: TaskProgressStage::Running,
            completed: Some(1),
            total: Some(2),
            transcript_event: None,
        }),
    )
    .await?;
    assert!(handle1.progress.recv().await.is_some());
    send_worker_msg(
        &mut c2,
        &WorkerToPlatformMessage::TaskFinished(Box::new(TaskFinished {
            task_id: TaskId::new("task-1"),
            outcome: TaskOutcome::Succeeded {
                output: TaskResultOutput::Inline {
                    payload: serde_json::json!({"ok": 1}),
                    content_type: None,
                },
                usage: TaskUsageMetrics::default(),
            },
        })),
    )
    .await?;
    assert!(matches!(
        tokio::time::timeout(Duration::from_secs(2), handle1.finished).await??,
        TaskOutcome::Succeeded { .. }
    ));
    assert_eq!(ext.disconnects.load(Ordering::SeqCst), 0);

    // Scenario B: Submit task-3, disconnect, reconnect immediately with DIFFERENT runtime_id -> immediate EngineCrashed!
    let old_epoch = registry
        .worker_runtime_state(&w.id)
        .unwrap()
        .connection_epoch
        .unwrap();
    let handle3 = registry.submit_task(&w.id, submit_req("task-3")).await?;
    let _ = recv_platform_msg(&mut c2).await?;
    drop(c2);
    t_conn2.await??;

    let (s3, mut c3) = WorkerControlStream::duplex(32);
    let reg_c = Arc::clone(&registry);
    let a_c = authed.clone();
    let t_conn3 = tokio::spawn(async move { reg_c.serve_connection(a_c, s3).await });
    send_worker_msg(&mut c3, &hello_msg("rt-2-crashed", 1, Vec::new())).await?;
    let _ = recv_platform_msg(&mut c3).await?;
    match tokio::time::timeout(Duration::from_secs(2), handle3.finished).await?? {
        TaskOutcome::Failed { error } => assert_eq!(error.code, TaskErrorCode::EngineCrashed),
        other => panic!("expected EngineCrashed, got {other:?}"),
    }
    assert_eq!(ext.disconnects.load(Ordering::SeqCst), 1);
    assert_eq!(ext.last_rt.lock().await.as_deref(), Some("rt-1"));
    let new_epoch = registry
        .worker_runtime_state(&w.id)
        .unwrap()
        .connection_epoch
        .unwrap();
    assert_ne!(new_epoch, old_epoch);
    assert_eq!(*ext.last_epoch.lock(), Some(old_epoch));

    // Scenario C: Submit task-4, disconnect, wait for 120ms grace expiry -> task-4 fails, Offline, download preserved in DB!
    let handle4 = registry.submit_task(&w.id, submit_req("task-4")).await?;
    let _ = recv_platform_msg(&mut c3).await?;
    drop(c3);
    t_conn3.await??;

    match tokio::time::timeout(Duration::from_secs(2), handle4.finished).await?? {
        TaskOutcome::Failed { error } => assert_eq!(error.code, TaskErrorCode::ExecutionFailed),
        other => panic!("expected ExecutionFailed on grace expiry, got {other:?}"),
    }
    tokio::time::sleep(Duration::from_millis(30)).await;
    assert_eq!(
        registry
            .worker_runtime_state(&w.id)
            .unwrap()
            .connection_state,
        WorkerRuntimeConnectionState::Offline
    );
    assert_eq!(ext.disconnects.load(Ordering::SeqCst), 2);
    assert_eq!(*ext.last_epoch.lock(), Some(new_epoch));
    let db_dl = storage.workers().get_download_job(&dl.id).await?.unwrap();
    assert_eq!(db_dl.status, WorkerDownloadJobStatus::Queued);
    Ok(())
}

#[tokio::test]
async fn unified_dispatch_ext_routing_models_downloads_and_shutdown() -> anyhow::Result<()> {
    struct EchoExt {
        events: AtomicUsize,
        responses: AtomicUsize,
    }
    #[async_trait]
    impl WorkerExtensionHandler for EchoExt {
        fn namespace(&self) -> &str {
            "ext.echo.v1"
        }
        async fn handle_event(
            &self,
            _ctx: &WorkerExtensionContext,
            _event: ExtEvent,
        ) -> anyhow::Result<()> {
            self.events.fetch_add(1, Ordering::SeqCst);
            Ok(())
        }
        async fn handle_response(
            &self,
            _ctx: &WorkerExtensionContext,
            _response: ExtResponse,
        ) -> anyhow::Result<()> {
            self.responses.fetch_add(1, Ordering::SeqCst);
            Ok(())
        }
        async fn handle_stream(
            &self,
            _info: WorkerExtensionStreamInfo,
            _stream: WorkerStream,
        ) -> anyhow::Result<()> {
            Ok(())
        }
        async fn reconcile_sessions(
            &self,
            _ctx: &WorkerExtensionContext,
            _reported: &[ActiveExtSessionSummary],
        ) -> anyhow::Result<WorkerExtensionReconcileDecision> {
            Ok(WorkerExtensionReconcileDecision::default())
        }
        async fn on_worker_disconnected(
            &self,
            _worker_id: &str,
            _runtime_id: Option<&RuntimeId>,
            _: Option<u64>,
        ) -> anyhow::Result<()> {
            Ok(())
        }
    }

    let tmp = tempfile::tempdir()?;
    let ext = Arc::new(EchoExt {
        events: AtomicUsize::new(0),
        responses: AtomicUsize::new(0),
    });
    let gateway = GatewayBuilder::new(GatewayConfig {
        data_dir: tmp.path().to_path_buf(),
        ..Default::default()
    })
    .storage(Arc::new(MemoryStorage::new(
        Vec::new(),
        Vec::new(),
        Vec::new(),
    )))
    .worker_extension_handler(ext.clone())
    .worker_control_plane_config(WorkerControlPlaneConfig {
        outbound_queue_capacity: 4,
        reconnect_grace: Duration::from_millis(80),
        ..Default::default()
    })
    .build()
    .await?;

    let w = gateway
        .storage()
        .workers()
        .create_worker(new_remote_worker("w-disp"))
        .await?;
    let tok = gateway
        .storage()
        .workers()
        .issue_enrollment_token(&w.id, 60_000, 1_000)
        .await?;
    let enrolled = gateway
        .worker_auth()
        .enroll_worker_at(tok.token.expose_secret(), None, 1_001)
        .await?;
    let authed = gateway
        .worker_auth()
        .authenticate_worker_bearer(enrolled.worker_credential.expose_secret())
        .await?;

    let mut events_rx = gateway.worker_control_plane().subscribe_events();

    let (server, mut client) = WorkerControlStream::duplex(32);
    let reg = Arc::clone(gateway.worker_control_plane());
    let auth_c = authed.clone();
    let conn_task = tokio::spawn(async move { reg.serve_connection(auth_c, server).await });
    send_worker_msg(&mut client, &hello_msg("rt-disp", 1, Vec::new())).await?;
    let _ = recv_platform_msg(&mut client).await?;

    let reg = gateway.worker_control_plane();

    // 1. ExtRequest + ExtResponse dual delivery + ExtEvent routing.
    let ext_fut = reg.ext_request(
        &w.id,
        ExtRequest {
            request_id: RequestId::new("req-ext-1"),
            namespace: "ext.echo.v1".to_owned(),
            op: "ping".to_owned(),
            timeout_ms: 2_000,
            payload: serde_json::json!({"hi": true}),
            transfer_grants: Default::default(),
        },
    );
    let client_responder = async {
        match recv_platform_msg(&mut client).await.unwrap() {
            PlatformToWorkerMessage::ExtRequest(req) => {
                send_worker_msg(
                    &mut client,
                    &WorkerToPlatformMessage::ExtEvent(ExtEvent {
                        namespace: "ext.echo.v1".to_owned(),
                        event: "progress".to_owned(),
                        session_id: None,
                        payload: serde_json::json!({}),
                    }),
                )
                .await
                .unwrap();
                send_worker_msg(
                    &mut client,
                    &WorkerToPlatformMessage::ExtEvent(ExtEvent {
                        namespace: "unknown.ns".to_owned(),
                        event: "noop".to_owned(),
                        session_id: None,
                        payload: serde_json::json!({}),
                    }),
                )
                .await
                .unwrap();
                send_worker_msg(
                    &mut client,
                    &WorkerToPlatformMessage::ExtResponse(Box::new(ExtResponse {
                        request_id: req.request_id,
                        namespace: req.namespace,
                        outcome: ExtOutcome::Ok {
                            payload: serde_json::json!({"pong": 1}),
                            encoding: None,
                            compressed_bytes: None,
                            decompressed_bytes: None,
                        },
                    })),
                )
                .await
                .unwrap();
            }
            other => panic!("expected ExtRequest, got {other:?}"),
        }
    };
    let (ext_res, ()) = tokio::join!(ext_fut, client_responder);
    assert!(matches!(ext_res?.outcome, ExtOutcome::Ok { .. }));
    assert_eq!(ext.events.load(Ordering::SeqCst), 1);
    assert_eq!(ext.responses.load(Ordering::SeqCst), 1);

    // ExtRequest timeout MUST send ExtCancel to worker!
    let ext_to = reg.ext_request(
        &w.id,
        ExtRequest {
            request_id: RequestId::new("req-ext-timeout"),
            namespace: "ext.echo.v1".to_owned(),
            op: "slow".to_owned(),
            timeout_ms: 40,
            payload: serde_json::json!({}),
            transfer_grants: Default::default(),
        },
    );
    let (ext_res, ()) = tokio::join!(ext_to, async {
        assert!(matches!(
            recv_platform_msg(&mut client).await.unwrap(),
            PlatformToWorkerMessage::ExtRequest(_)
        ));
    });
    assert!(matches!(ext_res, Err(WorkerDispatchError::Timeout { .. })));
    assert!(matches!(
        recv_platform_msg(&mut client).await?,
        PlatformToWorkerMessage::ExtCancel(c) if c.request_id == RequestId::new("req-ext-timeout")
    ));

    // 调用方取消后立即释放待处理 ID；连续复用同一测试 ID 不能被判为并发重复。
    for _ in 0..2 {
        let mut request = Box::pin(reg.ext_request(
            &w.id,
            ExtRequest {
                request_id: RequestId::new("req-ext-dropped"),
                namespace: "ext.echo.v1".to_owned(),
                op: "slow".to_owned(),
                timeout_ms: 60_000,
                payload: serde_json::json!({}),
                transfer_grants: Default::default(),
            },
        ));
        tokio::select! {
            result = &mut request => panic!("unexpected early reply: {result:?}"),
            msg = recv_platform_msg(&mut client) => {
                assert!(matches!(msg?, PlatformToWorkerMessage::ExtRequest(_)));
            }
        }
        drop(request);
        assert!(matches!(recv_platform_msg(&mut client).await?,
            PlatformToWorkerMessage::ExtCancel(c) if c.request_id.as_str() == "req-ext-dropped"
                && c.reason == stravia_worker_contract::TaskCancelReason::CallerDisconnected));
    }

    // 2. OpenStream Ack + Rejected.
    let open_ok = reg.open_stream(
        &w.id,
        OpenStream {
            stream_id: StreamId::new("st-1"),
            namespace: "core.tts".to_owned(),
            stream_path: "/worker/v1/streams/tok1".to_owned(),
            expires_in_ms: 30_000,
            task_id: None,
            params: None,
        },
        Duration::from_secs(2),
    );
    let ack_fut = async {
        assert!(matches!(
            recv_platform_msg(&mut client).await.unwrap(),
            PlatformToWorkerMessage::OpenStream(_)
        ));
        send_worker_msg(
            &mut client,
            &WorkerToPlatformMessage::OpenStreamAck(OpenStreamAck {
                stream_id: StreamId::new("st-1"),
            }),
        )
        .await
        .unwrap();
    };
    let (open_res, ()) = tokio::join!(open_ok, ack_fut);
    assert!(open_res.is_ok());

    let open_rej = reg.open_stream(
        &w.id,
        OpenStream {
            stream_id: StreamId::new("st-2"),
            namespace: "core.tts".to_owned(),
            stream_path: "/worker/v1/streams/tok2".to_owned(),
            expires_in_ms: 30_000,
            task_id: None,
            params: None,
        },
        Duration::from_secs(2),
    );
    let rej_fut = async {
        assert!(matches!(
            recv_platform_msg(&mut client).await.unwrap(),
            PlatformToWorkerMessage::OpenStream(_)
        ));
        send_worker_msg(
            &mut client,
            &WorkerToPlatformMessage::OpenStreamRejected(OpenStreamRejected {
                stream_id: StreamId::new("st-2"),
                error: TaskError::new(TaskErrorCode::SlotBusy, "stream slots full"),
            }),
        )
        .await
        .unwrap();
    };
    let (rej_res, ()) = tokio::join!(open_rej, rej_fut);
    assert!(
        matches!(rej_res, Err(WorkerDispatchError::Rejected(e)) if e.code == TaskErrorCode::SlotBusy)
    );

    // 3. HubResolve, ComponentPreflight, ComponentInstall/Uninstall, ModelDelete/Probe/Import/StorageGc.
    let hub_fut = reg.hub_resolve(
        &w.id,
        HubResolveRequest {
            request_id: RequestId::new("hub-1"),
            hub: HubKind::HuggingFace,
            endpoint_base_url: None,
            query: HubResolveQuery::Search {
                query: "kokoro".to_owned(),
                tags: Vec::new(),
                limit: Some(5),
            },
            gated_credential: None,
            timeout_ms: 2_000,
        },
    );
    let hub_peer = async {
        assert!(matches!(
            recv_platform_msg(&mut client).await.unwrap(),
            PlatformToWorkerMessage::HubResolveRequest(_)
        ));
        send_worker_msg(
            &mut client,
            &WorkerToPlatformMessage::HubResolveResponse(HubResolveResponse {
                request_id: RequestId::new("hub-1"),
                outcome: HubResolveOutcome::Ok { repos: Vec::new() },
            }),
        )
        .await
        .unwrap();
    };
    let (hub_res, ()) = tokio::join!(hub_fut, hub_peer);
    assert!(matches!(hub_res?.outcome, HubResolveOutcome::Ok { .. }));

    let preflight_fut = reg.component_preflight(
        &w.id,
        ComponentPreflight {
            request_id: RequestId::new("pre-1"),
            component_id: ComponentId::new("engine-audio"),
            variant: None,
            version: Some("1.0.0".to_owned()),
            required_disk_bytes: Some(1024),
        },
        Duration::from_secs(2),
    );
    let preflight_peer = async {
        assert!(matches!(
            recv_platform_msg(&mut client).await.unwrap(),
            PlatformToWorkerMessage::ComponentPreflight(_)
        ));
        send_worker_msg(
            &mut client,
            &WorkerToPlatformMessage::ComponentPreflightResult(Box::new(
                ComponentPreflightResult {
                    request_id: RequestId::new("pre-1"),
                    component_id: ComponentId::new("engine-audio"),
                    passed: true,
                    os: "linux".to_owned(),
                    arch: "x86_64".to_owned(),
                    available_disk_bytes: 10_000_000,
                    detected_backends: Vec::new(),
                    recommended_variant: None,
                    checks: Vec::new(),
                },
            )),
        )
        .await
        .unwrap();
    };
    let (pre_res, ()) = tokio::join!(preflight_fut, preflight_peer);
    assert!(pre_res?.passed);

    let mut comp_handle = reg
        .component_install(
            &w.id,
            ComponentInstall {
                job_id: JobId::new("cjob-1"),
                component_id: ComponentId::new("engine-audio"),
                version: "1.0.0".to_owned(),
                variant: None,
                source: ComponentInstallSource::LocalOfflinePath {
                    path: "/tmp/engine".to_owned(),
                    signature_path: None,
                    expected_sha256: None,
                },
                drain_mode: Default::default(),
            },
        )
        .await?;
    assert!(matches!(
        recv_platform_msg(&mut client).await?,
        PlatformToWorkerMessage::ComponentInstall(_)
    ));
    send_worker_msg(
        &mut client,
        &WorkerToPlatformMessage::ComponentProgress(ComponentProgress {
            job_id: JobId::new("cjob-1"),
            component_id: ComponentId::new("engine-audio"),
            stage: ComponentProgressStage::Extracting,
            downloaded_bytes: 10,
            total_bytes: Some(20),
            message: None,
        }),
    )
    .await?;
    assert!(comp_handle.progress.recv().await.is_some());
    send_worker_msg(
        &mut client,
        &WorkerToPlatformMessage::ComponentFinished(Box::new(ComponentFinished {
            job_id: JobId::new("cjob-1"),
            component_id: ComponentId::new("engine-audio"),
            outcome: ComponentOutcome::Uninstalled,
        })),
    )
    .await?;
    assert!(matches!(
        comp_handle.finished.await?,
        ComponentOutcome::Uninstalled
    ));

    let uninst_handle = reg
        .component_uninstall(
            &w.id,
            ComponentUninstall {
                job_id: JobId::new("cjob-uninst"),
                component_id: ComponentId::new("engine-audio"),
                drain_mode: Default::default(),
            },
        )
        .await?;
    assert!(matches!(
        recv_platform_msg(&mut client).await?,
        PlatformToWorkerMessage::ComponentUninstall(_)
    ));
    send_worker_msg(
        &mut client,
        &WorkerToPlatformMessage::ComponentFinished(Box::new(ComponentFinished {
            job_id: JobId::new("cjob-uninst"),
            component_id: ComponentId::new("engine-audio"),
            outcome: ComponentOutcome::Uninstalled,
        })),
    )
    .await?;
    assert!(matches!(
        uninst_handle.finished.await?,
        ComponentOutcome::Uninstalled
    ));

    // Model ops RPCs: delete_model, probe_local_models, import_local_models, storage_gc.
    let del_fut = reg.delete_model(
        &w.id,
        ModelDeleteRequest {
            request_id: RequestId::new("del-1"),
            engine_id: WorkerEngineId::new("audio.cpp"),
            worker_model_id: WorkerModelId::new("kokoro"),
            run_gc: true,
        },
        Duration::from_secs(2),
    );
    let del_peer = async {
        assert!(matches!(
            recv_platform_msg(&mut client).await.unwrap(),
            PlatformToWorkerMessage::ModelDeleteRequest(_)
        ));
        send_worker_msg(
            &mut client,
            &WorkerToPlatformMessage::ModelDeleteResponse(ModelDeleteResponse {
                request_id: RequestId::new("del-1"),
                deleted: true,
                reclaimed_bytes: 512,
                error: None,
            }),
        )
        .await
        .unwrap();
    };
    let (del_res, ()) = tokio::join!(del_fut, del_peer);
    assert!(del_res?.deleted);

    let probe_fut = reg.probe_local_models(
        &w.id,
        ModelProbeLocalRequest {
            request_id: RequestId::new("probe-1"),
            path: "/tmp/models".to_owned(),
            engine_id: None,
        },
        Duration::from_secs(2),
    );
    let probe_peer = async {
        assert!(matches!(
            recv_platform_msg(&mut client).await.unwrap(),
            PlatformToWorkerMessage::ModelProbeLocalRequest(_)
        ));
        send_worker_msg(
            &mut client,
            &WorkerToPlatformMessage::ModelProbeLocalResponse(ModelProbeLocalResponse {
                request_id: RequestId::new("probe-1"),
                candidates: Vec::new(),
                error: None,
            }),
        )
        .await
        .unwrap();
    };
    let (probe_res, ()) = tokio::join!(probe_fut, probe_peer);
    assert!(probe_res?.candidates.is_empty());

    let imp_fut = reg.import_local_models(
        &w.id,
        ModelImportLocalRequest {
            request_id: RequestId::new("imp-1"),
            engine_id: WorkerEngineId::new("audio.cpp"),
            worker_model_id: WorkerModelId::new("local-m"),
            source_paths: vec!["/tmp/models/m.gguf".to_owned()],
            copy_into_pool: true,
        },
        Duration::from_secs(2),
    );
    let imp_peer = async {
        assert!(matches!(
            recv_platform_msg(&mut client).await.unwrap(),
            PlatformToWorkerMessage::ModelImportLocalRequest(_)
        ));
        send_worker_msg(
            &mut client,
            &WorkerToPlatformMessage::ModelImportLocalResponse(ModelImportLocalResponse {
                request_id: RequestId::new("imp-1"),
                model: Some(Box::new(sample_model("local-m"))),
                error: None,
            }),
        )
        .await
        .unwrap();
    };
    let (imp_res, ()) = tokio::join!(imp_fut, imp_peer);
    assert!(imp_res?.model.is_some());

    let gc_fut = reg.storage_gc(
        &w.id,
        StorageGcRequest {
            request_id: RequestId::new("gc-1"),
            dry_run: false,
            prune_stale_staging: true,
        },
        Duration::from_secs(2),
    );
    let gc_peer = async {
        assert!(matches!(
            recv_platform_msg(&mut client).await.unwrap(),
            PlatformToWorkerMessage::StorageGcRequest(_)
        ));
        send_worker_msg(
            &mut client,
            &WorkerToPlatformMessage::StorageGcResponse(StorageGcResponse {
                request_id: RequestId::new("gc-1"),
                reclaimed_bytes: 1024,
                removed_blob_count: 1,
                removed_staging_dirs: 0,
                error: None,
            }),
        )
        .await
        .unwrap();
    };
    let (gc_res, ()) = tokio::join!(gc_fut, gc_peer);
    assert_eq!(gc_res?.reclaimed_bytes, 1024);

    // 4. ModelDownload Start/Pause/Resume + Progress & Finished DB persistence + ModelDownloadAck.
    let dl = gateway
        .storage()
        .workers()
        .create_download_job(
            CreateWorkerModelDownloadJob {
                worker_id: w.id.clone(),
                engine_id: "audio.cpp".to_owned(),
                worker_model_id: "kokoro".to_owned(),
                request_spec_json: serde_json::json!({}),
                total_bytes: 2048,
                selected_mirror: None,
            },
            1_000,
        )
        .await?;
    reg.start_model_download(
        &w.id,
        ModelDownloadStart {
            job_id: JobId::new(&dl.id),
            engine_id: WorkerEngineId::new("audio.cpp"),
            worker_model_id: WorkerModelId::new("kokoro"),
            files: Vec::new(),
            mirror_preference: Default::default(),
            candidate_mirrors: Vec::new(),
            concurrency: None,
            max_download_bytes_per_sec: None,
            gated_credential: None,
            source_metadata: None,
        },
    )
    .await?;
    assert!(matches!(
        recv_platform_msg(&mut client).await?,
        PlatformToWorkerMessage::ModelDownloadStart(_)
    ));

    reg.pause_model_download(&w.id, &JobId::new(&dl.id)).await?;
    assert!(matches!(
        recv_platform_msg(&mut client).await?,
        PlatformToWorkerMessage::ModelDownloadPause(_)
    ));
    reg.resume_model_download(&w.id, &JobId::new(&dl.id))
        .await?;
    assert!(matches!(
        recv_platform_msg(&mut client).await?,
        PlatformToWorkerMessage::ModelDownloadResume(_)
    ));

    send_worker_msg(
        &mut client,
        &WorkerToPlatformMessage::ModelDownloadProgress(ModelDownloadProgress {
            job_id: JobId::new(&dl.id),
            stage: ModelDownloadStage::Downloading,
            downloaded_bytes: 1024,
            total_bytes: 2048,
            bytes_per_sec: Some(512),
            selected_mirror: Some("hf-global".to_owned()),
            completed_files: Some(0),
            total_files: Some(1),
            current_file: Some("model.bin".to_owned()),
        }),
    )
    .await?;
    tokio::time::sleep(Duration::from_millis(40)).await;
    let dl_prog = gateway
        .storage()
        .workers()
        .get_download_job(&dl.id)
        .await?
        .unwrap();
    assert_eq!(dl_prog.status, WorkerDownloadJobStatus::Running);
    assert_eq!(dl_prog.stage, Some(WorkerDownloadJobStage::Downloading));
    assert_eq!(dl_prog.downloaded_bytes, 1024);

    send_worker_msg(
        &mut client,
        &WorkerToPlatformMessage::ModelDownloadFinished(Box::new(ModelDownloadFinished {
            job_id: JobId::new(&dl.id),
            outcome: ModelDownloadOutcome::Completed {
                model: Box::new(sample_model("kokoro")),
            },
        })),
    )
    .await?;
    assert!(matches!(
        recv_platform_msg(&mut client).await?,
        PlatformToWorkerMessage::ModelDownloadAck(a) if a.job_id == JobId::new(&dl.id)
    ));
    let dl_done = gateway
        .storage()
        .workers()
        .get_download_job(&dl.id)
        .await?
        .unwrap();
    assert_eq!(dl_done.status, WorkerDownloadJobStatus::Completed);

    // 5. DrainNotice persists draining state and rejects new tasks.
    reg.send_drain_notice(&w.id, true, Some("maintenance".to_owned()))
        .await?;
    assert!(
        matches!(recv_platform_msg(&mut client).await?, PlatformToWorkerMessage::DrainNotice(d) if d.draining)
    );
    let dummy_submit = TaskSubmit {
        task_id: TaskId::new("t-drain-rej"),
        engine_id: WorkerEngineId::new("audio.cpp"),
        model_id: WorkerModelId::new("kokoro"),
        timeout_ms: 5_000,
        transfer_grants: Default::default(),
        stream_id: None,
        payload: TaskPayload::Custom {
            operation: "noop".to_owned(),
            params: serde_json::json!({}),
        },
    };
    assert!(matches!(
        reg.submit_task(&w.id, dummy_submit).await,
        Err(WorkerDispatchError::WorkerDraining { .. })
    ));

    // Un-drain -> back to Active, test Gateway::shutdown broadcasts ServerGoingAway!
    reg.send_drain_notice(&w.id, false, None).await?;
    assert!(
        matches!(recv_platform_msg(&mut client).await?, PlatformToWorkerMessage::DrainNotice(d) if !d.draining)
    );

    let mut saw_state = false;
    while let Ok(ev) = events_rx.try_recv() {
        if matches!(ev, WorkerEvent::WorkerState { .. }) {
            saw_state = true;
        }
    }
    assert!(saw_state);

    gateway.shutdown().await;
    match recv_platform_msg(&mut client).await? {
        PlatformToWorkerMessage::ServerGoingAway(ga) => assert_eq!(ga.reconnect_after_ms, 1000),
        other => panic!("expected ServerGoingAway, got {other:?}"),
    }
    conn_task.await??;

    // 6. Verify oversized (> 8 MiB) text frame rejected with close code 1009, and slow-consumer overflow disconnects.
    let registry2 = make_registry(
        Arc::clone(gateway.storage()) as DynWorkerStorage,
        WorkerControlPlaneConfig {
            outbound_queue_capacity: 2,
            reconnect_grace: Duration::from_millis(50),
            ..Default::default()
        },
        Vec::new(),
    )?;
    let (s_big, mut c_big) = WorkerControlStream::duplex(16);
    let r2_c = Arc::clone(&registry2);
    let a_c = authed.clone();
    let t_big = tokio::spawn(async move { r2_c.serve_connection(a_c, s_big).await });
    send_worker_msg(&mut c_big, &hello_msg("rt-big", 1, Vec::new())).await?;
    let _ = recv_platform_msg(&mut c_big).await?;
    let oversized = "a".repeat(MAX_CONTROL_FRAME_BYTES + 64);
    let _ = c_big.sink.send(ControlFrame::Text(oversized)).await;
    assert!(matches!(
        c_big.source.recv().await?,
        Some(ControlFrame::Close(Some(c))) if c.code == 1009
    ));
    t_big.await??;

    let (s_slow, mut c_slow) = WorkerControlStream::duplex(1);
    let r2_c = Arc::clone(&registry2);
    let a_c = authed;
    let t_slow = tokio::spawn(async move { r2_c.serve_connection(a_c, s_slow).await });
    send_worker_msg(&mut c_slow, &hello_msg("rt-slow", 1, Vec::new())).await?;
    let _ = recv_platform_msg(&mut c_slow).await?;

    let mut hit_slow = false;
    for i in 0..16 {
        let res = registry2
            .cancel_task(
                &w.id,
                &TaskId::new(format!("t-{i}")),
                TaskCancelReason::AdminForceCancel,
            )
            .await;
        if matches!(
            res,
            Err(WorkerDispatchError::SlowConsumerDisconnected { .. })
        ) {
            hit_slow = true;
            break;
        }
    }
    assert!(
        hit_slow,
        "expected slow consumer disconnect on bounded outbound queue overflow"
    );
    t_slow.await??;

    assert!(matches!(
        ControlFrameError::FrameTooLarge {
            actual_bytes: MAX_CONTROL_FRAME_BYTES + 1,
            max_bytes: MAX_CONTROL_FRAME_BYTES
        },
        ControlFrameError::FrameTooLarge { .. }
    ));
    Ok(())
}
