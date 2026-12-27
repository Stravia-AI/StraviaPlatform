use std::net::SocketAddr;
use std::time::Duration;
use stravia_admin::GatewayAdminExt;

use bytes::Bytes;
use futures::{SinkExt, StreamExt};
use serde_json::json;
use stravia_admin::identity::AdminAuth;
use stravia_core::audio_transcription::{
    AudioTranscriptionFormFields, HiddenTranscriptionRequest, MAX_AUDIO_TRANSCRIPTION_BYTES,
    transcribe_artifact_hidden,
};
use stravia_core::config::GatewayConfig;
use stravia_core::db::models::{CreateApiKey, CreateRoute, CreateTarget, RoutePurpose};
use stravia_core::pricing::{BillingConfig, CurrencyKind};
use stravia_core::{Gateway, GatewayBuilder, WorkerControlPlaneConfig};
use stravia_runtime_contract::artifact::ArtifactByteStream;
use stravia_runtime_contract::{CancellationToken, Deadline, Principal};
use stravia_worker::CreateWorker;
use stravia_worker_contract::{
    CapabilitySlot, DeploymentMode, HardwareSnapshot, Hello, ModelCapabilityMetadata,
    ModelInstallState, ModelPurposeKind, NodePolicy, NodeSnapshot, PlatformToWorkerMessage,
    ProtocolVersion, RuntimeId, RuntimeSnapshot, StorageSnapshot, SttResponseFormat,
    TaskCancelReason, TaskFinished, TaskOutcome, TaskPayload, TaskProgress, TaskProgressStage,
    TaskResultOutput, TaskSubmit, TaskUsageMetrics, TranscriptStreamEvent, TransferUploadResponse,
    WorkerAdminState, WorkerCapability, WorkerEngineId, WorkerModelId, WorkerModelSnapshot,
    WorkerToPlatformMessage, decode_platform_message, encode_worker_message,
};
use tokio::net::TcpStream;
use tokio_tungstenite_deflate::WebSocketStream;
use tokio_tungstenite_deflate::tungstenite as tungstenite_deflate;
use tungstenite_deflate::Message as WsMessage;
use tungstenite_deflate::client::IntoClientRequest;

use crate::{AdminEntryPolicy, AdminMode, HttpAppConfig, build_http_app, start_http_server};

fn sample_wav_with_payload(duration_ms: u32, extra_payload: &[u8]) -> Vec<u8> {
    let sample_rate: u32 = 16_000;
    let channels: u16 = 1;
    let bits_per_sample: u16 = 16;
    let byte_rate: u32 = sample_rate * u32::from(channels) * u32::from(bits_per_sample) / 8;
    let data_bytes: u32 = (u64::from(byte_rate) * u64::from(duration_ms) / 1000) as u32;
    let mut out = Vec::with_capacity(44 + extra_payload.len());
    out.extend_from_slice(b"RIFF");
    out.extend_from_slice(&(36 + data_bytes).to_le_bytes());
    out.extend_from_slice(b"WAVE");
    out.extend_from_slice(b"fmt ");
    out.extend_from_slice(&16u32.to_le_bytes());
    out.extend_from_slice(&1u16.to_le_bytes());
    out.extend_from_slice(&channels.to_le_bytes());
    out.extend_from_slice(&sample_rate.to_le_bytes());
    out.extend_from_slice(&byte_rate.to_le_bytes());
    out.extend_from_slice(&(channels * bits_per_sample / 8).to_le_bytes());
    out.extend_from_slice(&bits_per_sample.to_le_bytes());
    out.extend_from_slice(b"data");
    out.extend_from_slice(&data_bytes.to_le_bytes());
    out.extend_from_slice(extra_payload);
    out
}

fn build_multipart_body(
    boundary: &str,
    fields: &[(&str, &str)],
    file: Option<(&str, Option<&str>, &[u8])>,
) -> Vec<u8> {
    let mut body = Vec::new();
    for (name, val) in fields {
        body.extend_from_slice(format!("--{boundary}\r\n").as_bytes());
        body.extend_from_slice(
            format!("Content-Disposition: form-data; name=\"{name}\"\r\n\r\n").as_bytes(),
        );
        body.extend_from_slice(val.as_bytes());
        body.extend_from_slice(b"\r\n");
    }
    if let Some((filename, mime, bytes)) = file {
        body.extend_from_slice(format!("--{boundary}\r\n").as_bytes());
        body.extend_from_slice(
            format!("Content-Disposition: form-data; name=\"file\"; filename=\"{filename}\"\r\n")
                .as_bytes(),
        );
        if let Some(ct) = mime {
            body.extend_from_slice(format!("Content-Type: {ct}\r\n").as_bytes());
        }
        body.extend_from_slice(b"\r\n");
        body.extend_from_slice(bytes);
        body.extend_from_slice(b"\r\n");
    }
    body.extend_from_slice(format!("--{boundary}--\r\n").as_bytes());
    body
}

