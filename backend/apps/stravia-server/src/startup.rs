use std::{convert::Infallible, sync::Arc};

use axum::{
    Json, Router,
    extract::{Request, State},
    http::{StatusCode, header},
    response::{
        IntoResponse, Response, Sse,
        sse::{Event, KeepAlive},
    },
    routing::get,
};
use futures::stream;
use serde::Serialize;
use stravia_core::startup_progress::{StartupProgress, observe_startup};
use tokio::sync::{RwLock, watch};
use tower::ServiceExt;

use crate::{PreparedServerApp, ServerStartupConfig, setup::prepare_with_shutdown};

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "lowercase")]
enum StartupStatus {
    Starting,
    Ready,
    Failed,
}

#[derive(Clone, Copy, Debug, Serialize)]
struct StartupSnapshot {
    status: StartupStatus,
    progress: Option<StartupProgress>,
}

struct Runtime {
    current: RwLock<Router>,
    snapshot: watch::Sender<StartupSnapshot>,
    shutdown: watch::Sender<bool>,
}

#[derive(Clone)]
struct BootState {
    snapshot: watch::Sender<StartupSnapshot>,
    serve_embedded_webui: bool,
}

/// 在数据库初始化前提供受现有入口策略保护的启动页和只读进度。
/// 业务路由在准备完成后原子切换；失败时不开放任何管理或代理操作。
pub struct StartupHttpApp {
    runtime: Arc<Runtime>,
    progress_routes: Router,
    config: Option<ServerStartupConfig>,
    prepared: Option<PreparedServerApp>,
}

impl StartupHttpApp {
    pub fn new(config: ServerStartupConfig) -> Self {
        let (snapshot, _) = watch::channel(StartupSnapshot {
            status: StartupStatus::Starting,
            progress: None,
        });
        let (shutdown, _) = watch::channel(false);
        let boot = config.admin_entry.protect(
            Router::new()
                .route("/healthz", get(|boot| boot_probe(boot, StatusCode::OK)))
                .route(
                    "/readyz",
                    get(|boot| boot_probe(boot, StatusCode::SERVICE_UNAVAILABLE)),
                )
                .fallback(boot_request)
                .with_state(BootState {
                    snapshot: snapshot.clone(),
                    serve_embedded_webui: config.serve_embedded_webui,
                }),
        );
        let runtime = Arc::new(Runtime {
            current: RwLock::new(boot),
            snapshot,
            shutdown,
        });
        let progress_routes = config.admin_entry.protect(
            Router::new()
                .route("/api/v1/startup", get(startup_snapshot))
                .route("/api/v1/startup/events", get(events))
                .with_state(Arc::clone(&runtime)),
        );
        Self {
            runtime,
            progress_routes,
            config: Some(config),
            prepared: None,
        }
    }

    /// 宿主在 prepare 持有独占借用时仍能通知锁等待、迁移安全点与 SSE。
    pub(crate) fn shutdown_handle(&self) -> watch::Sender<bool> {
        self.runtime.shutdown.clone()
    }

    pub fn router(&self) -> Router {
        self.progress_routes.clone().merge(
            Router::new()
                .fallback(dispatch)
                .with_state(Arc::clone(&self.runtime)),
        )
    }

    /// 在调用方任务内执行初始化，保证 migration 与启动阶段共用观察范围。
    /// 返回首次设置令牌（如有）；错误原样交给宿主，网页只接收失败状态。
    pub async fn prepare(&mut self) -> anyhow::Result<Option<String>> {
        let config = self
            .config
            .take()
            .ok_or_else(|| anyhow::anyhow!("startup preparation already attempted"))?;
        let runtime = Arc::clone(&self.runtime);
        let result = observe_startup(
            move |progress| {
                runtime.snapshot.send_replace(StartupSnapshot {
                    status: StartupStatus::Starting,
                    progress: Some(progress),
                });
            },
            prepare_with_shutdown(config, self.runtime.shutdown.subscribe()),
        )
        .await;
        match result {
            Ok(mut prepared) => {
                *self.runtime.current.write().await = prepared.app.clone();
                let setup_token = prepared.setup_token.take();
                self.prepared = Some(prepared);
                self.runtime.snapshot.send_replace(StartupSnapshot {
                    status: StartupStatus::Ready,
                    progress: None,
                });
                Ok(setup_token)
            }
            Err(error) => {
                let progress = self.runtime.snapshot.borrow().progress;
                self.runtime.snapshot.send_replace(StartupSnapshot {
                    status: StartupStatus::Failed,
                    progress,
                });
                Err(error)
            }
        }
    }

