use std::net::SocketAddr;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::{Duration, Instant};
use stravia_admin::GatewayAdminExt;

use axum::body::Body;
use axum::extract::State;
use axum::http::{Request, StatusCode};
use axum::routing::post;
use axum::{Json, Router};
use bytes::Bytes;
use futures::{SinkExt, StreamExt};
use serde_json::{Value, json};
use stravia_admin::identity::AdminAuth;
use stravia_core::config::GatewayConfig;
use stravia_core::db::models::{
    CreateApiKey, CreateProviderRecord, CreateRoute, CreateTarget, RoutePurpose,
};
use stravia_core::provider_models::CreateManualProviderModel;
use stravia_core::{GatewayBuilder, WorkerControlPlaneConfig};
use stravia_media::types::{MediaArtifactInput, MediaUnderstandingInput};
use stravia_runtime_contract::thinking::ThinkingLevel;
use stravia_runtime_contract::{CancellationToken, Principal};
use stravia_worker::CreateWorker;
use stravia_worker_contract::{
    CapabilitySlot, DeploymentMode, HardwareSnapshot, Hello, ModelCapabilityMetadata,
    ModelInstallState, ModelPurposeKind, NodePolicy, NodeSnapshot, PlatformToWorkerMessage,
    ProtocolVersion, RuntimeId, RuntimeSnapshot, StorageSnapshot, TaskFinished, TaskOutcome,
    TaskResultOutput, TaskUsageMetrics, WorkerAdminState, WorkerCapability, WorkerEngineId,
    WorkerModelId, WorkerModelSnapshot, WorkerToPlatformMessage, decode_platform_message,
    encode_worker_message,
};
use tokio::net::{TcpListener, TcpStream};
use tokio_tungstenite_deflate::WebSocketStream;
use tokio_tungstenite_deflate::tungstenite as tungstenite_deflate;
use tower::ServiceExt;
use tungstenite_deflate::Message as WsMessage;
use tungstenite_deflate::client::IntoClientRequest;

use crate::{AdminEntryPolicy, AdminMode, HttpAppConfig, build_http_app, start_http_server};