async fn ws_connect(addr: SocketAddr, bearer: &str) -> WebSocketStream<TcpStream> {
    let url = format!("ws://{addr}/worker/v1/ws");
    let mut req = url.into_client_request().unwrap();
    req.headers_mut()
        .insert("authorization", format!("Bearer {bearer}").parse().unwrap());
    let stream = TcpStream::connect(addr).await.unwrap();
    let mut cfg = tungstenite_deflate::protocol::WebSocketConfig::default();
    cfg.max_message_size = Some(16 * 1024 * 1024);
    cfg.max_frame_size = Some(16 * 1024 * 1024);
    let (ws, _) = tokio_tungstenite_deflate::client_async_with_config(req, stream, Some(cfg))
        .await
        .expect("worker WS connect");
    ws
}

fn stt_node_snapshot(model_id: &str, caps: ModelCapabilityMetadata) -> NodeSnapshot {
    NodeSnapshot {
        hardware: HardwareSnapshot {
            os: "linux".into(),
            arch: "x86_64".into(),
            hostname: Some("stt-worker".into()),
            cpu_model: "test-cpu".into(),
            cpu_cores: 8,
            total_memory_bytes: 16 * 1024 * 1024 * 1024,
            available_memory_bytes: 8 * 1024 * 1024 * 1024,
            gpu_devices: Vec::new(),
            storage: StorageSnapshot {
                runtime_root_total_bytes: 100 * 1024 * 1024 * 1024,
                runtime_root_available_bytes: 50 * 1024 * 1024 * 1024,
                state_dir_available_bytes: None,
            },
        },
        runtime: RuntimeSnapshot {
            worker_software_version: "0.7.10".into(),
            protocol_version: ProtocolVersion::CURRENT,
            supported_features: WorkerControlPlaneConfig::default().supported_features,
            installed_components: Vec::new(),
            installed_engines: Vec::new(),
        },
        models: vec![WorkerModelSnapshot {
            engine_id: WorkerEngineId::new("audio.cpp"),
            model_id: WorkerModelId::new(model_id),
            install_state: ModelInstallState::Ready,
            capabilities: caps,
            disk_bytes: 1024,
            shared_blob_bytes: None,
            source: None,
        }],
        capability_slots: vec![CapabilitySlot {
            capability: WorkerCapability::Stt,
            engine_id: Some(WorkerEngineId::new("audio.cpp")),
            total_slots: 2,
            used_slots: 0,
            available_slots: 2,
            loaded_models: vec![WorkerModelId::new(model_id)],
        }],
        available_capabilities: vec![WorkerCapability::Stt],
    }
}

struct TestEnv {
    gateway: Gateway,
    server: crate::RunningHttpServer,
    _tmp: tempfile::TempDir,
    data_dir: std::path::PathBuf,
    api_key_token: String,
    api_key_id: String,
    worker_bearer: String,
    worker_ws: WebSocketStream<TcpStream>,
}

async fn setup_stt_env(
    model_id: &str,
    route_id: &str,
    caps: ModelCapabilityMetadata,
    billing: Option<BillingConfig>,
    spend_limit: Option<String>,
) -> anyhow::Result<TestEnv> {
    stravia_core::test_support::enable_shared_test_cache();
    let tmp = tempfile::tempdir()?;
    let data_dir = tmp.path().to_path_buf();
    let gateway = GatewayBuilder::new(GatewayConfig {
        data_dir: data_dir.clone(),
        ..Default::default()
    })
    .worker_control_plane_config(WorkerControlPlaneConfig::default())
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

    // Create & enroll worker
    let worker = gateway
        .storage
        .workers()
        .create_worker(CreateWorker {
            deployment_mode: DeploymentMode::Remote,
            name: "test-stt-worker".into(),
            notes: String::new(),
            tags: Vec::new(),
            admin_state: WorkerAdminState::Active,
            node_policy: NodePolicy::default(),
            cost_config_json: None,
        })
        .await?;
    let now_ms = chrono::Utc::now().timestamp_millis();
    let enroll_tok = gateway
        .storage
        .workers()
        .issue_enrollment_token(&worker.id, 60_000, now_ms)
        .await?;
    let enrolled = gateway
        .worker_auth()
        .enroll_worker(enroll_tok.token.expose_secret(), None)
        .await?;
    let worker_bearer = enrolled.worker_credential.expose_secret().to_owned();

    // Connect mock worker WS and complete Hello handshake
    let mut ws = ws_connect(server.local_addr(), &worker_bearer).await;
    let hello = WorkerToPlatformMessage::Hello(Box::new(Hello {
        protocol_version: ProtocolVersion::CURRENT,
        supported_features: WorkerControlPlaneConfig::default().supported_features,
        runtime_id: RuntimeId::new("rt-stt-1"),
        worker_software_version: "0.7.10".into(),
        snapshot: stt_node_snapshot(model_id, caps),
        active_task_ids: Vec::new(),
        completed_unacked_task_ids: Vec::new(),
        active_ext_sessions: Vec::new(),
        active_download_jobs: Vec::new(),
    }));
    let frame = encode_worker_message(&hello)?;
    ws.send(WsMessage::Text(frame.into())).await?;

    // Wait for HelloAck
    let ack_msg = ws.next().await.expect("hello ack")?;
    let WsMessage::Text(text) = ack_msg else {
        anyhow::bail!("expected text HelloAck");
    };
    let parsed = decode_platform_message(&text)?;
    assert!(
        matches!(parsed, PlatformToWorkerMessage::HelloAck(_)),
        "expected HelloAck, got {parsed:?}"
    );

    // Wait briefly so worker_models sync is persisted
    tokio::time::sleep(Duration::from_millis(50)).await;

    // Create AudioTranscription route pointing to the worker
    gateway
        .admin()
        .create_model(CreateRoute {
            purpose: RoutePurpose::AudioTranscription,
            model_id: route_id.to_owned(),
            display_name: Some("Whisper Local".into()),
            balance: Some("traffic_equalization".into()),
            targets: vec![CreateTarget {
                provider_id: String::new(),
                worker_id: Some(worker.id.clone()),
                worker_engine_id: Some("audio.cpp".into()),
                model: model_id.to_owned(),
                enabled: true,
                priority: Some(0),
                first_token_timeout_ms: None,
                target_retry_budget: None,
                target_cooldown_ms: None,
                max_queue_wait_ms: None,
                config_mode: None,
                thinking_level_map: Vec::new(),
            }],
            default_thinking_level: None,
            billing,
        })
        .await?;

    // Create API Key
    let key = gateway
        .admin()
        .create_api_key(CreateApiKey {
            project_id: None,
            name: "stt-test-key".into(),
            key: None,
            rpm_limit: None,
            spend_limit,
            spend_reset_policy: None,
            history_recall_enabled: false,
            transparent_injection_enabled: false,
            expires_at: None,
        })
        .await?;

    Ok(TestEnv {
        gateway,
        server,
        _tmp: tmp,
        data_dir,
        api_key_token: key.token,
        api_key_id: key.id,
        worker_bearer,
        worker_ws: ws,
    })
}

