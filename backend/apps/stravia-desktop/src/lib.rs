use stravia_admin::GatewayAdminExt;
mod cli_approval;
mod commands;
mod desktop_gateway_runtime;
mod desktop_icons;
mod host;
pub use host::{DesktopHostConfig, DesktopHostHooks};
pub mod legacy_upgrade;
pub mod pg_sidecar;
mod product_update;
mod startup;
mod window_geometry;
mod window_material;
mod worker_sidecar;

use std::{
    path::{Path, PathBuf},
    sync::Arc,
};

use desktop_gateway_runtime::{
    DesktopGatewayRuntime, PortSwitchPublisher, SystemPortOwnerResolver, autostart_root_argument,
    desktop_preference_store, desktop_root_override, desktop_runtime_dir, launched_in_background,
};
use startup::{StartupController, StartupDiagnostics, StartupStage, safe_error_details};
use stravia_admin::identity::AdminAuth;
use stravia_core::{Gateway, config::GatewayConfig, data_paths::DataPaths};
use stravia_server::build_http_app;
use tauri::{
    Emitter, Manager,
    menu::{Menu, MenuItem},
    tray::{MouseButton, MouseButtonState, TrayIcon, TrayIconBuilder, TrayIconEvent},
    webview::DownloadEvent,
};
use window_geometry::WindowGeometry;

// 托盘语言标签与 WebUI messages/{locale}.json 的语言列表保持一致。
#[derive(Clone, Copy)]
enum TrayLocale {
    EnUs,
    ZhCn,
}

impl TrayLocale {
    fn parse(value: &str) -> Self {
        if value.to_ascii_lowercase().starts_with("zh") {
            Self::ZhCn
        } else {
            Self::EnUs
        }
    }

    fn show_dashboard(self) -> &'static str {
        match self {
            Self::EnUs => "Show Dashboard",
            Self::ZhCn => "打开控制台",
        }
    }

    fn quit(self, product: &str) -> String {
        match self {
            Self::EnUs => format!("Quit {product}"),
            Self::ZhCn => format!("退出 {product}"),
        }
    }

    fn tooltip(self, product: &str) -> String {
        match self {
            Self::EnUs => format!("{product} Agent infra"),
            Self::ZhCn => format!("{product} 智能体基础设施"),
        }
    }
}

pub(crate) struct DesktopTray {
    product: &'static str,
    tray: TrayIcon,
    show: MenuItem<tauri::Wry>,
    quit: MenuItem<tauri::Wry>,
}

impl DesktopTray {
    pub(crate) fn set_locale(&self, locale: &str) -> tauri::Result<()> {
        let locale = TrayLocale::parse(locale);
        let product = self.product;
        self.show.set_text(locale.show_dashboard())?;
        self.quit.set_text(locale.quit(product))?;
        self.tray.set_tooltip(Some(locale.tooltip(product)))?;
        Ok(())
    }
}

struct TauriPortSwitchPublisher {
    app: tauri::AppHandle,
}

impl PortSwitchPublisher for TauriPortSwitchPublisher {
    fn publish(&self, port: u16) -> Result<(), String> {
        if let Some(supervisor) = self
            .app
            .try_state::<Arc<worker_sidecar::supervisor::DesktopWorkerSupervisor>>()
        {
            supervisor.notify_port_switched(port);
        }
        // A silent-started app may have no window to reload.
        if let Some(window) = self.app.get_webview_window("main") {
            window
                .eval("window.location.reload()")
                .map_err(|error| error.to_string())?;
        }
        Ok(())
    }
}

/// 非阻塞日志写线程的存活凭证；保持到进程结束，第二实例 setup 再次写入时覆盖即可。
static DESKTOP_LOG_GUARD: parking_lot::Mutex<Option<stravia_core::logging::RuntimeLoggingGuard>> =
    parking_lot::Mutex::new(None);

#[cfg(feature = "ce-app")]
#[cfg_attr(mobile, tauri::mobile_entry_point)]
pub fn run() {
    run_desktop(
        DesktopHostConfig::community_build(cfg!(feature = "desktop-e2e")),
        desktop_context(),
        (),
        false,
    );
}

/// 使用宿主自己的 Tauri 资源、标识和能力声明启动桌面应用。
/// 在创建临时文件或注册单实例插件前拒绝不匹配的打包配置。
pub fn run_with(
    host: DesktopHostConfig,
    context: tauri::Context<tauri::Wry>,
    hooks: impl DesktopHostHooks,
) {
    run_desktop(host, context, hooks, true);
}

fn install_desktop_logging(
    app: &tauri::AppHandle,
    startup: &StartupController,
) -> Option<&'static str> {
    let host = app.state::<DesktopHostConfig>();
    let log_dir = app.path().app_log_dir().ok();
    let init = StartupDiagnostics::initialize(&host, log_dir.clone());
    let level = std::env::var("STRAVIA_LOG_LEVEL").unwrap_or_else(|_| "debug".into());
    *DESKTOP_LOG_GUARD.lock() = Some(stravia_core::logging::init_runtime_logging(
        &format!("stravia={level},tower_http={level}"),
        log_dir,
        host.diagnostics_tag,
    ));
    startup.install_diagnostics(init.diagnostics);
    init.warning
}

fn install_window_geometry(app: &tauri::AppHandle) {
    match WindowGeometry::open(app) {
        Ok(geometry) => {
            app.manage(geometry);
        }
        Err(error) => tracing::warn!(%error, "failed to open desktop window geometry store"),
    }
}

fn begin_upgrade_close(
    label: &str,
    stage: StartupStage,
    status: startup::StartupStatus,
    shutting_down: bool,
    awaiting_ui: &std::sync::atomic::AtomicBool,
) -> bool {
    // emit 成功不意味着存在 JS 监听器。前端未接管时，再次原生关闭直接走正常停机。
    label == "main"
        && stage == StartupStage::DatabaseUpgrade
        && status == startup::StartupStatus::Starting
        && !shutting_down
        && !awaiting_ui.swap(true, std::sync::atomic::Ordering::AcqRel)
}

