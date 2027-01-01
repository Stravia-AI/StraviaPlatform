use std::net::SocketAddr;
use std::sync::Arc;

use anyhow::Context;
use axum::http::{HeaderValue, Method, StatusCode, header};
use axum::{Extension, Router};
use tokio::sync::{Mutex, watch};
use tower_http::cors::{AllowOrigin, CorsLayer};

#[cfg(all(feature = "embed-webui", not(debug_assertions)))]
use axum::body::Body;
#[cfg(all(feature = "embed-webui", not(debug_assertions)))]
use axum::http::Uri;
#[cfg(all(feature = "embed-webui", not(debug_assertions)))]
use axum::response::{IntoResponse, Response};
#[cfg(all(feature = "embed-webui", not(debug_assertions)))]
use rust_embed::RustEmbed;

use stravia_admin::identity::{AdminAuth, SingleAdminAuthProvider, SingleAdminAuthorizer};
use stravia_core::Gateway;

mod admin_entry;
mod admin_routes;
mod audio_speech_routes;
mod audio_transcription_routes;
mod image_routes;
pub use admin_entry::AdminEntryPolicy;
pub use admin_routes::desktop_cli_router;
pub mod extensions;
pub mod host;
pub mod operations;
pub use extensions::{
    CapabilitiesResponse, CapabilitiesSnapshot, CapabilityProvider, CeCapabilityProvider, Edition,
    HttpAppExtensions, LicenseStatus, LicenseTier, MountedHttpRoutes, PostPrepareHook,
    ServerHostExtension, SiteRedirects, build_host_gateway,
};
mod http_auth;
mod oauth_callback;
mod setup;
mod startup;
#[cfg(feature = "test-harness")]
pub mod test_cli_catalog;
mod text_retrieval_routes;
mod worker_routes;

pub use startup::StartupHttpApp;

pub use setup::{
    DatabaseConfig, PreparedServerApp, ServerStartupConfig, gateway_config, prepare_server_app,
    read_database_config, recover_admin, recover_admin_with_hook,
};

pub const DEFAULT_PORT: u16 = 23471;

#[cfg(all(feature = "embed-webui", not(debug_assertions)))]
#[derive(RustEmbed)]
#[folder = "../../../frontend/stravia-webui/dist/"]
struct WebUiAssets;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum AdminMode {
    Server,
    Desktop,
}

#[derive(Clone)]
pub struct HttpAppConfig {
    pub admin_auth: AdminAuth,
    pub admin_mode: AdminMode,
    pub admin_entry: AdminEntryPolicy,
    pub desktop_cors_origins: Vec<String>,
    pub proxy_cors_origins: Vec<String>,
    pub serve_embedded_webui: bool,
    pub extensions: MountedHttpRoutes,
}

pub fn standalone_local_origins(port: u16) -> Vec<String> {
    vec![
        "tauri://localhost".to_string(),
        "http://tauri.localhost".to_string(),
        format!("http://127.0.0.1:{port}"),
        format!("http://localhost:{port}"),
    ]
}

pub fn desktop_origins() -> Vec<String> {
    vec![
        "tauri://localhost".to_string(),
        "http://tauri.localhost".to_string(),
        #[cfg(debug_assertions)]
        "http://localhost:5173".to_string(),
    ]
}

async fn media_window(
    request: axum::extract::Request,
    next: axum::middleware::Next,
) -> axum::response::Response {
    use stravia_core::instance_window::{HttpSurface, deliver_http};
    deliver_http(HttpSurface::OpenAi, next.run(request)).await
}