fn count_ephemeral_files(gateway: &Gateway) -> std::io::Result<usize> {
    let root = gateway.ephemeral_transfer_store().root();
    let entries = match std::fs::read_dir(root) {
        Ok(entries) => entries,
        // The store creates its root lazily when staging the first upload.
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(0),
        Err(error) => return Err(error),
    };
    let mut count = 0;
    for entry in entries {
        if entry?
            .file_name()
            .to_str()
            .is_some_and(|name| name.starts_with("eph_") && name.ends_with(".bin"))
        {
            count += 1;
        }
    }
    Ok(count)
}

async fn recv_task_submit(ws: &mut WebSocketStream<TcpStream>) -> TaskSubmit {
    loop {
        let msg = tokio::time::timeout(Duration::from_secs(10), ws.next())
            .await
            .expect("timed out waiting for TaskSubmit")
            .expect("ws stream ended")
            .expect("ws frame");
        if let WsMessage::Text(text) = msg {
            match decode_platform_message(&text).expect("valid platform msg") {
                PlatformToWorkerMessage::TaskSubmit(submit) => return *submit,
                PlatformToWorkerMessage::TaskAck(_) => continue,
                other => {
                    panic!("unexpected platform message while waiting for TaskSubmit: {other:?}")
                }
            }
        }
    }
}

