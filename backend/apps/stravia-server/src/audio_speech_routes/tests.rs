use std::net::SocketAddr;
use std::sync::Arc;
use std::time::Duration;
use stravia_admin::GatewayAdminExt;

use async_trait::async_trait;
use futures::{SinkExt, StreamExt};
use serde_json::json;
use stravia_admin::identity::AdminAuth;
use stravia_core::audio_speech::{SpeechArtifactRequest, decode_audio_base64, encode_audio_base64};
use stravia_core::config::GatewayConfig;
use stravia_core::db::models::{CreateApiKey, CreateRoute, CreateTarget, RoutePurpose};
use stravia_core::pricing::BillingConfig;
use stravia_core::{Gateway, GatewayBuilder, WorkerControlPlaneConfig};
use stravia_runtime_contract::{CancellationToken, Deadline, Principal};
use stravia_worker::{
    CreateWorker, UpdateWorker, UpdateWorkerModelOperations, WorkerAdmissionPolicy,
    WorkerAdmissionRejection, WorkerAdmissionRequest,
};
use stravia_worker_contract::{
    AudioFormat, CapabilitySlot, DeploymentMode, HardwareSnapshot, Hello, ModelCapabilityMetadata,
    ModelInstallState, ModelPurposeKind, NodePolicy, NodeSnapshot, OpenStreamAck,
    PlatformToWorkerMessage, ProtocolVersion, RuntimeId, RuntimeSnapshot, StorageSnapshot,
    StreamControlMessage, StreamEof, StreamMeta, TaskCancelReason, TaskError, TaskErrorCode,
    TaskFinished, TaskOutcome, TaskPayload, TaskResultOutput, TaskUsageMetrics,
    TransferUploadResponse, WorkerAdminState, WorkerCapability, WorkerEngineId, WorkerModelId,
    WorkerModelSnapshot, WorkerToPlatformMessage, decode_platform_message, encode_worker_message,
};
use tokio::net::TcpStream;
use tokio::sync::oneshot;
use tokio_tungstenite_deflate::WebSocketStream;
use tokio_tungstenite_deflate::tungstenite as tungstenite_deflate;
use tungstenite_deflate::Message as WsMessage;
use tungstenite_deflate::client::IntoClientRequest;

use crate::{AdminEntryPolicy, AdminMode, HttpAppConfig, build_http_app, start_http_server};

/// Minimal valid WAV header + PCM payload (passes `stravia_media::audio::bytes_match_mime("audio/wav", ...)`).
fn valid_wav_bytes() -> Vec<u8> {
    let pcm = [0x11_u8, 0x22, 0x33, 0x44, 0x55, 0x66, 0x77, 0x88];
    let data_len = pcm.len() as u32;
    let riff_len = 36 + data_len;
    let mut out = Vec::with_capacity(44 + pcm.len());
    out.extend_from_slice(b"RIFF");
    out.extend_from_slice(&riff_len.to_le_bytes());
    out.extend_from_slice(b"WAVE");
    out.extend_from_slice(b"fmt ");
    out.extend_from_slice(&16_u32.to_le_bytes()); // PCM chunk size
    out.extend_from_slice(&1_u16.to_le_bytes()); // PCM format
    out.extend_from_slice(&1_u16.to_le_bytes()); // mono
    out.extend_from_slice(&24000_u32.to_le_bytes()); // sample rate
    out.extend_from_slice(&48000_u32.to_le_bytes()); // byte rate
    out.extend_from_slice(&2_u16.to_le_bytes()); // block align
    out.extend_from_slice(&16_u16.to_le_bytes()); // bits per sample
    out.extend_from_slice(b"data");
    out.extend_from_slice(&data_len.to_le_bytes());
    out.extend_from_slice(&pcm);
    out
}

/// Minimal valid MP3 bytes with ID3v2 header (passes `bytes_match_mime("audio/mpeg", ...)`).
fn valid_mp3_bytes() -> Vec<u8> {
    let mut out = b"ID3\x03\x00\x00\x00\x00\x00\x0a".to_vec();
    out.extend_from_slice(&[0xFF, 0xFB, 0x90, 0x00, 0x01, 0x02, 0x03, 0x04, 0x05, 0x06]);
    out
}

/// Test-only admission policy allowing multiple mock workers online concurrently for failover tests.
#[derive(Debug, Default)]
struct MultiWorkerTestAdmissionPolicy;

#[async_trait]
impl WorkerAdmissionPolicy for MultiWorkerTestAdmissionPolicy {
    fn max_online_workers(&self) -> Option<usize> {
        Some(8)
    }

    async fn evaluate_connect(
        &self,
        _req: &WorkerAdmissionRequest,
    ) -> Result<(), WorkerAdmissionRejection> {
        Ok(())
    }
}

async fn start_test_server(
    _use_sqlite: bool,
) -> anyhow::Result<(Gateway, crate::RunningHttpServer, tempfile::TempDir)> {
    start_server_with_tool_wait(false).await
}

async fn start_server_with_tool_wait(
    test_tool_wait_elapsed: bool,
) -> anyhow::Result<(Gateway, crate::RunningHttpServer, tempfile::TempDir)> {
    stravia_core::test_support::enable_shared_test_cache();
    let tmp = tempfile::tempdir()?;
    let gateway = GatewayBuilder::new(GatewayConfig {
        data_dir: tmp.path().to_path_buf(),
        test_tool_wait_elapsed,
        ..Default::default()
    })
    .worker_control_plane_config(WorkerControlPlaneConfig::default())
    .worker_admission_policy(Arc::new(MultiWorkerTestAdmissionPolicy))
    .build()
    .await?;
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

async fn create_active_worker(gateway: &Gateway, name: &str) -> anyhow::Result<(String, String)> {
    let worker = gateway
        .storage
        .workers()
        .create_worker(CreateWorker {
            deployment_mode: DeploymentMode::Remote,
            name: name.to_owned(),
            notes: String::new(),
            tags: Vec::new(),
            admin_state: WorkerAdminState::Pending,
            node_policy: NodePolicy::default(),
            cost_config_json: None,
        })
        .await?;
    let _ = gateway
        .storage
        .workers()
        .update_worker(
            &worker.id,
            UpdateWorker {
                admin_state: Some(WorkerAdminState::Active),
                ..Default::default()
            },
        )
        .await?;
    let token = gateway
        .storage
        .workers()
        .issue_enrollment_token(&worker.id, 60_000, chrono::Utc::now().timestamp_millis())
        .await?;
    let enrolled = gateway
        .worker_auth()
        .enroll_worker(token.token.expose_secret(), None)
        .await?;
    Ok((
        worker.id,
        enrolled.worker_credential.expose_secret().to_owned(),
    ))
}

fn tts_hello(
    runtime_id: &str,
    engine_id: &str,
    model_id: &str,
    caps: ModelCapabilityMetadata,
) -> WorkerToPlatformMessage {
    WorkerToPlatformMessage::Hello(Box::new(Hello {
        protocol_version: ProtocolVersion::CURRENT,
        supported_features: WorkerControlPlaneConfig::default().supported_features,
        worker_software_version: "1.0.0".to_owned(),
        runtime_id: RuntimeId::new(runtime_id),
        snapshot: NodeSnapshot {
            hardware: HardwareSnapshot {
                os: "linux".to_owned(),
                arch: "x86_64".to_owned(),
                hostname: Some("tts-mock-node".to_owned()),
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
                engine_id: WorkerEngineId::new(engine_id),
                model_id: WorkerModelId::new(model_id),
                install_state: ModelInstallState::Ready,
                capabilities: caps,
                disk_bytes: 100 * 1024 * 1024,
                shared_blob_bytes: None,
                source: None,
            }],
            capability_slots: vec![CapabilitySlot {
                capability: WorkerCapability::Tts,
                engine_id: Some(WorkerEngineId::new(engine_id)),
                total_slots: 2,
                used_slots: 0,
                available_slots: 2,
                loaded_models: vec![WorkerModelId::new(model_id)],
            }],
            available_capabilities: vec![WorkerCapability::Tts],
        },
        active_task_ids: Vec::new(),
        completed_unacked_task_ids: Vec::new(),
        active_ext_sessions: Vec::new(),
        active_download_jobs: Vec::new(),
    }))
}

async fn connect_mock_worker(
    addr: SocketAddr,
    bearer: &str,
    hello: WorkerToPlatformMessage,
) -> anyhow::Result<WebSocketStream<TcpStream>> {
    let url = format!("ws://{addr}/worker/v1/ws");
    let mut req = url.into_client_request()?;
    req.headers_mut()
        .insert("authorization", format!("Bearer {bearer}").parse()?);
    let stream = TcpStream::connect(addr).await?;
    let (mut ws, _) = tokio_tungstenite_deflate::client_async(req, stream).await?;

    let frame = encode_worker_message(&hello)?;
    ws.send(WsMessage::Text(frame.into())).await?;

    let ack_frame = tokio::time::timeout(Duration::from_secs(5), ws.next())
        .await?
        .ok_or_else(|| anyhow::anyhow!("ws closed before HelloAck"))??;
    let WsMessage::Text(text) = ack_frame else {
        anyhow::bail!("expected text HelloAck");
    };
    match decode_platform_message(&text)? {
        PlatformToWorkerMessage::HelloAck(_) => Ok(ws),
        other => anyhow::bail!("expected HelloAck, got {other:?}"),
    }
}

