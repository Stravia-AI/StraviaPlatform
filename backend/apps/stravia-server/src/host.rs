//! 同步服务入口。最终二进制选择分配器，宿主随后初始化运行时。
use std::io::Write;
use std::net::SocketAddr;
use std::path::{Path, PathBuf};
use std::sync::{Arc, LazyLock};
use std::time::Duration;

use crate::{
    AdminEntryPolicy, DEFAULT_PORT, HttpAppExtensions, PostPrepareHook, ServerStartupConfig,
    StartupHttpApp, recover_admin_with_hook, standalone_local_origins, start_http_server,
};
use clap::{CommandFactory, FromArgMatches, Parser, Subcommand};
use stravia_core::config::GatewayConfig;
use stravia_core::data_paths::{DataPaths, resolve_data_dir};

pub struct ServerHostConfig {
    pub product_name: &'static str,
    pub binary_name: &'static str,
    pub version: &'static str,
    pub about: &'static str,
    pub log_name: &'static str,
    pub default_data_dir: &'static str,
    pub debug_data_dir: Option<&'static str>,
}

impl ServerHostConfig {
    pub fn community_default() -> Self {
        static DEBUG_DIR: LazyLock<String> = LazyLock::new(|| {
            repository_root()
                .join(".stravia-dev")
                .to_string_lossy()
                .into_owned()
        });
        Self {
            product_name: "Stravia",
            binary_name: "stravia-server",
            version: env!("CARGO_PKG_VERSION"),
            about: "Stravia Agent infra",
            log_name: "stravia-server",
            default_data_dir: "~/.stravia",
            debug_data_dir: Some(&DEBUG_DIR),
        }
    }

    fn data_dir(&self, development: bool) -> &'static str {
        if development {
            self.debug_data_dir.unwrap_or(self.default_data_dir)
        } else {
            self.default_data_dir
        }
    }
}

/// 每次启动独立构造宿主扩展。钩子不得在 `run_with` 之前启动线程。
#[async_trait::async_trait]
pub trait ServerHostHooks: Send + Sync {
    type ExtraArgs: clap::Args + Send + Sync + 'static;

    /// 默认沿用进程的分配器。使用 mimalloc 的二进制可在此实现中调用 `server_mimalloc!()`。
    fn configure_allocator() {}

    fn build_gateway_config(
        &self,
        common: &ServerCommonArgs,
        _extra: &Self::ExtraArgs,
        data_dir: PathBuf,
    ) -> anyhow::Result<GatewayConfig> {
        Ok(common.gateway_config(data_dir))
    }

    fn post_prepare_hook(&self) -> Option<Arc<dyn PostPrepareHook>> {
        None
    }

    fn prepare_runtime(
        &mut self,
        _common: &ServerCommonArgs,
        _extra: &Self::ExtraArgs,
        _data_dir: &Path,
    ) -> anyhow::Result<HttpAppExtensions> {
        Ok(HttpAppExtensions::default())
    }

    /// 自定义子命令完成时返回 true，跳过服务监听。
    async fn run_command(
        &self,
        _common: &ServerCommonArgs,
        _extra: &Self::ExtraArgs,
        _config_path: &Path,
        _gateway: &GatewayConfig,
    ) -> anyhow::Result<bool> {
        Ok(false)
    }

    async fn on_listener_bound(
        &self,
        _bind_host: &str,
        _local_addr: SocketAddr,
    ) -> anyhow::Result<()> {
        Ok(())
    }
    async fn on_prepared(&self, _setup_token_present: bool) -> anyhow::Result<()> {
        Ok(())
    }
    async fn on_before_shutdown(&self) {}
}

