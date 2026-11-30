use std::collections::HashMap;
use std::fs::{self, File, OpenOptions};
use std::io::{self, Read, Write};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

use sha2::{Digest, Sha256};
use sqlx::sqlite::{SqliteOwnedBuf, SqlitePoolOptions};
use sqlx::{SqliteConnection, SqlitePool};
use tokio::sync::{Mutex, OnceCell};

static EXPLICIT_SHARED_CACHE: AtomicBool = AtomicBool::new(false);

/// 显式启用当前测试进程的跨进程运行时缓存（SQLite 迁移模板 + Wasmtime 编译缓存）。
/// 仅供外部测试目标（如 `stravia-server` 单元测试）在未设置 `NEXTEST` / `STRAVIA_TEST_CACHE_DIR`
/// 时调用；生产与 E2E harness 绝不调用。
pub fn enable_shared_test_cache() {
    EXPLICIT_SHARED_CACHE.store(true, Ordering::Relaxed);
}

/// 当前进程是否处于允许复用跨进程测试模板与编译缓存的测试上下文中。
/// `stravia-storage-test-harness` 等非单元测试二进制默认返回 `false`。
pub fn is_shared_test_cache_active() -> bool {
    cfg!(test)
        || EXPLICIT_SHARED_CACHE.load(Ordering::Relaxed)
        || std::env::var_os("STRAVIA_TEST_CACHE_DIR").is_some_and(|v| !v.is_empty())
        || std::env::var_os("NEXTEST").is_some_and(|v| !v.is_empty())
        || std::env::var_os("CARGO_TARGET_TMPDIR").is_some_and(|v| !v.is_empty())
}

fn ensure_private_dir(directory: &Path) -> io::Result<PathBuf> {
    let mut builder = fs::DirBuilder::new();
    builder.recursive(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::DirBuilderExt;
        builder.mode(0o700);
    }
    builder.create(directory)?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let mode = fs::metadata(directory)?.permissions().mode();
        if mode & 0o077 != 0 && mode & 0o022 == 0 {
            fs::set_permissions(directory, fs::Permissions::from_mode(0o700))?;
        }
    }
    fs::canonicalize(directory)
}

#[cfg(unix)]
fn current_euid() -> Option<u32> {
    use std::os::unix::fs::MetadataExt;
    use std::sync::LazyLock;

    static EUID: LazyLock<Option<u32>> = LazyLock::new(|| {
        tempfile::NamedTempFile::new_in(std::env::temp_dir())
            .ok()
            .and_then(|file| file.as_file().metadata().ok())
            .map(|meta| meta.uid())
    });
    *EUID
}

#[cfg(unix)]
fn ancestors_trusted_for_native_cache(directory: &Path) -> bool {
    use std::os::unix::fs::{MetadataExt, PermissionsExt};
    let Some(current_user) = current_euid() else {
        return false;
    };
    let Ok(resolved) = fs::canonicalize(directory) else {
        return false;
    };
    let Ok(meta) = fs::metadata(&resolved) else {
        return false;
    };
    if meta.uid() != current_user || meta.permissions().mode() & 0o022 != 0 {
        return false;
    }
    for ancestor in resolved.ancestors().skip(1) {
        let Ok(meta) = fs::metadata(ancestor) else {
            return false;
        };
        let mode = meta.permissions().mode();
        if (meta.uid() != current_user && meta.uid() != 0)
            || (mode & 0o022 != 0 && mode & 0o1000 == 0)
        {
            return false;
        }
    }
    true
}

#[cfg(not(unix))]
fn ancestors_trusted_for_native_cache(_directory: &Path) -> bool {
    true
}

fn temp_cache_fallback_dir() -> PathBuf {
    #[cfg(unix)]
    let suffix = match current_euid() {
        Some(uid) => format!("stravia-test-runtime-cache-{uid}"),
        None => "stravia-test-runtime-cache".to_owned(),
    };
    #[cfg(not(unix))]
    let suffix = "stravia-test-runtime-cache".to_owned();
    std::env::temp_dir().join(suffix)
}

