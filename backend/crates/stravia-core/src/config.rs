use std::path::PathBuf;
use std::time::Duration;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum StorageBackendKind {
    #[default]
    Sqlite,
    Postgres,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum SystemProxySource {
    /// Read proxy settings from process environment variables (`HTTP_PROXY`, `HTTPS_PROXY`, `ALL_PROXY`, `NO_PROXY`).
    #[default]
    Environment,
    /// Read proxy settings from desktop operating system configuration (with environment fallback on headless Linux).
    OperatingSystem,
}

#[derive(Debug, Clone)]
pub struct SqlStorageConfig {
    pub url: Option<String>,
    pub direct_url: Option<String>,
    pub max_connections: u32,
    pub min_connections: u32,
    pub idle_timeout: Option<Duration>,
}

impl SqlStorageConfig {
    pub const DEFAULT_MAX_CONNECTIONS: u32 = 10;
    pub fn configured_url(&self) -> Option<String> {
        self.url
            .as_deref()
            .map(str::trim)
            .filter(|value| !value.is_empty())
            .map(ToString::to_string)
    }
}

impl Default for SqlStorageConfig {
    fn default() -> Self {
        Self {
            url: None,
            direct_url: None,
            max_connections: Self::DEFAULT_MAX_CONNECTIONS,
            min_connections: 1,
            idle_timeout: Some(Duration::from_secs(300)),
        }
    }
}

#[derive(Debug, Clone)]
pub struct GatewayStorageConfig {
    pub backend: StorageBackendKind,
    pub postgres: SqlStorageConfig,
}

impl Default for GatewayStorageConfig {
    fn default() -> Self {
        Self {
            backend: StorageBackendKind::Sqlite,
            postgres: SqlStorageConfig::default(),
        }
    }
}

#[derive(Clone)]
pub struct GatewayCacheConfig {
    /// 全部可丢弃派生值共享的逻辑字节预算，不是进程 RSS 上限。
    pub capacity_bytes: usize,
    /// PostgreSQL 可选外部 Valkey / Redis-compatible 缓存；未配置或使用 SQLite 时采用进程内缓存。
    pub redis_url: Option<String>,
}

impl std::fmt::Debug for GatewayCacheConfig {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("GatewayCacheConfig")
            .field("capacity_bytes", &self.capacity_bytes)
            .field("redis_configured", &self.redis_url.is_some())
            .finish()
    }
}

impl Default for GatewayCacheConfig {
    fn default() -> Self {
        Self {
            capacity_bytes: 64 * 1024 * 1024,
            redis_url: None,
        }
    }
}

#[derive(Debug, Clone, Default)]
pub enum ProductUpdateSource {
    #[default]
    Shared,
    /// 独立覆盖未设置时使用内置地址，不继承 Worker 的环境变量。
    Independent(Option<String>),
}

#[derive(Debug, Clone, Default)]
pub enum ProductUpdateFeedConfig {
    #[default]
    CeReleasesV1,
    ChannelLatest {
        path_prefix: String,
        expected_edition: Option<String>,
    },
}

