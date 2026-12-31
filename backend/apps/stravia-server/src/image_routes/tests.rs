use axum::body::{Body, to_bytes};
use axum::http::{Request, StatusCode, header};
use serde_json::{Value, json};
use stravia_admin::GatewayAdminExt;
use stravia_admin::identity::AdminAuth;
use stravia_core::Gateway;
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
    setup_fixture_at("http://127.0.0.1:9/v1").await
}

pub(crate) async fn seed_catalog_routes(gateway: &Gateway, base_url: &str) -> String {
    let provider = gateway
        .admin()
        .create_provider(CreateProvider {
            name: Some("Test Provider".into()),
            source: ProviderSourceInput::Custom {
                vendor: "minimax".into(),
                channel: "default".into(),
                protocol: None,
                base_url: base_url.into(),
                models_source: None,
                static_models: None,
            },
            credential: ProviderCredentialInput::ApiKey {
                value: "upstream-secret".into(),
            },
            vendor_options: Default::default(),
            rpm_limit: None,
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
        (
            "h3-alias",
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
                        "capabilities": [if upstream == "chat-upstream" { "infer" } else { "media_image" }],
                        "selector": (upstream == "h3-alias").then_some("MiniMax-H3-Image"),
                    }),
                    template_id: None,
                },
            )
            .await
            .expect("manual model");
    }

    for (model_id, purpose, targets) in [
        (
            "chat-route",
            RoutePurpose::Inference,
            &[("chat-upstream", 0)][..],
        ),
        (
            "img-route",
            RoutePurpose::ImageGeneration,
            &[("img-upstream", 1)][..],
        ),
        (
            "img-mixed",
            RoutePurpose::ImageGeneration,
            &[("img-upstream", 1), ("h3-alias", 0)][..],
        ),
    ] {
        gateway
            .admin()
            .create_model(CreateRoute {
                purpose,
                model_id: model_id.into(),
                display_name: None,
                balance: Some("traffic_equalization".into()),
                targets: targets
                    .iter()
                    .map(|&(upstream, priority)| CreateTarget {
                        provider_id: provider.id.clone(),
                        worker_id: None,
                        worker_engine_id: None,
                        model: upstream.into(),
                        enabled: true,
                        priority: Some(priority),
                        first_token_timeout_ms: None,
                        target_retry_budget: None,
                        target_cooldown_ms: None,
                        max_queue_wait_ms: None,
                        config_mode: None,
                        thinking_level_map: Vec::new(),
                    })
                    .collect(),
                default_thinking_level: None,
                billing: None,
            })
            .await
            .expect("create route");
    }

    provider.id
}

