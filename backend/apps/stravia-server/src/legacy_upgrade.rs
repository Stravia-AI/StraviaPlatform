//! 两种升级共用宿主探针、取消和诊断。外接 PG 在直连会话上跨卷串行化。
use super::UpgradeTarget;
use std::{
    collections::HashSet,
    fs::{self, File},
    io::ErrorKind,
    path::{Path, PathBuf},
    sync::atomic::{AtomicBool, Ordering},
    time::{Duration, Instant},
};
use stravia_pg_sidecar::{PgSidecarSupervisor, SocketPathTooLong, StageError};

use serde_json::{Value, json};
use sqlx::{Connection, postgres::PgConnectOptions};
use stravia_core::{
    data_paths::{DataPaths, sqlite_sidecar},
    startup_progress,
};
use stravia_db::{PgPoolConfig, baseline::check_ce_migrations_applied};
use stravia_v1_to_v2::{
    MigrationError as Error, MigrationProgress, MigrationSource, MigrationStage, Progress,
    orchestrator::{
        DiskSpace, SystemSpace, TargetKind, cleanup_stale_staging, prepare_isolated_sqlite_copy,
        run_seamless_upgrade,
    },
    verify_only,
};
use tokio::sync::{Mutex, watch};
use uuid::Uuid;

type Pg = <sqlx::Postgres as sqlx::Database>::Connection;
type Result<T> = std::result::Result<T, Error>;
// SHA-256("stravia:ce:sqlite-to-pg18:v2") 前 8 字节按大端有符号数解释。
const LOCK: i64 = i64::from_be_bytes(0xfdee_2353_6ff6_fdfdu64.to_be_bytes());
const STATE: &str = "pg-state.json";
pub(super) const V2_ONLY: &str = "PostgreSQL v2 detected; refusing v1 Gateway migrations. Start a v2-capable server with this database.";

fn unsupported(message: &str) -> Error {
    Error::Unsupported {
        message: message.into(),
    }
}
fn database<E>(_: E) -> Error {
    Error::Database {
        message: "Check the PostgreSQL 18 direct connection, permissions and schema".into(),
    }
}

pub(super) async fn guard_v1_gateway(
    target: &PgPoolConfig,
    purpose: super::GatewayPurpose,
) -> anyhow::Result<Pg> {
    let mut db = direct_session(target.effective_direct_url()).await?;
    let locked: bool = sqlx::query_scalar("SELECT pg_catalog.pg_try_advisory_lock_shared($1)")
        .bind(LOCK)
        .persistent(false)
        .fetch_one(&mut db)
        .await
        .map_err(database)?;
    anyhow::ensure!(
        locked,
        "SQLite migration in progress; wait for the upgrade before starting a v1 Gateway"
    );
    let (v2, v1): (bool, bool) = sqlx::query_as(
        "SELECT to_regclass('public._stravia_migrations') IS NOT NULL
         OR to_regclass('_stravia_migrations') IS NOT NULL
         OR to_regclass('public._stravia_ee_migrations') IS NOT NULL,
         to_regclass('_sqlx_migrations') IS NOT NULL",
    )
    .persistent(false)
    .fetch_one(&mut db)
    .await
    .map_err(database)?;
    anyhow::ensure!(!v2, V2_ONLY);
    if matches!(purpose, super::GatewayPurpose::RecoverAdmin) {
        anyhow::ensure!(
            v1,
            "Admin recovery requires an existing v1 PostgreSQL database; no schema was created"
        );
    }
    Ok(db)
}

fn read_state(root: &Path) -> Result<Value> {
    let path = root.join(STATE);
    match fs::symlink_metadata(&path) {
        Err(e) if e.kind() == ErrorKind::NotFound => return Ok(json!({})),
        Err(e) => return Err(e.into()),
        Ok(meta) if !meta.is_file() => return Err(unsupported("Invalid pg-state.json file type")),
        Ok(_) => {}
    }
    serde_json::from_reader::<_, Value>(File::open(path)?)
        .ok()
        .filter(Value::is_object)
        .ok_or_else(|| unsupported("Invalid pg-state.json"))
}

pub(super) fn completed(root: &Path) -> Result<bool> {
    Ok(read_state(root)?["migration_from_sqlite"]["status"] == "completed")
}