#[tokio::test]
async fn exact_25mb_boundary_ephemeral_cleanup_and_invalid_bytes_rejected() -> anyhow::Result<()> {
    let caps = ModelCapabilityMetadata {
        supported_purposes: vec![ModelPurposeKind::AudioTranscription],
        ..Default::default()
    };
    let mut env = setup_stt_env("whisper-v3", "stt-route", caps, None, None).await?;
    let addr = env.server.local_addr();
    let client = reqwest::Client::new();
    let boundary = "----StraviaBoundary25MB";

    // 1. Invalid non-audio bytes -> 400 + zero ephemeral files left behind
    let bad_body = build_multipart_body(
        boundary,
        &[("model", "stt-route")],
        Some(("evil.wav", Some("audio/wav"), b"NOT_AN_AUDIO_FILE")),
    );
    let resp = client
        .post(format!("http://{addr}/v1/audio/transcriptions"))
        .header("authorization", format!("Bearer {}", env.api_key_token))
        .header(
            "content-type",
            format!("multipart/form-data; boundary={boundary}"),
        )
        .body(bad_body)
        .send()
        .await?;
    assert_eq!(resp.status(), 400);
    assert_eq!(count_ephemeral_files(&env.gateway)?, 0);

    // 2. 25 MB + 1 byte -> 413 Payload Too Large + zero ephemeral files left behind
    let mut over_wav = sample_wav_with_payload(1000, &[]);
    over_wav.resize(MAX_AUDIO_TRANSCRIPTION_BYTES as usize + 1, 0u8);
    let over_body = build_multipart_body(
        boundary,
        &[("model", "stt-route")],
        Some(("too_big.wav", Some("audio/wav"), &over_wav)),
    );
    let resp = client
        .post(format!("http://{addr}/v1/audio/transcriptions"))
        .header("authorization", format!("Bearer {}", env.api_key_token))
        .header(
            "content-type",
            format!("multipart/form-data; boundary={boundary}"),
        )
        .body(over_body)
        .send()
        .await?;
    assert_eq!(resp.status(), 413);
    assert_eq!(count_ephemeral_files(&env.gateway)?, 0);

    // 3. Exact 25 MB (25 * 1024 * 1024 bytes) -> 200 OK, downloaded by worker via GET /worker/v1/transfers/{token},
    //    NEVER enters artifacts table, and ephemeral file deleted immediately after terminal state!
    let mut exact_wav = sample_wav_with_payload(2000, &[]);
    exact_wav.resize(MAX_AUDIO_TRANSCRIPTION_BYTES as usize, 0x5Au8);
    let exact_body = build_multipart_body(
        boundary,
        &[("model", "stt-route")],
        Some(("exact25m.wav", Some("audio/wav"), &exact_wav)),
    );

    let worker_bearer = env.worker_bearer.clone();
    let http_task = tokio::spawn({
        let client = client.clone();
        let token = env.api_key_token.clone();
        async move {
            client
                .post(format!("http://{addr}/v1/audio/transcriptions"))
                .header("authorization", format!("Bearer {token}"))
                .header(
                    "content-type",
                    format!("multipart/form-data; boundary={boundary}"),
                )
                .body(exact_body)
                .send()
                .await
        }
    });

    let submit = recv_task_submit(&mut env.worker_ws).await;
    let grant = submit
        .transfer_grants
        .get("input_audio")
        .expect("input_audio download grant");
    assert_eq!(grant.max_bytes, Some(MAX_AUDIO_TRANSCRIPTION_BYTES));

    // Worker downloads the ephemeral file over real HTTP
    let dl_resp = client
        .get(format!("http://{addr}{}", grant.url))
        .header("authorization", format!("Bearer {worker_bearer}"))
        .send()
        .await?;
    assert_eq!(dl_resp.status(), 200);
    let dl_bytes = dl_resp.bytes().await?;
    assert_eq!(dl_bytes.len(), MAX_AUDIO_TRANSCRIPTION_BYTES as usize);

    // Worker finishes task inline
    let finished = WorkerToPlatformMessage::TaskFinished(Box::new(TaskFinished {
        task_id: submit.task_id,
        outcome: TaskOutcome::Succeeded {
            output: TaskResultOutput::Inline {
                payload: json!({ "text": "hello exact 25mb" }),
                content_type: Some("application/json".into()),
            },
            usage: TaskUsageMetrics {
                audio_duration_ms: Some(2000),
                ..Default::default()
            },
        },
    }));
    env.worker_ws
        .send(WsMessage::Text(encode_worker_message(&finished)?.into()))
        .await?;

    let resp = http_task.await??;
    assert_eq!(resp.status(), 200);
    assert_eq!(
        resp.headers()
            .get("content-type")
            .and_then(|v| v.to_str().ok()),
        Some("application/json")
    );
    let json_body: serde_json::Value = resp.json().await?;
    assert_eq!(json_body["text"], "hello exact 25mb");

    // Ephemeral file MUST be deleted immediately on terminal state
    assert_eq!(count_ephemeral_files(&env.gateway)?, 0);

    // Uploaded audio MUST NEVER enter the `artifacts` table
    let pool = env.gateway.sqlite_pool().expect("sqlite pool");
    let artifact_count: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM artifacts")
        .fetch_one(pool)
        .await?;
    assert_eq!(
        artifact_count, 0,
        "multipart audio must never enter artifacts table"
    );

    env.server.shutdown().await?;
    Ok(())
}

