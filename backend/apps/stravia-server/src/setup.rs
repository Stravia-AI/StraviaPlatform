use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use crate::admin_entry::RequestOrigin;
use anyhow::{Context, bail};
use axum::extract::{Request, State};
use axum::http::{HeaderMap, HeaderValue, StatusCode, header};
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use axum::{Extension, Json, Router};
use serde::{Deserialize, Serialize};
use stravia_admin::identity::{AdminAuth, AuthError};
use stravia_core::Gateway;
use stravia_core::config::{
    GatewayCacheConfig, GatewayConfig, GatewayStorageConfig, SqlStorageConfig, StorageBackendKind,
};
use stravia_core::data_paths::{DataPaths, resolve_data_dir, sqlite_sidecar};
use tokio::sync::{Mutex, RwLock};
use tower::ServiceExt;
use uuid::Uuid;

use crate::http_auth::{auth_error, cookie, validate_web_request};
use crate::{AdminMode, HttpAppConfig, build_http_app};

#[path = "legacy_upgrade.rs"]
mod legacy_upgrade;

const SETUP_COOKIE: &str = "stravia_setup";

#[derive(Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(tag = "backend", rename_all = "snake_case", deny_unknown_fields)]
pub enum DatabaseConfig {
    // Empty struct variants enforce deny_unknown_fields; unit variants ignore extra keys.
    Sqlite {},
    Postgres {
        url: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        direct_url: Option<String>,
        #[serde(default = "default_max_connections")]
        max_connections: u32,
        #[serde(default = "default_min_connections")]
        min_connections: u32,
        #[serde(default)]
        idle_timeout_seconds: Option<u64>,
    },
}

#[derive(Default, Serialize, Deserialize)]
struct ServerFileConfig {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    database: Option<DatabaseConfig>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    cache: Option<ServerCacheConfig>,
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct ServerCacheConfig {
    #[serde(default = "default_cache_capacity_mb")]
    capacity_mb: u32,
}

impl ServerCacheConfig {
    fn gateway_cache(&self) -> anyhow::Result<GatewayCacheConfig> {
        let capacity_bytes = usize::try_from(self.capacity_mb)
            .ok()
            .and_then(|capacity| capacity.checked_mul(1024 * 1024))
            .context("cache.capacity_mb exceeds this platform's supported capacity")?;
        Ok(GatewayCacheConfig { capacity_bytes })
    }
}

#[derive(Clone)]
pub struct ServerStartupConfig {
    pub config_path: PathBuf,
    pub gateway: GatewayConfig,
    pub admin_entry: crate::AdminEntryPolicy,
    pub proxy_cors_origins: Vec<String>,
    pub serve_embedded_webui: bool,
    pub extensions: crate::HttpAppExtensions,
}

pub struct PreparedServerApp {
    pub app: Router,
    pub setup_token: Option<String>,
    sidecar: Option<stravia_pg_sidecar::PgSidecarSupervisor>,
    shutdown: Arc<Mutex<Option<Gateway>>>,
}

impl PreparedServerApp {
    /// 停止接收 HTTP 请求后，先取消后台操作，避免同步请求阻挡自身排空。
    pub async fn request_shutdown(&self) {
        if let Some(gateway) = self.shutdown.lock().await.as_ref() {
            gateway.request_shutdown();
        }
    }