/// 返回跨进程测试运行时缓存根目录；所有产物均按内容摘要寻址，可安全并发读写与删除。
pub fn shared_test_cache_root() -> Option<PathBuf> {
    if let Some(explicit) = std::env::var_os("STRAVIA_TEST_CACHE_DIR").filter(|v| !v.is_empty()) {
        let candidate = PathBuf::from(explicit);
        if let Ok(resolved) = ensure_private_dir(&candidate)
            && ancestors_trusted_for_native_cache(&resolved)
        {
            return Some(resolved);
        }
    }
    // `cargo nextest`（含 CI 的 `run-in-tempdir.ts`）优先放在当前 `TMPDIR` 下：
    // 所有子进程共享同一临时根目录，且满足 Unix sticky/0700 信任校验并在结束时自动清理。
    if std::env::var_os("NEXTEST").is_some_and(|v| !v.is_empty())
        && let Ok(resolved) = ensure_private_dir(&temp_cache_fallback_dir())
        && ancestors_trusted_for_native_cache(&resolved)
    {
        return Some(resolved);
    }
    // 本地 `cargo test` 优先复用 `target/test-runtime-cache`，跨连续测试运行保持热缓存。
    let target_candidate = std::env::var_os("CARGO_TARGET_DIR")
        .filter(|v| !v.is_empty())
        .map(PathBuf::from)
        .unwrap_or_else(|| {
            Path::new(env!("CARGO_MANIFEST_DIR"))
                .join("../../..")
                .join("target")
        })
        .join("test-runtime-cache");
    if target_candidate
        .parent()
        .is_some_and(|parent| parent.exists())
        && let Ok(resolved) = ensure_private_dir(&target_candidate)
        && ancestors_trusted_for_native_cache(&resolved)
    {
        return Some(resolved);
    }
    ensure_private_dir(&temp_cache_fallback_dir())
        .ok()
        .filter(|resolved| ancestors_trusted_for_native_cache(resolved))
}

/// 当测试共享缓存激活时，返回供 `VendorPlugins::open` 复用的编译镜像与准入记录目录。
/// `wasmtime-images` 跨全部测试二进制共享；`plugin-admissions` 按当前测试可执行文件隔离，
/// 避免不同测试二进制并发覆盖彼此基于 `current_exe` 的准入宿主标识。
pub(crate) fn shared_compile_cache() -> Option<crate::plugin::CompileCache> {
    if !is_shared_test_cache_active() {
        return None;
    }
    let root = shared_test_cache_root()?;
    let exe_tag = std::env::current_exe()
        .ok()
        .and_then(|path| {
            path.file_name()
                .map(|name| name.to_string_lossy().into_owned())
        })
        .filter(|name| !name.is_empty())
        .unwrap_or_else(|| "default".to_owned());
    Some(crate::plugin::CompileCache {
        wasmtime: root.join("wasmtime-images"),
        admissions: root.join("plugin-admissions").join(exe_tag),
    })
}

fn read_verified_template(sqlite_path: &Path, sha_path: &Path) -> io::Result<Option<Arc<[u8]>>> {
    let mut record = [0_u8; 40];
    match File::open(sha_path) {
        Ok(mut file) => {
            if file.metadata()?.len() != 40 {
                return Ok(None);
            }
            file.read_exact(&mut record)?;
        }
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(error),
    }
    let expected_len = u64::from_le_bytes(record[..8].try_into().expect("fixed length field"));
    let bytes = match fs::read(sqlite_path) {
        Ok(bytes) => bytes,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(error),
    };
    if bytes.len() as u64 != expected_len {
        return Ok(None);
    }
    if Sha256::digest(&bytes)[..] != record[8..] {
        return Ok(None);
    }
    Ok(Some(Arc::from(bytes)))
}

fn publish_template(
    directory: &Path,
    sqlite_path: &Path,
    sha_path: &Path,
    bytes: &[u8],
) -> io::Result<()> {
    let mut record = [0_u8; 40];
    record[..8].copy_from_slice(&(bytes.len() as u64).to_le_bytes());
    record[8..].copy_from_slice(&Sha256::digest(bytes));

    let mut tmp_db = tempfile::Builder::new()
        .prefix(".sqlite-tpl-")
        .tempfile_in(directory)?;
    tmp_db.write_all(bytes)?;
    tmp_db.as_file().sync_all()?;
    tmp_db.persist(sqlite_path).map_err(|error| error.error)?;

    let mut tmp_sha = tempfile::Builder::new()
        .prefix(".sqlite-sha-")
        .tempfile_in(directory)?;
    tmp_sha.write_all(&record)?;
    tmp_sha.as_file().sync_all()?;
    tmp_sha.persist(sha_path).map_err(|error| error.error)?;
    Ok(())
}