async fn connect_worker_data_stream(
    addr: SocketAddr,
    bearer: &str,
    stream_path: &str,
) -> anyhow::Result<WebSocketStream<TcpStream>> {
    let url = format!("ws://{addr}{stream_path}");
    let mut req = url.into_client_request()?;
    req.headers_mut()
        .insert("authorization", format!("Bearer {bearer}").parse()?);
    let stream = TcpStream::connect(addr).await?;
    let (ws, _) = tokio_tungstenite_deflate::client_async(req, stream).await?;
    Ok(ws)
}

async fn create_tts_route(
    gateway: &Gateway,
    route_id: &str,
    targets: Vec<(String, String, String, i32)>,
    billing: Option<BillingConfig>,
) -> anyhow::Result<()> {
    let create_targets = targets
        .into_iter()
        .map(|(worker_id, engine_id, model_id, priority)| CreateTarget {
            provider_id: String::new(),
            worker_id: Some(worker_id),
            worker_engine_id: Some(engine_id),
            model: model_id,
            enabled: true,
            priority: Some(priority),
            first_token_timeout_ms: None,
            target_retry_budget: Some(1),
            target_cooldown_ms: None,
            max_queue_wait_ms: None,
            config_mode: None,
            thinking_level_map: Vec::new(),
        })
        .collect();

    gateway
        .admin()
        .create_model(CreateRoute {
            purpose: RoutePurpose::AudioSpeech,
            model_id: route_id.to_owned(),
            display_name: Some(format!("TTS {route_id}")),
            balance: Some("priority".to_owned()),
            targets: create_targets,
            default_thinking_level: None,
            billing,
        })
        .await?;
    Ok(())
}

async fn create_api_key(
    gateway: &Gateway,
    name: &str,
    spend_limit: Option<&str>,
) -> anyhow::Result<(String, String)> {
    let created = gateway
        .admin()
        .create_api_key(CreateApiKey {
            project_id: None,
            key: None,
            name: name.to_owned(),
            rpm_limit: None,
            spend_limit: spend_limit.map(str::to_owned),
            spend_reset_policy: None,
            expires_at: None,
            history_recall_enabled: false,
            transparent_injection_enabled: false,
        })
        .await?;
    Ok((created.id, created.token))
}

fn default_streaming_caps() -> ModelCapabilityMetadata {
    ModelCapabilityMetadata {
        supported_purposes: vec![ModelPurposeKind::AudioSpeech],
        supports_streaming: true,
        supports_instructions: true,
        supports_speed: true,
        builtin_voices: vec!["af_heart".to_owned(), "af_bella".to_owned()],
        default_voice: Some("af_heart".to_owned()),
        sample_rate_hz: Some(24_000),
        ..Default::default()
    }
}

#[tokio::test]
async fn streaming_audio_pcm_mp3_and_sse_bypass_compression_layer_and_stream_incrementally()
-> anyhow::Result<()> {
    let (gateway, server, _tmp) = start_test_server(false).await?;
    let addr = server.local_addr();
    let (worker_id, worker_cred) = create_active_worker(&gateway, "tts-stream-worker").await?;
    let mut worker_ws = connect_mock_worker(
        addr,
        &worker_cred,
        tts_hello(
            "rt-stream-1",
            "audio_cpp",
            "kokoro-82m",
            default_streaming_caps(),
        ),
    )
    .await?;

    create_tts_route(
        &gateway,
        "tts-stream",
        vec![(worker_id, "audio_cpp".into(), "kokoro-82m".into(), 10)],
        None,
    )
    .await?;
    let (_key_id, api_key) = create_api_key(&gateway, "tts-client", None).await?;

    // Gate so we can prove PCM chunk 1 is delivered to HTTP client BEFORE worker sends chunk 2.
    let (allow_chunk2_tx, allow_chunk2_rx) = oneshot::channel::<()>();
    let allow_chunk2 = Arc::new(tokio::sync::Mutex::new(Some(allow_chunk2_rx)));

    let worker_cred_clone = worker_cred.clone();
    let worker_task = tokio::spawn(async move {
        let mut handled = 0_usize;
        while handled < 3 {
            let Some(Ok(WsMessage::Text(text))) = worker_ws.next().await else {
                break;
            };
            match decode_platform_message(&text).unwrap() {
                PlatformToWorkerMessage::OpenStream(open) => {
                    let ack = encode_worker_message(&WorkerToPlatformMessage::OpenStreamAck(
                        OpenStreamAck {
                            stream_id: open.stream_id.clone(),
                        },
                    ))
                    .unwrap();
                    worker_ws.send(WsMessage::Text(ack.into())).await.unwrap();

                    let mut data_ws =
                        connect_worker_data_stream(addr, &worker_cred_clone, &open.stream_path)
                            .await
                            .unwrap();

                    // Wait for TaskSubmit
                    let Some(Ok(WsMessage::Text(submit_text))) = worker_ws.next().await else {
                        panic!("expected TaskSubmit");
                    };
                    let PlatformToWorkerMessage::TaskSubmit(submit) =
                        decode_platform_message(&submit_text).unwrap()
                    else {
                        panic!("expected TaskSubmit");
                    };

                    let TaskPayload::Tts(tts) = submit.payload else {
                        panic!("expected Tts payload");
                    };

                    let meta =
                        serde_json::to_string(&StreamControlMessage::StreamMeta(StreamMeta {
                            stream_id: open.stream_id.clone(),
                            content_type: tts.response_format.mime_type().to_owned(),
                            format: Some(tts.response_format),
                            sample_rate_hz: Some(24_000),
                            channels: Some(1),
                            bits_per_sample: Some(16),
                            extra: None,
                        }))
                        .unwrap();
                    data_ws.send(WsMessage::Text(meta.into())).await.unwrap();

                    let (c1, c2): (Vec<u8>, Vec<u8>) = match tts.response_format {
                        AudioFormat::Pcm => (vec![1, 2, 3, 4], vec![5, 6, 7, 8]),
                        AudioFormat::Mp3 => {
                            let mp3 = valid_mp3_bytes();
                            (mp3[..10].to_vec(), mp3[10..].to_vec())
                        }
                        other => panic!("unexpected format {other:?}"),
                    };

                    data_ws
                        .send(WsMessage::Binary(c1.clone().into()))
                        .await
                        .unwrap();
                    if handled == 0
                        && let Some(rx) = allow_chunk2.lock().await.take()
                    {
                        let _ = rx.await;
                    }
                    data_ws
                        .send(WsMessage::Binary(c2.clone().into()))
                        .await
                        .unwrap();

                    let total = (c1.len() + c2.len()) as u64;
                    let eof = serde_json::to_string(&StreamControlMessage::StreamEof(StreamEof {
                        stream_id: open.stream_id.clone(),
                        total_bytes: total,
                        audio_duration_ms: Some(1_200),
                        sha256: None,
                    }))
                    .unwrap();
                    data_ws.send(WsMessage::Text(eof.into())).await.unwrap();
                    let _ = data_ws.close(None).await;

                    let finished = encode_worker_message(&WorkerToPlatformMessage::TaskFinished(
                        Box::new(TaskFinished {
                            task_id: submit.task_id,
                            outcome: TaskOutcome::Succeeded {
                                output: TaskResultOutput::Streamed {
                                    stream_id: open.stream_id,
                                    total_bytes: total,
                                },
                                usage: TaskUsageMetrics {
                                    audio_duration_ms: Some(1_200),
                                    ..Default::default()
                                },
                            },
                        }),
                    ))
                    .unwrap();
                    worker_ws
                        .send(WsMessage::Text(finished.into()))
                        .await
                        .unwrap();
                    handled += 1;
                }
                PlatformToWorkerMessage::TaskAck(_) => {}
                other => panic!("unexpected platform message: {other:?}"),
            }
        }
    });

    // Disable automatic decompression in reqwest so we inspect the raw HTTP wire headers!
    let client = reqwest::Client::builder()
        .no_gzip()
        .no_brotli()
        .no_deflate()
        .build()?;

    // 1. PCM streaming (`application/octet-stream`) with Accept-Encoding: gzip, br, deflate
    let mut resp = client
        .post(format!("http://{addr}/v1/audio/speech"))
        .header("authorization", format!("Bearer {api_key}"))
        .header("accept-encoding", "gzip, br, deflate")
        .json(&json!({
            "model": "tts-stream",
            "input": "Hello streaming PCM",
            "voice": "af_heart",
            "response_format": "pcm",
            "stream_format": "audio"
        }))
        .send()
        .await?;
    assert_eq!(resp.status(), 200);
    assert_eq!(
        resp.headers()
            .get("content-type")
            .and_then(|v| v.to_str().ok()),
        Some("application/octet-stream")
    );
    assert!(
        resp.headers().get("content-encoding").is_none(),
        "PCM stream must bypass CompressionLayer (no Content-Encoding)"
    );
    // Incremental check: chunk 1 arrives BEFORE we release chunk 2!
    let first = tokio::time::timeout(Duration::from_secs(5), resp.chunk())
        .await?
        .expect("chunk 1 result")
        .expect("chunk 1 bytes");
    assert_eq!(&first[..], &[1, 2, 3, 4]);
    let _ = allow_chunk2_tx.send(());
    let mut rest = Vec::new();
    while let Some(chunk) = resp.chunk().await? {
        rest.extend_from_slice(&chunk);
    }
    assert_eq!(rest, vec![5, 6, 7, 8]);

    // 2. MP3 streaming (`audio/mpeg`) with Accept-Encoding: gzip, br, deflate
    let resp_mp3 = client
        .post(format!("http://{addr}/v1/audio/speech"))
        .header("authorization", format!("Bearer {api_key}"))
        .header("accept-encoding", "gzip, br, deflate")
        .json(&json!({
            "model": "tts-stream",
            "input": "Hello streaming MP3",
            "voice": "af_heart",
            "response_format": "mp3"
        }))
        .send()
        .await?;
    assert_eq!(resp_mp3.status(), 200);
    assert_eq!(
        resp_mp3
            .headers()
            .get("content-type")
            .and_then(|v| v.to_str().ok()),
        Some("audio/mpeg")
    );
    assert!(
        resp_mp3.headers().get("content-encoding").is_none(),
        "MP3 stream must bypass CompressionLayer"
    );
    assert_eq!(
        resp_mp3.bytes().await?.as_ref(),
        valid_mp3_bytes().as_slice()
    );

    // 3. SSE streaming (`text/event-stream`) with Accept-Encoding: gzip, br, deflate
    let resp_sse = client
        .post(format!("http://{addr}/v1/audio/speech"))
        .header("authorization", format!("Bearer {api_key}"))
        .header("accept-encoding", "gzip, br, deflate")
        .json(&json!({
            "model": "tts-stream",
            "input": "Hello SSE",
            "voice": "af_heart",
            "response_format": "pcm",
            "stream_format": "sse"
        }))
        .send()
        .await?;
    assert_eq!(resp_sse.status(), 200);
    assert_eq!(
        resp_sse
            .headers()
            .get("content-type")
            .and_then(|v| v.to_str().ok()),
        Some("text/event-stream")
    );
    assert!(
        resp_sse.headers().get("content-encoding").is_none(),
        "SSE stream must bypass CompressionLayer"
    );
    let sse_text = resp_sse.text().await?;
    let mut decoded_pcm = Vec::new();
    let mut saw_done = false;
    for block in sse_text.split("\n\n").filter(|b| !b.trim().is_empty()) {
        let mut event_name = "";
        let mut data_str = "";
        for line in block.lines() {
            if let Some(ev) = line.strip_prefix("event: ") {
                event_name = ev;
            } else if let Some(d) = line.strip_prefix("data: ") {
                data_str = d;
            }
        }
        let val: serde_json::Value = serde_json::from_str(data_str)?;
        if event_name == "speech.audio.delta" {
            assert_eq!(val["type"], "speech.audio.delta");
            let raw = decode_audio_base64(val["audio"].as_str().unwrap())?;
            decoded_pcm.extend_from_slice(&raw);
        } else if event_name == "speech.audio.done" {
            assert_eq!(val["type"], "speech.audio.done");
            assert!(val.get("usage").is_none());
            saw_done = true;
        }
    }
    assert_eq!(decoded_pcm, vec![1, 2, 3, 4, 5, 6, 7, 8]);
    assert!(saw_done);

    worker_task.await?;
    server.shutdown().await?;
    Ok(())
}