fn publish(root: &Path, migration: Value) -> Result<()> {
    let mut state = read_state(root)?;
    state["migration_from_sqlite"] = migration;
    let temp = tempfile::NamedTempFile::new_in(root)?;
    serde_json::to_writer(&temp, &state).map_err(std::io::Error::other)?;
    temp.as_file().sync_all()?;
    temp.persist(root.join(STATE)).map_err(|e| e.error)?;
    #[cfg(unix)]
    File::open(root)?.sync_all()?;
    Ok(())
}

async fn direct_session(url: &str) -> Result<Pg> {
    // 直连启动参数必须原样到达后端；拒绝不支持或忽略 options 的事务代理。
    let nonce = Uuid::new_v4().simple().to_string();
    let opts = url
        .parse::<PgConnectOptions>()
        .map_err(database)?
        .options([("stravia.migration_session", &nonce)]);
    let mut db = Pg::connect_with(&opts).await.map_err(database)?;
    let direct: Option<String> =
        sqlx::query_scalar("SELECT current_setting('stravia.migration_session', true)")
            .persistent(false)
            .fetch_one(&mut db)
            .await
            .map_err(database)?;
    if direct.as_ref() != Some(&nonce) {
        return Err(unsupported(
            "Set database.direct_url to a direct PostgreSQL 18 connection, not a transaction pool",
        ));
    }
    Ok(db)
}

async fn lock(url: &str) -> Result<Pg> {
    let mut db = direct_session(url).await?;
    sqlx::query("SELECT pg_catalog.pg_advisory_lock($1)")
        .persistent(false)
        .bind(LOCK)
        .execute(&mut db)
        .await
        .map_err(database)?;
    Ok(db)
}

// 外卷只创建一份私有快照，不预留本地备份空间。命名与编排器的崩溃回收规则一致。
fn verification_staging(root: &Path) -> Result<tempfile::TempDir> {
    cleanup_stale_staging(root)?;
    let paths = DataPaths::new(root);
    let dir = paths.database_dir();
    let (_, available_bytes) = SystemSpace.available(&dir)?;
    let mut required_bytes = 256u64 << 20;
    for suffix in ["", "-wal", "-shm", "-journal"] {
        match fs::symlink_metadata(sqlite_sidecar(&paths.database(), suffix)) {
            Ok(meta) => required_bytes = required_bytes.saturating_add(meta.len()),
            Err(e) if !suffix.is_empty() && e.kind() == ErrorKind::NotFound => {}
            Err(e) => return Err(e.into()),
        }
    }
    if required_bytes > available_bytes {
        return Err(Error::DiskSpace {
            required_bytes,
            available_bytes,
            path: dir,
        });
    }
    let mut builder = tempfile::Builder::new();
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        builder.permissions(fs::Permissions::from_mode(0o700));
    }
    Ok(builder
        .prefix(&format!(".stravia-migrate-{}", Uuid::new_v4()))
        .rand_bytes(0)
        .tempdir_in(dir)?)
}

fn finish_verification(
    result: Result<stravia_v1_to_v2::MigrationReport>,
    cleanup: std::io::Result<()>,
) -> Result<()> {
    if let Err(e) = cleanup {
        if matches!(&result, Ok(report) if report.ok) {
            return Err(e.into());
        }
        tracing::warn!(kind=?e.kind(), "Failed to clean verification staging");
    }
    match result {
        Ok(report) if report.ok => Ok(()),
        Ok(_) | Err(Error::VerifyFailed { .. }) => Err(Error::TargetNotEmpty),
        Err(error) => Err(error),
    }
}

