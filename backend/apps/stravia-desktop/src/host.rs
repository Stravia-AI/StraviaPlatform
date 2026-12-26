use std::{
    ffi::OsString,
    path::{Path, PathBuf},
    sync::Arc,
};

use stravia_admin::{GatewayBuilderAdminExt, identity::AdminAuth};
use stravia_core::config::{ProductUpdateFeedConfig, ProductUpdateSource};
use stravia_core::{Gateway, GatewayBuilder};
use stravia_server::{
    AdminMode, HttpAppConfig, MountedHttpRoutes, ServerHostExtension, build_host_gateway,
    desktop_origins,
};

const COMMUNITY_ID: &str = "cn.stravia.agent-infra";
const COMMUNITY_E2E_ID: &str = "cn.stravia.agent-infra.desktop-e2e";
const COMMUNITY_DATA_ENV: &str = "STRAVIA_DATA_DIR";
const COMMUNITY_UPDATER_ENV: &str = "STRAVIA_UPDATER_URL";

/// 由桌面二进制提供的固定配置，不从运行环境或用户偏好读取。
/// 产品名与标识必须和该二进制生成的 Tauri Context 一致。
#[derive(Clone, Debug)]
pub struct DesktopHostConfig {
    pub product_name: &'static str,
    pub identifier: &'static str,
    pub default_port: u16,
    pub allow_port_fallback: bool,
    /// 仅控制产品更新，不改变 Worker 独立分发源。
    pub product_updates_enabled: bool,
    pub product_version: Option<semver::Version>,
    /// 由宿主解析的绝对路径，不能相对本库或进程工作目录推断。
    pub debug_data_dir: PathBuf,
    pub data_dir_env_var: &'static str,
    pub updater_url_env_var: &'static str,
    /// 未指定时产品与 Worker 共用 updater_url_env_var。
    pub product_updater_url_env_var: Option<&'static str>,
    pub product_update_feed: ProductUpdateFeedConfig,
    pub webview_temp_dir: &'static str,
    /// 同时用作临时诊断目录名和滚动日志标签。
    pub diagnostics_tag: &'static str,
    pub startup_log_stem: &'static str,
    pub worker_runtime_dir: &'static str,
}

impl DesktopHostConfig {
    pub fn community_default() -> Self {
        Self {
            product_name: "Stravia",
            identifier: COMMUNITY_ID,
            default_port: stravia_server::DEFAULT_PORT,
            allow_port_fallback: true,
            product_updates_enabled: true,
            product_version: None,
            debug_data_dir: crate::desktop_gateway_runtime::repository_root().join(".stravia-dev"),
            data_dir_env_var: COMMUNITY_DATA_ENV,
            updater_url_env_var: COMMUNITY_UPDATER_ENV,
            product_updater_url_env_var: None,
            product_update_feed: ProductUpdateFeedConfig::default(),
            webview_temp_dir: "stravia-desktop-shell",
            diagnostics_tag: "stravia-desktop",
            startup_log_stem: "desktop-startup",
            worker_runtime_dir: "worker-runtime",
        }
    }

    #[cfg(any(feature = "ce-app", test))]
    pub(crate) fn community_build(e2e: bool) -> Self {
        let mut host = Self::community_default();
        if e2e {
            host.identifier = COMMUNITY_E2E_ID;
        }
        host
    }

    pub(crate) fn is_community_e2e(&self) -> bool {
        self.identifier == COMMUNITY_E2E_ID
    }

