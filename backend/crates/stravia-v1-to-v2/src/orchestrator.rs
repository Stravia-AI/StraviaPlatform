//! 宿主先持有数据目录实例锁、停止写者及旧 sidecar；在专用启动任务中调用。
//! 只在私有副本上打开 SQLite。PG 暂存集群的关闭、发布和完成标记归宿主所有。
use crate::{
    MigrationError as Error, MigrationReport, MigrationSource, MigrationStage::*, Progress,
    migrate_and_verify, source,
};
use aws_lc_rs::digest;
use chrono::{DateTime, TimeDelta, Utc};
use sqlx::{
    SqlitePool,
    sqlite::{SqliteConnectOptions, SqlitePoolOptions},
};
use std::io::{Read, Seek, Write};
use std::{
    collections::BTreeMap,
    fs::{self, File, Metadata},
    io::ErrorKind,
    path::{Path, PathBuf},
    time::SystemTime,
};
use stravia_host::{
    SqliteUpgrade,
    data_paths::{DataPaths, migration_staging, sqlite_sidecar},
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
    // 直接查询目录所在设备，避免枚举挂载点时将 tmpfs、网络卷或 bind mount 误算到根分区。
    #[cfg(unix)]
    fn available(&self, directory: &Path) -> Result<(PathBuf, u64)> {
        use std::os::unix::fs::MetadataExt;
        let dir = File::open(directory)?;
        let device = dir.metadata()?.dev();
        let stats = rustix::fs::fstatvfs(&dir).map_err(std::io::Error::from)?;
        Ok((
            device.to_string().into(),
            stats.f_bavail.saturating_mul(stats.f_frsize),
        ))
    }
    #[cfg(not(unix))]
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
    // 私有快照与分片在 database_dir，归档在 root；两者可能是不同挂载点。
    let mut allocations = vec![
        (
            DataPaths::new(root).database_dir(),
            bytes.saturating_add(bytes.div_ceil(2)),
        ),
        (root.to_owned(), bytes),
    ];
    if matches!(target, TargetKind::Embedded) {
        let pg = root.join("pg-data");
        let dir = if inspect(&pg, true)?.is_some() {
            pg
        } else {
            root.to_owned()
        };
        // 正式数据、索引和临时投影约两倍源库，另计预计 WAL。4 GiB 是 checkpoint 软目标，并非硬上限。
        let data = bytes.saturating_mul(2);
        allocations.push((dir, data.saturating_add(data.min(4 << 30))));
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

fn transfer(
    mut input: File,
    mut output: Option<File>,
    hash: bool,
    clone: bool,
    mut advance: impl FnMut(u64) -> Result<()>,
) -> Result<String> {
    let len = input.metadata()?.len();
    #[cfg(target_os = "linux")]
    let cloned = clone
        && output
            .as_ref()
            .is_some_and(|out| rustix::fs::ioctl_ficlone(out, &input).is_ok());
    #[cfg(not(target_os = "linux"))]
    let cloned = {
        let _clone = clone;
        false
    };
    if cloned && let Some(mut file) = output.take() {
        file.sync_all()?;
        if !hash {
            advance(len)?;
            return Ok(String::new());
        }
        file.rewind()?;
        input = file;
    }
    let mut digest = digest::Context::new(&digest::SHA256);
    let mut buffer = vec![0; 4 << 20];
    let mut done = 0;
    loop {
        let n = input.read(&mut buffer)?;
        if n == 0 {
            break;
        }
        if let Some(out) = &mut output {
            out.write_all(&buffer[..n])?;
        }
        if hash {
            digest.update(&buffer[..n]);
        }
        done += n as u64;
        if done < len {
            advance(done)?;
        }
    }
    if done != len {
        return Err(Error::SourceModified);
    }
    if let Some(out) = output {
        out.sync_all()?;
    }
    advance(done)?;
    Ok(hex::encode(digest.finish()))
}

async fn copy_file(
    input: File,
    output: Option<File>,
    hash: bool,
    offset: u64,
    total: u64,
    message: &'static str,
    progress: &mut Progress<'_>,
) -> Result<String> {
    progress.check()?;
    let (tx, mut rx) = tokio::sync::mpsc::channel(1);
    let job = tokio::task::spawn_blocking(move || {
        transfer(input, output, hash, true, |n| {
            tx.blocking_send(n).map_err(|_| Error::Cancelled)
        })
    });
    while let Some(n) = rx.recv().await {
        if progress
            .emit(CopyAndBackup, offset + n, Some(total), message)
            .is_err()
        {
            rx.close();
            break;
        }
    }
    let result = job
        .await
        .map_err(|_| unsupported("SQLite copy worker failed"))?;
    progress.check()?;
    result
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
    sqlite: &dyn SqliteUpgrade,
    root: &Path,
    staging_dir: &Path,
    progress: &mut Progress<'_>,
) -> Result<PathBuf> {
    let copy = recover_copy(root, staging_dir, progress).await?;
    upgrade_copy(sqlite, &copy, progress).await?;
    Ok(copy)
}

async fn recover_copy(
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
    let private = migration_staging(staging_dir).map_err(|error| {
        Error::Io(
            error
                .downcast_ref::<std::io::Error>()
                .map_or(ErrorKind::PermissionDenied, std::io::Error::kind),
        )
    })?;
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
        if let Some((len, _)) = stamp {
            let source = sqlite_sidecar(&db, suffix);
            inspect(&source, false)?.ok_or(Error::SourceModified)?;
            let file = private_file(&sqlite_sidecar(&copy, suffix))?;
            copy_file(
                File::open(source)?,
                Some(file),
                false,
                done,
                total,
                "Copying SQLite data",
                progress,
            )
            .await?;
            done += len;
        }
    }
    before.check(&db)?;
    // 首次读 schema 让 SQLite 自行回滚热日志；归档前只恢复已提交事务，不运行升级钩子。
    let pool = open_copy(&copy).await?;
    let result = validate_source(&pool).await;
    close_snapshot(pool, &copy, result).await?;
    before.check(&db)?;
    drop(private.keep());
    Ok(copy)
}
async fn open_copy(copy: &Path) -> Result<SqlitePool> {
    SqlitePoolOptions::new()
        .max_connections(1)
        .connect_with(SqliteConnectOptions::new().filename(copy))
        .await
        .map_err(|_| unsupported("Cannot open SQLite snapshot"))
}
async fn close_snapshot(pool: SqlitePool, copy: &Path, result: Result<()>) -> Result<()> {
    let result = match result {
        Ok(()) => checkpoint(&pool).await,
        Err(e) => Err(e),
    };
    pool.close().await;
    result?;
    for suffix in ["-wal", "-journal"] {
        if inspect(&sqlite_sidecar(copy, suffix), false)?.is_some_and(|m| m.len() != 0) {
            return Err(unsupported("SQLite checkpoint incomplete"));
        }
    }
    Ok(())
}
async fn validate_source(pool: &SqlitePool) -> Result<()> {
    if sqlx::query_scalar::<_, bool>(source::SQLITE_EE)
        .fetch_one(pool)
        .await
        .map_err(|_| unsupported("Cannot inspect SQLite schema"))?
    {
        return Err(unsupported(source::EE_SOURCE));
    }
    // 不允许把空文件或未知来源的数据库初始化为一个看似成功的空 v1 实例。
    let version: Option<i64> = sqlx::query_scalar("SELECT max(version) FROM _sqlx_migrations")
        .fetch_one(pool)
        .await
        .map_err(|_| unsupported("Missing SQLite migration history"))?;
    if !matches!(version, Some(1..=source::V1_LAST)) {
        return Err(unsupported("Unsupported SQLite migration history"));
    }
    Ok(())
}
async fn upgrade_copy(
    sqlite: &dyn SqliteUpgrade,
    copy: &Path,
    progress: &mut Progress<'_>,
) -> Result<()> {
    progress.emit(SqliteUpgrade, 0, None, "Preparing SQLite snapshot")?;
    let pool = open_copy(copy).await?;
    let result = migrate_copy(sqlite, &pool, progress).await;
    close_snapshot(pool, copy, result).await
}
async fn migrate_copy(
    sqlite: &dyn SqliteUpgrade,
    pool: &SqlitePool,
    progress: &mut Progress<'_>,
) -> Result<()> {
    let baseline = source::sqlite_baseline();
    let (sender, mut receiver) = tokio::sync::mpsc::unbounded_channel();
    let migration = sqlite.migrate_copy(pool, &baseline, sender);
    tokio::pin!(migration);
    loop {
        tokio::select! {
            Some((completed, total, label))=receiver.recv()=>progress.emit(SqliteUpgrade,completed,total,label)?,
            result=&mut migration=>{
                result.map_err(|error| {
                    // SQLite 消息可能包含触发器文本或行数据，只记录数值错误码。
                    if let Some(code) = error.downcast_ref::<sqlx::Error>()
                        .and_then(sqlx::Error::as_database_error)
                        .and_then(|db| db.code())
                        .and_then(|code| code.parse::<i32>().ok())
                    {
                        tracing::warn!(sqlite_code = code, "SQLite snapshot upgrade failed");
                    }
                    unsupported("Incompatible SQLite history or failed upgrade to 0112")
                })?;
                break;
            }
        }
    }
    progress.check()
}
async fn checkpoint(pool: &SqlitePool) -> Result<()> {
    let (busy, _, _): (i64, i64, i64) = sqlx::query_as("PRAGMA wal_checkpoint(TRUNCATE)")
        .fetch_one(pool)
        .await
        .map_err(|_| Error::database("SQLite checkpoint failed"))?;
    if busy != 0 {
        return Err(unsupported("SQLite checkpoint busy"));
    }
    Ok(())
}

fn staging(root: &Path) -> Result<tempfile::TempDir> {
    let mut builder = tempfile::Builder::new();
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        builder.permissions(fs::Permissions::from_mode(0o700));
    }
    Ok(builder
        .prefix(&format!("{STAGING}{}", Uuid::new_v4()))
        .rand_bytes(0)
        .tempdir_in(DataPaths::new(root).database_dir())?)
}

