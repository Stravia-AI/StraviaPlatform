use std::net::SocketAddr;

use crate::extensions::AdminRouteScope;
use axum::{
    Extension, Json, Router,
    body::{Body, to_bytes},
    extract::ConnectInfo,
    http::{Method, Request, StatusCode, Version, header},
    response::Response,
    routing::{any, get, post},
};
use serde_json::{Value, json};
use std::sync::Arc;
use stravia_admin::identity::{
    AdminAction, AdminAuthorizer, AdminPrincipal, AdminResourceRef, AuthError, AuthorizationDenied,
    CredentialChangeResult, SessionTokens,
};
use stravia_api_contract::{AdminOriginContext, CommitState, ErrorEnvelope, RequestOrigin};
use tower::ServiceExt;

use super::{desktop_gateway_and_token, gateway_and_token};
use crate::{AdminEntryPolicy, AdminMode, MountedHttpRoutes};

struct ProjectAdmin;

#[async_trait::async_trait]
impl stravia_admin::identity::AdminAuthProvider for ProjectAdmin {
    fn session_cookie_names(&self) -> &[&str] {
        &["custom_session", "secondary_session"]
    }
    async fn authenticate(&self, token: &str) -> Result<AdminPrincipal, AuthError> {
        match token {
            "expired" => return Err(AuthError::Unauthorized),
            "unavailable" => return Err(AuthError::Storage(anyhow::anyhow!("unavailable"))),
            _ => {}
        }
        Ok(AdminPrincipal {
            user_id: "user".into(),
            session_id: "session".into(),
            username: None,
            roles: vec!["admin".into()],
            project_scopes: Some(vec!["proj_a".into()]),
        })
    }

    async fn login(&self, _: &str, _: &str) -> Result<SessionTokens, AuthError> {
        unreachable!()
    }

    async fn refresh(&self, _: &str) -> Result<SessionTokens, AuthError> {
        unreachable!()
    }

    async fn logout(&self, session: &str) -> Result<(), AuthError> {
        assert_eq!(session, "session");
        Ok(())
    }

    async fn change_credentials(
        &self,
        _: &AdminPrincipal,
        _: &str,
        _: Option<&str>,
        _: Option<&str>,
    ) -> Result<CredentialChangeResult, AuthError> {
        Ok(CredentialChangeResult {
            username: None,
            sessions_revoked: true,
        })
    }
}

struct ResourcePolicy;

#[async_trait::async_trait]
impl AdminAuthorizer for ResourcePolicy {
    async fn authorize(
        &self,
        principal: &AdminPrincipal,
        action: AdminAction,
        target: &AdminResourceRef<'_>,
    ) -> Result<(), AuthorizationDenied> {
        if target.kind == "report" {
            assert_eq!(action, AdminAction::Read);
            assert_eq!(target.project_id, None);
            assert_eq!(target.id, Some("summary"));
            assert!(!principal.is_instance_admin());
            return Ok(());
        }
        assert_eq!(action, AdminAction::Write);
        match target.kind {
            "http_route" => assert_eq!(target.id, Some("/global")),
            "settings" => {
                assert_eq!(target.project_id, None);
                assert!(principal.is_instance_admin());
            }
            "widget" => {
                assert!(matches!(target.project_id, Some("proj_a" | "proj_b")));
                if target.id == Some("locked") {
                    return Err(AuthorizationDenied::forbidden("locked", "Access denied."));
                }
                assert_eq!(target.id, Some("item"));
            }
            kind => panic!("unexpected resource: {kind}"),
        }
        Ok(())
    }
}

#[test]
fn session_cookie_handles_split_fields_and_rejects_ambiguity() {
    use crate::http_auth::cookie;
    let mut headers = axum::http::HeaderMap::new();
    headers.append(
        header::COOKIE,
        "=bad; session= ; x_session=other".parse().unwrap(),
    );
    headers.append(
        header::COOKIE,
        axum::http::HeaderValue::from_bytes(b"note=\x80; session= padded==  ").unwrap(),
    );
    assert_eq!(cookie(&headers, ""), None);
    assert_eq!(cookie(&headers, "session"), Some("padded=="));
    headers.append(header::COOKIE, "session=second".parse().unwrap());
    assert_eq!(cookie(&headers, "session"), None);
    headers.insert(header::COOKIE, "session=one; session=two".parse().unwrap());
    assert_eq!(cookie(&headers, "session"), None);
}