#[tokio::test]
async fn wire_observation_records_metadata_and_zero_raw_audio_bytes() -> anyhow::Result<()> {
    let caps = ModelCapabilityMetadata {
        supported_purposes: vec![ModelPurposeKind::AudioTranscription],
        ..Default::default()
    };
    let mut env = setup_stt_env("whisper-v3", "stt-wire", caps, None, None).await?;

    let addr = env.server.local_addr();
    let client = reqwest::Client::new();
    let boundary = "----StraviaWireBoundary";
    let sentinel = b"STRAVIA_RAW_AUDIO_SENTINEL_NEVER_LOG_ME_987654321";
    let wav = sample_wav_with_payload(3500, sentinel);
    let body = build_multipart_body(
        boundary,
        &[
            ("model", "stt-wire"),
            ("language", "zh"),
            ("prompt", "Technical sync"),
        ],
        Some(("secret_clip.wav", Some("audio/wav"), &wav)),
    );

    let http_task = tokio::spawn({
        let client = client.clone();
        let token = env.api_key_token.clone();
        async move {
            client
                .post(format!("http://{addr}/v1/audio/transcriptions"))
                .header("authorization", format!("Bearer {token}"))
                .header(
                    "content-type",
                    format!("multipart/form-data; boundary={boundary}"),
                )
                .body(body)
                .send()
                .await
        }
    });

    let submit = recv_task_submit(&mut env.worker_ws).await;
    let finished = WorkerToPlatformMessage::TaskFinished(Box::new(TaskFinished {
        task_id: submit.task_id,
        outcome: TaskOutcome::Succeeded {
            output: TaskResultOutput::Inline {
                payload: json!({ "text": "ok" }),
                content_type: Some("application/json".into()),
            },
            usage: TaskUsageMetrics {
                audio_duration_ms: Some(3500),
                ..Default::default()
            },
        },
    }));
    env.worker_ws
        .send(WsMessage::Text(encode_worker_message(&finished)?.into()))
        .await?;

    let resp = http_task.await??;
    assert_eq!(resp.status(), 200);

    // Flush observation writer and read wire trace from the diagnostic bundle
    env.gateway.admin().observation_flush().await?;
    let forest = env
        .gateway
        .admin()
        .observation_forest(stravia_admin::ForestQuery::default())
        .await?;
    let interaction_id = forest
        .roots
        .first()
        .and_then(|root| root.interactions.first())
        .map(|item| item.id.clone())
        .expect("expected recorded audio transcription interaction");
    let ticket = env
        .gateway
        .admin()
        .issue_observation_bundle_ticket(stravia_admin::BundleRequest {
            kind: stravia_admin::BundleResourceKind::Interaction,
            resource_id: interaction_id,
            through_sequence: None,
        })
        .await?;
    let token = ticket
        .download_url
        .rsplit('/')
        .next()
        .expect("bundle ticket URL contains its token");
    let mut stream = env
        .gateway
        .admin()
        .consume_observation_bundle_ticket(token)
        .await?;
    let mut bundle_bytes = Vec::new();
    while let Some(chunk) = stream.next().await {
        bundle_bytes.extend_from_slice(&chunk?);
    }
    let mut archive = zip::ZipArchive::new(std::io::Cursor::new(bundle_bytes))?;
    let mut all_trace_text = String::new();
    for index in 0..archive.len() {
        let mut entry = archive.by_index(index)?;
        if entry.name()?.ends_with("/events.jsonl") {
            let mut text = String::new();
            std::io::Read::read_to_string(&mut entry, &mut text)?;
            all_trace_text.push_str(&text);
        }
    }

    assert!(
        all_trace_text.contains("multipart_audio_redacted"),
        "expected redacted multipart metadata in wire trace"
    );
    assert!(all_trace_text.contains("secret_clip.wav"));
    assert!(all_trace_text.contains("audio/wav"));
    assert!(all_trace_text.contains("Technical sync"));
    assert!(
        !all_trace_text.contains("STRAVIA_RAW_AUDIO_SENTINEL_NEVER_LOG_ME_987654321"),
        "wire trace MUST NEVER contain raw audio binary bytes"
    );

    // Also verify no persisted file under data_dir contains the raw audio bytes
    let mut stack = vec![env.data_dir.clone()];
    while let Some(dir) = stack.pop() {
        if let Ok(entries) = std::fs::read_dir(&dir) {
            for entry in entries.flatten() {
                let path = entry.path();
                if path.is_dir() {
                    stack.push(path);
                } else if let Ok(raw) = std::fs::read(&path) {
                    assert!(
                        !raw.windows(sentinel.len()).any(|w| w == sentinel),
                        "file {:?} MUST NEVER contain raw audio binary bytes",
                        path
                    );
                }
            }
        }
    }

    env.server.shutdown().await?;
    Ok(())
}

#[tokio::test]
async fn strict_400_matrix_rejects_unsupported_capabilities_and_cleans_up() -> anyhow::Result<()> {
    // Bare model: supports NO diarization, timestamps, logprobs, or streaming
    let caps = ModelCapabilityMetadata {
        supported_purposes: vec![ModelPurposeKind::AudioTranscription],
        supports_streaming: false,
        supports_timestamps: false,
        supports_word_timestamps: false,
        supports_diarization: false,
        supports_logprobs: false,
        ..Default::default()
    };
    let env = setup_stt_env("whisper-bare", "stt-strict", caps, None, None).await?;
    let addr = env.server.local_addr();
    let client = reqwest::Client::new();
    let boundary = "----StraviaStrict400";
    let wav = sample_wav_with_payload(1000, &[0u8; 32]);

    let cases: Vec<Vec<(&str, &str)>> = vec![
        vec![
            ("model", "stt-strict"),
            ("language", "en"),
            ("languages[]", "zh"),
        ],
        vec![
            ("model", "stt-strict"),
            ("response_format", "diarized_json"),
        ],
        vec![("model", "stt-strict"), ("known_speaker_names[]", "Alice")],
        vec![
            ("model", "stt-strict"),
            ("timestamp_granularities[]", "segment"),
        ],
        vec![("model", "stt-strict"), ("response_format", "srt")],
        vec![("model", "stt-strict"), ("response_format", "vtt")],
        vec![("model", "stt-strict"), ("response_format", "verbose_json")],
        vec![("model", "stt-strict"), ("include[]", "logprobs")],
        vec![("model", "stt-strict"), ("stream", "true")],
    ];

    for fields in cases {
        let body = build_multipart_body(
            boundary,
            &fields,
            Some(("clip.wav", Some("audio/wav"), &wav)),
        );
        let resp = client
            .post(format!("http://{addr}/v1/audio/transcriptions"))
            .header("authorization", format!("Bearer {}", env.api_key_token))
            .header(
                "content-type",
                format!("multipart/form-data; boundary={boundary}"),
            )
            .body(body)
            .send()
            .await?;
        assert_eq!(resp.status(), 400, "case {fields:?} must return 400");
        let err_json: serde_json::Value = resp.json().await?;
        assert_eq!(
            err_json["error"]["code"], "unsupported_parameter",
            "case {fields:?} must return unsupported_parameter, got {err_json}"
        );
        assert_eq!(
            count_ephemeral_files(&env.gateway)?,
            0,
            "ephemeral file must be cleaned up after 400 rejection"
        );
    }

    env.server.shutdown().await?;
    Ok(())
}