#[tokio::test]
async fn non_streaming_transfer_delivery_and_pre_output_failover() -> anyhow::Result<()> {
    let (gateway, server, _tmp) = start_test_server(false).await?;
    let addr = server.local_addr();

    let (w1_id, w1_cred) = create_active_worker(&gateway, "tts-worker-1").await?;
    let (w2_id, w2_cred) = create_active_worker(&gateway, "tts-worker-2").await?;

    let mut non_stream_caps = default_streaming_caps();
    non_stream_caps.supports_streaming = false;

    let mut ws1 = connect_mock_worker(
        addr,
        &w1_cred,
        tts_hello("rt-w1", "audio_cpp", "kokoro-82m", non_stream_caps.clone()),
    )
    .await?;
    let mut ws2 = connect_mock_worker(
        addr,
        &w2_cred,
        tts_hello("rt-w2", "audio_cpp", "kokoro-82m", non_stream_caps),
    )
    .await?;

    // Worker 1 has higher priority (10) than Worker 2 (5).
    create_tts_route(
        &gateway,
        "tts-failover",
        vec![
            (w1_id, "audio_cpp".into(), "kokoro-82m".into(), 10),
            (w2_id, "audio_cpp".into(), "kokoro-82m".into(), 5),
        ],
        None,
    )
    .await?;
    let (_key_id, api_key) = create_api_key(&gateway, "failover-client", None).await?;

    // Worker 1 fails with SlotBusy on 1st call, EngineCrashed on 2nd call.
    let w1_task = tokio::spawn(async move {
        let codes = [TaskErrorCode::SlotBusy, TaskErrorCode::EngineCrashed];
        for code in codes {
            while let Some(Ok(WsMessage::Text(text))) = ws1.next().await {
                if let PlatformToWorkerMessage::TaskSubmit(submit) =
                    decode_platform_message(&text).unwrap()
                {
                    let failed = encode_worker_message(&WorkerToPlatformMessage::TaskFinished(
                        Box::new(TaskFinished {
                            task_id: submit.task_id,
                            outcome: TaskOutcome::Failed {
                                error: TaskError::new(code, format!("simulated {code}")),
                            },
                        }),
                    ))
                    .unwrap();
                    ws1.send(WsMessage::Text(failed.into())).await.unwrap();
                    break;
                }
            }
        }
    });

    // Worker 2 uploads valid WAV bytes via `PUT /worker/v1/transfers/{token}` and returns upload_receipt.
    let wav_expected = valid_wav_bytes();
    let wav_for_w2 = wav_expected.clone();
    let w2_cred_clone = w2_cred.clone();
    let w2_task = tokio::spawn(async move {
        let http = reqwest::Client::new();
        let mut completed = 0_usize;
        while completed < 2 {
            let Some(Ok(WsMessage::Text(text))) = ws2.next().await else {
                break;
            };
            if let PlatformToWorkerMessage::TaskSubmit(submit) =
                decode_platform_message(&text).unwrap()
            {
                let grant = submit
                    .transfer_grants
                    .get("output")
                    .expect("non-streaming TTS must include output upload grant");
                let upload_url = format!("http://{addr}{}", grant.url);
                let up_resp = http
                    .put(&upload_url)
                    .header("authorization", format!("Bearer {w2_cred_clone}"))
                    .header("content-type", "audio/wav")
                    .body(wav_for_w2.clone())
                    .send()
                    .await
                    .unwrap();
                assert_eq!(up_resp.status(), 200);
                let receipt: TransferUploadResponse = up_resp.json().await.unwrap();

                let finished = encode_worker_message(&WorkerToPlatformMessage::TaskFinished(
                    Box::new(TaskFinished {
                        task_id: submit.task_id,
                        outcome: TaskOutcome::Succeeded {
                            output: TaskResultOutput::UploadReceipt {
                                upload_receipt: receipt.upload_receipt,
                                content_type: Some("audio/wav".to_owned()),
                                size_bytes: Some(wav_for_w2.len() as u64),
                            },
                            usage: TaskUsageMetrics {
                                audio_duration_ms: Some(1_500),
                                ..Default::default()
                            },
                        },
                    }),
                ))
                .unwrap();
                ws2.send(WsMessage::Text(finished.into())).await.unwrap();
                completed += 1;
            }
        }
    });

    let client = reqwest::Client::new();
    for i in 0..2 {
        let resp = client
            .post(format!("http://{addr}/v1/audio/speech"))
            .header("authorization", format!("Bearer {api_key}"))
            .json(&json!({
                "model": "tts-failover",
                "input": format!("Failover request #{i}"),
                "voice": "af_heart",
                "response_format": "wav"
            }))
            .send()
            .await?;
        assert_eq!(resp.status(), 200);
        assert_eq!(
            resp.headers()
                .get("content-type")
                .and_then(|v| v.to_str().ok()),
            Some("audio/wav")
        );
        assert_eq!(resp.bytes().await?.as_ref(), wav_expected.as_slice());
    }

    w1_task.await?;
    w2_task.await?;
    server.shutdown().await?;
    Ok(())
}