/// 在最终二进制的 `impl ServerHostHooks` 中选择 mimalloc，并配置空闲页回收。
/// 二进制须直接依赖 `mimalloc`，不要再单独声明 `#[global_allocator]`。
/// 宏只在调用方展开，其他链接服务库的进程不会引入分配器或其原生符号。
#[macro_export]
macro_rules! server_mimalloc {
    () => {
        fn configure_allocator() {
            #[global_allocator]
            static ALLOCATOR: ::mimalloc::MiMalloc = ::mimalloc::MiMalloc;

            unsafe extern "C" {
                fn mi_option_set_default(option: ::std::ffi::c_int, value: ::std::ffi::c_long);
            }
            // mimalloc v2/v3 的 mi_option_purge_delay 均为 15。空闲线程及时归还释放页，
            // 同时保留用户通过 MIMALLOC_PURGE_DELAY 显式覆盖默认值的能力。
            const MI_OPTION_PURGE_DELAY: ::std::ffi::c_int = 15;
            // SAFETY: MiMalloc 链接对应的原生实现，入口在启动工作线程前设置默认值。
            unsafe { mi_option_set_default(MI_OPTION_PURGE_DELAY, 0) }
        }
    };
}

// 限制每个常驻工作线程各自保留的压缩上下文、序列化缓冲和分配器工作集。
// 高并发部署仍可用 TOKIO_WORKER_THREADS 显式覆盖，不限制 blocking 线程池。
const DEFAULT_MAX_WORKER_THREADS: usize = 8;
const SHUTDOWN_DRAIN_TIMEOUT: Duration = Duration::from_secs(30);

fn resolve_worker_threads(env_override: Option<&str>, available_parallelism: usize) -> usize {
    if let Some(threads) = env_override
        .and_then(|value| value.trim().parse::<usize>().ok())
        .filter(|&count| count > 0)
    {
        return threads;
    }
    available_parallelism.clamp(1, DEFAULT_MAX_WORKER_THREADS)
}

fn build_runtime() -> anyhow::Result<tokio::runtime::Runtime> {
    let available = std::thread::available_parallelism()
        .map(usize::from)
        .unwrap_or(1);
    let workers = resolve_worker_threads(
        std::env::var("TOKIO_WORKER_THREADS").ok().as_deref(),
        available,
    );
    Ok(tokio::runtime::Builder::new_multi_thread()
        .worker_threads(workers)
        .enable_all()
        .build()?)
}

#[derive(Parser)]
struct Args<E: clap::Args> {
    #[command(subcommand)]
    command: Option<Command>,
    #[command(flatten)]
    common: ServerCommonArgs,
    #[command(flatten)]
    extra: E,
}

impl<E: clap::Args> Args<E> {
    fn cli(config: &ServerHostConfig) -> clap::Command {
        Self::command()
            .name(config.binary_name)
            .version(config.version)
            .about(config.about)
            .mut_arg("data_dir", |arg| {
                arg.default_value(config.data_dir(cfg!(debug_assertions)))
            })
    }
}

#[derive(clap::Args)]
pub struct ServerCommonArgs {
    #[arg(
        long,
        default_value = "127.0.0.1",
        env = "STRAVIA_HOST",
        help_heading = "Server",
        global = true
    )]
    pub host: String,

    #[arg(
        long,
        default_value_t = DEFAULT_PORT,
        env = "STRAVIA_PORT",
        help_heading = "Server",
        global = true
    )]
    pub port: u16,

    #[arg(
        long = "admin-origin",
        env = "STRAVIA_ADMIN_ORIGINS",
        action = clap::ArgAction::Append,
        value_delimiter = ',',
        help = "Allowed management HTTP(S) origin (repeatable; omitted means unrestricted)",
        help_heading = "Server",
        global = true
    )]
    pub admin_origins: Vec<String>,

    #[arg(
        long = "trusted-proxy",
        env = "STRAVIA_TRUSTED_PROXIES",
        action = clap::ArgAction::Append,
        value_delimiter = ',',
        help = "Trusted immediate TCP proxy IP or CIDR (repeatable; none trusted by default)",
        help_heading = "Server",
        global = true
    )]
    pub trusted_proxies: Vec<String>,

    #[arg(
        long,
        default_value = "info",
        env = "STRAVIA_LOG_LEVEL",
        value_parser = ["error", "warn", "info", "debug", "trace"],
        help_heading = "Server",
        global = true
    )]
    pub log_level: String,

    #[arg(
        long = "proxy-cors-origin",
        action = clap::ArgAction::Append,
        help = "Allowed CORS origin for proxy API (repeatable, use '*' for any)",
        help_heading = "Advanced",
        global = true
    )]
    pub proxy_cors_origins: Vec<String>,

    #[arg(
        long,
        default_value = ServerHostConfig::community_default().data_dir(cfg!(debug_assertions)),
        env = "STRAVIA_DATA_DIR",
        help = "Root for configuration, SQLite database, artifacts, diagnostics, logs, cache and host state",
        help_heading = "Storage",
        global = true
    )]
    pub data_dir: String,

    #[arg(
        long,
        help = "Server configuration file (defaults to <data-dir>/server.toml)",
        help_heading = "Storage",
        global = true
    )]
    pub config: Option<String>,

    #[arg(
        long = "updater-url",
        env = "STRAVIA_UPDATER_URL",
        help = "Public HTTPS update distribution URL (defaults to the built-in production service)",
        help_heading = "Server",
        global = true
    )]
    pub updater_url: Option<String>,

    #[arg(
        long,
        default_value_t = 3,
        env = "STRAVIA_CONFIG_POLL_INTERVAL",
        help = "Seconds between config epoch polls (0 = disabled); does not coordinate multiple replicas",
        help_heading = "Advanced",
        global = true
    )]
    pub config_poll_interval: u64,
}

