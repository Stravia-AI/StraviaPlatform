use super::*;
use serde_json::{Value, json};

const MODEL: &str = "skip-injection";
pub(super) const HEADER: &str = "X-Stravia-Skip-Injection";

async fn test_gateway() -> (Gateway, tempfile::TempDir) {
    let directory = tempfile::tempdir().unwrap();
    let gateway = Gateway::new(crate::config::GatewayConfig {
        data_dir: directory.path().to_owned(),
        ..Default::default()
    })
    .await
    .unwrap();
    (gateway, directory)
}

pub(super) async fn injection_authorization(gateway: &Gateway) -> HeaderValue {
    let key = gateway
        .admin()
        .create_api_key(crate::db::models::CreateApiKey {
            key: None,
            name: "Plugin client".into(),
            rpm_limit: None,
            expires_at: None,
            project_id: None,
            history_recall_enabled: true,
            transparent_injection_enabled: true,
            spend_reset_policy: None,
            spend_limit: None,
        })
        .await
        .expect("create plugin key");
    bearer_headers(&key.token)[header::AUTHORIZATION].clone()
}

pub(super) const INVALID: &[&[&str]] = &[
    &[""],
    &[" 	"],
    &[",web_search"],
    &["web_search,"],
    &["web_search, 	, history_recall"],
    &["web_search", ""],
    &["web_search", "not_a_capability"],
    &["Web_Search"],
    &["web_search.QUERY"],
    &["web_search.*"],
    &["media_generation;image"],
    &["history_recall\u{a0}"],
    &["*,web_search"],
    &["media_understanding", "*"],
];

pub(super) fn assert_invalid(body: &Value) {
    assert_eq!(body["error"]["code"], "invalid_skip_injection", "{body}");
    let message = body["error"]["message"].as_str().expect("format guidance");
    assert!(message.contains("web_search.query"), "{message}");
    assert!(!message.contains("not_a_capability"));
}

async fn chat(gateway: &Gateway, authorization: &HeaderValue, fields: &[&str], stream: bool) {
    let mut request = Request::post("/v1/chat/completions")
        .header(header::CONTENT_TYPE, "application/json")
        .header(header::AUTHORIZATION, authorization.clone());
    for field in fields {
        request = request.header(HEADER, *field);
    }
    let body = json!({
        "model": MODEL,
        "stream": stream,
        "messages": [{"role":"user", "content":"hello"}],
        "tools": [{"type":"function", "function": {
            "name":"WebSearch", "description":"history_recall", "parameters":{"type":"object"}
        }}]
    });
    let response = crate::proxy::server::create_router(gateway.clone())
        .oneshot(request.body(Body::from(body.to_string())).unwrap())
        .await
        .expect("chat response");
    let status = response.status();
    let bytes = to_bytes(response.into_body(), usize::MAX).await.unwrap();
    let text = String::from_utf8_lossy(&bytes);
    assert_eq!(status, StatusCode::OK, "{text}");
    assert!(text.contains("delivered"), "{text}");
}

fn assert_chat_tools(request: &str, history: Option<bool>) {
    let (head, body) = request.split_once("\r\n\r\n").unwrap();
    assert!(
        !head
            .to_ascii_lowercase()
            .contains("x-stravia-skip-injection")
    );
    let body: Value = serde_json::from_str(body).unwrap();
    let tools = body["tools"].as_array().expect("client tools");
    assert!(
        tools
            .iter()
            .any(|tool| tool["function"]["name"] == "WebSearch")
    );
    let read = tools
        .iter()
        .find(|tool| tool["function"]["name"] == "StraviaRead");
    assert_eq!(
        read.map(|tool| tool["function"]["description"]
            .as_str()
            .unwrap()
            .contains("stravia://history/")),
        history,
        "{tools:?}"
    );
}

#[tokio::test]
async fn skip_injection_merges_all_fields_without_persisting_or_forwarding_them() {
    let (url, _, requests) =
        serve_openai_sequence_with_requests(vec![openai_response("delivered"); 4]).await;
    let (gateway, directory) = test_gateway().await;
    configure_route(&gateway, MODEL, &[url]).await;
    let authorization = injection_authorization(&gateway).await;
    let fields = [
        " history_recall\t,web_search.query, history_recall ",
        "web_search, web_search.fetch, media_understanding.image, media_understanding.audio",
        "media_understanding, media_generation, media_generation.image, media_generation.speech",
    ];
    chat(&gateway, &authorization, &[], false).await;
    chat(&gateway, &authorization, &fields, true).await;
    chat(&gateway, &authorization, &["*", "*"], false).await;
    chat(&gateway, &authorization, &[], false).await;
    {
        let requests = requests.lock();
        assert_eq!(requests.len(), 4);
        assert_chat_tools(&requests[0], Some(true));
        assert_chat_tools(&requests[1], Some(false));
        assert_chat_tools(&requests[2], None);
        assert_chat_tools(&requests[3], Some(true));
    }
    close_test_gateway(gateway, directory).await;
}

