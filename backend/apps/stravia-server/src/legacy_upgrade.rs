//! 外接 PG 18：目录排他锁由 host 持有，跨卷副本再在直连会话上串行化。
use std::{
    fs::{self, File},
    io::ErrorKind,
    path::{Path, PathBuf},
    sync::atomic::{AtomicBool, Ordering},
    time::{Duration, Instant},
};

use serde_json::{Value, json};
use sqlx::{Connection, postgres::PgConnectOptions};
use stravia_core::{
    data_paths::{DataPaths, migration_staging},
    startup_progress,
};
use stravia_db::{PgPoolConfig, baseline::check_ce_migrations_applied};
use stravia_v1_to_v2::{
    MigrationError as Error, MigrationProgress, MigrationSource, MigrationStage, Progress,
    orchestrator::{
        SystemSpace, TargetKind, UpgradeOutcome, preflight_disk_space,
        prepare_isolated_sqlite_copy, run_seamless_upgrade,
    },
    verify_only,
};
use tokio::sync::watch;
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

pub(super) async fn guard_v1_gateway(url: &str) -> anyhow::Result<()> {
    let mut db = Pg::connect(url).await.map_err(database)?;
    let v2: bool = sqlx::query_scalar("SELECT to_regclass('public._stravia_migrations') IS NOT NULL OR to_regclass('_stravia_migrations') IS NOT NULL")
        .fetch_one(&mut db).await.map_err(database)?;
    db.close().await.map_err(database)?;
    anyhow::ensure!(!v2, V2_ONLY);
    Ok(())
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

fn publish(root: &Path, outcome: UpgradeOutcome) -> Result<()> {
    let mut state = read_state(root)?;
    state["migration_from_sqlite"] = json!({
        "status":"completed", "backup_file":outcome.backup_file,
        "backup_sha256":outcome.backup_sha256, "verified_at":outcome.verified_at,
    });
    let temp = tempfile::NamedTempFile::new_in(root)?;
    serde_json::to_writer(&temp, &state).map_err(std::io::Error::other)?;
    temp.as_file().sync_all()?;
    temp.persist(root.join(STATE)).map_err(|e| e.error)?;
    #[cfg(unix)]
    File::open(root)?.sync_all()?;
    Ok(())
}

async fn lock(url: &str) -> Result<Pg> {
    // 直连启动参数必须原样到达后端；拒绝不支持或忽略 options 的事务代理。
    let nonce = Uuid::new_v4().simple().to_string();
    let opts = url
        .parse::<PgConnectOptions>()
        .map_err(database)?
        .options([("stravia.migration_session", &nonce)]);
    let mut db = Pg::connect_with(&opts).await.map_err(database)?;
    let direct: Option<String> =
        sqlx::query_scalar("SELECT current_setting('stravia.migration_session', true)")
            .fetch_one(&mut db)
            .await
            .map_err(database)?;
    if direct.as_ref() != Some(&nonce) {
        return Err(unsupported(
            "Set database.direct_url to a direct PostgreSQL 18 connection, not a transaction pool",
        ));
    }
    sqlx::query("SELECT pg_catalog.pg_advisory_lock($1)")
        .bind(LOCK)
        .execute(&mut db)
        .await
        .map_err(database)?;
    Ok(db)
}

async fn under_lock(
    root: &Path,
    db: &mut Pg,
    url: &str,
    progress: &mut Progress<'_>,
) -> Result<&'static str> {
    let done = completed(root)?;
    let (empty, ledger): (bool,bool) = sqlx::query_as(
        "SELECT NOT EXISTS (SELECT FROM pg_class WHERE relnamespace='public'::regnamespace),
         current_schema()='public' AND to_regclass('public._stravia_migrations') IS NOT NULL
         AND to_regclass('public.settings') IS NOT NULL AND to_regclass('public.projects') IS NOT NULL
         AND to_regclass('public._stravia_ee_migrations') IS NULL")
        .fetch_one(&mut *db).await.map_err(database)?;
    if !empty {
        if !ledger || !check_ce_migrations_applied(db).await.map_err(database)? {
            return Err(Error::TargetNotEmpty);
        }
        if !done {
            // 基线在逐表导入之前提交；无共享卷时仅凭账本或若干业务行不能判定成功。
            // 在私有副本上复用全表验证，不向已有目标写入或重复导入。
            preflight_disk_space(root, TargetKind::External)?;
            let staging = migration_staging(&DataPaths::new(root).database_dir())
                .map_err(|_| unsupported("Cannot stage SQLite for verification"))?;
            let copy = prepare_isolated_sqlite_copy(root, staging.path(), progress).await?;
            let result = verify_only(MigrationSource::Sqlite(&copy), url, progress).await;
            staging.close()?;
            match result {
                Ok(report) if report.ok => {}
                Err(Error::Cancelled) => return Err(Error::Cancelled),
                _ => return Err(Error::TargetNotEmpty),
            }
        }
        return Ok("SQLite upgrade already completed");
    }
    if done {
        return Err(unsupported(
            "Inconsistent pg-state.json: completed migration but empty PostgreSQL target; check database configuration",
        ));
    }
    let outcome = run_seamless_upgrade(
        root,
        TargetKind::External,
        &SystemSpace,
        progress,
        || async { Ok(url.to_owned()) },
    )
    .await?;
    if !outcome.report.ok {
        return Err(unsupported("Verification failed"));
    }
    publish(root, outcome)?;
    Ok("SQLite upgrade verified and published")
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

fn log(started: Instant, event: MigrationProgress) {
    tracing::info!(
        event = "sqlite_to_pg18_migration",
        stage = phase(event.stage),
        completed = event.completed,
        total = event.total,
        elapsed_ms = started.elapsed().as_millis(),
        backup_file = "stravia.db.v1.bak"
    );
}

async fn upgrade(
    root: &Path,
    url: &str,
    mut shutdown: watch::Receiver<bool>,
    latest: &watch::Sender<MigrationProgress>,
) -> Result<&'static str> {
    let started = Instant::now();
    let initial = *latest.borrow();
    startup_progress::report(phase(initial.stage), initial.message, 0, None);
    log(started, initial);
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
            log(started, event);
            prev = event;
        }
    });
    let mut heartbeat = tokio::time::interval(Duration::from_secs(5));
    heartbeat.tick().await;
    let waiting = lock(url);
    tokio::pin!(waiting);
    let mut db = loop {
        tokio::select! {
            biased;
            _ = shutdown.wait_for(|v| *v) => return Err(Error::Cancelled),
            _ = heartbeat.tick() => log(started, initial),
            result = &mut waiting => break result?,
        }
    };
    let result = {
        let work = under_lock(root, &mut db, url, &mut progress);
        tokio::pin!(work);
        loop {
            tokio::select! {
                biased;
                _ = shutdown.wait_for(|v| *v) => {
                    stop.store(true, Ordering::Release);
                    break work.await;
                }
                _ = heartbeat.tick() => log(started, *latest.borrow()),
                result = &mut work => break result,
            }
        }
    };
    // 独立连接绝不归池；关闭会话在成功、失败、取消时均释放锁。
    if db.close().await.is_err() {
        tracing::warn!("Failed to close migration lock session");
        result?;
        return Err(database(()));
    }
    result
}