pub fn build_http_app(mut gateway: Gateway, config: HttpAppConfig) -> Router {
    let auth_provider = config
        .extensions
        .admin_auth_provider
        .unwrap_or_else(|| Arc::new(SingleAdminAuthProvider::new(config.admin_auth)));
    let authorizer = config
        .extensions
        .admin_authorizer
        .unwrap_or_else(|| Arc::new(SingleAdminAuthorizer));
    let capability_provider = config
        .extensions
        .capability_provider
        .unwrap_or_else(|| Arc::new(CeCapabilityProvider));
    let policy = capability_provider.clone();
    gateway.set_instance_window_policy(move |id, at_ms| policy.instance_window_applies(id, at_ms));
    let mut admin_router = admin_routes::create_router(
        gateway.clone(),
        http_auth::AdminHttpState {
            auth_provider,
            authorizer,
            mode: config.admin_mode,
        },
        capability_provider,
        config.extensions.operations,
        Some((
            config.extensions.extra_admin_routes,
            config.extensions.scoped_admin_routes,
        )),
        config.extensions.extra_public_routes,
    );
    if config.admin_mode == AdminMode::Desktop {
        admin_router = admin_router
            .layer(build_admin_cors_layer(&config.desktop_cors_origins))
            .layer(Extension(
                stravia_api_contract::AdminOriginContext::Desktop {
                    allowed_origins: config.desktop_cors_origins.into(),
                },
            ));
    }
    let worker_router = worker_routes::create_router(gateway.clone());
    let audio_speech_router = audio_speech_routes::create_router(gateway.clone())
        .layer(axum::middleware::from_fn(media_window));
    let text_retrieval_router = text_retrieval_routes::create_router(gateway.clone());
    let audio_transcription_router = audio_transcription_routes::create_router(gateway.clone())
        .layer(axum::middleware::from_fn(media_window))
        .layer(build_proxy_cors_layer(&config.proxy_cors_origins));
    let image_router = image_routes::create_router(gateway.clone())
        .layer(axum::middleware::from_fn(media_window))
        .layer(build_proxy_cors_layer(&config.proxy_cors_origins));
    let proxy_router = stravia_core::proxy::server::create_router(gateway)
        .merge(audio_speech_router)
        .merge(text_retrieval_router)
        .layer(Extension(
            stravia_core::proxy::server::AllowedWebSocketOrigins::new(
                config.proxy_cors_origins.clone(),
            ),
        ))
        .layer(build_proxy_cors_layer(&config.proxy_cors_origins));
    let app = config
        .extensions
        .site_redirects
        .mount(admin_router.merge(proxy_router));

    #[cfg(all(feature = "embed-webui", not(debug_assertions)))]
    {
        if config.serve_embedded_webui {
            let app = app.fallback(serve_embedded_webui_or_not_found);
            let app = if config.admin_mode == AdminMode::Server {
                config.admin_entry.protect(app)
            } else {
                app
            };
            return app
                .merge(worker_router)
                .merge(audio_transcription_router)
                .merge(image_router);
        }
    }

    let app = app.fallback(api_not_found);
    let app = if config.admin_mode == AdminMode::Server {
        config.admin_entry.protect(app)
    } else {
        app
    };
    app.merge(worker_router)
        .merge(audio_transcription_router)
        .merge(image_router)
}

struct ServerState {
    local_addr: SocketAddr,
    shutdown_tx: watch::Sender<()>,
    task: Mutex<Option<tokio::task::JoinHandle<anyhow::Result<()>>>>,
}

#[derive(Clone)]
pub struct ServerHandle(Arc<ServerState>);

impl ServerHandle {
    pub fn local_addr(&self) -> SocketAddr {
        self.0.local_addr
    }

    pub fn shutdown(&self) {
        let _ = self.0.shutdown_tx.send(());
    }

    async fn wait_for_stop(&self) -> anyhow::Result<()> {
        let task = self.0.task.lock().await.take();
        if let Some(task) = task {
            task.await.context("HTTP server task panicked")??;
        }
        Ok(())
    }
}

pub struct RunningHttpServer {
    handle: ServerHandle,
}

impl RunningHttpServer {
    pub fn handle(&self) -> ServerHandle {
        self.handle.clone()
    }

    pub fn local_addr(&self) -> SocketAddr {
        self.handle.local_addr()
    }

    pub fn detach(self) {}

    pub async fn shutdown(self) -> anyhow::Result<()> {
        self.handle.shutdown();
        self.handle.wait_for_stop().await
    }

    pub async fn shutdown_with_timeout(self, timeout: std::time::Duration) -> anyhow::Result<()> {
        self.handle.shutdown();
        let task = self.handle.0.task.lock().await.take();
        if let Some(mut task) = task {
            match tokio::time::timeout(timeout, &mut task).await {
                Ok(result) => result.context("HTTP server task panicked")??,
                Err(_) => {
                    if !timeout.is_zero() {
                        tracing::warn!(
                            timeout_secs = timeout.as_secs(),
                            "HTTP server drain timed out; aborting remaining connections"
                        );
                    }
                    task.abort();
                    let _ = task.await;
                }
            }
        }
        Ok(())
    }
}