fn run_desktop(
    host: DesktopHostConfig,
    context: tauri::Context<tauri::Wry>,
    hooks: impl DesktopHostHooks,
    defer_logging: bool,
) {
    host.validate(context.config())
        .expect("invalid desktop host configuration");
    GatewayConfig::default()
        .validate_instance_window_mode()
        .expect("invalid instance window configuration");
    let product = host.product_name;
    // 自定义宿主须等到 setup 能解析最终数据根后，才可选择临时诊断目录。
    let early = (!defer_logging).then(|| {
        let init =
            StartupDiagnostics::initialize(&host, Some(host.diagnostics_dir("early-diagnostics")));
        // 单实例插件可能正常终止第二次启动；只有真正的构建失败才保留早期失败标记。
        init.diagnostics.mark_clean();
        init.diagnostics
    });
    let active_diagnostics = Arc::new(parking_lot::Mutex::new(early));
    let setup_diagnostics = Arc::clone(&active_diagnostics);
    let mut environment = host.environment(|key| std::env::var_os(key));
    let root_override = desktop_root_override(&host, environment.data_dir.take());
    let restart_env = restart_environment(tauri::Env::default(), &root_override);
    let builder = tauri::Builder::default().manage(restart_env);
    #[cfg(feature = "desktop-e2e")]
    let builder = if host.is_community_e2e() {
        builder
            .plugin(tauri_plugin_wdio::init())
            .plugin(tauri_plugin_wdio_webdriver::init())
    } else {
        builder
    };
    let product_updates_enabled = host.product_updates_enabled;
    let builder = builder.manage(host);

    let awaiting_ui = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let application = builder
        .on_window_event(move |window, event| {
            if let Some(geometry) = window.try_state::<WindowGeometry>() {
                geometry.record_event(window, event);
            }
            if let tauri::WindowEvent::CloseRequested { api, .. } = event {
                if let Some(geometry) = window.try_state::<WindowGeometry>()
                    && let Err(error) = geometry.save(window)
                {
                    tracing::warn!(%error, "failed to save desktop window geometry");
                }
                api.prevent_close();
                if let Some(startup) = window.try_state::<Arc<StartupController>>() {
                    let state = startup.snapshot();
                    if begin_upgrade_close(window.label(), state.stage, state.status, startup.is_shutting_down(), &awaiting_ui) {
                        use tauri::Listener;
                        let pending = Arc::clone(&awaiting_ui);
                        let receipt = window.once("desktop-upgrade-close-handled", move |_| {
                            pending.store(false, std::sync::atomic::Ordering::Release);
                        });
                        match window.emit_to(tauri::EventTarget::webview_window("main"), "desktop-upgrade-close-requested", ()) {
                            Ok(()) => return,
                            Err(error) => {
                                window.unlisten(receipt);
                                tracing::warn!(%error, "failed to request upgrade exit confirmation");
                            }
                        }
                    }
                }
                let should_hide = window
                    .try_state::<Arc<StartupController>>()
                    .is_some_and(|startup| startup.close_should_hide());
                if should_hide {
                    if let Err(error) = window.hide() {
                        tracing::debug!(%error, "failed to hide main window");
                    }
                } else {
                    window.app_handle().exit(0);
                }
            }
        })
        .plugin(tauri_plugin_single_instance::init(|app, _args, _cwd| {
            show_main_window(app);
        }))
        .plugin(tauri_plugin_dialog::init())
        .plugin(tauri_plugin_opener::init())
        .plugin(tauri_plugin_process::init());
    let application = if product_updates_enabled {
        application.plugin(tauri_plugin_updater::Builder::new().build())
    } else {
        application
    };
    let application = application
        .plugin(tauri_plugin_store::Builder::default().build())
        .setup(move |app| {
            let data_dir = root_override.and_then(|root| desktop_runtime_dir(app.handle(), root.as_deref()));
            let preferred_shell_root = data_dir.as_deref().ok();
            let early = setup_diagnostics.lock().take().unwrap_or_else(|| {
                let host = app.state::<DesktopHostConfig>();
                StartupDiagnostics::initialize_outside(
                    &host,
                    Some(host.diagnostics_dir("early-diagnostics")),
                    preferred_shell_root,
                ).diagnostics
            });
            let startup = Arc::new(StartupController::new_with_previous_failure(early, false));
            let warning = if defer_logging {
                None
            } else {
                install_desktop_logging(app.handle(), &startup)
            };
            *setup_diagnostics.lock() = Some(Arc::clone(startup.diagnostics()));
            if !app.manage(Arc::clone(&startup)) {
                fatal_startup(
                    startup.diagnostics(),
                    &format!("{product} could not initialize desktop startup state. Restart the application."),
                );
            }

            hooks.install_plugins(app.handle())?;
            let defer_geometry = defer_logging && preferred_shell_root.is_some_and(|root| {
                app.path().app_config_dir().is_ok_and(|path| host::overlaps_data_dir(&path, root))
            });
            if !defer_geometry {
                install_window_geometry(app.handle());
            }
            let used_shell_fallback = match build_main_window(
                app.handle(),
                preferred_shell_root,
                !launched_in_background(),
                !defer_logging,
            ) {
                Ok(used_fallback) => used_fallback,
                Err(_) => fatal_startup(
                    startup.diagnostics(),
                    &format!("{product} could not create its desktop window. Check the installed desktop runtime and permissions for its WebView data directory, then restart."),
                ),
            };
            startup.diagnostics().install_panic_hook();
            if let Some(details) = warning {
                startup.warning(app.handle(), "diagnostics", details);
            }
            if used_shell_fallback {
                startup.warning(
                    app.handle(),
                    "diagnostics",
                    "The primary recovery WebView directory was unavailable; temporary recovery storage is in use.",
                );
            }

            let app_handle = app.handle().clone();
            let startup_task = Arc::clone(&startup);
            tauri::async_runtime::spawn(async move {
                initialize_desktop(app_handle, data_dir, environment, startup_task, hooks, defer_logging, defer_geometry).await;
            });
            Ok(())
        })
        .invoke_handler(tauri::generate_handler![
            startup::get_desktop_startup_state,
            commands::get_legacy_backup_notice,
            commands::delete_legacy_backup,
            commands::export_migration_report,
            startup::restart_desktop,
            startup::exit_desktop,
            startup::open_desktop_logs,
            commands::get_admin_session,
            cli_approval::get_cli_approval,
            cli_approval::decide_cli_approval,
            commands::reset_provider_allowance,
            commands::get_server_port,
            commands::get_desktop_port_state,
            commands::set_desktop_fixed_port,
            commands::recheck_desktop_fixed_port,
            commands::set_desktop_external_access,
            commands::get_desktop_client_settings,
            commands::set_desktop_launch_at_login,
            commands::set_desktop_silent_start,
            commands::plan_connect_client,
            commands::apply_connect_client,
            commands::set_desktop_locale,
            product_update::get_desktop_update_state,
            product_update::download_product_update,
            product_update::install_product_update,
            worker_sidecar::commands::get_desktop_worker_state,
            worker_sidecar::commands::enable_desktop_worker,
            worker_sidecar::commands::disable_desktop_worker,
            worker_sidecar::commands::restart_desktop_worker,
            worker_sidecar::commands::pick_desktop_worker_path,
            worker_sidecar::commands::open_desktop_worker_logs,
            worker_sidecar::commands::check_desktop_worker_core_update,
            worker_sidecar::commands::install_desktop_worker_core_update,
            worker_sidecar::commands::import_desktop_worker_offline_package,
            worker_sidecar::commands::migrate_desktop_worker_runtime_root,
            worker_sidecar::commands::purge_desktop_worker_storage,
        ])
        .build(context);

    let application = match application {
        Ok(application) => application,
        Err(error) => {
            let details = safe_desktop_build_error(&error);
            if let Some(diagnostics) = active_diagnostics.lock().as_ref() {
                fatal_startup(diagnostics, details);
            }
            show_native_fatal_error(product, details);
            std::process::exit(1);
        }
    };

    application.run(|app, event| {
        #[cfg(target_os = "macos")]
        if let tauri::RunEvent::Reopen {
            has_visible_windows,
            ..
        } = &event
            && (!*has_visible_windows
                || app
                    .get_webview_window("main")
                    .is_some_and(|window| window.is_minimized().unwrap_or(false)))
        {
            show_main_window(app);
        }

        if let tauri::RunEvent::ExitRequested { .. } = &event
            && let Some(startup) = app.try_state::<Arc<StartupController>>()
        {
            startup.request_shutdown();
        }
        if let tauri::RunEvent::ExitRequested { .. } = &event
            && let (Some(geometry), Some(window)) = (
                app.try_state::<WindowGeometry>(),
                app.get_webview_window("main"),
            )
            && let Err(error) = geometry.save(&window.as_ref().window())
        {
            tracing::warn!(%error, "failed to save desktop window geometry");
        }

        if let tauri::RunEvent::ExitRequested { api, code, .. } = &event
            && let Some(startup) = app.try_state::<Arc<StartupController>>()
            && !startup.shutdown_complete()
        {
            if *code == Some(tauri::RESTART_EXIT_CODE) {
                if startup.begin_shutdown() {
                    tauri::async_runtime::block_on(shutdown_desktop(app, startup.inner()));
                    startup.finish_shutdown();
                } else {
                    tauri::async_runtime::block_on(startup.wait_for_shutdown());
                }
            } else {
                api.prevent_exit();
                if startup.begin_shutdown() {
                    let app = app.clone();
                    let startup = Arc::clone(startup.inner());
                    let exit_code = code.unwrap_or(0);
                    tauri::async_runtime::spawn(async move {
                        shutdown_desktop(&app, &startup).await;
                        startup.finish_shutdown();
                        app.exit(exit_code);
                    });
                }
            }
        }
    });
}

async fn shutdown_sidecar_before_http<F, Fut>(
    supervisor: Option<&Arc<worker_sidecar::supervisor::DesktopWorkerSupervisor>>,
    shutdown_http: F,
) where
    F: FnOnce() -> Fut,
    Fut: Future<Output = ()>,
{
    // 必须在停止 HTTP 服务前先向 Sidecar 发 ServerGoingAway + 关闭 stdin，
    // 给予 5 秒优雅排空窗口，超时强杀整棵进程树。
    if let Some(supervisor) = supervisor {
        supervisor.shutdown().await;
    }
    shutdown_http().await;
}