fn diagnostic(root: &Path, stage: &str, error: &Error) -> std::io::Result<PathBuf> {
    let dir = DataPaths::new(root).diagnostics();
    match fs::create_dir(&dir) {
        Err(e) if e.kind() == ErrorKind::AlreadyExists && dir.symlink_metadata()?.is_dir() => {}
        result => result?,
    }
    let path = dir.join(format!(
        "migration-v2-report-{}-{}.json",
        chrono::Utc::now().timestamp_millis(),
        Uuid::new_v4()
    ));
    let temp = tempfile::NamedTempFile::new_in(dir)?;
    serde_json::to_writer_pretty(&temp, &json!({"stage":stage,"report":error.report()}))?;
    temp.as_file().sync_all()?;
    temp.persist_noclobber(&path)?;
    Ok(path)
}

pub(super) async fn run(
    root: &Path,
    target: &PgPoolConfig,
    shutdown: watch::Receiver<bool>,
) -> anyhow::Result<&'static str> {
    let (latest, _) = watch::channel(MigrationProgress {
        stage: MigrationStage::Preflight,
        completed: 0,
        total: None,
        message: "Waiting for PostgreSQL migration lock",
    });
    upgrade(root, target.effective_direct_url(), shutdown, &latest).await.map_err(|error| {
        let stage = phase(latest.borrow().stage);
        let report = match diagnostic(root, stage, &error) {
            Ok(path) => path.display().to_string(),
            Err(e) => format!("unavailable ({:?}); check diagnostics directory permissions and space", e.kind()),
        };
        let advice = match error {
            Error::TargetNotEmpty => "TargetNotEmpty: provide a fresh empty database",
            Error::DiskSpace { .. } => "Free space on the data volume",
            Error::DirtyData { .. } => "Review the reported constraints and repair source data offline",
            _ => "Check the source and direct PostgreSQL 18 connection; use a fresh target if import was interrupted",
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
            &PgPoolConfig::server("invalid-target-marker"),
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