pub async fn start_http_server(
    address: impl tokio::net::ToSocketAddrs,
    app: Router,
) -> anyhow::Result<RunningHttpServer> {
    let listener = tokio::net::TcpListener::bind(address).await?;
    let local_addr = listener.local_addr()?;
    let (shutdown_tx, mut shutdown_rx) = watch::channel(());

    let task = tokio::spawn(async move {
        let result = axum::serve(
            listener,
            app.into_make_service_with_connect_info::<SocketAddr>(),
        )
        .with_graceful_shutdown(async move {
            let _ = shutdown_rx.changed().await;
        })
        .await
        .map_err(anyhow::Error::from);
        if let Err(error) = &result {
            tracing::error!(%error, "HTTP server stopped unexpectedly");
        }
        result
    });

    Ok(RunningHttpServer {
        handle: ServerHandle(Arc::new(ServerState {
            local_addr,
            shutdown_tx,
            task: Mutex::new(Some(task)),
        })),
    })
}

#[cfg(all(feature = "embed-webui", not(debug_assertions)))]
async fn serve_embedded_webui_or_not_found(uri: Uri) -> Response {
    if is_reserved_api_namespace(uri.path()) {
        return api_not_found().await.into_response();
    }

    let path = uri.path().trim_start_matches('/');
    let file_path = if path.is_empty() { "index.html" } else { path };

    match WebUiAssets::get(file_path) {
        Some(content) => Response::builder()
            .header(header::CONTENT_TYPE, infer_mime(file_path))
            .body(Body::from(content.data.into_owned()))
            .expect("embedded WebUI response should be valid"),
        None => match WebUiAssets::get("index.html") {
            Some(content) => Response::builder()
                .header(header::CONTENT_TYPE, "text/html; charset=utf-8")
                .body(Body::from(content.data.into_owned()))
                .expect("embedded WebUI response should be valid"),
            None => api_not_found().await.into_response(),
        },
    }
}

async fn api_not_found() -> StatusCode {
    StatusCode::NOT_FOUND
}

// 启动、管理入口和 WebUI 回退必须对网关协议路径作出相同判断。
fn is_gateway_namespace(path: &str) -> bool {
    matches!(
        path.strip_prefix('/').and_then(|p| p.split('/').next()),
        Some("v1" | "v1beta" | "codex" | "omp")
    )
}

fn is_reserved_api_namespace(path: &str) -> bool {
    // 已退役的协议路径也不能命中 SPA 首页；它们不再享有网关的管理入口豁免。
    is_gateway_namespace(path)
        || path == "/mcp"
        || path.starts_with("/mcp/")
        || matches!(
            path,
            "/api" | "/worker" | "/healthz" | "/readyz" | "/antigravity"
        )
        || path.starts_with("/antigravity/")
        || path.starts_with("/api/")
        || path.starts_with("/worker/")
}

#[cfg(all(feature = "embed-webui", not(debug_assertions)))]
fn infer_mime(path: &str) -> &'static str {
    if path.ends_with(".html") {
        "text/html; charset=utf-8"
    } else if path.ends_with(".js") || path.ends_with(".mjs") {
        "application/javascript"
    } else if path.ends_with(".css") {
        "text/css"
    } else if path.ends_with(".svg") {
        "image/svg+xml"
    } else if path.ends_with(".png") {
        "image/png"
    } else if path.ends_with(".ico") {
        "image/x-icon"
    } else if path.ends_with(".woff2") {
        "font/woff2"
    } else if path.ends_with(".woff") {
        "font/woff"
    } else if path.ends_with(".json") || path.ends_with(".map") {
        "application/json"
    } else {
        "application/octet-stream"
    }
}

fn build_admin_cors_layer(origins: &[String]) -> CorsLayer {
    let origins = origins
        .iter()
        .filter(|origin| origin.trim() != "*")
        .filter_map(|origin| HeaderValue::from_str(origin.trim()).ok())
        .collect::<Vec<_>>();
    CorsLayer::new()
        .allow_origin(AllowOrigin::list(origins))
        .allow_methods([
            Method::GET,
            Method::POST,
            Method::PUT,
            Method::PATCH,
            Method::DELETE,
            Method::OPTIONS,
        ])
        .allow_headers([
            header::AUTHORIZATION,
            header::CONTENT_TYPE,
            header::ACCEPT,
            header::HeaderName::from_static("x-api-key"),
            header::HeaderName::from_static("anthropic-version"),
            header::HeaderName::from_static("idempotency-key"),
            header::CACHE_CONTROL,
            header::HeaderName::from_static("x-stravia-csrf"),
        ])
        .allow_credentials(true)
}

