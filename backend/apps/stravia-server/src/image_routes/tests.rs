use axum::body::{Body, to_bytes};
use axum::http::{Request, StatusCode, header};
use serde_json::{Value, json};
use stravia_core::Gateway;
use stravia_core::admin::identity::AdminAuth;
use stravia_core::config::GatewayConfig;
use stravia_core::db::models::{
    CreateApiKey, CreateProvider, CreateRoute, CreateTarget, ProviderCredentialInput,
    ProviderSourceInput, RoutePurpose,
};
use stravia_core::provider_models::CreateManualProviderModel;
use tower::ServiceExt;

use crate::{AdminEntryPolicy, AdminMode, HttpAppConfig, build_http_app};

/// Valid 1x1 RGBA PNG encoded in base64 and raw bytes.
const TINY_PNG_BASE64: &str =
    "iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAQAAAC1HAwCAAAAC0lEQVR42mNk+A8AAQUBAScY42YAAAAASUVORK5CYII=";
const TINY_PNG_BYTES: &[u8] = &[
    0x89, 0x50, 0x4E, 0x47, 0x0D, 0x0A, 0x1A, 0x0A, 0x00, 0x00, 0x00, 0x0D, 0x49, 0x48, 0x44, 0x52,
    0x00, 0x00, 0x00, 0x01, 0x00, 0x00, 0x00, 0x01, 0x08, 0x04, 0x00, 0x00, 0x00, 0xB5, 0x1C, 0x0C,
    0x02, 0x00, 0x00, 0x00, 0x0B, 0x49, 0x44, 0x41, 0x54, 0x78, 0xDA, 0x63, 0x64, 0xF8, 0x0F, 0x00,
    0x01, 0x05, 0x01, 0x01, 0x27, 0x18, 0xE3, 0x66, 0x00, 0x00, 0x00, 0x00, 0x49, 0x45, 0x4E, 0x44,
    0xAE, 0x42, 0x60, 0x82,
];

struct ImageRouteFixture {
    _data_dir: tempfile::TempDir,
    gateway: Gateway,
    app: axum::Router,
    api_key: String,
}