fn open_lock_file(path: &Path, create: bool) -> io::Result<Option<File>> {
    let mut options = OpenOptions::new();
    options.read(true);
    if create {
        options.write(true).create(true).truncate(false);
    }
    #[cfg(unix)]
    if create {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
    }
    match options.open(path) {
        Ok(file) => Ok(Some(file)),
        Err(error) if !create && error.kind() == io::ErrorKind::NotFound => Ok(None),
        Err(error) => Err(error),
    }
}

async fn build_sqlite_template_bytes(max_version: Option<i64>) -> anyhow::Result<Arc<[u8]>> {
    let pool = SqlitePoolOptions::new()
        .max_connections(1)
        .connect("sqlite::memory:")
        .await?;
    crate::migrations::migrate_sqlite_through(&pool, max_version).await?;
    let bytes = {
        let mut connection = pool.acquire().await?;
        connection.serialize(None).await?.to_vec()
    };
    pool.close().await;
    Ok(Arc::from(bytes))
}

async fn load_or_build_sqlite_template(max_version: Option<i64>) -> anyhow::Result<Arc<[u8]>> {
    let Some(root) = shared_test_cache_root() else {
        return build_sqlite_template_bytes(max_version).await;
    };
    let cache_dir = root.join("sqlite-templates");
    let key = crate::migrations::sqlite_template_cache_key(max_version);
    let sqlite_path = cache_dir.join(format!("v1-{key}.sqlite"));
    let sha_path = cache_dir.join(format!("v1-{key}.sha256"));
    let lock_path = cache_dir.join(format!("v1-{key}.lock"));

    // 共享锁读路径：多进程并发测试直接零阻塞命中磁盘模板。
    let read_hit = {
        let sqlite_path = sqlite_path.clone();
        let sha_path = sha_path.clone();
        let lock_path = lock_path.clone();
        tokio::task::spawn_blocking(move || -> io::Result<Option<Arc<[u8]>>> {
            let Some(lock_file) = open_lock_file(&lock_path, false)? else {
                return Ok(None);
            };
            lock_file.lock_shared()?;
            read_verified_template(&sqlite_path, &sha_path)
        })
        .await
    };
    match read_hit {
        Ok(Ok(Some(bytes))) => return Ok(bytes),
        Ok(Ok(None)) => {}
        Ok(Err(error)) => tracing::debug!(%error, "cannot read SQLite test template"),
        Err(error) => tracing::debug!(%error, "SQLite test template reader failed"),
    }

    // 独占锁构建路径：同机多进程仅由首个进程执行一次完整迁移，其余等待后直接复用。
    let exclusive = {
        let cache_dir = cache_dir.clone();
        let sqlite_path = sqlite_path.clone();
        let sha_path = sha_path.clone();
        let lock_path = lock_path.clone();
        tokio::task::spawn_blocking(move || -> io::Result<(File, Option<Arc<[u8]>>)> {
            ensure_private_dir(&cache_dir)?;
            let lock_file = open_lock_file(&lock_path, true)?.expect("created lock file");
            lock_file.lock()?;
            let existing = read_verified_template(&sqlite_path, &sha_path)?;
            Ok((lock_file, existing))
        })
        .await
    };
    let lock_file = match exclusive {
        Ok(Ok((_lock, Some(bytes)))) => return Ok(bytes),
        Ok(Ok((lock_file, None))) => Some(lock_file),
        Ok(Err(error)) => {
            tracing::debug!(%error, "SQLite test template cache unavailable");
            None
        }
        Err(error) => {
            tracing::debug!(%error, "SQLite test template lock worker failed");
            None
        }
    };

    let bytes = build_sqlite_template_bytes(max_version).await?;
    if let Some(lock_file) = lock_file {
        let published = Arc::clone(&bytes);
        match tokio::task::spawn_blocking(move || {
            let result = publish_template(&cache_dir, &sqlite_path, &sha_path, &published);
            drop(lock_file);
            result
        })
        .await
        {
            Ok(Ok(())) => {}
            Ok(Err(error)) => tracing::debug!(%error, "cannot persist SQLite test template"),
            Err(error) => tracing::debug!(%error, "SQLite test template publisher failed"),
        }
    }
    Ok(bytes)
}

