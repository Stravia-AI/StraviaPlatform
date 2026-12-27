//! 桌面宿主只负责 PG 进程与发布；副本、归档、校验、清理和进度节流由共享编排器负责。
use crate::pg_sidecar::{PgSidecarSupervisor, ShutdownOutcome};
use chrono::Utc;
use std::{
    collections::BTreeSet,
    fs, io,
    path::{Path, PathBuf},
    sync::atomic::{AtomicBool, Ordering},
};
use stravia_core::{data_paths::DataPaths, startup_progress::StartupProgress};
use stravia_v1_to_v2::{
    MigrationError as Error, MigrationProgress, MigrationStage, Progress,
    orchestrator::{self, DiskSpace, SystemSpace, TargetKind},
};
use uuid::Uuid;

#[derive(Debug)]
pub struct UpgradeFailure {
    pub code: &'static str,
    pub details: String,
    pub report_path: Option<PathBuf>,
}
impl std::fmt::Display for UpgradeFailure {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.details)
    }
}
impl std::error::Error for UpgradeFailure {}

impl UpgradeFailure {
    fn new(code: &'static str, details: &str) -> Self {
        Self {
            code,
            details: details.into(),
            report_path: None,
        }
    }
    // 诊断目录可能含第三方文件，只记录符合编排器命名约定的文件名，不记录用户路径。
    pub(crate) fn report_name(&self) -> Option<&str> {
        let name = self.report_path.as_deref()?.file_name()?.to_str()?;
        let (timestamp, id) = name
            .strip_prefix("migration-v2-report-")?
            .strip_suffix(".json")?
            .split_once('-')?;
        chrono::NaiveDateTime::parse_from_str(timestamp, REPORT_TIMESTAMP).ok()?;
        (Uuid::parse_str(id).ok()?.to_string() == id).then_some(name)
    }

    pub(crate) fn unsupported_gateway() -> Self {
        Self::new(
            "unsupported",
            "This data directory requires a gateway with PostgreSQL 18 v2 storage support. The legacy database was not opened.",
        )
    }
    pub(crate) fn missing_runtime() -> Self {
        Self::new(
            "pg_sidecar",
            "The embedded PostgreSQL 18 runtime was not found. Reinstall the desktop application.",
        )
    }
    fn sidecar(_: anyhow::Error) -> Self {
        Self::new(
            "pg_sidecar",
            "Could not start, stop or publish the embedded PostgreSQL 18 database.",
        )
    }
}

impl From<Error> for UpgradeFailure {
    fn from(error: Error) -> Self {
        let code = match error {
            Error::DiskSpace {
                required_bytes,
                available_bytes,
                path,
            } => {
                return Self::new(
                    "disk_space",
                    &format!(
                        "Insufficient disk space at {}: {required_bytes} bytes required, {available_bytes} available.",
                        path.display()
                    ),
                );
            }
            Error::DirtyData { .. } => "dirty_data",
            Error::VerifyFailed { .. } => "verify_failed",
            Error::Unsupported { .. } => "unsupported",
            Error::SourceModified => "source_modified",
            Error::TargetNotEmpty => "target_not_empty",
            Error::Cancelled => "cancelled",
            Error::Io(_) => "io",
            Error::Database { .. } => "database",
        };
        Self::new(
            code,
            "Database upgrade stopped. The original database was preserved. Resolve the problem before restarting.",
        )
    }
}

fn progress(event: MigrationProgress) -> StartupProgress {
    use MigrationStage::*;
    StartupProgress {
        phase: match event.stage {
            Preflight => "upgrade_preflight",
            CopyAndBackup => "upgrade_copy_backup",
            SqliteUpgrade => "upgrade_sqlite_schema",
            PgInit => "upgrade_pg_init",
            Import => "upgrade_import",
            Verify => "upgrade_verify",
            Cutover => "upgrade_cutover",
        },
        label: event.message,
        completed: event.completed,
        total: event.total,
    }
}

// 共享编排器不返回报告路径。只认本次新增的普通文件，绝不把旧报告关联到本次失败。
fn reports(dir: &Path) -> io::Result<BTreeSet<PathBuf>> {
    match dir.symlink_metadata() {
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(BTreeSet::new()),
        Ok(m) if !m.is_dir() => return Err(io::ErrorKind::InvalidInput.into()),
        Err(e) => return Err(e),
        _ => {}
    }
    let mut paths = BTreeSet::new();
    for entry in fs::read_dir(dir)? {
        let entry = entry?;
        if entry.file_type()?.is_file()
            && entry.file_name().to_str().is_some_and(|name| {
                name.starts_with("migration-v2-report-") && name.ends_with(".json")
            })
        {
            paths.insert(entry.path());
        }
    }
    Ok(paths)
}