#[tokio::test]
async fn streaming_sse_task_progress_and_caller_disconnect_cancel() -> anyhow::Result<()> {
    let caps = ModelCapabilityMetadata {
        supported_purposes: vec![ModelPurposeKind::AudioTranscription],
        supports_streaming: true,
        supports_timestamps: true,
        ..Default::default()
    };
    let mut env = setup_stt_env("whisper-stream", "stt-stream", caps, None, None).await?;
    let addr = env.server.local_addr();
    let client = reqwest::Client::new();
    let boundary = "----StraviaStream";
    let wav = sample_wav_with_payload(2500, &[0u8; 32]);

    // Part A: Full SSE stream (delta + segment + done)
    let body = build_multipart_body(
        boundary,
        &[("model", "stt-stream"), ("stream", "true")],
        Some(("stream.wav", Some("audio/wav"), &wav)),
    );
    let http_task = tokio::spawn({
        let client = client.clone();
        let token = env.api_key_token.clone();
        async move {
            client
                .post(format!("http://{addr}/v1/audio/transcriptions"))
                .header("authorization", format!("Bearer {token}"))
                .header(
                    "content-type",
                    format!("multipart/form-data; boundary={boundary}"),
                )
                .body(body)
                .send()
                .await
        }
    });

    let submit = recv_task_submit(&mut env.worker_ws).await;
    assert!(matches!(&submit.payload, TaskPayload::Stt(s) if s.stream));

    for ev in [
        TranscriptStreamEvent::Delta {
            delta: "Hello ".into(),
            logprobs: None,
        },
        TranscriptStreamEvent::Segment {
            id: Some("seg-1".into()),
            text: "Hello world".into(),
            start_ms: 0,
            end_ms: 1500,
            speaker: None,
        },
    ] {
        let prog = WorkerToPlatformMessage::TaskProgress(TaskProgress {
            task_id: submit.task_id.clone(),
            stage: TaskProgressStage::Running,
            completed: None,
            total: None,
            transcript_event: Some(ev),
        });
        env.worker_ws
            .send(WsMessage::Text(encode_worker_message(&prog)?.into()))
            .await?;
    }

    let finished = WorkerToPlatformMessage::TaskFinished(Box::new(TaskFinished {
        task_id: submit.task_id,
        outcome: TaskOutcome::Succeeded {
            output: TaskResultOutput::Inline {
                payload: json!({ "text": "Hello world" }),
                content_type: Some("application/json".into()),
            },
            usage: TaskUsageMetrics {
                audio_duration_ms: Some(2500),
                ..Default::default()
            },
        },
    }));
    env.worker_ws
        .send(WsMessage::Text(encode_worker_message(&finished)?.into()))
        .await?;

    let resp = http_task.await??;
    assert_eq!(resp.status(), 200);
    assert_eq!(
        resp.headers()
            .get("content-type")
            .and_then(|v| v.to_str().ok()),
        Some("text/event-stream; charset=utf-8")
    );
    let sse_text = resp.text().await?;
    assert!(sse_text.contains("event: transcript.text.delta"));
    assert!(sse_text.contains("event: transcript.text.segment"));
    assert!(sse_text.contains("event: transcript.text.done"));
    assert!(sse_text.contains("\"Hello world\""));
    assert_eq!(count_ephemeral_files(&env.gateway)?, 0);

    // Part B: Caller disconnect mid-stream immediately sends TaskCancel { reason: caller_disconnected }
    let body2 = build_multipart_body(
        boundary,
        &[("model", "stt-stream"), ("stream", "true")],
        Some(("disconnect.wav", Some("audio/wav"), &wav)),
    );
    let http_task2 = tokio::spawn({
        let client = client.clone();
        let token = env.api_key_token.clone();
        async move {
            let resp = client
                .post(format!("http://{addr}/v1/audio/transcriptions"))
                .header("authorization", format!("Bearer {token}"))
                .header(
                    "content-type",
                    format!("multipart/form-data; boundary={boundary}"),
                )
                .body(body2)
                .send()
                .await?;
            let mut stream = resp.bytes_stream();
            // Read first SSE chunk then immediately drop the HTTP response/connection!
            let _first = stream.next().await;
            drop(stream);
            Ok::<(), reqwest::Error>(())
        }
    });

    let submit2 = recv_task_submit(&mut env.worker_ws).await;
    // Emit first delta to trigger Client Output Commit
    let prog = WorkerToPlatformMessage::TaskProgress(TaskProgress {
        task_id: submit2.task_id.clone(),
        stage: TaskProgressStage::Running,
        completed: None,
        total: None,
        transcript_event: Some(TranscriptStreamEvent::Delta {
            delta: "First chunk".into(),
            logprobs: None,
        }),
    });
    env.worker_ws
        .send(WsMessage::Text(encode_worker_message(&prog)?.into()))
        .await?;

    http_task2.await??;

    // Wait for TaskCancel { reason: CallerDisconnected } on worker WS
    let mut got_cancel = false;
    let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
    while tokio::time::Instant::now() < deadline {
        if let Ok(Some(Ok(WsMessage::Text(text)))) =
            tokio::time::timeout(Duration::from_millis(500), env.worker_ws.next()).await
            && let Ok(PlatformToWorkerMessage::TaskCancel(cancel)) = decode_platform_message(&text)
            && cancel.task_id == submit2.task_id
            && cancel.reason == TaskCancelReason::CallerDisconnected
        {
            got_cancel = true;
            break;
        }
    }
    assert!(
        got_cancel,
        "caller disconnect mid-SSE must immediately send TaskCancel {{ reason: caller_disconnected }}"
    );
    assert_eq!(env.gateway.instance_window_status().await?.total, 2);

    let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
    loop {
        let remaining = count_ephemeral_files(&env.gateway)?;
        if remaining == 0 {
            break;
        }
        assert!(
            tokio::time::Instant::now() < deadline,
            "{remaining} ephemeral files still present after caller disconnect"
        );
        tokio::time::sleep(Duration::from_millis(20)).await;
    }

    env.server.shutdown().await?;
    Ok(())
}

