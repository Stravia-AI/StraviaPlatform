//! 宿主先持有数据目录实例锁、停止写者及旧 sidecar；在专用启动任务中调用。
//! 只在私有副本上打开 SQLite。PG 暂存集群的关闭、发布和完成标记归宿主所有。
use crate::{
    MigrationError as Error, MigrationReport, MigrationSource, MigrationStage::*, Progress,
    migrate_and_verify, source,
};
use chrono::{DateTime, TimeDelta, Utc};
use sha2::{Digest, Sha256};
use sqlx::{SqlitePool, sqlite::SqliteConnectOptions};
use std::{
    collections::BTreeMap,
    fs::{self, File, Metadata},
    io::{ErrorKind, Read, Write},
    path::{Path, PathBuf},
    time::SystemTime,
};
use stravia_core::{
    data_paths::{DataPaths, migration_staging, sqlite_sidecar},
    migrations, startup_progress,
};
use uuid::Uuid;

type Result<T> = std::result::Result<T, Error>;
const BACKUP: &str = "stravia.db.v1.bak";
const TEMP: &str = ".stravia.db.v1.bak.tmp.";
const STAGING: &str = ".stravia-migrate-";
const SIDECARS: [&str; 4] = ["", "-wal", "-shm", "-journal"];

fn unsupported(message: &str) -> Error {
    Error::Unsupported {
        message: message.into(),
    }
}
fn inspect(path: &Path, directory: bool) -> Result<Option<Metadata>> {
    match fs::symlink_metadata(path) {
        Ok(meta) if directory && meta.is_dir() || !directory && meta.is_file() => Ok(Some(meta)),
        Ok(_) => Err(unsupported(
            "Unexpected file type or symbolic link in migration layout",
        )),
        Err(e) if e.kind() == ErrorKind::NotFound => Ok(None),
        Err(e) => Err(e.into()),
    }
}
fn database(root: &Path) -> Result<PathBuf> {
    inspect(root, true)?;
    let paths = DataPaths::new(root);
    inspect(&paths.database_dir(), true)?;
    Ok(paths.database())
}
/// 孤立 WAL/热日志也必须阻止首次设置；实际升级会因主文件缺失而拒绝。
pub fn detect_legacy_sqlite(data_dir: &Path, pg_state_completed: bool) -> Result<bool> {
    if pg_state_completed {
        return Ok(false);
    }
    let db = database(data_dir)?;
    let mut found = false;
    for suffix in ["", "-wal", "-journal"] {
        found |= inspect(&sqlite_sidecar(&db, suffix), false)?.is_some();
    }
    Ok(found)
}

#[derive(Clone, Copy)]
pub enum TargetKind {
    Embedded,
    External,
}
/// 查询已有目录所在挂载点及其剩余字节数。外部 PG 的可用空间由运维确认。
pub trait DiskSpace {
    fn available(&self, directory: &Path) -> Result<(PathBuf, u64)>;
}
pub struct SystemSpace;
impl DiskSpace for SystemSpace {
    fn available(&self, directory: &Path) -> Result<(PathBuf, u64)> {
        let path = directory.canonicalize()?;
        let disks =
            sysinfo::Disks::new_with_refreshed_list().map_err(|_| Error::Io(ErrorKind::Other))?;
        disks
            .iter()
            .filter_map(|disk| {
                let mount = disk.mount_point();
                #[cfg(windows)]
                let mount = mount.canonicalize().ok()?;
                path.starts_with(mount.as_os_str())
                    .then(|| (mount.to_path_buf(), disk.available_space()))
            })
            .max_by_key(|(mount, _)| mount.components().count())
            .ok_or_else(|| unsupported("Cannot determine available disk space"))
    }
}
pub fn preflight_disk_space(root: &Path, target: TargetKind) -> Result<()> {
    preflight_with_space(root, target, &SystemSpace)
}
fn preflight_with_space(root: &Path, target: TargetKind, space: &dyn DiskSpace) -> Result<()> {
    let db = database(root)?;
    let mut bytes = inspect(&db, false)?
        .ok_or_else(|| unsupported("Missing SQLite database"))?
        .len();
    for suffix in ["-wal", "-journal"] {
        if let Some(meta) = inspect(&sqlite_sidecar(&db, suffix), false)? {
            bytes = bytes.saturating_add(meta.len());
        }
    }
    let mut allocations = vec![
        (DataPaths::new(root).database_dir(), bytes),
        (root.to_owned(), bytes),
    ];
    if matches!(target, TargetKind::Embedded) {
        let pg = root.join("pg-data");
        let dir = if inspect(&pg, true)?.is_some() {
            pg
        } else {
            root.to_owned()
        };
        allocations.push((dir, bytes.saturating_add(bytes.div_ceil(2))));
    }
    let mut mounts = BTreeMap::new();
    for (path, size) in allocations {
        let (mount, free) = space.available(&path)?;
        let (required, available, _) = mounts.entry(mount).or_insert((0u64, free, path));
        *required = required.saturating_add(size);
        *available = (*available).min(free);
    }
    let buffer = if mounts.len() == 1 {
        256 << 20
    } else {
        128 << 20
    };
    for (size, available_bytes, path) in mounts.into_values() {
        let required_bytes = size.saturating_add(buffer);
        if available_bytes < required_bytes {
            return Err(Error::DiskSpace {
                required_bytes,
                available_bytes,
                path,
            });
        }
    }
    Ok(())
}