pub(crate) async fn shutdown_desktop(app: &tauri::AppHandle, startup: &StartupController) {
    startup.request_shutdown();
    startup.wait_for_initialization().await;
    if let Some(approvals) = app.try_state::<cli_approval::Approvals>() {
        approvals.shutdown();
    }
    let supervisor = app.try_state::<Arc<worker_sidecar::supervisor::DesktopWorkerSupervisor>>();
    shutdown_sidecar_before_http(supervisor.as_deref(), || async {
        if let Some(runtime) = app.try_state::<Arc<DesktopGatewayRuntime>>() {
            runtime.request_shutdown();
        }
        // 手动同步 HTTP 请求也在等待后台发现，必须先取消发现才能正常排空。
        if let Some(gateway) = app.try_state::<Gateway>() {
            gateway.request_shutdown();
        }
        if let Some(runtime) = app.try_state::<Arc<DesktopGatewayRuntime>>()
            && runtime.shutdown().await.is_err()
        {
            tracing::warn!("desktop HTTP runtime did not stop cleanly");
            startup.diagnostics().record(
                "WARN",
                "http",
                "desktop HTTP runtime did not stop cleanly during shutdown",
            );
        }
    })
    .await;
    if let Some(session) = app.try_state::<commands::NativeAdminSession>()
        && session.revoke().await.is_err()
    {
        tracing::warn!("native administrator session revocation failed during shutdown");
        startup.diagnostics().record(
            "WARN",
            "session",
            "native administrator session revocation failed during shutdown",
        );
    }
    if let Some(gateway) = app.try_state::<Gateway>() {
        gateway.shutdown().await;
    }
    let pg = app.try_state::<Arc<pg_sidecar::PgSidecarSupervisor>>();
    shutdown_postgres(pg.as_deref().map(Arc::as_ref), startup).await;
    startup.mark_clean_shutdown();
    // 必须在 request_restart() 拉起新实例前释放目录独占锁，否则 macOS `open -n`
    // 在旧进程 exit(0) 之前启动新进程，会直接撞上 DataPaths::lock() 冲突进入恢复页。
    if let Some(lock) = app.try_state::<InstanceLock>() {
        lock.release();
    }
}

struct InstanceLock(parking_lot::Mutex<Option<std::fs::File>>);

impl InstanceLock {
    fn new(file: std::fs::File) -> Self {
        Self(parking_lot::Mutex::new(Some(file)))
    }

    fn release(&self) {
        let _ = self.0.lock().take();
    }
}

struct InitializationDone(Arc<StartupController>);

impl Drop for InitializationDone {
    fn drop(&mut self) {
        self.0.finish_initialization();
    }
}

fn safe_desktop_build_error(error: &tauri::Error) -> &'static str {
    let category = error.to_string().to_ascii_lowercase();
    if category.contains("webview") || category.contains("webview2") {
        "The desktop WebView could not be initialized."
    } else if category.contains("plugin") {
        "A required desktop integration could not be initialized."
    } else if category.contains("config") {
        "The desktop application configuration is invalid."
    } else {
        "The desktop application could not be initialized."
    }
}

fn restart_environment(
    mut environment: tauri::Env,
    root_override: &anyhow::Result<Option<PathBuf>>,
) -> tauri::Env {
    let mut args = environment.args_os.into_iter();
    let mut pinned = args.next().into_iter().collect::<Vec<_>>();
    while let Some(argument) = args.next() {
        if argument == "--background" {
            continue;
        }
        if root_override.as_ref().is_ok_and(Option::is_some) && argument == "--data-dir" {
            args.next();
            continue;
        }
        if root_override.as_ref().is_ok_and(Option::is_some)
            && argument
                .to_str()
                .is_some_and(|argument| argument.starts_with("--data-dir="))
        {
            continue;
        }
        pinned.push(argument);
    }
    if let Ok(Some(root)) = root_override {
        pinned.push("--data-dir".into());
        pinned.push(root.as_os_str().to_owned());
    }
    environment.args_os = pinned;
    environment
}

async fn prepare_desktop_data(
    data_dir: &Path,
    startup: &StartupController,
    first_run_gate: impl AsyncFnOnce(&Path, tokio::sync::watch::Receiver<bool>) -> anyhow::Result<()>,
) -> anyhow::Result<Option<InstanceLock>> {
    let mut shutdown = startup.shutdown_signal();
    if startup.is_shutting_down() {
        return Ok(None);
    }
    let gate_shutdown = shutdown.clone();
    let gate = tokio::select! {
        biased;
        _ = shutdown.changed() => return Ok(None),
        result = first_run_gate(data_dir, gate_shutdown) => result,
    };
    if startup.is_shutting_down() {
        return Ok(None);
    }
    gate?;
    let paths = DataPaths::new(data_dir);
    paths.prepare()?;
    if startup.is_shutting_down() {
        return Ok(None);
    }
    Ok(Some(InstanceLock::new(paths.lock()?)))
}

// PR-4.2/4.3：Core 的 open_storage_runtime 目前只提供 v1 工厂；不能把 v2
// 集群交给 migrate_postgres_host，也不能在切流后继续向旧 SQLite 写入。
// 接入 v2 工厂时由此配置受管 endpoint，实例锁、退出与更新共用同一个 supervisor。
const PG18_GATEWAY: Option<fn(GatewayConfig, &pg_sidecar::PgEndpoint) -> GatewayConfig> = None;

fn has_pg_layout(root: &std::path::Path) -> std::io::Result<bool> {
    for name in ["pg-state.json", "pg-data/18"] {
        match root.join(name).symlink_metadata() {
            Ok(_) => return Ok(true),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => continue,
            Err(error) => return Err(error),
        }
    }
    Ok(false)
}