#[tokio::test]
async fn voice_alias_object_form_and_fallback_unknown_voice_matrix() -> anyhow::Result<()> {
    let (gateway, server, _tmp) = start_test_server(false).await?;
    let addr = server.local_addr();
    let (worker_id, worker_cred) = create_active_worker(&gateway, "tts-voice-worker").await?;

    let mut non_stream_caps = default_streaming_caps();
    non_stream_caps.supports_streaming = false;

    let mut ws = connect_mock_worker(
        addr,
        &worker_cred,
        tts_hello("rt-voice", "audio_cpp", "kokoro-82m", non_stream_caps),
    )
    .await?;

    // Configure voice_aliases with fallback_unknown_voice_to_default = false.
    gateway
        .storage
        .workers()
        .update_worker_model_operations(
            &worker_id,
            "audio_cpp",
            "kokoro-82m",
            UpdateWorkerModelOperations {
                defaults_json: Some(json!({
                    "default_voice": "af_heart",
                    "voice_aliases": {
                        "alloy": "af_bella"
                    },
                    "fallback_unknown_voice_to_default": false
                })),
                ..Default::default()
            },
            chrono::Utc::now().timestamp_millis(),
        )
        .await?;

    create_tts_route(
        &gateway,
        "tts-voice",
        vec![(
            worker_id.clone(),
            "audio_cpp".into(),
            "kokoro-82m".into(),
            10,
        )],
        None,
    )
    .await?;
    let (_key_id, api_key) = create_api_key(&gateway, "voice-client", None).await?;

    let recorded_voices = Arc::new(tokio::sync::Mutex::new(Vec::<String>::new()));
    let recorded_clone = recorded_voices.clone();
    let mp3 = valid_mp3_bytes();
    let worker_task = tokio::spawn(async move {
        let mut count = 0_usize;
        while count < 3 {
            let Some(Ok(WsMessage::Text(text))) = ws.next().await else {
                break;
            };
            if let PlatformToWorkerMessage::TaskSubmit(submit) =
                decode_platform_message(&text).unwrap()
            {
                if let TaskPayload::Tts(tts) = submit.payload {
                    recorded_clone.lock().await.push(tts.voice);
                }
                let finished = encode_worker_message(&WorkerToPlatformMessage::TaskFinished(
                    Box::new(TaskFinished {
                        task_id: submit.task_id,
                        outcome: TaskOutcome::Succeeded {
                            output: TaskResultOutput::Inline {
                                payload: json!({
                                    "audio_base64": encode_audio_base64(&mp3),
                                }),
                                content_type: Some("audio/mpeg".to_owned()),
                            },
                            usage: TaskUsageMetrics {
                                audio_duration_ms: Some(500),
                                ..Default::default()
                            },
                        },
                    }),
                ))
                .unwrap();
                ws.send(WsMessage::Text(finished.into())).await.unwrap();
                count += 1;
            }
        }
    });

    let client = reqwest::Client::new();

    // 1. Alias via string `"alloy"` -> resolves to `"af_bella"`.
    let r1 = client
        .post(format!("http://{addr}/v1/audio/speech"))
        .header("authorization", format!("Bearer {api_key}"))
        .json(&json!({
            "model": "tts-voice",
            "input": "Alias string",
            "voice": "alloy"
        }))
        .send()
        .await?;
    assert_eq!(r1.status(), 200);

    // 2. Alias via object `{ "id": "alloy" }` -> resolves to `"af_bella"`.
    let r2 = client
        .post(format!("http://{addr}/v1/audio/speech"))
        .header("authorization", format!("Bearer {api_key}"))
        .json(&json!({
            "model": "tts-voice",
            "input": "Alias object",
            "voice": { "id": "alloy" }
        }))
        .send()
        .await?;
    assert_eq!(r2.status(), 200);

    // 3. Unknown voice with fallback=false -> Strict 400 unsupported_parameter.
    let r3 = client
        .post(format!("http://{addr}/v1/audio/speech"))
        .header("authorization", format!("Bearer {api_key}"))
        .json(&json!({
            "model": "tts-voice",
            "input": "Unknown voice",
            "voice": "shimmer_unknown"
        }))
        .send()
        .await?;
    assert_eq!(r3.status(), 400);
    let err_json: serde_json::Value = r3.json().await?;
    assert_eq!(err_json["error"]["code"], "unsupported_parameter");
    assert_eq!(err_json["error"]["param"], "voice");

    // 4. Enable fallback_unknown_voice_to_default = true -> resolves to `default_voice` ("af_heart").
    gateway
        .storage
        .workers()
        .update_worker_model_operations(
            &worker_id,
            "audio_cpp",
            "kokoro-82m",
            UpdateWorkerModelOperations {
                defaults_json: Some(json!({
                    "default_voice": "af_heart",
                    "voice_aliases": { "alloy": "af_bella" },
                    "fallback_unknown_voice_to_default": true
                })),
                ..Default::default()
            },
            chrono::Utc::now().timestamp_millis(),
        )
        .await?;

    let r4 = client
        .post(format!("http://{addr}/v1/audio/speech"))
        .header("authorization", format!("Bearer {api_key}"))
        .json(&json!({
            "model": "tts-voice",
            "input": "Fallback voice",
            "voice": "shimmer_unknown"
        }))
        .send()
        .await?;
    assert_eq!(r4.status(), 200);

    worker_task.await?;
    assert_eq!(
        recorded_voices.lock().await.as_slice(),
        &["af_bella", "af_bella", "af_heart"]
    );
    server.shutdown().await?;
    Ok(())
}

#[tokio::test]
async fn strict_400_parameter_rejections() -> anyhow::Result<()> {
    let (gateway, server, _tmp) = start_test_server(false).await?;
    let addr = server.local_addr();
    let (worker_id, worker_cred) = create_active_worker(&gateway, "tts-strict-worker").await?;

    let strict_caps = ModelCapabilityMetadata {
        supported_purposes: vec![ModelPurposeKind::AudioSpeech],
        supports_streaming: false,
        supports_instructions: false,
        supports_speed: false,
        builtin_voices: vec!["af_heart".to_owned()],
        default_voice: Some("af_heart".to_owned()),
        ..Default::default()
    };

    let _ws = connect_mock_worker(
        addr,
        &worker_cred,
        tts_hello("rt-strict", "audio_cpp", "kokoro-82m", strict_caps),
    )
    .await?;

    create_tts_route(
        &gateway,
        "tts-strict",
        vec![(worker_id, "audio_cpp".into(), "kokoro-82m".into(), 10)],
        None,
    )
    .await?;

    // Also create a non-audio_speech route (AudioTranscription) to test wrong-purpose rejection.
    let stt_caps = ModelCapabilityMetadata {
        supported_purposes: vec![ModelPurposeKind::AudioTranscription],
        ..Default::default()
    };
    let (stt_worker_id, stt_worker_cred) =
        create_active_worker(&gateway, "stt-only-worker").await?;
    let _stt_ws = connect_mock_worker(
        addr,
        &stt_worker_cred,
        tts_hello("rt-stt", "audio_cpp", "whisper-tiny", stt_caps),
    )
    .await?;
    gateway
        .admin()
        .create_model(CreateRoute {
            purpose: RoutePurpose::AudioTranscription,
            model_id: "chat-only".to_owned(),
            display_name: Some("STT Route".to_owned()),
            balance: None,
            targets: vec![CreateTarget {
                provider_id: String::new(),
                worker_id: Some(stt_worker_id),
                worker_engine_id: Some("audio_cpp".into()),
                model: "whisper-tiny".into(),
                enabled: true,
                priority: Some(10),
                first_token_timeout_ms: None,
                target_retry_budget: None,
                target_cooldown_ms: None,
                max_queue_wait_ms: None,
                config_mode: None,
                thinking_level_map: Vec::new(),
            }],
            default_thinking_level: None,
            billing: None,
        })
        .await?;

    let (_key_id, api_key) = create_api_key(&gateway, "strict-client", None).await?;
    let client = reqwest::Client::new();

    let cases: Vec<(&str, serde_json::Value, &str, &str)> = vec![
        (
            "aac on worker",
            json!({"model": "tts-strict", "input": "hi", "voice": "af_heart", "response_format": "aac"}),
            "unsupported_parameter",
            "response_format",
        ),
        (
            "unsupported instructions",
            json!({"model": "tts-strict", "input": "hi", "voice": "af_heart", "instructions": "whisper"}),
            "unsupported_parameter",
            "instructions",
        ),
        (
            "unsupported speed != 1.0",
            json!({"model": "tts-strict", "input": "hi", "voice": "af_heart", "speed": 1.5}),
            "unsupported_parameter",
            "speed",
        ),
        (
            "sse on non-streaming model",
            json!({"model": "tts-strict", "input": "hi", "voice": "af_heart", "stream_format": "sse"}),
            "unsupported_parameter",
            "stream_format",
        ),
        (
            "wrong route purpose",
            json!({"model": "chat-only", "input": "hi", "voice": "af_heart"}),
            "invalid_request_error",
            "model",
        ),
        (
            "empty input",
            json!({"model": "tts-strict", "input": "", "voice": "af_heart"}),
            "invalid_request_error",
            "input",
        ),
        (
            "input > 4096 unicode chars",
            json!({"model": "tts-strict", "input": "音".repeat(4097), "voice": "af_heart"}),
            "invalid_request_error",
            "input",
        ),
    ];

    for (label, body, expected_code, expected_param) in cases {
        let resp = client
            .post(format!("http://{addr}/v1/audio/speech"))
            .header("authorization", format!("Bearer {api_key}"))
            .json(&body)
            .send()
            .await?;
        assert_eq!(resp.status(), 400, "case '{label}' must return 400");
        let err: serde_json::Value = resp.json().await?;
        assert_eq!(
            err["error"]["code"], expected_code,
            "case '{label}' wrong error.code: {err}"
        );
        assert_eq!(
            err["error"]["param"], expected_param,
            "case '{label}' wrong error.param: {err}"
        );
    }

    server.shutdown().await?;
    Ok(())
}

