use std::sync::Arc;

use axum::{body::Body, http::Request};
use serde_json::json;
use stravia_runtime_contract::{CancellationToken, Principal};
use tower::ServiceExt;

use crate::Gateway;
use crate::audio_speech::AudioSpeechService;
use crate::audio_transcription::{
    AudioPartMetadata, AudioTranscriptionFormFields, AudioTranscriptionRequest,
    execute_gateway_transcription,
};
use crate::db::models::{CreateApiKey, RouteConfig, RoutePurpose};
use crate::media_generation::client::ImageGenerationService;
use crate::text_retrieval::{TextEndpoint, TextRetrievalService};

async fn fixture() -> (tempfile::TempDir, Gateway, String, Principal) {
    let dir = tempfile::tempdir().unwrap();
    let gateway = Gateway::builder(crate::config::GatewayConfig {
        test_instance_window_mode: Some("enforce"),
        data_dir: dir.path().into(),
        ..Default::default()
    })
    .build()
    .await
    .unwrap();
    let key = gateway
        .admin()
        .create_api_key(CreateApiKey {
            name: "client admission".into(),
            rpm_limit: Some(1),
            ..Default::default()
        })
        .await
        .unwrap();
    (dir, gateway, key.token, Principal::new(key.id))
}

fn route(model: &str, purpose: RoutePurpose) -> RouteConfig {
    RouteConfig {
        purpose: Some(purpose),
        web_search_bound: false,
        id: model.into(),
        model_id: model.into(),
        display_name: None,
        balance: "traffic_equalization".into(),
        is_enabled: true,
        created_at: String::new(),
        supported_thinking_levels: Vec::new(),
        max_output_tokens: None,
        context_window: None,
        supports_image_input: false,
        supports_remote_compaction: false,
        targets: Vec::new(),
        default_thinking_level: None,
        billing: None,
    }
}

fn assert_slot_available(gw: &Gateway, principal: &Principal) {
    gw.principal_admission
        .acquire(principal, Some(1))
        .expect("rejection must leave the only RPM slot free");
    assert!(gw.principal_admission.acquire(principal, Some(1)).is_err());
}

#[tokio::test]
async fn speech_unknown_route_preserves_root_rpm() {
    let (_dir, gw, key, principal) = fixture().await;
    let request =
        serde_json::from_value(json!({"model":"missing", "input":"hello", "voice":"test"}))
            .unwrap();
    let error = AudioSpeechService::new(gw.clone())
        .execute_http_speech(Some(&key), request, CancellationToken::new())
        .await
        .err()
        .unwrap();
    assert_eq!(error.code, "model_not_found");
    assert_slot_available(&gw, &principal);
}

#[tokio::test]
async fn speech_forbidden_route_preserves_root_rpm() {
    let (_dir, gw, key, principal) = fixture().await;
    let mut tx = gw.sqlite_pool().unwrap().begin_write().await.unwrap();
    sqlx::query("UPDATE projects SET allow_all_models=0")
        .execute(&mut *tx)
        .await
        .unwrap();
    tx.commit().await.unwrap();
    gw.model_cache
        .store(Arc::new(crate::router::RouteCache::from_models(vec![
            route("tts", RoutePurpose::AudioSpeech),
        ])));
    let request =
        serde_json::from_value(json!({"model":"tts", "input":"hello", "voice":"test"})).unwrap();
    let error = AudioSpeechService::new(gw.clone())
        .execute_http_speech(Some(&key), request, CancellationToken::new())
        .await
        .err()
        .unwrap();
    assert_eq!(error.code, "model_not_allowed");
    assert_slot_available(&gw, &principal);
}

#[tokio::test]
async fn image_wrong_purpose_preserves_root_rpm() {
    let (_dir, gw, key, principal) = fixture().await;
    gw.model_cache
        .store(Arc::new(crate::router::RouteCache::from_models(vec![
            route("chat", RoutePurpose::Inference),
        ])));
    let request = serde_json::from_value(json!({"model":"chat", "prompt":"day"})).unwrap();
    let error = ImageGenerationService::new(gw.clone())
        .execute_openai_generate(Some(&key), request, CancellationToken::new())
        .await
        .unwrap_err();
    assert_eq!(error.status_code, 400);
    assert_slot_available(&gw, &principal);
}