async fn initialize_desktop(
    app: tauri::AppHandle,
    data_dir: anyhow::Result<PathBuf>,
    environment: host::DesktopEnvironment,
    startup: Arc<StartupController>,
    hooks: impl DesktopHostHooks,
    defer_logging: bool,
    defer_geometry: bool,
) {
    let host = app.state::<DesktopHostConfig>();
    let product = host.product_name;
    let _done = InitializationDone(Arc::clone(&startup));
    let mut stage = StartupStage::DataDirectory;
    let mut pg_supervisor = None;
    let mut gateway = None;
    let mut session = None;
    let mut runtime = None;
    let mut installed = false;

    let result: anyhow::Result<()> = async {
        startup.stage(&app, stage);
        let data_dir = data_dir?;
        let Some(lock) = prepare_desktop_data(&data_dir, &startup, async |target, shutdown| {
            hooks.first_run_gate(&app, target, shutdown).await
        })
        .await? else {
            return Ok(());
        };
        if startup.is_shutting_down() {
            return Ok(());
        }
        if defer_logging {
            let warning = install_desktop_logging(&app, &startup);
            startup.diagnostics().install_panic_hook();
            if let Some(details) = warning {
                startup.warning(&app, "diagnostics", details);
            }
        }
        if defer_geometry {
            install_window_geometry(&app);
            if let (Some(geometry), Some(window)) = (
                app.try_state::<WindowGeometry>(),
                app.get_webview_window("main"),
            ) {
                geometry.start_tracking(&window.as_ref().window());
            }
        }
        if !app.manage(lock) || !app.manage(data_dir.clone()) {
            anyhow::bail!("desktop data state was already installed");
        }
        if startup.is_shutting_down() {
            return Ok(());
        }

        match autostart_root_argument(&data_dir) {
            Ok(autostart_root) => {
                match app.plugin(
                    tauri_plugin_autostart::Builder::new()
                        .args(["--data-dir", autostart_root.as_str(), "--background"])
                        .build(),
                ) {
                    Ok(()) => {
                        #[cfg(not(feature = "desktop-e2e"))]
                        if let Some(autostart) =
                            app.try_state::<tauri_plugin_autostart::AutoLaunchManager>()
                        {
                            match autostart.is_enabled() {
                                Ok(true) => {
                                    if autostart.enable().is_err() {
                                        startup.warning(
                                            &app,
                                            "autostart",
                                            &format!("Launch at login could not be refreshed; {product} will continue without changing it."),
                                        );
                                    }
                                }
                                Ok(false) => {}
                                Err(_) => startup.warning(
                                    &app,
                                    "autostart",
                                    &format!("Launch at login status is unavailable; {product} will continue normally."),
                                ),
                            }
                        }
                    }
                    Err(_) => startup.warning(
                        &app,
                        "autostart",
                        &format!("Launch at login integration is unavailable; {product} will continue normally."),
                    ),
                }
            }
            Err(_) => startup.warning(
                &app,
                "autostart",
                &format!("Launch at login cannot use the selected data directory; {product} will continue normally."),
            ),
        }
        if startup.is_shutting_down() {
            return Ok(());
        }

        let pg_config = if let Some(configure) = PG18_GATEWAY {
            stage = StartupStage::DatabaseUpgrade;
            startup.stage(&app, stage);
            let bin = app.path().resource_dir()
                .map_err(|_| legacy_upgrade::UpgradeFailure::missing_runtime())?
                .join("pg18/bin");
            let (supervisor, notice) = legacy_upgrade::start(
                &data_dir,
                &bin,
                &startup.upgrade_cancelled,
                |event| startup.progress(&app, event),
            ).await?;
            let pg = pg_supervisor.insert(Arc::new(supervisor));
            if !app.manage(Arc::clone(pg)) {
                anyhow::bail!("PostgreSQL supervisor was already installed");
            }
            if startup.is_shutting_down() {
                return Ok(());
            }
            if let Some(notice) = notice {
                anyhow::ensure!(app.manage(notice), "backup notice was already installed");
            }
            let endpoint = pg.try_socket_or_dsn()
                .ok_or_else(|| anyhow::anyhow!("missing PostgreSQL endpoint"))?;
            Some((configure, endpoint))
        } else {
            if has_pg_layout(&data_dir)? {
                stage = StartupStage::DatabaseUpgrade;
                return Err(legacy_upgrade::UpgradeFailure::unsupported_gateway().into());
            }
            None
        };
        stage = StartupStage::Gateway;
        startup.stage(&app, stage);
        let progress_startup = Arc::clone(&startup);
        let progress_app = app.clone();
        let (started, routes) = {
            #[cfg(feature = "desktop-e2e")]
            let parity = host.is_community_e2e() && std::env::var_os("STRAVIA_CLI_PARITY_PYTHON").is_some();
            #[cfg(feature = "desktop-e2e")]
            let model = std::env::var("STRAVIA_CLI_PARITY_MODEL").ok().filter(|_| parity);
            let config = GatewayConfig {
                    data_dir: data_dir.clone(),
                    product_updates_enabled: host.product_updates_enabled,
                    product_version: host.product_version.clone(),
                    product_update_download_supported: host.product_updates_enabled,
                    system_proxy_source: stravia_core::config::SystemProxySource::OperatingSystem,
                    // 未覆盖时由 Core 选择内置生产更新源，避免打包与运行环境各维护一份默认值。
                    update_source_url: environment.updater_url.clone(),
                    product_update_source: environment.product_update_source,
                    product_update_feed: host.product_update_feed.clone(),
                    // 桌面冒烟只使用本地快照，避免测试启动直接访问生产 Catalog。
                    catalog_base_url: (!cfg!(feature = "desktop-e2e")).then(|| {
                        stravia_core::provider_catalog::CATALOG_BASE_URL.to_owned()
                    }),
                    catalog_background_refresh: !cfg!(feature = "desktop-e2e"),
                    marketplace_background_refresh: !cfg!(feature = "desktop-e2e"),
                    allowance_background_refresh: !cfg!(feature = "desktop-e2e"),
                    #[cfg(feature = "desktop-e2e")]
                    test_plugin_marketplace_url: std::env::var(
                        "STRAVIA_TEST_PLUGIN_MARKETPLACE_URL",
                    )
                    .ok(),
                    #[cfg(feature = "desktop-e2e")]
                    test_cli_accounting: model.clone(),
                    #[cfg(feature = "desktop-e2e")]
                    test_tool_wait_elapsed: model.is_some(),
                    ..Default::default()
                };
            let config = match pg_config {
                Some((configure, endpoint)) => configure(config, &endpoint),
                None => config,
            };
            stravia_core::startup_progress::observe_startup(
                move |progress| progress_startup.progress(&progress_app, progress),
                async {
                    let builder = stravia_core::GatewayBuilder::new(config);
                    // 计量 Agent 必须通过工厂在首次同步时注册，不能绕过宿主装配。
                    #[cfg(feature = "desktop-e2e")]
                    let builder = if parity {
                        builder.extension(Arc::new(stravia_server::test_cli_catalog::Host {
                            catalog: Some(data_dir.join("extensions.json")),
                            accounting: model.is_some(),
                        }))
                    } else { builder };
                    host::build_gateway(&hooks, builder).await
                },
            )
            .await?
        };
        gateway = Some(started);
        if startup.is_shutting_down() {
            return Ok(());
        }
        let gateway_ref = gateway
            .as_ref()
            .ok_or_else(|| anyhow::anyhow!("gateway initialization state is missing"))?;
        // 持 check_lock 写入当前时间的新鲜夹具，与 Gateway 首次后台检查互斥且命中 1h 缓存，
        // 避免后台检查晚到时在 debug 构建中写入 UPDATE_CHECK_DISABLED 覆盖夹具。
        #[cfg(feature = "desktop-e2e")]
        if host.is_community_e2e() {
        gateway_ref
            .admin()
            .seed_e2e_available_update(
                "9.9.9",
                "https://github.com/Stravia-AI/StraviaPlatform/releases/tag/v9.9.9",
                "https://updates.example.com/api/v1/releases/v9.9.9/manifest.json",
            )
            .await?;
        }

        stage = StartupStage::Session;
        startup.stage(&app, stage);
        let admin_auth = AdminAuth::new(gateway_ref.storage.clone());
        session = Some(commands::NativeAdminSession::initialize(admin_auth.clone()).await?);
        if startup.is_shutting_down() {
            return Ok(());
        }

        stage = StartupStage::Http;
        startup.stage(&app, stage);
        let mut http = host::http_config(routes, admin_auth);
        http.extensions = cli_approval::install(&app, gateway_ref, http.admin_auth.clone(), http.extensions)?;
        let app_router = build_http_app(Gateway::clone(gateway_ref), http)
            .layer(axum::middleware::map_response_with_state(app.clone(), cli_approval::notify_step_up));
        let state_root = host.state_root(&data_dir);
        let port_store = desktop_preference_store(&app, &state_root)?;
        let silent_start = launched_in_background()
            && port_store
                .load()
                .map(|preferences| preferences.silent_start)
                .unwrap_or(false);
        if !silent_start {
            show_main_window(&app);
        }
        if startup.is_shutting_down() {
            return Ok(());
        }
        runtime = Some(
            DesktopGatewayRuntime::start(
                &host,
                app_router,
                Arc::clone(&port_store),
                Arc::new(SystemPortOwnerResolver),
            )
            .await?,
        );
        if startup.is_shutting_down() {
            return Ok(());
        }
        let runtime_ref = runtime
            .as_ref()
            .ok_or_else(|| anyhow::anyhow!("HTTP runtime initialization state is missing"))?;
        let server_port = runtime_ref.current_port();
        if gateway_ref
            .storage
            .settings()
            .get("artifact_settings")
            .await?
            .is_none()
        {
            let settings = stravia_core::agent::artifact::ArtifactSettings {
                client_base_url: format!("http://127.0.0.1:{server_port}"),
                ..Default::default()
            };
            gateway_ref
                .admin()
                .set_setting("artifact_settings", &serde_json::to_string(&settings)?)
                .await?;
        }
        if startup.is_shutting_down() {
            return Ok(());
        }

        stage = StartupStage::Desktop;
        startup.stage(&app, stage);
        let locale = gateway_ref
            .storage
            .settings()
            .get("ui_locale")
            .await
            .ok()
            .flatten();
        if startup.is_shutting_down() {
            return Ok(());
        }
        anyhow::ensure!(
            app.try_state::<Arc<dyn desktop_gateway_runtime::DesktopPreferenceStore>>()
                .is_none()
                && app.try_state::<Gateway>().is_none()
                && app.try_state::<commands::NativeAdminSession>().is_none()
                && app.try_state::<Arc<DesktopGatewayRuntime>>().is_none()
                && app
                    .try_state::<product_update::DesktopUpdateState>()
                    .is_none(),
            "desktop business state was already installed"
        );
        let native_session = session
            .take()
            .ok_or_else(|| anyhow::anyhow!("native session state is missing"))?;
        let port_installed = app.manage(Arc::clone(&port_store));
        let gateway_installed = app.manage(Gateway::clone(gateway_ref));
        let runtime_installed = app.manage(Arc::clone(runtime_ref));
        let update_installed = app.manage(product_update::DesktopUpdateState::default());
        let session_installed = app.manage(native_session);
        let default_worker_runtime_root =
            worker_sidecar::WorkerLayout::default_runtime_root(&app, &state_root);
        let worker_state_dir = worker_sidecar::WorkerLayout::state_dir_for_data_dir(&state_root);
        let worker_supervisor = worker_sidecar::supervisor::DesktopWorkerSupervisor::new_for_desktop(
            app.clone(),
            Gateway::clone(gateway_ref),
            Arc::clone(runtime_ref),
            Arc::clone(&port_store),
            default_worker_runtime_root,
            worker_state_dir,
            environment.updater_url.as_deref(),
        );
        let worker_installed = app.manage(Arc::clone(&worker_supervisor));
        anyhow::ensure!(
            port_installed
                && gateway_installed
                && runtime_installed
                && update_installed
                && session_installed
                && worker_installed,
            "desktop business state installation raced with another initializer"
        );
        installed = true;
        if startup.is_shutting_down() {
            return Ok(());
        }

        match setup_tray(&app, locale.as_deref()) {
            Ok(tray) => {
                if app.manage(tray) {
                    startup.set_tray_available(true);
                } else {
                    startup.warning(
                        &app,
                        "tray",
                        &format!("The system tray is unavailable; closing the window will exit {product}."),
                    );
                    show_main_window(&app);
                }
            }
            Err(_) => {
                startup.warning(
                    &app,
                    "tray",
                    &format!("The system tray is unavailable; closing the window will exit {product}."),
                );
                show_main_window(&app);
            }
        }
        if desktop_icons::setup(&app).is_err() {
            startup.warning(
                &app,
                "icons",
                &format!("Some desktop icons could not be applied; {product} will continue normally."),
            );
        }
        runtime_ref.set_switch_publisher(Arc::new(TauriPortSwitchPublisher { app: app.clone() }));
        startup.ready(&app);
        // 仅当持久化偏好 enabled == true 时在桌面启动后自动拉起本机 Sidecar。
        if port_store
            .load()
            .map(|preferences| preferences.worker_enabled)
            .unwrap_or(false)
            && !startup.is_shutting_down()
        {
            let supervisor_for_autostart = Arc::clone(&worker_supervisor);
            tauri::async_runtime::spawn(async move {
                if let Err(error) = supervisor_for_autostart.auto_start_if_enabled().await {
                    tracing::warn!(%error, "desktop worker auto-start did not launch sidecar");
                }
            });
        }
        #[cfg(feature = "desktop-e2e")]
        if host.is_community_e2e() && std::env::var_os("STRAVIA_TEST_STORAGE_FAULT").is_some() {
            use std::io::Write;
            if let Some(session) = app.try_state::<commands::NativeAdminSession>() {
                let access = session.test_access().await?;
                let root = std::env::var_os("STRAVIA_DESKTOP_E2E_RUN_ROOT")
                    .ok_or_else(|| anyhow::anyhow!("isolated native test root missing"))?;
                let ready_path = PathBuf::from(root).join("native-storage-ready.json");
                std::fs::write(ready_path, serde_json::to_vec(&serde_json::json!({
                    "port": runtime_ref.current_port(), "session": access,
                }))?)?;
                // No session credentials in stdout, diagnostics or test reports.
                println!("STRAVIA_DESKTOP_TEST_READY");
                std::io::stdout().flush()?;
            }
        }
        Ok(())
    }
    .await;

    if !installed {
        cleanup_partial_startup(
            runtime.as_ref(),
            session.as_ref(),
            gateway.as_ref(),
            pg_supervisor.as_deref(),
            &startup,
        )
        .await;
    }
    if startup.is_shutting_down() && !installed {
        // shutdown_desktop 等待初始化结束后统一处理关机标记。
        return;
    }
    if let Err(error) = result {
        let details = safe_error_details(stage, &error, product);
        let upgrade = error.downcast_ref::<legacy_upgrade::UpgradeFailure>();
        tracing::error!(code = upgrade.map_or(stage.code(), |e| e.code), %details, "desktop startup failed");
        startup.fail(&app, stage, &details, upgrade);
        if !startup.is_shutting_down() {
            show_main_window(&app);
        }
    }
}