#[tokio::test]
async fn client_disconnect_triggers_immediate_task_cancel_caller_disconnected() -> anyhow::Result<()>
{
    let (gateway, server, _tmp) = start_test_server(false).await?;
    let addr = server.local_addr();
    let (worker_id, worker_cred) = create_active_worker(&gateway, "tts-cancel-worker").await?;
    let mut worker_ws = connect_mock_worker(
        addr,
        &worker_cred,
        tts_hello(
            "rt-cancel",
            "audio_cpp",
            "kokoro-82m",
            default_streaming_caps(),
        ),
    )
    .await?;

    create_tts_route(
        &gateway,
        "tts-cancel",
        vec![(worker_id, "audio_cpp".into(), "kokoro-82m".into(), 10)],
        None,
    )
    .await?;
    let (_key_id, api_key) = create_api_key(&gateway, "cancel-client", None).await?;

    let (cancel_tx, cancel_rx) = oneshot::channel::<TaskCancelReason>();
    let worker_cred_clone = worker_cred.clone();
    let worker_task = tokio::spawn(async move {
        let mut _held_data_ws = None;
        let mut submitted_task_id = None;
        while let Some(Ok(WsMessage::Text(text))) = worker_ws.next().await {
            match decode_platform_message(&text).unwrap() {
                PlatformToWorkerMessage::OpenStream(open) => {
                    let ack = encode_worker_message(&WorkerToPlatformMessage::OpenStreamAck(
                        OpenStreamAck {
                            stream_id: open.stream_id.clone(),
                        },
                    ))
                    .unwrap();
                    worker_ws.send(WsMessage::Text(ack.into())).await.unwrap();
                    let data_ws =
                        connect_worker_data_stream(addr, &worker_cred_clone, &open.stream_path)
                            .await
                            .unwrap();
                    _held_data_ws = Some(data_ws);
                }
                PlatformToWorkerMessage::TaskSubmit(submit) => {
                    submitted_task_id = Some(submit.task_id);
                    // Send chunk 1 so client output commits, then pause waiting for cancel!
                    if let Some(dws) = &mut _held_data_ws {
                        dws.send(WsMessage::Binary(vec![0xAA; 16].into()))
                            .await
                            .unwrap();
                    }
                }
                PlatformToWorkerMessage::TaskCancel(cancel) => {
                    assert_eq!(Some(cancel.task_id), submitted_task_id);
                    let _ = cancel_tx.send(cancel.reason);
                    break;
                }
                _ => {}
            }
        }
    });

    let client = reqwest::Client::new();
    let mut resp = client
        .post(format!("http://{addr}/v1/audio/speech"))
        .header("authorization", format!("Bearer {api_key}"))
        .json(&json!({
            "model": "tts-cancel",
            "input": "Long speech that client cancels",
            "voice": "af_heart",
            "response_format": "pcm"
        }))
        .send()
        .await?;
    assert_eq!(resp.status(), 200);
    // Read chunk 1, then immediately drop response to simulate client disconnect!
    let first = resp.chunk().await?.expect("first chunk");
    assert_eq!(first.len(), 16);
    drop(resp);

    let cancel_reason = tokio::time::timeout(Duration::from_secs(5), cancel_rx)
        .await
        .expect("worker must receive TaskCancel promptly on disconnect")
        .expect("cancel reason channel");
    assert_eq!(cancel_reason, TaskCancelReason::CallerDisconnected);

    worker_task.await?;
    server.shutdown().await?;
    Ok(())
}

#[tokio::test]
async fn observation_physical_billing_and_spend_limit_closed_loop() -> anyhow::Result<()> {
    // Use real SQLite-backed Gateway to verify end-to-end durable observation,
    // physical billing (`PerMillionCharacters` & `PerAudioMinute`), and `SpendLimit`.
    let (gateway, server, _tmp) = start_test_server(true).await?;
    let addr = server.local_addr();
    let (worker_id, worker_cred) = create_active_worker(&gateway, "tts-billing-worker").await?;

    let mut non_stream_caps = default_streaming_caps();
    non_stream_caps.supports_streaming = false;

    let mut ws = connect_mock_worker(
        addr,
        &worker_cred,
        tts_hello("rt-bill", "audio_cpp", "kokoro-82m", non_stream_caps),
    )
    .await?;

    // Route 1: PerMillionCharacters = $1000 / 1M chars -> 100 chars = $0.10 = 100_000_000 nanos.
    let per_char_billing: BillingConfig = serde_json::from_value(json!({
        "mode": "per_million_characters",
        "amount": "1000",
        "currency": "usd"
    }))?;
    create_tts_route(
        &gateway,
        "tts-per-char",
        vec![(
            worker_id.clone(),
            "audio_cpp".into(),
            "kokoro-82m".into(),
            10,
        )],
        Some(per_char_billing),
    )
    .await?;

    // Route 2: PerAudioMinute = $6.00 / minute -> 30,000 ms (0.5 min) = $3.00 = 3_000_000_000 nanos.
    let per_min_billing: BillingConfig = serde_json::from_value(json!({
        "mode": "per_audio_minute",
        "amount": "6",
        "currency": "usd"
    }))?;
    create_tts_route(
        &gateway,
        "tts-per-min",
        vec![(worker_id, "audio_cpp".into(), "kokoro-82m".into(), 10)],
        Some(per_min_billing),
    )
    .await?;

    // Key 1 has spend_limit $0.05 (50_000_000 nanos): 1st request ($0.10) succeeds, 2nd is blocked!
    let (key1_id, key1_token) = create_api_key(&gateway, "limited-key", Some("0.05")).await?;
    // Key 2 is unlimited for testing PerAudioMinute route.
    let (key2_id, key2_token) = create_api_key(&gateway, "audio-min-key", None).await?;

    let mp3 = valid_mp3_bytes();
    let worker_task = tokio::spawn(async move {
        let durations = [2_500_u64, 30_000_u64];
        for dur in durations {
            while let Some(Ok(WsMessage::Text(text))) = ws.next().await {
                if let PlatformToWorkerMessage::TaskSubmit(submit) =
                    decode_platform_message(&text).unwrap()
                {
                    let finished = encode_worker_message(&WorkerToPlatformMessage::TaskFinished(
                        Box::new(TaskFinished {
                            task_id: submit.task_id,
                            outcome: TaskOutcome::Succeeded {
                                output: TaskResultOutput::Inline {
                                    payload: json!({
                                        "audio_base64": encode_audio_base64(&mp3),
                                    }),
                                    content_type: Some("audio/mpeg".to_owned()),
                                },
                                usage: TaskUsageMetrics {
                                    audio_duration_ms: Some(dur),
                                    ..Default::default()
                                },
                            },
                        }),
                    ))
                    .unwrap();
                    ws.send(WsMessage::Text(finished.into())).await.unwrap();
                    break;
                }
            }
        }
    });

    let client = reqwest::Client::new();

    // 1. Key 1 calls PerMillionCharacters route with 100 Unicode chars.
    let r1 = client
        .post(format!("http://{addr}/v1/audio/speech"))
        .header("authorization", format!("Bearer {key1_token}"))
        .json(&json!({
            "model": "tts-per-char",
            "input": "a".repeat(100),
            "voice": "af_heart"
        }))
        .send()
        .await?;
    assert_eq!(r1.status(), 200);

    // Flush observation so durable target_attempt_observations + api_key_spend are committed.
    gateway.admin().observation_flush().await?;

    let pool = gateway.sqlite_pool().expect("sqlite pool");
    let (backend_kind, input_chars, audio_ms, billing_nanos): (
        String,
        Option<i64>,
        Option<i64>,
        Option<i64>,
    ) = sqlx::query_as(
        "SELECT backend_kind, input_characters, audio_duration_ms, billing_usd_nanos
             FROM target_attempt_observations
             WHERE status = 'completed'
             ORDER BY rowid DESC LIMIT 1",
    )
    .fetch_one(pool)
    .await?;
    assert_eq!(backend_kind, "worker");
    assert_eq!(input_chars, Some(100));
    assert_eq!(audio_ms, Some(2_500));
    assert_eq!(billing_nanos, Some(100_000_000));

    let spend = gateway.storage.money().api_key_spend(&key1_id).await?;
    assert_eq!(spend.spent_usd_unconverted_nanos, 100_000_000);

    // 2. Key 1 second request must now be rejected by SpendLimit (429)!
    let r2 = client
        .post(format!("http://{addr}/v1/audio/speech"))
        .header("authorization", format!("Bearer {key1_token}"))
        .json(&json!({
            "model": "tts-per-char",
            "input": "blocked by spend limit",
            "voice": "af_heart"
        }))
        .send()
        .await?;
    assert_eq!(r2.status(), 429);
    let err2: serde_json::Value = r2.json().await?;
    assert_eq!(err2["error"]["code"], "api_key_spend_limit_reached");

    // 3. Key 2 calls PerAudioMinute route (30,000 ms = 0.5 min * $6 = $3.00 = 3_000_000_000 nanos).
    let r3 = client
        .post(format!("http://{addr}/v1/audio/speech"))
        .header("authorization", format!("Bearer {key2_token}"))
        .json(&json!({
            "model": "tts-per-min",
            "input": "hello minute billing",
            "voice": "af_heart"
        }))
        .send()
        .await?;
    assert_eq!(r3.status(), 200);
    gateway.admin().observation_flush().await?;

    let spend2 = gateway.storage.money().api_key_spend(&key2_id).await?;
    assert_eq!(spend2.spent_usd_unconverted_nanos, 3_000_000_000);

    worker_task.await?;
    server.shutdown().await?;
    Ok(())
}