    /// 宿主先排空 HTTP 请求，再等待业务任务和观测写入完成。
    pub async fn shutdown(self) {
        if let Some(gateway) = self.shutdown.lock().await.take() {
            gateway.shutdown().await;
        }
        if let Some(pg) = self.sidecar
            && let Err(error) = pg.shutdown().await
        {
            tracing::warn!(%error, "embedded PostgreSQL shutdown failed");
        }
    }
}

struct SetupRuntime {
    current: Arc<RwLock<Router>>,
    shutdown: Arc<Mutex<Option<Gateway>>>,
    startup: ServerStartupConfig,
    upgraded_database: Option<DatabaseConfig>,
    setup_token: Mutex<Option<String>>,
    setup_session: Mutex<Option<String>>,
    completion: Mutex<()>,
}

#[derive(Deserialize)]
struct ClaimInput {
    token: String,
}

#[derive(Deserialize)]
struct TestInput {
    database: Option<DatabaseConfig>,
}

#[derive(Deserialize)]
struct CompleteInput {
    database: Option<DatabaseConfig>,
    username: String,
    password: String,
    client_base_url: String,
}

#[derive(Serialize)]
struct SetupStateResponse {
    mode: &'static str,
    authenticated: bool,
    setup_authorized: bool,
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    database_configured: bool,
    username: Option<String>,
}

impl DatabaseConfig {
    fn postgres_target(&self) -> Option<stravia_db::PgPoolConfig> {
        let Self::Postgres {
            url, direct_url, ..
        } = self
        else {
            return None;
        };
        let mut target = stravia_db::PgPoolConfig::server(url);
        target.direct_url.clone_from(direct_url);
        Some(target)
    }
}

async fn prepare_gateway(
    config: GatewayConfig,
    database: &DatabaseConfig,
    recovery: bool,
    hook: Option<&dyn crate::PostPrepareHook>,
) -> anyhow::Result<(stravia_core::PreparedGateway, Option<legacy_upgrade::Pg>)> {
    let guard = match database.postgres_target() {
        Some(target) => Some(legacy_upgrade::guard(target.effective_direct_url(), recovery).await?),
        None => None,
    };
    let prepared = match hook {
        Some(hook) => hook.prepare_gateway(config).await,
        None => Gateway::prepare(config).await,
    }?;
    Ok((prepared, guard))
}

pub async fn prepare_server_app(startup: ServerStartupConfig) -> anyhow::Result<PreparedServerApp> {
    let (_shutdown, receiver) = tokio::sync::watch::channel(false);
    prepare_with_shutdown(startup, receiver).await
}

fn external_target(
    database: &DatabaseConfig,
    legacy: bool,
    embedded_available: bool,
) -> anyhow::Result<Option<stravia_db::PgPoolConfig>> {
    match database {
        DatabaseConfig::Sqlite {} if legacy && !embedded_available => bail!(
            "Existing SQLite data detected. Configure an external PostgreSQL 18 url in server.toml and restart, or use a distribution with embedded PostgreSQL 18."
        ),
        DatabaseConfig::Sqlite {} => Ok(None),
        DatabaseConfig::Postgres { .. } if legacy => Ok(database.postgres_target()),
        DatabaseConfig::Postgres { .. } => Ok(None),
    }
}

enum UpgradeTarget {
    External(Box<stravia_db::PgPoolConfig>),
    Embedded(PathBuf),
}

fn directory_present(path: &Path) -> anyhow::Result<bool> {
    match path.symlink_metadata() {
        Ok(meta) if meta.is_dir() => Ok(true),
        Ok(_) => bail!(
            "Expected a PostgreSQL directory, not a symbolic link or file: {}",
            path.display()
        ),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(false),
        Err(error) => Err(error.into()),
    }
}

fn embedded_runtime() -> anyhow::Result<Option<PathBuf>> {
    let exe = std::env::current_exe()?;
    let Some(prefix) = exe.ancestors().nth(2) else {
        return Ok(None);
    };
    // 只信任随包布局。即使 bin 整个丢失也不得静默回退到 v1。
    let runtime = prefix.join("lib/stravia/pg18");
    if !directory_present(&runtime)? {
        return Ok(None);
    }
    let bin = runtime.join("bin");
    anyhow::ensure!(
        directory_present(&bin)? && stravia_pg_sidecar::runtime_present(&bin),
        "Incomplete embedded PostgreSQL 18 runtime"
    );
    Ok(Some(bin))
}

fn upgrade_target(
    root: &Path,
    database: Option<&DatabaseConfig>,
    runtime: impl FnOnce() -> anyhow::Result<Option<PathBuf>>,
) -> anyhow::Result<Option<UpgradeTarget>> {
    let migrated = legacy_upgrade::completed(root)?;
    let postgres = matches!(database, Some(DatabaseConfig::Postgres { .. }));
    let cluster = !postgres
        && directory_present(&root.join("pg-data"))?
        && directory_present(&root.join("pg-data/18"))?;
    let runtime = if postgres { None } else { runtime()? };
    if migrated && !postgres {
        anyhow::ensure!(cluster, legacy_upgrade::MISSING_TARGET);
        return Ok(Some(UpgradeTarget::Embedded(
            runtime.context(legacy_upgrade::MISSING_TARGET)?,
        )));
    }
    if database.is_none()
        && let Err(error) = guard_first_setup(root)
        && (!error.is::<MissingDatabaseConfig>()
            || runtime.is_none()
            || !DataPaths::new(root).database().is_file())
    {
        return Err(error);
    }
    let legacy = stravia_v1_to_v2::orchestrator::detect_legacy_sqlite(root, migrated)?;
    let database = database.unwrap_or(&DatabaseConfig::Sqlite {});
    let embedded = runtime.filter(|_| legacy);
    // publishing 有原库和运行时时允许重试，其他残留状态绝不进入首次设置。
    if !postgres && embedded.is_none() && (cluster || root.join("pg-state.json").try_exists()?) {
        bail!(legacy_upgrade::MISSING_TARGET);
    }
    if let Some(target) = external_target(database, legacy || migrated, embedded.is_some())? {
        return Ok(Some(UpgradeTarget::External(Box::new(target))));
    }
    Ok(embedded.map(UpgradeTarget::Embedded))
}

pub(crate) async fn prepare_with_shutdown(
    mut startup: ServerStartupConfig,
    shutdown: tokio::sync::watch::Receiver<bool>,
) -> anyhow::Result<PreparedServerApp> {
    startup.gateway.validate_instance_window_mode()?;
    let file = read_server_config(&startup.config_path)?;
    if let Some(cache) = file.as_ref().and_then(|config| config.cache.as_ref()) {
        startup.gateway.cache = cache.gateway_cache()?;
    }
    let mut database = file.and_then(|config| config.database);
    let root = resolve_data_dir(&startup.gateway.data_dir)?;
    let mut sidecar = None;
    let mut upgraded_database = None;
    if let Some(target) = upgrade_target(&root, database.as_ref(), embedded_runtime)? {
        if !matches!(target, UpgradeTarget::Embedded(_)) || !legacy_upgrade::completed(&root)? {
            legacy_upgrade::run(&root, &target, shutdown).await?;
        }
        if let UpgradeTarget::Embedded(bin) = target {
            let pg = stravia_pg_sidecar::PgSidecarSupervisor::new(&root, bin)
                .with_profile(stravia_pg_sidecar::RuntimeProfile::Server);
            pg.start().await?;
            let endpoint = pg
                .try_socket_or_dsn()
                .context("missing embedded PostgreSQL endpoint")?;
            database = Some(DatabaseConfig::Postgres {
                url: endpoint.expose_dsn().to_owned(),
                direct_url: None,
                max_connections: default_max_connections(),
                min_connections: default_min_connections(),
                idle_timeout_seconds: None,
            });
            sidecar = Some(pg);
        }
        // 升级后即使尚未创建管理员，首次设置也不能重新选择原 SQLite 库。
        upgraded_database.clone_from(&database);
    }
    if let Some(database) = database {
        let gateway_config = gateway_config(&startup.gateway, &database)?;
        let (prepared, _guard) = prepare_gateway(
            gateway_config,
            &database,
            false,
            startup.extensions.post_prepare_hook.as_deref(),
        )
        .await
        .map_err(|error| {
            error.context(format!(
                "configured database is unavailable or incompatible ({})",
                startup.config_path.display()
            ))
        })?;
        let auth = AdminAuth::new(Arc::clone(prepared.storage()));
        if auth.has_admin().await.map_err(auth_to_anyhow)? {
            use stravia_admin::PreparedGatewayAdminExt;
            let (gateway, routes) = startup
                .extensions
                .start_gateway(prepared.with_admin())
                .await
                .map_err(|error| {
                    error.context(format!(
                        "configured Gateway could not start ({})",
                        startup.config_path.display()
                    ))
                })?;
            let auth = AdminAuth::new(gateway.storage.clone());
            let app = normal_app(gateway.clone(), auth, &startup, routes);
            return Ok(PreparedServerApp {
                app,
                setup_token: None,
                sidecar,
                shutdown: Arc::new(Mutex::new(Some(gateway))),
            });
        }
    }

    Ok(prepare_setup(startup, upgraded_database, sidecar).await)
}

async fn prepare_setup(
    startup: ServerStartupConfig,
    upgraded_database: Option<DatabaseConfig>,
    sidecar: Option<stravia_pg_sidecar::PgSidecarSupervisor>,
) -> PreparedServerApp {
    let setup_token = Uuid::new_v4().simple().to_string();
    let current = Arc::new(RwLock::new(Router::new()));
    let shutdown = Arc::new(Mutex::new(None));
    let runtime = Arc::new(SetupRuntime {
        current: current.clone(),
        shutdown: Arc::clone(&shutdown),
        startup,
        upgraded_database,
        setup_token: Mutex::new(Some(setup_token.clone())),
        setup_session: Mutex::new(None),
        completion: Mutex::new(()),
    });
    let setup = setup_router(runtime.clone());
    *current.write().await = setup;
    let app = Router::new().fallback(dispatch_current).with_state(runtime);
    PreparedServerApp {
        app,
        setup_token: Some(setup_token),
        sidecar,
        shutdown,
    }
}

#[derive(Debug)]
struct MissingDatabaseConfig;

impl std::fmt::Display for MissingDatabaseConfig {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(
            "Existing local SQLite data detected but the server configuration file has no database configuration. \
             Restore the original configuration or configure the external PostgreSQL 18 connection \
             for your migrated data, then restart the server.",
        )
    }
}

impl std::error::Error for MissingDatabaseConfig {}

// 即使迁移已完成，pg-state.json 也不能代替外部 PG 连接配置。不要打开旧库或回放日志。
fn guard_first_setup(data_dir: &Path) -> anyhow::Result<()> {
    fn present(path: &Path) -> anyhow::Result<bool> {
        match std::fs::symlink_metadata(path) {
            Ok(metadata) if metadata.is_symlink() => {
                bail!(
                    "cannot verify local SQLite data through symbolic link: {}",
                    path.display()
                )
            }
            Ok(_) => Ok(true),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(false),
            Err(error) => Err(error)
                .with_context(|| format!("inspect local SQLite data at {}", path.display())),
        }
    }

    let root = resolve_data_dir(data_dir)?;
    let paths = DataPaths::new(&root);
    if !present(&paths.database_dir())? {
        return Ok(());
    }
    let database = paths.database();
    if present(&database)?
        || present(&sqlite_sidecar(&database, "-wal"))?
        || present(&sqlite_sidecar(&database, "-journal"))?
    {
        bail!(MissingDatabaseConfig);
    }
    Ok(())
}

/// Read the database configuration, returning `None` before a database is selected.
/// SQLite always uses the data root; legacy path overrides require explicit migration.
/// Unreadable or invalid configurations return an error.
pub fn read_database_config(path: &Path) -> anyhow::Result<Option<DatabaseConfig>> {
    Ok(read_server_config(path)?.and_then(|config| config.database))
}

fn read_server_config(path: &Path) -> anyhow::Result<Option<ServerFileConfig>> {
    let source = match std::fs::read_to_string(path) {
        Ok(source) => source,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(error).context("read server configuration"),
    };
    let config: ServerFileConfig = toml::from_str(&source).map_err(|_| {
        // TOML 解析错误可能包含连接串。只按键名选择固定提示，不回显输入。
        if let Ok(table) = toml::from_str::<toml::Table>(&source)
            && let Some(cache) = table.get("cache").and_then(toml::Value::as_table)
            && cache.keys().any(|key| key != "capacity_mb")
        {
            return anyhow::anyhow!(
                "server configuration is invalid: [cache] only accepts capacity_mb; remove obsolete external cache settings before restarting"
            );
        }
        anyhow::anyhow!(
            "server configuration is invalid; legacy SQLite path configurations require stravia-tools migrate-data"
        )
    })?;
    if let Some(database) = config.database.as_ref() {
        validate_database_config(database)?;
    }
    if let Some(cache) = config.cache.as_ref() {
        cache.gateway_cache()?;
    }
    Ok(Some(config))
}