async fn under_lock(
    root: &Path,
    session: &Mutex<Pg>,
    url: &str,
    progress: &mut Progress<'_>,
    stop: &AtomicBool,
) -> Result<&'static str> {
    let done = completed(root)?;
    let mut db = session.lock().await;
    let (empty, ledger): (bool,bool) = sqlx::query_as(
        "SELECT NOT EXISTS (SELECT FROM pg_class WHERE relnamespace='public'::regnamespace),
         current_schema()='public' AND to_regclass('public._stravia_migrations') IS NOT NULL
         AND to_regclass('public.settings') IS NOT NULL AND to_regclass('public.projects') IS NOT NULL
         AND to_regclass('public._stravia_ee_migrations') IS NULL")
        .fetch_one(&mut *db).await.map_err(database)?;
    if !empty {
        if !ledger
            || !check_ce_migrations_applied(&mut db)
                .await
                .map_err(database)?
        {
            return Err(Error::TargetNotEmpty);
        }
        drop(db);
        if !done {
            // 基线在逐表导入之前提交；无共享卷时仅凭账本或若干业务行不能判定成功。
            // 在私有副本上复用全表验证，不向已有目标写入或重复导入。
            let staging = verification_staging(root)?;
            let result = async {
                let copy = prepare_isolated_sqlite_copy(root, staging.path(), progress).await?;
                verify_only(MigrationSource::Sqlite(&copy), url, progress).await
            }
            .await;
            finish_verification(result, staging.close())?;
            // 远端切流后业务数据会继续变化，已全量核验的副本不能每次拿旧快照重比。
            check_publication(session, stop).await?;
            publish(
                root,
                json!({"status":"completed", "verified_remote":true, "verified_at":chrono::Utc::now()}),
            )?;
        }
        return Ok("SQLite upgrade already completed");
    }
    if done {
        return Err(unsupported(
            "Inconsistent pg-state.json: completed migration but empty PostgreSQL target; check database configuration",
        ));
    }
    drop(db);
    let outcome = run_seamless_upgrade(
        root,
        TargetKind::External,
        &SystemSpace,
        progress,
        || async {
            session.lock().await.ping().await.map_err(database)?;
            Ok(url.to_owned())
        },
    )
    .await?;
    if !outcome.report.ok {
        return Err(unsupported("Verification failed"));
    }
    check_publication(session, stop).await?;
    publish(
        root,
        json!({
            "status":"completed", "backup_file":outcome.backup_file,
            "backup_sha256":outcome.backup_sha256, "verified_at":outcome.verified_at,
        }),
    )?;
    Ok("SQLite upgrade verified and published")
}

async fn check_publication(session: &Mutex<Pg>, stop: &AtomicBool) -> Result<()> {
    session.lock().await.ping().await.map_err(database)?;
    if stop.load(Ordering::Acquire) {
        return Err(Error::Cancelled);
    }
    Ok(())
}

fn phase(stage: MigrationStage) -> &'static str {
    use MigrationStage::*;
    match stage {
        Preflight => "upgrade_preflight",
        CopyAndBackup => "upgrade_copy_backup",
        SqliteUpgrade => "upgrade_sqlite_schema",
        PgInit => "upgrade_pg_init",
        Import => "upgrade_import",
        Verify => "upgrade_verify",
        Cutover => "upgrade_cutover",
    }
}

fn log(root: &Path, started: Instant, event: MigrationProgress) {
    tracing::info!(
        event = "sqlite_to_pg18_migration",
        stage = phase(event.stage),
        completed = event.completed,
        total = event.total,
        elapsed_ms = started.elapsed().as_millis(),
        backup_file = root
            .join("stravia.db.v1.bak")
            .is_file()
            .then_some("stravia.db.v1.bak")
    );
}

fn sidecar(error: anyhow::Error) -> Error {
    if let Some(path) = error.downcast_ref::<SocketPathTooLong>() {
        return unsupported(&path.to_string());
    }
    unsupported(
        "Check embedded PostgreSQL 18 binaries and data directory ownership (0700; container uid:gid 65532:65532)",
    )
}

async fn embedded(
    root: &Path,
    bin: &Path,
    progress: &mut Progress<'_>,
    stop: &AtomicBool,
) -> Result<&'static str> {
    let pg = PgSidecarSupervisor::new(root, bin);
    pg.binary_version().await.map_err(sidecar)?;
    let staged = stravia_pg_sidecar::stage_upgrade(&pg, stop, progress, &SystemSpace)
        .await
        .map_err(|error| match error {
            StageError::Migration(error) => error,
            StageError::Sidecar(error) => sidecar(error),
        })?;
    staged.publish_stopped(stop).await.map_err(|error| {
        if matches!(error.downcast_ref::<Error>(), Some(Error::Cancelled)) {
            Error::Cancelled
        } else if let Some(io) = error.downcast_ref::<std::io::Error>() {
            Error::Io(io.kind())
        } else {
            sidecar(error)
        }
    })?;
    Ok("Embedded SQLite upgrade verified and published")
}