    /// 停止接收 HTTP 请求后，请求当前 Gateway 的后台操作与启动期 SSE 协作停止。
    pub async fn request_shutdown(&self) {
        let _ = self.runtime.shutdown.send(true);
        if let Some(prepared) = &self.prepared {
            prepared.request_shutdown().await;
        }
    }

    /// HTTP 监听器排空后由宿主显式等待关闭；准备失败时无需业务清理。
    pub async fn shutdown(self) {
        let _ = self.runtime.shutdown.send(true);
        if let Some(prepared) = self.prepared {
            prepared.shutdown().await;
        }
    }
}

async fn startup_snapshot(State(runtime): State<Arc<Runtime>>) -> impl IntoResponse {
    (
        [(header::CACHE_CONTROL, "no-store")],
        Json(*runtime.snapshot.borrow()),
    )
}

async fn events(State(runtime): State<Arc<Runtime>>) -> impl IntoResponse {
    let receiver = runtime.snapshot.subscribe();
    let shutdown = runtime.shutdown.subscribe();
    let stream = stream::unfold(
        (receiver, shutdown, true, false),
        |(mut receiver, mut shutdown, first, finished)| async move {
            if finished || *shutdown.borrow() {
                return None;
            }
            if !first {
                tokio::select! {
                    biased;
                    changed = shutdown.changed() => {
                        if changed.is_err() || *shutdown.borrow() {
                            return None;
                        }
                    }
                    changed = receiver.changed() => {
                        if changed.is_err() {
                            return None;
                        }
                    }
                }
            }
            let snapshot = *receiver.borrow_and_update();
            let finished = snapshot.status != StartupStatus::Starting;
            let event = Event::default()
                .event("startup")
                .json_data(snapshot)
                .expect("startup snapshot contains only serializable fields");
            Some((
                Ok::<_, Infallible>(event),
                (receiver, shutdown, false, finished),
            ))
        },
    );
    (
        [(header::CACHE_CONTROL, "no-store")],
        Sse::new(stream).keep_alive(KeepAlive::default()),
    )
}

async fn dispatch(State(runtime): State<Arc<Runtime>>, request: Request) -> Response {
    let router = runtime.current.read().await.clone();
    router
        .oneshot(request)
        .await
        .unwrap_or_else(|never| match never {})
}

async fn boot_probe(State(boot): State<BootState>, code: StatusCode) -> impl IntoResponse {
    let snapshot = *boot.snapshot.borrow();
    if snapshot.status == StartupStatus::Failed {
        return (
            StatusCode::SERVICE_UNAVAILABLE,
            Json(serde_json::json!({ "status": "failed" })),
        );
    }
    // 仅报告阶段码，不公开标签和错误。除连接与网关初始化外，现有进度均为迁移工作，
    // 包括后续 SQLite 升级的 upgrade_* 阶段；启动页与 SSE 仍使用 Starting。
    let phase = snapshot
        .progress
        .map_or("preparing", |progress| progress.phase);
    let status = match phase {
        "preparing" | "storage_connect" | "gateway_initialize" => "starting",
        _ => "migrating",
    };
    (
        code,
        Json(serde_json::json!({ "status": status, "phase": phase })),
    )
}

async fn unavailable(State(boot): State<BootState>) -> impl IntoResponse {
    let status = boot.snapshot.borrow().status;
    (
        StatusCode::SERVICE_UNAVAILABLE,
        Json(serde_json::json!({ "status": status })),
    )
}

