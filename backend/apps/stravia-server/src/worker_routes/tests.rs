use std::io;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Duration;

use async_trait::async_trait;
use bytes::Bytes;
use futures::{SinkExt, StreamExt};
use stravia_admin::identity::AdminAuth;
use stravia_core::config::GatewayConfig;
use stravia_core::storage::MemoryStorage;
use stravia_core::{
    Gateway, GatewayBuilder, WorkerControlPlaneConfig, WorkerExtensionContext,
    WorkerExtensionHandler, WorkerExtensionStreamInfo, WorkerRuntimeConnectionState, WorkerStream,
    WorkerStreamFrame,
};
use stravia_runtime_contract::Principal;
use stravia_runtime_contract::artifact::{ArtifactId, ArtifactSource};
use stravia_worker::crypto::sha256_hex;
use stravia_worker::types::{DownloadTransferSource, TransferGrantStatus};
use stravia_worker::{
    CreateManagedSidecarWorker, CreateWorker, IssueDownloadGrantRequest, IssueUploadGrantRequest,
    OpenStreamRequest, UpdateWorker, WorkerRuntimeView,
};
use stravia_worker_contract::{
    CapabilitySlot, CredentialRotated, DeploymentMode, EnrollRequest, EnrollResponse, ExtEvent,
    ExtOutcome, ExtRequest, ExtResponse, HardwareSnapshot, Hello, HelloAck, HelloRejectCode,
    MAX_CONTROL_FRAME_BYTES, MAX_TRANSFER_OBJECT_BYTES, ModelCapabilityMetadata, ModelInstallState,
    ModelPurposeKind, NodePolicy, NodeSnapshot, PlatformToWorkerMessage, ProtocolVersion,
    RequestId, RuntimeId, RuntimeSnapshot, STREAM_NAMESPACE_CORE_TTS, StorageSnapshot,
    TaskErrorCode, TaskFinished, TaskId, TaskOutcome, TaskPayload, TaskResultOutput, TaskSubmit,
    TaskUsageMetrics, TransferAuthMode, TransferMethod, TransferUploadResponse, TtsTaskPayload,
    WorkerAdminState, WorkerCapability, WorkerEngineId, WorkerModelId, WorkerModelSnapshot,
    WorkerToPlatformMessage, decode_platform_message, encode_worker_message,
};
use tokio::net::TcpStream;
use tokio_tungstenite_deflate::WebSocketStream;
use tokio_tungstenite_deflate::tungstenite as tungstenite_deflate;
use tracing_subscriber::layer::SubscriberExt;
use tungstenite_deflate::Message as WsMessage;
use tungstenite_deflate::client::IntoClientRequest;

use crate::{AdminEntryPolicy, AdminMode, HttpAppConfig, build_http_app, start_http_server};

#[derive(Clone, Default)]
struct LogCapture(Arc<std::sync::Mutex<Vec<u8>>>);

impl io::Write for LogCapture {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        self.0.lock().unwrap().extend_from_slice(buf);
        Ok(buf.len())
    }
    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

