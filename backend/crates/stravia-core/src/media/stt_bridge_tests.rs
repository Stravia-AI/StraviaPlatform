use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::{Duration, Instant};

use async_trait::async_trait;
use bytes::Bytes;
use stravia_media::admin::AudioUnderstandingMode;
use stravia_media::host::{AudioSttBridgeHost, SttBridgeAudioConfig};
use stravia_media::{
    ExecutionLocation, MediaOffloadError, MediaPreprocessCapability, MediaPreprocessOutcome,
    MediaPreprocessRequest, MediaPreprocessorBackend, OffloadPolicy, execute_with_offload_policy,
};
use stravia_runtime_contract::artifact::{ArtifactId, ArtifactRef};
use stravia_runtime_contract::thinking::ThinkingLevel;
use stravia_runtime_contract::{CancellationToken, Principal};
use stravia_worker_contract::{
    DeploymentMode, ModelCapabilityMetadata, ModelInstallState, ModelPurposeKind, NodePolicy,
    WorkerAdminState,
};

use crate::Gateway;
use crate::config::GatewayConfig;
use crate::db::models::{CreateProviderRecord, CreateRoute, CreateTarget, RoutePurpose};
use crate::provider_models::CreateManualProviderModel;
use crate::storage::AudioTranscriptDerivativeStore;
use stravia_worker::{CreateWorker, ReportedWorkerModel, UpsertAudioTranscriptDerivative};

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