async fn upgrade(
    root: &Path,
    target: &UpgradeTarget,
    mut shutdown: watch::Receiver<bool>,
    latest: &watch::Sender<MigrationProgress>,
) -> Result<&'static str> {
    let started = Instant::now();
    let initial = *latest.borrow();
    startup_progress::report(phase(initial.stage), initial.message, 0, None);
    log(root, started, initial);
    let stop = AtomicBool::new(false);
    let mut prev = initial;
    let mut progress = Progress::new(&stop, |event| {
        startup_progress::report(
            phase(event.stage),
            event.message,
            event.completed,
            event.total,
        );
        latest.send_replace(event);
        if event.stage != prev.stage
            || event.total != prev.total
            || event
                .total
                .is_some_and(|n| event.completed.abs_diff(prev.completed) >= n.div_ceil(10))
        {
            log(root, started, event);
            prev = event;
        }
    });
    let mut heartbeat = tokio::time::interval(Duration::from_secs(5));
    heartbeat.tick().await;
    let url = match target {
        UpgradeTarget::External(target) => target.effective_direct_url(),
        UpgradeTarget::Embedded(bin) => {
            let work = embedded(root, bin, &mut progress, &stop);
            tokio::pin!(work);
            loop {
                tokio::select! {
                    biased;
                    _ = shutdown.wait_for(|v| *v) => {
                        stop.store(true, Ordering::Release);
                        return work.await;
                    }
                    _ = heartbeat.tick() => log(root, started, *latest.borrow()),
                    result = &mut work => return result,
                }
            }
        }
    };
    let waiting = lock(url);
    tokio::pin!(waiting);
    let db = loop {
        tokio::select! {
            biased;
            _ = shutdown.wait_for(|v| *v) => return Err(Error::Cancelled),
            _ = heartbeat.tick() => log(root, started, initial),
            result = &mut waiting => break result?,
        }
    };
    let session = Mutex::new(db);
    let result = {
        let work = under_lock(root, &session, url, &mut progress, &stop);
        tokio::pin!(work);
        loop {
            tokio::select! {
                biased;
                _ = shutdown.wait_for(|v| *v) => {
                    stop.store(true, Ordering::Release);
                    break work.await;
                }
                _ = heartbeat.tick() => {
                    log(root, started, *latest.borrow());
                    // 只有 work 正在使用该连接时才跳过心跳；失锁后在安全点取消，禁止发布。
                    if let Ok(mut db) = session.try_lock()
                        && let Err(error) = db.ping().await {
                        drop(db);
                        stop.store(true, Ordering::Release);
                        break match work.await {
                            Err(Error::Cancelled) => Err(database(error)),
                            result => result,
                        };
                    }
                }
                result = &mut work => break result,
            }
        }
    };
    // 独立连接绝不归池；关闭会话在成功、失败、取消时均释放锁。
    finish_session(result, session.into_inner().close().await)
}

fn finish_session<T>(result: Result<T>, close: sqlx::Result<()>) -> Result<T> {
    if close.is_err() {
        tracing::warn!("Failed to close migration lock session");
    }
    result
}

// 编排器自行写部分错误的报告，但不返回路径。目录实例锁下只复用本次新增的规范报告。
fn reports(dir: &Path) -> std::io::Result<HashSet<PathBuf>> {
    match dir.symlink_metadata() {
        Err(e) if e.kind() == ErrorKind::NotFound => return Ok(HashSet::new()),
        Err(e) => return Err(e),
        Ok(meta) if !meta.is_dir() => return Err(ErrorKind::InvalidInput.into()),
        Ok(_) => {}
    }
    let mut paths = HashSet::new();
    for entry in fs::read_dir(dir)? {
        let entry = entry?;
        let name = entry.file_name();
        if let Some((date, id)) = name
            .to_str()
            .and_then(|s| s.strip_prefix("migration-v2-report-"))
            .and_then(|s| s.strip_suffix(".json"))
            .and_then(|s| s.split_once('-'))
            && date
                .bytes()
                .all(|b| b.is_ascii_digit() || matches!(b, b'T' | b'Z'))
            && Uuid::parse_str(id).is_ok()
            && entry.file_type()?.is_file()
        {
            paths.insert(entry.path());
        }
    }
    Ok(paths)
}