#[derive(Subcommand)]
enum Command {
    /// Interactively replace the sole administrator credentials and revoke all sessions.
    RecoverAdmin,
}

/// 在进程入口、启动任何线程之前调用。未选择分配器的宿主无原生链接要求。
pub fn run_with<H: ServerHostHooks>(config: ServerHostConfig, hooks: H) -> anyhow::Result<()> {
    H::configure_allocator();
    load_dotenv()?;
    let mut matches = Args::<H::ExtraArgs>::cli(&config).get_matches();
    let args = Args::<H::ExtraArgs>::from_arg_matches_mut(&mut matches)
        .unwrap_or_else(|error| error.exit());
    build_runtime()?.block_on(async_main(config, hooks, args))
}

async fn async_main<H: ServerHostHooks>(
    config: ServerHostConfig,
    mut hooks: H,
    parsed: Args<H::ExtraArgs>,
) -> anyhow::Result<()> {
    let Args {
        command,
        common: args,
        extra,
    } = parsed;
    let data_dir = resolve_data_dir(Path::new(&args.data_dir))?;
    let gateway = hooks.build_gateway_config(&args, &extra, data_dir)?;
    gateway.validate_instance_window_mode()?;
    let paths = DataPaths::new(&gateway.data_dir);
    paths.prepare()?;
    let _instance_lock = paths.lock()?;
    let filter = format!("stravia={level},tower_http={level}", level = args.log_level);
    // stdout 之外同步落到 <data-dir>/logs/，guard 持有后台写线程直至进程结束。
    let _log_guard =
        stravia_core::logging::init_runtime_logging(&filter, Some(paths.logs()), config.log_name);
    let config_path = args
        .config
        .as_deref()
        .map(expanded_path)
        .unwrap_or_else(|| paths.server_config());

    if let Some(Command::RecoverAdmin) = command {
        return recover_admin_with_hook(
            &config_path,
            gateway,
            hooks.post_prepare_hook().as_deref(),
        )
        .await;
    }
    run_command_or_server(&config, &mut hooks, &args, &extra, config_path, gateway).await
}

