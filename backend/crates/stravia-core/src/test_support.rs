#[cfg(test)]
#[path = "test_fixture_admin.rs"]
mod fixture_admin;

use sqlx::{PgPool, SqliteConnection, SqlitePool};
use std::fs;
use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering};
use stravia_core_test_support::{self as fixtures, shared_test_cache_root};

/// 仅用于独占测试库的单轮回收断言。用 FrozenTransactionId 表示已老化的正文，
/// 避免其他测试库的长事务压住集群 xmin；引用、脏标和实际 GC 仍走产品路径。
#[cfg(test)]
pub(crate) async fn age_fixture_contents(pool: &PgPool) -> anyhow::Result<()> {
    sqlx::query("UPDATE contents SET created_xid='2'::xid8")
        .execute(pool)
        .await?;
    Ok(())
}

/// 只绑定 Core 自有的迁移路径，不把私有迁移器或网关字段暴露给测试夹具。
#[derive(Default)]
pub struct CoreMigrations;

#[async_trait::async_trait]
impl fixtures::Migrations for CoreMigrations {
    fn cache(&self) -> &fixtures::TemplateCache {
        static CACHE: std::sync::LazyLock<fixtures::TemplateCache> =
            std::sync::LazyLock::new(Default::default);
        &CACHE
    }

    fn sqlite_template_cache_key(&self, version: Option<i64>) -> String {
        crate::migrations::sqlite_template_cache_key(version)
    }
    fn postgres_template_cache_key(&self, version: Option<i64>) -> String {
        crate::migrations::postgres_template_cache_key(version)
    }
    async fn migrate_sqlite_through(
        &self,
        pool: &SqlitePool,
        version: Option<i64>,
    ) -> anyhow::Result<()> {
        crate::migrations::migrate_sqlite_through(pool, version).await
    }
    async fn migrate_postgres_through(
        &self,
        pool: &PgPool,
        version: Option<i64>,
    ) -> anyhow::Result<()> {
        crate::migrations::migrate_postgres_through(pool, version).await
    }
}

pub type IsolatedPostgresSchema = fixtures::IsolatedPostgresSchema<CoreMigrations>;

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

/// Restore a real migrated schema into a new, independently writable database with write leases.
/// Migration/upgrade/restart tests deliberately keep their own initialization paths.
pub async fn migrated_sqlite_pool() -> anyhow::Result<SqlitePool> {
    fixtures::migrated_sqlite_pool(&CoreMigrations).await
}

/// Restore a real migrated schema into a new in-memory SQLite pool without write-lease gating
/// (for storage/query tests that execute direct `sqlx::query` writes against the schema).
pub async fn migrated_sqlite_pool_unleased() -> anyhow::Result<SqlitePool> {
    fixtures::migrated_sqlite_pool_unleased(&CoreMigrations).await
}

/// 从已执行生产迁移与升级钩子的版本前缀模板恢复独立的无写租约内存池。
/// `max_version` 包含在内；若被测对象是该前缀内的升级钩子，应自行仅回放 SQL 再填充旧数据。
pub async fn migrated_sqlite_pool_through(max_version: i64) -> anyhow::Result<SqlitePool> {
    fixtures::migrated_sqlite_pool_through(&CoreMigrations, max_version).await
}

/// 从已执行生产迁移与升级钩子的版本前缀模板恢复独立内存连接。
/// 不能用于准备尚未执行该前缀内升级钩子的旧数据夹具。
pub async fn migrated_sqlite_connection_through(
    max_version: i64,
) -> anyhow::Result<SqliteConnection<'static>> {
    fixtures::migrated_sqlite_connection_through(&CoreMigrations, max_version).await
}

/// Seed a specific SQLite file path with the full migrated schema.
pub async fn seed_sqlite_file_latest(database_path: &Path) -> anyhow::Result<()> {
    fixtures::seed_sqlite_file_latest(&CoreMigrations, database_path).await
}

/// Seed a specific SQLite file path with a real schema migrated through `max_version` (inclusive).
pub async fn seed_sqlite_file_through(
    database_path: &Path,
    max_version: i64,
) -> anyhow::Result<()> {
    fixtures::seed_sqlite_file_through(&CoreMigrations, database_path, max_version).await
}

/// 在当前隔离 schema 中以分块短事务、无 advisory lock 的方式恢复最新 PostgreSQL 迁移模板。
/// 模板由真实 `migrate_postgres` + `pg_dump --inserts`（含 schema 与迁移种子行）生成并跨进程缓存；
/// 若环境中不可用 `pg_dump`，自动回退到真实 `migrate_postgres`。
pub async fn seed_postgres_schema_latest(pool: &PgPool, url: &str) -> anyhow::Result<()> {
    fixtures::seed_postgres_schema_latest(&CoreMigrations, pool, url).await
}

/// 在当前隔离 schema 中恢复迁移到 `max_version`（含）的 PostgreSQL 模板。
/// 与 SQLite 前缀模板相同，已执行前缀内的生产升级钩子，不能用于测试该前缀内的钩子本身。
pub async fn seed_postgres_schema_through(
    pool: &PgPool,
    url: &str,
    max_version: i64,
) -> anyhow::Result<()> {
    fixtures::seed_postgres_schema_through(&CoreMigrations, pool, url, max_version).await
}

/// Seed a fresh `data_dir` SQLite database file from the cross-process migrated template.
/// Does nothing if the database file already exists.
pub async fn seed_sqlite_database(data_dir: &Path) -> anyhow::Result<()> {
    let paths = crate::data_paths::DataPaths::new(data_dir);
    if fs::symlink_metadata(paths.database()).is_ok() {
        return Ok(());
    }
    paths.prepare()?;
    seed_sqlite_file_latest(&paths.database()).await
}

/// Seed a fresh `data_dir` SQLite database file from the cross-process migrated template
/// and open it through the production `db::init_pool` path (WAL, pragmas, write lease).
pub async fn migrated_sqlite_file_pool(data_dir: &Path) -> anyhow::Result<SqlitePool> {
    seed_sqlite_database(data_dir).await?;
    crate::db::init_pool(data_dir).await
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
    if let Ok(meta) = fs::symlink_metadata(&destination) {
        // 仅当目标文件已有实际内容或为符号链接时跳过；`preflight_database` 打开新路径
        // 后会留下 0 字节空文件，但尚未初始化任何表结构。
        if !meta.file_type().is_file() || meta.len() > 0 {
            return;
        }
        let mut wal = destination.as_os_str().to_owned();
        wal.push("-wal");
        if fs::symlink_metadata(&wal).is_ok_and(|wal_meta| wal_meta.len() > 0) {
            return;
        }
        if let Err(error) = fs::remove_file(&destination) {
            tracing::debug!(%error, path = %destination.display(), "skipped replacing empty test SQLite file");
            return;
        }
    }
    if let Err(error) = Box::pin(seed_sqlite_file_latest(&destination)).await {
        tracing::debug!(%error, path = %destination.display(), "skipped test SQLite template seed");
    }
}