#[tokio::test]
async fn long_transcript_over_2mib_delivered_via_transfer_upload_fallback() -> anyhow::Result<()> {
    let caps = ModelCapabilityMetadata {
        supported_purposes: vec![ModelPurposeKind::AudioTranscription],
        ..Default::default()
    };
    let mut env = setup_stt_env("whisper-long", "stt-long", caps, None, None).await?;
    let addr = env.server.local_addr();
    let client = reqwest::Client::new();
    let boundary = "----StraviaLong";
    let wav = sample_wav_with_payload(120_000, &[0u8; 64]);
    let body = build_multipart_body(
        boundary,
        &[("model", "stt-long")],
        Some(("long.wav", Some("audio/wav"), &wav)),
    );

    let worker_bearer = env.worker_bearer.clone();
    let http_task = tokio::spawn({
        let client = client.clone();
        let token = env.api_key_token.clone();
        async move {
            client
                .post(format!("http://{addr}/v1/audio/transcriptions"))
                .header("authorization", format!("Bearer {token}"))
                .header(
                    "content-type",
                    format!("multipart/form-data; boundary={boundary}"),
                )
                .body(body)
                .send()
                .await
        }
    });

    let submit = recv_task_submit(&mut env.worker_ws).await;
    let upload_grant = submit
        .transfer_grants
        .get("output_transcript")
        .expect("output_transcript PUT grant must be issued for non-streaming STT");

    // Upload > 2 MiB JSON transcript via PUT /worker/v1/transfers/{token}
    let big_text = "word ".repeat(550_000); // ~2.75 MiB
    let big_json = serde_json::to_vec(&json!({ "text": big_text }))?;
    assert!(big_json.len() > 2 * 1024 * 1024);

    let put_resp = client
        .put(format!("http://{addr}{}", upload_grant.url))
        .header("authorization", format!("Bearer {worker_bearer}"))
        .header("content-type", "application/json")
        .body(big_json.clone())
        .send()
        .await?;
    assert_eq!(put_resp.status(), 200);
    let receipt: TransferUploadResponse = put_resp.json().await?;

    let finished = WorkerToPlatformMessage::TaskFinished(Box::new(TaskFinished {
        task_id: submit.task_id,
        outcome: TaskOutcome::Succeeded {
            output: TaskResultOutput::UploadReceipt {
                upload_receipt: receipt.upload_receipt,
                content_type: Some("application/json".into()),
                size_bytes: Some(big_json.len() as u64),
            },
            usage: TaskUsageMetrics {
                audio_duration_ms: Some(120_000),
                ..Default::default()
            },
        },
    }));
    env.worker_ws
        .send(WsMessage::Text(encode_worker_message(&finished)?.into()))
        .await?;

    let resp = http_task.await??;
    assert_eq!(resp.status(), 200);
    let resp_bytes = resp.bytes().await?;
    assert_eq!(resp_bytes.len(), big_json.len());
    assert_eq!(resp_bytes.as_ref(), big_json.as_slice());
    assert_eq!(count_ephemeral_files(&env.gateway)?, 0);

    env.server.shutdown().await?;
    Ok(())
}

