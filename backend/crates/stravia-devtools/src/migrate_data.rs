//! 离线复制受支持的迁移前缀；目标副本由正常启动流程升级，源数据不改写。
use std::collections::BTreeSet;
use std::fs::{self, File, OpenOptions};
use std::path::{Component, Path, PathBuf};

use anyhow::{Context, Result, bail, ensure};
use sha2::{Digest, Sha256};
use sqlx::{SqliteConnection, sqlite::SqliteConnectOptions};
use stravia_core::data_paths::{DataPaths, copy_migration_file, migration_staging, sqlite_sidecar};

#[cfg(any(test, feature = "full"))]
#[derive(clap::Args)]
pub struct MigrateDataArgs {
    #[arg(long)]
    from: PathBuf,
    #[arg(long)]
    to: PathBuf,
    /// Deduplicate retained debug traces in the destination copy, then reclaim SQLite free pages.
    #[arg(long)]
    optimize_storage: bool,
    #[arg(long, requires = "source_stopped")]
    apply: bool,
    /// Confirm every host using the source is stopped.
    #[arg(long, requires = "apply")]
    source_stopped: bool,
}

/// 仅允许显式排除已知条目；排除项仍接受完整的链接和特殊文件检查。
#[derive(Clone, Copy, PartialEq, Eq)]
pub enum Exclude {
    Logs,
    WorkerState,
    WasmtimeImages,
    PluginAdmissions,
    DesktopWebview,
    DesktopPort,
}

impl Exclude {
    fn path(self) -> &'static Path {
        Path::new(match self {
            Self::Logs => "logs",
            Self::WorkerState => "worker-state",
            Self::WasmtimeImages => "cache/wasmtime-images",
            Self::PluginAdmissions => "cache/plugin-admissions",
            Self::DesktopWebview => "state/desktop-webview",
            Self::DesktopPort => "state/desktop-port.json",
        })
    }
}

/// 只读规划。应用时在锁内重新检查源和目标。
pub struct Plan<'a> {
    exclude: &'a [Exclude],
    from: PathBuf,
    to: PathBuf,
    roots: BTreeSet<PathBuf>,
    copies: Vec<(PathBuf, PathBuf)>,
    database: Option<PathBuf>,
    skipped: Vec<PathBuf>,
    config_digest: Option<[u8; 32]>,
    entries: [u8; 32],
    history: Option<[u8; 32]>,
}

/// 发布或丢弃前持有全部协调锁。丢弃时清理未发布的私有副本。
pub struct Staged {
    staging: tempfile::TempDir,
    entries: [u8; 32],
    sqlite: bool,
    to: PathBuf,
    _source_locks: Vec<File>,
    _migration_lock: Option<File>,
    _reservation: File,
}

#[cfg(any(test, feature = "full"))]
pub async fn run(args: MigrateDataArgs) -> Result<()> {
    ensure!(
        !args.apply || args.source_stopped,
        "--apply requires --source-stopped"
    );
    // 仅预览布局时不打开源数据库。
    let plan = if args.apply {
        Plan::build(&args.from, &args.to, &[]).await?
    } else {
        Plan::layout(&args.from, &args.to, &[])?
    };
    println!("{} -> {}", plan.from.display(), plan.to.display());
    for (source, target) in &plan.copies {
        println!("Copy {} -> {}", source.display(), target.display());
    }
    if let Some(db) = &plan.database {
        println!(
            "SQLite consistent snapshot {} -> db/gateway.db (integrity_check required)",
            db.display()
        );
    }
    for path in &plan.skipped {
        println!("Skip rebuildable lock/SQLite sidecar: {}", path.display());
    }
    if args.optimize_storage {
        ensure!(
            plan.database.is_some(),
            "--optimize-storage requires a local SQLite database; external databases are never modified"
        );
        println!(
            "Destination only: deduplicate retained debug traces, verify restoration, and reclaim SQLite free pages."
        );
    }
    println!("No PostgreSQL connection or S3 operation. Source data is never rewritten.");
    println!(
        "Apply may create .instance.lock and the SQLite migration lock in source roots and retains a sibling destination reservation lock; these coordination files contain no data."
    );
    if !args.apply {
        println!("Plan only. Stop all source hosts, then repeat with --apply --source-stopped.");
        return Ok(());
    }
    let mut staging = plan.stage(args.source_stopped).await?;
    if args.optimize_storage {
        let report = stravia_core::storage::maintenance::optimize_data_copy(staging.path()).await?;
        // 优化会重写诊断目录并创建实例锁；只接受符合原布局的结果。
        Plan::layout(staging.path(), &staging.to, &[])?;
        staging.entries = scan_tree(staging.path(), true)?;
        println!("{}", serde_json::to_string_pretty(&report)?);
    }
    let target = staging.publish().await?;
    println!(
        "Published {}. Original data retained; start hosts with this data root.",
        target.display()
    );
    Ok(())
}

impl Staged {
    /// 可在此处理副本；发布前须关闭所有连接和文件句柄。
    pub fn path(&self) -> &Path {
        self.staging.path()
    }

    /// 在目标保留锁内复查空目录，再通过同文件系统 rename 发布。
    pub async fn publish(mut self) -> Result<PathBuf> {
        ensure!(
            scan_tree(self.path(), true)? == self.entries,
            "staged entries changed before publication"
        );
        if self.sqlite {
            let database = self.path().join("db/gateway.db");
            check_integrity(&database).await?;
            check_source_schema(&database).await?;
        }
        publish_directory(&mut self.staging, &self.to)?;
        Ok(self.to)
    }
}