fn build_proxy_cors_layer(origins: &[String]) -> CorsLayer {
    build_cors_layer(
        origins,
        [Method::GET, Method::POST, Method::OPTIONS],
        [
            header::AUTHORIZATION,
            header::CONTENT_TYPE,
            header::ACCEPT,
            header::HeaderName::from_static("x-api-key"),
            header::HeaderName::from_static("x-goog-api-key"),
            header::HeaderName::from_static("anthropic-version"),
            header::HeaderName::from_static("anthropic-beta"),
            header::HeaderName::from_static("openai-beta"),
            header::HeaderName::from_static("openai-organization"),
            header::HeaderName::from_static("openai-project"),
            header::HeaderName::from_static("idempotency-key"),
            header::HeaderName::from_static("x-request-id"),
        ],
    )
}

fn build_cors_layer<const METHOD_COUNT: usize, const HEADER_COUNT: usize>(
    origins: &[String],
    methods: [Method; METHOD_COUNT],
    headers: [header::HeaderName; HEADER_COUNT],
) -> CorsLayer {
    CorsLayer::new()
        .allow_origin(parse_allow_origin(origins))
        .allow_methods(methods)
        .allow_headers(headers)
}

fn parse_allow_origin(origins: &[String]) -> AllowOrigin {
    if origins.iter().any(|origin| origin.trim() == "*") {
        return AllowOrigin::any();
    }

    let values = origins
        .iter()
        .filter_map(|origin| HeaderValue::from_str(origin.trim()).ok())
        .collect::<Vec<_>>();

    if values.is_empty() {
        AllowOrigin::any()
    } else {
        AllowOrigin::list(values)
    }
}

#[cfg(test)]
mod tests {
    use std::{future::pending, sync::Arc, time::Duration};

    use axum::{Router, routing::get};
    use tokio::sync::{Mutex, oneshot};

    use super::start_http_server;

    /// 只供音频和文本回环快切用例装配多节点宿主，其他用例沿用 CE 默认策略。
    pub(crate) struct MultiWorkerTestAdmissionPolicy;

    #[async_trait::async_trait]
    impl stravia_worker::WorkerAdmissionPolicy for MultiWorkerTestAdmissionPolicy {
        fn max_online_workers(&self) -> Option<usize> {
            Some(8)
        }

        async fn evaluate_connect(
            &self,
            _req: &stravia_worker::WorkerAdmissionRequest,
        ) -> Result<(), stravia_worker::WorkerAdmissionRejection> {
            Ok(())
        }
    }