async fn run_command_or_server<H: ServerHostHooks>(
    config: &ServerHostConfig,
    hooks: &mut H,
    args: &ServerCommonArgs,
    extra: &H::ExtraArgs,
    config_path: PathBuf,
    gateway: GatewayConfig,
) -> anyhow::Result<()> {
    if hooks
        .run_command(args, extra, &config_path, &gateway)
        .await?
    {
        return Ok(());
    }
    if std::env::var_os("STRAVIA_PUBLIC_ORIGIN").is_some() {
        anyhow::bail!(
            "STRAVIA_PUBLIC_ORIGIN was removed; migrate the entry restriction to STRAVIA_ADMIN_ORIGINS"
        );
    }
    let admin_entry = AdminEntryPolicy::new(&args.admin_origins, &args.trusted_proxies)?;
    if admin_entry.unrestricted() {
        tracing::warn!(
            "Management entry origins are unrestricted; configure --admin-origin and network isolation to restrict access"
        );
    }
    if admin_entry.allows_http() {
        tracing::warn!(
            "Management policy permits HTTP; plaintext entry exposes credentials, sessions and management operations. CSRF and SameSite do not replace TLS"
        );
    }
    let local_origins = standalone_local_origins(args.port);
    let proxy_cors_origins = if args.proxy_cors_origins.is_empty() {
        local_origins
    } else {
        args.proxy_cors_origins.clone()
    };

    let mut extensions = hooks.prepare_runtime(args, extra, &gateway.data_dir)?;
    if let Some(hook) = hooks.post_prepare_hook() {
        extensions = extensions.with_post_prepare_hook(hook);
    }
    let mut startup = StartupHttpApp::new(ServerStartupConfig {
        config_path,
        gateway,
        admin_entry,
        proxy_cors_origins,
        serve_embedded_webui: true,
        extensions,
    });
    // 容器 PID 1 在开放探针前就要接管 SIGTERM；监听失败不能继续启动迁移。
    #[cfg(unix)]
    let terminate = tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate())?;
    let signal = shutdown_signal(
        #[cfg(unix)]
        terminate,
    );
    tokio::pin!(signal);
    let server =
        start_http_server(listener_address(&args.host, args.port), startup.router()).await?;
    let address = server.local_addr();
    let product = config.product_name;
    tracing::info!(%address, "{product} startup listener opened");
    let result = async {
        hooks.on_listener_bound(&args.host, address).await?;
        let cancel = startup.shutdown_handle();
        let setup_token = {
            let prepare = startup.prepare();
            tokio::pin!(prepare);
            tokio::select! {
                biased;
                _ = &mut signal => {
                    server.handle().shutdown();
                    cancel.send_replace(true);
                    // 迁移持有暂存 PG 或外接锁，不能丢弃 future；等安全点取消及停库/关连接。
                    // 当前 v2 切流后拒绝启动 v1，故暂存 PG 与下方运行中的 Gateway 互斥。
                    prepare.await?;
                    return Ok(());
                }
                result = &mut prepare => result?,
            }
        };
        hooks.on_prepared(setup_token.is_some()).await?;
        if let Some(token) = setup_token.as_deref() {
            println!("{product} setup token: {token}");
            std::io::stdout().flush()?;
        }

        tracing::info!(%address, "{product} Server listening");
        signal.await;
        Ok::<(), anyhow::Error>(())
    }
    .await;
    // 后台同步与长连接监听同一关闭信号；先停接新连接并取消后台与订阅，再限时排空，
    // 确保即便存在未结束的长流请求也能进入 Gateway 持久化清理。
    server.handle().shutdown();
    hooks.on_before_shutdown().await;
    startup.request_shutdown().await;
    let stopped = if result.is_err() {
        server.shutdown_with_timeout(Duration::ZERO).await
    } else {
        server.shutdown_with_timeout(SHUTDOWN_DRAIN_TIMEOUT).await
    };
    startup.shutdown().await;
    match result {
        Ok(()) => stopped,
        Err(error) => {
            if let Err(shutdown_error) = stopped {
                tracing::warn!(%shutdown_error, "failed to stop the startup listener");
            }
            Err(error)
        }
    }
}

impl ServerCommonArgs {
    pub fn gateway_config(&self, data_dir: PathBuf) -> GatewayConfig {
        GatewayConfig {
            data_dir,
            update_source_url: self.updater_url.clone(),
            config_poll_interval: Duration::from_secs(self.config_poll_interval),
            catalog_background_refresh: true,
            marketplace_background_refresh: true,
            allowance_background_refresh: true,
            catalog_base_url: Some(stravia_core::provider_catalog::CATALOG_BASE_URL.to_owned()),
            ..Default::default()
        }
    }
}