impl<'a> tracing_subscriber::fmt::MakeWriter<'a> for LogCapture {
    type Writer = LogCapture;
    fn make_writer(&'a self) -> Self::Writer {
        self.clone()
    }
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

async fn test_gateway_and_server(
    control_config: WorkerControlPlaneConfig,
    handlers: Vec<Arc<dyn WorkerExtensionHandler>>,
) -> anyhow::Result<(Gateway, crate::RunningHttpServer, tempfile::TempDir)> {
    stravia_core::test_support::enable_shared_test_cache();
    let tmp = tempfile::tempdir()?;
    let storage = Arc::new(MemoryStorage::new(Vec::new(), Vec::new(), Vec::new()));
    let mut builder = GatewayBuilder::new(GatewayConfig {
        data_dir: tmp.path().to_path_buf(),
        ..Default::default()
    })
    .storage(storage)
    .worker_control_plane_config(control_config);
    for h in handlers {
        builder = builder.worker_extension_handler(h);
    }
    let gateway = builder.build().await?;
    let admin_auth = AdminAuth::new(gateway.storage.clone());
    // Intentionally strict AdminEntryPolicy whitelist for /api/v1/* so tests prove
    // /worker/v1/* is mounted completely outside AdminEntryPolicy/CSRF and CompressionLayer.
    let admin_entry = AdminEntryPolicy::new(&["https://strict-admin.example.com".to_owned()], &[])?;
    let router = build_http_app(
        gateway.clone(),
        HttpAppConfig {
            admin_auth,
            admin_mode: AdminMode::Server,
            admin_entry,
            desktop_cors_origins: Vec::new(),
            proxy_cors_origins: Vec::new(),
            serve_embedded_webui: false,
            extensions: Default::default(),
        },
    );
    let server = start_http_server("127.0.0.1:0", router).await?;
    Ok((gateway, server, tmp))
}

async fn ws_connect(
    addr: std::net::SocketAddr,
    bearer: &str,
) -> Result<
    (
        WebSocketStream<TcpStream>,
        tungstenite_deflate::handshake::client::Response,
    ),
    tungstenite_deflate::Error,
> {
    let url = format!("ws://{addr}/worker/v1/ws");
    let mut req = url.into_client_request()?;
    req.headers_mut()
        .insert("authorization", format!("Bearer {bearer}").parse().unwrap());
    let stream = TcpStream::connect(addr).await?;
    let mut cfg = tungstenite_deflate::protocol::WebSocketConfig::default();
    cfg.max_message_size = Some(16 * 1024 * 1024);
    cfg.max_frame_size = Some(16 * 1024 * 1024);
    tokio_tungstenite_deflate::client_async_with_config(req, stream, Some(cfg)).await
}

fn sample_hello(runtime_id: &str, major: u16) -> WorkerToPlatformMessage {
    WorkerToPlatformMessage::Hello(Box::new(Hello {
        protocol_version: ProtocolVersion::new(major, 0),
        supported_features: WorkerControlPlaneConfig::default().supported_features,
        worker_software_version: "1.0.0".to_owned(),
        runtime_id: RuntimeId::new(runtime_id),
        snapshot: NodeSnapshot {
            hardware: HardwareSnapshot {
                os: "linux".to_owned(),
                arch: "x86_64".to_owned(),
                hostname: Some("server-it-node".to_owned()),
                cpu_model: "test".to_owned(),
                cpu_cores: 4,
                total_memory_bytes: 8 * 1024 * 1024 * 1024,
                available_memory_bytes: 4 * 1024 * 1024 * 1024,
                gpu_devices: Vec::new(),
                storage: StorageSnapshot {
                    runtime_root_total_bytes: 50 * 1024 * 1024 * 1024,
                    runtime_root_available_bytes: 40 * 1024 * 1024 * 1024,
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
            models: vec![WorkerModelSnapshot {
                engine_id: WorkerEngineId::new("audio.cpp"),
                model_id: WorkerModelId::new("kokoro"),
                install_state: ModelInstallState::Ready,
                capabilities: ModelCapabilityMetadata {
                    supported_purposes: vec![ModelPurposeKind::AudioSpeech],
                    supports_streaming: true,
                    languages: vec!["en".to_owned()],
                    builtin_voices: vec!["alloy".to_owned()],
                    default_voice: Some("alloy".to_owned()),
                    ..Default::default()
                },
                disk_bytes: 512,
                shared_blob_bytes: None,
                source: None,
            }],
            capability_slots: vec![CapabilitySlot {
                capability: WorkerCapability::Tts,
                engine_id: Some(WorkerEngineId::new("audio.cpp")),
                total_slots: 1,
                used_slots: 0,
                available_slots: 1,
                loaded_models: Vec::new(),
            }],
            available_capabilities: vec![WorkerCapability::Tts],
        },
        active_task_ids: Vec::new(),
        completed_unacked_task_ids: Vec::new(),
        active_ext_sessions: Vec::new(),
        active_download_jobs: Vec::new(),
    }))
}

async fn send_ws(
    ws: &mut WebSocketStream<TcpStream>,
    msg: &WorkerToPlatformMessage,
) -> anyhow::Result<()> {
    let text = encode_worker_message(msg)?;
    ws.send(WsMessage::Text(text.into())).await?;
    Ok(())
}

async fn recv_ws(ws: &mut WebSocketStream<TcpStream>) -> anyhow::Result<PlatformToWorkerMessage> {
    loop {
        match tokio::time::timeout(Duration::from_secs(3), ws.next()).await? {
            Some(Ok(WsMessage::Text(text))) => return Ok(decode_platform_message(&text)?),
            Some(Ok(WsMessage::Ping(p))) => {
                ws.send(WsMessage::Pong(p)).await?;
            }
            Some(Ok(WsMessage::Pong(_))) => {}
            Some(Ok(other)) => anyhow::bail!("expected text message, got {other:?}"),
            Some(Err(err)) => anyhow::bail!("ws error: {err}"),
            None => anyhow::bail!("ws closed unexpectedly"),
        }
    }
}

#[tokio::test]
async fn enroll_route_single_use_concurrent_replay_and_query_cred_rejection() -> anyhow::Result<()>
{
    let logs = LogCapture::default();
    let subscriber = tracing_subscriber::registry().with(
        tracing_subscriber::fmt::layer()
            .with_writer(logs.clone())
            .with_ansi(false),
    );
    let _log_guard = tracing::subscriber::set_default(subscriber);

    let (gateway, server, _tmp) =
        test_gateway_and_server(WorkerControlPlaneConfig::default(), Vec::new()).await?;
    let addr = server.local_addr();
    let client = reqwest::Client::new();

    // Admin surface is strictly guarded by AdminEntryPolicy -> 403 from localhost.
    let admin_status = client
        .get(format!("http://{addr}/api/v1/status"))
        .send()
        .await?;
    assert_eq!(admin_status.status(), reqwest::StatusCode::FORBIDDEN);

    let worker = gateway
        .storage()
        .workers()
        .create_worker(new_remote_worker("w-enroll-it"))
        .await?;

    let now_ms = chrono::Utc::now().timestamp_millis();
    let issued = gateway
        .storage()
        .workers()
        .issue_enrollment_token(&worker.id, 60_000, now_ms)
        .await?;
    let raw_token = issued.token.expose_secret().to_owned();

    // Query-string credentials MUST be rejected before any auth/body processing.
    for q in [
        format!("?token={raw_token}"),
        format!("?credential={raw_token}"),
        format!("?access_token={raw_token}"),
        "?key=swe_secret".to_owned(),
    ] {
        let r = client
            .post(format!("http://{addr}/worker/v1/enroll{q}"))
            .header("authorization", format!("Bearer {raw_token}"))
            .send()
            .await?;
        assert_eq!(r.status(), reqwest::StatusCode::BAD_REQUEST);

        let ws_q = client
            .get(format!("http://{addr}/worker/v1/ws{q}"))
            .header("authorization", format!("Bearer {raw_token}"))
            .send()
            .await?;
        assert_eq!(ws_q.status(), reqwest::StatusCode::BAD_REQUEST);
    }

    // Expired token -> 401 (issued 10s ago with 1ms TTL).
    let expired = gateway
        .storage()
        .workers()
        .issue_enrollment_token(&worker.id, 1, now_ms - 10_000)
        .await?;
    let exp_resp = client
        .post(format!("http://{addr}/worker/v1/enroll"))
        .header(
            "authorization",
            format!("Bearer {}", expired.token.expose_secret()),
        )
        .json(&EnrollRequest {
            protocol_version: ProtocolVersion::CURRENT,
            worker_software_version: "1.0.0".to_owned(),
            hostname: None,
            os: None,
            arch: None,
        })
        .send()
        .await?;
    assert_eq!(exp_resp.status(), reqwest::StatusCode::UNAUTHORIZED);

    // Concurrent replay of single-use enrollment token -> exactly 1 succeeds, 7 fail with 401.
    let req_body = EnrollRequest {
        protocol_version: ProtocolVersion::CURRENT,
        worker_software_version: "1.0.0".to_owned(),
        hostname: Some("gpu-01".to_owned()),
        os: Some("linux".to_owned()),
        arch: Some("x86_64".to_owned()),
    };
    let futs = (0..8).map(|_| {
        let client = client.clone();
        let raw_token = raw_token.clone();
        let req_body = req_body.clone();
        async move {
            client
                .post(format!("http://{addr}/worker/v1/enroll"))
                .header("authorization", format!("Bearer {raw_token}"))
                .json(&req_body)
                .send()
                .await
                .unwrap()
        }
    });
    let resps = futures::future::join_all(futs).await;
    let mut successes = Vec::new();
    let mut failures = 0usize;
    for r in resps {
        if r.status() == reqwest::StatusCode::OK {
            let parsed: EnrollResponse = r.json().await?;
            successes.push(parsed);
        } else {
            assert_eq!(r.status(), reqwest::StatusCode::UNAUTHORIZED);
            failures += 1;
        }
    }
    assert_eq!(successes.len(), 1);
    assert_eq!(failures, 7);
    let enrolled = &successes[0];
    assert_eq!(enrolled.worker_id.as_str(), worker.id);
    assert_eq!(enrolled.instance_id.as_str(), gateway.instance_id());
    assert!(
        enrolled
            .worker_credential
            .expose_secret()
            .starts_with("swk_")
    );

    // Verify no plaintext secret leaked into logs.
    let captured = String::from_utf8_lossy(&logs.0.lock().unwrap()).into_owned();
    assert!(!captured.contains(&raw_token));
    assert!(!captured.contains(enrolled.worker_credential.expose_secret()));

    server.shutdown().await?;
    gateway.shutdown().await;
    Ok(())
}

#[tokio::test]
async fn ws_two_phase_rejection_sidecar_binding_and_last_connect_wins() -> anyhow::Result<()> {
    let (gateway, server, _tmp) =
        test_gateway_and_server(WorkerControlPlaneConfig::default(), Vec::new()).await?;
    let addr = server.local_addr();
    let client = reqwest::Client::new();

    // Missing / bad bearer -> HTTP 401 at Upgrade stage.
    let no_auth = client
        .get(format!("http://{addr}/worker/v1/ws"))
        .send()
        .await?;
    assert_eq!(no_auth.status(), reqwest::StatusCode::UNAUTHORIZED);

    // Sidecar bootstrap binding succeeds for ManagedSidecar worker.
    let sidecar = gateway
        .storage()
        .workers()
        .get_or_create_managed_sidecar(CreateManagedSidecarWorker::default())
        .await?;
    let sb_token = gateway.sidecar_bootstrap().issue_for_worker(&sidecar.id)?;
    let (mut ws_sb, resp_sb) = ws_connect(addr, sb_token.expose_secret()).await?;
    assert!(resp_sb.headers().get("sec-websocket-extensions").is_none());
    assert!(resp_sb.headers().get("content-encoding").is_none());
    send_ws(&mut ws_sb, &sample_hello("rt-sb", 1)).await?;
    assert!(matches!(
        recv_ws(&mut ws_sb).await?,
        PlatformToWorkerMessage::HelloAck(ack) if matches!(*ack, HelloAck::Accepted { .. })
    ));

    // Second remote worker rejected by CE single-online-worker quota -> Phase 2 HelloAck::Rejected + Close(1008).
    let w2 = gateway
        .storage()
        .workers()
        .create_worker(new_remote_worker("w-quota-2"))
        .await?;
    let t2 = gateway
        .storage()
        .workers()
        .issue_enrollment_token(&w2.id, 60_000, chrono::Utc::now().timestamp_millis())
        .await?;
    let e2 = gateway
        .worker_auth()
        .enroll_worker(t2.token.expose_secret(), None)
        .await?;
    let (mut ws2, _) = ws_connect(addr, e2.worker_credential.expose_secret()).await?;
    send_ws(&mut ws2, &sample_hello("rt-w2", 1)).await?;
    match recv_ws(&mut ws2).await? {
        PlatformToWorkerMessage::HelloAck(ack) => match *ack {
            HelloAck::Rejected { code, .. } => {
                assert_eq!(code, HelloRejectCode::WorkerQuotaExceeded)
            }
            other => panic!("expected WorkerQuotaExceeded, got {other:?}"),
        },
        other => panic!("expected HelloAck, got {other:?}"),
    }
    let close2 = tokio::time::timeout(Duration::from_secs(2), ws2.next()).await?;
    assert!(matches!(close2, Some(Ok(WsMessage::Close(Some(c)))) if u16::from(c.code) == 1008));

    // Major version mismatch -> Phase 2 HelloAck::Rejected(ProtocolVersionMismatch) + Close(1002).
    let (mut ws_bad_ver, _) = ws_connect(addr, sb_token.expose_secret()).await?;
    send_ws(&mut ws_bad_ver, &sample_hello("rt-ver", 2)).await?;
    match recv_ws(&mut ws_bad_ver).await? {
        PlatformToWorkerMessage::HelloAck(ack) => match *ack {
            HelloAck::Rejected { code, .. } => {
                assert_eq!(code, HelloRejectCode::ProtocolVersionMismatch)
            }
            other => panic!("expected ProtocolVersionMismatch, got {other:?}"),
        },
        other => panic!("expected HelloAck, got {other:?}"),
    }
    let close_ver = tokio::time::timeout(Duration::from_secs(2), ws_bad_ver.next()).await?;
    assert!(matches!(close_ver, Some(Ok(WsMessage::Close(Some(c)))) if u16::from(c.code) == 1002));
    // Sidecar ws_sb must still be alive after invalid second handshake attempt!
    assert_eq!(
        gateway
            .worker_control_plane()
            .list_runtime_states()
            .into_iter()
            .filter(|s| s.connection_state.is_online())
            .map(|s| s.worker_id)
            .collect::<Vec<_>>(),
        vec![sidecar.id.clone()]
    );

    // Last-Connect-Wins: same sidecar opens new WS -> supersedes ws_sb without quota error.
    let (mut ws_sb_new, _) = ws_connect(addr, sb_token.expose_secret()).await?;
    send_ws(&mut ws_sb_new, &sample_hello("rt-sb-2", 1)).await?;
    assert!(matches!(
        recv_ws(&mut ws_sb_new).await?,
        PlatformToWorkerMessage::HelloAck(ack) if matches!(*ack, HelloAck::Accepted { .. })
    ));
    let close_old = tokio::time::timeout(Duration::from_secs(2), ws_sb.next()).await?;
    assert!(matches!(close_old, Some(Ok(WsMessage::Close(Some(c)))) if u16::from(c.code) == 1000));

    // Revoked worker rejected at Phase 1 HTTP Upgrade (403 Forbidden)!
    gateway
        .storage()
        .workers()
        .update_worker(
            &w2.id,
            UpdateWorker {
                admin_state: Some(WorkerAdminState::Revoked),
                ..Default::default()
            },
        )
        .await?;
    let rev_err = ws_connect(addr, e2.worker_credential.expose_secret())
        .await
        .unwrap_err();
    match rev_err {
        tungstenite_deflate::Error::Http(resp) => {
            assert_eq!(resp.status(), reqwest::StatusCode::FORBIDDEN);
        }
        other => panic!("expected HTTP 403 rejection, got {other:?}"),
    }

    drop(ws_sb_new);
    server.shutdown().await?;
    gateway.shutdown().await;
    Ok(())
}

#[tokio::test]
async fn ws_rotation_grace_ext_oversized_and_server_going_away() -> anyhow::Result<()> {
    struct TestExt {
        events: AtomicUsize,
    }
    #[async_trait]
    impl WorkerExtensionHandler for TestExt {
        fn namespace(&self) -> &str {
            "ext.it.v1"
        }
        async fn handle_event(
            &self,
            _ctx: &WorkerExtensionContext,
            _event: ExtEvent,
        ) -> anyhow::Result<()> {
            self.events.fetch_add(1, Ordering::SeqCst);
            Ok(())
        }
        async fn handle_stream(
            &self,
            _info: WorkerExtensionStreamInfo,
            _stream: WorkerStream,
        ) -> anyhow::Result<()> {
            Ok(())
        }
    }

    let ext = Arc::new(TestExt {
        events: AtomicUsize::new(0),
    });
    let (gateway, server, _tmp) = test_gateway_and_server(
        WorkerControlPlaneConfig {
            reconnect_grace: Duration::from_millis(500),
            ..Default::default()
        },
        vec![ext.clone()],
    )
    .await?;
    let addr = server.local_addr();

    let w = gateway
        .storage()
        .workers()
        .create_worker(new_remote_worker("w-full-it"))
        .await?;
    let t = gateway
        .storage()
        .workers()
        .issue_enrollment_token(&w.id, 60_000, chrono::Utc::now().timestamp_millis())
        .await?;
    let enrolled = gateway
        .worker_auth()
        .enroll_worker(t.token.expose_secret(), None)
        .await?;
    let cred1 = enrolled.worker_credential.expose_secret().to_owned();

    let (mut ws, _) = ws_connect(addr, &cred1).await?;
    send_ws(&mut ws, &sample_hello("rt-full-1", 1)).await?;
    assert!(matches!(
        recv_ws(&mut ws).await?,
        PlatformToWorkerMessage::HelloAck(ack) if matches!(*ack, HelloAck::Accepted { .. })
    ));

    // 1. Dual-key rotation over real WS: old key works during grace, invalidated on confirm.
    let issued = gateway
        .worker_control_plane()
        .rotate_worker_credential(&w.id, Some(Duration::from_secs(60)))
        .await?;
    let cred2 = issued.credential.expose_secret().to_owned();
    match recv_ws(&mut ws).await? {
        PlatformToWorkerMessage::CredentialRotate(rot) => {
            assert_eq!(rot.new_credential.expose_secret(), cred2);
        }
        other => panic!("expected CredentialRotate, got {other:?}"),
    }
    send_ws(
        &mut ws,
        &WorkerToPlatformMessage::CredentialRotated(CredentialRotated {
            key_id: issued.record.key_id.clone(),
        }),
    )
    .await?;
    tokio::time::sleep(Duration::from_millis(40)).await;
    // Old credential cred1 is now rejected with 401 on HTTP upgrade!
    assert!(matches!(
        ws_connect(addr, &cred1).await.unwrap_err(),
        tungstenite_deflate::Error::Http(r) if r.status() == reqwest::StatusCode::UNAUTHORIZED
    ));

    // 2. ExtRequest -> ExtResponse + ExtEvent over real WS.
    let reg = gateway.worker_control_plane();
    let ext_fut = reg.ext_request(
        &w.id,
        ExtRequest {
            request_id: RequestId::new("it-req-1"),
            namespace: "ext.it.v1".to_owned(),
            op: "echo".to_owned(),
            timeout_ms: 2_000,
            payload: serde_json::json!({"k": "v"}),
            transfer_grants: Default::default(),
        },
    );
    let ws_ext_fut = async {
        match recv_ws(&mut ws).await.unwrap() {
            PlatformToWorkerMessage::ExtRequest(req) => {
                send_ws(
                    &mut ws,
                    &WorkerToPlatformMessage::ExtEvent(ExtEvent {
                        namespace: "ext.it.v1".to_owned(),
                        event: "tick".to_owned(),
                        session_id: None,
                        payload: serde_json::json!({}),
                    }),
                )
                .await
                .unwrap();
                send_ws(
                    &mut ws,
                    &WorkerToPlatformMessage::ExtResponse(Box::new(ExtResponse {
                        request_id: req.request_id,
                        namespace: req.namespace,
                        outcome: ExtOutcome::Ok {
                            payload: serde_json::json!({"done": true}),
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
    let (ext_res, ()) = tokio::join!(ext_fut, ws_ext_fut);
    assert!(matches!(ext_res?.outcome, ExtOutcome::Ok { .. }));
    assert_eq!(ext.events.load(Ordering::SeqCst), 1);

    // 3. Reconnect grace lossless TaskAck recovery + Crash restart fast cleanup.
    let submit = |tid: &str| TaskSubmit {
        task_id: TaskId::new(tid),
        engine_id: WorkerEngineId::new("audio.cpp"),
        model_id: WorkerModelId::new("kokoro"),
        timeout_ms: 10_000,
        transfer_grants: Default::default(),
        stream_id: None,
        payload: TaskPayload::Tts(TtsTaskPayload {
            text: "hi".to_owned(),
            voice: "alloy".to_owned(),
            instructions: None,
            speed: None,
            response_format: stravia_worker_contract::AudioFormat::Wav,
            stream: false,
            engine_params: None,
        }),
    };
    let cancelled = reg.submit_task(&w.id, submit("it-t-cancel")).await?;
    assert!(matches!(
        recv_ws(&mut ws).await?,
        PlatformToWorkerMessage::TaskSubmit(_)
    ));
    let h_ack = reg.submit_task(&w.id, submit("it-t-ack")).await?;
    assert!(matches!(
        recv_ws(&mut ws).await?,
        PlatformToWorkerMessage::TaskSubmit(_)
    ));
    drop(ws);
    for _ in 0..40 {
        if reg
            .worker_runtime_state(&w.id)
            .is_some_and(|s| s.connection_state == WorkerRuntimeConnectionState::ReconnectingGrace)
        {
            break;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    assert_eq!(
        reg.worker_runtime_state(&w.id).unwrap().connection_state,
        WorkerRuntimeConnectionState::ReconnectingGrace
    );

    reg.cancel_task(
        &w.id,
        &cancelled.task_id,
        stravia_worker_contract::TaskCancelReason::CallerDisconnected,
    )
    .await?;
    let (mut ws2, _) = ws_connect(addr, &cred2).await?;
    let mut h_re = match sample_hello("rt-full-1", 1) {
        WorkerToPlatformMessage::Hello(h) => *h,
        _ => unreachable!(),
    };
    h_re.completed_unacked_task_ids
        .push(TaskId::new("it-t-ack"));
    h_re.active_task_ids.push(cancelled.task_id.clone());
    send_ws(&mut ws2, &WorkerToPlatformMessage::Hello(Box::new(h_re))).await?;
    match recv_ws(&mut ws2).await? {
        PlatformToWorkerMessage::HelloAck(ack) => match *ack {
            HelloAck::Accepted { reconcile, .. } => {
                assert_eq!(
                    reconcile.resend_completed_task_ids,
                    vec![TaskId::new("it-t-ack")]
                );
                assert_eq!(reconcile.cancel_task_ids, [cancelled.task_id]);
                assert!(reconcile.retain_task_ids.is_empty());
            }
            other => panic!("expected accepted, got {other:?}"),
        },
        other => panic!("expected HelloAck, got {other:?}"),
    }
    send_ws(
        &mut ws2,
        &WorkerToPlatformMessage::TaskFinished(Box::new(TaskFinished {
            task_id: TaskId::new("it-t-ack"),
            outcome: TaskOutcome::Succeeded {
                output: TaskResultOutput::Inline {
                    payload: serde_json::json!({"ok": true}),
                    content_type: None,
                },
                usage: TaskUsageMetrics::default(),
            },
        })),
    )
    .await?;
    assert!(matches!(
        h_ack.finished.await?,
        TaskOutcome::Succeeded { .. }
    ));
    assert!(matches!(
        recv_ws(&mut ws2).await?,
        PlatformToWorkerMessage::TaskAck(a) if a.task_id == TaskId::new("it-t-ack")
    ));

    // Crash restart with DIFFERENT runtime_id -> instant EngineCrashed!
    let h_crash = reg.submit_task(&w.id, submit("it-t-crash")).await?;
    assert!(matches!(
        recv_ws(&mut ws2).await?,
        PlatformToWorkerMessage::TaskSubmit(_)
    ));
    drop(ws2);
    tokio::time::sleep(Duration::from_millis(20)).await;
    let (mut ws3, _) = ws_connect(addr, &cred2).await?;
    send_ws(&mut ws3, &sample_hello("rt-full-crashed-2", 1)).await?;
    let _ = recv_ws(&mut ws3).await?;
    match tokio::time::timeout(Duration::from_secs(2), h_crash.finished).await?? {
        TaskOutcome::Failed { error } => assert_eq!(error.code, TaskErrorCode::EngineCrashed),
        other => panic!("expected EngineCrashed, got {other:?}"),
    }

    // 4. Oversized > 8 MiB frame rejected with close code 1009!
    let oversized = "x".repeat(MAX_CONTROL_FRAME_BYTES + 128);
    let _ = ws3.send(WsMessage::Text(oversized.into())).await;
    let mut saw_1009 = false;
    while let Some(item) = tokio::time::timeout(Duration::from_secs(2), ws3.next()).await? {
        match item {
            Ok(WsMessage::Close(Some(c))) => {
                assert_eq!(u16::from(c.code), 1009);
                saw_1009 = true;
                break;
            }
            Ok(WsMessage::Close(None)) | Err(_) => break,
            _ => {}
        }
    }
    assert!(
        saw_1009,
        "expected WS close code 1009 on >8 MiB control frame"
    );

    // 5. Reconnect and verify Gateway::shutdown() broadcasts ServerGoingAway + Close(1001)!
    let (mut ws4, _) = ws_connect(addr, &cred2).await?;
    send_ws(&mut ws4, &sample_hello("rt-full-3", 1)).await?;
    let _ = recv_ws(&mut ws4).await?;

    let shutdown_fut = gateway.shutdown();
    let ws4_fut = async {
        match recv_ws(&mut ws4).await.unwrap() {
            PlatformToWorkerMessage::ServerGoingAway(ga) => {
                assert_eq!(ga.reconnect_after_ms, 1000);
            }
            other => panic!("expected ServerGoingAway, got {other:?}"),
        }
        let close = tokio::time::timeout(Duration::from_secs(2), ws4.next())
            .await
            .unwrap();
        assert!(matches!(close, Some(Ok(WsMessage::Close(Some(c)))) if u16::from(c.code) == 1001));
    };
    tokio::join!(shutdown_fut, ws4_fut);

    server.shutdown().await?;
    Ok(())
}

async fn test_sqlite_gateway_and_server(
    control_config: WorkerControlPlaneConfig,
    handlers: Vec<Arc<dyn WorkerExtensionHandler>>,
) -> anyhow::Result<(Gateway, crate::RunningHttpServer, tempfile::TempDir)> {
    stravia_core::test_support::enable_shared_test_cache();
    let tmp = tempfile::tempdir()?;
    let mut builder = GatewayBuilder::new(GatewayConfig {
        data_dir: tmp.path().to_path_buf(),
        ..Default::default()
    })
    .worker_control_plane_config(control_config);
    for h in handlers {
        builder = builder.worker_extension_handler(h);
    }
    let gateway = builder.build().await?;
    let admin_auth = AdminAuth::new(gateway.storage.clone());
    let admin_entry = AdminEntryPolicy::new(&["https://strict-admin.example.com".to_owned()], &[])?;
    let router = build_http_app(
        gateway.clone(),
        HttpAppConfig {
            admin_auth,
            admin_mode: AdminMode::Server,
            admin_entry,
            desktop_cors_origins: Vec::new(),
            proxy_cors_origins: Vec::new(),
            serve_embedded_webui: false,
            extensions: Default::default(),
        },
    );
    let server = start_http_server("127.0.0.1:0", router).await?;
    Ok((gateway, server, tmp))
}

async fn ws_connect_path(
    addr: std::net::SocketAddr,
    path: &str,
    bearer: &str,
) -> Result<
    (
        WebSocketStream<TcpStream>,
        tungstenite_deflate::handshake::client::Response,
    ),
    tungstenite_deflate::Error,
> {
    let url = format!("ws://{addr}{path}");
    let mut req = url.into_client_request()?;
    req.headers_mut()
        .insert("authorization", format!("Bearer {bearer}").parse().unwrap());
    let stream = TcpStream::connect(addr).await?;
    let mut cfg = tungstenite_deflate::protocol::WebSocketConfig::default();
    cfg.max_message_size = Some(20 * 1024 * 1024);
    cfg.max_frame_size = Some(20 * 1024 * 1024);
    tokio_tungstenite_deflate::client_async_with_config(req, stream, Some(cfg)).await
}

async fn enroll_remote_worker(
    gateway: &Gateway,
    name: &str,
    admin_state: WorkerAdminState,
) -> anyhow::Result<(stravia_worker::WorkerRecord, String)> {
    let worker = gateway
        .storage()
        .workers()
        .create_worker(CreateWorker {
            deployment_mode: DeploymentMode::Remote,
            name: name.to_owned(),
            notes: String::new(),
            tags: Vec::new(),
            admin_state,
            node_policy: NodePolicy::default(),
            cost_config_json: None,
        })
        .await?;
    let issued = gateway
        .storage()
        .workers()
        .issue_enrollment_token(&worker.id, 60_000, chrono::Utc::now().timestamp_millis())
        .await?;
    let enrolled = gateway
        .worker_auth()
        .enroll_worker(issued.token.expose_secret(), None)
        .await?;
    Ok((
        worker,
        enrolled.worker_credential.expose_secret().to_owned(),
    ))
}

#[tokio::test]
async fn text_route_bindings_freeze_space_across_replacement_and_inventory_drift()
-> anyhow::Result<()> {
    use serde_json::{Value, json};
    use stravia_worker_contract::{ENGINE_ID_LLAMA_CPP, FEATURE_TEXT_RETRIEVAL};

    stravia_core::test_support::enable_shared_test_cache();
    let tmp = tempfile::tempdir()?;
    let gateway = GatewayBuilder::new(GatewayConfig {
        data_dir: tmp.path().to_path_buf(),
        ..Default::default()
    })
    .worker_control_plane_config(WorkerControlPlaneConfig::default())
    .build()
    .await?;
    let admin_auth = AdminAuth::new(gateway.storage.clone());
    admin_auth.ensure_native_admin().await?;
    let token = admin_auth.login_native().await?.access_token;
    let app = build_http_app(
        gateway.clone(),
        HttpAppConfig {
            admin_auth,
            admin_mode: AdminMode::Desktop,
            admin_entry: AdminEntryPolicy::default(),
            desktop_cors_origins: Vec::new(),
            proxy_cors_origins: Vec::new(),
            serve_embedded_webui: false,
            extensions: Default::default(),
        },
    );
    let server = start_http_server("127.0.0.1:0", app).await?;
    let addr = server.local_addr();
    let (worker, credential) =
        enroll_remote_worker(&gateway, "text-binding", WorkerAdminState::Active).await?;
    let connect = async |runtime: &str, space: &str, negotiate: bool| -> anyhow::Result<_> {
        let (mut ws, _) = ws_connect(addr, &credential).await?;
        let WorkerToPlatformMessage::Hello(mut hello) = sample_hello(runtime, 1) else {
            unreachable!()
        };
        hello.supported_features = if negotiate {
            vec![FEATURE_TEXT_RETRIEVAL.into()]
        } else {
            vec![]
        };
        hello.snapshot.models = [
            ("primary", space, ModelPurposeKind::Embedding),
            ("replica", "space-a", ModelPurposeKind::Embedding),
            ("different", "space-b", ModelPurposeKind::Embedding),
            ("rank", "rank-a", ModelPurposeKind::Rerank),
        ]
        .into_iter()
        .map(|(model, id, purpose)| {
            let rank = purpose == ModelPurposeKind::Rerank;
            WorkerModelSnapshot {
                engine_id: WorkerEngineId::new(ENGINE_ID_LLAMA_CPP),
                model_id: WorkerModelId::new(model),
                install_state: ModelInstallState::Ready,
                capabilities: ModelCapabilityMetadata {
                    supported_purposes: vec![purpose],
                    extra: Some(json!({
                        "space_id": id, "max_input_tokens": 512,
                        "pooling": if rank { "rank" } else { "cls" },
                        "dimensions": (!rank).then_some(2),
                        "score_kind": rank.then_some("logit")
                    })),
                    ..Default::default()
                },
                disk_bytes: 512,
                shared_blob_bytes: None,
                source: None,
            }
        })
        .collect();
        hello.snapshot.available_capabilities =
            vec![WorkerCapability::Embedding, WorkerCapability::Rerank];
        hello.snapshot.capability_slots = hello
            .snapshot
            .available_capabilities
            .iter()
            .map(|capability| CapabilitySlot {
                capability: capability.clone(),
                engine_id: Some(WorkerEngineId::new(ENGINE_ID_LLAMA_CPP)),
                total_slots: 1,
                used_slots: 0,
                available_slots: 1,
                loaded_models: Vec::new(),
            })
            .collect();
        send_ws(&mut ws, &WorkerToPlatformMessage::Hello(hello)).await?;
        assert!(
            matches!(recv_ws(&mut ws).await?, PlatformToWorkerMessage::HelloAck(ack) if matches!(*ack, HelloAck::Accepted { .. }))
        );
        Ok(ws)
    };
    let ws = connect("first", "space-a", true).await?;
    let client = reqwest::Client::builder()
        .no_proxy()
        .timeout(Duration::from_secs(10))
        .build()?;
    let models = format!("http://{addr}/api/v1/models");
    let admin = |request: reqwest::RequestBuilder| {
        request.bearer_auth(&token).header("x-stravia-csrf", "1")
    };
    let target = |model: &str| {
        json!({
            "backend_kind": "worker", "worker_id": worker.id, "engine_id": ENGINE_ID_LLAMA_CPP, "model": model
        })
    };
    let bind =
        |model: &str| admin(client.post(format!("{models}/actions/bind"))).json(&target(model));
    for (model, purpose) in [("primary", "embedding"), ("rank", "rerank")] {
        let response: Value = bind(model).send().await?.error_for_status()?.json().await?;
        assert_eq!(response["data"]["purpose"], purpose);
        assert_eq!(response["data"]["context_window"], 512);
        assert_eq!(
            response["data"]["targets"][0]["route_purposes"],
            json!([purpose])
        );
    }
    let replace = |targets: Value| {
        admin(client.patch(format!("{models}/primary"))).json(&json!({"targets": targets}))
    };
    let providers = format!("http://{addr}/api/v1/providers");
    let provider: Value = admin(client.post(&providers)).json(&json!({
        "name": "cloud", "source": {"type":"custom", "vendor":"custom", "channel":"default",
            "protocol":"openai-compatible", "base_url":"https://example.test/v1"}, "proxy_mode":"none"
    })).send().await?.error_for_status()?.json().await?;
    let provider_id = provider["data"]["id"].as_str().unwrap();
    admin(client.post(format!("{providers}/{provider_id}/models"))).json(&json!({
        "model_id":"cloud", "metadata":{"id":"cloud", "name":"Cloud", "modalities":{"input":["text"], "output":["text"]}}
    })).send().await?.error_for_status()?;
    let cloud = json!({"backend_kind":"provider", "provider_id":provider_id, "model":"cloud"});
    let mut primary = target("primary");
    primary["priority"] = json!(100);
    replace(json!([primary, target("replica")]))
        .send()
        .await?
        .error_for_status()?;
    let mut disabled = target("different");
    disabled["enabled"] = json!(false);
    for (invalid, code) in [
        (json!([target("different")]), "ROUTE_SPACE_MISMATCH"),
        (json!([target("primary"), disabled]), "ROUTE_SPACE_MISMATCH"),
        (json!([target("rank")]), "ROUTE_PURPOSE_MISMATCH"),
        (json!([target("primary"), cloud]), "ROUTE_PURPOSE_MISMATCH"),
    ] {
        let response = replace(invalid).send().await?;
        assert_eq!(response.status(), reqwest::StatusCode::BAD_REQUEST);
        assert_eq!(response.json::<Value>().await?["code"], code);
    }
    let mut next = connect("second", "space-b", true).await?;
    drop(ws);
    let statuses: Value = admin(client.get(format!("{models}/primary/target-statuses")))
        .send()
        .await?
        .error_for_status()?
        .json()
        .await?;
    let statuses = statuses["data"]["items"].as_array().unwrap();
    assert_eq!(statuses.len(), 2);
    for (model, ready) in [("primary", false), ("replica", true)] {
        let status = statuses.iter().find(|s| s["model"] == model).unwrap();
        assert_eq!(status["model_ready"], ready);
    }
    let drift = bind("primary").send().await?;
    assert_eq!(drift.status(), reqwest::StatusCode::BAD_REQUEST);
    assert_eq!(drift.json::<Value>().await?["code"], "ROUTE_SPACE_MISMATCH");
    let key: Value = admin(client.post(format!("http://{addr}/api/v1/api-keys")))
        .json(&json!({"name":"indexer"}))
        .send()
        .await?
        .error_for_status()?
        .json()
        .await?;
    let embed = || {
        client
            .post(format!("http://{addr}/v1/embeddings"))
            .bearer_auth(key["data"]["key"].as_str().unwrap())
            .json(&json!({"model":"primary","input":"query"}))
    };
    // 高优先级主目标已漂移，不应收到任何原文。直接派发同空间副本。
    let serve = async {
        let PlatformToWorkerMessage::TaskSubmit(submit) = recv_ws(&mut next).await? else {
            anyhow::bail!("expected an embedding task");
        };
        assert_eq!(submit.model_id.as_str(), "replica");
        assert!(
            matches!(&submit.payload, TaskPayload::Embedding(input) if input.space_id == "space-a")
        );
        send_ws(&mut next, &WorkerToPlatformMessage::TaskFinished(Box::new(TaskFinished {
            task_id: submit.task_id,
            outcome: TaskOutcome::Succeeded {
                output: TaskResultOutput::Inline {
                    payload: json!({"input_tokens":1,"items":[{"kind":"embedding","index":0,"embedding":[1.0,0.0]}]}),
                    content_type: None,
                },
                usage: TaskUsageMetrics::default(),
            },
        }))).await?;
        anyhow::Ok(())
    };
    let (response, ()) = tokio::try_join!(
        async { anyhow::Ok(embed().send().await?.error_for_status()?) },
        serve
    )?;
    assert_eq!(
        response.json::<Value>().await?["data"][0]["embedding"],
        json!([1.0, 0.0])
    );
    // 仍有可服务副本时也必须允许紧急停用，但停用不能解冻路由空间。
    let toggle = |enabled: bool| {
        admin(client.patch(format!("{models}/primary"))).json(&json!({"is_enabled": enabled}))
    };
    let stopped: Value = toggle(false)
        .send()
        .await?
        .error_for_status()?
        .json()
        .await?;
    assert_eq!(stopped["data"]["is_enabled"], false);
    assert_eq!(stopped["data"]["targets"].as_array().unwrap().len(), 2);
    for change in [toggle(true), replace(json!([target("different")]))] {
        let rejected = change.send().await?;
        assert_eq!(rejected.status(), reqwest::StatusCode::BAD_REQUEST);
        assert_eq!(
            rejected.json::<Value>().await?["code"],
            "ROUTE_SPACE_MISMATCH"
        );
    }
    let repaired: Value = replace(json!([target("replica")]))
        .send()
        .await?
        .error_for_status()?
        .json()
        .await?;
    assert_eq!(repaired["data"]["is_enabled"], false);
    let restarted: Value = toggle(true)
        .send()
        .await?
        .error_for_status()?
        .json()
        .await?;
    assert_eq!(restarted["data"]["is_enabled"], true);
    let legacy = connect("third", "space-a", false).await?;
    drop(next);
    let response = embed().send().await?;
    assert_eq!(response.status(), reqwest::StatusCode::SERVICE_UNAVAILABLE);
    assert_eq!(
        response.json::<Value>().await?["error"]["code"],
        "model_unavailable"
    );
    drop(legacy);
    server.shutdown().await?;
    gateway.shutdown().await;
    Ok(())
}

#[tokio::test]
async fn stream_bridge_single_use_zero_copy_extension_and_security() -> anyhow::Result<()> {
    struct StreamEchoExt {
        seen: Arc<tokio::sync::Mutex<Option<WorkerExtensionStreamInfo>>>,
    }

    #[async_trait]
    impl WorkerExtensionHandler for StreamEchoExt {
        fn namespace(&self) -> &str {
            "ext.stream.v1"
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
            info: WorkerExtensionStreamInfo,
            mut stream: WorkerStream,
        ) -> anyhow::Result<()> {
            *self.seen.lock().await = Some(info);
            while let Some(frame) = stream.source.recv().await? {
                let is_eof = matches!(&frame, WorkerStreamFrame::Text(t) if t == "EXT_EOF");
                stream.sink.send(frame).await?;
                if is_eof {
                    break;
                }
            }
            let _ = stream.sink.close().await;
            Ok(())
        }
    }

    let logs = LogCapture::default();
    let subscriber = tracing_subscriber::registry().with(
        tracing_subscriber::fmt::layer()
            .with_writer(logs.clone())
            .with_ansi(false),
    );
    let _log_guard = tracing::subscriber::set_default(subscriber);

    let ext_seen = Arc::new(tokio::sync::Mutex::new(None));
    let ext_handler = Arc::new(StreamEchoExt {
        seen: Arc::clone(&ext_seen),
    });

    let (gateway, server, _tmp) =
        test_sqlite_gateway_and_server(WorkerControlPlaneConfig::default(), vec![ext_handler])
            .await?;
    let addr = server.local_addr();
    let client = reqwest::Client::builder().no_proxy().build()?;

    let (w1, cred1) =
        enroll_remote_worker(&gateway, "w-stream-1", WorkerAdminState::Active).await?;
    let (_w2, cred2) =
        enroll_remote_worker(&gateway, "w-stream-2", WorkerAdminState::Active).await?;

    // Connect w1 to control plane WS.
    let (mut ctrl_ws, _) = ws_connect(addr, &cred1).await?;
    send_ws(&mut ctrl_ws, &sample_hello("rt-stream-1", 1)).await?;
    assert!(matches!(
        recv_ws(&mut ctrl_ws).await?,
        PlatformToWorkerMessage::HelloAck(ack) if matches!(*ack, HelloAck::Accepted { .. })
    ));

    // Unknown token on WS Upgrade -> 404.
    let unknown_err = ws_connect_path(addr, "/worker/v1/streams/sws_does_not_exist", &cred1)
        .await
        .unwrap_err();
    assert!(matches!(
        unknown_err,
        tungstenite_deflate::Error::Http(r) if r.status() == reqwest::StatusCode::NOT_FOUND
    ));

    // 1. Core TTS stream bridge via WorkerStreamBroker::open_core_stream.
    let broker = gateway.worker_stream_broker().clone();
    let reg = gateway.worker_control_plane().clone();
    let w1_id = w1.id.clone();
    let open_fut = tokio::spawn(async move {
        broker
            .open_core_stream(
                reg.as_ref(),
                &w1_id,
                OpenStreamRequest {
                    stream_id: None,
                    namespace: STREAM_NAMESPACE_CORE_TTS.to_owned(),
                    task_id: Some(TaskId::new("tts-task-1")),
                    params: Some(serde_json::json!({ "codec": "pcm_s16le" })),
                    metadata: Some(serde_json::json!({ "voice": "alloy" })),
                    ttl_ms: None,
                },
                Duration::from_secs(3),
                Duration::from_secs(3),
            )
            .await
    });

    let open_cmd = match recv_ws(&mut ctrl_ws).await? {
        PlatformToWorkerMessage::OpenStream(cmd) => cmd,
        other => panic!("expected OpenStream, got {other:?}"),
    };
    assert_eq!(open_cmd.namespace, STREAM_NAMESPACE_CORE_TTS);
    assert_eq!(open_cmd.expires_in_ms, 30_000);
    assert!(open_cmd.stream_path.starts_with("/worker/v1/streams/sws_"));
    let stream_token = open_cmd
        .stream_path
        .strip_prefix("/worker/v1/streams/")
        .unwrap()
        .to_owned();

    // Send OpenStreamAck back on control plane WS.
    send_ws(
        &mut ctrl_ws,
        &WorkerToPlatformMessage::OpenStreamAck(stravia_worker_contract::OpenStreamAck {
            stream_id: open_cmd.stream_id.clone(),
        }),
    )
    .await?;

    // Query-string credentials MUST be rejected (400) without consuming token.
    let q_resp = client
        .get(format!(
            "http://{addr}{}?token={stream_token}",
            open_cmd.stream_path
        ))
        .header("authorization", format!("Bearer {cred1}"))
        .send()
        .await?;
    assert_eq!(q_resp.status(), reqwest::StatusCode::BAD_REQUEST);

    // Missing Authorization MUST be rejected (401) without consuming token.
    let unauth_resp = client
        .get(format!("http://{addr}{}", open_cmd.stream_path))
        .send()
        .await?;
    assert_eq!(unauth_resp.status(), reqwest::StatusCode::UNAUTHORIZED);

    // Non-WS GET MUST be rejected (400) without consuming token.
    let plain_get_resp = client
        .get(format!("http://{addr}{}", open_cmd.stream_path))
        .header("authorization", format!("Bearer {cred1}"))
        .send()
        .await?;
    assert_eq!(plain_get_resp.status(), reqwest::StatusCode::BAD_REQUEST);

    // Cross-worker attempt with w2 MUST be rejected (403) without consuming token.
    let cross_err = ws_connect_path(addr, &open_cmd.stream_path, &cred2)
        .await
        .unwrap_err();
    assert!(matches!(
        cross_err,
        tungstenite_deflate::Error::Http(r) if r.status() == reqwest::StatusCode::FORBIDDEN
    ));

    // Legitimate worker w1 connects over raw WS -> zero-copy passthrough.
    let (mut data_ws, data_resp) = ws_connect_path(addr, &open_cmd.stream_path, &cred1).await?;
    assert!(
        data_resp
            .headers()
            .get("sec-websocket-extensions")
            .is_none()
    );
    assert!(data_resp.headers().get("content-encoding").is_none());

    let mut opened = open_fut.await??;
    assert_eq!(opened.stream_id, open_cmd.stream_id);
    assert_eq!(opened.binding.namespace, STREAM_NAMESPACE_CORE_TTS);

    // Verify large raw Binary frame + Text control frames roundtrip verbatim without outer headers.
    let big_audio = vec![0xA5u8; 256 * 1024 + 17];
    data_ws
        .send(WsMessage::Text(
            r#"{"type":"stream_meta","codec":"pcm"}"#.into(),
        ))
        .await?;
    data_ws
        .send(WsMessage::Binary(big_audio.clone().into()))
        .await?;
    data_ws
        .send(WsMessage::Text(r#"{"type":"stream_eof"}"#.into()))
        .await?;

    assert_eq!(
        opened.stream.source.recv().await?.unwrap(),
        WorkerStreamFrame::Text(r#"{"type":"stream_meta","codec":"pcm"}"#.to_owned())
    );
    assert_eq!(
        opened.stream.source.recv().await?.unwrap(),
        WorkerStreamFrame::Binary(Bytes::from(big_audio))
    );
    assert_eq!(
        opened.stream.source.recv().await?.unwrap(),
        WorkerStreamFrame::Text(r#"{"type":"stream_eof"}"#.to_owned())
    );

    // Core -> Worker bidirectional zero-copy frame.
    let core_reply = Bytes::from_static(b"RIFF\x04\x00\x00\x00WAVEchunk");
    opened
        .stream
        .sink
        .send(WorkerStreamFrame::Binary(core_reply.clone()))
        .await?;
    opened
        .stream
        .sink
        .send(WorkerStreamFrame::Text("CORE_ACK".to_owned()))
        .await?;
    assert_eq!(
        data_ws.next().await.unwrap()?,
        WsMessage::Binary(core_reply.to_vec().into())
    );
    assert_eq!(
        data_ws.next().await.unwrap()?,
        WsMessage::Text("CORE_ACK".into())
    );
    drop(data_ws);
    drop(opened);

    // Replay of consumed single-use stream token -> 410 Gone.
    let replay_err = ws_connect_path(addr, &open_cmd.stream_path, &cred1)
        .await
        .unwrap_err();
    assert!(matches!(
        replay_err,
        tungstenite_deflate::Error::Http(r) if r.status() == reqwest::StatusCode::GONE
    ));

    // 2. Custom extension namespace handoff + verify permessage-deflate is NEVER negotiated.
    let ext_fut = {
        let broker = gateway.worker_stream_broker().clone();
        let reg = gateway.worker_control_plane().clone();
        let w1_id = w1.id.clone();
        tokio::spawn(async move {
            broker
                .open_extension_stream(
                    reg.as_ref(),
                    &w1_id,
                    OpenStreamRequest {
                        stream_id: None,
                        namespace: "ext.stream.v1".to_owned(),
                        task_id: None,
                        params: None,
                        metadata: Some(serde_json::json!({ "channel": "stereo" })),
                        ttl_ms: None,
                    },
                    Duration::from_secs(3),
                )
                .await
        })
    };
    let ext_cmd = match recv_ws(&mut ctrl_ws).await? {
        PlatformToWorkerMessage::OpenStream(cmd) => cmd,
        other => panic!("expected OpenStream for ext, got {other:?}"),
    };
    send_ws(
        &mut ctrl_ws,
        &WorkerToPlatformMessage::OpenStreamAck(stravia_worker_contract::OpenStreamAck {
            stream_id: ext_cmd.stream_id.clone(),
        }),
    )
    .await?;
    let ext_open = ext_fut.await??;

    // Issue raw HTTP upgrade offering Sec-WebSocket-Extensions: permessage-deflate on a spare token
    // OR check raw TCP handshake response directly on ext_cmd after sending an invalid offer:
    let (mut ext_ws, ext_resp) = ws_connect_path(addr, &ext_open.stream_path, &cred1).await?;
    assert!(ext_resp.headers().get("sec-websocket-extensions").is_none());
    assert!(ext_resp.headers().get("content-encoding").is_none());

    let ext_payload = vec![0x42u8; 4096];
    ext_ws
        .send(WsMessage::Binary(ext_payload.clone().into()))
        .await?;
    ext_ws.send(WsMessage::Text("EXT_EOF".into())).await?;
    assert_eq!(
        ext_ws.next().await.unwrap()?,
        WsMessage::Binary(ext_payload.into())
    );
    assert_eq!(
        ext_ws.next().await.unwrap()?,
        WsMessage::Text("EXT_EOF".into())
    );

    let seen_info = ext_seen.lock().await.clone().expect("extension info");
    assert_eq!(seen_info.namespace, "ext.stream.v1");
    assert_eq!(seen_info.worker_id, w1.id);
    assert_eq!(seen_info.stream_id, ext_cmd.stream_id);
    assert_eq!(seen_info.runtime_id.as_str(), "rt-stream-1");
    assert_eq!(
        seen_info.metadata,
        Some(serde_json::json!({ "channel": "stereo" }))
    );

    // 3. Managed sidecar swb_ token works on /worker/v1/streams/* + expired token returns 410 + permessage-deflate refused.
    let sidecar = gateway
        .storage()
        .workers()
        .get_or_create_managed_sidecar(CreateManagedSidecarWorker::default())
        .await?;
    let sb_token = gateway.sidecar_bootstrap().issue_for_worker(&sidecar.id)?;

    let issued_short = gateway.worker_stream_broker().prepare_core_stream(
        &sidecar.id,
        None,
        OpenStreamRequest {
            stream_id: None,
            namespace: STREAM_NAMESPACE_CORE_TTS.to_owned(),
            task_id: None,
            params: None,
            metadata: None,
            ttl_ms: Some(15),
        },
    )?;
    tokio::time::sleep(Duration::from_millis(30)).await;
    let exp_err = ws_connect_path(
        addr,
        &issued_short.open_stream.stream_path,
        sb_token.expose_secret(),
    )
    .await
    .unwrap_err();
    assert!(matches!(
        exp_err,
        tungstenite_deflate::Error::Http(r) if r.status() == reqwest::StatusCode::GONE
    ));

    // Verify permessage-deflate offer on a valid sidecar stream is NOT accepted in 101 response.
    let deflate_probe = gateway.worker_stream_broker().prepare_core_stream(
        &sidecar.id,
        None,
        OpenStreamRequest {
            stream_id: None,
            namespace: STREAM_NAMESPACE_CORE_TTS.to_owned(),
            task_id: None,
            params: None,
            metadata: None,
            ttl_ms: Some(10_000),
        },
    )?;
    {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let mut tcp = TcpStream::connect(addr).await?;
        let req = format!(
            "GET {} HTTP/1.1\r\nHost: {addr}\r\nAuthorization: Bearer {}\r\nUpgrade: websocket\r\nConnection: Upgrade\r\nSec-WebSocket-Key: dGhlIHNhbXBsZSBub25jZQ==\r\nSec-WebSocket-Version: 13\r\nSec-WebSocket-Extensions: permessage-deflate; client_max_window_bits\r\n\r\n",
            deflate_probe.open_stream.stream_path,
            sb_token.expose_secret()
        );
        tcp.write_all(req.as_bytes()).await?;
        let mut buf = vec![0u8; 2048];
        let n = tcp.read(&mut buf).await?;
        let head = String::from_utf8_lossy(&buf[..n]);
        assert!(head.starts_with("HTTP/1.1 101"), "got: {head}");
        let lower = head.to_ascii_lowercase();
        assert!(!lower.contains("sec-websocket-extensions"));
        assert!(!lower.contains("content-encoding"));
        let _core_rx = deflate_probe.receiver;
    }

    // No plaintext stream tokens in logs.
    let captured = String::from_utf8_lossy(&logs.0.lock().unwrap()).into_owned();
    assert!(!captured.contains(&stream_token));
    assert!(!captured.contains(sb_token.expose_secret()));

    drop(ctrl_ws);
    server.shutdown().await?;
    gateway.shutdown().await;
    Ok(())
}

#[tokio::test]
async fn transfer_download_artifact_ephemeral_range_multiread_and_task_revocation()
-> anyhow::Result<()> {
    let (gateway, server, _tmp) =
        test_sqlite_gateway_and_server(WorkerControlPlaneConfig::default(), Vec::new()).await?;
    let addr = server.local_addr();
    let client = reqwest::Client::builder().no_proxy().build()?;

    let (w1, cred1) = enroll_remote_worker(&gateway, "w-dl-1", WorkerAdminState::Active).await?;
    let (_w2, cred2) = enroll_remote_worker(&gateway, "w-dl-2", WorkerAdminState::Active).await?;

    let owner = Principal::new("dl-owner-key");
    let store = gateway.artifact_store().expect("artifact store");
    let artifact_bytes = b"RIFF\x24\x00\x00\x00WAVEfmt 0123456789ABCDEFGHIJKLMNOPQRSTUVWXYZ";
    let artifact = store
        .ingest(
            &owner,
            "audio/wav",
            None,
            Box::pin(futures::stream::once(async {
                Ok::<_, stravia_runtime_contract::artifact::ArtifactError>(Bytes::from_static(
                    artifact_bytes,
                ))
            })),
            Duration::from_secs(600),
        )
        .await?;

    let eph_bytes = b"EPHEMERAL_STT_AUDIO_PAYLOAD_0123456789abcdefghijklmnopqrstuvwxyz";
    let eph = gateway
        .ephemeral_transfer_store()
        .put_bytes(eph_bytes, 1024 * 1024)
        .await?;

    // Verify ephemeral file is completely isolated from the `artifacts` SQLite table.
    let sqlite = gateway.sqlite_pool().expect("sqlite pool");
    let artifact_count: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM artifacts")
        .fetch_one(sqlite)
        .await?;
    assert_eq!(artifact_count, 1);

    let dl_service = gateway.worker_transfer_service();
    let art_grant = dl_service
        .issue_download_grant(IssueDownloadGrantRequest {
            worker_id: w1.id.clone(),
            task_id: "dl-task-1".to_owned(),
            principal: Some(owner.continuation_key()),
            source: DownloadTransferSource::Artifact {
                artifact_id: artifact.id.as_str().to_owned(),
            },
            expected_sha256: Some(sha256_hex(artifact_bytes)),
            ttl_ms: None,
        })
        .await?;
    assert_eq!(art_grant.grant.method, TransferMethod::Get);
    assert_eq!(art_grant.grant.auth_mode, TransferAuthMode::WorkerBearer);
    assert_eq!(art_grant.grant.expires_in_ms, 900_000);
    assert_eq!(art_grant.grant.max_bytes, Some(artifact_bytes.len() as u64));
    assert!(art_grant.grant.url.starts_with("/worker/v1/transfers/swt_"));

    let eph_grant = dl_service
        .issue_download_grant(IssueDownloadGrantRequest {
            worker_id: w1.id.clone(),
            task_id: "dl-task-1".to_owned(),
            principal: None,
            source: DownloadTransferSource::EphemeralFile {
                ephemeral_key: eph.ephemeral_key.clone(),
            },
            expected_sha256: None,
            ttl_ms: None,
        })
        .await?;
    assert_eq!(
        eph_grant.grant.expected_sha256.as_deref(),
        Some(eph.sha256.as_str())
    );
    assert_eq!(eph_grant.grant.max_bytes, Some(eph_bytes.len() as u64));

    // Full download with Accept-Encoding: gzip, br, deflate -> NO Content-Encoding header!
    let full_art = client
        .get(format!("http://{addr}{}", art_grant.grant.url))
        .header("authorization", format!("Bearer {cred1}"))
        .header("accept-encoding", "gzip, br, deflate")
        .send()
        .await?;
    assert_eq!(full_art.status(), reqwest::StatusCode::OK);
    assert!(full_art.headers().get("content-encoding").is_none());
    assert_eq!(
        full_art
            .headers()
            .get("accept-ranges")
            .and_then(|v| v.to_str().ok()),
        Some("bytes")
    );
    assert_eq!(full_art.bytes().await?.as_ref(), artifact_bytes);

    // Multi-read within 15m TTL succeeds for the same worker.
    let second_read = client
        .get(format!("http://{addr}{}", art_grant.grant.url))
        .header("authorization", format!("Bearer {cred1}"))
        .send()
        .await?;
    assert_eq!(second_read.status(), reqwest::StatusCode::OK);
    assert_eq!(second_read.bytes().await?.as_ref(), artifact_bytes);

    // Ephemeral Range resume: prefix, middle, open-end, suffix, and 416 invalid range.
    let r1 = client
        .get(format!("http://{addr}{}", eph_grant.grant.url))
        .header("authorization", format!("Bearer {cred1}"))
        .header("range", "bytes=0-9")
        .send()
        .await?;
    assert_eq!(r1.status(), reqwest::StatusCode::PARTIAL_CONTENT);
    assert_eq!(
        r1.headers()
            .get("content-range")
            .and_then(|v| v.to_str().ok()),
        Some(format!("bytes 0-9/{}", eph_bytes.len()).as_str())
    );
    assert_eq!(r1.bytes().await?.as_ref(), &eph_bytes[0..10]);

    let r2 = client
        .get(format!("http://{addr}{}", eph_grant.grant.url))
        .header("authorization", format!("Bearer {cred1}"))
        .header("range", "bytes=10-19")
        .send()
        .await?;
    assert_eq!(r2.status(), reqwest::StatusCode::PARTIAL_CONTENT);
    assert_eq!(r2.bytes().await?.as_ref(), &eph_bytes[10..20]);

    let r3 = client
        .get(format!("http://{addr}{}", eph_grant.grant.url))
        .header("authorization", format!("Bearer {cred1}"))
        .header("range", "bytes=20-")
        .send()
        .await?;
    assert_eq!(r3.status(), reqwest::StatusCode::PARTIAL_CONTENT);
    assert_eq!(r3.bytes().await?.as_ref(), &eph_bytes[20..]);

    let r4 = client
        .get(format!("http://{addr}{}", eph_grant.grant.url))
        .header("authorization", format!("Bearer {cred1}"))
        .header("range", "bytes=-6")
        .send()
        .await?;
    assert_eq!(r4.status(), reqwest::StatusCode::PARTIAL_CONTENT);
    assert_eq!(
        r4.bytes().await?.as_ref(),
        &eph_bytes[eph_bytes.len() - 6..]
    );

    let r416 = client
        .get(format!("http://{addr}{}", eph_grant.grant.url))
        .header("authorization", format!("Bearer {cred1}"))
        .header("range", "bytes=99999-")
        .send()
        .await?;
    assert_eq!(r416.status(), reqwest::StatusCode::RANGE_NOT_SATISFIABLE);
    assert_eq!(
        r416.headers()
            .get("content-range")
            .and_then(|v| v.to_str().ok()),
        Some(format!("bytes */{}", eph_bytes.len()).as_str())
    );

    // Security & method guards: query creds -> 400, missing auth -> 401, cross-worker -> 403,
    // unknown -> 404, PUT on download grant -> 405 Allow: GET.
    let q_resp = client
        .get(format!("http://{addr}{}?token=abc", eph_grant.grant.url))
        .header("authorization", format!("Bearer {cred1}"))
        .send()
        .await?;
    assert_eq!(q_resp.status(), reqwest::StatusCode::BAD_REQUEST);

    let unauth = client
        .get(format!("http://{addr}{}", eph_grant.grant.url))
        .send()
        .await?;
    assert_eq!(unauth.status(), reqwest::StatusCode::UNAUTHORIZED);

    let cross = client
        .get(format!("http://{addr}{}", eph_grant.grant.url))
        .header("authorization", format!("Bearer {cred2}"))
        .send()
        .await?;
    assert_eq!(cross.status(), reqwest::StatusCode::FORBIDDEN);

    let unknown = client
        .get(format!("http://{addr}/worker/v1/transfers/swt_unknown"))
        .header("authorization", format!("Bearer {cred1}"))
        .send()
        .await?;
    assert_eq!(unknown.status(), reqwest::StatusCode::NOT_FOUND);

    let wrong_method = client
        .put(format!("http://{addr}{}", eph_grant.grant.url))
        .header("authorization", format!("Bearer {cred1}"))
        .body("data")
        .send()
        .await?;
    assert_eq!(
        wrong_method.status(),
        reqwest::StatusCode::METHOD_NOT_ALLOWED
    );
    assert_eq!(
        wrong_method
            .headers()
            .get("allow")
            .and_then(|v| v.to_str().ok()),
        Some("GET")
    );

    // Terminal task revocation revokes grants immediately AND removes ephemeral backing file.
    let swept = dl_service.revoke_task_grants(&w1.id, "dl-task-1").await?;
    assert_eq!(swept.deleted_count, 2);
    assert!(matches!(
        gateway
            .ephemeral_transfer_store()
            .inspect(&eph.ephemeral_key)
            .await,
        Err(stravia_worker::EphemeralStoreError::NotFound)
    ));
    let revoked_get = client
        .get(format!("http://{addr}{}", art_grant.grant.url))
        .header("authorization", format!("Bearer {cred1}"))
        .send()
        .await?;
    assert_eq!(revoked_get.status(), reqwest::StatusCode::GONE);

    // Background 5-minute short-lived sweep removes expired ephemeral grants and orphan files.
    let eph2 = gateway
        .ephemeral_transfer_store()
        .put_bytes(b"orphan-ephemeral-payload", 1024)
        .await?;
    let eph2_grant = dl_service
        .issue_download_grant(IssueDownloadGrantRequest {
            worker_id: w1.id.clone(),
            task_id: "dl-task-2".to_owned(),
            principal: None,
            source: DownloadTransferSource::EphemeralFile {
                ephemeral_key: eph2.ephemeral_key.clone(),
            },
            expected_sha256: None,
            ttl_ms: Some(1_000),
        })
        .await?;
    let exp_ms = eph2_grant.grant.expires_at_unix_ms.unwrap();
    gateway
        .run_short_lived_worker_sweep_at(exp_ms + 300_001)
        .await?;
    assert!(matches!(
        gateway
            .ephemeral_transfer_store()
            .inspect(&eph2.ephemeral_key)
            .await,
        Err(stravia_worker::EphemeralStoreError::NotFound)
    ));

    server.shutdown().await?;
    gateway.shutdown().await;
    Ok(())
}

#[tokio::test]
async fn transfer_upload_100mib_compression_bypass_magic_retry_and_replay() -> anyhow::Result<()> {
    let logs = LogCapture::default();
    let subscriber = tracing_subscriber::registry().with(
        tracing_subscriber::fmt::layer()
            .with_writer(logs.clone())
            .with_ansi(false),
    );
    let _log_guard = tracing::subscriber::set_default(subscriber);

    let (gateway, server, _tmp) =
        test_sqlite_gateway_and_server(WorkerControlPlaneConfig::default(), Vec::new()).await?;
    let addr = server.local_addr();
    let client = reqwest::Client::builder().no_proxy().build()?;

    let (w1, cred1) = enroll_remote_worker(&gateway, "w-ul-1", WorkerAdminState::Active).await?;
    let owner = Principal::new("ul-owner-key");
    let dl_service = gateway.worker_transfer_service();

    // 1. Compression bypass: send gzipped payload with `Content-Encoding: gzip` -> MUST NOT decompress.
    let gz_grant = dl_service
        .issue_upload_grant(IssueUploadGrantRequest {
            worker_id: w1.id.clone(),
            task_id: "ul-task-gz".to_owned(),
            principal: owner.continuation_key(),
            max_bytes: Some(1024 * 1024),
            allowed_mime_prefixes: vec!["application/gzip".to_owned(), "audio/".to_owned()],
            ttl_ms: None,
        })
        .await?;
    let raw_gz_bytes: Vec<u8> = vec![
        31, 139, 8, 0, 0, 0, 0, 0, 2, 255, 75, 206, 207, 45, 40, 74, 45, 46, 78, 77, 209, 45, 72,
        172, 204, 201, 79, 76, 209, 205, 45, 45, 46, 209, 45, 46, 73, 172, 212, 77, 70, 72, 150,
        165, 22, 37, 37, 150, 100, 230, 2, 0, 0, 109, 112, 12, 48, 0, 0, 0,
    ];

    // Wrong method GET on upload grant -> 405 Allow: PUT.
    let wrong_get = client
        .get(format!("http://{addr}{}", gz_grant.grant.url))
        .header("authorization", format!("Bearer {cred1}"))
        .send()
        .await?;
    assert_eq!(wrong_get.status(), reqwest::StatusCode::METHOD_NOT_ALLOWED);
    assert_eq!(
        wrong_get
            .headers()
            .get("allow")
            .and_then(|v| v.to_str().ok()),
        Some("PUT")
    );

    let gz_resp = client
        .put(format!("http://{addr}{}", gz_grant.grant.url))
        .header("authorization", format!("Bearer {cred1}"))
        .header("content-type", "application/gzip")
        .header("content-encoding", "gzip")
        .body(raw_gz_bytes.clone())
        .send()
        .await?;
    assert_eq!(gz_resp.status(), reqwest::StatusCode::OK);
    assert!(gz_resp.headers().get("content-encoding").is_none());
    let gz_body: TransferUploadResponse = gz_resp.json().await?;
    assert_eq!(gz_body.size_bytes, raw_gz_bytes.len() as u64);
    assert_eq!(gz_body.artifact_sha256, sha256_hex(&raw_gz_bytes));
    assert_eq!(gz_body.mime_type, "application/gzip");
    let parsed_uuid = uuid::Uuid::parse_str(gz_body.upload_receipt.as_str())?;
    assert_eq!(parsed_uuid.get_version_num(), 7);

    // Lookup by upload_receipt confirms atomic consumption + ArtifactStore contains raw gzip bytes.
    let grant_row = gateway
        .storage()
        .workers()
        .get_transfer_grant_by_upload_receipt(gz_body.upload_receipt.as_str())
        .await?
        .expect("consumed grant by receipt");
    assert_eq!(grant_row.status, TransferGrantStatus::Consumed);
    let stored_id = grant_row.result_artifact_id.expect("result_artifact_id");
    let opened = gateway
        .artifact_store()
        .unwrap()
        .open(&owner, &ArtifactId::new(&stored_id))
        .await?;
    let ArtifactSource::LocalPath(stored_path) = &opened.source else {
        panic!("expected local path");
    };
    assert_eq!(tokio::fs::read(stored_path).await?, raw_gz_bytes);
    drop(opened);

    // Replay of consumed upload grant -> 409 Conflict.
    let replay_resp = client
        .put(format!("http://{addr}{}", gz_grant.grant.url))
        .header("authorization", format!("Bearer {cred1}"))
        .header("content-type", "application/gzip")
        .body(raw_gz_bytes)
        .send()
        .await?;
    assert_eq!(replay_resp.status(), reqwest::StatusCode::CONFLICT);

    // 2. Disallowed MIME prefix, forged magic bytes, size limit, and mid-stream abort -> retry succeeds!
    let retry_grant = dl_service
        .issue_upload_grant(IssueUploadGrantRequest {
            worker_id: w1.id.clone(),
            task_id: "ul-task-retry".to_owned(),
            principal: owner.continuation_key(),
            max_bytes: Some(256),
            allowed_mime_prefixes: vec!["audio/".to_owned()],
            ttl_ms: None,
        })
        .await?;

    // Disallowed MIME prefix -> 415.
    let bad_prefix = client
        .put(format!("http://{addr}{}", retry_grant.grant.url))
        .header("authorization", format!("Bearer {cred1}"))
        .header("content-type", "image/png")
        .body(b"\x89PNG\r\n\x1a\nfake".to_vec())
        .send()
        .await?;
    assert_eq!(
        bad_prefix.status(),
        reqwest::StatusCode::UNSUPPORTED_MEDIA_TYPE
    );

    // Forged magic: declares audio/wav but sends PNG header -> 415 (staging cleaned, grant preserved).
    let forged_magic = client
        .put(format!("http://{addr}{}", retry_grant.grant.url))
        .header("authorization", format!("Bearer {cred1}"))
        .header("content-type", "audio/wav")
        .body(b"\x89PNG\r\n\x1a\nnot-a-wav".to_vec())
        .send()
        .await?;
    assert_eq!(
        forged_magic.status(),
        reqwest::StatusCode::UNSUPPORTED_MEDIA_TYPE
    );

    // Content-Length pre-reject > max_bytes -> 413.
    let too_big_cl = client
        .put(format!("http://{addr}{}", retry_grant.grant.url))
        .header("authorization", format!("Bearer {cred1}"))
        .header("content-type", "audio/wav")
        .body(vec![0u8; 300])
        .send()
        .await?;
    assert_eq!(too_big_cl.status(), reqwest::StatusCode::PAYLOAD_TOO_LARGE);

    // Streaming chunked overflow (no Content-Length) -> 413.
    let overflow_stream = futures::stream::iter(vec![
        Ok::<Bytes, io::Error>(Bytes::from_static(b"RIFF\x00\x02\x00\x00WAVE")),
        Ok(Bytes::from(vec![0u8; 300])),
    ]);
    let too_big_stream = client
        .put(format!("http://{addr}{}", retry_grant.grant.url))
        .header("authorization", format!("Bearer {cred1}"))
        .header("content-type", "audio/wav")
        .body(reqwest::Body::wrap_stream(overflow_stream))
        .send()
        .await?;
    assert_eq!(
        too_big_stream.status(),
        reqwest::StatusCode::PAYLOAD_TOO_LARGE
    );

    // Aborted stream mid-transfer -> client drops / stream errors -> staging cleaned & grant STILL Active!
    let abort_stream = futures::stream::iter(vec![
        Ok::<Bytes, io::Error>(Bytes::from_static(b"RIFF\x24\x00\x00\x00WAVE")),
        Err(io::Error::new(io::ErrorKind::BrokenPipe, "worker dropped")),
    ]);
    let aborted = client
        .put(format!("http://{addr}{}", retry_grant.grant.url))
        .header("authorization", format!("Bearer {cred1}"))
        .header("content-type", "audio/wav")
        .body(reqwest::Body::wrap_stream(abort_stream))
        .send()
        .await;
    // Either server returned 400 or reqwest aborted the request on chunk stream error — both leave grant Active.
    if let Ok(resp) = aborted {
        assert_eq!(resp.status(), reqwest::StatusCode::BAD_REQUEST);
    }

    // Staging directory must have zero leftover temp files after all errors/aborts!
    let mut staging_entries =
        tokio::fs::read_dir(gateway.ephemeral_transfer_store().staging_dir()).await?;
    assert!(staging_entries.next_entry().await?.is_none());

    // Retry with the SAME upload token succeeds cleanly!
    let valid_wav = b"RIFF\x24\x00\x00\x00WAVEfmt \x10\x00\x00\x00data";
    let retry_ok = client
        .put(format!("http://{addr}{}", retry_grant.grant.url))
        .header("authorization", format!("Bearer {cred1}"))
        .header("content-type", "audio/wav")
        .body(valid_wav.to_vec())
        .send()
        .await?;
    assert_eq!(retry_ok.status(), reqwest::StatusCode::OK);
    let retry_parsed: TransferUploadResponse = retry_ok.json().await?;
    assert_eq!(retry_parsed.size_bytes, valid_wav.len() as u64);

    // 3. Exact 100 MiB streaming upload succeeds (DefaultBodyLimit disabled), 100 MiB + 1 -> 413!
    let huge_grant = dl_service
        .issue_upload_grant(IssueUploadGrantRequest {
            worker_id: w1.id.clone(),
            task_id: "ul-task-100mib".to_owned(),
            principal: owner.continuation_key(),
            max_bytes: Some(MAX_TRANSFER_OBJECT_BYTES),
            allowed_mime_prefixes: vec!["audio/".to_owned()],
            ttl_ms: None,
        })
        .await?;
    let wav_prefix = Bytes::from_static(b"RIFF\x00\x00\x40\x06WAVEfmt ");
    let one_mib_zeros = Bytes::from(vec![0u8; 1024 * 1024]);
    let mut chunks: Vec<Result<Bytes, io::Error>> = Vec::with_capacity(101);
    chunks.push(Ok(wav_prefix.clone()));
    for _ in 0..99 {
        chunks.push(Ok(one_mib_zeros.clone()));
    }
    chunks.push(Ok(Bytes::from(vec![0u8; 1024 * 1024 - wav_prefix.len()])));
    let exact_100_mib = client
        .put(format!("http://{addr}{}", huge_grant.grant.url))
        .header("authorization", format!("Bearer {cred1}"))
        .header("content-type", "audio/wav")
        .body(reqwest::Body::wrap_stream(futures::stream::iter(chunks)))
        .send()
        .await?;
    assert_eq!(exact_100_mib.status(), reqwest::StatusCode::OK);
    let huge_parsed: TransferUploadResponse = exact_100_mib.json().await?;
    assert_eq!(huge_parsed.size_bytes, MAX_TRANSFER_OBJECT_BYTES);

    let over_grant = dl_service
        .issue_upload_grant(IssueUploadGrantRequest {
            worker_id: w1.id.clone(),
            task_id: "ul-task-over".to_owned(),
            principal: owner.continuation_key(),
            max_bytes: Some(MAX_TRANSFER_OBJECT_BYTES),
            allowed_mime_prefixes: vec!["audio/".to_owned()],
            ttl_ms: None,
        })
        .await?;
    let mut over_chunks: Vec<Result<Bytes, io::Error>> = Vec::with_capacity(102);
    over_chunks.push(Ok(wav_prefix));
    for _ in 0..100 {
        over_chunks.push(Ok(one_mib_zeros.clone()));
    }
    let over_100_mib = client
        .put(format!("http://{addr}{}", over_grant.grant.url))
        .header("authorization", format!("Bearer {cred1}"))
        .header("content-type", "audio/wav")
        .body(reqwest::Body::wrap_stream(futures::stream::iter(
            over_chunks,
        )))
        .send()
        .await?;
    assert_eq!(
        over_100_mib.status(),
        reqwest::StatusCode::PAYLOAD_TOO_LARGE
    );

    // Ensure no plaintext transfer token leaked to tracing logs.
    let captured = String::from_utf8_lossy(&logs.0.lock().unwrap()).into_owned();
    assert!(!captured.contains(gz_grant.raw_token.expose_secret()));
    assert!(!captured.contains(retry_grant.raw_token.expose_secret()));
    assert!(!captured.contains(huge_grant.raw_token.expose_secret()));

    server.shutdown().await?;
    gateway.shutdown().await;
    Ok(())
}

#[tokio::test]
async fn worker_control_ws_closes_promptly_on_request_shutdown() -> anyhow::Result<()> {
    let (gateway, server, _tmp) =
        test_gateway_and_server(WorkerControlPlaneConfig::default(), Vec::new()).await?;
    let addr = server.local_addr();

    let sidecar = gateway
        .storage()
        .workers()
        .get_or_create_managed_sidecar(CreateManagedSidecarWorker::default())
        .await?;
    let sb_token = gateway.sidecar_bootstrap().issue_for_worker(&sidecar.id)?;
    let (mut ws, _) = ws_connect(addr, sb_token.expose_secret()).await?;
    send_ws(&mut ws, &sample_hello("rt-shutdown-ws", 1)).await?;
    assert!(matches!(
        recv_ws(&mut ws).await?,
        PlatformToWorkerMessage::HelloAck(ack) if matches!(*ack, HelloAck::Accepted { .. })
    ));

    server.handle().shutdown();
    gateway.request_shutdown();

    let going_away = tokio::time::timeout(Duration::from_secs(2), recv_ws(&mut ws))
        .await
        .expect("worker control WS must receive ServerGoingAway on request_shutdown")?;
    assert!(matches!(
        going_away,
        PlatformToWorkerMessage::ServerGoingAway(_)
    ));

    tokio::time::timeout(Duration::from_secs(2), async {
        while let Some(frame) = ws.next().await {
            if matches!(frame, Ok(WsMessage::Close(_)) | Err(_)) {
                break;
            }
        }
    })
    .await
    .expect("worker control WS must close promptly on request_shutdown");
    drop(ws);

    tokio::time::timeout(Duration::from_secs(2), server.shutdown())
        .await
        .expect("HTTP server must drain promptly once worker control WS closes")?;

    gateway.shutdown().await;
    Ok(())
}