fn publish_directory(staging: &mut tempfile::TempDir, target: &Path) -> Result<()> {
    let parent = target.parent().context("target needs a parent")?;
    ensure!(
        staging.path().parent() == Some(parent),
        "staging must be a sibling of target"
    );
    target_empty(target)?;
    #[cfg(unix)]
    let directory = File::open(parent).context("open migration parent for fsync")?;
    // Unix rename 可直接替换空目录，失败时不改动原目录。Windows 不支持此操作。
    #[cfg(not(unix))]
    let restore_empty = target.try_exists()?;
    #[cfg(not(unix))]
    if restore_empty {
        fs::remove_dir(target).context("target is no longer empty")?;
    }
    if let Err(error) = fs::rename(staging.path(), target) {
        #[cfg(not(unix))]
        if restore_empty {
            fs::create_dir(target).with_context(|| {
                format!("publish failed ({error}); cannot restore empty target")
            })?;
        }
        return Err(error).context("could not atomically publish migration");
    }
    staging.disable_cleanup(true);
    #[cfg(unix)]
    directory
        .sync_all()
        .context("migration published but parent directory fsync failed")?;
    #[cfg(not(unix))]
    eprintln!("Migration published; directory fsync is not supported on this platform.");
    Ok(())
}

impl<'a> Plan<'a> {
    /// 必须由调用方确认所有源宿主已停止。锁内校验历史，并生成含 WAL 的完整性已验证快照。
    pub async fn stage(self, source_stopped: bool) -> Result<Staged> {
        ensure!(source_stopped, "source hosts must be stopped");
        // 协调文件可能由本次拿锁创建，须在创建前单独核对其存在性。
        for path in [
            self.from.join(".instance.lock"),
            DataPaths::new(&self.from).migration_lock(),
        ] {
            ensure!(
                path.try_exists()? == self.skipped.contains(&path),
                "source lock entries changed during confirmation"
            );
        }
        let source_locks = self
            .roots
            .iter()
            .map(|root| lock(root))
            .collect::<Result<_>>()?;
        let migration_lock = self
            .database
            .as_ref()
            .map(|_| lock_file(&DataPaths::new(&self.from).migration_lock()))
            .transpose()?;
        let parent = self.to.parent().context("target needs a parent")?;
        ensure!(parent.is_dir(), "target parent must already exist");
        let reservation = parent.join(format!(
            ".{}.migration.lock",
            self.to
                .file_name()
                .context("target needs a name")?
                .to_string_lossy()
        ));
        let reservation = lock_file(&reservation)?;
        let plan = Self::build(&self.from, &self.to, self.exclude).await?;
        ensure!(
            plan.from == self.from
                && plan.to == self.to
                && plan.database == self.database
                && plan.config_digest == self.config_digest
                && plan.copies == self.copies
                && plan.entries == self.entries
                && plan.history == self.history,
            "source plan changed during confirmation"
        );
        let staging = migration_staging(parent)?;
        plan.populate(staging.path()).await?;
        Ok(Staged {
            entries: scan_tree(staging.path(), true)?,
            sqlite: plan.database.is_some(),
            staging,
            to: plan.to,
            _source_locks: source_locks,
            _migration_lock: migration_lock,
            _reservation: reservation,
        })
    }

    /// 空排除列表使用 CLI 默认布局。未知条目始终拒绝。
    pub async fn build(from: &Path, to: &Path, exclude: &'a [Exclude]) -> Result<Self> {
        let mut plan = Self::layout(from, to, exclude)?;
        if let Some(database) = &plan.database {
            plan.history = Some(source_history(database).await?);
        }
        Ok(plan)
    }

    fn layout(from: &Path, to: &Path, exclude: &'a [Exclude]) -> Result<Self> {
        let from = absolute(from)?;
        let to = absolute(to)?;
        ensure!(from.is_dir(), "source must be an existing directory");
        reject_links(&from)?;
        reject_links(&to)?;
        disjoint(&from, &to)?;
        target_empty(&to)?;
        let mut plan = Self {
            exclude,
            from: from.clone(),
            to,
            roots: BTreeSet::from([from.clone()]),
            copies: Vec::new(),
            database: None,
            skipped: Vec::new(),
            config_digest: None,
            entries: [0; 32],
            history: None,
        };
        let has_any = |names: &[&str]| -> Result<bool> {
            for name in names {
                if from.join(name).try_exists()? {
                    return Ok(true);
                }
            }
            Ok(false)
        };
        // 旧布局条目只可能来自本工具无法升级的版本，直接拒绝而不是猜测映射。
        ensure!(
            !has_any(&[
                "gateway.db",
                "catalog",
                "observation-debug",
                "web-access",
                "desktop-port.json",
                "desktop-webview",
            ])?,
            "source uses a data layout from an incompatible older version; this release cannot upgrade it"
        );
        let config_path = from.join("server.toml");
        let mut sqlite = true;
        reject_links(&config_path)?;
        if config_path.is_file() {
            // Never include TOML parser errors: they may quote passwords or connection strings.
            let text = fs::read_to_string(&config_path).context("cannot read server config")?;
            plan.config_digest = Some(Sha256::digest(text.as_bytes()).into());
            let value: toml::Value = toml::from_str(&text)
                .map_err(|_| anyhow::anyhow!("invalid server TOML (contents withheld)"))?;
            let database = value
                .get("database")
                .and_then(toml::Value::as_table)
                .context("config requires a database table")?;
            ensure!(
                database.get("path").is_none(),
                "server.toml uses the removed database.path key; the source predates the current layout"
            );
            match database.get("backend").and_then(toml::Value::as_str) {
                Some("sqlite") => {}
                Some("postgres") => sqlite = false,
                _ => bail!("unsupported database backend"),
            }
            plan.add(&config_path, Path::new("server.toml"))?;
        }
        let modern = has_any(&["db", "cache", "diagnostics", "plugins", "state"])?;
        ensure!(
            modern || config_path.is_file(),
            "unrecognized source layout"
        );
        let db = from.join("db/gateway.db");
        reject_links(&db)?;
        if sqlite {
            ensure!(db.is_file(), "SQLite source is missing: {}", db.display());
            plan.database = Some(db.clone());
        } else {
            ensure!(
                !db.try_exists()? && !from.join("db").try_exists()?,
                "PostgreSQL configuration conflicts with local SQLite data"
            );
        }
        let mut allowed = BTreeSet::from(["server.toml".to_owned(), ".instance.lock".to_owned()]);
        for (name, children) in [
            (
                "db",
                vec![
                    "gateway.db",
                    "gateway.db-wal",
                    "gateway.db-shm",
                    DataPaths::MIGRATION_LOCK,
                ],
            ),
            ("cache", vec!["catalog"]),
            ("diagnostics", vec!["observation-debug"]),
            ("plugins", vec!["artifacts"]),
            (
                "state",
                vec!["desktop-port.json", "web-access", "desktop-webview"],
            ),
        ] {
            allowed.insert(name.to_owned());
            let dir = from.join(name);
            if dir.try_exists()? {
                plan.check_children(&dir, &children.iter().map(|s| s.to_string()).collect())?;
                if name != "db" {
                    for child in &children {
                        plan.add(&dir.join(child), &Path::new(name).join(child))?;
                    }
                }
            }
        }
        allowed.insert("artifacts".to_owned());
        let artifacts = from.join("artifacts");
        if artifacts.try_exists()? {
            plan.check_children(
                &artifacts,
                &BTreeSet::from(["objects".into(), "staging".into(), "locks".into()]),
            )?;
            plan.add(&artifacts.join("objects"), Path::new("artifacts/objects"))?;
            plan.add(&artifacts.join("staging"), Path::new("artifacts/staging"))?;
            if artifacts.join("locks").try_exists()? {
                plan.skipped.push(artifacts.join("locks"));
            }
        }
        if sqlite {
            let migration_lock = DataPaths::new(&from).migration_lock();
            if migration_lock.try_exists()? {
                let metadata = migration_lock.symlink_metadata()?;
                ensure!(
                    metadata.is_file() && metadata.len() == 0,
                    "invalid SQLite migration lock"
                );
                plan.skipped.push(migration_lock);
            }
            for suffix in ["-wal", "-shm"] {
                let sidecar = sqlite_sidecar(&db, suffix);
                if sidecar.try_exists()? {
                    plan.skipped.push(sidecar);
                }
            }
            ensure!(
                !sqlite_sidecar(&db, "-journal").try_exists()?,
                "rollback journal present; cleanly stop/checkpoint source before migration"
            );
        }
        plan.check_children(&from, &allowed)?;
        plan.entries = scan_tree(&from, false)?;
        if from.join(".instance.lock").try_exists()? {
            plan.skipped.push(from.join(".instance.lock"));
        }
        Ok(plan)
    }

