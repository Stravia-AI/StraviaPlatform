//! Tauri 的命令按类型读取状态；生命周期则只在这里组装、排空这些句柄。
use std::sync::Arc;

use stravia_core::Gateway;
use tauri::{AppHandle, Manager};

use crate::{
    InstanceLock,
    cli_approval::Approvals,
    commands::NativeAdminSession,
    desktop_gateway_runtime::{DesktopGatewayRuntime, DesktopPreferenceStore},
    pg_sidecar::{PgSidecarSupervisor, ShutdownOutcome},
    product_update::DesktopUpdateState,
    startup::StartupController,
    worker_sidecar::supervisor::DesktopWorkerSupervisor,
};

// 在启动 PG 之前检查；PG 与审批路由必须早于其余 IPC 状态发布。
pub(super) fn ensure_available<R: tauri::Runtime>(app: &AppHandle<R>) -> anyhow::Result<()> {
    anyhow::ensure!(
        matches!(
            Lifecycle::installed(app),
            Lifecycle {
                pg: None,
                worker: None,
                approvals: None,
                gateway: None,
                session: None,
                runtime: None,
            }
        ) && app.try_state::<Arc<dyn DesktopPreferenceStore>>().is_none()
            && app.try_state::<DesktopUpdateState>().is_none(),
        "desktop business state was already installed"
    );
    Ok(())
}

pub(super) fn install(
    app: &AppHandle,
    preferences: &Arc<dyn DesktopPreferenceStore>,
    gateway: &Gateway,
    runtime: &Arc<DesktopGatewayRuntime>,
    worker: &Arc<DesktopWorkerSupervisor>,
    session: &mut Option<NativeAdminSession>,
) -> anyhow::Result<()> {
    // 最后移交不可克隆的会话，前面任一步失败时仍由初始化方撤销。
    anyhow::ensure!(
        app.manage(Arc::clone(preferences))
            && app.manage(gateway.clone())
            && app.manage(Arc::clone(runtime))
            && app.manage(Arc::clone(worker))
            && app.manage(DesktopUpdateState::default())
            && app.manage(
                session
                    .take()
                    .ok_or_else(|| anyhow::anyhow!("native session state is missing"))?
            ),
        "desktop business state installation raced with another initializer"
    );
    Ok(())
}

/// 初始化失败时仅借用本次初始化实际获得的句柄，不能误关已有实例。
#[derive(Default)]
pub(super) struct Lifecycle<'a> {
    pub approvals: Option<&'a Approvals>,
    pub worker: Option<&'a Arc<DesktopWorkerSupervisor>>,
    pub runtime: Option<&'a DesktopGatewayRuntime>,
    pub gateway: Option<&'a Gateway>,
    pub session: Option<&'a NativeAdminSession>,
    pub pg: Option<&'a Arc<PgSidecarSupervisor>>,
}

impl<'a> Lifecycle<'a> {
    pub(super) fn installed<R: tauri::Runtime>(app: &'a AppHandle<R>) -> Self {
        Self {
            approvals: app.try_state::<Approvals>().map(|s| s.inner()),
            worker: app
                .try_state::<Arc<DesktopWorkerSupervisor>>()
                .map(|s| s.inner()),
            runtime: app
                .try_state::<Arc<DesktopGatewayRuntime>>()
                .map(|s| s.inner().as_ref()),
            gateway: app.try_state::<Gateway>().map(|s| s.inner()),
            session: app.try_state::<NativeAdminSession>().map(|s| s.inner()),
            pg: app
                .try_state::<Arc<PgSidecarSupervisor>>()
                .map(|s| s.inner()),
        }
    }

    fn close_approvals(&self) {
        if let Some(approvals) = self.approvals {
            approvals.shutdown();
        }
    }

    pub async fn shutdown(&self, startup: &StartupController) {
        self.shutdown_with_http(startup, self.stop_http()).await;
    }

    pub(super) async fn shutdown_with_http(
        &self,
        startup: &StartupController,
        shutdown_http: impl Future<Output = anyhow::Result<()>>,
    ) {
        self.close_approvals();
        // 在停止 HTTP 服务前先向 Sidecar 发 ServerGoingAway + 关闭 stdin。
        if let Some(supervisor) = self.worker {
            supervisor.shutdown().await;
        }
        if let Err(error) = self.drain(Some(startup), shutdown_http).await {
            tracing::warn!(%error, "desktop drain failed");
        }
        shutdown_postgres(self.pg.map(Arc::as_ref), startup).await;
    }

    async fn stop_http(&self) -> anyhow::Result<()> {
        if let Some(runtime) = self.runtime {
            runtime.shutdown().await?;
        }
        Ok(())
    }