async fn cleanup_partial_startup(
    runtime: Option<&Arc<DesktopGatewayRuntime>>,
    session: Option<&commands::NativeAdminSession>,
    gateway: Option<&Gateway>,
    pg: Option<&pg_sidecar::PgSidecarSupervisor>,
    startup: &StartupController,
) {
    if let Some(runtime) = runtime
        && runtime.shutdown().await.is_err()
    {
        tracing::warn!("partial desktop HTTP runtime did not stop cleanly");
        startup.diagnostics().record(
            "WARN",
            "http",
            "partial desktop HTTP runtime did not stop cleanly",
        );
    }
    if let Some(session) = session
        && session.revoke().await.is_err()
    {
        tracing::warn!("partial native administrator session revocation failed");
        startup.diagnostics().record(
            "WARN",
            "session",
            "partial native administrator session revocation failed",
        );
    }
    if let Some(gateway) = gateway {
        gateway.shutdown().await;
    }
    shutdown_postgres(pg, startup).await;
}

async fn shutdown_postgres(
    pg: Option<&pg_sidecar::PgSidecarSupervisor>,
    startup: &StartupController,
) {
    if let Some(pg) = pg
        && matches!(
            pg.shutdown().await,
            Err(_) | Ok(pg_sidecar::ShutdownOutcome::Immediate)
        )
    {
        tracing::warn!("desktop PostgreSQL did not stop cleanly");
        startup.record_pg_shutdown_failure();
    }
}

fn setup_tray(
    app: &tauri::AppHandle,
    locale: Option<&str>,
) -> Result<DesktopTray, Box<dyn std::error::Error>> {
    // 托盘标签沿用业务初始化读取到的持久化界面语言。
    let product = app.state::<DesktopHostConfig>().product_name;
    let locale = locale.map_or(TrayLocale::EnUs, TrayLocale::parse);

    let show = MenuItem::with_id(app, "show", locale.show_dashboard(), true, None::<&str>)?;
    let quit = MenuItem::with_id(app, "quit", locale.quit(product), true, None::<&str>)?;
    let menu = Menu::with_items(app, &[&show, &quit])?;
    #[cfg(target_os = "windows")]
    remove_menu_check_gutter(&menu);

    let tray_builder = TrayIconBuilder::new();
    let tray_builder = if cfg!(target_os = "macos") {
        tray_builder.icon_templated(desktop_icons::tray_image())
    } else {
        tray_builder.icon(desktop_icons::tray_image())
    };
    let tray = tray_builder
        .tooltip(locale.tooltip(product))
        .menu(&menu)
        // 左键只唤出主窗口；默认行为会连菜单一起弹出。
        .show_menu_on_left_click(false)
        .on_tray_icon_event(|tray, event| {
            if let TrayIconEvent::Click {
                button: MouseButton::Left,
                button_state: MouseButtonState::Up,
                ..
            } = event
            {
                show_main_window(tray.app_handle());
            }
        })
        .on_menu_event(|app, event| match event.id.as_ref() {
            "show" => {
                show_main_window(app);
            }
            "quit" => {
                app.exit(0);
            }
            _ => {}
        })
        .build(app)?;

    Ok(DesktopTray {
        product,
        tray,
        show,
        quit,
    })
}

// Windows 弹出菜单默认在文字左侧预留勾选/图标列；菜单项没有图标，去掉这段空隙。
#[cfg(target_os = "windows")]
fn remove_menu_check_gutter(menu: &Menu<tauri::Wry>) {
    use tauri::menu::ContextMenu;
    use windows_sys::Win32::UI::WindowsAndMessaging::{
        GetMenuInfo, MENUINFO, MIM_STYLE, MNS_CHECKORBMP, MNS_NOCHECK, SetMenuInfo,
    };

    let Ok(hmenu) = menu.hpopupmenu() else {
        return;
    };
    unsafe {
        let mut info: MENUINFO = std::mem::zeroed();
        info.cbSize = std::mem::size_of::<MENUINFO>() as u32;
        info.fMask = MIM_STYLE;
        if GetMenuInfo(hmenu as _, &mut info) == 0 {
            return;
        }
        info.dwStyle = (info.dwStyle & !MNS_CHECKORBMP) | MNS_NOCHECK;
        SetMenuInfo(hmenu as _, &info);
    }
}