    /// SQLite 源路径；外部数据库不生成本地快照。
    pub fn database(&self) -> Option<&Path> {
        self.database.as_deref()
    }

    /// 计划复制的源路径及其相对目标路径，不含单独生成的 SQLite 快照。
    pub fn copies(&self) -> &[(PathBuf, PathBuf)] {
        &self.copies
    }

    pub fn skipped(&self) -> &[PathBuf] {
        &self.skipped
    }

    fn check_children(&mut self, root: &Path, allowed: &BTreeSet<String>) -> Result<()> {
        let mut unknown = Vec::new();
        for entry in fs::read_dir(root)? {
            let entry = entry?;
            if allowed.contains(entry.file_name().to_string_lossy().as_ref()) {
                continue;
            }
            let path = entry.path();
            let relative = path.strip_prefix(&self.from)?;
            if self.exclude.iter().any(|entry| entry.path() == relative) {
                self.skipped.push(path);
            } else {
                unknown.push(path);
            }
        }
        ensure!(
            unknown.is_empty(),
            "unknown source entries (nothing copied): {}",
            unknown
                .iter()
                .map(|p| p.display().to_string())
                .collect::<Vec<_>>()
                .join(", ")
        );
        Ok(())
    }

    fn add(&mut self, source: &Path, target: &Path) -> Result<()> {
        if source
            .try_exists()
            .with_context(|| format!("cannot probe {}", source.display()))?
        {
            if self.exclude.iter().any(|entry| entry.path() == target) {
                self.skipped.push(source.to_owned());
                return Ok(());
            }
            ensure!(
                !self.copies.iter().any(|(_, dest)| dest == target),
                "ambiguous target mapping"
            );
            self.copies.push((source.to_owned(), target.to_owned()));
        }
        Ok(())
    }

    async fn populate(&self, target: &Path) -> Result<()> {
        for (source, relative) in &self.copies {
            copy_tree(source, &target.join(relative))?;
        }
        if let Some(database) = &self.database {
            let scratch = snapshot_scratch(target)?;
            let scratch_db = scratch.path().join("source.db");
            copy_tree(database, &scratch_db)?;
            // WAL is replayed by SQLite on the scratch copy; SHM is rebuilt, never copied.
            let wal = sqlite_sidecar(database, "-wal");
            if wal
                .try_exists()
                .with_context(|| format!("cannot probe {}", wal.display()))?
            {
                copy_tree(&wal, &sqlite_sidecar(&scratch_db, "-wal"))?;
            }
            let destination = target.join("db/gateway.db");
            private_dir(destination.parent().context("database parent missing")?)?;
            snapshot(&scratch_db, &destination).await?;
            scratch.close().context("remove SQLite scratch copy")?;
            private_file(&destination)?;
        }
        Ok(())
    }
}

fn snapshot_scratch(staging: &Path) -> Result<tempfile::TempDir> {
    migration_staging(staging.parent().context("staging needs a parent")?)
}

/// Verify source history without applying migrations or changing the source.
pub async fn check_source_schema(database: &Path) -> Result<()> {
    source_history(database).await.map(|_| ())
}