fn managed(name: &str, prefix: &str) -> bool {
    name.strip_prefix(prefix)
        .is_some_and(|id| Uuid::parse_str(id).is_ok_and(|uuid| uuid.hyphenated().to_string() == id))
}
/// 仅在取得排他实例锁并确认没有存活的 PG 暂存实例后调用。
pub fn cleanup_stale_staging(root: &Path) -> Result<()> {
    inspect(root, true)?;
    for (dir, prefixes, files) in [
        (DataPaths::new(root).database_dir(), &[STAGING][..], false),
        (root.to_owned(), &[TEMP][..], true),
        (
            root.join("pg-data"),
            &[".18.init.", ".18.migrating."][..],
            false,
        ),
    ] {
        if inspect(&dir, true)?.is_none() {
            continue;
        }
        for item in fs::read_dir(dir)? {
            let item = item?;
            let name = item.file_name();
            let Some(name) = name.to_str() else { continue };
            if !prefixes.iter().any(|p| managed(name, p)) {
                continue;
            }
            let ty = item.file_type()?;
            if files && ty.is_file() {
                fs::remove_file(item.path())?;
            } else if !files && ty.is_dir() {
                fs::remove_dir_all(item.path())?;
            }
        }
    }
    Ok(())
}

#[derive(PartialEq)]
struct Snapshot(Vec<Option<(u64, SystemTime)>>);
impl Snapshot {
    fn read(db: &Path) -> Result<Self> {
        let mut files = Vec::new();
        for suffix in SIDECARS {
            files.push(match inspect(&sqlite_sidecar(db, suffix), false)? {
                Some(meta) => Some((meta.len(), meta.modified()?)),
                None => None,
            });
        }
        Ok(Self(files))
    }
    fn check(&self, db: &Path) -> Result<()> {
        if *self != Self::read(db)? {
            return Err(Error::SourceModified);
        }
        Ok(())
    }
}

fn copy_synced(
    source: &Path,
    output: &mut File,
    done: &mut u64,
    total: u64,
    progress: &mut Progress<'_>,
) -> Result<()> {
    let mut input = File::open(source)?;
    let mut buffer = vec![0; 256 * 1024];
    loop {
        progress.check()?;
        let count = input.read(&mut buffer)?;
        if count == 0 {
            break;
        }
        output.write_all(&buffer[..count])?;
        *done = done.saturating_add(count as u64);
        progress.emit(CopyAndBackup, *done, Some(total), "Copying SQLite data")?;
    }
    output.sync_all()?;
    Ok(())
}
fn private_file(path: &Path) -> Result<File> {
    let mut options = File::options();
    options.create_new(true).write(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
    }
    Ok(options.open(path)?)
}