#[tokio::test]
async fn session_cookie_fallback_stops_on_storage_failure_and_clears_root() {
    let routes = MountedHttpRoutes::default().with_admin_auth_provider(Arc::new(ProjectAdmin));
    let (app, token, _dir) = gateway_and_token(
        routes,
        AdminMode::Server,
        AdminEntryPolicy::new(&[], &[]).unwrap(),
    )
    .await;
    let request = |method, path: &str, first: &str| {
        Request::builder()
            .method(method)
            .uri(format!("/api/v1/auth/{path}"))
            .extension(ConnectInfo("127.0.0.1:1".parse::<SocketAddr>().unwrap()))
            .header(header::HOST, "localhost")
            .header(header::ORIGIN, "http://localhost")
            .header(header::CONTENT_TYPE, "application/json")
            .header(crate::http_auth::CSRF_HEADER, "1")
            .header(
                header::COOKIE,
                format!(
                    "custom_session={first}; {}={token}",
                    crate::http_auth::ACCESS_COOKIE
                ),
            )
            .body(Body::from(json!({"current_password":""}).to_string()))
            .unwrap()
    };
    let failed = app
        .clone()
        .oneshot(request(Method::GET, "state", "unavailable"))
        .await
        .unwrap();
    assert_eq!(failed.status(), StatusCode::SERVICE_UNAVAILABLE);
    let state = app
        .clone()
        .oneshot(request(Method::GET, "state", "expired"))
        .await
        .unwrap();
    let body: Value =
        serde_json::from_slice(&to_bytes(state.into_body(), 1024).await.unwrap()).unwrap();
    assert_eq!(body["authenticated"], true);
    for (method, path) in [(Method::POST, "logout"), (Method::PUT, "credentials")] {
        let response = app
            .clone()
            .oneshot(request(method, path, "expired"))
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::NO_CONTENT);
        for name in ["custom_session", "secondary_session"] {
            assert!(
                response
                    .headers()
                    .get_all(header::SET_COOKIE)
                    .iter()
                    .any(|value| {
                        let value = value.to_str().unwrap();
                        value.starts_with(&format!("{name}=; Path=/;"))
                            && value.contains("Max-Age=0")
                    })
            );
        }
    }
}

#[tokio::test]
async fn session_cookie_and_unscoped_resource_use_configured_providers() {
    for custom in [false, true] {
        let mut routes = MountedHttpRoutes::default().with_scoped_admin_routes(
            AdminRouteScope::ResourcePolicy {
                kind: "report",
                id_param: Some("id"),
            },
            Router::new().route("/report/{id}", get(|| async { StatusCode::OK })),
        );
        if custom {
            routes = routes
                .with_admin_auth_provider(Arc::new(ProjectAdmin))
                .with_admin_authorizer(Arc::new(ResourcePolicy));
        }
        let (app, token, _dir) = gateway_and_token(
            routes,
            AdminMode::Server,
            AdminEntryPolicy::new(&[], &[]).unwrap(),
        )
        .await;
        for name in ["custom_session", crate::http_auth::ACCESS_COOKIE] {
            let request = Request::builder()
                .uri("/api/v1/report/summary")
                .extension(ConnectInfo("127.0.0.1:1".parse::<SocketAddr>().unwrap()))
                .header(header::HOST, "localhost")
                .header(header::COOKIE, format!("{name}={token}"))
                .body(Body::empty())
                .unwrap();
            let response = app.clone().oneshot(request).await.unwrap();
            let expected = if custom || name == crate::http_auth::ACCESS_COOKIE {
                StatusCode::OK
            } else {
                StatusCode::UNAUTHORIZED
            };
            assert_eq!(response.status(), expected, "{name} custom={custom}");
        }
    }
}