fn fnv1a(bytes: impl IntoIterator<Item = u8>) -> u64 {
    bytes.into_iter().fold(0xcbf29ce484222325, |hash, byte| {
        (hash ^ u64::from(byte)).wrapping_mul(0x100000001b3)
    })
}

#[cfg(target_os = "windows")]
fn shell_profile_key(path: &Path) -> u64 {
    use std::os::windows::ffi::OsStrExt;

    fnv1a(
        path.as_os_str()
            .encode_wide()
            .flat_map(|unit| unit.to_le_bytes()),
    )
}

#[cfg(unix)]
fn shell_profile_key(path: &Path) -> u64 {
    use std::os::unix::ffi::OsStrExt;

    fnv1a(path.as_os_str().as_bytes().iter().copied())
}

#[cfg(not(any(unix, target_os = "windows")))]
fn shell_profile_key(path: &Path) -> u64 {
    fnv1a(path.to_string_lossy().bytes())
}

fn usable_existing_webview_profile(data_dir: &Path, host: &DesktopHostConfig) -> Option<PathBuf> {
    let profile = host.legacy_webview(data_dir)?;
    let product = host.product_name;
    if !profile.is_dir() {
        return None;
    }
    let probe = profile.join(format!(".startup-write-probe-{}", std::process::id()));
    let file = std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(&probe)
        .ok()?;
    drop(file);
    if std::fs::remove_file(&probe).is_err() {
        eprintln!("{product} could not verify its existing WebView profile safely.");
        return None;
    }
    Some(profile)
}

fn independent_webview_profile(
    candidates: [Option<PathBuf>; 2],
    temporary_profile: impl FnOnce() -> PathBuf,
    data_dir: Option<&Path>,
    profile_name: &str,
) -> Result<(PathBuf, bool), std::io::Error> {
    let overlaps = |path: &Path| data_dir.is_some_and(|root| host::overlaps_data_dir(path, root));
    for root in candidates.into_iter().flatten() {
        let profile = root.join("recovery-webview").join(profile_name);
        if !overlaps(&profile) && std::fs::create_dir_all(&profile).is_ok() {
            return Ok((profile, false));
        }
    }
    let temporary = temporary_profile();
    if overlaps(&temporary) {
        return Err(std::io::Error::other(
            "no independent WebView profile directory is available",
        ));
    }
    std::fs::create_dir_all(&temporary)?;
    Ok((temporary, true))
}

/// Build the recovery-capable WebView before business data is opened. An
/// existing writable managed profile is preserved. Otherwise an independently
/// isolated shell profile keeps recovery available without creating or changing
/// the selected business root before its layout has been validated.
fn build_main_window(
    app: &tauri::AppHandle,
    preferred_data_dir: Option<&Path>,
    visible: bool,
    allow_legacy_profile: bool,
) -> Result<bool, anyhow::Error> {
    let mut window_config = app
        .config()
        .app
        .windows
        .iter()
        .find(|window| window.label == "main")
        .ok_or_else(|| anyhow::anyhow!("main WebView configuration is missing"))?
        .clone();
    if let Some(geometry) = app.try_state::<WindowGeometry>()
        && let Err(error) = geometry.configure(app, &mut window_config)
    {
        tracing::warn!(%error, "failed to configure desktop window geometry");
    }
    let window_material = window_material::configure(&mut window_config);
    let mica = window_material == window_material::WindowMaterial::Mica;
    let profile_key = shell_profile_key(preferred_data_dir.unwrap_or_else(|| Path::new("default")));
    let profile_name = format!("{profile_key:016x}");
    let (webview_dir, used_fallback) = if allow_legacy_profile
        && let Some(profile) = preferred_data_dir
            .and_then(|dir| usable_existing_webview_profile(dir, &app.state::<DesktopHostConfig>()))
    {
        (profile, false)
    } else {
        independent_webview_profile(
            [
                app.path().app_local_data_dir().ok(),
                app.path().app_config_dir().ok(),
            ],
            || {
                app.state::<DesktopHostConfig>()
                    .temporary_profile(&profile_name)
            },
            preferred_data_dir,
            &profile_name,
        )?
    };
    // 原生窗口必须带着位置创建；Windows 可能在 WebView 初始化时重置创建后的坐标。
    let window = tauri::WebviewWindowBuilder::from_config(app, &window_config)?
        .initialization_script(window_material.initialization_script())
        .data_directory(webview_dir)
        .on_download(|webview, event| {
            if let DownloadEvent::Finished { url, path, success } = event
                && let Err(error) = webview.emit(
                    "desktop-download-finished",
                    serde_json::json!({
                        "url": url.as_str(),
                        "path": path.map(|path| path.to_string_lossy().into_owned()),
                        "success": success,
                    }),
                )
            {
                tracing::warn!(%error, "failed to report desktop download result");
            }
            true
        })
        .visible(visible && !mica)
        .focused(visible && !mica)
        .build()?;
    if mica {
        window_material::bind_mica(&window)?;
    }
    if app.try_state::<WindowGeometry>().is_none()
        && let Err(error) = window.center()
    {
        tracing::warn!(%error, "failed to center default desktop window");
    }
    if visible {
        window.show()?;
        if let Some(geometry) = app.try_state::<WindowGeometry>() {
            if let Err(error) = geometry.position_after_show(&window.as_ref().window()) {
                tracing::warn!(%error, "failed to position main window");
            }
            geometry.start_tracking(&window.as_ref().window());
        }
        if let Err(error) = window.set_focus() {
            tracing::debug!(%error, "failed to focus main window");
        }
    }
    // Wry 的创建消息可能只记录底层 WebView 错误，仍返回逻辑句柄。
    // 查询原生窗口确保恢复界面确实存在；隐藏启动的 false 也是成功结果。
    window.is_visible()?;
    Ok(used_fallback)
}

fn fatal_startup(diagnostics: &StartupDiagnostics, details: &str) -> ! {
    diagnostics.mark_incomplete();
    diagnostics.record("ERROR", "desktop", details);
    let message = diagnostics.path().map_or_else(
        || format!("{details}\n\nNo writable desktop startup log is available."),
        |path| format!("{details}\n\nStartup log: {}", path.display()),
    );
    show_native_fatal_error(diagnostics.product_name, &message);
    std::process::exit(1);
}

fn show_main_window(app: &tauri::AppHandle) {
    let Some(window) = app.get_webview_window("main") else {
        let product = app.state::<DesktopHostConfig>().product_name;
        show_native_fatal_error(
            product,
            &format!(
                "{product} could not open its recovery window. Review the desktop startup log and restart the application."
            ),
        );
        app.exit(1);
        return;
    };
    if window.is_minimized().unwrap_or(false)
        && let Err(error) = window.unminimize()
    {
        tracing::debug!(%error, "failed to unminimize main window");
    }
    if let Err(error) = window.show() {
        tracing::debug!(%error, "failed to show main window");
        return;
    }
    if let Some(geometry) = app.try_state::<WindowGeometry>() {
        if let Err(error) = geometry.position_after_show(&window.as_ref().window()) {
            tracing::warn!(%error, "failed to position main window");
        }
        geometry.start_tracking(&window.as_ref().window());
    }
    if let Err(error) = window.set_focus() {
        tracing::debug!(%error, "failed to focus main window");
    }
}

#[cfg(target_os = "windows")]
fn show_native_fatal_error(product: &str, message: &str) {
    use windows_sys::Win32::UI::WindowsAndMessaging::{MB_ICONERROR, MB_OK, MessageBoxW};

    let title = format!("{product}\0").encode_utf16().collect::<Vec<_>>();
    let body = format!("{message}\0").encode_utf16().collect::<Vec<_>>();
    let result = unsafe {
        MessageBoxW(
            std::ptr::null_mut(),
            body.as_ptr(),
            title.as_ptr(),
            MB_OK | MB_ICONERROR,
        )
    };
    if result == 0 {
        tracing::error!(
            os_error = std::io::Error::last_os_error().raw_os_error(),
            "native startup error dialog could not be shown"
        );
        eprintln!("{message}");
    }
}