fn load_dotenv() -> anyhow::Result<()> {
    match dotenvy::from_path(".env") {
        Ok(_) => Ok(()),
        Err(dotenvy::Error::Io(error)) if error.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(error) => Err(error.into()),
    }
}

async fn shutdown_signal(#[cfg(unix)] mut terminate: tokio::signal::unix::Signal) {
    let ctrl_c = async {
        if let Err(error) = tokio::signal::ctrl_c().await {
            tracing::warn!(%error, "failed to listen for shutdown signal");
        }
    };
    #[cfg(unix)]
    let terminate = terminate.recv();
    #[cfg(not(unix))]
    let terminate = std::future::pending::<()>();
    tokio::select! { _ = ctrl_c => {}, _ = terminate => {} }
    tracing::info!("shutdown signal received");
}

fn display_origin_host(host: &str) -> String {
    if host.contains(':') && !host.starts_with('[') {
        format!("[{host}]")
    } else {
        host.to_string()
    }
}

fn listener_address(host: &str, port: u16) -> String {
    format!("{}:{port}", display_origin_host(host))
}

fn expanded_path(value: &str) -> PathBuf {
    PathBuf::from(shellexpand::tilde(value).as_ref())
}

fn repository_root() -> &'static Path {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .ancestors()
        .nth(3)
        .expect("server crate must live under backend/apps")
}

#[cfg(test)]
mod tests {
    use super::{
        Args, Command, DEFAULT_MAX_WORKER_THREADS, ServerHostConfig, repository_root,
        resolve_worker_threads,
    };
    use clap::FromArgMatches;
    use std::path::Path;

    #[derive(clap::Args)]
    struct Extra {
        #[arg(long)]
        check: bool,
        #[command(subcommand)]
        action: Option<Action>,
    }

    #[derive(clap::Subcommand)]
    enum Action {
        Inspect,
    }

    #[test]
    fn shared_arguments_support_recovery_and_host_commands() {
        let config = ServerHostConfig::community_default();
        let parse = |argv: &[&str]| {
            let mut matches = Args::<Extra>::cli(&config)
                .try_get_matches_from(argv)
                .unwrap();
            Args::<Extra>::from_arg_matches_mut(&mut matches).unwrap()
        };
        let args = parse(&[
            "server",
            "recover-admin",
            "--port",
            "1234",
            "--admin-origin",
            "http://one,https://two",
            "--trusted-proxy",
            "127.0.0.1",
        ]);
        assert!(matches!(args.command, Some(Command::RecoverAdmin)));
        assert_eq!(args.common.port, 1234);
        assert_eq!(args.common.admin_origins, ["http://one", "https://two"]);
        assert_eq!(args.common.trusted_proxies, ["127.0.0.1"]);
        let args = parse(&["server", "--check", "inspect", "--log-level", "debug"]);
        assert!(args.command.is_none());
        assert!(args.extra.check);
        assert!(matches!(args.extra.action, Some(Action::Inspect)));
        assert_eq!(args.common.log_level, "debug");
    }