/// staging_dir 必须是宿主刚创建的空目录；返回的副本仅在其生命周期内有效。
pub async fn prepare_isolated_sqlite_copy(
    root: &Path,
    staging_dir: &Path,
    progress: &mut Progress<'_>,
) -> Result<PathBuf> {
    let db = database(root)?;
    let before = Snapshot::read(&db)?;
    if before.0[0].is_none() {
        return Err(unsupported("Missing SQLite database"));
    }
    inspect(staging_dir, true)?;
    if fs::read_dir(staging_dir)?.next().transpose()?.is_some() {
        return Err(unsupported("SQLite staging directory must be empty"));
    }
    let private =
        migration_staging(staging_dir).map_err(|_| Error::Io(ErrorKind::PermissionDenied))?;
    let copy = private.path().join(
        db.file_name()
            .ok_or_else(|| unsupported("Missing database filename"))?,
    );
    let total = before
        .0
        .iter()
        .flatten()
        .map(|(len, _)| *len)
        .fold(0u64, u64::saturating_add);
    progress.emit(CopyAndBackup, 0, Some(total), "Copying SQLite data")?;
    let mut done = 0;
    for (suffix, stamp) in SIDECARS.iter().zip(&before.0) {
        if stamp.is_some() {
            let source = sqlite_sidecar(&db, suffix);
            inspect(&source, false)?.ok_or(Error::SourceModified)?;
            let mut file = private_file(&sqlite_sidecar(&copy, suffix))?;
            copy_synced(&source, &mut file, &mut done, total, progress)?;
        }
    }
    before.check(&db)?;
    progress.emit(SqliteUpgrade, 0, None, "Preparing SQLite snapshot")?;
    let pool = SqlitePool::connect_with(SqliteConnectOptions::new().filename(&copy))
        .await
        .map_err(|_| unsupported("Cannot open SQLite snapshot"))?;
    let result = upgrade_copy(&pool, progress).await;
    pool.close().await;
    result?;
    for suffix in ["-wal", "-journal"] {
        if inspect(&sqlite_sidecar(&copy, suffix), false)?.is_some_and(|m| m.len() != 0) {
            return Err(unsupported("SQLite checkpoint incomplete"));
        }
    }
    drop(private.keep());
    Ok(copy)
}
async fn upgrade_copy(pool: &SqlitePool, progress: &mut Progress<'_>) -> Result<()> {
    // 不允许把空文件或未知来源的数据库初始化为一个看似成功的空 v1 实例。
    let version: Option<i64> = sqlx::query_scalar("SELECT max(version) FROM _sqlx_migrations")
        .fetch_one(pool)
        .await
        .map_err(|_| unsupported("Missing SQLite migration history"))?;
    if !matches!(version, Some(1..=source::V1_LAST)) {
        return Err(unsupported("Unsupported SQLite migration history"));
    }
    let baseline = source::sqlite_baseline();
    let (sender, mut receiver) = tokio::sync::mpsc::unbounded_channel();
    let migration = startup_progress::observe_startup(
        move |event| {
            // 观察者不跨任务；关闭只会发生在整个升级被放弃时。
            let _ = sender.send(event);
        },
        migrations::run_sqlite_migrator(pool, &baseline, None),
    );
    tokio::pin!(migration);
    loop {
        tokio::select! {
            Some(event)=receiver.recv()=>progress.emit(SqliteUpgrade,event.completed,event.total,event.label)?,
            result=&mut migration=>{
                result.map_err(|_|unsupported("Incompatible SQLite history or failed upgrade to 0112"))?;
                break;
            }
        }
    }
    progress.check()?;
    let (busy, _, _): (i64, i64, i64) = sqlx::query_as("PRAGMA wal_checkpoint(TRUNCATE)")
        .fetch_one(pool)
        .await
        .map_err(|_| Error::Database {
            message: "SQLite checkpoint failed".into(),
        })?;
    if busy != 0 {
        return Err(unsupported("SQLite checkpoint busy"));
    }
    Ok(())
}

fn digest(path: &Path, progress: &mut Progress<'_>) -> Result<String> {
    let mut file = File::open(path)?;
    let mut sha = Sha256::new();
    let mut buf = vec![0; 256 * 1024];
    loop {
        progress.check()?;
        let n = file.read(&mut buf)?;
        if n == 0 {
            break;
        }
        sha.update(&buf[..n]);
    }
    Ok(hex::encode(sha.finalize()))
}
/// 归档原始主文件，不覆盖既有不同内容的备份；恢复 WAL 仍需保留原始旁文件。
pub fn archive_backup(
    root: &Path,
    source_db_path: &Path,
    progress: &mut Progress<'_>,
) -> Result<String> {
    if database(root)?.as_os_str() != source_db_path.as_os_str() {
        return Err(unsupported("Invalid backup source"));
    }
    let file = root.join(BACKUP);
    let size = inspect(source_db_path, false)?
        .ok_or(Error::SourceModified)?
        .len();
    let before = Snapshot::read(source_db_path)?;
    progress.emit(
        CopyAndBackup,
        0,
        Some(size),
        "Archiving original SQLite file",
    )?;
    let expected = digest(source_db_path, progress)?;
    if inspect(&file, false)?.is_some() {
        if digest(&file, progress)? != expected {
            return Err(unsupported("Existing backup differs from SQLite source"));
        }
        before.check(source_db_path)?;
        progress.emit(CopyAndBackup, size, Some(size), "Backup verified")?;
        return Ok(expected);
    }
    let mut temp = tempfile::Builder::new()
        .prefix(&format!("{TEMP}{}", Uuid::new_v4()))
        .rand_bytes(0)
        .tempfile_in(root)?;
    copy_synced(source_db_path, temp.as_file_mut(), &mut 0, size, progress)?;
    if digest(temp.path(), progress)? != expected {
        return Err(Error::SourceModified);
    }
    before.check(source_db_path)?;
    temp.persist_noclobber(file)
        .map_err(|e| Error::from(e.error))?;
    #[cfg(unix)]
    File::open(root)?.sync_all()?;
    Ok(expected)
}