#[cfg(target_os = "linux")]
fn show_native_fatal_error(product: &str, message: &str) {
    use std::ffi::{CString, c_char, c_void};

    #[link(name = "gtk-3")]
    unsafe extern "C" {
        fn gtk_init_check(argc: *mut i32, argv: *mut *mut *mut c_char) -> i32;
        fn gtk_message_dialog_new(
            parent: *mut c_void,
            flags: i32,
            message_type: i32,
            buttons: i32,
            message_format: *const c_char,
            ...
        ) -> *mut c_void;
        fn gtk_window_set_title(window: *mut c_void, title: *const c_char);
        fn gtk_dialog_run(dialog: *mut c_void) -> i32;
        fn gtk_widget_destroy(widget: *mut c_void);
    }

    let title = CString::new(product).expect("invalid desktop product name");
    let format = c"%s";
    let Ok(body) = CString::new(message.replace('\0', " ")) else {
        eprintln!("{product} could not create its desktop window.");
        return;
    };
    let shown = unsafe {
        if gtk_init_check(std::ptr::null_mut(), std::ptr::null_mut()) == 0 {
            false
        } else {
            // GtkMessageType::Error = 3 and GtkButtonsType::Close = 2.
            let dialog = gtk_message_dialog_new(
                std::ptr::null_mut(),
                1,
                3,
                2,
                format.as_ptr(),
                body.as_ptr(),
            );
            if dialog.is_null() {
                false
            } else {
                gtk_window_set_title(dialog, title.as_ptr());
                gtk_dialog_run(dialog);
                gtk_widget_destroy(dialog);
                true
            }
        }
    };
    if !shown {
        eprintln!("{product} could not create its desktop window.");
    }
}

#[cfg(any(feature = "ce-app", test))]
fn desktop_context() -> tauri::Context<tauri::Wry> {
    tauri::generate_context!()
}

#[cfg(feature = "ce-app")]
pub fn verify_packaged_context() -> anyhow::Result<()> {
    let context = desktop_context();
    #[cfg(not(debug_assertions))]
    {
        anyhow::ensure!(
            !tauri::is_dev(),
            "release desktop binary was built without tauri/custom-protocol; WebView would load devUrl instead of bundled frontend assets"
        );
        anyhow::ensure!(
            context
                .assets()
                .get(&tauri::utils::assets::AssetKey::from("index.html"))
                .is_some(),
            "release desktop binary is missing embedded index.html frontend asset"
        );
    }
    #[cfg(target_os = "macos")]
    {
        let main_window = context
            .config()
            .app
            .windows
            .iter()
            .find(|window| window.label == "main")
            .ok_or_else(|| anyhow::anyhow!("desktop config is missing main window entry"))?;
        anyhow::ensure!(
            main_window.transparent && main_window.hidden_title,
            "macOS desktop binary is missing tauri.macos.conf.json window configuration"
        );
    }
    #[cfg(all(debug_assertions, not(target_os = "macos")))]
    let _ = context;
    Ok(())
}

#[cfg(target_os = "macos")]
fn show_native_fatal_error(product: &str, message: &str) {
    use std::process::Command;

    let script = "on run argv\ndisplay dialog (item 1 of argv) with title (item 2 of argv) buttons {\"OK\"} default button \"OK\" with icon stop\nend run";
    if !Command::new("/usr/bin/osascript")
        .args(["-e", script, "--", message, product])
        .status()
        .is_ok_and(|status| status.success())
    {
        eprintln!("{product} could not create its desktop window.");
    }
}

#[cfg(not(any(target_os = "windows", target_os = "linux", target_os = "macos")))]
fn show_native_fatal_error(product: &str, _message: &str) {
    eprintln!("{product} could not create its desktop window.");
}

#[cfg(test)]
mod tests {
    use super::{
        DesktopHostConfig, InstanceLock, StartupController, StartupDiagnostics,
        prepare_desktop_data, shutdown_sidecar_before_http,
    };
    use stravia_core::data_paths::DataPaths;

    fn early_startup(dir: &tempfile::TempDir) -> StartupController {
        let diagnostics = StartupDiagnostics::initialize(
            &DesktopHostConfig::community_default(),
            Some(dir.path().join("early")),
        )
        .diagnostics;
        StartupController::new_with_previous_failure(diagnostics, false)
    }

    #[test]
    fn startup_detects_pg_layout_even_without_state_or_with_dangling_links() -> anyhow::Result<()> {
        let dir = tempfile::tempdir()?;
        let root = dir.path();
        assert!(!super::has_pg_layout(root)?);
        std::fs::create_dir_all(root.join("pg-data/18"))?;
        assert!(super::has_pg_layout(root)?);
        #[cfg(unix)]
        {
            let other = tempfile::tempdir()?;
            std::os::unix::fs::symlink("missing", other.path().join("pg-state.json"))?;
            assert!(super::has_pg_layout(other.path())?);
        }
        Ok(())
    }

    #[tokio::test]
    #[ignore = "requires STRAVIA_TEST_PG_BIN"]
    async fn partial_startup_stops_pg_sidecar_before_clean_shutdown() -> anyhow::Result<()> {
        let dir = tempfile::tempdir()?;
        let bin = std::env::var_os("STRAVIA_TEST_PG_BIN").expect("test PG runtime");
        let pg = super::pg_sidecar::PgSidecarSupervisor::new(dir.path(), bin);
        for cancelled in [false, true] {
            let startup = early_startup(&dir);
            let marker = startup
                .diagnostics()
                .path()
                .expect("startup log")
                .with_file_name("startup-incomplete");
            pg.start().await?;
            if cancelled {
                startup.request_shutdown();
            }
            super::cleanup_partial_startup(None, None, None, Some(&pg), &startup).await;
            assert!(pg.try_socket_or_dsn().is_none());
            assert!(!dir.path().join("pg-data/18/postmaster.pid").try_exists()?);
            assert!(marker.is_file());
            super::shutdown_postgres(Some(&pg), &startup).await;
            startup.mark_clean_shutdown();
            assert!(!marker.try_exists()?);
        }
        // 让部分清理阶段的停机写盘失败；最终 AlreadyStopped 不得误清标记。
        let startup = early_startup(&dir);
        let marker = startup
            .diagnostics()
            .path()
            .expect("startup log")
            .with_file_name("startup-incomplete");
        pg.start().await?;
        let state = dir.path().join("pg-state.json");
        std::fs::rename(&state, dir.path().join("saved-state"))?;
        std::fs::create_dir(&state)?;
        startup.request_shutdown();
        super::cleanup_partial_startup(None, None, None, Some(&pg), &startup).await;
        super::shutdown_postgres(Some(&pg), &startup).await;
        startup.mark_clean_shutdown();
        assert!(marker.is_file());
        Ok(())
    }

    #[tokio::test]
    async fn first_run_gate_sees_an_untouched_target_before_desktop_logs() {
        let dir = tempfile::tempdir().unwrap();
        let startup = early_startup(&dir);
        let target = dir.path().join("app-data");
        let logs = target.join("logs");
        let _lock = prepare_desktop_data(&target, &startup, async |path, _| {
            assert_eq!(path, target);
            startup.diagnostics().record("INFO", "gate", "waiting");
            assert!(!logs.try_exists().unwrap());
            assert!(!path.try_exists().unwrap());
            Ok(())
        })
        .await
        .unwrap()
        .unwrap();
        assert!(target.join(".instance.lock").is_file());
        let init = StartupDiagnostics::initialize(
            &DesktopHostConfig::community_default(),
            Some(logs.clone()),
        );
        startup.install_diagnostics(init.diagnostics);
        assert!(startup.diagnostics().path().unwrap().starts_with(logs));
    }

    #[tokio::test]
    async fn shutdown_interrupts_a_pending_gate_without_creating_the_target() {
        let dir = tempfile::tempdir().unwrap();
        let startup = early_startup(&dir);
        let target = dir.path().join("app-data");
        let (tx, rx) = tokio::sync::oneshot::channel();
        let preparation = prepare_desktop_data(&target, &startup, async |_, shutdown| {
            tx.send(shutdown).unwrap();
            std::future::pending().await
        });
        let shutdown = async {
            let mut signal = rx.await.unwrap();
            assert!(startup.begin_shutdown());
            signal.changed().await.unwrap();
            assert!(*signal.borrow());
        };
        let (result, ()) = tokio::time::timeout(std::time::Duration::from_secs(2), async {
            tokio::join!(preparation, shutdown)
        })
        .await
        .expect("shutdown must not wait for user input");
        assert!(result.unwrap().is_none());
        assert!(!target.try_exists().unwrap());
    }