#[tokio::test]
async fn scoped_sessions_cannot_use_unfiltered_reports_even_with_global_opt_in() {
    struct Allow;
    #[async_trait::async_trait]
    impl AdminAuthorizer for Allow {
        fn allows_unfiltered_reports(&self, _: &AdminPrincipal) -> bool {
            true
        }
        async fn authorize(
            &self,
            _: &AdminPrincipal,
            _: AdminAction,
            _: &AdminResourceRef<'_>,
        ) -> Result<(), AuthorizationDenied> {
            Ok(())
        }
    }
    let routes = MountedHttpRoutes::default()
        .with_admin_auth_provider(Arc::new(ProjectAdmin))
        .with_admin_authorizer(Arc::new(Allow));
    let (app, token, _dir) = desktop_gateway_and_token(routes).await;
    for (method, path) in [
        (Method::GET, "stats/overview"),
        (Method::GET, "stats/projects"),
        (Method::GET, "stats/overview?project_id=default"),
        (Method::GET, "observations/interactions"),
        (Method::GET, "observations/events"),
        (Method::GET, "observations/interactions?project_id=default"),
        (Method::POST, "api-keys?project_id=default"),
        (Method::PATCH, "api-keys/missing?project_id=default"),
        (Method::DELETE, "api-keys/missing?project_id=default"),
        (Method::POST, "api-keys/missing/rotate?project_id=default"),
        (Method::POST, "api-keys/missing/reveal?project_id=default"),
        (
            Method::POST,
            "api-keys/missing/spend/reset?project_id=default",
        ),
        (Method::DELETE, "projects/proj_a"),
        (Method::PATCH, "projects/proj_a"),
        (Method::POST, "projects/proj_a/spend/reset"),
        (Method::POST, "projects"),
        (Method::GET, "projects/default"),
        (Method::PATCH, "projects/default"),
        (Method::POST, "projects/default/spend/reset"),
        (Method::GET, "projects/default/models"),
        (Method::GET, "projects/default/capabilities"),
        (Method::PUT, "projects/default/features/web-fetch"),
        (Method::GET, "projects/default/redaction/custom-rules"),
        (Method::POST, "projects/default/redaction/custom-rules"),
    ] {
        let request = Request::builder()
            .method(method)
            .uri(format!("/api/v1/{path}"))
            .header(header::AUTHORIZATION, format!("Bearer {token}"))
            .body(Body::empty())
            .unwrap();
        assert_eq!(
            app.clone().oneshot(request).await.unwrap().status(),
            StatusCode::FORBIDDEN,
            "{path}"
        );
    }
}

#[tokio::test]
async fn site_redirects_preserve_raw_query_and_only_accept_static_local_paths() {
    for path in [
        "relative",
        "https://invalid.test",
        "//invalid.test",
        "/\\invalid.test",
        "/%2fexample",
        "/a\r\nheader",
        "/../target",
        "/{id}",
        "/x?y",
        "/x#y",
    ] {
        assert!(
            MountedHttpRoutes::default()
                .with_site_redirect(path, "/target")
                .is_err()
        );
        assert!(
            MountedHttpRoutes::default()
                .with_site_redirect("/source", path)
                .is_err()
        );
    }
    for path in [
        "/api/v1/status",
        "/v1/models",
        "/worker/state",
        "/source",
        "/healthz",
        "/readyz",
        "/antigravity",
        "/antigravity/models",
        "/antigravity/other",
    ] {
        assert!(
            MountedHttpRoutes::default()
                .with_site_redirect(path, "/source")
                .is_err()
        );
    }
    let routes = MountedHttpRoutes::default()
        .with_site_redirect("/source", "/target")
        .unwrap();
    assert!(
        routes
            .clone()
            .with_site_redirect("/source", "/other")
            .is_err()
    );
    let (app, _, _dir) = desktop_gateway_and_token(routes).await;
    for (method, query) in [
        (Method::GET, ""),
        (Method::GET, "?a=1&a=%2B+%20&next=%2Fitem%3Fx%3D1"),
        (Method::HEAD, "?n=1&n=2"),
    ] {
        let request = Request::builder()
            .method(method)
            .uri(format!("/source{query}"))
            .body(Body::empty())
            .unwrap();
        let response = app.clone().oneshot(request).await.unwrap();
        assert_eq!(response.status(), StatusCode::FOUND);
        assert_eq!(
            response.headers()[header::LOCATION],
            format!("/target{query}")
        );
        assert_eq!(response.headers()[header::CACHE_CONTROL], "no-store");
    }
    let request = Request::post("/source").body(Body::empty()).unwrap();
    assert_eq!(
        app.oneshot(request).await.unwrap().status(),
        StatusCode::METHOD_NOT_ALLOWED
    );
}