    pub(crate) fn validate(&self, config: &tauri::Config) -> anyhow::Result<()> {
        anyhow::ensure!(
            config.identifier == self.identifier
                && config.product_name.as_deref() == Some(self.product_name),
            "desktop host identity does not match the Tauri context"
        );
        anyhow::ensure!(
            !self.product_name.trim().is_empty() && !self.product_name.contains('\0'),
            "invalid desktop product name"
        );
        anyhow::ensure!(
            self.default_port >= crate::desktop_gateway_runtime::MIN_FIXED_PORT,
            "invalid default desktop port"
        );
        anyhow::ensure!(
            is_host_absolute_path(&self.debug_data_dir),
            "desktop debug directory must be absolute"
        );
        for key in [self.data_dir_env_var, self.updater_url_env_var]
            .into_iter()
            .chain(self.product_updater_url_env_var)
        {
            anyhow::ensure!(
                !key.is_empty() && key.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'_'),
                "invalid desktop environment variable name"
            );
            if !matches!(self.identifier, COMMUNITY_ID | COMMUNITY_E2E_ID) {
                anyhow::ensure!(
                    !key.eq_ignore_ascii_case(COMMUNITY_DATA_ENV)
                        && !key.eq_ignore_ascii_case(COMMUNITY_UPDATER_ENV),
                    "desktop host must use its own environment variables"
                );
            }
        }
        anyhow::ensure!(
            !self
                .data_dir_env_var
                .eq_ignore_ascii_case(self.updater_url_env_var)
                && self
                    .product_updater_url_env_var
                    .is_none_or(|key| !key.eq_ignore_ascii_case(self.data_dir_env_var)),
            "desktop environment variables must be distinct"
        );
        for name in [
            self.identifier,
            self.webview_temp_dir,
            self.diagnostics_tag,
            self.startup_log_stem,
            self.worker_runtime_dir,
        ] {
            anyhow::ensure!(
                !name.is_empty()
                    && !name.ends_with('.')
                    && name
                        .bytes()
                        .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'-' | b'_')),
                "desktop directory and log names must be single path components"
            );
        }
        Ok(())
    }

    pub(crate) fn environment(
        &self,
        read: impl Fn(&str) -> Option<OsString>,
    ) -> DesktopEnvironment {
        DesktopEnvironment {
            data_dir: read(self.data_dir_env_var),
            updater_url: read(self.updater_url_env_var).and_then(|value| value.into_string().ok()),
            product_update_source: match self.product_updater_url_env_var {
                None => ProductUpdateSource::Shared,
                Some(key) => ProductUpdateSource::Independent(
                    read(key).and_then(|value| value.into_string().ok()),
                ),
            },
        }
    }

    // 只允许正式社区版复用原有的无命名空间布局。显式选择相同业务根目录
    // 时仍共用该根的实例锁，但绝不继承另一宿主的端口、侧车覆盖或 WebView。
    pub(crate) fn state_root(&self, root: &Path) -> PathBuf {
        if self.identifier == COMMUNITY_ID {
            root.to_owned()
        } else {
            root.join("desktop-hosts").join(self.identifier)
        }
    }

    pub(crate) fn legacy_webview(&self, data_dir: &Path) -> Option<PathBuf> {
        (self.identifier == COMMUNITY_ID)
            .then(|| stravia_core::data_paths::DataPaths::new(data_dir).desktop_webview())
    }

    pub(crate) fn diagnostics_dir(&self, name: &str) -> PathBuf {
        self.state_root(&std::env::temp_dir().join(self.diagnostics_tag))
            .join(name)
    }

    pub(crate) fn temporary_profile(&self, profile: &str) -> PathBuf {
        self.state_root(&std::env::temp_dir().join(self.webview_temp_dir))
            .join(profile)
    }

    pub(crate) fn worker_root(&self, local_data: &Path) -> PathBuf {
        local_data.join(self.worker_runtime_dir)
    }
}

/// 校验宿主在编译期或运行期构造的绝对路径。
/// 交叉编译（如在 Linux 上通过 `cargo-xwin` 构建 Windows 二进制）时，
/// 由 `env!("CARGO_MANIFEST_DIR")` 派生的 `debug_data_dir` 保留构建宿主的路径格式
/// （如 `/workspace/.../.stravia-dev`），在目标平台上 `Path::is_absolute()` 可能返回 `false`；
/// 因此除目标平台原生 `Path::is_absolute()` 外，也接受合法的跨宿主绝对路径，
/// 但仍拒绝空路径、相对路径、无根盘符路径（`C:foo`）与 Windows 单反斜杠根相对路径（`\foo`）。
fn is_host_absolute_path(path: &Path) -> bool {
    if path.as_os_str().is_empty() || path.as_os_str().as_encoded_bytes().contains(&0) {
        return false;
    }
    if path.is_absolute() {
        return true;
    }
    path.to_str().is_some_and(is_cross_host_absolute_str)
}