#[tokio::test]
async fn skip_injection_http_retry_preserves_mask_without_forwarding_header() {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}/v1", listener.local_addr().unwrap());
    let upstream = tokio::spawn(async move {
        let (mut first, initial) = accept_test_inference_request(&listener).await;
        first
            .write_all(b"HTTP/1.1 500 Internal Server Error\r\nContent-Length: 2\r\nConnection: close\r\n\r\n{}")
            .await
            .unwrap();
        drop(first);
        let (mut second, retry) = accept_test_inference_request(&listener).await;
        write_test_openai_response(&mut second, &retry, openai_response("delivered")).await;
        [initial, retry]
    });
    let (gateway, directory) = test_gateway().await;
    configure_route(&gateway, MODEL, &[url]).await;
    set_target_retry_budget(&gateway, MODEL, 1).await;
    let authorization = injection_authorization(&gateway).await;
    chat(&gateway, &authorization, &["history_recall"], false).await;
    for request in upstream.await.unwrap() {
        assert_chat_tools(&request, Some(false));
    }
    close_test_gateway(gateway, directory).await;
}

#[tokio::test]
async fn skip_injection_is_local_on_websocket_to_http_fallback() {
    use axum::middleware::{Next, from_fn};

    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}/v1", listener.local_addr().unwrap());
    let attempts = Arc::new(parking_lot::Mutex::new(Vec::new()));
    let capture = attempts.clone();
    let app = Router::new()
        .route(
            "/v1/responses",
            get(connection_limit_websocket_handler).post(connection_limit_http_handler),
        )
        .layer(from_fn(move |request: Request<Body>, next: Next| {
            capture.lock().push((
                request.method().clone(),
                request.headers().contains_key(HEADER),
            ));
            async move { next.run(request).await }
        }))
        .with_state(ConnectionLimitFixture {
            websocket_requests: Arc::default(),
            http_requests: Arc::default(),
        });
    let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    let (gateway, directory) = test_gateway().await;
    configure_route_with_protocol(&gateway, MODEL, &[url], "openai", "open-responses").await;
    set_target_retry_budget(&gateway, MODEL, 1).await;
    let authorization = injection_authorization(&gateway).await;
    let response = crate::proxy::server::create_router(gateway.clone())
        .oneshot(
            Request::post("/v1/responses")
                .header(header::CONTENT_TYPE, "application/json")
                .header(header::AUTHORIZATION, authorization)
                .header(HEADER, "*")
                .body(Body::from(
                    json!({"model":MODEL, "input":"hello"}).to_string(),
                ))
                .unwrap(),
        )
        .await
        .unwrap();
    let status = response.status();
    let bytes = to_bytes(response.into_body(), usize::MAX).await.unwrap();
    let text = String::from_utf8_lossy(&bytes);
    assert_eq!(status, StatusCode::OK, "{text}");
    assert!(text.contains("http fallback"), "{text}");
    assert_eq!(
        attempts.lock().as_slice(),
        &[
            (axum::http::Method::GET, false),
            (axum::http::Method::POST, false)
        ]
    );
    server.abort();
    close_test_gateway(gateway, directory).await;
}

#[tokio::test]
async fn malformed_skip_injection_rejects_entire_declaration_before_upstream() {
    let (base_url, calls) = serve_openai_response(200, openai_response("unexpected")).await;
    let (gateway, directory) = test_gateway().await;
    configure_route(&gateway, MODEL, &[base_url]).await;
    let authorization = injection_authorization(&gateway).await;
    let router = crate::proxy::server::create_router(gateway.clone());
    for fields in INVALID {
        let mut request = Request::post("/v1/responses")
            .header(header::CONTENT_TYPE, "application/json")
            .header(header::AUTHORIZATION, authorization.clone());
        for field in *fields {
            request = request.header(HEADER, HeaderValue::from_bytes(field.as_bytes()).unwrap());
        }
        let response = router
            .clone()
            .oneshot(
                request
                    .body(Body::from(
                        json!({"model":MODEL,"input":"hello"}).to_string(),
                    ))
                    .expect("request"),
            )
            .await
            .expect("response");
        assert_eq!(response.status(), StatusCode::BAD_REQUEST, "{fields:?}");
        let bytes = to_bytes(response.into_body(), usize::MAX).await.unwrap();
        assert_invalid(&serde_json::from_slice(&bytes).unwrap());
    }
    assert_eq!(calls.load(Ordering::SeqCst), 0);
    drop(router);
    close_test_gateway(gateway, directory).await;
}