async fn setup_fixture() -> ImageRouteFixture {
    let data_dir = tempfile::tempdir().expect("temp data dir");
    let config = GatewayConfig {
        data_dir: data_dir.path().to_path_buf(),
        ..Default::default()
    };
    let gateway = Gateway::new(config).await.expect("gateway init");
    let provider = gateway
        .admin()
        .create_provider(CreateProvider {
            name: Some("Test Provider".into()),
            source: ProviderSourceInput::Custom {
                vendor: "custom".into(),
                channel: "default".into(),
                protocol: Some("openai-compatible".into()),
                base_url: "http://127.0.0.1:9/v1".into(),
                models_source: None,
                static_models: None,
            },
            credential: ProviderCredentialInput::ApiKey {
                value: "upstream-secret".into(),
            },
            vendor_options: Default::default(),
            proxy_mode: "none".into(),
        })
        .await
        .expect("provider");

    for (upstream, modalities) in [
        ("chat-upstream", json!({"input":["text"],"output":["text"]})),
        (
            "img-upstream",
            json!({"input":["text","image"],"output":["image"]}),
        ),
    ] {
        gateway
            .admin()
            .create_manual_provider_model(
                &provider.id,
                upstream,
                CreateManualProviderModel {
                    metadata: json!({
                        "id": upstream,
                        "name": upstream,
                        "modalities": modalities,
                    }),
                    template_id: None,
                },
            )
            .await
            .expect("manual model");
    }

    for (model_id, purpose, upstream) in [
        ("chat-route", RoutePurpose::Inference, "chat-upstream"),
        ("img-route", RoutePurpose::ImageGeneration, "img-upstream"),
    ] {
        gateway
            .admin()
            .create_model(CreateRoute {
                purpose,
                model_id: model_id.into(),
                display_name: None,
                balance: Some("traffic_equalization".into()),
                targets: vec![CreateTarget {
                    provider_id: provider.id.clone(),
                    worker_id: None,
                    worker_engine_id: None,
                    model: upstream.into(),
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
            })
            .await
            .expect("create route");
    }

    let api_key = gateway
        .admin()
        .create_api_key(CreateApiKey {
            key: None,
            name: "Image Client Key".into(),
            rpm_limit: None,
            expires_at: None,
            mcp_access_enabled: false,
            transparent_injection_enabled: false,
            transparent_injections: Default::default(),
            allow_all_models: Some(true),
            model_ids: Vec::new(),
            spend_limit: None,
        })
        .await
        .expect("api key");

    let admin_auth = AdminAuth::new(gateway.storage.clone());
    let app = build_http_app(
        gateway.clone(),
        HttpAppConfig {
            admin_auth,
            admin_mode: AdminMode::Server,
            admin_entry: AdminEntryPolicy::default(),
            desktop_cors_origins: Vec::new(),
            proxy_cors_origins: Vec::new(),
            serve_embedded_webui: false,
            extensions: Default::default(),
        },
    );

    ImageRouteFixture {
        _data_dir: data_dir,
        gateway,
        app,
        api_key: api_key.token,
    }
}

async fn read_json(response: axum::response::Response) -> (StatusCode, Value) {
    let status = response.status();
    let bytes = to_bytes(response.into_body(), usize::MAX)
        .await
        .expect("read body");
    let json = serde_json::from_slice(&bytes).expect("valid json body");
    (status, json)
}

#[tokio::test]
async fn openai_images_generations_validates_auth_params_and_route_purpose() {
    let fixture = setup_fixture().await;

    // 1. Missing API key -> 401
    let response = fixture
        .app
        .clone()
        .oneshot(
            Request::post("/v1/images/generations")
                .header(header::CONTENT_TYPE, "application/json")
                .body(Body::from(
                    json!({"model":"img-route","prompt":"a red cube"}).to_string(),
                ))
                .unwrap(),
        )
        .await
        .unwrap();
    let (status, body) = read_json(response).await;
    assert_eq!(status, StatusCode::UNAUTHORIZED);
    assert_eq!(body["error"]["code"], "missing_api_key");

    // 2. Invalid count n=11 -> 400
    let response = fixture
        .app
        .clone()
        .oneshot(
            Request::post("/v1/images/generations")
                .header(header::CONTENT_TYPE, "application/json")
                .header(header::AUTHORIZATION, format!("Bearer {}", fixture.api_key))
                .body(Body::from(
                    json!({"model":"img-route","prompt":"a red cube","n":11}).to_string(),
                ))
                .unwrap(),
        )
        .await
        .unwrap();
    let (status, body) = read_json(response).await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert_eq!(body["error"]["param"], "n");

    // 3. Inference route used on /v1/images/generations -> 400 purpose mismatch
    let response = fixture
        .app
        .clone()
        .oneshot(
            Request::post("/v1/images/generations")
                .header(header::CONTENT_TYPE, "application/json")
                .header(header::AUTHORIZATION, format!("Bearer {}", fixture.api_key))
                .body(Body::from(
                    json!({"model":"chat-route","prompt":"a red cube"}).to_string(),
                ))
                .unwrap(),
        )
        .await
        .unwrap();
    let (status, body) = read_json(response).await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert!(
        body["error"]["message"]
            .as_str()
            .unwrap()
            .contains("expected 'image_generation'")
    );

    // 4. GET /v1/models exposes img-route with stravia:purpose
    let response = fixture
        .app
        .clone()
        .oneshot(
            Request::get("/v1/models")
                .header(header::AUTHORIZATION, format!("Bearer {}", fixture.api_key))
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    let (status, body) = read_json(response).await;
    assert_eq!(status, StatusCode::OK);
    let data = body["data"].as_array().expect("models array");
    let img_entry = data
        .iter()
        .find(|entry| entry["id"] == "img-route")
        .expect("img-route should be listed in /v1/models");
    assert_eq!(img_entry["stravia:purpose"], "image_generation");
}

#[tokio::test]
async fn openai_images_edits_parses_multipart_and_rejects_mask_and_overflow() {
    let fixture = setup_fixture().await;
    let png = TINY_PNG_BYTES;

    // 1. Multipart with mask -> 400 unsupported_parameter
    let boundary = "----StraviaTestBoundary123";
    let mut multipart = Vec::new();
    for (name, value) in [("model", "img-route"), ("prompt", "remove tree")] {
        multipart.extend_from_slice(
            format!(
                "--{boundary}\r\nContent-Disposition: form-data; name=\"{name}\"\r\n\r\n{value}\r\n"
            )
            .as_bytes(),
        );
    }
    multipart.extend_from_slice(
        format!(
            "--{boundary}\r\nContent-Disposition: form-data; name=\"image\"; filename=\"ref.png\"\r\nContent-Type: image/png\r\n\r\n"
        )
        .as_bytes(),
    );
    multipart.extend_from_slice(png);
    multipart.extend_from_slice(
        format!(
            "\r\n--{boundary}\r\nContent-Disposition: form-data; name=\"mask\"; filename=\"mask.png\"\r\nContent-Type: image/png\r\n\r\n"
        )
        .as_bytes(),
    );
    multipart.extend_from_slice(png);
    multipart.extend_from_slice(format!("\r\n--{boundary}--\r\n").as_bytes());

    let response = fixture
        .app
        .clone()
        .oneshot(
            Request::post("/v1/images/edits")
                .header(
                    header::CONTENT_TYPE,
                    format!("multipart/form-data; boundary={boundary}"),
                )
                .header(header::AUTHORIZATION, format!("Bearer {}", fixture.api_key))
                .body(Body::from(multipart))
                .unwrap(),
        )
        .await
        .unwrap();
    let (status, body) = read_json(response).await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert_eq!(body["error"]["code"], "unsupported_parameter");
    assert_eq!(body["error"]["param"], "mask");

    // 2. JSON edit with 6 reference images -> 400 limit exceeded
    let data_uri = format!("data:image/png;base64,{TINY_PNG_BASE64}");
    let response = fixture
        .app
        .clone()
        .oneshot(
            Request::post("/v1/images/edits")
                .header(header::CONTENT_TYPE, "application/json")
                .header(header::AUTHORIZATION, format!("Bearer {}", fixture.api_key))
                .body(Body::from(
                    json!({
                        "model": "img-route",
                        "prompt": "combine all",
                        "image": [data_uri, data_uri, data_uri, data_uri, data_uri, data_uri]
                    })
                    .to_string(),
                ))
                .unwrap(),
        )
        .await
        .unwrap();
    let (status, body) = read_json(response).await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert!(body["error"]["message"].as_str().unwrap().contains("5"));
}

#[tokio::test]
async fn gemini_image_route_validates_auth_and_inline_data_limit_on_generate_and_stream() {
    let fixture = setup_fixture().await;
    let png_b64 = TINY_PNG_BASE64;

    // 1. Missing API key on Gemini image route -> 401 UNAUTHENTICATED
    let response = fixture
        .app
        .clone()
        .oneshot(
            Request::post("/v1beta/models/img-route:generateContent")
                .header(header::CONTENT_TYPE, "application/json")
                .body(Body::from(
                    json!({
                        "contents": [{"role": "user", "parts": [{"text": "draw a mountain"}]}]
                    })
                    .to_string(),
                ))
                .unwrap(),
        )
        .await
        .unwrap();
    let (status, body) = read_json(response).await;
    assert_eq!(status, StatusCode::UNAUTHORIZED);
    assert_eq!(body["error"]["status"], "UNAUTHENTICATED");

    // 2. >5 inlineData parts on :streamGenerateContent -> 400 INVALID_ARGUMENT
    let mut parts = vec![json!({"text": "wash all"})];
    for _ in 0..6 {
        parts.push(json!({"inlineData": {"mimeType": "image/png", "data": png_b64}}));
    }
    let response = fixture
        .app
        .clone()
        .oneshot(
            Request::post(format!(
                "/v1beta/models/img-route:streamGenerateContent?key={}",
                fixture.api_key
            ))
            .header(header::CONTENT_TYPE, "application/json")
            .body(Body::from(
                json!({
                    "contents": [{"role": "user", "parts": parts}]
                })
                .to_string(),
            ))
            .unwrap(),
        )
        .await
        .unwrap();
    let (status, body) = read_json(response).await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert_eq!(body["error"]["status"], "INVALID_ARGUMENT");
    assert!(body["error"]["message"].as_str().unwrap().contains("5"));

    // Keep gateway alive cleanly.
    drop(fixture.gateway);
}