#[tokio::test]
async fn reusable_execute_speech_to_artifact_for_ticket_09() -> anyhow::Result<()> {
    let (gateway, server, _tmp) = start_test_server(false).await?;
    let addr = server.local_addr();
    let (worker_id, worker_cred) = create_active_worker(&gateway, "tts-artifact-worker").await?;

    let mut non_stream_caps = default_streaming_caps();
    non_stream_caps.supports_streaming = false;

    let mut ws = connect_mock_worker(
        addr,
        &worker_cred,
        tts_hello("rt-art", "audio_cpp", "kokoro-82m", non_stream_caps),
    )
    .await?;

    create_tts_route(
        &gateway,
        "tts-artifact-route",
        vec![(worker_id, "audio_cpp".into(), "kokoro-82m".into(), 10)],
        None,
    )
    .await?;
    let (key_id, _api_key) = create_api_key(&gateway, "artifact-caller", None).await?;
    let principal = Principal::new(key_id);

    let mp3 = valid_mp3_bytes();
    let mp3_len = mp3.len() as u64;
    let cred_clone = worker_cred.clone();
    let worker_task = tokio::spawn(async move {
        let http = reqwest::Client::new();
        while let Some(Ok(WsMessage::Text(text))) = ws.next().await {
            if let PlatformToWorkerMessage::TaskSubmit(submit) =
                decode_platform_message(&text).unwrap()
            {
                let TaskPayload::Tts(tts) = &submit.payload else {
                    panic!("expected Tts");
                };
                assert_eq!(tts.voice, "af_heart");
                assert!(!tts.stream);
                let grant = submit.transfer_grants.get("output").expect("upload grant");
                let up = http
                    .put(format!("http://{addr}{}", grant.url))
                    .header("authorization", format!("Bearer {cred_clone}"))
                    .header("content-type", "audio/mpeg")
                    .body(mp3.clone())
                    .send()
                    .await
                    .unwrap();
                assert_eq!(up.status(), 200);
                let receipt: TransferUploadResponse = up.json().await.unwrap();

                let finished = encode_worker_message(&WorkerToPlatformMessage::TaskFinished(
                    Box::new(TaskFinished {
                        task_id: submit.task_id,
                        outcome: TaskOutcome::Succeeded {
                            output: TaskResultOutput::UploadReceipt {
                                upload_receipt: receipt.upload_receipt,
                                content_type: Some("audio/mpeg".to_owned()),
                                size_bytes: Some(mp3_len),
                            },
                            usage: TaskUsageMetrics {
                                audio_duration_ms: Some(1_234),
                                ..Default::default()
                            },
                        },
                    }),
                ))
                .unwrap();
                ws.send(WsMessage::Text(finished.into())).await.unwrap();
                break;
            }
        }
    });

    let result = gateway
        .audio_speech()
        .execute_speech_to_artifact(
            &principal,
            "tts-artifact-route",
            SpeechArtifactRequest {
                text: "你好世界".to_owned(),
                voice: None, // Omitted -> resolves default_voice ("af_heart")
                instructions: None,
                speed: None,
                format: Some("mp3".to_owned()),
            },
            CancellationToken::new(),
            Deadline::from_now(Duration::from_secs(30)),
        )
        .await?;

    assert_eq!(result.mime_type, "audio/mpeg");
    assert_eq!(result.size_bytes, mp3_len);
    assert_eq!(result.audio_duration_ms, Some(1_234));
    assert_eq!(result.input_characters, 4);
    assert_eq!(result.voice_used, "af_heart");
    assert!(!result.artifact_id.as_str().is_empty());

    worker_task.await?;
    server.shutdown().await?;
    Ok(())
}

#[tokio::test]
async fn media_generation_config_http_roundtrip_and_dynamic_candidates() -> anyhow::Result<()> {
    use axum::body::{Body, to_bytes};
    use axum::http::{Request, StatusCode};
    use tower::ServiceExt;

    let (gateway, server, _tmp) = start_test_server(false).await?;
    let addr = server.local_addr();
    let (worker_id, worker_cred) = create_active_worker(&gateway, "tts-admin-worker").await?;

    let mut ws = connect_mock_worker(
        addr,
        &worker_cred,
        tts_hello(
            "rt-admin",
            "audio_cpp",
            "kokoro-82m",
            default_streaming_caps(),
        ),
    )
    .await?;

    create_tts_route(
        &gateway,
        "tts-admin-route",
        vec![(worker_id, "audio_cpp".into(), "kokoro-82m".into(), 10)],
        None,
    )
    .await?;

    let app = crate::admin_routes::create_unprotected_router(gateway.clone());

    // 1. Initial GET returns grouped { image, speech } config & validation.
    let get_resp = app
        .clone()
        .oneshot(Request::get("/api/v1/media-generation/config").body(Body::empty())?)
        .await?;
    assert_eq!(get_resp.status(), StatusCode::OK);
    let get_json: serde_json::Value =
        serde_json::from_slice(&to_bytes(get_resp.into_body(), usize::MAX).await?)?;
    assert_eq!(get_json["data"]["config"]["image"]["enabled"], false);
    assert_eq!(get_json["data"]["config"]["speech"]["enabled"], false);
    assert!(get_json["data"]["config"].get("enabled").is_none());
    assert_eq!(get_json["data"]["validation"]["image"]["valid"], false);
    assert_eq!(get_json["data"]["validation"]["speech"]["valid"], true);

    // 2. Legacy flat { enabled, image } payload is rejected on PUT.
    let legacy_resp = app
        .clone()
        .oneshot(
            Request::put("/api/v1/media-generation/config")
                .header("content-type", "application/json")
                .body(Body::from(
                    json!({"enabled": true, "image": {"route_id": null}}).to_string(),
                ))?,
        )
        .await?;
    assert!(legacy_resp.status().is_client_error());

    // 3. eligible-routes?kind=speech lists tts-admin-route; ?kind=image does not.
    let speech_routes_resp = app
        .clone()
        .oneshot(
            Request::get("/api/v1/media-generation/eligible-routes?kind=speech")
                .body(Body::empty())?,
        )
        .await?;
    assert_eq!(speech_routes_resp.status(), StatusCode::OK);
    let speech_routes_json: serde_json::Value =
        serde_json::from_slice(&to_bytes(speech_routes_resp.into_body(), usize::MAX).await?)?;
    assert!(
        speech_routes_json["data"]
            .as_array()
            .unwrap()
            .iter()
            .any(|r| r["id"] == "tts-admin-route")
    );

    let image_routes_resp = app
        .clone()
        .oneshot(
            Request::get("/api/v1/media-generation/eligible-routes?kind=image")
                .body(Body::empty())?,
        )
        .await?;
    assert_eq!(image_routes_resp.status(), StatusCode::OK);
    let image_routes_json: serde_json::Value =
        serde_json::from_slice(&to_bytes(image_routes_resp.into_body(), usize::MAX).await?)?;
    assert!(
        image_routes_json["data"]
            .as_array()
            .unwrap()
            .iter()
            .all(|r| r["id"] != "tts-admin-route")
    );

    // Persisted Route bindings are not part of the enabled-only write contract.
    let bad_image_resp = app
        .clone()
        .oneshot(
            Request::put("/api/v1/media-generation/config")
                .header("content-type", "application/json")
                .body(Body::from(
                    json!({"image":{"enabled":true,"route_id":"tts-admin-route"}}).to_string(),
                ))?,
        )
        .await?;
    assert!(bad_image_resp.status().is_client_error());

    // 5. PUT valid speech-only config round-trips cleanly.
    let put_resp = app
        .clone()
        .oneshot(
            Request::put("/api/v1/media-generation/config")
                .header("content-type", "application/json")
                .body(Body::from(
                    json!({
                        "image": {"enabled": false},
                        "speech": {"enabled": true}
                    })
                    .to_string(),
                ))?,
        )
        .await?;
    assert_eq!(put_resp.status(), StatusCode::OK);
    let put_json: serde_json::Value =
        serde_json::from_slice(&to_bytes(put_resp.into_body(), usize::MAX).await?)?;
    assert_eq!(put_json["data"]["config"]["speech"]["enabled"], true);
    assert!(
        put_json["data"]["config"]["speech"]
            .get("route_id")
            .is_none()
    );
    assert_eq!(put_json["data"]["validation"]["speech"]["valid"], true);
    assert_eq!(put_json["data"]["validation"]["image"]["valid"], false);

    // Enabled generation does not retain a deletion reference to the Route.
    let delete_ok = app
        .clone()
        .oneshot(Request::delete("/api/v1/models/tts-admin-route").body(Body::empty())?)
        .await?;
    assert_eq!(delete_ok.status(), StatusCode::OK);
    let get_resp = app
        .oneshot(Request::get("/api/v1/media-generation/config").body(Body::empty())?)
        .await?;
    let get_json: serde_json::Value =
        serde_json::from_slice(&to_bytes(get_resp.into_body(), usize::MAX).await?)?;
    assert_eq!(get_json["data"]["config"]["speech"]["enabled"], true);
    assert_eq!(
        get_json["data"]["validation"]["speech"]["code"],
        "media_generation_no_eligible_routes"
    );

    let _ = ws.close(None).await;
    server.shutdown().await?;
    Ok(())
}