async fn source_history(database: &Path) -> Result<[u8; 32]> {
    let mut connection = SqliteConnection::connect_with(
        &SqliteConnectOptions::new()
            .filename(database)
            .read_only(true)
            .immutable(!sqlite_sidecar(database, "-wal").try_exists()?)
            .create_if_missing(false),
    )
    .await
    .context("open source SQLite database")?;
    let mut tx = connection.begin().await?;
    stravia_core::migrations::check_sqlite_source_history(&mut tx)
        .await
        .context("source SQLite migration history is not a supported prefix")?;
    let present: bool = sqlx::query_scalar(
        "SELECT EXISTS(SELECT 1 FROM sqlite_schema WHERE type='table' AND name='_sqlx_migrations')",
    )
    .fetch_one(&mut *tx)
    .await?;
    let mut digest = Sha256::new();
    digest.update([u8::from(present)]);
    if present {
        let rows: Vec<(String,)> = sqlx::query_as(
            "SELECT json_array(version, description, installed_on, success, hex(checksum), execution_time) FROM _sqlx_migrations ORDER BY version",
        ).fetch_all(&mut *tx).await?;
        for (row,) in rows {
            digest.update(row.as_bytes());
        }
    }
    tx.commit().await?;
    connection.close().await?;
    Ok(digest.finalize().into())
}

async fn snapshot(source: &Path, destination: &Path) -> Result<()> {
    let options = SqliteConnectOptions::new()
        .filename(source)
        .create_if_missing(false);
    let mut connection = SqliteConnection::connect_with(&options)
        .await
        .context("open SQLite scratch snapshot")?;
    sqlx::query("VACUUM INTO ?")
        .bind(
            destination
                .to_str()
                .context("SQLite destination must be UTF-8")?,
        )
        .execute(&mut connection)
        .await
        .context("SQLite consistent snapshot failed")?;
    connection.close().await?;
    check_integrity(destination).await
}

/// 只读验证 SQLite 副本，可在调用方修改暂存数据后再次执行。
pub async fn check_integrity(destination: &Path) -> Result<()> {
    let mut connection = SqliteConnection::connect_with(
        &SqliteConnectOptions::new()
            .filename(destination)
            .immutable(!sqlite_sidecar(destination, "-wal").try_exists()?)
            .read_only(true),
    )
    .await?;
    let rows: Vec<(String,)> = sqlx::query_as("PRAGMA integrity_check")
        .fetch_all(&mut connection)
        .await?;
    ensure!(
        rows.len() == 1 && rows[0].0 == "ok",
        "SQLite snapshot integrity_check failed"
    );
    connection.close().await?;
    Ok(())
}

fn absolute(path: &Path) -> Result<PathBuf> {
    let text = path.to_str().context("paths must be UTF-8")?;
    let expanded = PathBuf::from(shellexpand::tilde(text).as_ref());
    ensure!(
        !expanded
            .components()
            .any(|c| matches!(c, Component::ParentDir)),
        "parent traversal (..) is not allowed"
    );
    let absolute = std::path::absolute(expanded)?;
    // Reject rather than normalize parent components, avoiding symlink/.. ambiguity.
    ensure!(
        !absolute
            .components()
            .any(|c| matches!(c, Component::ParentDir)),
        "parent traversal (..) is not allowed"
    );
    reject_links(&absolute)?;
    // Canonicalize the existing ancestor to detect Windows casing/short-name aliases.
    let mut ancestor = absolute.as_path();
    let mut suffix = Vec::new();
    while !ancestor.try_exists()? {
        suffix.push(
            ancestor
                .file_name()
                .context("path has no existing ancestor")?
                .to_owned(),
        );
        ancestor = ancestor.parent().context("path has no parent")?;
    }
    let mut resolved = fs::canonicalize(ancestor)?;
    for part in suffix.into_iter().rev() {
        resolved.push(part);
    }
    Ok(resolved)
}

fn disjoint(left: &Path, right: &Path) -> Result<()> {
    ensure!(
        !left.starts_with(right) && !right.starts_with(left),
        "source and target must be distinct, non-nested roots"
    );
    Ok(())
}

fn reject_links(path: &Path) -> Result<()> {
    for ancestor in path.ancestors() {
        match fs::symlink_metadata(ancestor) {
            Ok(meta) => {
                ensure!(
                    !meta.file_type().is_symlink(),
                    "symbolic link rejected: {}",
                    ancestor.display()
                );
                #[cfg(windows)]
                {
                    use std::os::windows::fs::MetadataExt;
                    ensure!(
                        meta.file_attributes() & 0x400 == 0,
                        "reparse point rejected: {}",
                        ancestor.display()
                    );
                }
            }
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
            Err(error) => return Err(error.into()),
        }
    }
    Ok(())
}

// 对所有相对路径和类型做有序摘要，包含跳过的子树，不依赖 read_dir 顺序。
fn scan_tree(root: &Path, staged: bool) -> Result<[u8; 32]> {
    let mut digest = Sha256::new();
    let migration_lock = DataPaths::new(root).migration_lock();
    let instance_lock = root.join(".instance.lock");
    for entry in walkdir::WalkDir::new(root)
        .follow_links(false)
        .sort_by_file_name()
    {
        let entry = entry?;
        reject_links(entry.path())?;
        ensure!(
            entry.file_type().is_dir() || entry.file_type().is_file(),
            "special file rejected: {}",
            entry.path().display()
        );
        // 持锁重算会创建这两个协调文件，不属于源数据集合。
        if !staged && (entry.path() == instance_lock || entry.path() == migration_lock) {
            continue;
        }
        #[cfg(any(unix, windows))]
        if staged && entry.file_type().is_file() {
            #[cfg(unix)]
            let single_link = walkdir::os::unix::MetadataExt::nlink(&entry.metadata()?) == 1;
            #[cfg(windows)]
            let single_link = walkdir::os::windows::MetadataExt::number_of_links(
                &walkdir::metadata(entry.path())?,
            ) == Some(1);
            ensure!(single_link, "hard-linked staged file rejected");
        }
        let relative = entry
            .path()
            .strip_prefix(root)?
            .as_os_str()
            .as_encoded_bytes();
        digest.update(relative.len().to_le_bytes());
        digest.update(relative);
        digest.update([u8::from(entry.file_type().is_dir())]);
    }
    Ok(digest.finalize().into())
}