#[tokio::test]
async fn duration_fallback_drives_per_audio_minute_billing_spend_limit_and_hidden_reuse()
-> anyhow::Result<()> {
    let caps = ModelCapabilityMetadata {
        supported_purposes: vec![ModelPurposeKind::AudioTranscription],
        ..Default::default()
    };
    let billing = BillingConfig::PerAudioMinute {
        amount: "1.00".parse()?,
        currency: CurrencyKind::Usd,
        peak: None,
    };
    // Tight $0.50 spend limit: 1 minute (60_000 ms) of audio costs $1.00 -> exceeds limit on 2nd call
    let mut env = setup_stt_env(
        "whisper-bill",
        "stt-bill",
        caps,
        Some(billing),
        Some("0.50".into()),
    )
    .await?;
    let addr = env.server.local_addr();
    let client = reqwest::Client::new();
    let boundary = "----StraviaBill";
    // WAV header declares 60_000 ms (1.0 minute)
    let wav = sample_wav_with_payload(60_000, &[0u8; 32]);
    let body = build_multipart_body(
        boundary,
        &[("model", "stt-bill")],
        Some(("one_minute.wav", Some("audio/wav"), &wav)),
    );

    let http_task = tokio::spawn({
        let client = client.clone();
        let token = env.api_key_token.clone();
        async move {
            client
                .post(format!("http://{addr}/v1/audio/transcriptions"))
                .header("authorization", format!("Bearer {token}"))
                .header(
                    "content-type",
                    format!("multipart/form-data; boundary={boundary}"),
                )
                .body(body)
                .send()
                .await
        }
    });

    let submit = recv_task_submit(&mut env.worker_ws).await;
    // Worker intentionally omits `audio_duration_ms` -> Platform MUST fall back to WAV header sniffed 60_000 ms!
    let finished = WorkerToPlatformMessage::TaskFinished(Box::new(TaskFinished {
        task_id: submit.task_id,
        outcome: TaskOutcome::Succeeded {
            output: TaskResultOutput::Inline {
                payload: json!({ "text": "billed by platform duration fallback" }),
                content_type: Some("application/json".into()),
            },
            usage: TaskUsageMetrics {
                audio_duration_ms: None,
                ..Default::default()
            },
        },
    }));
    env.worker_ws
        .send(WsMessage::Text(encode_worker_message(&finished)?.into()))
        .await?;

    let resp = http_task.await??;
    assert_eq!(resp.status(), 200);

    // Wait for observation writer to commit attempt billing into api_key_spend
    let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
    let mut billed_nanos = 0i64;
    while tokio::time::Instant::now() < deadline {
        let spend = env.gateway.admin().api_key_spend(&env.api_key_id).await?;
        billed_nanos = spend.spent_usd_unconverted_nanos;
        if billed_nanos > 0 {
            break;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    assert_eq!(
        billed_nanos, 1_000_000_000,
        "1 minute of WAV (via platform duration fallback) @ $1.00/min must bill exactly 1_000_000_000 nanos"
    );

    // Second request must be blocked by SpendLimit ($1.00 spent >= $0.50 limit)
    let body2 = build_multipart_body(
        boundary,
        &[("model", "stt-bill")],
        Some(("second.wav", Some("audio/wav"), &wav)),
    );
    let resp2 = client
        .post(format!("http://{addr}/v1/audio/transcriptions"))
        .header("authorization", format!("Bearer {}", env.api_key_token))
        .header(
            "content-type",
            format!("multipart/form-data; boundary={boundary}"),
        )
        .body(body2)
        .send()
        .await?;
    assert_eq!(resp2.status(), 429);
    let err_json: serde_json::Value = resp2.json().await?;
    assert_eq!(err_json["error"]["code"], "STRAVIA_SPEND_LIMIT");

    // Also test reusable `transcribe_artifact_hidden` for Ticket 11 (skips Root RPM/SpendLimit gate,
    // transcribes an existing Principal artifact directly)
    let principal = Principal::new(env.api_key_id.clone());
    let store = env.gateway.artifact_store().expect("artifact store");
    let wav_bytes = Bytes::from(sample_wav_with_payload(4000, &[0u8; 16]));
    let stream: ArtifactByteStream = Box::pin(futures::stream::once(async move { Ok(wav_bytes) }));
    let art = store
        .ingest(
            &principal,
            "audio/wav",
            None,
            stream,
            Duration::from_secs(300),
        )
        .await?;

    let hidden_task = tokio::spawn({
        let gw = env.gateway.clone();
        let principal = principal.clone();
        let art_id = art.id.clone();
        async move {
            transcribe_artifact_hidden(
                &gw,
                &principal,
                HiddenTranscriptionRequest::new(
                    "stt-bill",
                    art_id,
                    "audio/wav",
                    AudioTranscriptionFormFields {
                        model: "stt-bill".into(),
                        response_format: SttResponseFormat::Text,
                        ..Default::default()
                    },
                    CancellationToken::new(),
                    Deadline::from_now(Duration::from_secs(30)),
                )
                .with_filename(Some("hidden.wav".into()))
                .with_estimated_duration_ms(Some(4000)),
            )
            .await
        }
    });

    let submit3 = recv_task_submit(&mut env.worker_ws).await;
    let finished3 = WorkerToPlatformMessage::TaskFinished(Box::new(TaskFinished {
        task_id: submit3.task_id,
        outcome: TaskOutcome::Succeeded {
            output: TaskResultOutput::Inline {
                payload: json!("hidden bridge transcript"),
                content_type: Some("text/plain; charset=utf-8".into()),
            },
            usage: TaskUsageMetrics {
                audio_duration_ms: Some(4000),
                ..Default::default()
            },
        },
    }));
    env.worker_ws
        .send(WsMessage::Text(encode_worker_message(&finished3)?.into()))
        .await?;

    let hidden_res = hidden_task.await??;
    assert_eq!(hidden_res.text, "hidden bridge transcript");
    assert_eq!(hidden_res.audio_duration_ms, Some(4000));

    env.server.shutdown().await?;
    Ok(())
}