    #[tokio::test]
    async fn shutdown_during_gate_completion_wins_over_success_and_failure() {
        let dir = tempfile::tempdir().unwrap();
        let target = dir.path().join("app-data");
        for failed in [false, true] {
            let startup = early_startup(&dir);
            let result = prepare_desktop_data(&target, &startup, async |_, _| {
                startup.request_shutdown();
                anyhow::ensure!(!failed, "gate cancelled");
                Ok(())
            })
            .await;
            assert!(result.unwrap().is_none());
            assert!(!target.try_exists().unwrap());
        }
    }

    #[tokio::test]
    async fn first_run_gate_failure_prevents_data_preparation_and_locking() {
        let dir = tempfile::tempdir().unwrap();
        let target = dir.path().join("new-data");
        let startup = early_startup(&dir);
        let result = prepare_desktop_data(&target, &startup, async |path, _| {
            assert_eq!(path, target);
            assert!(!path.try_exists().unwrap());
            assert!(!path.join(".instance.lock").try_exists().unwrap());
            anyhow::bail!("gate rejected startup")
        })
        .await;
        assert_eq!(result.err().unwrap().to_string(), "gate rejected startup");
        assert!(!target.try_exists().unwrap());
    }

    #[test]
    fn instance_lock_release_unblocks_restarted_instance_before_process_exit() {
        let dir = tempfile::tempdir().expect("create tempdir");
        let paths = DataPaths::new(dir.path());
        paths.prepare().expect("prepare data paths");

        let lock = InstanceLock::new(paths.lock().expect("acquire initial instance lock"));
        assert!(
            paths.lock().is_err(),
            "second instance must be rejected while initial lock is held"
        );

        lock.release();
        let reacquired = paths
            .lock()
            .expect("restarted instance must acquire lock immediately after release");
        drop(reacquired);
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn shutdown_stops_sidecar_strictly_before_http_runtime_shutdown() {
        use std::{
            fs,
            os::unix::fs::PermissionsExt,
            path::Path,
            sync::{Arc, Mutex},
            time::Duration,
        };

        use async_trait::async_trait;
        use stravia_worker_contract::{RedactedSecret, SIDECAR_BOOTSTRAP_PREFIX};

        use crate::{
            desktop_gateway_runtime::{DesktopPreferenceStore, DesktopPreferences},
            worker_sidecar::{
                ActiveBinaryPointer, DesktopWorkerProcessState, DesktopWorkerState,
                LocalActiveCoreProvider, WorkerLayout,
                supervisor::{
                    DesktopWorkerSupervisor, SidecarHostBridge, StateEventSink, SupervisorConfig,
                },
            },
        };

        struct OrderingPrefs(Mutex<DesktopPreferences>);
        impl DesktopPreferenceStore for OrderingPrefs {
            fn load(&self) -> Result<DesktopPreferences, String> {
                Ok(self.0.lock().expect("lock").clone())
            }
            fn save_fixed_port(&self, _: u16) -> Result<(), String> {
                Ok(())
            }
            fn save_external_access(&self, _: bool) -> Result<(), String> {
                Ok(())
            }
            fn save_silent_start(&self, _: bool) -> Result<(), String> {
                Ok(())
            }
            fn save_worker_enabled(&self, enabled: bool) -> Result<(), String> {
                self.0.lock().expect("lock").worker_enabled = enabled;
                Ok(())
            }
            fn save_worker_runtime_root(&self, root: Option<&Path>) -> Result<(), String> {
                self.0.lock().expect("lock").worker_runtime_root = root.map(Path::to_path_buf);
                Ok(())
            }
        }

        struct OrderingBridge(Arc<Mutex<Vec<String>>>);
        #[async_trait]
        impl SidecarHostBridge for OrderingBridge {
            async fn ensure_managed_sidecar_worker_id(&self) -> anyhow::Result<String> {
                Ok("worker-ordering-test".to_string())
            }
            fn issue_bootstrap_token(&self, _: &str) -> anyhow::Result<RedactedSecret> {
                Ok(RedactedSecret::new(format!(
                    "{SIDECAR_BOOTSTRAP_PREFIX}order-secret"
                )))
            }
            fn clear_bootstrap_token(&self, _: &str) {
                self.0
                    .lock()
                    .expect("lock")
                    .push("sidecar_bootstrap_cleared".to_string());
            }
            fn current_platform_port(&self) -> u16 {
                23471
            }
            async fn notify_worker_draining(&self, _: &str, _: &str) {}
            async fn notify_server_going_away(&self, _: &str, _: &str) {
                self.0
                    .lock()
                    .expect("lock")
                    .push("sidecar_server_going_away".to_string());
            }
            async fn disconnect_managed_sidecar(&self, _: &str, _: &str) {}
            fn subscribe_worker_events(
                &self,
            ) -> tokio::sync::broadcast::Receiver<stravia_worker::WorkerEvent> {
                let (tx, rx) = tokio::sync::broadcast::channel(8);
                drop(tx);
                rx
            }
            async fn active_task_count(&self, _: &str) -> usize {
                0
            }
            async fn current_update_channel(&self) -> stravia_admin::updates::UpdateChannel {
                stravia_admin::updates::UpdateChannel::Release
            }
            async fn resolve_outbound_proxy(
                &self,
            ) -> Result<stravia_core::outbound_proxy::ResolvedOutboundProxy, String> {
                Ok(stravia_core::outbound_proxy::ResolvedOutboundProxy::Direct)
            }
        }

        struct NoopSink;
        impl StateEventSink for NoopSink {
            fn emit_state_changed(&self, _: &DesktopWorkerState) {}
        }

        let dir = tempfile::tempdir().expect("tempdir");
        let runtime_root = dir.path().join("worker-runtime");
        let state_dir = dir.path().join("worker-state");
        let layout = WorkerLayout::new(runtime_root.clone(), state_dir.clone());
        let version_dir = layout.version_dir("0.1.0").expect("version dir");
        fs::create_dir_all(&version_dir).expect("create version dir");
        let bin = version_dir.join("stravia-worker");
        fs::write(
            &bin,
            "#!/bin/sh\nwhile IFS= read -r line; do case \"$line\" in *'\"op\":\"shutdown\"'*) exit 0;; esac; done\nexit 0\n",
        )
        .expect("write script");
        let mut perms = fs::metadata(&bin).expect("meta").permissions();
        perms.set_mode(0o755);
        fs::set_permissions(&bin, perms).expect("chmod");
        layout
            .write_active_pointer(&ActiveBinaryPointer {
                version: "0.1.0".to_string(),
                binary_rel_path: "stravia-worker".to_string(),
                sha256: None,
                updated_at_ms: 0,
            })
            .expect("write pointer");

        let timeline = Arc::new(Mutex::new(Vec::<String>::new()));
        let mut cfg = SupervisorConfig::new(runtime_root, state_dir);
        cfg.shutdown_drain_timeout = Duration::from_secs(2);
        let supervisor = DesktopWorkerSupervisor::new_with_components(
            cfg,
            Arc::new(OrderingPrefs(Mutex::new(DesktopPreferences::default()))),
            Arc::new(OrderingBridge(Arc::clone(&timeline))),
            Arc::new(LocalActiveCoreProvider),
            Arc::new(NoopSink),
        );
        let _ = supervisor.enable().await.expect("enable");

        let timeline_http = Arc::clone(&timeline);
        let supervisor_check = Arc::clone(&supervisor);
        shutdown_sidecar_before_http(Some(&supervisor), || async move {
            assert_eq!(
                supervisor_check.state().process_state,
                DesktopWorkerProcessState::Stopped,
                "sidecar must already be stopped before HTTP shutdown begins"
            );
            timeline_http
                .lock()
                .expect("lock")
                .push("http_runtime_shutdown".to_string());
        })
        .await;

        let recorded = timeline.lock().expect("lock").clone();
        assert_eq!(
            recorded,
            vec![
                "sidecar_server_going_away",
                "sidecar_bootstrap_cleared",
                "http_runtime_shutdown",
            ]
        );
    }
}