pub fn gateway_config(
    base: &GatewayConfig,
    database: &DatabaseConfig,
) -> anyhow::Result<GatewayConfig> {
    validate_database_config(database)?;
    let mut config = base.clone();
    match database {
        DatabaseConfig::Sqlite {} => bail!("Server setup requires PostgreSQL 18"),
        DatabaseConfig::Postgres {
            url,
            direct_url,
            max_connections,
            min_connections,
            idle_timeout_seconds,
        } => {
            config.storage = GatewayStorageConfig {
                backend: StorageBackendKind::Postgres,
                postgres: SqlStorageConfig {
                    url: Some(url.trim().to_string()),
                    direct_url: direct_url.clone(),
                    max_connections: *max_connections,
                    min_connections: *min_connections,
                    idle_timeout: idle_timeout_seconds.map(Duration::from_secs),
                },
            };
        }
    }
    Ok(config)
}

pub async fn recover_admin(config_path: &Path, base: GatewayConfig) -> anyhow::Result<()> {
    recover_admin_with_hook(config_path, base, None).await
}

/// 读取指定配置，将数据库选择合入 base，并按 hook 执行与正常启动相同的迁移。
/// 传 None 仅用于社区版。配置、预检或迁移失败时不进入交互；成功重置凭据并撤销会话。
pub async fn recover_admin_with_hook(
    config_path: &Path,
    base: GatewayConfig,
    hook: Option<&dyn crate::PostPrepareHook>,
) -> anyhow::Result<()> {
    let database = read_database_config(config_path)?
        .context("server configuration does not exist; initial setup is required")?;
    if upgrade_target(
        &resolve_data_dir(&base.data_dir)?,
        Some(&database),
        embedded_runtime,
    )?
    .is_some()
    {
        bail!(
            "Complete the SQLite upgrade through server startup and use a v2-capable recovery tool"
        );
    }
    let (prepared, _guard) =
        prepare_gateway(gateway_config(&base, &database)?, &database, true, hook)
            .await
            .context("open configured database")?;
    let auth = AdminAuth::new(Arc::clone(prepared.storage()));
    if !auth.has_admin().await.map_err(auth_to_anyhow)? {
        bail!("configured database has no administrator; complete initial setup instead");
    }

    let mut username = String::new();
    print!("New administrator username: ");
    std::io::stdout().flush()?;
    std::io::stdin().read_line(&mut username)?;
    let password = rpassword::prompt_password("New administrator password: ")?;
    let confirmation = rpassword::prompt_password("Confirm new administrator password: ")?;
    if password != confirmation {
        bail!("password confirmation does not match");
    }
    auth.recover_credentials(username.trim(), &password)
        .await
        .map_err(auth_to_anyhow)?;
    println!("Administrator credentials recovered; all sessions revoked.");
    Ok(())
}

fn setup_router(runtime: Arc<SetupRuntime>) -> Router {
    let policy = runtime.startup.admin_entry.clone();
    let serve_embedded_webui = runtime.startup.serve_embedded_webui;
    let router = Router::new()
        .route("/healthz", get(setup_health))
        .route("/readyz", get(setup_ready))
        .route("/api/v1/auth/state", get(setup_state))
        .route("/api/v1/setup/claim", post(claim_setup))
        .route("/api/v1/setup/test", post(test_database))
        .route("/api/v1/setup/complete", post(complete_setup))
        .with_state(runtime);

    #[cfg(all(feature = "embed-webui", not(debug_assertions)))]
    if serve_embedded_webui {
        return policy.protect(router.fallback(crate::serve_embedded_webui_or_not_found));
    }
    let _ = serve_embedded_webui;
    policy.protect(router.fallback(setup_not_found))
}

async fn dispatch_current(State(runtime): State<Arc<SetupRuntime>>, request: Request) -> Response {
    let router = { runtime.current.read().await.clone() };
    router
        .oneshot(request)
        .await
        .unwrap_or_else(|never| match never {})
}

async fn setup_health() -> impl IntoResponse {
    (StatusCode::OK, Json(serde_json::json!({ "status": "ok" })))
}

async fn setup_ready() -> impl IntoResponse {
    (
        StatusCode::SERVICE_UNAVAILABLE,
        Json(serde_json::json!({ "status": "setup" })),
    )
}

fn unavailable_router(runtime: &SetupRuntime) -> Router {
    let policy = runtime.startup.admin_entry.clone();
    let serve_embedded_webui = runtime.startup.serve_embedded_webui;
    let router = Router::new()
        .route("/healthz", get(setup_health))
        .route("/readyz", get(unavailable_ready))
        .route("/api/v1/auth/state", get(unavailable_state));

    #[cfg(all(feature = "embed-webui", not(debug_assertions)))]
    if serve_embedded_webui {
        return policy.protect(router.fallback(crate::serve_embedded_webui_or_not_found));
    }
    let _ = serve_embedded_webui;
    policy.protect(router.fallback(setup_not_found))
}

async fn unavailable_ready() -> impl IntoResponse {
    (
        StatusCode::SERVICE_UNAVAILABLE,
        Json(serde_json::json!({ "status": "unavailable" })),
    )
}

async fn unavailable_state() -> impl IntoResponse {
    Json(SetupStateResponse {
        mode: "unavailable",
        authenticated: false,
        setup_authorized: false,
        database_configured: false,
        username: None,
    })
}

async fn setup_state(
    State(runtime): State<Arc<SetupRuntime>>,
    headers: HeaderMap,
) -> impl IntoResponse {
    let session = runtime.setup_session.lock().await;
    let authorized = cookie(&headers, SETUP_COOKIE)
        .zip(session.as_deref())
        .is_some_and(|(cookie, expected)| cookie == expected);
    Json(SetupStateResponse {
        mode: "setup",
        authenticated: false,
        setup_authorized: authorized,
        database_configured: runtime.upgraded_database.is_some(),
        username: None,
    })
}

async fn claim_setup(
    State(runtime): State<Arc<SetupRuntime>>,
    Extension(origin): Extension<RequestOrigin>,
    headers: HeaderMap,
    Json(input): Json<ClaimInput>,
) -> Response {
    if let Err(response) = validate_web_request(Some(&origin), &headers, true) {
        return *response;
    }
    let mut token = runtime.setup_token.lock().await;
    if token.as_deref() != Some(input.token.as_str()) {
        return auth_error(StatusCode::UNAUTHORIZED, "invalid_setup_token");
    }
    token.take();
    let session = Uuid::new_v4().simple().to_string();
    *runtime.setup_session.lock().await = Some(session.clone());
    let secure = origin.is_secure();
    let secure = if secure { "; Secure" } else { "" };
    let value =
        format!("{SETUP_COOKIE}={session}; Path=/api/v1; HttpOnly; SameSite=Strict{secure}");
    let mut response = StatusCode::NO_CONTENT.into_response();
    if let Ok(value) = HeaderValue::from_str(&value) {
        response.headers_mut().append(header::SET_COOKIE, value);
    }
    response
}

async fn test_database(
    State(runtime): State<Arc<SetupRuntime>>,
    Extension(origin): Extension<RequestOrigin>,
    headers: HeaderMap,
    Json(input): Json<TestInput>,
) -> Response {
    if let Err(response) = authorize_setup(&runtime, &origin, &headers, true).await {
        return *response;
    }
    let Some(database) = runtime
        .upgraded_database
        .as_ref()
        .or(input.database.as_ref())
    else {
        return auth_error(StatusCode::BAD_REQUEST, "invalid_database_config");
    };
    let config = match gateway_config(&runtime.startup.gateway, database) {
        Ok(config) => config,
        Err(_) => return auth_error(StatusCode::BAD_REQUEST, "invalid_database_config"),
    };
    match Gateway::check_postgres_storage(&config.storage.postgres).await {
        Ok(()) => StatusCode::NO_CONTENT.into_response(),
        Err(error) => {
            tracing::warn!(error = %redacted_database_error(&error), "database preflight failed");
            auth_error(StatusCode::BAD_REQUEST, "database_unavailable")
        }
    }
}