#[derive(Debug, Clone)]
pub struct GatewayConfig {
    /// 测试按网关注入启动值，避免并行用例修改进程环境。
    #[cfg(any(test, feature = "test-support"))]
    pub test_instance_window_mode: Option<&'static str>,
    pub data_dir: PathBuf,
    pub storage: GatewayStorageConfig,
    pub cache: GatewayCacheConfig,
    /// Whether the host permits product update discovery and cached offers.
    pub product_updates_enabled: bool,
    /// 宿主安装版本；缺省使用管理服务自身的包版本。
    pub product_version: Option<semver::Version>,
    pub product_update_source: ProductUpdateSource,
    pub product_update_feed: ProductUpdateFeedConfig,
    /// Whether this process has a trusted Desktop updater bridge.
    pub product_update_download_supported: bool,
    /// Public HTTPS update distribution URL override (`STRAVIA_UPDATER_URL`).
    /// `None` uses the built-in production service. An explicitly empty or invalid
    /// value fails update checks with `UPDATE_SOURCE_INVALID`, never falling back
    /// or blocking startup and unrelated application functionality.
    pub update_source_url: Option<String>,
    /// Loopback-only fixture origin for marketplace integration tests.
    #[cfg(any(test, feature = "test-support"))]
    pub test_plugin_marketplace_url: Option<String>,
    /// How often to poll the shared DB for a config epoch change and reload
    /// `model_cache` when a change is detected. Set to `Duration::ZERO` to
    /// disable (default for desktop / single-process deployments).
    pub config_poll_interval: Duration,
    /// Provider Catalog origin the guest fetches through host HTTP. `None`
    /// disables remote catalog access entirely — a gateway that never
    /// configured an origin fails closed instead of reaching the production
    /// service. Tests point it at an in-process fixture so the real guest
    /// still fetches across the production call boundary.
    pub catalog_base_url: Option<String>,
    /// Fetch the remote Provider Catalog in the background. Disabled by
    /// default so tests never reach the network; production deployments opt
    /// in explicitly.
    pub catalog_background_refresh: bool,
    /// Periodically refresh due plugin marketplace sources in the background
    /// (and immediately on startup / source configuration changes). Disabled
    /// by default so tests never reach external origins unexpectedly.
    pub marketplace_background_refresh: bool,
    /// Sample provider allowances after startup and periodically in the
    /// background. Disabled by default so tests do not issue background
    /// upstream quota requests unless explicitly opted in.
    pub allowance_background_refresh: bool,
    /// How `"system"` proxy selections resolve system proxies (`Environment` for Server, `OperatingSystem` for Desktop).
    pub system_proxy_source: SystemProxySource,
    /// 仅测试构建：模拟排队已用尽同步等待窗口，不改执行期限、查询等待或结果保留期。
    #[cfg(any(test, feature = "test-support"))]
    pub test_tool_wait_elapsed: bool,
    /// 仅测试构建：在持久 handoff 提交前与 loopback 控制器同步，不改变产品超时。
    #[cfg(any(test, feature = "test-support"))]
    pub test_handoff_barrier: Option<std::net::SocketAddr>,
    #[cfg(feature = "test-support")]
    pub test_cli_accounting: Option<String>,
}

impl GatewayConfig {
    pub fn product_update_url(&self) -> Option<&str> {
        match &self.product_update_source {
            ProductUpdateSource::Shared => self.update_source_url.as_deref(),
            ProductUpdateSource::Independent(url) => url.as_deref(),
        }
    }
}

impl Default for GatewayConfig {
    fn default() -> Self {
        Self {
            #[cfg(any(test, feature = "test-support"))]
            test_instance_window_mode: None,
            data_dir: default_data_dir(),
            storage: GatewayStorageConfig::default(),
            cache: GatewayCacheConfig::default(),
            product_updates_enabled: true,
            product_version: None,
            product_update_source: ProductUpdateSource::Shared,
            product_update_feed: ProductUpdateFeedConfig::default(),
            product_update_download_supported: false,
            update_source_url: None,
            #[cfg(any(test, feature = "test-support"))]
            test_plugin_marketplace_url: None,
            config_poll_interval: Duration::ZERO,
            catalog_base_url: None,
            catalog_background_refresh: false,
            marketplace_background_refresh: false,
            allowance_background_refresh: false,
            system_proxy_source: SystemProxySource::Environment,
            #[cfg(any(test, feature = "test-support"))]
            test_tool_wait_elapsed: false,
            #[cfg(any(test, feature = "test-support"))]
            test_handoff_barrier: None,
            #[cfg(feature = "test-support")]
            test_cli_accounting: None,
        }
    }
}

fn default_data_dir() -> PathBuf {
    PathBuf::from("~/.stravia")
}