async fn setup_gateway_with_routes(
    dir: &tempfile::TempDir,
) -> (
    Gateway,
    crate::db::models::RouteConfig,
    crate::db::models::RouteConfig,
) {
    let gateway = Gateway::builder(GatewayConfig {
        data_dir: dir.path().to_path_buf(),
        ..Default::default()
    })
    .build()
    .await
    .expect("Gateway");
    let admin = gateway.admin();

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
        .await
        .expect("provider");

    admin
        .create_manual_provider_model(
            &provider.id,
            "text-llm",
            CreateManualProviderModel {
                metadata: serde_json::json!({
                    "id": "text-llm",
                    "reasoning_efforts": ["medium"],
                    "modalities": { "input": ["text"], "output": ["text"] }
                }),
                template_id: None,
            },
        )
        .await
        .expect("text provider model");

    let text_route = admin
        .create_model(CreateRoute {
            purpose: RoutePurpose::Inference,
            model_id: "text-analysis-route".into(),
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
        .await
        .expect("text route");

    let worker = gateway
        .storage
        .workers()
        .create_worker(CreateWorker {
            deployment_mode: DeploymentMode::Remote,
            name: "STT Worker".into(),
            notes: String::new(),
            tags: Vec::new(),
            admin_state: WorkerAdminState::Active,
            node_policy: NodePolicy::default(),
            cost_config_json: None,
        })
        .await
        .expect("worker");

    let stt_caps = ModelCapabilityMetadata {
        supported_purposes: vec![ModelPurposeKind::AudioTranscription],
        supports_timestamps: true,
        ..Default::default()
    };
    gateway
        .storage
        .workers()
        .sync_worker_models(
            &worker.id,
            &[ReportedWorkerModel {
                engine_id: "audio.cpp".into(),
                model_id: "whisper-v3".into(),
                install_state: ModelInstallState::Ready,
                capabilities: stt_caps,
                disk_bytes: 1024,
                last_reported_at: 1_000,
                source: None,
            }],
            1_000,
        )
        .await
        .expect("sync worker models");

    let stt_route = admin
        .create_model(CreateRoute {
            purpose: RoutePurpose::AudioTranscription,
            model_id: "whisper-stt-route".into(),
            display_name: Some("Whisper STT".into()),
            balance: Some("traffic_equalization".into()),
            targets: vec![CreateTarget {
                provider_id: Default::default(),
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
        .await
        .expect("stt route");

    (gateway, text_route, stt_route)
}

#[tokio::test]
async fn artifact_deletion_cascades_audio_transcript_derivatives_in_sqlite_and_memory() {
    let dir = tempfile::tempdir().expect("tempdir");
    let gateway = Gateway::builder(GatewayConfig {
        data_dir: dir.path().to_path_buf(),
        ..Default::default()
    })
    .build()
    .await
    .expect("Gateway");
    let principal = Principal::new("key-cascade");
    let store = gateway.artifact_store.as_ref().expect("artifact store");

    let wav = sample_wav(1000);
    let source = store
        .ingest(
            &principal,
            "audio/wav",
            Some(wav.len() as u64),
            stravia_runtime_contract::artifact::bytes_stream(Bytes::from(wav)),
            Duration::from_secs(3600),
        )
        .await
        .expect("source artifact");
    let deriv = store
        .ingest(
            &principal,
            "text/plain; charset=utf-8",
            Some(11),
            stravia_runtime_contract::artifact::bytes_stream(Bytes::from_static(b"hello world")),
            Duration::from_secs(3600),
        )
        .await
        .expect("derivative artifact");

    let principal_key = principal.continuation_key();
    gateway
        .storage
        .audio_transcript_derivatives()
        .insert_ignore(UpsertAudioTranscriptDerivative {
            source_artifact_id: source.id.as_str().to_owned(),
            stt_route_id: "stt-r1".into(),
            params_hash: "hash-1".into(),
            principal: principal_key.clone(),
            derivative_artifact_id: deriv.id.as_str().to_owned(),
            audio_duration_ms: Some(1000),
            created_at: 1000,
        })
        .await
        .expect("insert derivative");

    assert!(
        gateway
            .storage
            .audio_transcript_derivatives()
            .find_derivative(&principal_key, source.id.as_str(), "stt-r1", "hash-1")
            .await
            .expect("find")
            .is_some()
    );

    // Deleting the source artifact in SQLite triggers FK ON DELETE CASCADE on audio_transcript_derivatives.
    let pool = gateway._sqlite_pool.as_ref().expect("sqlite pool");
    let mut tx = pool.begin_write().await.expect("write tx");
    sqlx::query("DELETE FROM artifacts WHERE id = ?")
        .bind(source.id.as_str())
        .execute(&mut *tx)
        .await
        .expect("delete source artifact");
    tx.commit().await.expect("commit delete");
    assert!(
        gateway
            .storage
            .audio_transcript_derivatives()
            .find_derivative(&principal_key, source.id.as_str(), "stt-r1", "hash-1")
            .await
            .expect("find after delete")
            .is_none(),
        "SQLite FK ON DELETE CASCADE must remove derivative row when source artifact is deleted"
    );

    // MemoryStorage delete_by_artifact removes matching rows by source or derivative ID.
    let mem = crate::storage::MemoryStorage::new(Vec::new(), Vec::new(), Vec::new());
    mem.insert_ignore(UpsertAudioTranscriptDerivative {
        source_artifact_id: "art-src-mem".into(),
        stt_route_id: "stt-r1".into(),
        params_hash: "h1".into(),
        principal: "p1".into(),
        derivative_artifact_id: "art-drv-mem".into(),
        audio_duration_ms: Some(500),
        created_at: 2000,
    })
    .await
    .expect("mem insert");
    assert_eq!(mem.delete_by_artifact("art-src-mem").await.expect("del"), 1);
    assert!(
        mem.find_derivative("p1", "art-src-mem", "stt-r1", "h1")
            .await
            .expect("mem find")
            .is_none()
    );
}

#[tokio::test]
async fn stt_bridge_preflight_rejects_aiff_and_exceeded_duration_before_worker_call() {
    let dir = tempfile::tempdir().expect("tempdir");
    let (gateway, _text_route, stt_route) = setup_gateway_with_routes(&dir).await;
    let principal = Principal::new("key-preflight");
    let store = gateway.artifact_store.as_ref().expect("artifact store");
    let host = crate::media::stt_bridge::GatewayAudioSttBridgeHost(gateway.clone());

    // 1. AIFF is accepted by audio-understanding container list, but NOT by STT 9-format allowlist.
    let aiff_bytes = b"FORM\x00\x00\x00\x20AIFFCOMM\x00\x00\x00\x12\x00\x01\x00\x00".to_vec();
    let aiff_art = store
        .ingest(
            &principal,
            "audio/aiff",
            Some(aiff_bytes.len() as u64),
            stravia_runtime_contract::artifact::bytes_stream(Bytes::from(aiff_bytes)),
            Duration::from_secs(600),
        )
        .await
        .expect("aiff artifact");
    let cfg = SttBridgeAudioConfig {
        mode: AudioUnderstandingMode::SttBridge,
        stt_route_id: Some(stt_route.id.clone().into()),
        default_language: None,
        default_prompt: None,
        max_audio_duration_sec: Some(10),
    };
    let err = host
        .transcribe_source(
            &principal,
            &ArtifactRef {
                id: aiff_art.id,
                mime_type: "audio/aiff".into(),
                size: aiff_art.size,
            },
            &cfg,
            CancellationToken::new(),
            Instant::now() + Duration::from_secs(30),
        )
        .await
        .expect_err("aiff must fail preflight in stt_bridge");
    assert_eq!(err.code, "stt_format_unsupported");

    // 2. WAV with 30s header duration exceeds max_audio_duration_sec = 10 -> fails fast.
    let long_wav = sample_wav(30_000);
    let wav_art = store
        .ingest(
            &principal,
            "audio/wav",
            Some(long_wav.len() as u64),
            stravia_runtime_contract::artifact::bytes_stream(Bytes::from(long_wav)),
            Duration::from_secs(600),
        )
        .await
        .expect("wav artifact");
    let err = host
        .transcribe_source(
            &principal,
            &ArtifactRef {
                id: wav_art.id,
                mime_type: "audio/wav".into(),
                size: wav_art.size,
            },
            &cfg,
            CancellationToken::new(),
            Instant::now() + Duration::from_secs(30),
        )
        .await
        .expect_err("duration > max_audio_duration_sec must fail fast");
    assert_eq!(err.code, "audio_duration_exceeded");
}

#[tokio::test]
async fn custom_media_preprocessor_backend_seam_is_wired_via_gateway_builder() {
    struct MockMediaBackend {
        calls: AtomicUsize,
    }

    #[async_trait]
    impl MediaPreprocessorBackend for MockMediaBackend {
        async fn is_worker_available(&self, _capability: MediaPreprocessCapability) -> bool {
            true
        }

        async fn offload(
            &self,
            request: MediaPreprocessRequest,
            _cancellation: CancellationToken,
            _deadline: Instant,
        ) -> Result<MediaPreprocessOutcome, MediaOffloadError> {
            self.calls.fetch_add(1, Ordering::SeqCst);
            Ok(MediaPreprocessOutcome {
                execution_location: ExecutionLocation::RemoteWorker,
                worker_id: Some("wrk-media-seam".into()),
                fallback_reason: None,
                payload: serde_json::json!({ "offloaded": request.capability.as_str() }),
            })
        }
    }

    let dir_default = tempfile::tempdir().expect("tempdir");
    let default_gw = Gateway::builder(GatewayConfig {
        data_dir: dir_default.path().to_path_buf(),
        ..Default::default()
    })
    .build()
    .await
    .expect("default gateway");
    assert!(
        !default_gw
            .media_preprocessor_backend()
            .is_worker_available(MediaPreprocessCapability::AudioTranscode)
            .await,
        "CE default NoopMediaPreprocessorBackend must report unavailable"
    );

    let dir_custom = tempfile::tempdir().expect("tempdir");
    let mock = Arc::new(MockMediaBackend {
        calls: AtomicUsize::new(0),
    });
    let custom_gw = Gateway::builder(GatewayConfig {
        data_dir: dir_custom.path().to_path_buf(),
        ..Default::default()
    })
    .media_preprocessor_backend(mock.clone())
    .build()
    .await
    .expect("custom gateway");

    let backend = custom_gw.media_preprocessor_backend();
    assert!(
        backend
            .is_worker_available(MediaPreprocessCapability::AudioTranscode)
            .await
    );
    let outcome = execute_with_offload_policy(
        backend.as_ref(),
        OffloadPolicy::PreferWorker,
        MediaPreprocessRequest {
            principal: Principal::new("key-seam"),
            capability: MediaPreprocessCapability::AudioTranscode,
            source_artifact_id: ArtifactId::new("art_audio"),
            mime_type: "audio/webm".into(),
            size_bytes: 256,
            options: serde_json::json!({}),
        },
        CancellationToken::new(),
        Instant::now() + Duration::from_secs(10),
        || async { panic!("heavy capability must use worker") },
    )
    .await
    .expect("custom seam offload succeeds");
    assert_eq!(mock.calls.load(Ordering::SeqCst), 1);
    assert_eq!(outcome.execution_location, ExecutionLocation::RemoteWorker);
    assert_eq!(outcome.worker_id.as_deref(), Some("wrk-media-seam"));
}
