//! 实例数据布局。宿主选择根目录，存储模块只管理自己的子目录。

use std::fs::{self, File, OpenOptions};
use std::path::{Path, PathBuf};

use anyhow::{Context, bail};

/// 展开开头的 `~`，并相对启动时的工作目录解析为绝对路径。
/// 不创建目录；空路径、主目录不可用或路径解析失败时返回错误。
pub fn resolve_data_dir(path: &Path) -> anyhow::Result<PathBuf> {
    if path.as_os_str().is_empty() {
        bail!("data directory must not be empty");
    }
    let expanded = if let Ok(suffix) = path.strip_prefix("~") {
        dirs::home_dir()
            .context("home directory is unavailable; specify an absolute data directory")?
            .join(suffix)
    } else {
        path.to_path_buf()
    };
    std::path::absolute(expanded).context("resolve data directory")
}

/// 已选根目录的托管布局；构造本身不读写文件系统。
#[derive(Clone, Copy)]
pub struct DataPaths<'a> {
    root: &'a Path,
}

impl<'a> DataPaths<'a> {
    pub fn new(root: &'a Path) -> Self {
        Self { root }
    }

    pub fn root(&self) -> &Path {
        self.root
    }

    pub fn fingerprint_bank_dir(&self) -> PathBuf {
        self.root().join("fingerprint-bank")
    }

    pub fn database_dir(&self) -> PathBuf {
        self.root.join("db")
    }

    pub fn database(&self) -> PathBuf {
        self.database_dir().join("gateway.db")
    }

    /// 仅用于 SQLite 宿主升级和离线复制互斥。文件可长期保留，不属于数据库快照。
    pub const MIGRATION_LOCK: &'static str = ".migration.lock";

    /// 返回数据库目录内的迁移锁路径，不访问文件系统。
    pub fn migration_lock(&self) -> PathBuf {
        self.database_dir().join(Self::MIGRATION_LOCK)
    }

    /// 主程序已持有实例锁；独立准备调用按同一目录排队，不阻塞 Tokio 工作线程。
    pub(crate) async fn lock_migrations(&self) -> anyhow::Result<File> {
        use std::fs::TryLockError;
        use std::time::Duration;

        fs::create_dir_all(self.database_dir())?;
        let path = self.migration_lock();
        match path.symlink_metadata() {
            Ok(meta) if !meta.is_file() || meta.len() != 0 => {
                bail!("invalid SQLite migration lock")
            }
            Err(e) if e.kind() != std::io::ErrorKind::NotFound => return Err(e.into()),
            _ => {}
        }
        let file = open_lock(&path).context("open SQLite migration lock")?;
        let deadline = tokio::time::Instant::now() + Duration::from_secs(30);
        loop {
            match file.try_lock() {
                Ok(()) => return Ok(file),
                Err(TryLockError::Error(error)) => return Err(error.into()),
                Err(TryLockError::WouldBlock) => {
                    if tokio::time::Instant::now() >= deadline {
                        bail!("timed out waiting for SQLite migration lock");
                    }
                    tokio::time::sleep(Duration::from_millis(50)).await;
                }
            }
        }
    }

    pub fn server_config(&self) -> PathBuf {
        self.root.join("server.toml")
    }

    pub fn artifacts(&self) -> PathBuf {
        self.root.join("artifacts")
    }

    pub fn plugins(&self) -> PathBuf {
        self.root.join("plugins")
    }

    /// Observation 在此目录内管理 `observation-debug`。
    pub fn diagnostics(&self) -> PathBuf {
        self.root.join("diagnostics")
    }

    /// 运行时 tracing 日志目录；文件按天滚动并保留最近若干份。
    pub fn logs(&self) -> PathBuf {
        self.root.join("logs")
    }

    /// Provider Catalog 在此目录内管理 `catalog`。
    pub fn catalog_root(&self) -> PathBuf {
        self.root.join("cache")
    }

    /// 不可变编译镜像目录；与旧 Wasmtime 压缩缓存分开，避免旧清理器删除新格式。
    /// 目录创建与权限由运行时负责。
    pub fn wasmtime_cache(&self) -> PathBuf {
        self.catalog_root().join("wasmtime-images")
    }

    /// 插件准入记录目录，与可淘汰的编译镜像分开。内容是可重建的派生数据，
    /// 删除后下次启动重新校验。
    pub fn plugin_admissions(&self) -> PathBuf {
        self.catalog_root().join("plugin-admissions")
    }

    pub fn desktop_port(&self) -> PathBuf {
        self.root.join("state/desktop-port.json")
    }

    pub fn desktop_webview(&self) -> PathBuf {
        self.root.join("state/desktop-webview")
    }