fn target_empty(target: &Path) -> Result<()> {
    reject_links(target)?;
    if target.try_exists()? {
        ensure!(
            target.is_dir() && fs::read_dir(target)?.next().is_none(),
            "target must not exist or must be empty"
        );
    }
    Ok(())
}

fn lock(root: &Path) -> Result<File> {
    lock_file(&root.join(".instance.lock"))
}
fn lock_file(path: &Path) -> Result<File> {
    reject_links(path)?;
    let mut options = OpenOptions::new();
    options.read(true).write(true).create(true).truncate(false);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
    }
    let file = options.open(path)?;
    file.try_lock()
        .context("data root or migration is already locked")?;
    Ok(file)
}

fn private_dir(path: &Path) -> Result<()> {
    if path.is_dir() {
        return Ok(());
    }
    if let Some(parent) = path.parent()
        && !parent.try_exists()?
    {
        private_dir(parent)?;
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::DirBuilderExt;
        fs::DirBuilder::new().mode(0o700).create(path)?;
    }
    #[cfg(not(unix))]
    {
        fs::create_dir(path)?;
    }
    Ok(())
}

fn private_file(path: &Path) -> Result<()> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(path, fs::Permissions::from_mode(0o600))?;
    }
    #[cfg(not(unix))]
    {
        let _ = path;
    }
    Ok(())
}