async fn complete_setup(
    State(runtime): State<Arc<SetupRuntime>>,
    Extension(origin): Extension<RequestOrigin>,
    headers: HeaderMap,
    Json(input): Json<CompleteInput>,
) -> Response {
    if let Err(response) = authorize_setup(&runtime, &origin, &headers, true).await {
        return *response;
    }
    let _completion = runtime.completion.lock().await;
    let mut setup_session = runtime.setup_session.lock().await;
    if cookie(&headers, SETUP_COOKIE)
        .zip(setup_session.as_deref())
        .is_none_or(|(cookie, expected)| cookie != expected)
    {
        return auth_error(StatusCode::CONFLICT, "setup_complete");
    }
    let artifact_settings = stravia_core::agent::artifact::ArtifactSettings {
        client_base_url: input.client_base_url,
        ..Default::default()
    };
    if let Err(error) = artifact_settings.validate_for_save() {
        return (
            StatusCode::BAD_REQUEST,
            Json(serde_json::json!({ "error": error.to_string() })),
        )
            .into_response();
    }
    let Some(database) = runtime
        .upgraded_database
        .as_ref()
        .or(input.database.as_ref())
    else {
        return auth_error(StatusCode::BAD_REQUEST, "invalid_database_config");
    };
    let gateway_config = match gateway_config(&runtime.startup.gateway, database) {
        Ok(config) => config,
        Err(_) => return auth_error(StatusCode::BAD_REQUEST, "invalid_database_config"),
    };
    if let Err(error) = Gateway::check_postgres_storage(&gateway_config.storage.postgres).await {
        tracing::warn!(error = %redacted_database_error(&error), "database preflight failed");
        return auth_error(StatusCode::BAD_REQUEST, "database_unavailable");
    }

    // 首次设置需先验证旧配置及目标目录，把新内容写入同目录临时文件。
    // 历史冲突时直接丢弃临时文件；仅在双账迁移成功后原子发布。
    let path = &runtime.startup.config_path;
    // 保留升级时的原配置，受管 sidecar 的临时连接信息不能落盘。
    let staged = match runtime
        .upgraded_database
        .is_none()
        .then(|| stage_database_config(path, database))
        .transpose()
    {
        Ok(staged) => staged,
        Err(error) => {
            tracing::warn!(error = %error, "server configuration staging failed");
            return auth_error(StatusCode::INTERNAL_SERVER_ERROR, "config_save_failed");
        }
    };
    let (prepared, _guard) = match prepare_gateway(
        gateway_config,
        database,
        false,
        runtime.startup.extensions.post_prepare_hook.as_deref(),
    )
    .await
    {
        Ok(prepared) => prepared,
        Err(error) => {
            tracing::warn!(error = %redacted_database_error(&error), "database migration failed");
            return auth_error(StatusCode::SERVICE_UNAVAILABLE, "database_unavailable");
        }
    };
    if let Some(staged) = staged
        && let Err(error) = staged.persist(path)
    {
        tracing::warn!(error = %error.error, "atomic server configuration replacement failed");
        return auth_error(StatusCode::INTERNAL_SERVER_ERROR, "config_save_failed");
    }
    let storage = prepared.storage();
    let artifact_json = match serde_json::to_string(&artifact_settings) {
        Ok(value) => value,
        Err(_) => return auth_error(StatusCode::INTERNAL_SERVER_ERROR, "config_save_failed"),
    };
    let auth = AdminAuth::new(storage.clone());
    let has_admin = match auth.has_admin().await {
        Ok(value) => value,
        Err(error) => return map_setup_auth_error(error),
    };
    if !has_admin {
        if storage
            .settings()
            .set("artifact_settings", &artifact_json)
            .await
            .is_err()
        {
            return auth_error(StatusCode::INTERNAL_SERVER_ERROR, "config_save_failed");
        }
        if let Err(error) = auth.create_admin(&input.username, &input.password).await {
            if matches!(&error, AuthError::Conflict) {
                match auth.has_admin().await {
                    Ok(true) => {}
                    Ok(false) => return map_setup_auth_error(error),
                    Err(check_error) => return map_setup_auth_error(check_error),
                }
            } else {
                return map_setup_auth_error(error);
            }
        }
    }

    // Once an administrator exists, setup authorization is permanently gone even if
    // the full Gateway cannot start. Concurrent requests observe unavailable mode.
    *setup_session = None;
    drop(setup_session);
    *runtime.setup_token.lock().await = None;
    *runtime.current.write().await = unavailable_router(&runtime);

    let (gateway, routes) = {
        use stravia_admin::PreparedGatewayAdminExt;
        match runtime
            .startup
            .extensions
            .start_gateway(prepared.with_admin())
            .await
        {
            Ok(value) => value,
            Err(error) => {
                tracing::warn!(error = %redacted_database_error(&error), "gateway initialization failed");
                return clear_setup_cookie(
                    &origin,
                    auth_error(StatusCode::SERVICE_UNAVAILABLE, "gateway_unavailable"),
                );
            }
        }
    };
    let auth = AdminAuth::new(gateway.storage.clone());
    let normal = normal_app(gateway.clone(), auth, &runtime.startup, routes);
    // 保留首次设置创建的 Gateway；路由状态切换不能丢失宿主的关闭入口。
    *runtime.shutdown.lock().await = Some(gateway);
    *runtime.current.write().await = normal;
    clear_setup_cookie(
        &origin,
        Json(serde_json::json!({ "mode": "server" })).into_response(),
    )
}

fn clear_setup_cookie(origin: &RequestOrigin, mut response: Response) -> Response {
    let secure = if origin.is_secure() { "; Secure" } else { "" };
    let value =
        format!("{SETUP_COOKIE}=; Path=/api/v1; HttpOnly; SameSite=Strict; Max-Age=0{secure}");
    if let Ok(value) = HeaderValue::from_str(&value) {
        response.headers_mut().append(header::SET_COOKIE, value);
    }
    response
}

async fn authorize_setup(
    runtime: &SetupRuntime,
    origin: &RequestOrigin,
    headers: &HeaderMap,
    json: bool,
) -> Result<(), Box<Response>> {
    validate_web_request(Some(origin), headers, json)?;
    let session = runtime.setup_session.lock().await;
    if cookie(headers, SETUP_COOKIE)
        .zip(session.as_deref())
        .is_some_and(|(a, b)| a == b)
    {
        Ok(())
    } else {
        Err(Box::new(auth_error(
            StatusCode::UNAUTHORIZED,
            "setup_unauthorized",
        )))
    }
}

fn stage_database_config(
    path: &Path,
    database: &DatabaseConfig,
) -> anyhow::Result<tempfile::NamedTempFile> {
    validate_database_config(database)?;
    let parent = path
        .parent()
        .filter(|path| !path.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."));
    std::fs::create_dir_all(parent).context("create configuration directory")?;
    // 初始配置可以只有 cache；选择数据库时保留共享预算。
    let mut config = read_server_config(path)?.unwrap_or_default();
    if path.try_exists()? {
        // rename 在 Unix 上可能覆盖只读文件；不能把目录可写当成目标文件可写。
        std::fs::OpenOptions::new()
            .write(true)
            .open(path)
            .context("configuration is not writable")?;
    }
    config.database = Some(database.clone());
    let source = toml::to_string_pretty(&config)?;
    let mut temporary = tempfile::NamedTempFile::new_in(parent)
        .context("configuration directory is not writable")?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        temporary
            .as_file()
            .set_permissions(std::fs::Permissions::from_mode(0o600))?;
    }
    temporary.write_all(source.as_bytes())?;
    temporary.as_file().sync_all()?;
    Ok(temporary)
}