    // 退出和启动回滚记录每个错误并继续清理；更新遇错立即交还 PG 守卫处理。
    async fn drain(
        &self,
        shutdown: Option<&StartupController>,
        shutdown_http: impl Future<Output = anyhow::Result<()>>,
    ) -> anyhow::Result<()> {
        if let Some(runtime) = self.runtime {
            runtime.request_shutdown();
        }
        // 手动同步请求可能仍在等待后台发现，不能等 HTTP 排空后再取消。
        if let Some(gateway) = self.gateway {
            gateway.request_shutdown();
        }
        if let Err(error) = shutdown_http.await {
            let Some(startup) = shutdown else {
                return Err(error);
            };
            tracing::warn!("desktop HTTP runtime did not stop cleanly");
            startup.diagnostics().record(
                "WARN",
                "http",
                "desktop HTTP runtime did not stop cleanly during shutdown",
            );
        }
        if let Some(session) = self.session
            && session.revoke().await.is_err()
        {
            let Some(startup) = shutdown else {
                anyhow::bail!("cannot revoke desktop administrator session")
            };
            tracing::warn!("native administrator session revocation failed during shutdown");
            startup.diagnostics().record(
                "WARN",
                "session",
                "native administrator session revocation failed during shutdown",
            );
        }
        if let Some(gateway) = self.gateway {
            gateway.shutdown().await;
        }
        Ok(())
    }

    #[cfg(any(test, all(windows, not(feature = "desktop-e2e"))))]
    pub(super) async fn drain_for_update(
        &self,
        shutdown_http: impl Future<Output = anyhow::Result<()>>,
    ) -> anyhow::Result<()> {
        // 仅在 PG 守卫已接管回滚后关闭审批。Worker 暂停失败时仍能原地继续服务。
        self.close_approvals();
        self.drain(None, shutdown_http).await
    }
}

pub(super) async fn shutdown_postgres(
    pg: Option<&PgSidecarSupervisor>,
    startup: &StartupController,
) {
    if let Some(pg) = pg
        && matches!(pg.shutdown().await, Err(_) | Ok(ShutdownOutcome::Immediate))
    {
        tracing::warn!("desktop PostgreSQL did not stop cleanly");
        startup.record_pg_shutdown_failure();
    }
}

pub(crate) async fn shutdown_desktop(app: &AppHandle, startup: &StartupController) {
    startup.request_shutdown();
    startup.wait_for_initialization().await;
    Lifecycle::installed(app).shutdown(startup).await;
    startup.mark_clean_shutdown();
    // 必须在 request_restart() 拉起新实例前释放目录独占锁，否则 macOS `open -n`
    // 在旧进程 exit(0) 之前启动新进程，会直接撞上 DataPaths::lock() 冲突进入恢复页。
    if let Some(lock) = app.try_state::<InstanceLock>() {
        lock.release();
    }
}

#[cfg(any(test, all(windows, not(feature = "desktop-e2e"))))]
pub(super) async fn pause_sidecar_for_update<R: tauri::Runtime>(
    app: &AppHandle<R>,
    drained: &mut bool,
) -> Result<SidecarPause, String> {
    use crate::pg_sidecar::update_guard::PauseForUpdate;
    let resources = Lifecycle::installed(app);
    let worker = resources
        .worker
        .ok_or("Desktop worker is not initialized")?
        .pause_for_update()
        .await
        .map_err(|error| error.to_string())?;
    let Some(pg) = resources.pg else {
        return Ok(SidecarPause::WorkerOnly(worker));
    };
    // Windows 每次启动 PG 都轮换凭据，排空开始后只能重启整个进程。
    let drain = async {
        *drained = true;
        resources.drain_for_update(resources.stop_http()).await
    };
    let restart_app = app.clone();
    pg.pause_with_worker(
        Some(Box::new(worker)),
        Some(Box::pin(drain)),
        Some(Box::new(move || restart_app.request_restart())),
    )
    .await
    .map(SidecarPause::WithPostgres)
    .map_err(|error| format!("{error:#}"))
}

#[cfg(any(test, all(windows, not(feature = "desktop-e2e"))))]
pub(super) enum SidecarPause {
    WorkerOnly(crate::worker_sidecar::supervisor::UpdatePause),
    WithPostgres(crate::pg_sidecar::PgUpdatePause),
}

#[cfg(any(test, all(windows, not(feature = "desktop-e2e"))))]
impl SidecarPause {
    pub(super) async fn finish(
        self,
        result: Result<(), String>,
    ) -> Result<(), crate::product_update::InstallFailure> {
        use crate::product_update::InstallFailure;
        let Err(install) = result else {
            match self {
                Self::WorkerOnly(worker) => worker.commit(),
                Self::WithPostgres(guard) => guard.commit(),
            }
            return Ok(());
        };
        let rollback = match self {
            Self::WorkerOnly(worker) => worker.rollback().await.map(|()| false),
            Self::WithPostgres(guard) => guard
                .rollback()
                .await
                .map(|outcome| outcome.restart_required()),
        };
        match rollback {
            Ok(true) => Err(InstallFailure::RestartRequired(install)),
            Ok(false) => Err(InstallFailure::Failed(install)),
            Err(error) => Err(InstallFailure::Failed(format!(
                "{install}; sidecar recovery failed: {error:#}. Restart Desktop."
            ))),
        }
    }
}