    #[tokio::test]
    async fn gateway_shutdown_hook_waits_for_http_and_tasks_before_returning() -> anyhow::Result<()>
    {
        use stravia_core::{Gateway, GatewayExtension, GatewayExtensions, GatewayShutdownHook};
        use tokio::sync::Notify;

        #[derive(Clone, Default)]
        struct Drain {
            events: Arc<Mutex<Vec<&'static str>>>,
            flushing: Arc<Notify>,
            release: Arc<Notify>,
        }
        #[async_trait::async_trait]
        impl GatewayExtension for Drain {
            async fn install(
                &self,
                _: &Gateway,
                ext: &mut GatewayExtensions,
            ) -> anyhow::Result<()> {
                ext.shutdown_hooks.push(Arc::new(self.clone()));
                Ok(())
            }
        }
        #[async_trait::async_trait]
        impl GatewayShutdownHook for Drain {
            async fn shutdown(&self) -> anyhow::Result<()> {
                self.events.lock().await.push("hook");
                self.flushing.notify_one();
                self.release.notified().await;
                self.events.lock().await.push("flushed");
                Ok(())
            }
        }
        let dir = tempfile::tempdir()?;
        let drain = Drain::default();
        let gateway = Gateway::builder(stravia_core::config::GatewayConfig {
            data_dir: dir.path().to_owned(),
            catalog_background_refresh: false,
            catalog_base_url: None,
            ..Default::default()
        })
        .extension(Arc::new(drain.clone()))
        .build()
        .await?;
        let (finish, wait) = oneshot::channel();
        let events = drain.events.clone();
        gateway.lifecycle.spawn(async move {
            wait.await.expect("release task");
            events.lock().await.push("task");
        });
        let started = Arc::new(Notify::new());
        let entered = started.clone();
        let token = gateway.shutdown_token();
        let events = drain.events.clone();
        let app = Router::new().route(
            "/slow",
            get(move || {
                let (entered, token, events) = (entered.clone(), token.clone(), events.clone());
                async move {
                    entered.notify_one();
                    token.cancelled().await;
                    events.lock().await.push("http");
                }
            }),
        );
        let server = start_http_server(("127.0.0.1", 0), app).await?;
        let request = tokio::spawn(reqwest::get(format!("http://{}/slow", server.local_addr())));
        started.notified().await;
        server.handle().shutdown();
        gateway.request_shutdown();
        server.shutdown().await?;
        request.await??.error_for_status()?;
        assert_eq!(*drain.events.lock().await, ["http"]);

        let other = gateway.clone();
        let mut shutdown = std::pin::pin!(gateway.shutdown());
        let mut concurrent = std::pin::pin!(other.shutdown());
        assert!(futures::poll!(&mut shutdown).is_pending());
        assert!(futures::poll!(&mut concurrent).is_pending());
        assert_eq!(*drain.events.lock().await, ["http"]);
        finish.send(()).expect("task still tracked");
        tokio::select! {
            _ = &mut shutdown => panic!("shutdown returned before hook completed"),
            _ = drain.flushing.notified() => {}
        }
        assert!(futures::poll!(&mut concurrent).is_pending());
        assert_eq!(*drain.events.lock().await, ["http", "task", "hook"]);
        drain.release.notify_one();
        shutdown.await;
        assert_eq!(
            *drain.events.lock().await,
            ["http", "task", "hook", "flushed"]
        );
        concurrent.await;
        assert_eq!(drain.events.lock().await.len(), 4);
        Ok(())
    }

    #[tokio::test]
    async fn shutdown_timeout_stops_waiting_for_an_in_flight_request() {
        let (started_tx, started_rx) = oneshot::channel();
        let started_tx = Arc::new(Mutex::new(Some(started_tx)));
        let app = Router::new().route(
            "/slow",
            get(move || {
                let started_tx = started_tx.clone();
                async move {
                    if let Some(started_tx) = started_tx.lock().await.take() {
                        let _ = started_tx.send(());
                    }
                    pending::<()>().await
                }
            }),
        );
        let server = start_http_server(("127.0.0.1", 0), app)
            .await
            .expect("server should start");
        let address = server.local_addr();
        let request = tokio::spawn(reqwest::get(format!("http://{address}/slow")));
        started_rx.await.expect("slow request should start");

        tokio::time::timeout(
            Duration::from_secs(1),
            server.shutdown_with_timeout(Duration::from_millis(20)),
        )
        .await
        .expect("forced shutdown should finish")
        .expect("forced shutdown should not fail");

        tokio::net::TcpListener::bind(address)
            .await
            .expect("shutdown should release the listener");
        request.abort();
        request
            .await
            .expect_err("request task should be cancelled after the server stops waiting");
    }

    struct StubCapabilityProvider {
        snapshot: crate::CapabilitiesSnapshot,
    }

    impl crate::CapabilityProvider for StubCapabilityProvider {
        fn capabilities(&self) -> crate::CapabilitiesSnapshot {
            self.snapshot.clone()
        }
    }

    struct DenyingAuthorizer {
        denied_prefix: &'static str,
    }

    #[async_trait::async_trait]
    impl stravia_admin::identity::AdminAuthorizer for DenyingAuthorizer {
        async fn authorize(
            &self,
            _principal: &stravia_admin::identity::AdminPrincipal,
            _action: stravia_admin::identity::AdminAction,
            resource: &stravia_admin::identity::AdminResourceRef<'_>,
        ) -> Result<(), stravia_admin::identity::AuthorizationDenied> {
            if resource
                .id
                .is_some_and(|path| path.starts_with(self.denied_prefix))
            {
                return Err(stravia_admin::identity::AuthorizationDenied::forbidden(
                    "ee_role_denied",
                    "Not permitted by commercial authorizer",
                ));
            }
            Ok(())
        }
    }