fn diagnostic(
    root: &Path,
    before: std::io::Result<HashSet<PathBuf>>,
    error: &Error,
) -> std::io::Result<PathBuf> {
    let dir = DataPaths::new(root).diagnostics();
    let before = before?;
    if let Some(path) = reports(&dir)?.difference(&before).next() {
        return Ok(path.clone());
    }
    match fs::create_dir(&dir) {
        Err(e) if e.kind() == ErrorKind::AlreadyExists && dir.symlink_metadata()?.is_dir() => {}
        result => result?,
    }
    let path = dir.join(format!(
        "migration-v2-report-{}-{}.json",
        chrono::Utc::now().format("%Y%m%dT%H%M%S%fZ"),
        Uuid::new_v4()
    ));
    let temp = tempfile::NamedTempFile::new_in(dir)?;
    serde_json::to_writer_pretty(&temp, &error.report())?;
    temp.as_file().sync_all()?;
    temp.persist_noclobber(&path)?;
    Ok(path)
}

pub(super) async fn run(
    root: &Path,
    target: &UpgradeTarget,
    shutdown: watch::Receiver<bool>,
) -> anyhow::Result<&'static str> {
    let (latest, _) = watch::channel(MigrationProgress {
        stage: MigrationStage::Preflight,
        completed: 0,
        total: None,
        message: match target {
            UpgradeTarget::External(_) => "Waiting for PostgreSQL migration lock",
            UpgradeTarget::Embedded(_) => "Checking embedded PostgreSQL 18",
        },
    });
    let before = reports(&DataPaths::new(root).diagnostics());
    upgrade(root, target, shutdown, &latest).await.map_err(|error| {
        let stage = phase(latest.borrow().stage);
        let report = match diagnostic(root, before, &error) {
            Ok(path) => path.display().to_string(),
            Err(e) => format!("unavailable ({:?}); check diagnostics directory permissions and space", e.kind()),
        };
        let advice = match error {
            Error::TargetNotEmpty => "TargetNotEmpty: provide a fresh empty database",
            Error::DiskSpace { .. } => "Free space on the data volume",
            Error::DirtyData { .. } => "Review the reported constraints and repair source data offline",
            _ if matches!(target, UpgradeTarget::Embedded(_)) => "Check the source and embedded PostgreSQL 18 runtime; preserve the backup for inspection",
            _ => "Check the source and direct PostgreSQL 18 connection; preserve the target for inspection",
        };
        tracing::error!(stage, report, advice, "SQLite upgrade failed");
        anyhow::anyhow!("SQLite upgrade failed at {stage}: {error}. {advice}. Report: {report}")
    })
}

#[cfg(test)]
mod tests {
    use super::super::{DatabaseConfig, external_target, read_database_config};
    use super::*;

    #[test]
    fn close_failure_does_not_reverse_publication() -> anyhow::Result<()> {
        let root = tempfile::tempdir()?;
        publish(root.path(), json!({"status":"completed"}))?;
        let result = finish_session(Ok("published"), Err(sqlx::Error::PoolClosed))?;
        assert_eq!(result, "published");
        assert!(completed(root.path())?);
        assert!(matches!(
            finish_session::<()>(Err(Error::Cancelled), Err(sqlx::Error::PoolClosed)),
            Err(Error::Cancelled)
        ));
        Ok(())
    }

    #[test]
    fn remote_errors_survive_cleanup_failure() {
        for error in [
            database(()),
            Error::Cancelled,
            Error::SourceModified,
            Error::Io(ErrorKind::PermissionDenied),
            Error::DiskSpace {
                required_bytes: 2,
                available_bytes: 1,
                path: PathBuf::new(),
            },
            Error::DirtyData {
                summary: "dirty".into(),
                report: Box::new(Error::Cancelled.report()),
            },
        ] {
            let expected = std::mem::discriminant(&error);
            let actual = finish_verification(Err(error), Err(ErrorKind::Other.into()))
                .expect_err("primary error");
            assert_eq!(std::mem::discriminant(&actual), expected);
        }
        let mut success = Error::Cancelled.report();
        success.ok = true;
        assert!(matches!(
            finish_verification(Ok(success), Err(ErrorKind::PermissionDenied.into())),
            Err(Error::Io(ErrorKind::PermissionDenied))
        ));
    }