async fn setup_fixture_at(base_url: &str) -> ImageRouteFixture {
    let data_dir = tempfile::tempdir().expect("temp data dir");
    let config = GatewayConfig {
        data_dir: data_dir.path().to_path_buf(),
        ..Default::default()
    };
    let gateway = Gateway::new(config).await.expect("gateway init");
    seed_catalog_routes(&gateway, base_url).await;
    let api_key = gateway
        .admin()
        .create_api_key(CreateApiKey {
            project_id: None,
            key: None,
            name: "Image Client Key".into(),
            rpm_limit: None,
            expires_at: None,
            history_recall_enabled: false,
            transparent_injection_enabled: false,
            spend_limit: None,
            spend_reset_policy: None,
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

    // 4. Direct image discovery does not require the project tool switch.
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
    assert_eq!(img_entry["stravia"]["purpose"], "image_generation");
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
    assert_eq!(body["error"]["code"], "reference_image_limit_exceeded");
    assert!(
        body["error"]["message"]
            .as_str()
            .unwrap()
            .contains("maximum: 5")
    );

    // 3. transparent + output_format=jpeg -> 400 invalid_request_error on output_format
    let response = fixture
        .app
        .clone()
        .oneshot(
            Request::post("/v1/images/generations")
                .header(header::CONTENT_TYPE, "application/json")
                .header(header::AUTHORIZATION, format!("Bearer {}", fixture.api_key))
                .body(Body::from(
                    json!({
                        "model": "img-route",
                        "prompt": "transparent icon",
                        "background": "transparent",
                        "output_format": "jpeg"
                    })
                    .to_string(),
                ))
                .unwrap(),
        )
        .await
        .unwrap();
    let (status, body) = read_json(response).await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert_eq!(body["error"]["type"], "invalid_request_error");
    assert_eq!(body["error"]["param"], "output_format");

    // 4. transparent background against minimax-only route -> 400 unsupported_parameter on background
    let response = fixture
        .app
        .clone()
        .oneshot(
            Request::post("/v1/images/generations")
                .header(header::CONTENT_TYPE, "application/json")
                .header(header::AUTHORIZATION, format!("Bearer {}", fixture.api_key))
                .body(Body::from(
                    json!({
                        "model": "img-route",
                        "prompt": "transparent icon",
                        "background": "transparent",
                        "output_format": "png"
                    })
                    .to_string(),
                ))
                .unwrap(),
        )
        .await
        .unwrap();
    let (status, body) = read_json(response).await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert_eq!(body["error"]["code"], "unsupported_parameter");
    assert_eq!(body["error"]["param"], "background");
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

#[tokio::test]
async fn image_reference_count_routes_only_to_compatible_targets() {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base_url = format!("http://{}/v1", listener.local_addr().unwrap());
    let (tx, mut requests) = tokio::sync::mpsc::unbounded_channel();
    let upstream = axum::Router::new().route(
        "/v1/images/edits",
        axum::routing::post(move |axum::Json(body): axum::Json<Value>| {
            let tx = tx.clone();
            async move {
                tx.send(body).unwrap();
                axum::Json(json!({"data":[{"b64_json": TINY_PNG_BASE64}], "output_format":"png"}))
            }
        }),
    );
    let upstream = tokio::spawn(async move { axum::serve(listener, upstream).await.unwrap() });
    let fixture = setup_fixture_at(&base_url).await;
    let data_uri = format!("data:image/png;base64,{TINY_PNG_BASE64}");

    for (count, model) in [
        (5, "img-upstream"),
        (6, "MiniMax-H3-Image"),
        (16, "MiniMax-H3-Image"),
    ] {
        let response = fixture
            .app
            .clone()
            .oneshot(
                Request::post("/v1/images/edits")
                    .header(header::CONTENT_TYPE, "application/json")
                    .header(header::AUTHORIZATION, format!("Bearer {}", fixture.api_key))
                    .body(Body::from(
                        json!({
                            "model": "img-mixed", "prompt": "combine the images",
                            "image": vec![&data_uri; count - 1],
                            "images": [{"image_url": &data_uri}],
                            "response_format": "b64_json"
                        })
                        .to_string(),
                    ))
                    .unwrap(),
            )
            .await
            .unwrap();
        let (status, body) = read_json(response).await;
        assert_eq!(status, StatusCode::OK, "{body}");
        let wire = requests.try_recv().unwrap();
        assert_eq!(wire["model"], model);
        assert_eq!(wire["images"].as_array().unwrap().len(), count);
    }

    let boundary = "----ImageReferenceBoundary";
    let mut multipart = format!("--{boundary}\r\nContent-Disposition: form-data; name=\"model\"\r\n\r\nimg-mixed\r\n--{boundary}\r\nContent-Disposition: form-data; name=\"prompt\"\r\n\r\ncombine the images\r\n--{boundary}\r\nContent-Disposition: form-data; name=\"response_format\"\r\n\r\nb64_json\r\n").into_bytes();
    for _ in 0..6 {
        multipart.extend_from_slice(format!("--{boundary}\r\nContent-Disposition: form-data; name=\"image[]\"; filename=\"ref.png\"\r\nContent-Type: image/png\r\n\r\n").as_bytes());
        multipart.extend_from_slice(TINY_PNG_BYTES);
        multipart.extend_from_slice(b"\r\n");
    }
    multipart.extend_from_slice(format!("--{boundary}--\r\n").as_bytes());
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
    assert_eq!(status, StatusCode::OK, "{body}");
    let wire = requests.try_recv().unwrap();
    assert_eq!(wire["model"], "MiniMax-H3-Image");
    assert_eq!(wire["images"].as_array().unwrap().len(), 6);

    for count in [6, 17] {
        let mut parts = vec![json!({"text":"combine the images"})];
        parts.extend(
            (0..count)
                .map(|_| json!({"inlineData": {"mimeType":"image/png", "data":TINY_PNG_BASE64}})),
        );
        let response = fixture
            .app
            .clone()
            .oneshot(
                Request::post("/v1beta/models/img-mixed:generateContent")
                    .header(header::CONTENT_TYPE, "application/json")
                    .header(header::AUTHORIZATION, format!("Bearer {}", fixture.api_key))
                    .body(Body::from(
                        json!({"contents": [{"role":"user", "parts":parts}]}).to_string(),
                    ))
                    .unwrap(),
            )
            .await
            .unwrap();
        let (status, body) = read_json(response).await;
        if count == 6 {
            assert_eq!(status, StatusCode::OK, "{body}");
            let wire = requests.try_recv().unwrap();
            assert_eq!(wire["model"], "MiniMax-H3-Image");
            assert_eq!(wire["images"].as_array().unwrap().len(), count);
        } else {
            assert_eq!(status, StatusCode::BAD_REQUEST, "{body}");
            assert!(
                body["error"]["message"]
                    .as_str()
                    .unwrap()
                    .contains("maximum: 16")
            );
            assert!(
                requests.try_recv().is_err(),
                "must not call any upstream on overflow"
            );
        }
    }
    let quota = fixture.gateway.instance_window_status().await.unwrap();
    assert_eq!(quota.total, 5);
    upstream.abort();
}