    /// 检查旧布局后按需创建根目录，不迁移、覆盖或删除已有数据。
    /// 不可读取的路径与旧布局均失败，避免悄悄打开一个空数据库。
    pub fn prepare(&self) -> anyhow::Result<()> {
        for name in [
            "gateway.db",
            "gateway.db-wal",
            "gateway.db-shm",
            "catalog",
            "observation-debug",
            "web-access",
            "desktop-port.json",
        ] {
            if self
                .root
                .join(name)
                .try_exists()
                .context("inspect data layout")?
            {
                bail!(
                    "legacy data layout at {}; this release cannot upgrade it — move it aside or start with a fresh data directory",
                    self.root.display()
                );
            }
        }
        let mut builder = fs::DirBuilder::new();
        builder.recursive(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::DirBuilderExt;
            builder.mode(0o700);
        }
        builder.create(self.root).context("create data directory")
    }

    /// 获取实例独占锁。调用者必须持有返回的文件直到实例或迁移结束。
    /// 不检查布局，以便迁移工具锁住旧实例；不会截断已有锁文件。
    pub fn lock(&self) -> anyhow::Result<File> {
        let file = open_lock(&self.root.join(".instance.lock")).context("open instance lock")?;
        file.try_lock()
            .context("data directory is in use by another instance or migration")?;
        Ok(file)
    }
}

/// 在调用方选择的受控目录创建私有迁移暂存区。权限设置失败时不得写入数据。
/// 返回的目录由调用方在关闭所有文件后清理，或在离线搬迁完成后发布。
pub fn migration_staging(parent: &Path) -> anyhow::Result<tempfile::TempDir> {
    let mut builder = tempfile::Builder::new();
    builder.prefix(".stravia-migrate-");
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        builder.permissions(fs::Permissions::from_mode(0o700));
    }
    let staging = builder
        .tempdir_in(parent)
        .context("create private migration staging directory")?;
    #[cfg(windows)]
    {
        // 以进程的真实身份限制继承权限，不读取可伪造的 USERNAME。
        let identity = std::process::Command::new("whoami.exe")
            .output()
            .context("resolve Windows migration identity")?;
        anyhow::ensure!(
            identity.status.success(),
            "cannot resolve Windows migration identity"
        );
        let identity = String::from_utf8(identity.stdout).context("invalid Windows identity")?;
        let grant = format!("{}:(OI)(CI)F", identity.trim());
        let result = std::process::Command::new("icacls.exe")
            .arg(staging.path())
            .args(["/inheritance:r", "/grant:r", &grant])
            .output()
            .context("restrict staging ACL")?;
        anyhow::ensure!(
            result.status.success(),
            "cannot restrict staging ACL; migration not applied"
        );
    }
    Ok(staging)
}

/// 在私有暂存目录新建并同步副本，不继承来源的宽松权限；目标冲突或写入失败时报错。
pub fn copy_migration_file(source: &Path, target: &Path) -> anyhow::Result<()> {
    let mut input = File::open(source)?;
    let mut options = OpenOptions::new();
    options.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
    }
    let mut output = options.open(target)?;
    std::io::copy(&mut input, &mut output)?;
    output.sync_all()?;
    Ok(())
}

/// 将 SQLite 的 -wal、-shm 或 -journal 后缀追加在完整文件名后，不替换扩展名。
pub fn sqlite_sidecar(database: &Path, suffix: &str) -> PathBuf {
    let mut name = database.as_os_str().to_owned();
    name.push(suffix);
    PathBuf::from(name)
}

fn open_lock(path: &Path) -> std::io::Result<File> {
    let mut options = OpenOptions::new();
    options.create(true).truncate(false).read(true).write(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
    }
    options.open(path)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn legacy_database_is_not_replaced_with_an_empty_layout() -> anyhow::Result<()> {
        let root = tempfile::tempdir()?;
        let database = root.path().join("gateway.db");
        fs::write(&database, b"existing database")?;
        let paths = DataPaths::new(root.path());
        assert!(paths.prepare().is_err());
        assert_eq!(fs::read(database)?, b"existing database");
        assert!(!paths.database_dir().exists());
        Ok(())
    }

    #[test]
    fn instance_lock_is_exclusive_and_released_on_drop() -> anyhow::Result<()> {
        let root = tempfile::tempdir()?;
        let paths = DataPaths::new(root.path());
        let lock = paths.lock()?;
        assert!(paths.lock().is_err());
        drop(lock);
        let _lock = paths.lock()?;
        Ok(())
    }

    #[tokio::test]
    async fn sqlite_reopens_persisted_data_after_moving_root() -> anyhow::Result<()> {
        let parent = tempfile::tempdir()?;
        let source = parent.path().join("source");
        let target = parent.path().join("数据 moved");
        let pool = crate::db::init_pool(&source).await?;
        let mut tx = pool.begin_write().await?;
        sqlx::query("CREATE TABLE saved (value TEXT NOT NULL)")
            .execute(&mut *tx)
            .await?;
        sqlx::query("INSERT INTO saved VALUES ('retained')")
            .execute(&mut *tx)
            .await?;
        tx.commit().await?;
        pool.close().await;
        fs::rename(&source, &target)?;
        let pool = crate::db::init_pool(&target).await?;
        let value: String = sqlx::query_scalar("SELECT value FROM saved")
            .fetch_one(&pool)
            .await?;
        assert_eq!(value, "retained");
        assert!(!source.exists());
        pool.close().await;
        Ok(())
    }
}