fn validate_database_config(database: &DatabaseConfig) -> anyhow::Result<()> {
    match database {
        DatabaseConfig::Sqlite {} => {}
        DatabaseConfig::Postgres {
            url,
            direct_url,
            max_connections,
            min_connections,
            ..
        } => {
            let valid_url = |url: &str| {
                url::Url::parse(url.trim()).ok().is_some_and(|url| {
                    matches!(url.scheme(), "postgres" | "postgresql") && url.host_str().is_some()
                })
            };
            if !valid_url(url) || direct_url.as_deref().is_some_and(|url| !valid_url(url)) {
                bail!("PostgreSQL URL is invalid");
            }
            if *max_connections == 0 || min_connections > max_connections {
                bail!("PostgreSQL pool sizes are invalid");
            }
        }
    }
    Ok(())
}

fn normal_app(
    gateway: Gateway,
    auth: AdminAuth,
    startup: &ServerStartupConfig,
    extensions: crate::MountedHttpRoutes,
) -> Router {
    build_http_app(
        gateway,
        HttpAppConfig {
            admin_auth: auth,
            admin_mode: AdminMode::Server,
            admin_entry: startup.admin_entry.clone(),
            desktop_cors_origins: Vec::new(),
            proxy_cors_origins: startup.proxy_cors_origins.clone(),
            serve_embedded_webui: startup.serve_embedded_webui,
            extensions,
        },
    )
}

fn map_setup_auth_error(error: AuthError) -> Response {
    match error {
        AuthError::Conflict => auth_error(StatusCode::CONFLICT, "admin_exists"),
        AuthError::InvalidInput(_) => auth_error(StatusCode::BAD_REQUEST, "invalid_credentials"),
        AuthError::InvalidCredentials | AuthError::Unauthorized => {
            auth_error(StatusCode::UNAUTHORIZED, "unauthorized")
        }
        AuthError::Storage(_) => auth_error(StatusCode::SERVICE_UNAVAILABLE, "auth_unavailable"),
    }
}

fn auth_to_anyhow(error: AuthError) -> anyhow::Error {
    match error {
        AuthError::InvalidCredentials => anyhow::anyhow!("invalid administrator credentials"),
        AuthError::Unauthorized => anyhow::anyhow!("administrator authorization failed"),
        AuthError::Conflict => anyhow::anyhow!("administrator already exists"),
        AuthError::InvalidInput(message) => anyhow::anyhow!(message),
        AuthError::Storage(error) => error,
    }
}

fn redacted_database_error(error: &anyhow::Error) -> String {
    let message = error.to_string();
    if message.contains("postgres://") || message.contains("postgresql://") {
        "database operation failed".to_string()
    } else {
        message
    }
}

// 嵌入式实例以初始化用户连接，不能仅依赖 PG 的超级用户预留槽位。
const _: () = {
    use stravia_pg_sidecar::RuntimeProfile;
    let budget = SqlStorageConfig::DEFAULT_MAX_CONNECTIONS
        + stravia_core::agent::LocalArtifactStore::LOCK_MAX_CONNECTIONS
        + 1 // LISTEN
        + 8; // 运维、启动与停机探活
    assert!(budget <= RuntimeProfile::Server.max_connections());
    assert!(budget <= RuntimeProfile::Desktop.max_connections());
};

fn default_max_connections() -> u32 {
    SqlStorageConfig::DEFAULT_MAX_CONNECTIONS
}

fn default_min_connections() -> u32 {
    1
}

fn default_cache_capacity_mb() -> u32 {
    GatewayCacheConfig::DEFAULT_CAPACITY_MB
}