#[tokio::test]
async fn stravia_generate_speech_e2e_with_mock_worker_artifact_billing_and_schema()
-> anyhow::Result<()> {
    speech_generation(false).await
}

#[tokio::test]
async fn stravia_generate_speech_cli_handoff_rechecks_access_without_rebilling()
-> anyhow::Result<()> {
    speech_generation(true).await
}

async fn speech_generation(cli_handoff: bool) -> anyhow::Result<()> {
    use stravia_core::media_generation::{
        ImageGenerationConfig, MediaGenerationConfig, SpeechGenerationConfig,
    };

    let (gateway, server, _tmp) = start_server_with_tool_wait(cli_handoff).await?;
    let addr = server.local_addr();
    let (worker_id, worker_cred) = create_active_worker(&gateway, "tts-tool-worker").await?;

    let mut non_stream_caps = default_streaming_caps();
    non_stream_caps.supports_streaming = false;

    let ws = connect_mock_worker(
        addr,
        &worker_cred,
        tts_hello("rt-tool", "audio_cpp", "kokoro-82m", non_stream_caps),
    )
    .await?;

    let billing: BillingConfig = serde_json::from_value(json!({
        "mode": "per_million_characters",
        "amount": "15",
        "currency": "usd"
    }))?;
    create_tts_route(
        &gateway,
        "tts-tool-route",
        vec![(worker_id, "audio_cpp".into(), "kokoro-82m".into(), 10)],
        Some(billing),
    )
    .await?;

    // Configure client_base_url so download_url can be issued and fetched.
    gateway
        .admin()
        .set_setting(
            "artifact_settings",
            &json!({"client_base_url": format!("http://{addr}")}).to_string(),
        )
        .await?;

    let api_key = gateway
        .admin()
        .create_api_key(CreateApiKey {
            project_id: None,
            key: None,
            name: "speech-tool-caller".into(),
            rpm_limit: None,
            spend_limit: None,
            spend_reset_policy: None,
            expires_at: None,
            history_recall_enabled: false,
            transparent_injection_enabled: true,
        })
        .await?;
    let mp3 = valid_mp3_bytes();
    let mp3_len = mp3.len() as u64;
    let (release, worker_release) = oneshot::channel();
    let worker_task = tokio::spawn(speech_tool_worker(
        ws,
        addr,
        worker_cred,
        mp3.clone(),
        cli_handoff.then_some(worker_release),
    ));
    if cli_handoff {
        cli_speech_handoff(&gateway, api_key.id, release, &mp3).await?;
        worker_task.await?;
        server.shutdown().await?;
        return Ok(());
    }
    let principal = Principal::new(api_key.id.clone());
    let tool_ctx = stravia_core::public_tools::ToolContext::new(api_key.id.clone());

    // 1. Neither enabled -> StraviaGenerate is NOT available via the public tool registry.
    let public_tool = gateway
        .public_tool_registry()
        .internal_tools()
        .into_iter()
        .find(|t| t.name() == "StraviaGenerate")
        .expect("StraviaGenerate registered in the public tool registry");
    assert!(!public_tool.available(&tool_ctx).await?);

    // 2. Enable speech only -> StraviaGenerate is available with speech-only dynamic schema.
    let saved = gateway
        .admin()
        .update_media_generation_config(MediaGenerationConfig {
            image: ImageGenerationConfig { enabled: false },
            speech: SpeechGenerationConfig { enabled: true },
        })
        .await?;
    assert!(saved.validation.speech.valid);
    assert!(public_tool.available(&tool_ctx).await?);
    let schema = public_tool.input_schema_for(&tool_ctx).await;
    assert_eq!(schema["properties"]["type"]["enum"], json!(["speech"]));
    assert_eq!(
        schema["properties"]["model"]["enum"],
        json!(["tts-tool-route"])
    );
    assert!(schema["properties"]["input"]["properties"]["text"].is_object());
    assert!(schema["properties"]["input"]["properties"]["prompt"].is_null());

    // 3. Reject pcm & aac & disabled image subtype before hitting Worker.
    let pcm_out = public_tool
        .call(
            json!({"type": "speech", "model": "tts-tool-route", "input": {"text": "hello", "format": "pcm"}}),
            &tool_ctx,
        )
        .await?;
    assert!(pcm_out.is_error);
    assert_eq!(
        pcm_out.structured_content["error"]["code"],
        "unsupported_parameter"
    );

    let aac_out = public_tool
        .call(
            json!({"type": "speech", "model": "tts-tool-route", "input": {"text": "hello", "format": "aac"}}),
            &tool_ctx,
        )
        .await?;
    assert!(aac_out.is_error);
    assert_eq!(
        aac_out.structured_content["error"]["code"],
        "unsupported_parameter"
    );

    let img_out = public_tool
        .call(
            json!({"type": "image", "model": "tts-tool-route", "input": {"prompt": "a blue cat"}}),
            &tool_ctx,
        )
        .await?;
    assert!(img_out.is_error);
    assert_eq!(
        img_out.structured_content["error"]["code"],
        "media_generation_disabled"
    );

    // An enabled type with no candidates is omitted independently of the other type.
    let saved = gateway
        .admin()
        .update_media_generation_config(MediaGenerationConfig {
            image: ImageGenerationConfig { enabled: true },
            speech: SpeechGenerationConfig { enabled: true },
        })
        .await?;
    assert!(!saved.validation.image.valid);
    assert!(saved.validation.speech.valid);
    let metadata = public_tool.resolve_metadata(&tool_ctx).await?;
    assert_eq!(
        metadata.input_schema["properties"]["type"]["enum"],
        json!(["speech"])
    );
    assert_eq!(
        metadata.input_schema["properties"]["model"]["enum"],
        json!(["tts-tool-route"])
    );
    assert!(
        metadata
            .description
            .as_ref()
            .unwrap()
            .contains("tts-tool-route")
    );
    assert!(
        !metadata
            .description
            .as_ref()
            .unwrap()
            .contains("Available image Route IDs")
    );
    let mismatch = public_tool.call(json!({"type":"image","model":"tts-tool-route","input":{"prompt":"no speech as image"}}), &tool_ctx).await?;
    assert_eq!(
        mismatch.structured_content["error"]["code"],
        "media_generation_route_purpose_mismatch"
    );
    let internal_id = gateway.admin().get_model("tts-tool-route").await?.id;
    for model in [internal_id.as_str(), "TTS-TOOL-ROUTE"] {
        let rejected = public_tool
            .call(
                json!({"type":"speech","model":model,"input":{"text":"must not send"}}),
                &tool_ctx,
            )
            .await?;
        assert_eq!(
            rejected.structured_content["error"]["code"],
            "media_generation_route_missing"
        );
    }

    async fn speech_tool_worker(
        mut ws: WebSocketStream<TcpStream>,
        addr: SocketAddr,
        worker_cred: String,
        mp3: Vec<u8>,
        release: Option<oneshot::Receiver<()>>,
    ) {
        let mp3_len = mp3.len() as u64;
        let http = reqwest::Client::new();
        while let Some(Ok(WsMessage::Text(text))) = ws.next().await {
            if let PlatformToWorkerMessage::TaskSubmit(submit) =
                decode_platform_message(&text).unwrap()
            {
                let TaskPayload::Tts(tts) = &submit.payload else {
                    panic!("expected Tts");
                };
                assert_eq!(submit.model_id.as_str(), "kokoro-82m");
                assert_eq!(tts.response_format, AudioFormat::Mp3);
                if let Some(release) = release {
                    assert_eq!(tts.voice, "af_bella");
                    assert_eq!(tts.text, "朗读测试");
                    assert_eq!(tts.instructions.as_deref(), Some("quietly"));
                    assert_eq!(tts.speed, Some(1.25));
                    release.await.unwrap();
                } else {
                    assert_eq!(tts.voice, "af_heart");
                    assert_eq!(tts.text, "你好世界");
                }
                let grant = submit.transfer_grants.get("output").expect("upload grant");
                let up = http
                    .put(format!("http://{addr}{}", grant.url))
                    .header("authorization", format!("Bearer {worker_cred}"))
                    .header("content-type", "audio/mpeg")
                    .body(mp3)
                    .send()
                    .await
                    .unwrap();
                assert_eq!(up.status(), 200);
                let receipt: TransferUploadResponse = up.json().await.unwrap();

                let finished = encode_worker_message(&WorkerToPlatformMessage::TaskFinished(
                    Box::new(TaskFinished {
                        task_id: submit.task_id,
                        outcome: TaskOutcome::Succeeded {
                            output: TaskResultOutput::UploadReceipt {
                                upload_receipt: receipt.upload_receipt,
                                content_type: Some("audio/mpeg".to_owned()),
                                size_bytes: Some(mp3_len),
                            },
                            usage: TaskUsageMetrics {
                                audio_duration_ms: Some(1_234),
                                ..Default::default()
                            },
                        },
                    }),
                ))
                .unwrap();
                ws.send(WsMessage::Text(finished.into())).await.unwrap();
                return;
            }
        }
        panic!("worker disconnected before speech generation");
    }

    let ok_out = public_tool
        .call(
            json!({"type": "speech", "model": "tts-tool-route", "input": {"text": "你好世界", "format": "mp3"}}),
            &tool_ctx,
        )
        .await?;
    assert!(
        !ok_out.is_error,
        "unexpected error: {:?}",
        ok_out.structured_content
    );
    let body = &ok_out.structured_content;
    let path = body["path"].as_str().expect("artifact path");
    assert!(path.starts_with("stravia://artifacts/"));
    assert_eq!(body["mime_type"], "audio/mpeg");
    assert_eq!(body["size"], mp3_len);
    assert_eq!(body["media"]["duration_ms"], 1_234);
    assert_eq!(body["voice_used"], "af_heart");
    assert!(body.get("expires_at").is_none());
    let download_url = body["download_url"].as_str().expect("download_url");
    assert!(download_url.starts_with(&format!("http://{addr}/v1/artifacts/downloads/")));

    // Verify download_url delivers exact MP3 bytes.
    let downloaded = reqwest::Client::new()
        .get(download_url)
        .send()
        .await?
        .bytes()
        .await?;
    assert_eq!(downloaded.as_ref(), mp3.as_slice());

    // Verify ArtifactStore ownership for Principal.
    let artifact_id = stravia_runtime_contract::artifact::ArtifactId::from_reference(path)?;
    let meta = gateway
        .artifact_store()
        .expect("artifact store")
        .inspect_metadata(&principal, &artifact_id)
        .await?
        .expect("artifact metadata");
    assert_eq!(meta.mime_type, "audio/mpeg");
    assert_eq!(meta.size, mp3_len);
    worker_task.await?;
    server.shutdown().await?;
    Ok(())
}