fn is_cross_host_absolute_str(raw: &str) -> bool {
    is_posix_absolute_str(raw) || is_windows_absolute_str(raw)
}

fn is_posix_absolute_str(raw: &str) -> bool {
    let bytes = raw.as_bytes();
    bytes.len() > 1 && bytes[0] == b'/' && !matches!(bytes[1], b'/' | b'\\') && !bytes.contains(&0)
}

fn is_windows_absolute_str(raw: &str) -> bool {
    let bytes = raw.as_bytes();
    if bytes.contains(&0) {
        return false;
    }
    if bytes.len() >= 3
        && bytes[0].is_ascii_alphabetic()
        && bytes[1] == b':'
        && matches!(bytes[2], b'\\' | b'/')
    {
        return true;
    }
    if let Some(rest) = raw.strip_prefix("\\\\") {
        let mut parts = rest.split('\\');
        return matches!(
            (parts.next(), parts.next()),
            (Some(server), Some(share)) if !server.is_empty() && !share.is_empty()
        );
    }
    false
}

/// 首启前目标目录可能不存在，不能用 canonicalize；按路径组件处理 `..` 和祖先关系。
pub(crate) fn overlaps_data_dir(candidate: &Path, data_dir: &Path) -> bool {
    fn lexical(path: &Path) -> std::borrow::Cow<'_, Path> {
        use std::{borrow::Cow, path::Component};
        if !path.components().any(|part| part == Component::ParentDir) {
            return Cow::Borrowed(path);
        }
        let mut normalized = PathBuf::new();
        for part in path.components() {
            if part == Component::ParentDir {
                normalized.pop();
            } else {
                normalized.push(part);
            }
        }
        Cow::Owned(normalized)
    }

    let candidate = lexical(candidate);
    let data_dir = lexical(data_dir);
    candidate.starts_with(&data_dir) || data_dir.starts_with(&candidate)
}

pub(crate) struct DesktopEnvironment {
    pub data_dir: Option<OsString>,
    pub updater_url: Option<String>,
    pub product_update_source: ProductUpdateSource,
}

/// 仅供可信宿主装配。原生命令通过命名插件的 invoke_handler 注册，
/// 不替换内置命令分发；插件权限由宿主的 Tauri capabilities 声明。
pub trait DesktopHostHooks: Send + Sync + 'static {
    fn install_plugins(&self, _app: &tauri::AppHandle) -> anyhow::Result<()> {
        Ok(())
    }

    /// 每次启动在主窗口和插件就绪后、准备数据目录和获取实例锁前调用。
    /// 需要交互时，宿主必须先对 main 窗口调用 `show()` 并检查 `is_visible()`，
    /// 失败则返回错误，不能在 `--background` 隐藏窗口中等待用户输入。
    /// 关停时 `shutdown` 变为 true，运行时会丢弃此 Future；异步工作须可安全取消，
    /// 独立任务也须监听信号，不得在退出后继续写入目标目录。
    fn first_run_gate(
        &self,
        _app: &tauri::AppHandle,
        _target_data_dir: &Path,
        _shutdown: tokio::sync::watch::Receiver<bool>,
    ) -> impl Future<Output = anyhow::Result<()>> + Send {
        std::future::ready(Ok(()))
    }

    /// 入参已安装共享 Admin 运行时。需要 GatewayExtension 时在此注册。
    /// 独立迁移账本须通过 `GatewayBuilder::host_migrations` 注册，扩展工厂运行时迁移已完成。
    fn gateway_builder(&self, builder: GatewayBuilder) -> anyhow::Result<GatewayBuilder> {
        Ok(builder)
    }

    /// 在网关启动期间装配；此时尚未创建原生管理会话，也未绑定 HTTP 端口。
    fn host_extension(&self) -> Option<Arc<dyn ServerHostExtension>> {
        None
    }
}

impl DesktopHostHooks for () {}