    mod extension_boundary;

    async fn desktop_gateway_and_token(
        extensions: crate::MountedHttpRoutes,
    ) -> (Router, String, tempfile::TempDir) {
        gateway_and_token(extensions, crate::AdminMode::Desktop, Default::default()).await
    }

    async fn gateway_and_token(
        extensions: crate::MountedHttpRoutes,
        admin_mode: crate::AdminMode,
        admin_entry: crate::AdminEntryPolicy,
    ) -> (Router, String, tempfile::TempDir) {
        let dir = tempfile::tempdir().expect("tempdir");
        let gateway = stravia_core::GatewayBuilder::new(stravia_core::config::GatewayConfig {
            test_instance_window_mode: Some("enforce"),
            data_dir: dir.path().to_path_buf(),
            catalog_background_refresh: false,
            catalog_base_url: None,
            ..Default::default()
        })
        .build()
        .await
        .expect("build gateway");
        let admin_auth = stravia_admin::identity::AdminAuth::new(gateway.storage.clone());
        admin_auth
            .ensure_native_admin()
            .await
            .expect("ensure native admin");
        let tokens = admin_auth.login_native().await.expect("login native");
        let app = crate::build_http_app(
            gateway,
            crate::HttpAppConfig {
                admin_auth,
                admin_mode,
                admin_entry,
                desktop_cors_origins: crate::desktop_origins(),
                proxy_cors_origins: Vec::new(),
                serve_embedded_webui: false,
                extensions,
            },
        );
        (app, tokens.access_token, dir)
    }

    #[tokio::test]
    async fn desktop_admin_preflight_allows_only_expected_write_headers() {
        use axum::{
            body::Body,
            http::{Request, StatusCode, header},
        };
        use tower::ServiceExt;

        let (app, _, _dir) = desktop_gateway_and_token(Default::default()).await;
        let response = app
            .oneshot(
                Request::builder()
                    .method("OPTIONS")
                    .uri("/api/v1/providers")
                    .header(header::ORIGIN, "tauri://localhost")
                    .header(header::ACCESS_CONTROL_REQUEST_METHOD, "POST")
                    .header(
                        header::ACCESS_CONTROL_REQUEST_HEADERS,
                        "authorization,cache-control,content-type,idempotency-key,x-stravia-csrf",
                    )
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::OK);
        let headers = response.headers();
        assert_eq!(
            headers[header::ACCESS_CONTROL_ALLOW_ORIGIN],
            "tauri://localhost"
        );
        let mut allowed: Vec<_> = headers
            .get_all(header::ACCESS_CONTROL_ALLOW_HEADERS)
            .iter()
            .flat_map(|value| value.to_str().unwrap().split(','))
            .map(str::trim)
            .collect();
        allowed.sort_unstable();
        assert_eq!(
            allowed,
            [
                "accept",
                "anthropic-version",
                "authorization",
                "cache-control",
                "content-type",
                "idempotency-key",
                "x-api-key",
                "x-stravia-csrf",
            ]
        );
    }

    #[tokio::test]
    async fn instance_window_requires_admin_and_preserves_valid_legacy_grants() {
        use axum::{
            body::{Body, to_bytes},
            http::{Request, StatusCode, header},
        };
        use tower::ServiceExt;
        for (status, applies) in [
            (None, true),
            (Some(crate::LicenseStatus::Expired), true),
            (Some(crate::LicenseStatus::Valid), false),
        ] {
            let mut extensions = crate::MountedHttpRoutes::default();
            if status.is_some() {
                extensions =
                    extensions.with_capability_provider(Arc::new(StubCapabilityProvider {
                        snapshot: crate::CapabilitiesSnapshot {
                            edition: crate::Edition::Commercial,
                            license_tier: Some(crate::LicenseTier::Enterprise),
                            license_status: status,
                            capabilities: vec![],
                            degraded_reason: None,
                        },
                    }));
            }
            let (app, token, _dir) = desktop_gateway_and_token(extensions).await;
            let request = || Request::builder().uri("/api/v1/instance-window");
            let anon = app
                .clone()
                .oneshot(request().body(Body::empty()).unwrap())
                .await
                .unwrap();
            assert_eq!(anon.status(), StatusCode::UNAUTHORIZED);
            let response = app
                .oneshot(
                    request()
                        .header(header::AUTHORIZATION, format!("Bearer {token}"))
                        .body(Body::empty())
                        .unwrap(),
                )
                .await
                .unwrap();
            assert_eq!(response.status(), StatusCode::OK);
            assert_eq!(response.headers()[header::CACHE_CONTROL], "no-store");
            let value: serde_json::Value =
                serde_json::from_slice(&to_bytes(response.into_body(), 4096).await.unwrap())
                    .unwrap();
            let limit = applies.then_some(10_000);
            assert_eq!(
                value,
                serde_json::json!({
                    "version": 1, "window_seconds": 86400, "total": 0, "limit": limit,
                    "available": limit, "earliest_release_at_ms": null,
                })
            );
        }
    }

