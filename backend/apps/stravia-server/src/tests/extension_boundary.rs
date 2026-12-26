use std::net::SocketAddr;

use axum::{
    Extension, Json, Router,
    body::{Body, to_bytes},
    extract::ConnectInfo,
    http::{Request, StatusCode, header},
    routing::{get, post},
};
use serde_json::{Value, json};
use stravia_api_contract::{AdminOriginContext, CommitState, ErrorEnvelope, RequestOrigin};
use tower::ServiceExt;

use super::{desktop_gateway_and_token, gateway_and_token};
use crate::{AdminEntryPolicy, AdminMode, MountedHttpRoutes};

#[tokio::test]
async fn server_origin_tracks_only_trusted_transport_metadata() {
    let routes = Router::new().route(
        "/entry",
        get(
            |Extension(origin): Extension<RequestOrigin>,
             Extension(context): Extension<AdminOriginContext>| async move {
                assert!(context.allows_origin_header(Some(origin.as_str())));
                origin.as_str().to_owned()
            },
        ),
    );
    let (app, _, _dir) = gateway_and_token(
        MountedHttpRoutes::default().with_extra_public_routes(routes),
        AdminMode::Server,
        AdminEntryPolicy::new(&[], &["192.0.2.0/24".into()]).unwrap(),
    )
    .await;
    for (peer, origin, expected) in [
        ("198.51.100.1:1", "http://local", true),
        ("198.51.100.1:1", "https://admin.example", false),
        ("192.0.2.1:1", "https://admin.example", true),
        ("192.0.2.1:1", "http://admin.example", false),
        ("192.0.2.1:1", "https://admin.example:443", false),
    ] {
        let request = Request::builder()
            .uri("/api/v1/entry")
            .extension(ConnectInfo(peer.parse::<SocketAddr>().unwrap()))
            .header(header::HOST, "local:80")
            .header("x-forwarded-proto", "https")
            .header("x-forwarded-host", "admin.example:443")
            .header(header::UPGRADE, "h2c, WebSocket")
            .header(header::ORIGIN, origin)
            .body(Body::empty())
            .unwrap();
        let response = app.clone().oneshot(request).await.unwrap();
        if expected {
            assert_eq!(response.status(), StatusCode::OK);
            assert_eq!(to_bytes(response.into_body(), 128).await.unwrap(), origin);
        } else {
            assert_eq!(response.status(), StatusCode::FORBIDDEN);
        }
    }
    let request = Request::builder()
        .uri("/api/v1/entry")
        .extension(ConnectInfo("192.0.2.1:1".parse::<SocketAddr>().unwrap()))
        .header(header::HOST, "local")
        .header("x-forwarded-proto", "https,http")
        .header("x-forwarded-host", "admin.example")
        .body(Body::empty())
        .unwrap();
    assert_eq!(
        app.oneshot(request).await.unwrap().status(),
        StatusCode::FORBIDDEN
    );
}

#[tokio::test]
async fn desktop_ws_guard_applies_to_both_route_classes_only_on_upgrade() {
    let routes = MountedHttpRoutes::default()
        .with_extra_public_routes(Router::new().route("/open", get(|| async { "open" })))
        .with_extra_admin_routes(Router::new().route("/private", get(|| async { "private" })));
    let (app, token, _dir) = desktop_gateway_and_token(routes).await;
    for path in ["/api/v1/open", "/api/v1/private"] {
        for (origins, allowed) in [
            (vec![], false),
            (vec!["tauri://localhost"], true),
            (vec!["http://tauri.localhost"], true),
            (vec!["https://tauri.localhost"], false),
            (vec!["tauri://localhost", "tauri://localhost"], false),
            (vec!["*"], false),
        ] {
            let mut request = Request::builder()
                .uri(path)
                .header(header::UPGRADE, "websocket");
            if path.ends_with("private") {
                request = request.header(header::AUTHORIZATION, format!("Bearer {token}"));
            }
            for origin in origins {
                request = request.header(header::ORIGIN, origin);
            }
            let response = app
                .clone()
                .oneshot(request.body(Body::empty()).unwrap())
                .await
                .unwrap();
            assert_eq!(
                response.status(),
                if allowed {
                    StatusCode::OK
                } else {
                    StatusCode::FORBIDDEN
                }
            );
        }
    }
    let response = app
        .oneshot(
            Request::builder()
                .uri("/api/v1/open")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::OK);
}

#[tokio::test]
async fn extensions_keep_typed_errors_and_hide_unstructured_failures() {
    let typed = ErrorEnvelope {
        field: Some("id".into()),
        params: Some(json!({"count":2})),
        blockers: Some(vec![json!({"id":1})]),
        commit_state: CommitState::Partial,
        retryable: true,
        ..ErrorEnvelope::new("PARTIAL", "Reload first.")
    };
    let expected = serde_json::to_value(typed).unwrap();
    let body = expected.clone();
    let routes = MountedHttpRoutes::default()
        .with_extra_admin_routes(Router::new().route(
            "/typed",
            get(move || async move { (StatusCode::SERVICE_UNAVAILABLE, Json(body)) }),
        ))
        .with_extra_public_routes(
            Router::new()
                .route("/deny", get(|| async { StatusCode::FORBIDDEN }))
                .route("/down", get(|| async { StatusCode::SERVICE_UNAVAILABLE }))
                .route(
                    "/failed",
                    post(|| async { (StatusCode::INTERNAL_SERVER_ERROR, "private detail") }),
                )
                .route("/invalid", post(|Json(_): Json<Value>| async {})),
        );
    let (app, token, _dir) = desktop_gateway_and_token(routes).await;
    let docs = app
        .clone()
        .oneshot(
            Request::builder()
                .uri("/api/v1/openapi.json")
                .header(header::AUTHORIZATION, format!("Bearer {token}"))
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(docs.status(), StatusCode::OK);
    let body = to_bytes(docs.into_body(), 16 * 1024 * 1024).await.unwrap();
    let [("admin", admin), ..] = crate::operations::documents(None).unwrap() else {
        panic!("missing admin document")
    };
    assert_eq!(
        serde_json::from_slice::<Value>(&body).unwrap(),
        serde_json::to_value(admin).unwrap()
    );
    for (path, method, status, code) in [
        ("typed", "GET", 503, "PARTIAL"),
        ("deny", "GET", 403, "FORBIDDEN"),
        ("down", "GET", 503, "INTERNAL_ERROR"),
        ("failed", "POST", 500, "INTERNAL_ERROR"),
        ("invalid", "POST", 400, "BAD_REQUEST"),
    ] {
        let request = Request::builder()
            .uri(format!("/api/v1/{path}"))
            .method(method)
            .header(header::AUTHORIZATION, format!("Bearer {token}"))
            .header(header::CONTENT_TYPE, "application/json")
            .body(Body::from("{"))
            .unwrap();
        let response = app.clone().oneshot(request).await.unwrap();
        assert_eq!(response.status(), status);
        let bytes = to_bytes(response.into_body(), 4096).await.unwrap();
        let error: ErrorEnvelope = serde_json::from_slice(&bytes).unwrap();
        assert_eq!(error.code, code);
        assert!(!String::from_utf8_lossy(&bytes).contains("private detail"));
        if path == "typed" {
            assert_eq!(serde_json::from_slice::<Value>(&bytes).unwrap(), expected);
        }
        if path == "failed" {
            assert!(matches!(error.commit_state, CommitState::Unknown));
        }
    }
}