    #[test]
    fn remote_staging_is_reclaimed_after_interruption() -> anyhow::Result<()> {
        let root = tempfile::tempdir()?;
        let paths = DataPaths::new(root.path());
        fs::create_dir(paths.database_dir())?;
        fs::write(paths.database(), b"fixture")?;
        let stale = verification_staging(root.path())?.keep();
        assert!(stale.exists());
        cleanup_stale_staging(root.path())?;
        assert!(!stale.exists());
        Ok(())
    }

    #[test]
    fn embedded_routing_preserves_non_bundled_policy() -> anyhow::Result<()> {
        let temp = tempfile::tempdir()?;
        let root = temp.path();
        let paths = DataPaths::new(root);
        fs::create_dir_all(paths.database_dir())?;
        fs::write(paths.database(), b"legacy")?;
        let sqlite = DatabaseConfig::Sqlite {};
        for database in [None, Some(&sqlite)] {
            assert!(matches!(
                super::super::upgrade_target(root, database, || Ok(Some(root.into())))?,
                Some(UpgradeTarget::Embedded(_))
            ));
        }
        assert!(
            matches!(super::super::upgrade_target(root, None, || Ok(None)), Err(error) if error.is::<super::super::MissingDatabaseConfig>())
        );
        assert!(super::super::upgrade_target(root, Some(&sqlite), || Ok(None))?.is_none());
        Ok(())
    }

    #[test]
    fn sqlite_cutover_refuses_legacy_without_a_destination() -> anyhow::Result<()> {
        let sqlite = DatabaseConfig::Sqlite {};
        assert!(external_target(&sqlite, false, false)?.is_none());
        assert!(external_target(&sqlite, true, true)?.is_none());
        let error =
            external_target(&sqlite, true, false).expect_err("must not create a blank database");
        assert!(
            error
                .to_string()
                .contains("PostgreSQL 18 url in server.toml")
        );
        Ok(())
    }

    #[test]
    fn direct_url_is_optional_and_unknown_keys_are_rejected() -> anyhow::Result<()> {
        let temp = tempfile::tempdir()?;
        let config = DataPaths::new(temp.path()).server_config();
        let base = "[database]\nbackend='postgres'\nurl='postgresql://localhost/main'\n";
        for (extra, expected) in [
            ("", "postgresql://localhost/main"),
            (
                "direct_url='postgresql://localhost/direct'",
                "postgresql://localhost/direct",
            ),
        ] {
            fs::write(&config, format!("{base}{extra}"))?;
            let database = read_database_config(&config)?.expect("database");
            assert!(external_target(&database, false, true)?.is_none());
            let target = external_target(&database, true, true)?.expect("external upgrade");
            assert_eq!(target.effective_direct_url(), expected);
        }
        for extra in ["unknown=1", "direct_url='sqlite://invalid'"] {
            fs::write(&config, format!("{base}{extra}"))?;
            let err = read_database_config(&config)
                .err()
                .expect("invalid configuration");
            assert!(!err.to_string().contains("sqlite://invalid"));
        }
        Ok(())
    }

    #[test]
    fn advisory_key_is_stable_and_distinct() -> anyhow::Result<()> {
        let digest = stravia_db::baseline::sha256_hex("stravia:ce:sqlite-to-pg18:v2");
        assert_eq!(format!("{LOCK:016x}"), &digest[..16]);
        assert_ne!(LOCK, stravia_db::baseline::CE_MIGRATION_ADVISORY_LOCK_KEY);
        assert_ne!(LOCK, 7342179085017261);
        Ok(())
    }

    #[tokio::test]
    async fn cancellation_before_connect_does_not_expose_the_target() -> anyhow::Result<()> {
        let temp = tempfile::tempdir()?;
        let (sender, receiver) = watch::channel(false);
        sender.send_replace(true);
        let error = run(
            temp.path(),
            &UpgradeTarget::External(Box::new(PgPoolConfig::server("invalid-target-marker"))),
            receiver,
        )
        .await
        .expect_err("cancelled");
        let text = error.to_string();
        assert!(text.contains("cancelled") && text.contains("migration-v2-report-"));
        assert!(!text.contains("invalid-target-marker"));
        assert!(!completed(temp.path())?);
        Ok(())
    }
}