pub(crate) async fn build_gateway(
    hooks: &impl DesktopHostHooks,
    builder: GatewayBuilder,
) -> anyhow::Result<(Gateway, MountedHttpRoutes)> {
    let builder = hooks.gateway_builder(builder.with_admin())?;
    build_host_gateway(builder, hooks.host_extension()).await
}

pub(crate) fn http_config(extensions: MountedHttpRoutes, admin_auth: AdminAuth) -> HttpAppConfig {
    let origins = desktop_origins();
    HttpAppConfig {
        admin_auth,
        admin_mode: AdminMode::Desktop,
        admin_entry: Default::default(),
        desktop_cors_origins: origins.clone(),
        proxy_cors_origins: origins,
        serve_embedded_webui: false,
        extensions,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn community_matches_packaged_identity_and_runtime_defaults() {
        let host = DesktopHostConfig::community_default();
        DesktopHostConfig::community_build(cfg!(feature = "desktop-e2e"))
            .validate(crate::desktop_context().config())
            .unwrap();
        assert_eq!(host.identifier, "cn.stravia.agent-infra");
        assert_eq!(host.product_name, "Stravia");
        assert_eq!(host.default_port, 23471);
        assert!(host.allow_port_fallback);
        assert!(host.product_updates_enabled);
        assert_eq!(
            host.debug_data_dir,
            crate::desktop_gateway_runtime::repository_root().join(".stravia-dev")
        );
        assert_eq!(host.data_dir_env_var, "STRAVIA_DATA_DIR");
        assert_eq!(host.updater_url_env_var, "STRAVIA_UPDATER_URL");
        assert_eq!(host.worker_runtime_dir, "worker-runtime");
        assert_eq!(host.webview_temp_dir, "stravia-desktop-shell");
        assert_eq!(host.diagnostics_tag, "stravia-desktop");
        assert_eq!(host.startup_log_stem, "desktop-startup");
    }

    #[test]
    fn packaged_e2e_and_ordinary_identities_are_not_interchangeable() {
        let e2e: serde_json::Value =
            serde_json::from_str(include_str!("../tauri.e2e.conf.json")).unwrap();
        let ordinary = DesktopHostConfig::community_build(false);
        let smoke = DesktopHostConfig::community_build(true);
        let mut context = crate::desktop_context();
        context.config_mut().identifier = e2e["identifier"].as_str().unwrap().into();
        smoke.validate(context.config()).unwrap();
        assert!(ordinary.validate(context.config()).is_err());
        context.config_mut().identifier = ordinary.identifier.into();
        ordinary.validate(context.config()).unwrap();
        assert!(smoke.validate(context.config()).is_err());
    }

    fn test_builder(dir: &Path) -> GatewayBuilder {
        GatewayBuilder::new(stravia_core::config::GatewayConfig {
            data_dir: dir.to_owned(),
            catalog_background_refresh: false,
            marketplace_background_refresh: false,
            allowance_background_refresh: false,
            ..Default::default()
        })
    }

    #[tokio::test]
    async fn default_hooks_start_without_host_routes() {
        let dir = tempfile::tempdir().unwrap();
        let (gateway, routes) = build_gateway(&(), test_builder(dir.path())).await.unwrap();
        assert!(routes.extra_public_routes.is_none());
        assert!(routes.extra_admin_routes.is_none());
        let auth = AdminAuth::new(gateway.storage.clone());
        let router = stravia_server::build_http_app(gateway.clone(), http_config(routes, auth));
        let server = stravia_server::start_http_server(("127.0.0.1", 0), router)
            .await
            .unwrap();
        let health = reqwest::Client::builder()
            .no_proxy()
            .build()
            .unwrap()
            .get(format!("http://{}/healthz", server.local_addr()))
            .send()
            .await
            .unwrap();
        assert_eq!(health.status(), reqwest::StatusCode::OK);
        server.shutdown().await.unwrap();
        gateway.shutdown().await;
    }

    #[tokio::test]
    async fn host_mount_follows_gateway_extensions_and_rejects_duplicate_slots() {
        use axum::{Router, extract::State, routing::get};
        use stravia_core::{
            GatewayExtension, GatewayExtensions, SlotConflict, policy::AllowAllPolicyResolver,
        };

        #[derive(Clone, Default)]
        struct Hooks {
            installed: Arc<std::sync::atomic::AtomicBool>,
            register_policy: bool,
        }

        #[async_trait::async_trait]
        impl GatewayExtension for Hooks {
            async fn install(
                &self,
                _: &Gateway,
                ext: &mut GatewayExtensions,
            ) -> anyhow::Result<()> {
                assert!(
                    !self
                        .installed
                        .swap(true, std::sync::atomic::Ordering::SeqCst)
                );
                if self.register_policy {
                    ext.policy_resolver = Some(Arc::new(AllowAllPolicyResolver));
                }
                Ok(())
            }
        }

        impl DesktopHostHooks for Hooks {
            fn gateway_builder(&self, builder: GatewayBuilder) -> anyhow::Result<GatewayBuilder> {
                Ok(builder.extension(Arc::new(self.clone())))
            }

            fn host_extension(&self) -> Option<Arc<dyn ServerHostExtension>> {
                Some(Arc::new(self.clone()))
            }
        }

        #[async_trait::async_trait]
        impl ServerHostExtension for Hooks {
            async fn mount_gateway(
                &self,
                _: &Gateway,
                ext: &mut GatewayExtensions,
            ) -> anyhow::Result<MountedHttpRoutes> {
                assert!(self.installed.load(std::sync::atomic::Ordering::SeqCst));
                ext.policy_resolver = Some(Arc::new(AllowAllPolicyResolver));
                let instance = get(|State(gateway): State<Gateway>| async move {
                    gateway.instance_id().to_owned()
                });
                Ok(MountedHttpRoutes {
                    extra_public_routes: Some(
                        Router::new().route("/host/public", instance.clone()),
                    ),
                    extra_admin_routes: Some(Router::new().route("/host/admin", instance)),
                    ..Default::default()
                })
            }
        }

        let dir = tempfile::tempdir().unwrap();
        let builder = || test_builder(dir.path());
        let error = build_gateway(
            &Hooks {
                register_policy: true,
                ..Default::default()
            },
            builder(),
        )
        .await
        .err()
        .expect("duplicate slot must prevent startup");
        assert_eq!(
            error.downcast::<SlotConflict>().unwrap().0,
            "policy_resolver"
        );
        let (gateway, routes) = build_gateway(&Hooks::default(), builder()).await.unwrap();
        let auth = AdminAuth::new(gateway.storage.clone());
        auth.ensure_native_admin().await.unwrap();
        let session = auth.login_native().await.unwrap();
        let app = tauri::test::mock_app();
        let routes =
            crate::cli_approval::install(app.handle(), &gateway, auth.clone(), routes).unwrap();
        let config = http_config(routes, auth.clone());
        let router = stravia_server::build_http_app(gateway.clone(), config);
        let server = stravia_server::start_http_server(("127.0.0.1", 0), router)
            .await
            .unwrap();
        let base = format!("http://{}/api/v1/host", server.local_addr());
        let client = reqwest::Client::builder().no_proxy().build().unwrap();
        let public = client.get(format!("{base}/public")).send().await.unwrap();
        assert_eq!(public.status(), reqwest::StatusCode::OK);
        assert_eq!(public.text().await.unwrap(), gateway.instance_id());
        let cli = client
            .get(format!(
                "http://{}/api/v1/cli/desktop/authorize",
                server.local_addr()
            ))
            .send()
            .await
            .unwrap();
        assert_eq!(cli.status(), reqwest::StatusCode::METHOD_NOT_ALLOWED);
        let protected = client.get(format!("{base}/admin")).send().await.unwrap();
        assert_eq!(protected.status(), reqwest::StatusCode::UNAUTHORIZED);
        let authorized = client
            .get(format!("{base}/admin"))
            .bearer_auth(&session.access_token)
            .send()
            .await
            .unwrap();
        assert_eq!(authorized.status(), reqwest::StatusCode::OK);
        assert_eq!(authorized.text().await.unwrap(), gateway.instance_id());
        server.shutdown().await.unwrap();
        auth.logout(&session.session_id).await.unwrap();
        gateway.shutdown().await;
    }

    fn custom_host(debug_data_dir: PathBuf) -> DesktopHostConfig {
        DesktopHostConfig {
            identifier: "org.example.local",
            product_name: "Example",
            default_port: 24567,
            allow_port_fallback: false,
            product_updates_enabled: false,
            product_version: None,
            debug_data_dir,
            data_dir_env_var: "EXAMPLE_DATA_DIR",
            updater_url_env_var: "EXAMPLE_UPDATER_URL",
            product_updater_url_env_var: None,
            product_update_feed: ProductUpdateFeedConfig::default(),
            webview_temp_dir: "example-shell",
            diagnostics_tag: "example-desktop",
            startup_log_stem: "example-startup",
            worker_runtime_dir: "example-worker",
        }
    }

    #[test]
    fn early_diagnostics_skip_both_candidates_under_the_selected_root() {
        let host = custom_host(std::env::temp_dir().join("example-dev"));
        let root = host.state_root(&std::env::temp_dir().join(host.diagnostics_tag));
        let init = crate::startup::StartupDiagnostics::initialize_outside(
            &host,
            Some(host.diagnostics_dir("early-diagnostics")),
            Some(&root),
        );
        assert!(init.diagnostics.path().is_none());
        assert!(overlaps_data_dir(&root, &root.join("nested")));
        assert!(!overlaps_data_dir(&root, &root.with_extension("sibling")));
    }

    #[test]
    fn custom_host_rejects_both_reserved_names_in_either_environment_slot() {
        let host = custom_host(std::env::temp_dir().join("example-dev"));
        let mut context = crate::desktop_context();
        context.config_mut().identifier = host.identifier.into();
        context.config_mut().product_name = Some(host.product_name.into());
        host.validate(context.config()).unwrap();

        for key in [
            "STRAVIA_DATA_DIR",
            "STRAVIA_UPDATER_URL",
            "stravia_data_dir",
            "stravia_updater_url",
        ] {
            let mut invalid = host.clone();
            invalid.data_dir_env_var = key;
            assert!(invalid.validate(context.config()).is_err());
            let mut invalid = host.clone();
            invalid.updater_url_env_var = key;
            assert!(invalid.validate(context.config()).is_err());
            let mut invalid = host.clone();
            invalid.product_updater_url_env_var = Some(key);
            assert!(invalid.validate(context.config()).is_err());
        }
    }

    #[test]
    fn product_source_can_be_separated_without_overriding_worker_distribution() {
        let mut host = DesktopHostConfig::community_default();
        let resolve = |host: &DesktopHostConfig, product: Option<&str>| {
            let env = host.environment(|key| match key {
                "STRAVIA_UPDATER_URL" => Some("https://worker.invalid".into()),
                "PRODUCT_URL" => product.map(Into::into),
                _ => None,
            });
            let config = stravia_core::config::GatewayConfig {
                update_source_url: env.updater_url,
                product_update_source: env.product_update_source,
                ..Default::default()
            };
            assert_eq!(
                config.update_source_url.as_deref(),
                Some("https://worker.invalid")
            );
            config.product_update_url().map(str::to_owned)
        };
        assert_eq!(
            resolve(&host, None).as_deref(),
            Some("https://worker.invalid")
        );
        host.product_updater_url_env_var = Some("PRODUCT_URL");
        assert_eq!(
            resolve(&host, Some("https://product.invalid")).as_deref(),
            Some("https://product.invalid")
        );
        assert_eq!(resolve(&host, None), None);
    }

    #[test]
    fn custom_environment_does_not_inherit_community_overrides() {
        use crate::worker_sidecar::distribution::WorkerDistributionConfig;
        let dir = tempfile::tempdir().unwrap();
        let host = custom_host(dir.path().join(".example-dev"));
        let community_only = host.environment(|key| match key {
            "STRAVIA_DATA_DIR" => Some("other-dir".into()),
            "STRAVIA_UPDATER_URL" => Some("https://other.invalid".into()),
            _ => None,
        });
        assert!(community_only.data_dir.is_none());
        assert!(community_only.updater_url.is_none());
        let selected = host.environment(|key| match key {
            "EXAMPLE_DATA_DIR" => Some(dir.path().as_os_str().into()),
            "EXAMPLE_UPDATER_URL" => Some("https://example.invalid/".into()),
            _ => None,
        });
        assert_eq!(selected.data_dir.as_deref(), Some(dir.path().as_os_str()));
        assert_eq!(
            selected.updater_url.as_deref(),
            Some("https://example.invalid/")
        );
        let worker = WorkerDistributionConfig::from_updater_url(selected.updater_url.as_deref());
        assert_eq!(worker.updater_base_url, "https://example.invalid");
        let debug = crate::desktop_gateway_runtime::resolve_runtime_dir(&host, None, true, || {
            panic!("unexpected release root")
        })
        .unwrap();
        assert_eq!(debug, dir.path().join(".example-dev"));
    }

    #[test]
    fn custom_host_requires_matching_context_and_isolated_paths() {
        let dir = tempfile::tempdir().unwrap();
        let mut host = custom_host(dir.path().join(".example-dev"));
        let mut context = crate::desktop_context();
        assert!(host.validate(context.config()).is_err());
        context.config_mut().identifier = host.identifier.into();
        context.config_mut().product_name = Some(host.product_name.into());
        host.validate(context.config()).unwrap();
        let other = DesktopHostConfig {
            identifier: "org.example.other",
            ..host.clone()
        };
        assert!(other.validate(context.config()).is_err());
        assert_ne!(
            host.temporary_profile("abc"),
            other.temporary_profile("abc")
        );
        assert_ne!(
            host.diagnostics_dir("diagnostics"),
            other.diagnostics_dir("diagnostics")
        );
        assert_ne!(host.state_root(dir.path()), other.state_root(dir.path()));
        let legacy = stravia_core::data_paths::DataPaths::new(dir.path()).desktop_webview();
        std::fs::create_dir_all(&legacy).unwrap();
        assert!(crate::usable_existing_webview_profile(dir.path(), &host).is_none());
        assert_eq!(
            crate::usable_existing_webview_profile(
                dir.path(),
                &DesktopHostConfig::community_default()
            ),
            Some(legacy)
        );
        assert_eq!(
            host.worker_root(Path::new("local")),
            Path::new("local/example-worker")
        );
        let diagnostics =
            crate::startup::StartupDiagnostics::initialize(&host, Some(dir.path().to_owned()))
                .diagnostics;
        assert!(diagnostics.path().unwrap().ends_with("example-startup.log"));
        for invalid in [
            DesktopHostConfig {
                data_dir_env_var: "",
                ..host.clone()
            },
            DesktopHostConfig {
                updater_url_env_var: "",
                ..host.clone()
            },
            DesktopHostConfig {
                diagnostics_tag: "",
                ..host.clone()
            },
            DesktopHostConfig {
                debug_data_dir: "relative".into(),
                ..host.clone()
            },
        ] {
            assert!(invalid.validate(context.config()).is_err());
        }
        for invalid in ["", "..", "../other", "C:\\other", "/other"] {
            host.worker_runtime_dir = invalid;
            assert!(host.validate(context.config()).is_err());
        }
        context.config_mut().identifier.clear();
        let empty = DesktopHostConfig {
            identifier: "",
            ..other
        };
        assert!(empty.validate(context.config()).is_err());
    }

    #[test]
    fn debug_data_dir_accepts_cross_host_absolute_paths_and_rejects_relative_paths() {
        // 模拟 Linux 交叉编译 Windows 二进制时 `env!("CARGO_MANIFEST_DIR")` 经 `join(".stravia-dev")` 的结果，
        // 以及 Windows 交叉编译 Unix 时的对称路径。
        for valid in [
            "/workspace/Stravia/StraviaPlatform/.stravia-dev",
            "/workspace/Stravia/StraviaPlatform\\.stravia-dev",
            "/.stravia-dev",
            "C:\\Users\\dev\\StraviaPlatform\\.stravia-dev",
            "C:/Users/dev/StraviaPlatform/.stravia-dev",
            "\\\\fileserver\\share\\StraviaPlatform\\.stravia-dev",
        ] {
            assert!(
                is_cross_host_absolute_str(valid),
                "expected cross-host absolute path to pass: {valid:?}"
            );
            assert!(
                is_host_absolute_path(Path::new(valid)),
                "expected host absolute path check to pass: {valid:?}"
            );
        }

        for invalid in [
            "",
            ".",
            "./foo",
            "../foo",
            "relative",
            "foo/bar",
            "foo\\bar",
            "C:",
            "C:foo",
            "\\",
            "\\foo",
            "/",
            "//",
            "\\\\",
            "\\\\server",
            "\\\\server\\",
            "/bad\0path",
        ] {
            assert!(
                !is_cross_host_absolute_str(invalid),
                "expected invalid cross-host path to be rejected: {invalid:?}"
            );
        }

        let dir = tempfile::tempdir().unwrap();
        let mut context = crate::desktop_context();
        let host = custom_host(dir.path().join(".example-dev"));
        context.config_mut().identifier = host.identifier.into();
        context.config_mut().product_name = Some(host.product_name.into());

        // 原生绝对路径与跨宿主绝对路径均通过校验
        host.validate(context.config()).unwrap();
        for cross_host in [
            "/workspace/Stravia/StraviaPlatform\\.stravia-dev",
            "C:\\Users\\dev\\StraviaPlatform\\.stravia-dev",
            "\\\\fileserver\\share\\StraviaPlatform\\.stravia-dev",
        ] {
            let cross = DesktopHostConfig {
                debug_data_dir: PathBuf::from(cross_host),
                ..host.clone()
            };
            cross.validate(context.config()).unwrap();
        }

        // 空路径、相对路径、盘符相对路径与单反斜杠根相对路径仍被严格拒绝
        for invalid in [
            "",
            ".",
            "./dev",
            "../dev",
            "relative",
            "foo/bar",
            "C:dev",
            "\\dev",
            "/bad\0path",
        ] {
            let bad = DesktopHostConfig {
                debug_data_dir: PathBuf::from(invalid),
                ..host.clone()
            };
            assert!(
                bad.validate(context.config()).is_err(),
                "expected host.validate to reject {invalid:?}"
            );
        }
    }

    #[test]
    fn resolve_runtime_dir_falls_back_to_release_dir_when_debug_dir_is_foreign() {
        let dir = tempfile::tempdir().unwrap();
        let release_root = dir.path().join("release-data");
        let override_root = dir.path().join("e2e-data");
        let foreign_debug = if cfg!(windows) {
            PathBuf::from("/workspace/Stravia/StraviaPlatform\\.stravia-dev")
        } else {
            PathBuf::from("C:\\Users\\dev\\StraviaPlatform\\.stravia-dev")
        };
        assert!(!foreign_debug.is_absolute());

        let host = custom_host(foreign_debug);
        // 交叉编译 debug 二进制在目标平台未传 --data-dir 时回退到目标平台 release_dir，不写入畸形路径
        let resolved_debug =
            crate::desktop_gateway_runtime::resolve_runtime_dir(&host, None, true, || {
                Ok(release_root.clone())
            })
            .unwrap();
        assert_eq!(resolved_debug, release_root);

        // release 模式始终使用 release_dir
        let resolved_release =
            crate::desktop_gateway_runtime::resolve_runtime_dir(&host, None, false, || {
                Ok(release_root.clone())
            })
            .unwrap();
        assert_eq!(resolved_release, release_root);

        // E2E / --data-dir 显式覆盖优先，不触及 debug_data_dir 或 release_dir
        let resolved_override = crate::desktop_gateway_runtime::resolve_runtime_dir(
            &host,
            Some(&override_root),
            true,
            || panic!("unexpected release_dir call when root_override is set"),
        )
        .unwrap();
        assert_eq!(resolved_override, override_root);
    }
}