fn sample_wav(duration_ms: u32) -> Vec<u8> {
    let sample_rate: u32 = 16_000;
    let channels: u16 = 1;
    let bits_per_sample: u16 = 16;
    let byte_rate: u32 = sample_rate * u32::from(channels) * u32::from(bits_per_sample) / 8;
    let data_bytes: u32 = (u64::from(byte_rate) * u64::from(duration_ms) / 1000) as u32;
    let mut out = Vec::with_capacity(44 + 32);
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
    out.extend_from_slice(&[0u8; 32]);
    out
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

fn stt_node_snapshot(models: &[&str]) -> NodeSnapshot {
    let caps = ModelCapabilityMetadata {
        supported_purposes: vec![ModelPurposeKind::AudioTranscription],
        supports_timestamps: true,
        ..Default::default()
    };
    NodeSnapshot {
        hardware: HardwareSnapshot {
            os: "linux".into(),
            arch: "x86_64".into(),
            hostname: Some("stt-bridge-worker".into()),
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
        models: models
            .iter()
            .map(|id| WorkerModelSnapshot {
                engine_id: WorkerEngineId::new("audio.cpp"),
                model_id: WorkerModelId::new(*id),
                install_state: ModelInstallState::Ready,
                capabilities: caps.clone(),
                disk_bytes: 1024,
                shared_blob_bytes: None,
                source: None,
            })
            .collect(),
        capability_slots: vec![CapabilitySlot {
            capability: WorkerCapability::Stt,
            engine_id: Some(WorkerEngineId::new("audio.cpp")),
            total_slots: 2,
            used_slots: 0,
            available_slots: 2,
            loaded_models: models.iter().map(|id| WorkerModelId::new(*id)).collect(),
        }],
        available_capabilities: vec![WorkerCapability::Stt],
    }
}

/// Starts a mock OpenAI-compatible `/v1/chat/completions` server that inspects
/// the declared `media[0].path` and `media[0].text` in the Media Understanding
/// user prompt and returns a valid Media Report citing the original audio artifact.
async fn start_mock_text_llm() -> (SocketAddr, Arc<AtomicUsize>) {
    let calls = Arc::new(AtomicUsize::new(0));
    let state = Arc::clone(&calls);

    let app = Router::new()
        .route(
            "/v1/chat/completions",
            post(
                |State(counter): State<Arc<AtomicUsize>>, Json(body): Json<Value>| async move {
                    counter.fetch_add(1, Ordering::SeqCst);
                    // Extract the declared source path & transcript text from the last user message.
                    let user_content = body["messages"]
                        .as_array()
                        .and_then(|msgs| msgs.iter().rev().find(|m| m["role"] == "user"))
                        .and_then(|m| {
                            m["content"].as_str().map(str::to_owned).or_else(|| {
                                m["content"].as_array().and_then(|blocks| {
                                    blocks
                                        .iter()
                                        .find_map(|b| b["text"].as_str().map(str::to_owned))
                                })
                            })
                        })
                        .unwrap_or_default();
                    let parsed: Value = serde_json::from_str(&user_content).unwrap_or_default();
                    let source_path = parsed["media"][0]["path"]
                        .as_str()
                        .unwrap_or("stravia://artifacts/missing");
                    let transcript_text = parsed["media"][0]["text"].as_str().unwrap_or("");

                    let report = json!({
                        "answer": format!("Summary of [{source_path}]: {transcript_text}"),
                        "artifacts": [{ "path": source_path }],
                        "limitations": []
                    });
                    Json(json!({
                        "id": "chatcmpl-mock-stt-bridge",
                        "object": "chat.completion",
                        "created": 1_700_000_000,
                        "model": "text-llm",
                        "choices": [{
                            "index": 0,
                            "message": {
                                "role": "assistant",
                                "content": report.to_string(),
                            },
                            "finish_reason": "stop"
                        }],
                        "usage": {
                            "prompt_tokens": 50,
                            "completion_tokens": 25,
                            "total_tokens": 75
                        }
                    }))
                },
            ),
        )
        .with_state(state);

    let listener = TcpListener::bind("127.0.0.1:0")
        .await
        .expect("bind mock llm");
    let addr = listener.local_addr().expect("local addr");
    tokio::spawn(async move {
        let _ = axum::serve(listener, app).await;
    });
    (addr, calls)
}

async fn send_json(
    app: &Router,
    token: &str,
    method: &str,
    uri: &str,
    body: Option<Value>,
) -> (StatusCode, Value) {
    let mut builder = Request::builder()
        .method(method)
        .uri(uri)
        .header("authorization", format!("Bearer {token}"));
    let req = if let Some(json_body) = body {
        builder = builder.header("content-type", "application/json");
        builder
            .body(Body::from(serde_json::to_vec(&json_body).unwrap()))
            .unwrap()
    } else {
        builder.body(Body::empty()).unwrap()
    };
    let resp = app.clone().oneshot(req).await.expect("oneshot");
    let status = resp.status();
    let bytes = axum::body::to_bytes(resp.into_body(), 4 * 1024 * 1024)
        .await
        .expect("body bytes");
    let val = serde_json::from_slice(&bytes).unwrap_or_else(|_| json!({}));
    (status, val)
}

#[tokio::test]
async fn admin_http_media_understanding_audio_stt_bridge_roundtrip_and_409_blockers()
-> anyhow::Result<()> {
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
    let admin_entry = AdminEntryPolicy::new(&["https://strict-admin.example.com".to_owned()], &[])?;
    let app = build_http_app(
        gateway.clone(),
        HttpAppConfig {
            admin_auth,
            admin_mode: AdminMode::Desktop,
            admin_entry,
            desktop_cors_origins: Vec::new(),
            proxy_cors_origins: Vec::new(),
            serve_embedded_webui: false,
            extensions: Default::default(),
        },
    );

    // Seed a text provider + inference route + worker + STT route.
    let provider = gateway
        .storage
        .providers()
        .create(CreateProviderRecord {
            name: "Text Provider".into(),
            vendor: Some("custom".into()),
            protocol: "openai-compatible".into(),
            base_url: "https://example.com/v1".into(),
            preset_key: None,
            channel: Some("default".into()),
            models_source: None,
            static_models: None,
            api_key: "sk-test".into(),
            adapter_credentials: r#"{"apiKey":"sk-test"}"#.into(),
            vendor_options: "{}".into(),
            auth_mode: "apikey".into(),
            proxy_mode: "none".into(),
        })
        .await?;
    gateway
        .admin()
        .create_manual_provider_model(
            &provider.id,
            "text-llm",
            CreateManualProviderModel {
                metadata: json!({
                    "id": "text-llm",
                    "reasoning_efforts": ["medium"],
                    "modalities": { "input": ["text"], "output": ["text"] }
                }),
                template_id: None,
            },
        )
        .await?;
    let text_route = gateway
        .admin()
        .create_model(CreateRoute {
            purpose: RoutePurpose::Inference,
            model_id: "text-route".into(),
            display_name: Some("Text Route".into()),
            balance: Some("traffic_equalization".into()),
            targets: vec![CreateTarget {
                provider_id: provider.id.clone(),
                worker_id: None,
                worker_engine_id: None,
                model: "text-llm".into(),
                enabled: true,
                priority: None,
                first_token_timeout_ms: None,
                target_retry_budget: None,
                target_cooldown_ms: None,
                max_queue_wait_ms: None,
                config_mode: None,
                thinking_level_map: Vec::new(),
            }],
            default_thinking_level: Some(ThinkingLevel::Medium),
            billing: None,
        })
        .await?;

    let worker = gateway
        .storage
        .workers()
        .create_worker(CreateWorker {
            deployment_mode: DeploymentMode::Remote,
            name: "http-stt-worker".into(),
            notes: String::new(),
            tags: Vec::new(),
            admin_state: WorkerAdminState::Active,
            node_policy: NodePolicy::default(),
            cost_config_json: None,
        })
        .await?;
    let caps = ModelCapabilityMetadata {
        supported_purposes: vec![ModelPurposeKind::AudioTranscription],
        ..Default::default()
    };
    gateway
        .storage
        .workers()
        .sync_worker_models(
            &worker.id,
            &[stravia_worker::ReportedWorkerModel {
                engine_id: "audio.cpp".into(),
                model_id: "whisper-v3".into(),
                install_state: ModelInstallState::Ready,
                capabilities: caps,
                disk_bytes: 1024,
                last_reported_at: 1_000,
                source: None,
            }],
            1_000,
        )
        .await?;
    let stt_route = gateway
        .admin()
        .create_model(CreateRoute {
            purpose: RoutePurpose::AudioTranscription,
            model_id: "whisper-stt".into(),
            display_name: Some("Whisper STT".into()),
            balance: Some("traffic_equalization".into()),
            targets: vec![CreateTarget {
                provider_id: String::new(),
                worker_id: Some(worker.id.clone()),
                worker_engine_id: Some("audio.cpp".into()),
                model: "whisper-v3".into(),
                enabled: true,
                priority: None,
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

    // 1. GET /api/v1/media-understanding returns default native_inference + eligible_stt_routes.
    let (status, body) = send_json(&app, &token, "GET", "/api/v1/media-understanding", None).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(body["data"]["audio"]["mode"], "native_inference");
    assert_eq!(body["data"]["audio"]["state"], "disabled");
    assert_eq!(
        body["data"]["audio"]["eligible_stt_routes"][0]["id"],
        stt_route.id.as_str()
    );

    // 2. PUT /api/v1/media-understanding/audio with non-STT route -> 400.
    let (status, err_body) = send_json(
        &app,
        &token,
        "PUT",
        "/api/v1/media-understanding/audio",
        Some(json!({"revision":body["data"]["audio"]["revision"],
            "enabled": true,
            "mode": "stt_bridge",
            "stt_route_id": text_route.id.as_str(),
            "model_id": text_route.id.as_str(),
            "thinking_level": "medium"
        })),
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert_eq!(
        err_body["code"],
        "MEDIA_UNDERSTANDING_STT_ROUTE_UNAVAILABLE"
    );

    // 3. PUT /api/v1/media-understanding/audio with valid stt_bridge config -> 200 Available.
    let (status, saved) = send_json(
        &app,
        &token,
        "PUT",
        "/api/v1/media-understanding/audio",
        Some(json!({"revision":body["data"]["audio"]["revision"],
            "enabled": true,
            "mode": "stt_bridge",
            "stt_route_id": stt_route.id.as_str(),
            "model_id": text_route.id.as_str(),
            "thinking_level": "medium",
            "default_language": "en",
            "max_audio_duration_sec": 300
        })),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(saved["data"]["audio"]["mode"], "stt_bridge");
    assert_eq!(saved["data"]["audio"]["state"], "available");
    assert_eq!(
        saved["data"]["audio"]["stt_route_id"],
        stt_route.id.as_str()
    );

    // 4. DELETE /api/v1/models/{stt_route} -> 409 resource_in_use with blockers[].
    let (status, conflict) = send_json(
        &app,
        &token,
        "DELETE",
        &format!("/api/v1/models/{}", stt_route.model_id),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::CONFLICT);
    assert_eq!(conflict["code"], "resource_in_use");
    let blockers = conflict["blockers"].as_array().expect("blockers array");
    assert!(
        !blockers.is_empty(),
        "expected non-empty blockers[], got {conflict}"
    );
    assert_eq!(blockers[0]["kind"], "media_understanding_audio_stt");

    Ok(())
}

#[tokio::test]
async fn audio_understanding_stt_bridge_e2e_cache_miss_hit_route_switch_and_isolation()
-> anyhow::Result<()> {
    stravia_core::test_support::enable_shared_test_cache();
    let tmp = tempfile::tempdir()?;
    let (llm_addr, llm_calls) = start_mock_text_llm().await;

    let gateway = GatewayBuilder::new(GatewayConfig {
        data_dir: tmp.path().to_path_buf(),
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

    // Enroll and connect Mock Worker advertising two STT models (`whisper-a`, `whisper-b`).
    let worker = gateway
        .storage
        .workers()
        .create_worker(CreateWorker {
            deployment_mode: DeploymentMode::Remote,
            name: "e2e-stt-worker".into(),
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

    let mut ws = ws_connect(server.local_addr(), &worker_bearer).await;
    let hello = WorkerToPlatformMessage::Hello(Box::new(Hello {
        protocol_version: ProtocolVersion::CURRENT,
        supported_features: WorkerControlPlaneConfig::default().supported_features,
        runtime_id: RuntimeId::new("rt-e2e-stt"),
        worker_software_version: "0.7.10".into(),
        snapshot: stt_node_snapshot(&["whisper-a", "whisper-b"]),
        active_task_ids: Vec::new(),
        completed_unacked_task_ids: Vec::new(),
        active_ext_sessions: Vec::new(),
        active_download_jobs: Vec::new(),
    }));
    ws.send(WsMessage::Text(encode_worker_message(&hello)?.into()))
        .await?;
    let ack = ws.next().await.expect("hello ack")?;
    assert!(matches!(
        decode_platform_message(ack.to_text()?)?,
        PlatformToWorkerMessage::HelloAck(_)
    ));
    tokio::time::sleep(Duration::from_millis(50)).await;

    // Background mock worker loop counting STT invocations and returning verbose_json segments.
    let worker_calls = Arc::new(AtomicUsize::new(0));
    let worker_calls_bg = Arc::clone(&worker_calls);
    let worker_task = tokio::spawn(async move {
        while let Some(Ok(msg)) = ws.next().await {
            let Ok(text) = msg.to_text() else {
                continue;
            };
            let Ok(PlatformToWorkerMessage::TaskSubmit(submit)) = decode_platform_message(text)
            else {
                continue;
            };
            let count = worker_calls_bg.fetch_add(1, Ordering::SeqCst) + 1;
            let body = json!({
                "text": format!("transcript-run-{count}"),
                "duration": 4.2,
                "segments": [
                    { "id": 0, "start": 0.0, "end": 4.2, "text": format!("transcript-run-{count}") }
                ]
            });
            let finished = WorkerToPlatformMessage::TaskFinished(Box::new(TaskFinished {
                task_id: submit.task_id,
                outcome: TaskOutcome::Succeeded {
                    output: TaskResultOutput::Inline {
                        payload: body,
                        content_type: Some("application/json".into()),
                    },
                    usage: TaskUsageMetrics {
                        audio_duration_ms: Some(4200),
                        ..Default::default()
                    },
                },
            }));
            if let Ok(frame) = encode_worker_message(&finished) {
                let _ = ws.send(WsMessage::Text(frame.into())).await;
            }
        }
    });

    // Create Mock Text LLM Provider + Inference Route + two STT Routes (`stt-route-a`, `stt-route-b`).
    let provider = gateway
        .storage
        .providers()
        .create(CreateProviderRecord {
            name: "Mock Text LLM".into(),
            vendor: Some("custom".into()),
            protocol: "openai-compatible".into(),
            base_url: format!("http://{llm_addr}/v1"),
            preset_key: None,
            channel: Some("default".into()),
            models_source: None,
            static_models: None,
            api_key: "sk-mock".into(),
            adapter_credentials: r#"{"apiKey":"sk-mock"}"#.into(),
            vendor_options: "{}".into(),
            auth_mode: "apikey".into(),
            proxy_mode: "none".into(),
        })
        .await?;
    gateway
        .admin()
        .create_manual_provider_model(
            &provider.id,
            "text-llm",
            CreateManualProviderModel {
                metadata: json!({
                    "id": "text-llm",
                    "reasoning_efforts": ["medium"],
                    "modalities": { "input": ["text"], "output": ["text"] }
                }),
                template_id: None,
            },
        )
        .await?;
    let text_route = gateway
        .admin()
        .create_model(CreateRoute {
            purpose: RoutePurpose::Inference,
            model_id: "text-analysis".into(),
            display_name: Some("Text Analysis".into()),
            balance: Some("traffic_equalization".into()),
            targets: vec![CreateTarget {
                provider_id: provider.id.clone(),
                worker_id: None,
                worker_engine_id: None,
                model: "text-llm".into(),
                enabled: true,
                priority: None,
                first_token_timeout_ms: None,
                target_retry_budget: None,
                target_cooldown_ms: None,
                max_queue_wait_ms: None,
                config_mode: None,
                thinking_level_map: Vec::new(),
            }],
            default_thinking_level: Some(ThinkingLevel::Medium),
            billing: None,
        })
        .await?;

    let make_stt_route = |route_name: &str, model_name: &str| CreateRoute {
        purpose: RoutePurpose::AudioTranscription,
        model_id: route_name.into(),
        display_name: Some(route_name.into()),
        balance: Some("traffic_equalization".into()),
        targets: vec![CreateTarget {
            provider_id: String::new(),
            worker_id: Some(worker.id.clone()),
            worker_engine_id: Some("audio.cpp".into()),
            model: model_name.into(),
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
        billing: None,
    };
    let stt_route_a = gateway
        .admin()
        .create_model(make_stt_route("stt-route-a", "whisper-a"))
        .await?;
    let stt_route_b = gateway
        .admin()
        .create_model(make_stt_route("stt-route-b", "whisper-b"))
        .await?;

    // Configure audio-understanding in stt_bridge mode pointing to stt_route_a + text_route.
    gateway
        .admin()
        .update_media_understanding_config(
            stravia_media::MediaKind::Audio,
            stravia_media::admin::MediaUnderstandingConfigUpdate {
                enabled: true,
                model_id: Some(text_route.id.clone().into()),
                thinking_level: Some(ThinkingLevel::Medium),
                mode: Some(stravia_media::AudioUnderstandingMode::SttBridge),
                stt_route_id: Some(stt_route_a.id.clone().into()),
                ..Default::default()
            },
        )
        .await?;

    // Create an API key with rpm_limit = 1 to verify hidden STT does NOT double-count Root RPM.
    let api_key = gateway
        .admin()
        .create_api_key(CreateApiKey {
            project_id: None,
            name: "stt-bridge-caller".into(),
            key: None,
            rpm_limit: Some(1),
            spend_limit: None,
            spend_reset_policy: None,
            history_recall_enabled: false,
            transparent_injection_enabled: true,
            expires_at: None,
        })
        .await?;
    let principal = Principal::new(api_key.id.clone());

    // Ingest a valid WAV audio artifact.
    let wav = sample_wav(4200);
    let source_art = gateway
        .artifact_store()
        .expect("artifact store")
        .ingest(
            &principal,
            "audio/wav",
            Some(wav.len() as u64),
            stravia_runtime_contract::artifact::bytes_stream(Bytes::from(wav)),
            Duration::from_secs(3600),
        )
        .await?;

    let input = MediaUnderstandingInput {
        prompt: "What was said in this recording?".into(),
        artifacts: vec![MediaArtifactInput {
            artifact_id: source_art.id.clone(),
        }],
        previous_turn_id: None,
    };

    let service = gateway
        .media_understanding_service()
        .await
        .expect("media service");

    // 1st call -> Cache MISS: invokes Worker ONCE, feeds timestamped transcript to text LLM.
    let first = service
        .execute_until(
            principal.clone(),
            stravia_media::MediaKind::Audio,
            input.clone(),
            CancellationToken::new(),
            Instant::now() + Duration::from_secs(30),
        )
        .await?;
    assert_eq!(worker_calls.load(Ordering::SeqCst), 1);
    assert_eq!(llm_calls.load(Ordering::SeqCst), 1);
    assert!(
        first
            .report
            .answer
            .contains("[00:00 - 00:04] transcript-run-1"),
        "expected timestamped transcript in LLM report answer, got: {}",
        first.report.answer
    );
    // report.artifacts MUST ONLY cite the original audio source Artifact, NEVER the internal derivative!
    assert_eq!(first.report.artifacts.len(), 1);
    assert_eq!(first.report.artifacts[0].artifact_id, source_art.id);

    // 2nd identical call -> Cache HIT: ZERO second Worker call!
    let second = service
        .execute_until(
            principal.clone(),
            stravia_media::MediaKind::Audio,
            input.clone(),
            CancellationToken::new(),
            Instant::now() + Duration::from_secs(30),
        )
        .await?;
    assert_eq!(
        worker_calls.load(Ordering::SeqCst),
        1,
        "2nd identical call must hit audio_transcript_derivatives cache with zero duplicate STT calls"
    );
    assert_eq!(llm_calls.load(Ordering::SeqCst), 2);
    assert!(second.report.answer.contains("transcript-run-1"));
    assert_eq!(second.report.artifacts[0].artifact_id, source_art.id);

    // 3rd call after switching stt_route_id -> stt_route_b: Cache MISS -> re-transcribes!
    gateway
        .admin()
        .update_media_understanding_config(
            stravia_media::MediaKind::Audio,
            stravia_media::admin::MediaUnderstandingConfigUpdate {
                enabled: true,
                model_id: Some(text_route.id.clone().into()),
                thinking_level: Some(ThinkingLevel::Medium),
                mode: Some(stravia_media::AudioUnderstandingMode::SttBridge),
                stt_route_id: Some(stt_route_b.id.clone().into()),
                ..Default::default()
            },
        )
        .await?;
    let third = service
        .execute_until(
            principal.clone(),
            stravia_media::MediaKind::Audio,
            input,
            CancellationToken::new(),
            Instant::now() + Duration::from_secs(30),
        )
        .await?;
    assert_eq!(
        worker_calls.load(Ordering::SeqCst),
        2,
        "switching stt_route_id must trigger a fresh transcription"
    );
    assert!(third.report.answer.contains("transcript-run-2"));
    assert_eq!(third.report.artifacts[0].artifact_id, source_art.id);

    worker_task.abort();
    Ok(())
}