async fn http(gw: &Gateway, key: &str, path: &str, body: serde_json::Value) -> u16 {
    crate::proxy::server::create_router(gw.clone())
        .oneshot(
            Request::post(path)
                .header("authorization", format!("Bearer {key}"))
                .header("content-type", "application/json")
                .body(Body::from(body.to_string()))
                .unwrap(),
        )
        .await
        .unwrap()
        .status()
        .as_u16()
}

#[tokio::test]
async fn inference_missing_final_model_preserves_root_rpm() {
    let (_dir, gw, key, principal) = fixture().await;
    let status = http(
        &gw,
        &key,
        "/v1/chat/completions",
        json!({"model":"missing","messages":[{"role":"user","content":"hello"}]}),
    )
    .await;
    assert_eq!(status, 404);
    assert_slot_available(&gw, &principal);
}

#[tokio::test]
async fn inference_window_filling_after_precheck_releases_root_rpm() {
    use std::sync::atomic::{AtomicBool, Ordering};
    let (_dir, mut gw, key, principal) = fixture().await;
    gw.model_cache
        .store(Arc::new(crate::router::RouteCache::from_models(vec![
            route("chat", RoutePurpose::Inference),
        ])));
    fill_window(&gw).await;
    let checked = AtomicBool::new(false);
    gw.set_instance_window_policy(move |_, _| checked.swap(true, Ordering::SeqCst));
    let status = http(
        &gw,
        &key,
        "/v1/chat/completions",
        json!({"model":"chat","messages":[{"role":"user","content":"hello"}]}),
    )
    .await;
    assert_eq!(status, 429);
    assert_slot_available(&gw, &principal);
}

#[tokio::test]
async fn admitted_speech_keeps_rpm_after_dispatch_failure() {
    let (_dir, gw, key, _) = fixture().await;
    gw.model_cache
        .store(Arc::new(crate::router::RouteCache::from_models(vec![
            route("tts", RoutePurpose::AudioSpeech),
        ])));
    let service = AudioSpeechService::new(gw.clone());
    let request =
        || serde_json::from_value(json!({"model":"tts", "input":"hello", "voice":"test"})).unwrap();
    // 缺少 Worker 的失败在正式受理之后，客户端重发应被 RPM 拦住且不能重复计入实例窗口。
    assert!(
        service
            .execute_http_speech(Some(&key), request(), CancellationToken::new())
            .await
            .is_err()
    );
    assert_eq!(gw.instance_window_status().await.unwrap().total, 1);
    let retry = service
        .execute_http_speech(Some(&key), request(), CancellationToken::new())
        .await
        .err()
        .unwrap();
    assert_eq!(retry.code, "rate_limit_exceeded");
    assert_eq!(gw.instance_window_status().await.unwrap().total, 1);
}

#[tokio::test]
async fn search_invalid_input_preserves_root_rpm() {
    let (_dir, gw, key, principal) = fixture().await;
    assert_eq!(
        http(&gw, &key, "/v1/web/search", json!({"query":""})).await,
        400
    );
    assert_slot_available(&gw, &principal);
}

async fn fill_window(gw: &Gateway) {
    let mut tx = gw.sqlite_pool().unwrap().begin_write().await.unwrap();
    sqlx::query("INSERT INTO instance_window_counts SELECT value, $1, 10000 FROM settings WHERE name='instance_id'")
        .bind(chrono::Utc::now().timestamp_millis() - 1000)
        .execute(&mut *tx).await.unwrap();
    tx.commit().await.unwrap();
}