    #[tokio::test]
    async fn capabilities_requires_admin_auth_and_defaults_to_ce() {
        use axum::body::{Body, to_bytes};
        use axum::http::{Request, StatusCode, header};
        use tower::ServiceExt;

        let (app, token, _dir) = desktop_gateway_and_token(Default::default()).await;

        let anon = app
            .clone()
            .oneshot(
                Request::builder()
                    .uri("/api/v1/capabilities")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(anon.status(), StatusCode::UNAUTHORIZED);

        for scope in ["", "%20%20"] {
            let request = Request::get(format!("/api/v1/capabilities?project_id={scope}"))
                .header(header::AUTHORIZATION, format!("Bearer {token}"))
                .body(Body::empty())
                .unwrap();
            assert_eq!(
                app.clone().oneshot(request).await.unwrap().status(),
                StatusCode::BAD_REQUEST
            );
        }
        let authed = app
            .oneshot(
                Request::builder()
                    .uri("/api/v1/capabilities")
                    .header(header::AUTHORIZATION, format!("Bearer {token}"))
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(authed.status(), StatusCode::OK);
        let body = to_bytes(authed.into_body(), 1024 * 64).await.unwrap();
        let payload: crate::CapabilitiesResponse = serde_json::from_slice(&body).unwrap();
        assert_eq!(payload.edition, crate::Edition::Ce);
        assert_eq!(payload.license_tier, None);
        assert_eq!(payload.license_status, None);
        assert!(payload.capabilities.is_empty());
        assert_eq!(payload.degraded_reason, None);
        assert_eq!(payload.auth_mode, "single_admin");
    }

    #[tokio::test]
    async fn extensions_mount_commercial_capabilities_extra_routes_and_authorizer() {
        use axum::body::{Body, to_bytes};
        use axum::http::{Request, StatusCode, header};
        use tower::ServiceExt;

        let extensions = crate::MountedHttpRoutes::default()
            .with_capability_provider(Arc::new(StubCapabilityProvider {
                snapshot: crate::CapabilitiesSnapshot {
                    edition: crate::Edition::Commercial,
                    license_tier: Some(crate::LicenseTier::Enterprise),
                    license_status: Some(crate::LicenseStatus::Valid),
                    capabilities: vec![
                        "multi_admin".to_string(),
                        "license_status".to_string(),
                        "multi_admin".to_string(),
                    ],
                    degraded_reason: None,
                },
            }))
            .with_admin_authorizer(Arc::new(DenyingAuthorizer {
                denied_prefix: "/ee/restricted",
            }))
            .with_extra_admin_routes(
                Router::new()
                    .route("/ee/license", get(|| async { "ok-license" }))
                    .route("/ee/restricted", get(|| async { "secret" })),
            )
            .with_extra_public_routes(
                Router::new().route("/ee/public-ping", get(|| async { "pong" })),
            );

        let (app, token, _dir) = desktop_gateway_and_token(extensions).await;

        // Capabilities sorted & deduplicated
        let caps_res = app
            .clone()
            .oneshot(
                Request::builder()
                    .uri("/api/v1/capabilities")
                    .header(header::AUTHORIZATION, format!("Bearer {token}"))
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(caps_res.status(), StatusCode::OK);
        let caps: crate::CapabilitiesResponse =
            serde_json::from_slice(&to_bytes(caps_res.into_body(), 1024 * 64).await.unwrap())
                .unwrap();
        assert_eq!(caps.edition, crate::Edition::Commercial);
        assert_eq!(caps.license_tier, Some(crate::LicenseTier::Enterprise));
        assert_eq!(caps.license_status, Some(crate::LicenseStatus::Valid));
        assert_eq!(caps.capabilities, vec!["license_status", "multi_admin"]);

        // Extra admin route requires auth
        let unauth_extra = app
            .clone()
            .oneshot(
                Request::builder()
                    .uri("/api/v1/ee/license")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(unauth_extra.status(), StatusCode::UNAUTHORIZED);

        // Allowed extra admin route returns 200
        let ok_extra = app
            .clone()
            .oneshot(
                Request::builder()
                    .uri("/api/v1/ee/license")
                    .header(header::AUTHORIZATION, format!("Bearer {token}"))
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(ok_extra.status(), StatusCode::OK);

        // Authorizer denial returns 403 fail-closed
        let denied_extra = app
            .clone()
            .oneshot(
                Request::builder()
                    .uri("/api/v1/ee/restricted")
                    .header(header::AUTHORIZATION, format!("Bearer {token}"))
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(denied_extra.status(), StatusCode::FORBIDDEN);
        let denied_json: serde_json::Value =
            serde_json::from_slice(&to_bytes(denied_extra.into_body(), 1024 * 64).await.unwrap())
                .unwrap();
        assert_eq!(denied_json["error"]["code"], "ee_role_denied");

        // Extra public route works without auth
        let public_res = app
            .oneshot(
                Request::builder()
                    .uri("/api/v1/ee/public-ping")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(public_res.status(), StatusCode::OK);
    }

    #[tokio::test]
    async fn inbound_mcp_and_commercial_management_endpoints_are_absent() {
        use axum::body::Body;
        use axum::http::{Method, Request, StatusCode, header};
        use tower::ServiceExt;

        let (app, token, _dir) = desktop_gateway_and_token(Default::default()).await;

        // Commercial MCP management endpoints do not exist in CE
        for path in [
            "/api/v1/mcp/overview",
            "/api/v1/mcp/servers",
            "/api/v1/mcp/groups",
        ] {
            let res = app
                .clone()
                .oneshot(
                    Request::builder()
                        .uri(path)
                        .header(header::AUTHORIZATION, format!("Bearer {token}"))
                        .body(Body::empty())
                        .unwrap(),
                )
                .await
                .unwrap();
            assert_eq!(
                res.status(),
                StatusCode::NOT_FOUND,
                "path {path} must be 404 in CE"
            );
        }

        // 即使携带有效的模型 Key，也没有入站协议入口。
        let create_key = app
            .clone()
            .oneshot(
                Request::builder()
                    .method(Method::POST)
                    .uri("/api/v1/api-keys")
                    .header(header::AUTHORIZATION, format!("Bearer {token}"))
                    .header(header::CONTENT_TYPE, "application/json")
                    .header("x-stravia-csrf", "1")
                    .body(Body::from(
                        r#"{"name":"ce-mcp-key","transparent_injection_enabled":false}"#,
                    ))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(create_key.status(), StatusCode::OK);
        let key_json: serde_json::Value = serde_json::from_slice(
            &axum::body::to_bytes(create_key.into_body(), 1024 * 64)
                .await
                .unwrap(),
        )
        .unwrap();
        let api_key = key_json["data"]["key"].as_str().expect("api key token");

        for scoped_path in [
            "/mcp",
            "/mcp/",
            "/mcp/category/internal",
            "/mcp/category/external",
            "/mcp/category/http",
            "/mcp/server/demo",
            "/mcp/group/demo",
        ] {
            let res = app
                .clone()
                .oneshot(
                    Request::builder()
                        .method(Method::POST)
                        .uri(scoped_path)
                        .header(header::HOST, "127.0.0.1")
                        .header(header::AUTHORIZATION, format!("Bearer {api_key}"))
                        .header(header::CONTENT_TYPE, "application/json")
                        .header(header::ACCEPT, "application/json, text/event-stream")
                        .body(Body::from(
                            r#"{"jsonrpc":"2.0","id":1,"method":"initialize","params":{"protocolVersion":"2025-11-25","capabilities":{},"clientInfo":{"name":"test","version":"1"}}}"#,
                        ))
                        .unwrap(),
                )
                .await
                .unwrap();
            assert_eq!(
                res.status(),
                StatusCode::NOT_FOUND,
                "scoped MCP path {scoped_path} must be 404 in CE"
            );
        }
    }
}
