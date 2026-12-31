//! Core 测试夹具。通过迁移接口使用真实升级路径，不反向依赖网关。

use std::collections::HashMap;
use std::fs::{self, File, OpenOptions};
use std::io::{self, Read, Write};
use std::path::{Path, PathBuf};
use std::sync::Arc;

use sha2::{Digest, Sha256};
use sqlx::postgres::{PgConnectOptions, PgPoolOptions};
use sqlx::sqlite::{SqliteOwnedBuf, SqlitePoolOptions};
use sqlx::{PgConnection, PgPool, SqliteConnection, SqlitePool};
use tokio::sync::{Mutex, OnceCell, Semaphore};

/// 限制单进程内同时向 PostgreSQL 导入分块模板的并发数：每块至多 15 条 DDL（约 30-40 把对象锁），
/// 上限 16 既充分并行又不超出连接池预算，且远低于默认 6,400 全局锁槽。
static PG_SCHEMA_SEED_SEMAPHORE: Semaphore = Semaphore::const_new(16);

/// 限制单进程内同时执行 `DROP SCHEMA CASCADE` 的并发数：单次级联删表瞬时锁定约 350 个对象，
/// 上限 4 将删表峰值锁槽控制在 ~1,600（与分块导入合计 ~2,200 << 6,400），消除 `53200 out of shared memory`。
static PG_SCHEMA_DROP_SEMAPHORE: Semaphore = Semaphore::const_new(4);