#[tokio::test]
async fn search_full_window_preserves_root_rpm() {
    use crate::db::models::{
        CreateProvider, CreateRoute, CreateTarget, ProviderCredentialInput, ProviderSourceInput,
    };
    let (_dir, gw, key, principal) = fixture().await;
    let admin = gw.admin();
    let provider = admin
        .create_provider(CreateProvider {
            name: Some("local search".into()),
            source: ProviderSourceInput::Custom {
                vendor: "deepseek".into(),
                channel: "default".into(),
                protocol: Some("openai-compatible".into()),
                base_url: "http://127.0.0.1:1".into(),
                models_source: None,
                static_models: None,
            },
            credential: ProviderCredentialInput::ApiKey {
                value: stravia_worker::crypto::new_uuid_v7(),
            },
            vendor_options: Default::default(),
            rpm_limit: None,
            proxy_mode: "none".into(),
        })
        .await
        .unwrap();
    admin.create_manual_provider_model(&provider.id,"deepseek-flash",crate::provider_models::CreateManualProviderModel {
        metadata: json!({"id":"deepseek-flash","modalities":{"input":["text"],"output":["text"]}}),template_id:None
    }).await.unwrap();
    let route = admin
        .create_model(CreateRoute {
            purpose: RoutePurpose::WebSearch,
            model_id: "search".into(),
            display_name: None,
            balance: None,
            targets: vec![CreateTarget {
                provider_id: provider.id,
                worker_id: None,
                worker_engine_id: None,
                model: "deepseek-flash".into(),
                enabled: true,
                priority: None,
                first_token_timeout_ms: None,
                target_retry_budget: None,
                target_cooldown_ms: None,
                max_queue_wait_ms: None,
                config_mode: None,
                thinking_level_map: vec![],
            }],
            default_thinking_level: None,
            billing: None,
        })
        .await
        .unwrap();
    admin
        .update_web_search_config(stravia_web_search::WebSearchConfig {
            enabled: true,
            backend: Some(stravia_web_search::WebSearchBackendDraft::External {
                route_id: Some(route.model_id.into()),
            }),
            ..admin.get_web_search_config().await.unwrap()
        })
        .await
        .unwrap();
    fill_window(&gw).await;
    assert_eq!(
        http(&gw, &key, "/v1/web/search", json!({"query":"example"})).await,
        429
    );
    assert_slot_available(&gw, &principal);
}

#[tokio::test]
async fn transcription_full_window_preserves_root_rpm() {
    let (_dir, gw, key, principal) = fixture().await;
    gw.model_cache
        .store(Arc::new(crate::router::RouteCache::from_models(vec![
            route("stt", RoutePurpose::AudioTranscription),
        ])));
    fill_window(&gw).await;
    let request = AudioTranscriptionRequest {
        request_id: "stt-request".into(),
        fields: AudioTranscriptionFormFields {
            model: "stt".into(),
            ..Default::default()
        },
        audio: AudioPartMetadata {
            field_name: "file".into(),
            filename: None,
            declared_mime: None,
            sniffed_mime: "audio/wav".into(),
            size_bytes: 1,
            estimated_duration_ms: None,
        },
        ephemeral_key: "test-audio".into(),
        sha256: String::new(),
        request_headers: vec![],
    };
    let error = execute_gateway_transcription(&gw, Some(key), request, CancellationToken::new())
        .await
        .err()
        .unwrap();
    assert_eq!(error.error_code(), "instance_window_exhausted");
    assert_slot_available(&gw, &principal);
}

#[tokio::test]
async fn retrieval_no_dispatchable_target_preserves_root_rpm() {
    let (_dir, gw, key, principal) = fixture().await;
    gw.model_cache
        .store(Arc::new(crate::router::RouteCache::from_models(vec![
            route("embedding", RoutePurpose::Embedding),
        ])));
    let result = TextRetrievalService::new(&gw)
        .execute(
            TextEndpoint::Embeddings,
            Some(&key),
            br#"{"model":"embedding","input":"text"}"#,
        )
        .await;
    assert_eq!(result.err().unwrap().status_code, 503);
    assert_slot_available(&gw, &principal);
}