async fn sqlite_template_bytes(max_version: Option<i64>) -> anyhow::Result<Arc<[u8]>> {
    match max_version {
        None => {
            static FULL_TEMPLATE: OnceCell<Arc<[u8]>> = OnceCell::const_new();
            FULL_TEMPLATE
                .get_or_try_init(|| Box::pin(load_or_build_sqlite_template(None)))
                .await
                .cloned()
        }
        Some(limit) => {
            static PREFIX_TEMPLATES: OnceCell<Mutex<HashMap<i64, Arc<[u8]>>>> =
                OnceCell::const_new();
            let cache = PREFIX_TEMPLATES
                .get_or_init(|| async { Mutex::new(HashMap::new()) })
                .await;
            if let Some(existing) = cache.lock().await.get(&limit).cloned() {
                return Ok(existing);
            }
            let built = Box::pin(load_or_build_sqlite_template(Some(limit))).await?;
            cache.lock().await.insert(limit, Arc::clone(&built));
            Ok(built)
        }
    }
}

/// Restore a real migrated schema into a new, independently writable database with write leases.
/// Migration/upgrade/restart tests deliberately keep their own initialization paths.
pub async fn migrated_sqlite_pool() -> anyhow::Result<SqlitePool> {
    Box::pin(async {
        let template = sqlite_template_bytes(None).await?;
        // 与 Gateway 存储池相同：租约外只读，单元测试也能暴露门外写入。
        let pool = SqlitePoolOptions::new()
            .max_connections(1)
            .require_write_lease()
            .connect("sqlite::memory:")
            .await?;
        #[expect(
            clippy::disallowed_methods,
            reason = "sqlite3_deserialize 不能在事务内执行"
        )]
        let mut connection = pool.acquire_write().await?;
        connection
            .deserialize(None, SqliteOwnedBuf::try_from(template.as_ref())?, false)
            .await?;
        connection.finish().await?;
        Ok(pool)
    })
    .await
}

/// Restore a real migrated schema into a new in-memory SQLite pool without write-lease gating
/// (for storage/query tests that execute direct `sqlx::query` writes against the schema).
pub async fn migrated_sqlite_pool_unleased() -> anyhow::Result<SqlitePool> {
    migrated_sqlite_pool_with_limit(None).await
}

/// 从已执行生产迁移与升级钩子的版本前缀模板恢复独立的无写租约内存池。
/// `max_version` 包含在内；若被测对象是该前缀内的升级钩子，应自行仅回放 SQL 再填充旧数据。
pub async fn migrated_sqlite_pool_through(max_version: i64) -> anyhow::Result<SqlitePool> {
    migrated_sqlite_pool_with_limit(Some(max_version)).await
}

/// 从已执行生产迁移与升级钩子的版本前缀模板恢复独立内存连接。
/// 不能用于准备尚未执行该前缀内升级钩子的旧数据夹具。
pub async fn migrated_sqlite_connection_through(
    max_version: i64,
) -> anyhow::Result<SqliteConnection<'static>> {
    Box::pin(async move {
        let template = sqlite_template_bytes(Some(max_version)).await?;
        let mut connection = SqliteConnection::connect("sqlite::memory:").await?;
        connection
            .deserialize(None, SqliteOwnedBuf::try_from(template.as_ref())?, false)
            .await?;
        Ok(connection)
    })
    .await
}

async fn migrated_sqlite_pool_with_limit(max_version: Option<i64>) -> anyhow::Result<SqlitePool> {
    Box::pin(async move {
        let template = sqlite_template_bytes(max_version).await?;
        let pool = SqlitePoolOptions::new()
            .max_connections(1)
            .connect("sqlite::memory:")
            .await?;
        let mut connection = pool.acquire().await?;
        connection
            .deserialize(None, SqliteOwnedBuf::try_from(template.as_ref())?, false)
            .await?;
        drop(connection);
        Ok(pool)
    })
    .await
}