const REPORT_TIMESTAMP: &str = "%Y%m%dT%H%M%S%fZ";

fn failure_report(dir: &Path, before: &BTreeSet<PathBuf>, code: &str) -> io::Result<PathBuf> {
    if let Some(path) = reports(dir)?.difference(before).next() {
        return Ok(path.clone());
    }
    // 预检和宿主故障发生在共享报告生成范围外。只写固定分类，不序列化错误链。
    fs::create_dir_all(dir)?;
    let path = dir.join(format!(
        "migration-v2-report-{}-{}.json",
        Utc::now().format(REPORT_TIMESTAMP),
        Uuid::new_v4()
    ));
    let mut options = fs::File::options();
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
    }
    let file = options.create_new(true).write(true).open(&path)?;
    serde_json::to_writer(&file, &serde_json::json!({"ok":false,"error":code}))?;
    file.sync_all()?;
    Ok(path)
}

/// 调用者必须持有数据目录实例锁，且在退出时 shutdown 返回的 supervisor。
pub async fn start(
    root: &Path,
    bin: &Path,
    cancelled: &AtomicBool,
    notify: impl FnMut(StartupProgress) + Send,
) -> Result<(PgSidecarSupervisor, Option<orchestrator::BackupNotice>), UpgradeFailure> {
    let dir = DataPaths::new(root).diagnostics();
    let before = reports(&dir);
    let mut result = start_inner(root, bin, cancelled, notify).await;
    if let Err(error) = &mut result
        && error.code != "cancelled"
    {
        match before.and_then(|old| failure_report(&dir, &old, error.code)) {
            Ok(path) => error.report_path = Some(path),
            Err(e) => tracing::warn!(kind=?e.kind(), "Could not locate or write upgrade report"),
        }
    }
    result
}

async fn start_inner(
    root: &Path,
    bin: &Path,
    cancelled: &AtomicBool,
    notify: impl FnMut(StartupProgress) + Send,
) -> Result<(PgSidecarSupervisor, Option<orchestrator::BackupNotice>), UpgradeFailure> {
    if ["postgres", "initdb", "pg_ctl"].iter().any(|name| {
        !bin.join(format!("{name}{}", std::env::consts::EXE_SUFFIX))
            .is_file()
    }) {
        return Err(UpgradeFailure::missing_runtime());
    }
    if cancelled.load(Ordering::Acquire) {
        return Err(Error::Cancelled.into());
    }
    let pg = PgSidecarSupervisor::new(root, bin);
    let completed = pg.completed_at().map_err(UpgradeFailure::sidecar)?;
    if !orchestrator::detect_legacy_sqlite(root, completed.is_some())? {
        let notice = match completed {
            Some(at) => orchestrator::backup_retention_notice(root, at, Utc::now())?,
            None => None,
        };
        pg.start().await.map_err(UpgradeFailure::sidecar)?;
        return Ok((pg, notice));
    }
    // 在拷贝大库前验证随包组件可执行且版本匹配，启动时仍由监督器复核。
    pg.binary_version().await.map_err(UpgradeFailure::sidecar)?;
    upgrade_with_space(root, &pg, cancelled, notify, &SystemSpace).await?;
    Ok((pg, None))
}

async fn upgrade_with_space(
    root: &Path,
    pg: &PgSidecarSupervisor,
    cancelled: &AtomicBool,
    mut notify: impl FnMut(StartupProgress) + Send,
    space: &(dyn DiskSpace + Sync),
) -> Result<(), UpgradeFailure> {
    if !pg
        .prepare_migration()
        .await
        .map_err(UpgradeFailure::sidecar)?
    {
        return Err(Error::TargetNotEmpty.into());
    }
    let id = Uuid::new_v4();
    let mut init_failed = false;
    let result = orchestrator::run_seamless_upgrade(
        root,
        TargetKind::Embedded,
        space,
        &mut Progress::new(cancelled, |event| notify(progress(event))),
        || async {
            pg.start_migration(id)
                .await
                .map(|endpoint| endpoint.expose_dsn().to_owned())
                .map_err(|_| {
                    init_failed = true;
                    Error::Database {
                        message: "pg_sidecar".into(),
                    }
                })
        },
    )
    .await;
    let stopped = pg.shutdown().await;
    let outcome = finish_staging(
        result,
        stopped,
        init_failed,
        cancelled.load(Ordering::Acquire),
    )?;
    if let Err(error) = pg.publish_migration(id, &outcome).await {
        pg.shutdown().await.map_err(UpgradeFailure::sidecar)?;
        return Err(UpgradeFailure::sidecar(error));
    }
    Ok(())
}