#[tokio::test]
async fn admin_extensions_enforce_instance_project_and_resource_permissions() {
    let ok = post(|| async { StatusCode::OK });
    let routes = MountedHttpRoutes::default()
        .with_admin_authorizer(Arc::new(ResourcePolicy))
        .with_extra_admin_routes(Router::new().route("/global", ok.clone()))
        .with_scoped_admin_routes(
            AdminRouteScope::Resource {
                kind: "settings",
                id_param: None,
                project_param: None,
            },
            Router::new().route("/settings-ext", ok.clone()),
        )
        .with_scoped_admin_routes(
            AdminRouteScope::Resource {
                kind: "widget",
                id_param: Some("id"),
                project_param: Some("project"),
            },
            Router::new()
                .route("/widgets/{project}/{id}", ok.clone())
                .route("/missing-project/{id}", ok.clone())
                .route("/missing-id/{project}", ok),
        );
    for scoped in [true, false] {
        let routes = if scoped {
            routes
                .clone()
                .with_admin_auth_provider(Arc::new(ProjectAdmin))
        } else {
            routes.clone()
        };
        let (app, token, _dir) = desktop_gateway_and_token(routes).await;
        for (path, allowed) in [
            ("global", !scoped),
            ("settings-ext", !scoped),
            ("widgets/proj_%61/item", true),
            ("widgets/proj_b/item?project=proj_a", !scoped),
            ("widgets/proj_a/locked", false),
            ("missing-project/item", false),
            ("missing-id/proj_a", false),
        ] {
            let request = Request::builder()
                .method(Method::POST)
                .uri(format!("/api/v1/{path}"))
                .header(header::AUTHORIZATION, format!("Bearer {token}"))
                .body(Body::empty())
                .unwrap();
            let response = app.clone().oneshot(request).await.unwrap();
            if allowed {
                assert_eq!(response.status(), StatusCode::OK, "{path} scoped={scoped}");
            } else {
                assert_eq!(
                    response.status(),
                    StatusCode::FORBIDDEN,
                    "{path} scoped={scoped}"
                );
                let bytes = to_bytes(response.into_body(), 1024).await.unwrap();
                let error: ErrorEnvelope = serde_json::from_slice(&bytes).unwrap();
                assert_eq!(
                    error.code,
                    if path.ends_with("locked") {
                        "locked"
                    } else {
                        "forbidden"
                    }
                );
            }
        }
    }
}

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
async fn server_admin_extensions_share_strict_write_and_upgrade_origins() {
    let routes = Router::new().route(
        "/secure",
        any(
            |Extension(origin): Extension<RequestOrigin>,
             Extension(context): Extension<AdminOriginContext>| async move {
                assert!(
                    matches!(context, AdminOriginContext::Server(ref entry) if entry == &origin)
                );
                origin.as_str().to_owned()
            },
        ),
    );
    let (app, token, _dir) = gateway_and_token(
        MountedHttpRoutes::default().with_extra_admin_routes(routes),
        AdminMode::Server,
        AdminEntryPolicy::new(&[], &["192.0.2.1".into()]).unwrap(),
    )
    .await;
    for method in [Method::GET, Method::POST] {
        for origin in [
            "https://admin.example",
            "HTTPS://Admin.Example:443/",
            "tauri://localhost",
            "http://tauri.localhost",
        ] {
            let mut request = Request::builder()
                .uri("/api/v1/secure")
                .method(method.clone())
                .extension(ConnectInfo("192.0.2.1:1".parse::<SocketAddr>().unwrap()))
                .header(header::HOST, "local")
                .header("x-forwarded-proto", "https")
                .header("x-forwarded-host", "admin.example:443")
                .header(
                    header::COOKIE,
                    format!("{}={token}", crate::http_auth::ACCESS_COOKIE),
                )
                .header(header::ORIGIN, origin);
            request = if method == Method::GET {
                request.header(header::UPGRADE, "websocket")
            } else {
                request.header(crate::http_auth::CSRF_HEADER, "1")
            };
            let response = app
                .clone()
                .oneshot(request.body(Body::empty()).unwrap())
                .await
                .unwrap();
            if origin == "https://admin.example" {
                assert_eq!(response.status(), StatusCode::OK);
                assert_eq!(to_bytes(response.into_body(), 128).await.unwrap(), origin);
            } else {
                assert_eq!(
                    response.status(),
                    StatusCode::FORBIDDEN,
                    "{method} {origin}"
                );
            }
        }
    }
}