async fn seed_sqlite_file(destination: &Path, max_version: Option<i64>) -> anyhow::Result<()> {
    if fs::symlink_metadata(destination).is_ok() {
        return Ok(());
    }
    let template = sqlite_template_bytes(max_version).await?;
    let destination = destination.to_path_buf();
    tokio::task::spawn_blocking(move || -> anyhow::Result<()> {
        if let Some(parent) = destination.parent() {
            fs::create_dir_all(parent)?;
        }
        let parent = destination
            .parent()
            .ok_or_else(|| anyhow::anyhow!("database path has no parent directory"))?;
        let mut temporary = tempfile::Builder::new()
            .prefix(".seed-")
            .tempfile_in(parent)?;
        temporary.write_all(&template)?;
        match temporary.persist_noclobber(&destination) {
            Ok(_) => Ok(()),
            Err(error) if error.error.kind() == io::ErrorKind::AlreadyExists => Ok(()),
            Err(error) => Err(error.error.into()),
        }
    })
    .await??;
    Ok(())
}

/// Seed a fresh `data_dir` SQLite database file from the cross-process migrated template.
/// Does nothing if the database file already exists.
pub async fn seed_sqlite_database(data_dir: &Path) -> anyhow::Result<()> {
    let paths = crate::data_paths::DataPaths::new(data_dir);
    if fs::symlink_metadata(paths.database()).is_ok() {
        return Ok(());
    }
    paths.prepare()?;
    seed_sqlite_file(&paths.database(), None).await
}

/// Seed a fresh `data_dir` SQLite database file from the cross-process migrated template
/// and open it through the production `db::init_pool` path (WAL, pragmas, write lease).
pub async fn migrated_sqlite_file_pool(data_dir: &Path) -> anyhow::Result<SqlitePool> {
    seed_sqlite_database(data_dir).await?;
    crate::db::init_pool(data_dir).await
}

/// Seed a specific SQLite file path with the full migrated schema.
pub async fn seed_sqlite_file_latest(database_path: &Path) -> anyhow::Result<()> {
    seed_sqlite_file(database_path, None).await
}

/// Seed a specific SQLite file path with a real schema migrated through `max_version` (inclusive).
pub async fn seed_sqlite_file_through(
    database_path: &Path,
    max_version: i64,
) -> anyhow::Result<()> {
    seed_sqlite_file(database_path, Some(max_version)).await
}

/// 在测试共享缓存启用且目标数据库尚不存在时预填充已迁移模板；任何错误都静默交回真实
/// `db::init_pool` / `migrate_sqlite`，保持只读目录或非法路径等错误语义不变。
pub(crate) async fn seed_missing_sqlite_database_if_test_cache_active(
    paths: &crate::data_paths::DataPaths<'_>,
) {
    if !is_shared_test_cache_active() {
        return;
    }
    let destination = paths.database();
    if fs::symlink_metadata(&destination).is_ok() {
        return;
    }
    if let Err(error) = Box::pin(seed_sqlite_file(&destination, None)).await {
        tracing::debug!(%error, path = %destination.display(), "skipped test SQLite template seed");
    }
}

/// 测试用外部 Web Provider 工厂：通过 `GatewayBuilder::web_provider_factory` 注入真实注册缝。
#[cfg(test)]
pub(crate) struct StubWebProviderFactory {
    descriptor: stravia_web_access::WebProviderKindDescriptor,
    available: std::sync::Arc<std::sync::atomic::AtomicBool>,
    unavailable_reason: Option<String>,
    adapters: parking_lot::Mutex<
        std::collections::HashMap<
            String,
            std::sync::Arc<dyn stravia_web_access::WebProviderAdapter>,
        >,
    >,
    recorded_outbounds: parking_lot::Mutex<Vec<(String, stravia_web_access::OutboundProxyMode)>>,
}

#[cfg(test)]
impl StubWebProviderFactory {
    pub(crate) fn new(kind: impl Into<String>, search: bool, fetch: bool) -> Self {
        Self {
            descriptor: stravia_web_access::WebProviderKindDescriptor {
                kind: kind.into(),
                capabilities: stravia_web_access::WebProviderCapabilities { search, fetch },
                requires_api_key: true,
                singleton: false,
                allow_delete: true,
            },
            available: std::sync::Arc::new(std::sync::atomic::AtomicBool::new(true)),
            unavailable_reason: None,
            adapters: parking_lot::Mutex::new(std::collections::HashMap::new()),
            recorded_outbounds: parking_lot::Mutex::new(Vec::new()),
        }
    }