/// 独立归档入口。只在私有副本恢复热日志和 WAL；备份为补迁移前的自包含单文件。
pub async fn archive_backup(
    root: &Path,
    source_db_path: &Path,
    progress: &mut Progress<'_>,
) -> Result<String> {
    if database(root)?.as_os_str() != source_db_path.as_os_str() {
        return Err(unsupported("Invalid backup source"));
    }
    let staging = staging(root)?;
    let result = recover_and_archive(root, staging.path(), progress)
        .await
        .map(|(_, sha)| sha);
    finish(result, staging.close())
}

async fn recover_and_archive(
    root: &Path,
    staging: &Path,
    progress: &mut Progress<'_>,
) -> Result<(PathBuf, String)> {
    const ARCHIVE: &str = "Archiving original SQLite file";
    let db = database(root)?;
    let before = Snapshot::read(&db)?;
    let copy = recover_copy(root, staging, progress).await?;
    before.check(&db)?;
    let file = root.join(BACKUP);
    let source = File::open(&copy)?;
    let size = source.metadata()?.len();
    let existing = inspect(&file, false)?;
    let total = if existing.is_some() {
        size.saturating_mul(2)
    } else {
        size
    };
    progress.emit(CopyAndBackup, 0, Some(total), ARCHIVE)?;
    let (hash, temp) = if let Some(meta) = existing {
        if meta.len() != size {
            return Err(unsupported("Existing backup differs from SQLite source"));
        }
        let expected = copy_file(source, None, true, 0, total, ARCHIVE, progress).await?;
        let actual = copy_file(
            File::open(&file)?,
            None,
            true,
            size,
            total,
            ARCHIVE,
            progress,
        )
        .await?;
        if expected != actual {
            return Err(unsupported("Existing backup differs from SQLite source"));
        }
        (actual, None)
    } else {
        let (handle, path) = tempfile::Builder::new()
            .prefix(&format!("{TEMP}{}", Uuid::new_v4()))
            .rand_bytes(0)
            .tempfile_in(root)?
            .into_parts();
        (
            copy_file(source, Some(handle), true, 0, total, ARCHIVE, progress).await?,
            Some(path),
        )
    };
    before.check(&db)?;
    if let Some(temp) = temp {
        temp.persist_noclobber(file)
            .map_err(|e| Error::from(e.error))?;
        #[cfg(unix)]
        File::open(root)?.sync_all()?;
    }
    Ok((copy, hash))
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
fn finish<T>(primary: Result<T>, cleanup: std::io::Result<()>) -> Result<T> {
    if let Err(error) = cleanup {
        if primary.is_ok() {
            return Err(error.into());
        }
        tracing::warn!(kind = ?error.kind(), "Migration staging cleanup failed");
    }
    primary
}
fn diagnostics(root: &Path, error: &Error, progress: &Progress<'_>) -> Result<()> {
    let dir = DataPaths::new(root).diagnostics();
    match fs::create_dir(&dir) {
        Ok(()) => {}
        Err(error) if error.kind() == ErrorKind::AlreadyExists => {
            inspect(&dir, true)?.ok_or(Error::Io(ErrorKind::NotFound))?;
        }
        Err(error) => return Err(error.into()),
    }
    let file = private_file(&dir.join(format!(
        "migration-v2-report-{}-{}.json",
        Utc::now().format("%Y%m%dT%H%M%S%fZ"),
        Uuid::new_v4()
    )))?;
    let report = error.diagnostic(progress.last.map(|(_, e)| e), progress.started.elapsed());
    serde_json::to_writer_pretty(&file, &report)
        .map_err(|e| Error::Io(e.io_error_kind().unwrap_or(ErrorKind::Other)))?;
    file.sync_all()?;
    Ok(())
}

/// 调用方须先探测旧库、取得实例锁。仅在副本与归档就绪后调用 init_target。
/// 失败的 PG 目标可能已逐表提交，不可发布或继续写入；重试必须提供全新空库。
pub async fn run_seamless_upgrade<F: Future<Output = Result<String>>>(
    root: &Path,
    kind: TargetKind,
    sqlite: &dyn SqliteUpgrade,
    space: &(dyn DiskSpace + Sync),
    progress: &mut Progress<'_>,
    init_target: impl FnOnce() -> F,
) -> Result<UpgradeOutcome> {
    progress.emit(Preflight, 0, None, "Checking migration requirements")?;
    cleanup_stale_staging(root)?;
    preflight_with_space(root, kind, space)?;
    let db = database(root)?;
    let before = Snapshot::read(&db)?;
    let staging = staging(root)?;
    let result = async {
        let (copy, backup_sha256) = recover_and_archive(root, staging.path(), progress).await?;
        upgrade_copy(sqlite, &copy, progress).await?;
        before.check(&db)?;
        progress.emit(PgInit, 0, None, "Preparing PostgreSQL 18")?;
        let target = init_target().await?;
        let report =
            migrate_and_verify(MigrationSource::Sqlite(&copy, sqlite), &target, progress).await?;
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
    let result = finish(result, staging.close());
    if let Err(error) = &result
        && !matches!(error, Error::Cancelled)
        && let Err(secondary) = diagnostics(root, error, progress)
    {
        tracing::warn!(%secondary, "Could not write migration diagnostics");
    }
    result
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn independent_snapshot_copies() -> Result<()> {
        for clone in [false, true] {
            let temp = tempfile::tempdir()?;
            let source = temp.path().join("original");
            fs::write(&source, b"original bytes")?;
            let backup = temp.path().join("backup");
            let out = File::options()
                .create_new(true)
                .write(true)
                .read(true)
                .open(&backup)?;
            let digest = transfer(File::open(&source)?, Some(out), true, clone, |_| Ok(()))?;
            assert_eq!(
                digest,
                hex::encode(digest::digest(&digest::SHA256, b"original bytes"))
            );
            fs::write(backup, b"changed")?;
            assert_eq!(fs::read(source)?, b"original bytes");
        }
        Ok(())
    }
    #[test]
    fn cleanup_error_preserves_primary() {
        let blocked = || Err(std::io::Error::from(ErrorKind::PermissionDenied));
        assert!(matches!(
            finish::<()>(Err(Error::Cancelled), blocked()),
            Err(Error::Cancelled)
        ));
        assert!(matches!(
            finish::<()>(Err(Error::SourceModified), blocked()),
            Err(Error::SourceModified)
        ));
        assert!(matches!(
            finish(Ok(()), blocked()),
            Err(Error::Io(ErrorKind::PermissionDenied))
        ));
    }
    #[test]
    fn concurrent_diagnostics_are_distinct() -> Result<()> {
        let root = tempfile::tempdir()?;
        std::thread::scope(|scope| {
            for _ in 0..8 {
                scope.spawn(|| {
                    diagnostics(
                        root.path(),
                        &Error::SourceModified,
                        &Progress::new(&std::sync::atomic::AtomicBool::new(false), |_| {}),
                    )
                    .expect("diagnostics")
                });
            }
        });
        let files = fs::read_dir(DataPaths::new(root.path()).diagnostics())?
            .collect::<std::io::Result<Vec<_>>>()?;
        assert_eq!(files.len(), 8);
        for file in files {
            let name = file.file_name();
            let id = name
                .to_str()
                .expect("report name")
                .trim_end_matches(".json");
            Uuid::parse_str(&id[id.len() - 36..]).expect("unique suffix");
        }
        Ok(())
    }
}