async fn cli_speech_handoff(
    gateway: &Gateway,
    key_id: String,
    release: oneshot::Sender<()>,
    mp3: &[u8],
) -> anyhow::Result<()> {
    use stravia_core::media_generation::{
        ImageGenerationConfig, MediaGenerationConfig, SpeechGenerationConfig,
    };
    use stravia_core::public_tools::ToolContext;
    gateway
        .admin()
        .update_media_generation_config(MediaGenerationConfig {
            image: ImageGenerationConfig { enabled: true },
            speech: SpeechGenerationConfig { enabled: true },
        })
        .await?;
    let auth = AdminAuth::new(gateway.storage.clone());
    auth.ensure_native_admin().await?;
    let native = auth.login_native().await?;
    let state = crate::http_auth::AdminHttpState::single_admin(auth, AdminMode::Desktop);
    let user = state
        .auth_provider
        .authenticate(&native.access_token)
        .await?;
    let context = ToolContext::cli(user.user_id.clone(), "default".into());
    let tools = gateway.authorize_tools(context, "unified").await.unwrap();
    let descriptor = tools
        .list()
        .await?
        .into_iter()
        .find(|t| t.exposed_name == "StraviaGenerate")
        .expect("CLI speech tool");
    let props = &descriptor.input_schema["properties"];
    assert_eq!(props["type"]["enum"], json!(["speech"]));
    assert_eq!(props["model"]["enum"], json!(["tts-tool-route"]));
    assert!(props["input"]["properties"]["reference_images"].is_null());
    let generate = tools.call(
        "StraviaGenerate",
        json!({"type":"speech", "model":"tts-tool-route", "input":{
            "text":"朗读测试", "voice":"af_bella", "instructions":"quietly", "speed":1.25, "format":"mp3"
        }}),
        Default::default(),
    );
    let task = generate.await?.structured_content;
    assert!(matches!(
        task["status"].as_str(),
        Some("pending" | "running")
    ));
    let query = json!({"path":task["path"],"body":{"wait":30}});
    release.send(()).unwrap();
    let output = tools
        .call("StraviaRead", query.clone(), Default::default())
        .await?;
    assert_eq!(output.structured_content["status"], "completed");
    let audio = &output.structured_content["result"];
    assert_eq!(audio["voice_used"], "af_bella");
    assert_eq!(audio["media"]["duration_ms"], 1_234);
    assert_eq!(audio["size"], mp3.len());
    assert_eq!(audio["mime_type"], "audio/mpeg");
    let cli_path = audio["path"].as_str().unwrap();
    assert!(cli_path.starts_with("stravia://artifacts/"));
    assert_eq!(
        reqwest::get(audio["download_url"].as_str().unwrap())
            .await?
            .bytes()
            .await?,
        mp3
    );
    for other in [
        ToolContext::new(key_id),
        ToolContext::cli("other-user".into(), "default".into()),
    ] {
        let other = gateway.authorize_tools(other, "unified").await.unwrap();
        let denied = other
            .call("StraviaRead", query.clone(), Default::default())
            .await?;
        assert!(denied.is_error && denied.structured_content.get("result").is_none());
        let download = other
            .call(
                "StraviaRead",
                json!({"path":format!("{cli_path}:download")}),
                Default::default(),
            )
            .await?;
        // 同步窗口已耗尽；独立的下载授权请求也可能先交付任务引用。
        if !download.is_error {
            let lookup = json!({"path":download.structured_content["path"],"body":{"wait":30}});
            let terminal = other
                .call("StraviaRead", lookup, Default::default())
                .await?;
            assert_eq!(terminal.structured_content["status"], "failed");
            assert!(terminal.structured_content.get("result").is_none());
        }
        assert!(download.structured_content.get("download_url").is_none());
    }
    gateway
        .admin()
        .update_media_generation_config(MediaGenerationConfig {
            image: ImageGenerationConfig { enabled: true },
            speech: SpeechGenerationConfig { enabled: false },
        })
        .await?;
    let revoked = tools
        .call("StraviaRead", query, Default::default())
        .await
        .unwrap_err();
    assert_eq!(revoked.code, "authorization_failed");
    gateway.admin().observation_flush().await?;
    let usage = gateway
        .admin()
        .user_spend(&user, state.authorizer.as_ref(), None)
        .await?;
    assert_eq!(usage["spend"]["spent"], "0.00006");
    Ok(())
}