async fn boot_request(State(boot): State<BootState>, request: Request) -> Response {
    let path = request.uri().path();
    // 启动期保留协议命名空间的 503，不让 SPA fallback 冒充 API 响应。
    if path == "/api"
        || path.starts_with("/api/")
        || crate::is_gateway_namespace(path)
        || path == "/antigravity"
        || path.starts_with("/antigravity/")
    {
        return unavailable(State(boot)).await.into_response();
    }
    #[cfg(all(feature = "embed-webui", not(debug_assertions)))]
    if boot.serve_embedded_webui {
        return crate::serve_embedded_webui_or_not_found(request.uri().clone()).await;
    }
    let _ = boot.serve_embedded_webui;
    StatusCode::NOT_FOUND.into_response()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::AdminEntryPolicy;
    use anyhow::Context;
    use stravia_core::{config::GatewayConfig, data_paths::DataPaths};

    async fn first_event(response: &mut reqwest::Response) -> anyhow::Result<String> {
        let mut bytes = Vec::new();
        while !bytes.windows(2).any(|window| window == b"\n\n") {
            bytes.extend_from_slice(
                &response
                    .chunk()
                    .await?
                    .context("missing startup snapshot")?,
            );
        }
        Ok(String::from_utf8(bytes)?)
    }

    fn configured_sqlite(root: &std::path::Path, policy: AdminEntryPolicy) -> ServerStartupConfig {
        stravia_core::test_support::enable_shared_test_cache();
        ServerStartupConfig {
            config_path: root.join("server.toml"),
            gateway: GatewayConfig {
                data_dir: root.to_owned(),
                ..Default::default()
            },
            admin_entry: policy,
            proxy_cors_origins: Vec::new(),
            serve_embedded_webui: false,
            extensions: Default::default(),
        }
    }

    #[tokio::test]
    #[ignore = "pg18"]
    async fn listener_precedes_migration_and_preserves_entry_policy_through_cutover()
    -> anyhow::Result<()> {
        let root = tempfile::tempdir()?;
        DataPaths::new(root.path()).prepare()?;
        let db = stravia_core_test_support::Pg18V2TestDb::open_from_env_or_local(&[]).await?;
        std::fs::write(
            root.path().join("server.toml"),
            format!(
                "[database]\nbackend = \"postgres\"\nurl = {:?}\n",
                db.database_url()
            ),
        )?;
        let policy = AdminEntryPolicy::new(&["http://allowed.test".to_owned()], &[])?;
        let mut startup = StartupHttpApp::new(configured_sqlite(root.path(), policy));
        let server = crate::start_http_server(("127.0.0.1", 0), startup.router()).await?;
        let base = format!("http://{}", server.local_addr());
        let client = reqwest::Client::new();

        for path in ["/api/v1/startup", "/api/v1/startup/events"] {
            let denied = client.get(format!("{base}{path}")).send().await?;
            assert_eq!(denied.status(), StatusCode::FORBIDDEN);
            let spoofed = client
                .get(format!("{base}{path}"))
                .header("x-forwarded-host", "allowed.test")
                .header("x-forwarded-proto", "http")
                .send()
                .await?;
            assert_eq!(spoofed.status(), StatusCode::FORBIDDEN);
        }
        let snapshot = client
            .get(format!("{base}/api/v1/startup"))
            .header("host", "allowed.test")
            .send()
            .await?;
        assert_eq!(snapshot.headers()[header::CACHE_CONTROL], "no-store");
        assert_eq!(
            snapshot.json::<serde_json::Value>().await?["status"],
            "starting"
        );
        for path in ["/mcp", "/mcp/server/demo"] {
            let response = client
                .post(format!("{base}{path}"))
                .header("host", "allowed.test")
                .send()
                .await?;
            assert_eq!(response.status(), StatusCode::NOT_FOUND);
        }
        let catalog = format!("{base}/omp/models");
        assert_eq!(
            client.get(&catalog).send().await?.status(),
            StatusCode::SERVICE_UNAVAILABLE
        );
        for path in [
            "/api/v1/auth/state",
            "/api/v1/setup/claim",
            "/v1/responses",
            "/codex/models",
            "/antigravity/models",
        ] {
            let response = client
                .post(format!("{base}{path}"))
                .header("host", "allowed.test")
                .send()
                .await?;
            assert_eq!(response.status(), StatusCode::SERVICE_UNAVAILABLE);
        }
        for (progress, status) in [
            (None, "starting"),
            (Some("storage_connect"), "starting"),
            (Some("migration_validate"), "migrating"),
            (Some("upgrade_import"), "migrating"),
        ] {
            if let Some(phase) = progress {
                startup.runtime.snapshot.send_replace(StartupSnapshot {
                    status: StartupStatus::Starting,
                    progress: Some(StartupProgress {
                        phase,
                        label: "internal progress details",
                        completed: 0,
                        total: None,
                    }),
                });
            }
            let phase = progress.unwrap_or("preparing");
            for (path, code) in [
                ("/healthz", StatusCode::OK),
                ("/readyz", StatusCode::SERVICE_UNAVAILABLE),
            ] {
                let response = client.get(format!("{base}{path}")).send().await?;
                assert_eq!(response.status(), code);
                assert_eq!(
                    response.json::<serde_json::Value>().await?,
                    serde_json::json!({"status": status, "phase": phase})
                );
            }
        }
        let mut events = client
            .get(format!("{base}/api/v1/startup/events"))
            .header("host", "allowed.test")
            .send()
            .await?;
        assert_eq!(events.headers()[header::CONTENT_TYPE], "text/event-stream");
        assert!(
            first_event(&mut events)
                .await?
                .contains("\"status\":\"starting\"")
        );

        let token = startup.prepare().await?;
        assert!(
            token.is_some(),
            "a migrated database without an administrator must enter setup"
        );
        let events = events.text().await?;
        assert!(events.contains("\"status\":\"ready\""));
        let snapshot = client
            .get(format!("{base}/api/v1/startup"))
            .header("host", "allowed.test")
            .send()
            .await?
            .json::<serde_json::Value>()
            .await?;
        assert_eq!(
            snapshot,
            serde_json::json!({"status":"ready", "progress":null})
        );
        let auth = client
            .get(format!("{base}/api/v1/auth/state"))
            .header("host", "allowed.test")
            .send()
            .await?
            .json::<serde_json::Value>()
            .await?;
        assert_eq!(auth["mode"], "setup");
        // 首次设置阶段还没有网关，协议路径既不是管理入口，也不能返回 SPA。
        assert_eq!(
            client.get(&catalog).send().await?.status(),
            StatusCode::NOT_FOUND
        );
        assert_eq!(
            client.get(format!("{base}/healthz")).send().await?.status(),
            StatusCode::OK
        );
        assert_eq!(
            client
                .get(format!("{base}/api/v1/startup"))
                .send()
                .await?
                .status(),
            StatusCode::FORBIDDEN
        );
        assert_eq!(
            client
                .get(format!("{base}/api/v1/auth/state"))
                .send()
                .await?
                .status(),
            StatusCode::FORBIDDEN
        );
        server.shutdown().await?;
        startup.shutdown().await;
        db.cleanup().await
    }

    #[tokio::test]
    async fn failed_database_startup_stays_unavailable_without_exposing_error_details()
    -> anyhow::Result<()> {
        let root = tempfile::tempdir()?;
        let paths = DataPaths::new(root.path());
        paths.prepare()?;
        std::fs::create_dir_all(paths.database_dir())?;
        std::fs::write(
            paths.database(),
            b"preserve-invalid-database: sensitive fixture",
        )?;
        std::fs::write(
            root.path().join("server.toml"),
            "[database]\nbackend = \"sqlite\"\n",
        )?;
        let policy = AdminEntryPolicy::default();
        let mut startup = StartupHttpApp::new(configured_sqlite(root.path(), policy));
        let server = crate::start_http_server(("127.0.0.1", 0), startup.router()).await?;
        let base = format!("http://{}", server.local_addr());
        let events = reqwest::get(format!("{base}/api/v1/startup/events")).await?;
        startup
            .prepare()
            .await
            .err()
            .context("invalid database accepted")?;
        let events = events.text().await?;
        assert!(events.contains("\"status\":\"failed\""));
        assert!(!events.contains("sensitive fixture"));
        assert!(!events.contains(&root.path().to_string_lossy().to_string()));
        for path in ["/healthz", "/readyz"] {
            let response = reqwest::get(format!("{base}{path}")).await?;
            assert_eq!(response.status(), StatusCode::SERVICE_UNAVAILABLE);
            assert_eq!(
                response.json::<serde_json::Value>().await?,
                serde_json::json!({"status": "failed"})
            );
        }
        for path in ["/api/v1/auth/state", "/api/v1/setup/claim", "/v1/responses"] {
            assert_eq!(
                reqwest::get(format!("{base}{path}")).await?.status(),
                StatusCode::SERVICE_UNAVAILABLE
            );
        }
        assert_eq!(
            std::fs::read(paths.database())?,
            b"preserve-invalid-database: sensitive fixture"
        );
        server.shutdown().await?;
        startup.shutdown().await;
        Ok(())
    }

    #[tokio::test]
    async fn request_shutdown_closes_startup_events_stream_before_prepare_finishes()
    -> anyhow::Result<()> {
        let root = tempfile::tempdir()?;
        let policy = AdminEntryPolicy::default();
        let startup = StartupHttpApp::new(configured_sqlite(root.path(), policy));
        let server = crate::start_http_server(("127.0.0.1", 0), startup.router()).await?;
        let base = format!("http://{}", server.local_addr());
        let mut events = reqwest::get(format!("{base}/api/v1/startup/events")).await?;
        assert!(
            first_event(&mut events)
                .await?
                .contains("\"status\":\"starting\"")
        );

        server.handle().shutdown();
        startup.request_shutdown().await;
        tokio::time::timeout(std::time::Duration::from_secs(2), server.shutdown())
            .await
            .expect("HTTP server must finish draining once startup SSE closes")?;
        let remaining = tokio::time::timeout(std::time::Duration::from_secs(2), events.text())
            .await
            .expect("startup SSE body must reach EOF")?;
        assert!(remaining.is_empty());
        startup.shutdown().await;
        Ok(())
    }
}