fn finish_staging<T>(
    result: Result<T, Error>,
    stopped: anyhow::Result<ShutdownOutcome>,
    init_failed: bool,
    cancelled: bool,
) -> Result<T, UpgradeFailure> {
    // 清理失败不能掩盖迁移主错误，也不能把用户取消变成故障报告。
    if let Err(_) | Ok(ShutdownOutcome::Immediate) = &stopped {
        tracing::warn!("Temporary PostgreSQL shutdown was not clean");
    }
    if init_failed {
        return Err(UpgradeFailure::new(
            "pg_sidecar",
            "The temporary PostgreSQL 18 database could not start.",
        ));
    }
    let outcome = result?;
    if cancelled {
        return Err(Error::Cancelled.into());
    }
    if stopped.map_err(UpgradeFailure::sidecar)? != ShutdownOutcome::Clean {
        return Err(UpgradeFailure::new(
            "pg_sidecar",
            "The temporary PostgreSQL 18 database did not stop cleanly. It was not published.",
        ));
    }
    Ok(outcome)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn staging_cleanup_preserves_primary_error_and_requires_clean_cutover() {
        for stopped in [
            Ok(ShutdownOutcome::Immediate),
            Err(anyhow::anyhow!("stop failed")),
        ] {
            let error = finish_staging::<()>(Err(Error::Cancelled), stopped, false, true)
                .expect_err("cancelled");
            assert_eq!(error.code, "cancelled");
        }
        let failed = Error::VerifyFailed {
            table: "test".into(),
            message: "mismatch".into(),
        };
        assert_eq!(
            finish_staging::<()>(Err(failed), Ok(ShutdownOutcome::Immediate), false, false)
                .expect_err("verify")
                .code,
            "verify_failed"
        );
        assert_eq!(
            finish_staging(Ok(()), Ok(ShutdownOutcome::Immediate), false, true)
                .expect_err("late cancellation")
                .code,
            "cancelled"
        );
        for outcome in [ShutdownOutcome::Immediate, ShutdownOutcome::AlreadyStopped] {
            assert_eq!(
                finish_staging(Ok(()), Ok(outcome), false, false)
                    .expect_err("unsafe cutover")
                    .code,
                "pg_sidecar"
            );
        }
    }

    struct Full;
    impl DiskSpace for Full {
        fn available(&self, _: &Path) -> Result<(PathBuf, u64), Error> {
            Ok(("volume".into(), 0))
        }
    }

    #[tokio::test]
    async fn missing_runtime_and_disk_space_fail_before_copy() -> anyhow::Result<()> {
        let dir = tempfile::tempdir()?;
        let root = dir.path();
        let paths = DataPaths::new(root);
        fs::create_dir(paths.database_dir())?;
        fs::write(paths.database(), "private-marker")?;
        let cancelled = AtomicBool::new(false);
        let Err(failure) = start(root, root, &cancelled, |_| {}).await else {
            panic!("missing runtime accepted")
        };
        assert_eq!(failure.code, "pg_sidecar");
        assert!(failure.details.contains("PostgreSQL 18"));
        assert!(failure.report_name().is_some());
        let path = failure.report_path.expect("report");
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            assert_eq!(path.metadata()?.permissions().mode() & 0o777, 0o600);
        }
        let report = fs::read_to_string(path)?;
        assert!(!report.contains("private-marker"));
        for name in ["postgres", "initdb", "pg_ctl"] {
            fs::File::create_new(root.join(format!("{name}{}", std::env::consts::EXE_SUFFIX)))?;
        }
        let Err(failure) = start(root, root, &cancelled, |_| {
            panic!("copied before binary validation")
        })
        .await
        else {
            panic!("invalid binaries accepted")
        };
        assert_eq!(failure.code, "pg_sidecar");
        let pg = PgSidecarSupervisor::new(root, root);
        let Err(failure) = upgrade_with_space(root, &pg, &cancelled, |_| {}, &Full).await else {
            panic!("full disk accepted")
        };
        assert_eq!(failure.code, "disk_space");
        assert!(failure.details.contains("0 available"));
        assert_eq!(fs::read(paths.database())?, b"private-marker");
        assert_eq!(fs::read_dir(paths.database_dir())?.count(), 1);
        for path in ["pg-data", "pg-state.json", "stravia.db.v1.bak"] {
            assert!(!root.join(path).try_exists()?);
        }
        Ok(())
    }
}
