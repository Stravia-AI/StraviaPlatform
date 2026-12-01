use std::io;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Duration;

use async_trait::async_trait;
use futures::{SinkExt, StreamExt};
use stravia_core::admin::identity::AdminAuth;
use stravia_core::config::GatewayConfig;
use stravia_core::storage::MemoryStorage;
use stravia_core::worker::{CreateManagedSidecarWorker, CreateWorker, UpdateWorker};
use stravia_core::{
    Gateway, GatewayBuilder, WorkerControlPlaneConfig, WorkerExtensionContext,
    WorkerExtensionHandler, WorkerExtensionStreamInfo, WorkerRuntimeConnectionState, WorkerStream,
};
use stravia_worker_contract::{
    CapabilitySlot, CredentialRotated, DeploymentMode, EnrollRequest, EnrollResponse, ExtEvent,
    ExtOutcome, ExtRequest, ExtResponse, HardwareSnapshot, Hello, HelloAck, HelloRejectCode,
    MAX_CONTROL_FRAME_BYTES, ModelCapabilityMetadata, ModelInstallState, ModelPurposeKind,
    NodePolicy, NodeSnapshot, PlatformToWorkerMessage, ProtocolVersion, RequestId, RuntimeId,
    RuntimeSnapshot, StorageSnapshot, TaskErrorCode, TaskFinished, TaskId, TaskOutcome,
    TaskPayload, TaskResultOutput, TaskSubmit, TaskUsageMetrics, TtsTaskPayload, WorkerAdminState,
    WorkerCapability, WorkerEngineId, WorkerModelId, WorkerModelSnapshot, WorkerToPlatformMessage,
    decode_platform_message, encode_worker_message,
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
            .worker_connection_registry()
            .online_worker_ids()
            .await,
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
        .worker_connection_registry()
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
    let reg = gateway.worker_connection_registry();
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
    let h_ack = reg.submit_task(&w.id, submit("it-t-ack")).await?;
    assert!(matches!(
        recv_ws(&mut ws).await?,
        PlatformToWorkerMessage::TaskSubmit(_)
    ));
    drop(ws);
    for _ in 0..40 {
        if reg
            .worker_runtime_state(&w.id)
            .await
            .is_some_and(|s| s.connection_state == WorkerRuntimeConnectionState::ReconnectingGrace)
        {
            break;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    assert_eq!(
        reg.worker_runtime_state(&w.id)
            .await
            .unwrap()
            .connection_state,
        WorkerRuntimeConnectionState::ReconnectingGrace
    );

    let (mut ws2, _) = ws_connect(addr, &cred2).await?;
    let mut h_re = match sample_hello("rt-full-1", 1) {
        WorkerToPlatformMessage::Hello(h) => *h,
        _ => unreachable!(),
    };
    h_re.completed_unacked_task_ids
        .push(TaskId::new("it-t-ack"));
    send_ws(&mut ws2, &WorkerToPlatformMessage::Hello(Box::new(h_re))).await?;
    match recv_ws(&mut ws2).await? {
        PlatformToWorkerMessage::HelloAck(ack) => match *ack {
            HelloAck::Accepted { reconcile, .. } => {
                assert_eq!(
                    reconcile.resend_completed_task_ids,
                    vec![TaskId::new("it-t-ack")]
                );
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