async fn setup_not_found() -> StatusCode {
    StatusCode::NOT_FOUND
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::body::{Body, to_bytes};
    use serde_json::{Value, json};
    use stravia_admin::GatewayAdminExt;
    use stravia_core_test_support::Pg18V2TestDb;

    fn pg_target(db: &Pg18V2TestDb) -> Value {
        json!({"backend":"postgres", "url":db.database_url()})
    }

    fn startup(directory: &Path) -> ServerStartupConfig {
        stravia_core::test_support::enable_shared_test_cache();
        ServerStartupConfig {
            config_path: directory.join("server.toml"),
            gateway: GatewayConfig {
                data_dir: directory.join("data"),
                ..Default::default()
            },
            admin_entry: crate::AdminEntryPolicy::default(),
            proxy_cors_origins: Vec::new(),
            serve_embedded_webui: false,
            extensions: Default::default(),
        }
    }

    #[tokio::test]
    async fn first_setup_rejects_sqlite_and_missing_targets_without_writing() -> anyhow::Result<()>
    {
        let dir = tempfile::tempdir()?;
        let config = startup(dir.path());
        let prepared = prepare_server_app(config.clone()).await?;
        let session = claim(&prepared).await?;
        for database in [json!({"backend":"sqlite"}), Value::Null] {
            for path in ["/api/v1/setup/test", "/api/v1/setup/complete"] {
                let response = prepared
                    .app
                    .clone()
                    .oneshot(post(path, completion(database.clone()), &session)?)
                    .await?;
                assert_eq!(response.status(), StatusCode::BAD_REQUEST);
                assert_eq!(
                    response_json(response).await?["code"],
                    "invalid_database_config"
                );
            }
        }
        prepared.shutdown().await;
        assert!(!config.config_path.exists());
        std::fs::write(&config.config_path, "[database]\nbackend='sqlite'\n")?;
        assert!(prepare_server_app(config.clone()).await.is_err());
        assert!(!DataPaths::new(&config.gateway.data_dir).database().exists());
        Ok(())
    }

    #[tokio::test]
    #[ignore = "pg18"]
    async fn upgraded_setup_uses_only_the_runtime_database_and_preserves_config()
    -> anyhow::Result<()> {
        // 从升级完成、尚无管理员的交接点开始，使用真实 PostgreSQL 连接走完整设置路由。
        for supplied in [Value::Null, json!({"backend": "sqlite"})] {
            let db = Pg18V2TestDb::open_from_env_or_local(&[]).await?;
            let directory = tempfile::tempdir()?;
            let config = startup(directory.path());
            let original = "[database]\nbackend='sqlite'\n[cache]\ncapacity_mb=7\n";
            std::fs::write(&config.config_path, original)?;
            let target = serde_json::from_value(pg_target(&db))?;
            let prepared = prepare_setup(config.clone(), Some(target), None).await;
            let session = claim(&prepared).await?;
            let current = state(&prepared.app, &session).await?;
            assert_eq!(current["database_configured"], true);
            assert!(current.get("database").is_none());
            let response = prepared
                .app
                .clone()
                .oneshot(post(
                    "/api/v1/setup/test",
                    json!({"database": supplied}),
                    &session,
                )?)
                .await?;
            assert_eq!(response.status(), StatusCode::NO_CONTENT);
            let response = prepared
                .app
                .clone()
                .oneshot(post(
                    "/api/v1/setup/complete",
                    completion(supplied),
                    &session,
                )?)
                .await?;
            assert_eq!(response.status(), StatusCode::OK);
            prepared.shutdown().await;
            // 不在断言失败时打印可能含临时连接地址的配置。
            assert!(std::fs::read_to_string(&config.config_path)? == original);
            assert!(!DataPaths::new(&config.gateway.data_dir).database().exists());
            let storage = stravia_core::storage::pg18::Pg18DomainStore::new(db.pool().clone());
            assert!(
                AdminAuth::new(Arc::new(storage))
                    .has_admin()
                    .await
                    .map_err(auth_to_anyhow)?
            );
            db.cleanup().await?;
        }
        Ok(())
    }

    #[tokio::test]
    async fn empty_data_directory_allows_first_setup() -> anyhow::Result<()> {
        let directory = tempfile::tempdir()?;
        let config = startup(directory.path());
        std::fs::create_dir_all(&config.gateway.data_dir)?;
        let prepared = prepare_server_app(config).await?;
        claim(&prepared).await?;
        Ok(())
    }

    #[tokio::test]
    async fn missing_database_config_preserves_existing_sqlite_files() -> anyhow::Result<()> {
        for suffix in ["", "-wal", "-journal"] {
            let directory = tempfile::tempdir()?;
            let config = startup(directory.path());
            let paths = DataPaths::new(&config.gateway.data_dir);
            std::fs::create_dir_all(paths.database_dir())?;
            let file = sqlite_sidecar(&paths.database(), suffix);
            std::fs::write(&file, b"existing data")?;
            for state in [
                None,
                Some("{invalid"),
                Some(r#"{"migration_from_sqlite":{"status":"completed"}}"#),
            ] {
                if let Some(state) = state {
                    std::fs::write(config.gateway.data_dir.join("pg-state.json"), state)?;
                }
                let error = prepare_server_app(config.clone())
                    .await
                    .err()
                    .context("existing SQLite files must block first setup")?;
                match state {
                    None => {
                        assert!(error.is::<MissingDatabaseConfig>());
                        let message = error.to_string();
                        assert!(message.contains("SQLite") && message.contains("PostgreSQL 18"));
                    }
                    Some("{invalid") => {
                        assert!(error.to_string().contains("Invalid pg-state.json"))
                    }
                    Some(_) => assert_eq!(error.to_string(), legacy_upgrade::MISSING_TARGET),
                }
                assert_eq!(std::fs::read(&file)?, b"existing data");
                assert!(!config.config_path.try_exists()?);
            }
            std::fs::write(&config.config_path, "")?;
            let error = prepare_server_app(config)
                .await
                .err()
                .context("empty configuration accepted")?;
            assert_eq!(error.to_string(), legacy_upgrade::MISSING_TARGET);
        }
        Ok(())
    }

    #[tokio::test]
    async fn missing_config_and_orphaned_pg_state_never_offer_setup() -> anyhow::Result<()> {
        for (state, expected) in [
            (
                r#"{"migration_from_sqlite":{"status":"completed"}}"#,
                legacy_upgrade::MISSING_TARGET,
            ),
            (
                r#"{"migration_from_sqlite":{"status":"publishing"}}"#,
                legacy_upgrade::MISSING_TARGET,
            ),
            ("{invalid", "Invalid pg-state.json"),
        ] {
            let directory = tempfile::tempdir()?;
            let config = startup(directory.path());
            std::fs::create_dir_all(&config.gateway.data_dir)?;
            std::fs::write(config.gateway.data_dir.join("pg-state.json"), state)?;
            let error = prepare_server_app(config)
                .await
                .err()
                .context("orphaned PG state entered setup")?;
            assert_eq!(error.to_string(), expected);
        }
        Ok(())
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn dangling_pg_cluster_never_offers_setup() -> anyhow::Result<()> {
        let directory = tempfile::tempdir()?;
        let config = startup(directory.path());
        let root = &config.gateway.data_dir;
        std::fs::create_dir_all(root.join("pg-data"))?;
        std::os::unix::fs::symlink("missing", root.join("pg-data/18"))?;
        for migrated in [false, true] {
            if migrated {
                std::fs::write(
                    root.join("pg-state.json"),
                    r#"{"migration_from_sqlite":{"status":"completed"}}"#,
                )?;
            }
            let error = prepare_server_app(config.clone())
                .await
                .err()
                .context("dangling PG cluster entered setup")?;
            assert!(error.to_string().contains("symbolic link"));
        }
        Ok(())
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn linked_database_directory_blocks_setup() -> anyhow::Result<()> {
        let directory = tempfile::tempdir()?;
        let config = startup(directory.path());
        std::fs::create_dir_all(&config.gateway.data_dir)?;
        let target = tempfile::tempdir()?;
        let paths = DataPaths::new(&config.gateway.data_dir);
        std::os::unix::fs::symlink(target.path(), paths.database_dir())?;
        let error = prepare_server_app(config)
            .await
            .err()
            .context("linked database directory accepted")?;
        assert!(error.to_string().contains("symbolic link"));
        Ok(())
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn inaccessible_database_directory_blocks_setup() -> anyhow::Result<()> {
        use std::os::unix::fs::PermissionsExt;

        let directory = tempfile::tempdir()?;
        let config = startup(directory.path());
        let paths = DataPaths::new(&config.gateway.data_dir);
        let db = paths.database_dir();
        std::fs::create_dir_all(&db)?;
        std::fs::write(paths.database(), b"existing data")?;
        let permissions = std::fs::metadata(&db)?.permissions();
        std::fs::set_permissions(&db, std::fs::Permissions::from_mode(0o000))?;
        // root 等特权用户可能绕过目录权限，无法构造 PermissionDenied。
        let accessible = std::fs::symlink_metadata(paths.database()).is_ok();
        let result = prepare_server_app(config).await;
        std::fs::set_permissions(&db, permissions)?;
        let error = result.err().context("inaccessible database accepted")?;
        if accessible {
            assert!(error.is::<MissingDatabaseConfig>());
        } else {
            let cause = error
                .downcast_ref::<std::io::Error>()
                .context("missing I/O error")?;
            assert_eq!(cause.kind(), std::io::ErrorKind::PermissionDenied);
        }
        Ok(())
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn dangling_sqlite_link_blocks_setup() -> anyhow::Result<()> {
        let directory = tempfile::tempdir()?;
        let config = startup(directory.path());
        let paths = DataPaths::new(&config.gateway.data_dir);
        std::fs::create_dir_all(paths.database_dir())?;
        std::os::unix::fs::symlink("missing", paths.database())?;
        let error = prepare_server_app(config)
            .await
            .err()
            .context("dangling link accepted")?;
        assert!(error.to_string().contains("symbolic link"));
        Ok(())
    }

    #[tokio::test]
    async fn invalid_instance_window_mode_rejects_first_setup() -> anyhow::Result<()> {
        let dir = tempfile::tempdir()?;
        let mut config = startup(dir.path());
        config.gateway.test_instance_window_mode = Some("invalid");
        let error = prepare_server_app(config)
            .await
            .err()
            .expect("must not enter setup");
        assert!(error.to_string().contains("STRAVIA_INSTANCE_WINDOW_MODE"));
        Ok(())
    }

    fn post(path: &str, input: Value, session: &str) -> anyhow::Result<Request> {
        Ok(Request::post(path)
            .header(header::HOST, "localhost")
            .header(header::ORIGIN, "http://localhost")
            .header(header::CONTENT_TYPE, "application/json")
            .header("x-stravia-csrf", "1")
            .header(header::COOKIE, session)
            .body(Body::from(serde_json::to_vec(&input)?))?)
    }

    async fn response_json(response: Response) -> anyhow::Result<Value> {
        let body = to_bytes(response.into_body(), usize::MAX).await?;
        Ok(serde_json::from_slice(&body)?)
    }

    async fn claim(prepared: &PreparedServerApp) -> anyhow::Result<String> {
        let response = prepared
            .app
            .clone()
            .oneshot(post(
                "/api/v1/setup/claim",
                json!({ "token": prepared.setup_token.as_ref().expect("setup token") }),
                "",
            )?)
            .await?;
        assert_eq!(response.status(), StatusCode::NO_CONTENT);
        Ok(response.headers()[header::SET_COOKIE]
            .to_str()?
            .split(';')
            .next()
            .expect("setup cookie")
            .to_string())
    }

    fn completion(database: Value) -> Value {
        json!({
            "database": database,
            "username": "setup-admin",
            "password": "setup-regression-password",
            "client_base_url": "http://localhost:8080"
        })
    }

    async fn state(app: &Router, session: &str) -> anyhow::Result<Value> {
        let response = app
            .clone()
            .oneshot(
                Request::get("/api/v1/auth/state")
                    .header(header::HOST, "localhost")
                    .header(header::COOKIE, session)
                    .body(Body::empty())?,
            )
            .await?;
        assert_eq!(response.status(), StatusCode::OK);
        response_json(response).await
    }

    struct FailingHost;

    #[async_trait::async_trait]
    impl crate::ServerHostExtension for FailingHost {
        async fn mount_gateway(
            &self,
            _: &Gateway,
            _: &mut stravia_core::GatewayExtensions,
        ) -> anyhow::Result<crate::MountedHttpRoutes> {
            anyhow::bail!("host mount failed")
        }
    }

    #[tokio::test]
    async fn duplicate_host_registration_fails_before_mount() -> anyhow::Result<()> {
        let dir = tempfile::tempdir()?;
        let config = startup(dir.path());
        let extensions = config
            .extensions
            .with_host_extension(Arc::new(FailingHost))
            .with_host_extension(Arc::new(FailingHost));
        let error = extensions
            .start_gateway(Gateway::prepare(config.gateway).await?)
            .await
            .err()
            .expect("duplicate host must prevent startup");
        assert_eq!(
            error.downcast::<stravia_core::SlotConflict>()?.0,
            "host_extension"
        );
        Ok(())
    }

    #[tokio::test]
    #[ignore = "pg18"]
    async fn setup_stays_unavailable_after_mount_failure_or_host_conflict() -> anyhow::Result<()> {
        for duplicate in [false, true] {
            let db = Pg18V2TestDb::open_from_env_or_local(&[]).await?;
            let dir = tempfile::tempdir()?;
            let mut config = startup(dir.path());
            config.extensions = config.extensions.with_host_extension(Arc::new(FailingHost));
            if duplicate {
                config.extensions = config.extensions.with_host_extension(Arc::new(FailingHost));
            }
            let prepared = prepare_server_app(config).await?;
            let session = claim(&prepared).await?;
            let response = prepared
                .app
                .clone()
                .oneshot(post(
                    "/api/v1/setup/complete",
                    completion(pg_target(&db)),
                    &session,
                )?)
                .await?;
            assert_eq!(response.status(), StatusCode::SERVICE_UNAVAILABLE);
            assert_eq!(
                response_json(response).await?["code"],
                "gateway_unavailable"
            );
            let unavailable = state(&prepared.app, &session).await?;
            assert_eq!(unavailable["mode"], "unavailable");
            assert_eq!(unavailable["setup_authorized"], false);
            let ready = prepared
                .app
                .clone()
                .oneshot(Request::get("/readyz").body(Body::empty())?)
                .await?;
            assert_eq!(ready.status(), StatusCode::SERVICE_UNAVAILABLE);
            assert_eq!(response_json(ready).await?["status"], "unavailable");
            prepared.shutdown().await;
            db.cleanup().await?;
        }
        Ok(())
    }

    #[tokio::test]
    #[ignore = "pg18"]
    async fn host_routes_are_bound_to_each_start_and_slots_cannot_be_overwritten()
    -> anyhow::Result<()> {
        use stravia_core::{
            GatewayExtension, GatewayExtensions, SlotConflict, policy::AllowAllPolicyResolver,
        };
        struct Host;
        #[async_trait::async_trait]
        impl GatewayExtension for Host {
            async fn install(
                &self,
                _: &Gateway,
                ext: &mut GatewayExtensions,
            ) -> anyhow::Result<()> {
                ext.policy_resolver = Some(Arc::new(AllowAllPolicyResolver));
                Ok(())
            }
        }
        #[async_trait::async_trait]
        impl crate::ServerHostExtension for Host {
            async fn mount_gateway(
                &self,
                gateway: &Gateway,
                ext: &mut GatewayExtensions,
            ) -> anyhow::Result<crate::MountedHttpRoutes> {
                self.install(gateway, ext).await?;
                let storage = Arc::downgrade(&gateway.storage);
                let routes = Router::new().route(
                    "/host",
                    get(move |State(gateway): State<Gateway>| async move {
                        Json(storage.ptr_eq(&Arc::downgrade(&gateway.storage)))
                    }),
                );
                let admin = Router::new().route("/host/admin", get(|| async { StatusCode::OK }));
                Ok(crate::MountedHttpRoutes::default()
                    .with_extra_public_routes(routes)
                    .with_extra_admin_routes(admin))
            }
        }
        async fn assert_bound(app: Router) -> anyhow::Result<()> {
            for (host, expected) in [
                ("localhost", StatusCode::UNAUTHORIZED),
                ("other.invalid", StatusCode::FORBIDDEN),
            ] {
                let response = app
                    .clone()
                    .oneshot(
                        Request::get("/api/v1/host/admin")
                            .header(header::HOST, host)
                            .body(Body::empty())?,
                    )
                    .await?;
                assert_eq!(response.status(), expected);
            }
            let response = app
                .oneshot(
                    Request::get("/api/v1/host")
                        .header(header::HOST, "localhost")
                        .body(Body::empty())?,
                )
                .await?;
            assert_eq!(response.status(), StatusCode::OK);
            assert_eq!(response_json(response).await?, true);
            Ok(())
        }
        let dir = tempfile::tempdir()?;
        let mut config = startup(dir.path());
        config.admin_entry = crate::AdminEntryPolicy::new(&["http://localhost".to_owned()], &[])?;
        config.extensions = config.extensions.with_host_extension(Arc::new(Host));
        let first = prepare_server_app(config.clone()).await?;
        let session = claim(&first).await?;
        let db = Pg18V2TestDb::open_from_env_or_local(&[]).await?;
        let response = first
            .app
            .clone()
            .oneshot(post(
                "/api/v1/setup/complete",
                completion(pg_target(&db)),
                &session,
            )?)
            .await?;
        assert_eq!(response.status(), StatusCode::OK);
        assert_bound(first.app.clone()).await?;
        first.shutdown().await;
        let restart = prepare_server_app(config.clone()).await?;
        assert_bound(restart.app.clone()).await?;
        restart.shutdown().await;

        for extensions in [
            config
                .extensions
                .clone()
                .with_gateway_extensions(Arc::new(Host)),
            crate::HttpAppExtensions::default()
                .with_gateway_extensions(Arc::new(Host))
                .with_gateway_extensions(Arc::new(Host)),
        ] {
            config.extensions = extensions;
            let error = prepare_server_app(config.clone())
                .await
                .err()
                .expect("duplicate slot must prevent startup");
            assert_eq!(error.downcast::<SlotConflict>()?.0, "policy_resolver");
        }
        db.cleanup().await
    }

    async fn listener_count(gateway: &Gateway) -> anyhow::Result<i64> {
        Ok(sqlx::query_scalar(
            "SELECT count(*) FROM pg_stat_activity WHERE datname=current_database() AND application_name='stravia-listen'",
        )
        .fetch_one(gateway.postgres_pool().context("PostgreSQL pool")?)
        .await?)
    }

    #[tokio::test]
    #[ignore = "pg18"]
    async fn server_setup_pg18_attaches_availability_and_releases_listener_on_shutdown()
    -> anyhow::Result<()> {
        let _logs = tracing::subscriber::set_default(
            tracing_subscriber::fmt()
                .with_max_level(tracing::Level::WARN)
                .with_test_writer()
                .finish(),
        );
        let db = Pg18V2TestDb::open_from_env_or_local(&[]).await?;
        let dir = tempfile::tempdir()?;
        let mut config = startup(dir.path());
        config.gateway.storage.backend = StorageBackendKind::Postgres;
        config.gateway.storage.postgres.url = Some(db.database_url().to_owned());
        config.gateway.config_poll_interval = std::time::Duration::from_secs(3);
        let (gateway, _) = config
            .extensions
            .start_gateway(Gateway::prepare(config.gateway).await?)
            .await?;
        assert_eq!(listener_count(&gateway).await?, 1);
        gateway.shutdown().await;
        assert_eq!(listener_count(&gateway).await?, 0);
        drop(gateway);
        db.cleanup().await
    }

    #[tokio::test]
    #[ignore = "pg18"]
    async fn graceful_cleanup_stops_observation_after_setup_and_configured_restart()
    -> anyhow::Result<()> {
        let directory = tempfile::tempdir()?;
        let config = startup(directory.path());
        let prepared = prepare_server_app(config.clone()).await?;
        let session = claim(&prepared).await?;
        let db = Pg18V2TestDb::open_from_env_or_local(&[]).await?;
        let response = prepared
            .app
            .clone()
            .oneshot(post(
                "/api/v1/setup/complete",
                completion(pg_target(&db)),
                &session,
            )?)
            .await?;
        assert_eq!(response.status(), StatusCode::OK);

        // 保持真实 Gateway 的观察句柄存活，确保关闭来自宿主而非最后一个引用 Drop。
        let gateway = prepared
            .shutdown
            .lock()
            .await
            .as_ref()
            .context("setup must retain its Gateway for shutdown")?
            .clone();
        assert_eq!(listener_count(&gateway).await?, 1);
        gateway.admin().observation_flush().await?;
        gateway
            .storage
            .settings()
            .set("shutdown_regression", "setup-persisted")
            .await?;
        let server = crate::start_http_server(("127.0.0.1", 0), prepared.app.clone()).await?;
        server.shutdown().await?;
        prepared.shutdown().await;
        assert!(
            gateway.admin().observation_flush().await.is_err(),
            "awaited cleanup must stop the observation writer even with live handles"
        );
        drop(gateway);

        let prepared = prepare_server_app(config).await?;
        assert!(prepared.setup_token.is_none());
        let gateway = prepared
            .shutdown
            .lock()
            .await
            .as_ref()
            .context("configured startup must retain its Gateway for shutdown")?
            .clone();
        assert_eq!(listener_count(&gateway).await?, 1);
        assert_eq!(
            gateway
                .storage
                .settings()
                .get("shutdown_regression")
                .await?,
            Some("setup-persisted".to_owned())
        );
        gateway.admin().observation_flush().await?;
        let server = crate::start_http_server(("127.0.0.1", 0), prepared.app.clone()).await?;
        server.shutdown().await?;
        prepared.shutdown().await;
        assert!(
            gateway.admin().observation_flush().await.is_err(),
            "configured startup must await the same real writer cleanup"
        );
        drop(gateway);
        db.cleanup().await
    }

    #[tokio::test]
    #[ignore = "pg18"]
    async fn cache_only_config_enters_setup_and_completion_preserves_cache() -> anyhow::Result<()> {
        let db = Pg18V2TestDb::open_from_env_or_local(&[]).await?;
        let directory = tempfile::tempdir()?;
        let startup = startup(directory.path());
        let config_path = startup.config_path.clone();
        std::fs::write(&config_path, "[cache]\ncapacity_mb = 7\n")?;
        assert!(read_database_config(&config_path)?.is_none());
        let target = serde_json::from_value(pg_target(&db))?;
        let staged = stage_database_config(&config_path, &target)?;
        let staged_config: toml::Value = toml::from_str(&std::fs::read_to_string(staged.path())?)?;
        assert_eq!(staged_config["cache"]["capacity_mb"].as_integer(), Some(7));

        let prepared = prepare_server_app(startup).await?;
        assert_eq!(
            state(&prepared.app, "").await?,
            json!({
                "mode": "setup", "authenticated": false,
                "setup_authorized": false, "username": null
            })
        );
        let session = claim(&prepared).await?;
        let response = prepared
            .app
            .clone()
            .oneshot(post(
                "/api/v1/setup/complete",
                completion(pg_target(&db)),
                &session,
            )?)
            .await?;
        assert_eq!(response.status(), StatusCode::OK);
        assert!(
            response.headers()[header::SET_COOKIE]
                .to_str()?
                .contains("Max-Age=0")
        );
        assert_eq!(response_json(response).await?, json!({ "mode": "server" }));

        let saved: toml::Value = toml::from_str(&std::fs::read_to_string(&config_path)?)?;
        assert_eq!(saved["database"]["backend"].as_str(), Some("postgres"));
        assert_eq!(saved["cache"]["capacity_mb"].as_integer(), Some(7));
        assert!(matches!(
            read_database_config(&config_path)?,
            Some(DatabaseConfig::Postgres { url, .. }) if url == db.database_url()
        ));
        assert_eq!(
            state(&prepared.app, &session).await?,
            json!({
                "mode": "server", "auth_mode": "single_admin", "authenticated": false,
                "setup_authorized": false, "username": null
            })
        );
        prepared.shutdown().await;
        db.cleanup().await
    }

    #[test]
    fn cache_rejects_unknown_fields_without_exposing_values() -> anyhow::Result<()> {
        let directory = tempfile::tempdir()?;
        let path = directory.path().join("server.toml");
        let user = "cache-user";
        let password = "cache-secret";
        let host = "cache.invalid";
        std::fs::write(
            &path,
            format!("[cache]\nredis_url = \"redis://{user}:{password}@{host}:6379/0\"\n"),
        )?;
        let Err(error) = read_server_config(&path) else {
            anyhow::bail!("unknown cache field accepted");
        };
        let message = format!("{error:#}");
        assert!(message.contains("[cache]"));
        assert!(message.contains("capacity_mb"));
        for value in [user, password, host] {
            assert!(!message.contains(value));
        }
        Ok(())
    }

    #[test]
    fn empty_cache_section_uses_gateway_default_budget() -> anyhow::Result<()> {
        let file: ServerFileConfig = toml::from_str("[cache]\n")?;
        let cache = file
            .cache
            .context("missing cache section")?
            .gateway_cache()?;
        assert_eq!(
            cache.capacity_bytes,
            GatewayCacheConfig::default().capacity_bytes
        );
        assert_eq!(cache.capacity_bytes, 64 * 1024 * 1024);
        Ok(())
    }

    #[tokio::test]
    #[ignore = "pg18"]
    async fn postgres_with_cache_budget_reaches_database_preflight() -> anyhow::Result<()> {
        let cache_only = "[cache]\ncapacity_mb = 9\n";
        let expected = "database_unavailable";
        let directory = tempfile::tempdir()?;
        let startup = startup(directory.path());
        let config_path = startup.config_path.clone();
        let data_dir = startup.gateway.data_dir.clone();
        std::fs::write(&config_path, cache_only)?;
        let prepared = prepare_server_app(startup).await?;
        let session = claim(&prepared).await?;
        let postgres = json!({
            "backend": "postgres",
            "url": "postgres://database-user:database-secret@database.invalid:5432/setup",
            "max_connections": 1,
            "min_connections": 0
        });

        for (path, input) in [
            (
                "/api/v1/setup/test",
                json!({ "database": postgres.clone() }),
            ),
            ("/api/v1/setup/complete", completion(postgres)),
        ] {
            let response = tokio::time::timeout(
                Duration::from_secs(2),
                prepared.app.clone().oneshot(post(path, input, &session)?),
            )
            .await??;
            assert_eq!(response.status(), StatusCode::BAD_REQUEST);
            assert!(!response.headers().contains_key(header::SET_COOKIE));
            assert_eq!(
                response_json(response).await?,
                json!({ "error": expected, "code": expected })
            );
            assert_eq!(std::fs::read_to_string(&config_path)?, cache_only);
            assert!(
                !data_dir.exists(),
                "preflight must not open storage or create an admin"
            );
            assert_eq!(
                state(&prepared.app, &session).await?,
                json!({
                    "mode": "setup", "authenticated": false,
                    "setup_authorized": true, "username": null
                })
            );
        }

        let db = Pg18V2TestDb::open_from_env_or_local(&[]).await?;
        let response = prepared
            .app
            .clone()
            .oneshot(post(
                "/api/v1/setup/complete",
                completion(pg_target(&db)),
                &session,
            )?)
            .await?;
        assert_eq!(response.status(), StatusCode::OK);
        assert_eq!(response_json(response).await?, json!({ "mode": "server" }));
        let response = prepared
            .app
            .clone()
            .oneshot(post(
                "/api/v1/auth/login",
                json!({
                    "username": "setup-admin",
                    "password": "setup-regression-password"
                }),
                "",
            )?)
            .await?;
        assert_eq!(response.status(), StatusCode::OK);
        assert_eq!(response_json(response).await?["username"], "setup-admin");
        prepared.shutdown().await;
        db.cleanup().await
    }
}