#[derive(Debug, serde::Serialize)]
pub struct BackupNotice {
    pub backup_file: &'static str,
    pub size_bytes: u64,
}
pub fn backup_retention_notice(
    root: &Path,
    verified_at: DateTime<Utc>,
    now: DateTime<Utc>,
) -> Result<Option<BackupNotice>> {
    if now - verified_at < TimeDelta::days(14) {
        return Ok(None);
    }
    inspect(root, true)?;
    Ok(
        inspect(&root.join(BACKUP), false)?.map(|meta| BackupNotice {
            backup_file: BACKUP,
            size_bytes: meta.len(),
        }),
    )
}
pub fn delete_backup_confirmed(root: &Path, expected_file: &str) -> Result<()> {
    if expected_file != BACKUP {
        return Err(unsupported("Invalid backup filename"));
    }
    inspect(root, true)?;
    let file = root.join(BACKUP);
    inspect(&file, false)?.ok_or(Error::Io(ErrorKind::NotFound))?;
    fs::remove_file(file)?;
    Ok(())
}

#[derive(Debug, serde::Serialize)]
pub struct UpgradeOutcome {
    pub backup_file: &'static str,
    pub backup_sha256: String,
    pub verified_at: DateTime<Utc>,
    pub report: MigrationReport,
}
fn diagnostics(root: &Path, error: &Error) -> Result<()> {
    let dir = DataPaths::new(root).diagnostics();
    if inspect(&dir, true)?.is_none() {
        fs::create_dir(&dir)?;
    }
    let file = private_file(&dir.join(format!(
        "migration-v2-report-{}.json",
        Utc::now().format("%Y%m%dT%H%M%S%fZ")
    )))?;
    serde_json::to_writer_pretty(&file, &error.report())
        .map_err(|e| Error::Io(e.io_error_kind().unwrap_or(ErrorKind::Other)))?;
    file.sync_all()?;
    Ok(())
}

/// 调用方须先探测旧库、取得实例锁。仅在副本与归档就绪后调用 init_target。
/// 失败的 PG 目标可能已逐表提交，不可发布或继续写入；重试必须提供全新空库。
pub async fn run_seamless_upgrade<F: Future<Output = Result<String>>>(
    root: &Path,
    kind: TargetKind,
    space: &(dyn DiskSpace + Sync),
    progress: &mut Progress<'_>,
    init_target: impl FnOnce() -> F,
) -> Result<UpgradeOutcome> {
    progress.emit(Preflight, 0, None, "Checking migration requirements")?;
    cleanup_stale_staging(root)?;
    preflight_with_space(root, kind, space)?;
    let db = database(root)?;
    let before = Snapshot::read(&db)?;
    let mut builder = tempfile::Builder::new();
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        builder.permissions(fs::Permissions::from_mode(0o700));
    }
    let staging = builder
        .prefix(&format!("{STAGING}{}", Uuid::new_v4()))
        .rand_bytes(0)
        .tempdir_in(DataPaths::new(root).database_dir())?;
    let result = async {
        let copy = prepare_isolated_sqlite_copy(root, staging.path(), progress).await?;
        before.check(&db)?;
        let backup_sha256 = archive_backup(root, &db, progress)?;
        progress.emit(PgInit, 0, None, "Preparing PostgreSQL 18")?;
        let target = init_target().await?;
        let report = migrate_and_verify(MigrationSource::Sqlite(&copy), &target, progress).await?;
        before.check(&db)?;
        progress.emit(Cutover, 0, None, "Ready for cutover")?;
        Ok(UpgradeOutcome {
            backup_file: BACKUP,
            backup_sha256,
            verified_at: Utc::now(),
            report,
        })
    }
    .await;
    staging.close()?;
    if let Err(error) = &result
        && !matches!(error, Error::Cancelled)
    {
        diagnostics(root, error)?;
    }
    result
}