#[tokio::test]
async fn extended_connect_requires_one_allowed_origin_on_both_route_classes() {
    let routes = MountedHttpRoutes::default()
        .with_extra_public_routes(Router::new().route("/open", any(|| async { StatusCode::OK })))
        .with_extra_admin_routes(Router::new().route("/private", any(|| async { StatusCode::OK })));
    let (app, token, _dir) = desktop_gateway_and_token(routes).await;
    for path in ["/api/v1/open", "/api/v1/private"] {
        for (origins, status) in [
            (vec![], StatusCode::FORBIDDEN),
            (vec!["https://other.example"], StatusCode::FORBIDDEN),
            (
                vec!["tauri://localhost", "tauri://localhost"],
                StatusCode::FORBIDDEN,
            ),
            (vec!["tauri://localhost"], StatusCode::OK),
        ] {
            let mut request = Request::builder()
                .uri(path)
                .method(Method::CONNECT)
                .version(Version::HTTP_2);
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
            assert_eq!(response.status(), status, "{path}");
        }
    }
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
async fn extension_success_and_upgrade_do_not_poll_streams() {
    let routes = Router::new().route(
        "/stream/{status}",
        get(
            |axum::extract::Path(status): axum::extract::Path<u16>| async move {
                let stream = futures::stream::poll_fn::<std::io::Result<bytes::Bytes>, _>(|_| {
                    panic!("stream was buffered")
                });
                Response::builder()
                    .status(status)
                    .header(header::CONTENT_TYPE, "text/event-stream")
                    .body(Body::from_stream(stream))
                    .unwrap()
            },
        ),
    );
    let (app, _, _dir) =
        desktop_gateway_and_token(MountedHttpRoutes::default().with_extra_public_routes(routes))
            .await;
    for status in [101, 200] {
        let response = app
            .clone()
            .oneshot(
                Request::builder()
                    .uri(format!("/api/v1/stream/{status}"))
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(response.status(), status);
        assert_eq!(
            response.headers()[header::CONTENT_TYPE],
            "text/event-stream"
        );
    }
}

#[tokio::test]
async fn only_bounded_valid_json_envelopes_can_publish_server_error_details() {
    let routes = Router::new().route("/fail/{case}", get(|axum::extract::Path(case): axum::extract::Path<String>| async move {
        let mut body = json!({"code":"CUSTOM", "message":"private detail", "commit_state":"none", "retryable":false});
        let mut content_type = "application/json; charset=utf-8";
        match case.as_str() {
            "plain" => content_type = "text/plain",
            "code" => body["code"] = json!("  "),
            "message" => body["message"] = json!("\t"),
            "params" => body["params"] = json!([1]),
            "chain" => body = json!({"error":{"cause":"private detail"}}),
            "large" => body["message"] = json!("x".repeat(1024 * 1024)),
            "valid" => body["message"] = json!("Safe message"),
            _ => unreachable!(),
        }
        Response::builder().status(502).header(header::CONTENT_TYPE, content_type).header(header::TRANSFER_ENCODING, "chunked").body(Body::from(body.to_string())).unwrap()
    }));
    let (app, _, _dir) =
        desktop_gateway_and_token(MountedHttpRoutes::default().with_extra_public_routes(routes))
            .await;
    for case in [
        "plain", "code", "message", "params", "chain", "large", "valid",
    ] {
        let response = app
            .clone()
            .oneshot(
                Request::builder()
                    .uri(format!("/api/v1/fail/{case}"))
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::BAD_GATEWAY);
        let chunked = response.headers().contains_key(header::TRANSFER_ENCODING);
        let bytes = to_bytes(response.into_body(), 4096).await.unwrap();
        let error: ErrorEnvelope = serde_json::from_slice(&bytes).unwrap();
        assert_eq!(
            error.code,
            if case == "valid" {
                "CUSTOM"
            } else {
                "INTERNAL_ERROR"
            },
            "{case}"
        );
        assert!(!chunked);
        assert!(!String::from_utf8_lossy(&bytes).contains("private detail"));
    }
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