fn copy_tree(source: &Path, target: &Path) -> Result<()> {
    reject_links(source)?;
    if source.is_dir() {
        private_dir(target)?;
        for entry in fs::read_dir(source)? {
            let entry = entry?;
            copy_tree(&entry.path(), &target.join(entry.file_name()))?;
        }
    } else {
        ensure!(source.is_file(), "unsupported source file");
        private_dir(target.parent().context("copy parent missing")?)?;
        copy_migration_file(source, target)?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn args(root: &Path) -> MigrateDataArgs {
        MigrateDataArgs {
            from: root.join("old"),
            to: root.join("new"),
            optimize_storage: false,
            apply: false,
            source_stopped: false,
        }
    }

    fn modern(root: &Path) -> Result<MigrateDataArgs> {
        let args = args(root);
        fs::create_dir_all(args.from.join("db"))?;
        fs::write(args.from.join("db/gateway.db"), b"not yet a database")?;
        Ok(args)
    }

    async fn create_database(path: &Path) -> Result<()> {
        let mut connection = SqliteConnection::connect_with(
            &SqliteConnectOptions::new()
                .filename(path)
                .create_if_missing(true),
        )
        .await?;
        sqlx::query("CREATE TABLE sample (value TEXT NOT NULL)")
            .execute(&mut connection)
            .await?;
        sqlx::query(
            "CREATE TABLE _sqlx_migrations (\
             version BIGINT PRIMARY KEY, description TEXT NOT NULL, \
             installed_on TIMESTAMP NOT NULL DEFAULT CURRENT_TIMESTAMP, \
             success BOOLEAN NOT NULL, checksum BLOB NOT NULL, execution_time BIGINT NOT NULL)",
        )
        .execute(&mut connection)
        .await?;
        let baseline = sqlx::migrate!("../stravia-core/migrations/sqlite");
        let baseline = baseline.iter().next().expect("frozen baseline migration");
        sqlx::query(
            "INSERT INTO _sqlx_migrations (version, description, success, checksum, execution_time) \
             VALUES (?, 'baseline', 1, ?, 0)",
        )
        .bind(baseline.version)
        .bind(baseline.checksum.as_ref())
        .execute(&mut connection)
        .await?;
        connection.close().await?;
        Ok(())
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn optional_entry_probe_error_aborts_before_publication() -> Result<()> {
        let temp = tempfile::tempdir()?;
        let mut args = sqlite_source(temp.path()).await?;
        args.apply = true;
        args.source_stopped = true;
        let cache = args.from.join("cache");
        fs::create_dir_all(&cache)?;
        let catalog = cache.join("catalog");
        std::os::unix::fs::symlink("catalog", &catalog)?;
        let expected = catalog.try_exists().unwrap_err();
        let target = args.to.clone();
        let error = run(args).await.unwrap_err();
        assert_eq!(
            error.downcast_ref::<std::io::Error>().unwrap().kind(),
            expected.kind()
        );
        assert!(!target.try_exists()?);
        Ok(())
    }

    #[test]
    fn rejects_legacy_layout_and_unknown_files() -> Result<()> {
        let temp = tempfile::tempdir()?;
        let args = args(temp.path());
        fs::create_dir(&args.from)?;
        fs::write(args.from.join("gateway.db"), b"old root database")?;
        let error = Plan::layout(&args.from, &args.to, &[])
            .err()
            .context("legacy layout accepted")?
            .to_string();
        assert!(error.contains("incompatible older version"), "{error}");

        let args = modern(temp.path())?;
        fs::remove_file(args.from.join("gateway.db"))?;
        fs::write(args.from.join("unmapped-secret"), b"secret")?;
        let error = Plan::layout(&args.from, &args.to, &[])
            .err()
            .context("unknown entry accepted")?
            .to_string();
        assert!(error.contains("unmapped-secret"));
        assert!(!args.to.exists());
        Ok(())
    }

    #[test]
    fn rejects_removed_config_path_key() -> Result<()> {
        let temp = tempfile::tempdir()?;
        let args = modern(temp.path())?;
        fs::write(
            args.from.join("server.toml"),
            "[database]\nbackend = 'sqlite'\npath = 'gateway.db'\n",
        )?;
        let error = Plan::layout(&args.from, &args.to, &[])
            .err()
            .context("legacy config accepted")?
            .to_string();
        assert!(error.contains("database.path"), "{error}");
        Ok(())
    }

    #[test]
    fn rejects_target_escape_and_conflicts() -> Result<()> {
        let temp = tempfile::tempdir()?;
        let mut args = modern(temp.path())?;
        args.to = args.from.join("nested");
        assert!(Plan::layout(&args.from, &args.to, &[]).is_err());
        args.to = temp.path().join("old/../new");
        assert!(Plan::layout(&args.from, &args.to, &[]).is_err());
        args.to = temp.path().join("new");
        fs::create_dir(&args.to)?;
        fs::write(args.to.join("valuable"), b"keep")?;
        assert!(Plan::layout(&args.from, &args.to, &[]).is_err());
        Ok(())
    }

    #[test]
    fn modern_layout_maps_managed_entries() -> Result<()> {
        let temp = tempfile::tempdir()?;
        let args = modern(temp.path())?;
        fs::create_dir_all(args.from.join("cache/catalog"))?;
        fs::create_dir_all(args.from.join("diagnostics/observation-debug"))?;
        fs::create_dir_all(args.from.join("state/web-access"))?;
        fs::create_dir_all(args.from.join("plugins/artifacts"))?;
        let plan = Plan::layout(&args.from, &args.to, &[])?;
        for target in [
            "cache/catalog",
            "diagnostics/observation-debug",
            "state/web-access",
            "plugins/artifacts",
        ] {
            assert!(
                plan.copies
                    .iter()
                    .any(|(_, path)| path == Path::new(target)),
                "missing {target}"
            );
        }
        Ok(())
    }

    #[cfg(unix)]
    #[test]
    fn rejects_symlink_inside_copied_tree() -> Result<()> {
        let temp = tempfile::tempdir()?;
        let args = modern(temp.path())?;
        fs::create_dir_all(args.from.join("cache/catalog"))?;
        std::os::unix::fs::symlink(temp.path(), args.from.join("cache/catalog/escape"))?;
        assert!(Plan::layout(&args.from, &args.to, &[]).is_err());
        Ok(())
    }

    const EXCLUSIONS: &[Exclude] = &[
        Exclude::Logs,
        Exclude::WorkerState,
        Exclude::WasmtimeImages,
        Exclude::PluginAdmissions,
        Exclude::DesktopWebview,
        Exclude::DesktopPort,
    ];

    #[tokio::test]
    async fn exclusions_are_opt_in_and_locks_cover_private_staging() -> Result<()> {
        let temp = tempfile::tempdir()?;
        let args = args(temp.path());
        fs::create_dir_all(args.from.join("db"))?;
        create_database(&args.from.join("db/gateway.db")).await?;
        fs::create_dir_all(args.from.join("state/desktop-webview"))?;
        fs::write(args.from.join("state/desktop-port.json"), b"port")?;
        fs::create_dir_all(args.from.join("state/web-access"))?;
        fs::write(args.from.join("state/web-access/keep"), b"keep")?;
        let default = Plan::build(&args.from, &args.to, &[])
            .await?
            .stage(true)
            .await?;
        assert!(default.path().join("state/desktop-webview").is_dir());
        assert_eq!(
            fs::read(default.path().join("state/desktop-port.json"))?,
            b"port"
        );
        let scratch = default.path().to_owned();
        drop(default);
        assert!(!scratch.exists());
        assert!(!args.to.exists());

        let extras = [
            "logs",
            "worker-state",
            "cache/wasmtime-images",
            "cache/plugin-admissions",
        ];
        for path in extras {
            fs::create_dir_all(args.from.join(path))?;
            let error = Plan::layout(&args.from, &args.to, &[])
                .err()
                .context("unexpected default exclusion")?;
            assert!(error.to_string().contains(path.rsplit('/').next().unwrap()));
        }
        let plan = Plan::build(&args.from, &args.to, EXCLUSIONS).await?;
        let staged = plan.stage(true).await?;
        assert!(lock(&args.from).is_err());
        assert!(lock_file(&DataPaths::new(&args.from).migration_lock()).is_err());
        assert!(lock_file(&temp.path().join(".new.migration.lock")).is_err());
        assert!(!args.to.exists());
        check_source_schema(&staged.path().join("db/gateway.db")).await?;
        staged.publish().await?;
        assert_eq!(fs::read(args.to.join("state/web-access/keep"))?, b"keep");
        for path in extras
            .into_iter()
            .chain(["state/desktop-webview", "state/desktop-port.json"])
        {
            assert!(!args.to.join(path).exists(), "copied {path}");
            assert!(args.from.join(path).exists());
        }
        Ok(())
    }

    #[tokio::test]
    async fn exclusions_do_not_bypass_stop_confirmation_or_replanning() -> Result<()> {
        let temp = tempfile::tempdir()?;
        let args = sqlite_source(temp.path()).await?;
        fs::create_dir_all(args.from.join("logs"))?;
        assert!(
            Plan::build(&args.from, &args.from.join("nested"), EXCLUSIONS)
                .await
                .is_err()
        );
        let build = || Plan::build(&args.from, &args.to, EXCLUSIONS);
        assert!(build().await?.stage(false).await.is_err());
        assert!(!args.from.join(".instance.lock").exists());
        let plan = build().await?;
        fs::create_dir_all(args.from.join("cache/unknown"))?;
        let error = plan
            .stage(true)
            .await
            .err()
            .context("unknown entry accepted")?;
        assert!(error.to_string().contains("unknown source entries"));
        assert!(!args.to.exists());
        Ok(())
    }

    #[cfg(unix)]
    #[test]
    fn rejects_symlinks_even_in_excluded_subtrees() -> Result<()> {
        let temp = tempfile::tempdir()?;
        let args = modern(temp.path())?;
        fs::create_dir_all(args.from.join("logs"))?;
        std::os::unix::fs::symlink(temp.path(), args.from.join("logs/escape"))?;
        let error = Plan::layout(&args.from, &args.to, EXCLUSIONS)
            .err()
            .context("link accepted")?;
        assert!(error.to_string().contains("symbolic link rejected"));
        Ok(())
    }

    async fn sqlite_source(root: &Path) -> Result<MigrateDataArgs> {
        let args = args(root);
        fs::create_dir_all(args.from.join("db"))?;
        create_database(&args.from.join("db/gateway.db")).await?;
        Ok(args)
    }

    #[tokio::test]
    async fn refuses_config_presence_and_digest_drift() -> Result<()> {
        let temp = tempfile::tempdir()?;
        let args = sqlite_source(temp.path()).await?;
        let config = args.from.join("server.toml");
        for text in [
            Some("[database]\nbackend='sqlite'"),
            Some("[database]\nbackend='sqlite'\n# changed"),
            None,
        ] {
            let plan = Plan::build(&args.from, &args.to, &[]).await?;
            match text {
                Some(contents) => fs::write(&config, contents)?,
                None => fs::remove_file(&config)?,
            }
            let error = plan
                .stage(true)
                .await
                .err()
                .context("config drift accepted")?;
            assert!(error.to_string().contains("source plan changed"));
            assert!(!args.to.exists());
        }
        Ok(())
    }

    #[tokio::test]
    async fn refuses_managed_skipped_and_valid_history_drift() -> Result<()> {
        let temp = tempfile::tempdir()?;
        let args = sqlite_source(temp.path()).await?;
        let build = || Plan::build(&args.from, &args.to, EXCLUSIONS);
        for entry in ["state/web-access", "logs", "logs/nested"] {
            let plan = build().await?;
            fs::create_dir_all(args.from.join(entry))?;
            assert!(plan.stage(true).await.is_err());
        }
        let plan = build().await?;
        let mut connection = SqliteConnection::connect_with(
            &SqliteConnectOptions::new().filename(args.from.join("db/gateway.db")),
        )
        .await?;
        sqlx::query("UPDATE _sqlx_migrations SET execution_time=42")
            .execute(&mut connection)
            .await?;
        connection.close().await?;
        let error = plan
            .stage(true)
            .await
            .err()
            .context("changed history accepted")?;
        assert!(error.to_string().contains("source plan changed"));
        assert!(!args.to.exists());
        Ok(())
    }

    #[tokio::test]
    async fn publication_rechecks_staged_entries_and_database() -> Result<()> {
        let temp = tempfile::tempdir()?;
        let args = sqlite_source(temp.path()).await?;
        fs::create_dir_all(args.from.join("state/web-access"))?;
        for entry in ["unexpected", "state/web-access/injected", "db/gateway.db"] {
            let staged = Plan::build(&args.from, &args.to, &[])
                .await?
                .stage(true)
                .await?;
            let path = staged.path().to_owned();
            fs::write(path.join(entry), b"corrupt")?;
            assert!(staged.publish().await.is_err(), "accepted {entry}");
            assert!(!args.to.exists());
            assert!(!path.exists());
        }
        Ok(())
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn publication_rejects_linked_replacements() -> Result<()> {
        let temp = tempfile::tempdir()?;
        let args = sqlite_source(temp.path()).await?;
        for hard_link in [true, false] {
            let staged = Plan::build(&args.from, &args.to, &[])
                .await?
                .stage(true)
                .await?;
            let copy = staged.path().join("db/gateway.db");
            let source = args.from.join("db/gateway.db");
            fs::remove_file(&copy)?;
            if hard_link {
                fs::hard_link(source, copy)?;
            } else {
                std::os::unix::fs::symlink(source, copy)?;
            }
            assert!(staged.publish().await.is_err());
            assert!(!args.to.exists());
        }
        Ok(())
    }

    #[test]
    fn rename_failure_preserves_empty_target() -> Result<()> {
        let temp = tempfile::tempdir()?;
        let mut staging = migration_staging(temp.path())?;
        let target = temp.path().join("target");
        fs::create_dir(&target)?;
        fs::remove_dir(staging.path())?;
        let error = publish_directory(&mut staging, &target).unwrap_err();
        assert!(error.to_string().contains("could not atomically publish"));
        assert!(fs::read_dir(target)?.next().is_none());
        Ok(())
    }

    #[test]
    fn scratch_is_outside_publication_and_old_path_is_disarmed() -> Result<()> {
        let temp = tempfile::tempdir()?;
        let mut staging = migration_staging(temp.path())?;
        let scratch = snapshot_scratch(staging.path())?;
        fs::write(scratch.path().join("source.db"), b"private")?;
        let old = staging.path().to_owned();
        let target = temp.path().join("target");
        fs::create_dir(&target)?;
        publish_directory(&mut staging, &target)?;
        assert!(fs::read_dir(target)?.next().is_none());
        assert_eq!(fs::read(scratch.path().join("source.db"))?, b"private");
        fs::create_dir(&old)?;
        fs::write(old.join("unrelated"), b"retain")?;
        drop(staging);
        assert_eq!(fs::read(old.join("unrelated"))?, b"retain");
        Ok(())
    }

    #[tokio::test]
    async fn rejects_database_without_current_history() -> Result<()> {
        let temp = tempfile::tempdir()?;
        let args = modern(temp.path())?;
        let database = args.from.join("db/gateway.db");
        fs::remove_file(&database)?;
        create_database(&database).await?;
        let mut connection = SqliteConnection::connect_with(
            &SqliteConnectOptions::new()
                .filename(&database)
                .create_if_missing(false),
        )
        .await?;
        sqlx::query("DELETE FROM _sqlx_migrations")
            .execute(&mut connection)
            .await?;
        sqlx::query("INSERT INTO _sqlx_migrations (version, description, success, checksum, execution_time) VALUES (2, 'historical', 1, X'00', 0)")
            .execute(&mut connection)
            .await?;
        connection.close().await?;
        check_source_schema(&database)
            .await
            .expect_err("a migration history with a missing baseline must be rejected");
        Ok(())
    }

    #[tokio::test]
    async fn rejects_source_with_tampered_migration_checksum() -> Result<()> {
        let temp = tempfile::tempdir()?;
        let args = modern(temp.path())?;
        let database = args.from.join("db/gateway.db");
        fs::remove_file(&database)?;
        create_database(&database).await?;
        let mut connection = SqliteConnection::connect_with(
            &SqliteConnectOptions::new()
                .filename(&database)
                .create_if_missing(false),
        )
        .await?;
        sqlx::query("UPDATE _sqlx_migrations SET checksum=X'00' WHERE version=1")
            .execute(&mut connection)
            .await?;
        connection.close().await?;
        check_source_schema(&database)
            .await
            .expect_err("a tampered migration checksum must be rejected");
        Ok(())
    }

    #[tokio::test]
    async fn snapshot_includes_committed_wal_without_changing_source() -> Result<()> {
        let temp = tempfile::tempdir()?;
        let args = args(temp.path());
        fs::create_dir_all(args.from.join("db"))?;
        let database = args.from.join("db/gateway.db");
        let mut writer = SqliteConnection::connect_with(
            &SqliteConnectOptions::new()
                .filename(&database)
                .create_if_missing(true),
        )
        .await?;
        sqlx::query("PRAGMA journal_mode=WAL")
            .execute(&mut writer)
            .await?;
        sqlx::query("PRAGMA wal_autocheckpoint=0")
            .execute(&mut writer)
            .await?;
        sqlx::query("CREATE TABLE sample (value TEXT NOT NULL)")
            .execute(&mut writer)
            .await?;
        sqlx::query("INSERT INTO sample VALUES ('committed in WAL')")
            .execute(&mut writer)
            .await?;
        let before = fs::read(&database)?;
        let wal_before = fs::read(sqlite_sidecar(&database, "-wal"))?;
        assert!(!wal_before.is_empty());
        let plan = Plan::layout(&args.from, &args.to, &[])?;
        fs::create_dir(&args.to)?;
        plan.populate(&args.to).await?;
        let mut result = SqliteConnection::connect_with(
            &SqliteConnectOptions::new()
                .filename(args.to.join("db/gateway.db"))
                .read_only(true),
        )
        .await?;
        let value: (String,) = sqlx::query_as("SELECT value FROM sample")
            .fetch_one(&mut result)
            .await?;
        assert_eq!(value.0, "committed in WAL");
        result.close().await?;
        assert_eq!(fs::read(&database)?, before);
        assert_eq!(fs::read(sqlite_sidecar(&database, "-wal"))?, wal_before);
        writer.close().await?;
        Ok(())
    }

    #[tokio::test]
    async fn publishes_complete_root_and_can_move_it_again() -> Result<()> {
        let temp = tempfile::tempdir()?;
        let mut args = args(temp.path());
        fs::create_dir_all(args.from.join("db"))?;
        let database = args.from.join("db/gateway.db");
        create_database(&database).await?;
        let mut connection = SqliteConnection::connect_with(
            &SqliteConnectOptions::new()
                .filename(&database)
                .create_if_missing(false),
        )
        .await?;
        sqlx::query("INSERT INTO sample VALUES (42)")
            .execute(&mut connection)
            .await?;
        connection.close().await?;
        fs::create_dir_all(args.from.join("artifacts/objects"))?;
        fs::write(args.from.join("artifacts/objects/blob"), b"attachment")?;
        fs::create_dir_all(args.from.join("diagnostics/observation-debug"))?;
        fs::write(
            args.from.join("diagnostics/observation-debug/trace"),
            b"trace",
        )?;
        fs::write(
            args.from.join("server.toml"),
            "[database]\nbackend='sqlite'\n",
        )?;
        args.apply = true;
        args.source_stopped = true;
        let first = args.to.clone();
        run(args).await?;
        fs::create_dir_all(first.join("plugins/artifacts"))?;
        fs::write(
            first.join("plugins/artifacts/component.wasm"),
            b"installed component",
        )?;
        let second = temp.path().join("second");
        run(MigrateDataArgs {
            from: first.clone(),
            to: second.clone(),
            optimize_storage: false,
            apply: true,
            source_stopped: true,
        })
        .await?;
        assert_eq!(
            fs::read(second.join("artifacts/objects/blob"))?,
            b"attachment"
        );
        assert_eq!(
            fs::read(second.join("diagnostics/observation-debug/trace"))?,
            b"trace"
        );
        assert_eq!(
            fs::read(second.join("plugins/artifacts/component.wasm"))?,
            b"installed component"
        );
        let config: toml::Value = toml::from_str(&fs::read_to_string(second.join("server.toml"))?)?;
        assert_eq!(config["database"]["backend"].as_str(), Some("sqlite"));
        let mut connection = SqliteConnection::connect_with(
            &SqliteConnectOptions::new()
                .filename(second.join("db/gateway.db"))
                .read_only(true),
        )
        .await?;
        let value: (String,) = sqlx::query_as("SELECT value FROM sample")
            .fetch_one(&mut connection)
            .await?;
        assert_eq!(value.0, "42");
        connection.close().await?;
        assert!(first.join("db/gateway.db").is_file());
        Ok(())
    }

    #[tokio::test]
    async fn default_is_read_only_and_failed_apply_never_publishes() -> Result<()> {
        let temp = tempfile::tempdir()?;
        let mut args = modern(temp.path())?;
        let original = fs::read(args.from.join("db/gateway.db"))?;
        run(MigrateDataArgs {
            from: args.from.clone(),
            to: args.to.clone(),
            optimize_storage: false,
            apply: false,
            source_stopped: false,
        })
        .await?;
        assert!(!args.to.exists());
        assert!(!args.from.join(".instance.lock").exists());
        args.apply = true;
        args.source_stopped = true;
        let target = args.to.clone();
        let source = args.from.clone();
        // The placeholder file is not a database: schema verification must fail
        // before staging or publishing anything.
        assert!(run(args).await.is_err());
        assert!(!target.exists());
        assert_eq!(fs::read(source.join("db/gateway.db"))?, original);
        assert!(!fs::read_dir(temp.path())?.any(|entry| {
            entry
                .unwrap()
                .file_name()
                .to_string_lossy()
                .starts_with(".stravia-migrate-")
        }));
        Ok(())
    }
}