    pub(crate) fn with_requires_api_key(mut self, requires: bool) -> Self {
        self.descriptor.requires_api_key = requires;
        self
    }

    pub(crate) fn with_singleton(mut self, singleton: bool) -> Self {
        self.descriptor.singleton = singleton;
        self
    }

    pub(crate) fn with_allow_delete(mut self, allow_delete: bool) -> Self {
        self.descriptor.allow_delete = allow_delete;
        self
    }

    pub(crate) fn with_availability(
        mut self,
        available: std::sync::Arc<std::sync::atomic::AtomicBool>,
        reason: impl Into<String>,
    ) -> Self {
        self.available = available;
        self.unavailable_reason = Some(reason.into());
        self
    }

    pub(crate) fn set_adapter(
        &self,
        provider_id: impl Into<String>,
        adapter: std::sync::Arc<dyn stravia_web_access::WebProviderAdapter>,
    ) {
        self.adapters.lock().insert(provider_id.into(), adapter);
    }

    pub(crate) fn recorded_outbounds(
        &self,
    ) -> Vec<(String, stravia_web_access::OutboundProxyMode)> {
        self.recorded_outbounds.lock().clone()
    }
}

#[cfg(test)]
struct NoopTestAdapter {
    id: String,
    capabilities: stravia_web_access::WebProviderCapabilities,
}

#[cfg(test)]
#[async_trait::async_trait]
impl stravia_web_access::WebProviderAdapter for NoopTestAdapter {
    fn provider_id(&self) -> &str {
        &self.id
    }

    fn supports_search(&self) -> bool {
        self.capabilities.search
    }

    fn supports_fetch(&self) -> bool {
        self.capabilities.fetch
    }

    async fn search(
        &self,
        request: &stravia_web_access::SearchRequest,
    ) -> Result<
        stravia_web_access::AdapterSuccess<stravia_web_access::SearchResponse>,
        stravia_web_access::ProviderFailure,
    > {
        Ok(stravia_web_access::AdapterSuccess::new(
            stravia_web_access::SearchResponse {
                mode: stravia_web_access::SearchMode::Index,
                query: request.query.clone(),
                results: vec![],
                answer: None,
                citations: None,
            },
            None,
        ))
    }

    async fn fetch(
        &self,
        request: &stravia_web_access::FetchRequest,
    ) -> Result<
        stravia_web_access::AdapterSuccess<Vec<stravia_web_access::FetchResult>>,
        stravia_web_access::ProviderFailure,
    > {
        Ok(stravia_web_access::AdapterSuccess::new(
            request
                .urls
                .iter()
                .map(|url| stravia_web_access::FetchResult {
                    url: url.clone(),
                    status: stravia_web_access::FetchStatus::Success,
                    title: None,
                    content: Some("ok".into()),
                    format: Some("markdown".into()),
                    truncated: false,
                    limitations: Vec::new(),
                    error: None,
                })
                .collect(),
            None,
        ))
    }
}

#[cfg(test)]
#[async_trait::async_trait]
impl stravia_web_access::WebProviderFactory for StubWebProviderFactory {
    fn descriptor(&self) -> stravia_web_access::WebProviderKindDescriptor {
        self.descriptor.clone()
    }

    async fn is_available(&self) -> bool {
        self.available.load(std::sync::atomic::Ordering::SeqCst)
    }

    fn unavailable_reason(&self) -> (&'static str, String) {
        (
            "WEB_PROVIDER_UNAVAILABLE",
            self.unavailable_reason
                .clone()
                .unwrap_or_else(|| "stub provider unavailable".into()),
        )
    }

    fn build(
        &self,
        config: &stravia_web_access::WebProviderConfig,
        outbound: stravia_web_access::OutboundProxyMode,
    ) -> Result<
        std::sync::Arc<dyn stravia_web_access::WebProviderAdapter>,
        stravia_web_access::ProviderFailure,
    > {
        self.recorded_outbounds
            .lock()
            .push((config.id.clone(), outbound));
        if let Some(adapter) = self.adapters.lock().get(&config.id).cloned() {
            return Ok(adapter);
        }
        Ok(std::sync::Arc::new(NoopTestAdapter {
            id: config.id.clone(),
            capabilities: self.descriptor.capabilities,
        }))
    }
}