/// 由隔离 HTTP 测试显式启用，走真实 Agent、ModelTurn、路由和计费链。
pub fn accounting_agent() -> stravia_runtime_contract::agent::AgentDefinitionSpec {
    use std::time::Duration;
    use stravia_runtime_contract::agent::*;
    AgentDefinitionSpec {
        id: AgentDefinitionId::new("accounting"),
        slug: AgentSlug::new("accounting"),
        revision: 1,
        description: "Test billed execution".into(),
        instructions: "Answer concisely.".into(),
        output_schema: None,
        tools: vec![],
        budgets: AgentBudgets {
            total_wall_time: Duration::from_secs(60),
            working_wall_time: Duration::from_secs(50),
            model_turns: 2,
            tool_calls: None,
            tool_parallelism: None,
            concurrent_runs: None,
            total_tokens: None,
            finalization_tokens: None,
        },
        artifact_policy: ArtifactPolicy {
            max_artifacts: 1,
            max_bytes: 1024,
            allowed_mime_types: vec!["text/plain".into()],
        },
        repair_attempts: 0,
        exposure: AgentDefinitionExposure::Public,
    }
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

type PrefixPgTemplates = Mutex<HashMap<i64, Arc<OnceCell<Arc<str>>>>>;

/// 进程内模板按迁移器隔离，避免同版本号的不同迁移集误用彼此的快照。
#[derive(Default)]
pub struct TemplateCache {
    sqlite: OnceCell<Arc<[u8]>>,
    sqlite_prefixes: Mutex<HashMap<i64, Arc<[u8]>>>,
    postgres: OnceCell<Arc<str>>,
    postgres_prefixes: PrefixPgTemplates,
}

/// 真实升级钩子留在 Core，模板构建与数据库复制不在调用方重复单态化。
#[async_trait::async_trait]
pub trait Migrations: Sync {
    fn cache(&self) -> &TemplateCache;
    fn sqlite_template_cache_key(&self, version: Option<i64>) -> String;
    fn postgres_template_cache_key(&self, version: Option<i64>) -> String;
    async fn migrate_sqlite_through(
        &self,
        pool: &SqlitePool,
        version: Option<i64>,
    ) -> anyhow::Result<()>;
    async fn migrate_postgres_through(
        &self,
        pool: &PgPool,
        version: Option<i64>,
    ) -> anyhow::Result<()>;
}

async fn build_sqlite_template_bytes(
    migrations: &dyn Migrations,
    max_version: Option<i64>,
) -> anyhow::Result<Arc<[u8]>> {
    let pool = SqlitePoolOptions::new()
        .max_connections(1)
        .connect("sqlite::memory:")
        .await?;
    migrations
        .migrate_sqlite_through(&pool, max_version)
        .await?;
    let bytes = {
        let mut connection = pool.acquire().await?;
        connection.serialize(None).await?.to_vec()
    };
    pool.close().await;
    Ok(Arc::from(bytes))
}

async fn load_or_build_sqlite_template(
    migrations: &dyn Migrations,
    max_version: Option<i64>,
) -> anyhow::Result<Arc<[u8]>> {
    cached_sqlite_template(
        migrations.sqlite_template_cache_key(max_version),
        build_sqlite_template_bytes(migrations, max_version),
    )
    .await
}

/// 同一迁移指纹仅构建一次；调用方负责区分迁移后处理逻辑。
pub async fn cached_sqlite_template(
    key: String,
    build: impl Future<Output = anyhow::Result<Arc<[u8]>>>,
) -> anyhow::Result<Arc<[u8]>> {
    anyhow::ensure!(!key.is_empty() && key.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-'));
    let Some(root) = shared_test_cache_root() else {
        return build.await;
    };
    let cache_dir = root.join("sqlite-templates");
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

    let bytes = build.await?;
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

async fn sqlite_template_bytes(
    migrations: &dyn Migrations,
    max_version: Option<i64>,
) -> anyhow::Result<Arc<[u8]>> {
    match max_version {
        None => migrations
            .cache()
            .sqlite
            .get_or_try_init(|| Box::pin(load_or_build_sqlite_template(migrations, None)))
            .await
            .cloned(),
        Some(limit) => {
            let cache = &migrations.cache().sqlite_prefixes;
            if let Some(existing) = cache.lock().await.get(&limit).cloned() {
                return Ok(existing);
            }
            let built = Box::pin(load_or_build_sqlite_template(migrations, Some(limit))).await?;
            cache.lock().await.insert(limit, Arc::clone(&built));
            Ok(built)
        }
    }
}

/// Restore a real migrated schema into a new, independently writable database with write leases.
/// Migration/upgrade/restart tests deliberately keep their own initialization paths.
pub async fn migrated_sqlite_pool(migrations: &dyn Migrations) -> anyhow::Result<SqlitePool> {
    Box::pin(async {
        let template = sqlite_template_bytes(migrations, None).await?;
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
pub async fn migrated_sqlite_pool_unleased(
    migrations: &dyn Migrations,
) -> anyhow::Result<SqlitePool> {
    migrated_sqlite_pool_with_limit(migrations, None).await
}

/// 从已执行生产迁移与升级钩子的版本前缀模板恢复独立的无写租约内存池。
/// `max_version` 包含在内；若被测对象是该前缀内的升级钩子，应自行仅回放 SQL 再填充旧数据。
pub async fn migrated_sqlite_pool_through(
    migrations: &dyn Migrations,
    max_version: i64,
) -> anyhow::Result<SqlitePool> {
    migrated_sqlite_pool_with_limit(migrations, Some(max_version)).await
}

/// 从已执行生产迁移与升级钩子的版本前缀模板恢复独立内存连接。
/// 不能用于准备尚未执行该前缀内升级钩子的旧数据夹具。
pub async fn migrated_sqlite_connection_through(
    migrations: &dyn Migrations,
    max_version: i64,
) -> anyhow::Result<SqliteConnection<'static>> {
    Box::pin(async move {
        let template = sqlite_template_bytes(migrations, Some(max_version)).await?;
        let mut connection = SqliteConnection::connect("sqlite::memory:").await?;
        connection
            .deserialize(None, SqliteOwnedBuf::try_from(template.as_ref())?, false)
            .await?;
        Ok(connection)
    })
    .await
}

async fn migrated_sqlite_pool_with_limit(
    migrations: &dyn Migrations,
    max_version: Option<i64>,
) -> anyhow::Result<SqlitePool> {
    Box::pin(async move {
        let template = sqlite_template_bytes(migrations, max_version).await?;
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

async fn seed_sqlite_file(
    migrations: &dyn Migrations,
    destination: &Path,
    max_version: Option<i64>,
) -> anyhow::Result<()> {
    if fs::symlink_metadata(destination).is_ok() {
        return Ok(());
    }
    let template = sqlite_template_bytes(migrations, max_version).await?;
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

/// Seed a specific SQLite file path with the full migrated schema.
pub async fn seed_sqlite_file_latest(
    migrations: &dyn Migrations,
    database_path: &Path,
) -> anyhow::Result<()> {
    seed_sqlite_file(migrations, database_path, None).await
}

/// Seed a specific SQLite file path with a real schema migrated through `max_version` (inclusive).
pub async fn seed_sqlite_file_through(
    migrations: &dyn Migrations,
    database_path: &Path,
    max_version: i64,
) -> anyhow::Result<()> {
    seed_sqlite_file(migrations, database_path, Some(max_version)).await
}

fn strip_options_from_pg_url(url: &str) -> String {
    let Ok(mut parsed) = url::Url::parse(url) else {
        return url.to_owned();
    };
    let pairs: Vec<(String, String)> = parsed
        .query_pairs()
        .filter(|(key, _)| key != "options")
        .map(|(key, value)| (key.into_owned(), value.into_owned()))
        .collect();
    if pairs.is_empty() {
        parsed.set_query(None);
    } else {
        let mut query = parsed.query_pairs_mut();
        query.clear();
        for (key, value) in pairs {
            query.append_pair(&key, &value);
        }
    }
    parsed.into()
}

fn sanitize_pg_dump_schema_ddl(raw: &str, template_schema: &str) -> String {
    let quoted_prefix = format!("\"{template_schema}\".");
    let plain_prefix = format!("{template_schema}.");
    let create_plain = format!("CREATE SCHEMA {template_schema};");
    let create_quoted = format!("CREATE SCHEMA \"{template_schema}\";");
    let mut cleaned = String::with_capacity(raw.len());
    for line in raw.lines() {
        let trimmed = line.trim();
        if trimmed.is_empty()
            || trimmed.starts_with("--")
            || trimmed.starts_with('\\')
            || trimmed.starts_with("SELECT pg_catalog.set_config('search_path'")
            || trimmed == create_plain
            || trimmed == create_quoted
            || (trimmed.starts_with("SET ") && trimmed.ends_with(';'))
        {
            continue;
        }
        let line = line.replace(&quoted_prefix, "").replace(&plain_prefix, "");
        cleaned.push_str(&line);
        cleaned.push('\n');
    }
    cleaned
}

async fn build_postgres_template_sql(
    migrations: &dyn Migrations,
    url: &str,
    max_version: Option<i64>,
) -> anyhow::Result<Arc<str>> {
    let base_url = strip_options_from_pg_url(url);
    let tpl_schema = format!("_stravia_pg_tpl_{}", uuid::Uuid::new_v4().simple());
    {
        let mut admin = PgConnection::connect(&base_url).await?;
        sqlx::query(sqlx::AssertSqlSafe(format!("CREATE SCHEMA {tpl_schema}")))
            .execute(&mut admin)
            .await?;
        admin.close().await?;
    }

    let build_result: anyhow::Result<Arc<str>> = async {
        let options: PgConnectOptions = base_url.parse()?;
        let pool = PgPoolOptions::new()
            .max_connections(1)
            .connect_with(options.options([
                ("search_path", tpl_schema.as_str()),
                ("synchronous_commit", "off"),
            ]))
            .await?;
        let migrate_result = migrations
            .migrate_postgres_through(&pool, max_version)
            .await;
        pool.close().await;
        migrate_result?;

        let dump_url = base_url.clone();
        let dump_schema = tpl_schema.clone();
        let output = tokio::task::spawn_blocking(move || {
            std::process::Command::new("pg_dump")
                .arg("--inserts")
                .arg("--no-owner")
                .arg("--no-privileges")
                .arg("--no-comments")
                .arg("--schema")
                .arg(&dump_schema)
                .arg("--dbname")
                .arg(&dump_url)
                .output()
        })
        .await??;
        anyhow::ensure!(
            output.status.success(),
            "pg_dump failed ({}): {}",
            output.status,
            String::from_utf8_lossy(&output.stderr)
        );
        let raw_dump = String::from_utf8(output.stdout)?;
        let script = sanitize_pg_dump_schema_ddl(&raw_dump, &tpl_schema);
        Ok(Arc::from(script))
    }
    .await;

    drop_schema_best_effort(&base_url, &tpl_schema).await;
    build_result
}

async fn load_or_build_postgres_template(
    migrations: &dyn Migrations,
    url: &str,
    max_version: Option<i64>,
) -> anyhow::Result<Arc<str>> {
    let Some(root) = shared_test_cache_root() else {
        return build_postgres_template_sql(migrations, url, max_version).await;
    };
    let cache_dir = root.join("pg-templates");
    let key = migrations.postgres_template_cache_key(max_version);
    let sql_path = cache_dir.join(format!("v2-{key}.sql"));
    let sha_path = cache_dir.join(format!("v2-{key}.sha256"));
    let lock_path = cache_dir.join(format!("v2-{key}.lock"));

    let read_hit = {
        let sql_path = sql_path.clone();
        let sha_path = sha_path.clone();
        let lock_path = lock_path.clone();
        tokio::task::spawn_blocking(move || -> io::Result<Option<Arc<[u8]>>> {
            let Some(lock_file) = open_lock_file(&lock_path, false)? else {
                return Ok(None);
            };
            lock_file.lock_shared()?;
            read_verified_template(&sql_path, &sha_path)
        })
        .await
    };
    if let Ok(Ok(Some(bytes))) = read_hit
        && let Ok(text) = std::str::from_utf8(&bytes)
    {
        return Ok(Arc::from(text));
    }

    let exclusive = {
        let cache_dir = cache_dir.clone();
        let sql_path = sql_path.clone();
        let sha_path = sha_path.clone();
        let lock_path = lock_path.clone();
        tokio::task::spawn_blocking(move || -> io::Result<(File, Option<Arc<[u8]>>)> {
            ensure_private_dir(&cache_dir)?;
            let lock_file = open_lock_file(&lock_path, true)?.expect("created lock file");
            lock_file.lock()?;
            let existing = read_verified_template(&sql_path, &sha_path)?;
            Ok((lock_file, existing))
        })
        .await
    };
    let lock_file = match exclusive {
        Ok(Ok((_lock, Some(bytes)))) => {
            if let Ok(text) = std::str::from_utf8(&bytes) {
                return Ok(Arc::from(text));
            }
            None
        }
        Ok(Ok((lock_file, None))) => Some(lock_file),
        Ok(Err(error)) => {
            tracing::debug!(%error, "PostgreSQL test template cache unavailable");
            None
        }
        Err(error) => {
            tracing::debug!(%error, "PostgreSQL test template lock worker failed");
            None
        }
    };

    let sql = build_postgres_template_sql(migrations, url, max_version).await?;
    if let Some(lock_file) = lock_file {
        let published = Arc::clone(&sql);
        match tokio::task::spawn_blocking(move || {
            let result = publish_template(&cache_dir, &sql_path, &sha_path, published.as_bytes());
            drop(lock_file);
            result
        })
        .await
        {
            Ok(Ok(())) => {}
            Ok(Err(error)) => tracing::debug!(%error, "cannot persist PostgreSQL test template"),
            Err(error) => tracing::debug!(%error, "PostgreSQL test template publisher failed"),
        }
    }
    Ok(sql)
}

async fn postgres_template_sql(
    migrations: &dyn Migrations,
    url: &str,
    max_version: Option<i64>,
) -> anyhow::Result<Arc<str>> {
    match max_version {
        None => migrations
            .cache()
            .postgres
            .get_or_try_init(|| Box::pin(load_or_build_postgres_template(migrations, url, None)))
            .await
            .cloned(),
        Some(limit) => {
            let map = &migrations.cache().postgres_prefixes;
            let cell = {
                let mut guard = map.lock().await;
                Arc::clone(
                    guard
                        .entry(limit)
                        .or_insert_with(|| Arc::new(OnceCell::new())),
                )
            };
            cell.get_or_try_init(|| {
                Box::pin(load_or_build_postgres_template(
                    migrations,
                    url,
                    Some(limit),
                ))
            })
            .await
            .cloned()
        }
    }
}

fn parse_pg_dollar_tag(bytes: &[u8]) -> Option<&[u8]> {
    if bytes.first() != Some(&b'$') {
        return None;
    }
    if bytes.get(1) == Some(&b'$') {
        return Some(&bytes[..2]);
    }
    let first = *bytes.get(1)?;
    if !(first.is_ascii_alphabetic() || first == b'_') {
        return None;
    }
    let mut index = 2;
    while let Some(&byte) = bytes.get(index) {
        if byte == b'$' {
            return Some(&bytes[..=index]);
        }
        if !(byte.is_ascii_alphanumeric() || byte == b'_') {
            return None;
        }
        index += 1;
    }
    None
}

/// 将 `pg_dump` 生成的 SQL 模板按顶层 `;` 切分为固定语句数的短事务块，
/// 避免单事务内累积 ~350 把 `AccessExclusiveLock` 与失效队列开销。
fn split_pg_template_chunks(sql: &str, statements_per_chunk: usize) -> Vec<&str> {
    let limit = statements_per_chunk.max(1);
    let bytes = sql.as_bytes();
    let len = bytes.len();
    let mut chunks = Vec::new();
    let mut chunk_start = 0usize;
    let mut stmt_count = 0usize;
    let mut i = 0usize;

    while i < len {
        let byte = bytes[i];
        // 行注释 `-- ...`
        if byte == b'-' && i + 1 < len && bytes[i + 1] == b'-' {
            i += 2;
            while i < len && bytes[i] != b'\n' {
                i += 1;
            }
            continue;
        }
        // 嵌套块注释 `/* ... */`
        if byte == b'/' && i + 1 < len && bytes[i + 1] == b'*' {
            let mut depth = 1usize;
            i += 2;
            while i < len && depth > 0 {
                if bytes[i] == b'/' && i + 1 < len && bytes[i + 1] == b'*' {
                    depth += 1;
                    i += 2;
                } else if bytes[i] == b'*' && i + 1 < len && bytes[i + 1] == b'/' {
                    depth -= 1;
                    i += 2;
                } else {
                    i += 1;
                }
            }
            continue;
        }
        // 转义字符串 `E'...'` / `e'...'`
        if (byte == b'E' || byte == b'e')
            && i + 1 < len
            && bytes[i + 1] == b'\''
            && (i == 0 || !(bytes[i - 1].is_ascii_alphanumeric() || bytes[i - 1] == b'_'))
        {
            i += 2;
            while i < len {
                if bytes[i] == b'\\' {
                    i = (i + 2).min(len);
                } else if bytes[i] == b'\'' {
                    if i + 1 < len && bytes[i + 1] == b'\'' {
                        i += 2;
                    } else {
                        i += 1;
                        break;
                    }
                } else {
                    i += 1;
                }
            }
            continue;
        }
        // 标准单引号字符串 `'...'`
        if byte == b'\'' {
            i += 1;
            while i < len {
                if bytes[i] == b'\'' {
                    if i + 1 < len && bytes[i + 1] == b'\'' {
                        i += 2;
                    } else {
                        i += 1;
                        break;
                    }
                } else {
                    i += 1;
                }
            }
            continue;
        }
        // 双引号标识符 `"..."`
        if byte == b'"' {
            i += 1;
            while i < len {
                if bytes[i] == b'"' {
                    if i + 1 < len && bytes[i + 1] == b'"' {
                        i += 2;
                    } else {
                        i += 1;
                        break;
                    }
                } else {
                    i += 1;
                }
            }
            continue;
        }
        // 美元引号字符串 `$$...$$` / `$tag$...$tag$`
        if byte == b'$'
            && let Some(tag) = parse_pg_dollar_tag(&bytes[i..])
        {
            i += tag.len();
            while i + tag.len() <= len {
                if &bytes[i..i + tag.len()] == tag {
                    i += tag.len();
                    break;
                }
                i += 1;
            }
            continue;
        }
        if byte == b';' {
            i += 1;
            stmt_count += 1;
            if stmt_count >= limit {
                let slice = sql[chunk_start..i].trim();
                if !slice.is_empty() {
                    chunks.push(slice);
                }
                chunk_start = i;
                stmt_count = 0;
            }
            continue;
        }
        i += 1;
    }

    let tail = sql[chunk_start..].trim();
    if !tail.is_empty() {
        chunks.push(tail);
    }
    chunks
}

async fn seed_postgres_schema_with_limit(
    migrations: &dyn Migrations,
    pool: &PgPool,
    url: &str,
    max_version: Option<i64>,
) -> anyhow::Result<()> {
    let template = match postgres_template_sql(migrations, url, max_version).await {
        Ok(template) => template,
        Err(error) => {
            tracing::debug!(%error, "falling back to direct PostgreSQL migration for test schema");
            return migrations.migrate_postgres_through(pool, max_version).await;
        }
    };
    let _permit = PG_SCHEMA_SEED_SEMAPHORE.acquire().await?;
    let mut conn = pool.acquire().await?;
    let schema: String = sqlx::query_scalar("SELECT current_schema()")
        .fetch_one(&mut *conn)
        .await?;
    anyhow::ensure!(
        schema != "public",
        "refusing to seed PostgreSQL test template into public schema"
    );
    let prefix = format!(
        "SET LOCAL search_path TO \"{schema}\";\nSET LOCAL synchronous_commit = off;\nSET LOCAL check_function_bodies = false;\n"
    );
    for chunk in split_pg_template_chunks(&template, 15) {
        let mut tx = conn.begin().await?;
        let mut script = String::with_capacity(prefix.len() + chunk.len());
        script.push_str(&prefix);
        script.push_str(chunk);
        sqlx::raw_sql(sqlx::AssertSqlSafe(script))
            .execute(&mut *tx)
            .await?;
        tx.commit().await?;
    }
    Ok(())
}

/// 在当前隔离 schema 中以分块短事务、无 advisory lock 的方式恢复最新 PostgreSQL 迁移模板。
/// 模板由真实 `migrate_postgres` + `pg_dump --inserts`（含 schema 与迁移种子行）生成并跨进程缓存；
/// 若环境中不可用 `pg_dump`，自动回退到真实 `migrate_postgres`。
pub async fn seed_postgres_schema_latest(
    migrations: &dyn Migrations,
    pool: &PgPool,
    url: &str,
) -> anyhow::Result<()> {
    seed_postgres_schema_with_limit(migrations, pool, url, None).await
}

/// 在当前隔离 schema 中恢复迁移到 `max_version`（含）的 PostgreSQL 模板。
/// 与 SQLite 前缀模板相同，已执行前缀内的生产升级钩子，不能用于测试该前缀内的钩子本身。
pub async fn seed_postgres_schema_through(
    migrations: &dyn Migrations,
    pool: &PgPool,
    url: &str,
    max_version: i64,
) -> anyhow::Result<()> {
    seed_postgres_schema_with_limit(migrations, pool, url, Some(max_version)).await
}

/// 在隔离 PostgreSQL schema 中快速建库并在结束时清理，不长期占用额外 admin 连接。
pub struct IsolatedPostgresSchema<M> {
    migrations: std::marker::PhantomData<M>,
    pub pool: PgPool,
    schema: String,
    base_url: String,
}

impl<M: Migrations + Default> IsolatedPostgresSchema<M> {
    /// 创建隔离 schema 并填充最新迁移模板。
    pub async fn connect_latest(
        url: &str,
        prefix: &str,
        max_connections: u32,
    ) -> anyhow::Result<Self> {
        Self::connect_with_limit(url, prefix, None, max_connections).await
    }

    /// 创建隔离 schema 并填充迁移至 `max_version`（含）的前缀模板。
    pub async fn connect_through(
        url: &str,
        prefix: &str,
        max_version: i64,
        max_connections: u32,
    ) -> anyhow::Result<Self> {
        Self::connect_with_limit(url, prefix, Some(max_version), max_connections).await
    }

    async fn connect_with_limit(
        url: &str,
        prefix: &str,
        max_version: Option<i64>,
        max_connections: u32,
    ) -> anyhow::Result<Self> {
        let base_url = strip_options_from_pg_url(url);
        let schema = format!("{prefix}_{}", uuid::Uuid::new_v4().simple());
        {
            let mut admin = PgConnection::connect(&base_url).await?;
            sqlx::query(sqlx::AssertSqlSafe(format!("CREATE SCHEMA {schema}")))
                .execute(&mut admin)
                .await?;
            admin.close().await?;
        }
        let options: PgConnectOptions = base_url.parse()?;
        // 仅作用于隔离测试 schema：关闭单事务物理 WAL fsync 等待（MVCC 可见性、锁、隔离级别、约束与触发器完全不变）。
        let pool = match PgPoolOptions::new()
            .max_connections(max_connections)
            .connect_with(options.options([
                ("search_path", schema.as_str()),
                ("synchronous_commit", "off"),
            ]))
            .await
        {
            Ok(pool) => pool,
            Err(error) => {
                drop_schema_best_effort(&base_url, &schema).await;
                return Err(error.into());
            }
        };
        if let Err(error) =
            seed_postgres_schema_with_limit(&M::default(), &pool, &base_url, max_version).await
        {
            pool.close().await;
            drop_schema_best_effort(&base_url, &schema).await;
            return Err(error);
        }
        Ok(Self {
            migrations: std::marker::PhantomData,
            pool,
            schema,
            base_url,
        })
    }

    pub fn schema(&self) -> &str {
        &self.schema
    }

    /// 返回携带 `-csearch_path=<schema>` 的连接串，供测试重连隔离 schema。
    pub fn isolated_url(&self) -> anyhow::Result<String> {
        let mut parsed = url::Url::parse(&self.base_url)?;
        parsed.query_pairs_mut().append_pair(
            "options",
            &format!("-csearch_path={} -csynchronous_commit=off", self.schema),
        );
        Ok(parsed.into())
    }

    /// 关闭测试池并删除隔离 schema。
    pub async fn close(self) -> anyhow::Result<()> {
        self.pool.close().await;
        drop_schema(&self.base_url, &self.schema).await
    }
}

async fn drop_schema(base_url: &str, schema: &str) -> anyhow::Result<()> {
    let _permit = PG_SCHEMA_DROP_SEMAPHORE.acquire().await?;
    let mut admin = PgConnection::connect(base_url).await?;
    let drop_res = sqlx::query(sqlx::AssertSqlSafe(format!(
        "DROP SCHEMA IF EXISTS {schema} CASCADE"
    )))
    .execute(&mut admin)
    .await;
    let close_res = admin.close().await;
    drop_res?;
    close_res?;
    Ok(())
}

async fn drop_schema_best_effort(base_url: &str, schema: &str) {
    if let Err(error) = drop_schema(base_url, schema).await {
        tracing::warn!(%error, schema, "failed to clean up PostgreSQL test schema");
    }
}

/// 测试用外部 Web Provider 工厂：通过 `GatewayBuilder::web_provider_factory` 注入真实注册缝。
pub struct StubWebProviderFactory {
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

impl StubWebProviderFactory {
    pub fn new(kind: impl Into<String>, search: bool, fetch: bool) -> Self {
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

    pub fn with_requires_api_key(mut self, requires: bool) -> Self {
        self.descriptor.requires_api_key = requires;
        self
    }

    pub fn with_singleton(mut self, singleton: bool) -> Self {
        self.descriptor.singleton = singleton;
        self
    }

    pub fn with_allow_delete(mut self, allow_delete: bool) -> Self {
        self.descriptor.allow_delete = allow_delete;
        self
    }

    pub fn with_availability(
        mut self,
        available: std::sync::Arc<std::sync::atomic::AtomicBool>,
        reason: impl Into<String>,
    ) -> Self {
        self.available = available;
        self.unavailable_reason = Some(reason.into());
        self
    }

    pub fn set_adapter(
        &self,
        provider_id: impl Into<String>,
        adapter: std::sync::Arc<dyn stravia_web_access::WebProviderAdapter>,
    ) {
        self.adapters.lock().insert(provider_id.into(), adapter);
    }

    pub fn recorded_outbounds(&self) -> Vec<(String, stravia_web_access::OutboundProxyMode)> {
        self.recorded_outbounds.lock().clone()
    }
}

struct NoopTestAdapter {
    id: String,
    capabilities: stravia_web_access::WebProviderCapabilities,
}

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

/// Decompresses a zstd-compressed observation trace file in integration tests.
pub fn decode_zstd_bytes(raw: &[u8]) -> std::io::Result<Vec<u8>> {
    zstd::decode_all(raw)
}

/// 用原迁移器生成旧版契约或前缀迁移模板。与 v2 共用测试实例，不共用表。
#[cfg(feature = "pg18")]
pub async fn legacy_postgres_db(
    migrations: &impl Migrations,
    version: Option<i64>,
) -> anyhow::Result<stravia_db::test_harness::IsolatedTestDb> {
    use stravia_db::test_harness::TemplateDb;
    use stravia_runtime_contract::db::DbError;
    let key = migrations.postgres_template_cache_key(version);
    let template = TemplateDb::legacy_shared(&key, |db| async move {
        let pool = PgPool::from_native(db.primary().clone());
        migrations
            .migrate_postgres_through(&pool, version)
            .await
            .map_err(|err| DbError::Connection(format!("legacy template migration: {err:#}")))
    })
    .await?;
    clone_legacy_template(template).await
}

#[cfg(feature = "pg18")]
async fn clone_legacy_template(
    template: Arc<stravia_db::test_harness::TemplateDb>,
) -> anyhow::Result<stravia_db::test_harness::IsolatedTestDb> {
    let isolated = template.clone_isolated().await;
    // 最后一个并发克隆完成后才回收模板，避免共享 CI 实例残留升级夹具。
    template.drop_template().await?;
    Ok(isolated?)
}

/// 基于 `stravia-db::test_harness` 的 PostgreSQL 18 Clean-Slate v2 测试数据库句柄（Layer 1–3）。
///
/// 与既有 SQLite / 106 迁移 [`IsolatedPostgresSchema`] 并行共存，供后续 `PR-2.x` 按域渐进切入，
/// 不修改任何历史测试夹具行为。
#[cfg(feature = "pg18")]
pub struct Pg18V2TestDb {
    isolated: stravia_db::test_harness::IsolatedTestDb,
}

/// 在共享测试实例的独立空库中完成升级，验证业务行为后回收目标库。
#[cfg(feature = "pg18")]
pub async fn upgrade_legacy_postgres(
    source: &stravia_db::test_harness::IsolatedTestDb,
    verify: impl AsyncFnOnce(&stravia_db::DbPool) -> anyhow::Result<()>,
) -> anyhow::Result<()> {
    use stravia_db::test_harness::TemplateDb;
    use stravia_v1_to_v2::{MigrationSource, Progress, migrate_and_verify};
    // 迁移器要求目标为空，不能使用已经应用 v2 基线的模板。
    let template = TemplateDb::legacy_shared("empty-upgrade-target", |_| async { Ok(()) }).await?;
    let target = clone_legacy_template(template).await?;
    let result = async {
        migrate_and_verify(
            MigrationSource::Postgres(source.database_url()),
            target.database_url(),
            &mut Progress::new(&std::sync::atomic::AtomicBool::new(false), |_| {}),
        )
        .await?;
        verify(target.pool()).await
    }
    .await;
    target.cleanup().await?;
    result
}

#[cfg(feature = "pg18")]
impl Pg18V2TestDb {
    /// 基于指定 PG 18 管理连接串，从进程级 [`stravia_db::test_harness::TemplateDb`] 瞬时克隆独立 v2 测试库。
    pub async fn clone_from_admin_url(admin_url: &str, extra_sql: &[&str]) -> anyhow::Result<Self> {
        let template =
            stravia_db::test_harness::TemplateDb::get_or_create(admin_url, extra_sql).await?;
        let isolated = template.clone_isolated().await?;
        Ok(Self { isolated })
    }

    /// 从共享模板克隆独立数据库。测试结束时显式调用 [`Self::cleanup`]。
    pub async fn open_from_env_or_local(extra_sql: &[&str]) -> anyhow::Result<Self> {
        let template = stravia_db::test_harness::TemplateDb::shared(extra_sql).await?;
        let isolated = template.clone_isolated().await?;
        Ok(Self { isolated })
    }

    pub fn pool(&self) -> &stravia_db::DbPool {
        self.isolated.pool()
    }

    pub fn database_name(&self) -> &str {
        self.isolated.database_name()
    }

    pub fn database_url(&self) -> &str {
        self.isolated.database_url()
    }

    /// 开启 Layer 3 单连接强制回滚事务（不暴露 `commit()`）。
    pub async fn begin_rollback_tx(
        &self,
    ) -> anyhow::Result<stravia_db::test_harness::RollbackTestTx<'_>> {
        Ok(self.isolated.begin_rollback_tx().await?)
    }

    /// 显式关闭隔离库并删除数据库，其他用例仍可复用同一模板。
    pub async fn cleanup(self) -> anyhow::Result<()> {
        self.isolated.cleanup().await?;
        Ok(())
    }
}

#[cfg(test)]
mod pg_template_chunk_tests {
    use super::split_pg_template_chunks;

    #[test]
    fn split_pg_template_chunks_respects_quotes_dollar_bodies_and_comments() {
        let sql = "\
-- comment with ; ignored
CREATE FUNCTION f() RETURNS trigger LANGUAGE plpgsql AS $_$
BEGIN
    PERFORM 1;
    PERFORM 2;
END;
$_$;
INSERT INTO settings (name, value) VALUES ('a', 'semi; ''inside'';');
INSERT INTO settings (name, value) VALUES ('b', E'escaped\\'semi;\\nline');
/* nested /* ; */ ; */
CREATE TABLE \"weird;name\" (id integer);
";
        let chunks = split_pg_template_chunks(sql, 2);
        assert_eq!(chunks.len(), 2);
        assert!(chunks[0].contains("PERFORM 2;"));
        assert!(chunks[0].contains("'semi; ''inside'';'"));
        assert!(chunks[1].contains("E'escaped\\'semi;\\nline'"));
        assert!(chunks[1].contains("CREATE TABLE \"weird;name\" (id integer);"));
    }
}