    #[tokio::test]
    async fn preparation_callback_failure_closes_listener_and_runs_shutdown_hook()
    -> anyhow::Result<()> {
        use std::sync::OnceLock;
        use std::sync::atomic::{AtomicBool, Ordering};

        #[derive(Default)]
        struct Hooks {
            address: OnceLock<std::net::SocketAddr>,
            stopped: AtomicBool,
        }
        #[async_trait::async_trait]
        impl super::ServerHostHooks for Hooks {
            type ExtraArgs = Extra;

            async fn on_listener_bound(
                &self,
                _: &str,
                address: std::net::SocketAddr,
            ) -> anyhow::Result<()> {
                self.address.set(address).unwrap();
                Ok(())
            }

            async fn on_prepared(&self, setup: bool) -> anyhow::Result<()> {
                assert!(setup && self.address.get().is_some());
                anyhow::bail!("stop after setup")
            }

            async fn on_before_shutdown(&self) {
                self.stopped.store(true, Ordering::SeqCst);
            }
        }

        let dir = tempfile::tempdir()?;
        let config = ServerHostConfig::community_default();
        let mut hooks = Hooks::default();
        let mut matches = Args::<Extra>::cli(&config).try_get_matches_from([
            "server",
            "--host",
            "127.0.0.1",
            "--port",
            "0",
        ])?;
        let args = Args::<Extra>::from_arg_matches_mut(&mut matches)?;
        let gateway = args.common.gateway_config(dir.path().to_owned());
        let error = super::run_command_or_server(
            &config,
            &mut hooks,
            &args.common,
            &args.extra,
            dir.path().join("server.toml"),
            gateway,
        )
        .await
        .unwrap_err();
        assert_eq!(error.to_string(), "stop after setup");
        assert!(hooks.stopped.load(Ordering::SeqCst));
        let _listener = std::net::TcpListener::bind(hooks.address.get().unwrap())?;
        Ok(())
    }

    #[test]
    fn development_default_data_dir_matches_desktop_runtime_directory() {
        assert_eq!(
            Path::new(ServerHostConfig::community_default().data_dir(true)),
            repository_root().join(".stravia-dev")
        );
    }

    #[test]
    fn release_default_data_dir_remains_the_user_home_directory() {
        assert_eq!(
            ServerHostConfig::community_default().data_dir(false),
            "~/.stravia"
        );
    }

    #[test]
    fn resolve_worker_threads_caps_default_and_respects_override() {
        assert_eq!(resolve_worker_threads(None, 64), DEFAULT_MAX_WORKER_THREADS);
        assert_eq!(resolve_worker_threads(None, 2), 2);
        assert_eq!(resolve_worker_threads(None, 8), 8);
        assert_eq!(resolve_worker_threads(None, 16), 8);
        assert_eq!(resolve_worker_threads(None, 0), 1);
        assert_eq!(resolve_worker_threads(Some("16"), 64), 16);
        assert_eq!(resolve_worker_threads(Some(" 64 "), 64), 64);
        assert_eq!(
            resolve_worker_threads(Some("0"), 64),
            DEFAULT_MAX_WORKER_THREADS
        );
        assert_eq!(
            resolve_worker_threads(Some("bad"), 64),
            DEFAULT_MAX_WORKER_THREADS
        );
    }

    #[tokio::test]
    async fn custom_command_uses_host_directory_and_skips_server_preparation() -> anyhow::Result<()>
    {
        struct Hooks;
        #[async_trait::async_trait]
        impl super::ServerHostHooks for Hooks {
            type ExtraArgs = Extra;

            async fn run_command(
                &self,
                _: &super::ServerCommonArgs,
                extra: &Extra,
                _: &Path,
                _: &super::GatewayConfig,
            ) -> anyhow::Result<bool> {
                Ok(matches!(extra.action, Some(Action::Inspect)))
            }

            fn prepare_runtime(
                &mut self,
                _: &super::ServerCommonArgs,
                _: &Extra,
                _: &Path,
            ) -> anyhow::Result<super::HttpAppExtensions> {
                panic!("a completed command must not start the server")
            }
        }
        let config = ServerHostConfig {
            default_data_dir: "custom-data",
            debug_data_dir: Some("custom-debug"),
            ..ServerHostConfig::community_default()
        };
        let mut matches = Args::<Extra>::cli(&config)
            .mut_arg("data_dir", |arg| arg.env(None::<&str>))
            .try_get_matches_from(["server", "inspect"])?;
        let args = Args::<Extra>::from_arg_matches_mut(&mut matches)?;
        assert_eq!(
            args.common.data_dir,
            if cfg!(debug_assertions) {
                "custom-debug"
            } else {
                "custom-data"
            }
        );
        let gateway = args
            .common
            .gateway_config(args.common.data_dir.clone().into());
        let path = gateway.data_dir.join("server.toml");
        super::run_command_or_server(
            &config,
            &mut Hooks,
            &args.common,
            &args.extra,
            path,
            gateway,
        )
        .await
    }
}
