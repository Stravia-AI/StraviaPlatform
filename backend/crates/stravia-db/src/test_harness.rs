//! 三层 PostgreSQL 18 测试夹具（零额外 crates.io 依赖，通过 `test-harness` feature 按需启用）。
//!
//! 分层模型（对齐规格书 §5.1）：
//! - **Layer 1（[`TemplateDb`]）**：按 `schema_hash` 初始化模板库；一次性集群可跨进程复用
//!   （默认内置 `C.UTF-8` + 社区版迁移 + 可选扩展 SQL），同进程内复用于所有用例；
//! - **Layer 2（[`IsolatedTestDb`]）**：通过 `CREATE DATABASE ... WITH TEMPLATE ... STRATEGY = FILE_COPY`
//!   为需要真实并发、多连接、DDL、分区或 `LISTEN/NOTIFY` 的测试瞬时克隆隔离数据库，支持显式
//!   [`IsolatedTestDb::cleanup`] 及 `Drop` 兜底异步回收；
//! - **Layer 3（[`RollbackTestTx`]）**：为单连接单元测试提供强制回滚事务助手（不暴露 `commit()`），
//!   结束或 Drop 时自动 `ROLLBACK`，毫秒级零状态污染。
//!
//! 安全要点：
//! - 所有数据库标识符经过严格白名单校验与双引号转义，杜绝 SQL 注入；
//! - 严禁硬编码密码或写死 `/tmp` 路径：可选隔离实例引导 [`LocalPg18Cluster`] 通过
//!   `STRAVIA_TEST_PG_BIN`（或 `PATH`）与 `std::env::temp_dir()` 创建私有 Unix Socket 目录运行，
//!   并在 `Drop` 时自动 `pg_ctl -m fast stop` 与目录清理。

use std::collections::HashMap;
use std::fmt;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::{Arc, OnceLock};

use sha2::{Digest, Sha256};
use sqlx::{Connection, PgConnection};
use sqlx_pg as sqlx;
use stravia_runtime_contract::db::{DbError, DbRow, DbValue, ExtensionTx};
use tokio::sync::{Mutex as AsyncMutex, RwLock as AsyncRwLock};
use url::Url;
use uuid::Uuid;

use crate::baseline::{CE_MIGRATIONS, apply_ce_baseline, validate_sql_identifier};
use crate::config::{DbConnectProfile, PgPoolConfig, redact_url};
use crate::extension_tx::{PgExtensionTx, map_sqlx_error};
use crate::pool::DbPool;

const TEMPLATE_DB_PREFIX: &str = "stravia_tpl_";
const ISOLATED_DB_PREFIX: &str = "stravia_iso_";

type TemplateKey = (String, String);
type KeyLockMap = HashMap<TemplateKey, Arc<AsyncMutex<()>>>;

struct TemplateRegistry {
    cached: std::sync::Mutex<HashMap<TemplateKey, Arc<TemplateDb>>>,
    init_locks: std::sync::Mutex<KeyLockMap>,
}

impl TemplateRegistry {
    fn new() -> Self {
        Self {
            cached: std::sync::Mutex::new(HashMap::new()),
            init_locks: std::sync::Mutex::new(HashMap::new()),
        }
    }

    fn get_cached(&self, key: &(String, String)) -> Option<Arc<TemplateDb>> {
        self.cached
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .get(key)
            .cloned()
    }

    fn key_lock(&self, key: &(String, String)) -> Arc<AsyncMutex<()>> {
        let mut locks = self.init_locks.lock().unwrap_or_else(|p| p.into_inner());
        Arc::clone(
            locks
                .entry(key.clone())
                .or_insert_with(|| Arc::new(AsyncMutex::new(()))),
        )
    }

    fn insert_cached(&self, key: (String, String), tpl: Arc<TemplateDb>) {
        self.cached
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .insert(key, tpl);
    }

    fn remove_if_last_holder(&self, key: &(String, String), handle: &Arc<TemplateDb>) -> bool {
        let mut cached = self.cached.lock().unwrap_or_else(|p| p.into_inner());
        match cached.get(key) {
            Some(existing) if Arc::ptr_eq(existing, handle) => {
                // 仅剩 registry 缓存与当前 handle（strong_count == 2）时才安全摘除并删库。
                if Arc::strong_count(handle) <= 2 {
                    cached.remove(key);
                    true
                } else {
                    false
                }
            }
            _ => Arc::strong_count(handle) == 1,
        }
    }
}

static TEMPLATE_REGISTRY: OnceLock<TemplateRegistry> = OnceLock::new();
static PROCESS_NONCE: OnceLock<String> = OnceLock::new();

fn template_registry() -> &'static TemplateRegistry {
    TEMPLATE_REGISTRY.get_or_init(TemplateRegistry::new)
}

/// 每个测试进程生成 1 次随机十六进制后缀，避免并行 CI 容器同 PID 碰撞互删模板库。
fn process_nonce() -> &'static str {
    PROCESS_NONCE.get_or_init(|| {
        let hex = Uuid::new_v4().simple().to_string();
        hex[..8].to_owned()
    })
}

/// 进程内按 `schema_hash` 仅构建 1 次的 PostgreSQL 18 模板库（Layer 1）。
pub struct TemplateDb {
    admin_url: String,
    template_name: String,
    schema_hash: String,
    cluster_owned: bool,
    /// 读写锁隔离 `clone_isolated()` 与 `drop_template()`：克隆持读锁，销毁持写锁。
    clone_lock: AsyncRwLock<()>,
}

impl fmt::Debug for TemplateDb {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("TemplateDb")
            .field("admin_url", &redact_url(&self.admin_url))
            .field("template_name", &self.template_name)
            .field("schema_hash", &self.schema_hash)
            .finish()
    }
}

impl TemplateDb {
    /// 获取或创建与社区版迁移及 `extra_sql` 匹配的进程级模板库。
    ///
    /// 同一进程内相同 `(admin_url, schema_hash)` 只会创建并初始化 1 次模板库，后续调用直接复用；
    /// 扩展 SQL 模板保留进程级生命周期，支持最后一个句柄显式删库。
    pub async fn get_or_create(admin_url: &str, extra_sql: &[&str]) -> Result<Arc<Self>, DbError> {
        Self::cached(
            admin_url,
            compute_schema_hash(extra_sql),
            extra_sql.is_empty(),
            |pool| async move {
                apply_ce_baseline(&pool).await?;
                for sql in extra_sql.iter().filter(|sql| !sql.trim().is_empty()) {
                    sqlx::raw_sql(sqlx::AssertSqlSafe(*sql))
                        .execute(pool.direct())
                        .await
                        .map_err(map_sqlx_error)?;
                }
                Ok(())
            },
        )
        .await
    }

    /// 在共享测试实例上单独创建旧版迁移模板，绝不在 v2 基线上叠加 v1 表。
    pub async fn legacy_shared<F: Future<Output = Result<(), DbError>>>(
        migration_key: &str,
        seed: impl FnOnce(DbPool) -> F,
    ) -> Result<Arc<Self>, DbError> {
        let hash = hex::encode(Sha256::digest(format!("legacy:{migration_key}")));
        Self::cached(&Self::shared_admin_url()?, hash, true, seed).await
    }

    pub async fn shared(extra_sql: &[&str]) -> Result<Arc<Self>, DbError> {
        Self::get_or_create(&Self::shared_admin_url()?, extra_sql).await
    }

    /// 默认使用本进程私有集群，仅专用 PG18 测试变量可显式指定隔离测试实例。
    fn shared_admin_url() -> Result<String, DbError> {
        if let Ok(url) = std::env::var("STRAVIA_TEST_PG18_URL")
            && !url.trim().is_empty()
        {
            return Ok(url.trim().to_owned());
        }
        Ok(LocalPg18Cluster::shared_admin_url()?.to_owned())
    }

    async fn cached<F: Future<Output = Result<(), DbError>>>(
        admin_url: &str,
        schema_hash: String,
        reusable: bool,
        seed: impl FnOnce(DbPool) -> F,
    ) -> Result<Arc<Self>, DbError> {
        let normalized_admin = with_database_name(admin_url, "postgres")?;

        let key = (normalized_admin.clone(), schema_hash.clone());
        let registry = template_registry();
        if let Some(existing) = registry.get_cached(&key) {
            return Ok(existing);
        }

        // 仅按 (admin_url, schema_hash) 细粒度加锁，不同集群或不同 extra_sql 并行建库互不阻塞。
        let key_lock = registry.key_lock(&key);
        let _init_guard = key_lock.lock().await;
        if let Some(existing) = registry.get_cached(&key) {
            return Ok(existing);
        }

        let template_name = format!(
            "{TEMPLATE_DB_PREFIX}{}_{}",
            &schema_hash[..12],
            process_nonce()
        );
        validate_sql_identifier("template_db", &template_name)?;

        let cluster_owned = reusable
            && std::env::var("STRAVIA_TEST_PG18_TEMPLATE_CACHE").as_deref() == Ok("1")
            && std::env::var("STRAVIA_TEST_PG18_URL").as_deref() == Ok(admin_url);
        let template_name = if cluster_owned {
            let published = format!("{TEMPLATE_DB_PREFIX}{}", &schema_hash[..48]);
            publish_template(&normalized_admin, &published, &template_name, seed).await?;
            published
        } else {
            create_template_database(&normalized_admin, &template_name, seed).await?;
            template_name
        };
        let tpl = Arc::new(Self {
            cluster_owned,
            admin_url: normalized_admin,
            template_name,
            schema_hash,
            clone_lock: AsyncRwLock::new(()),
        });
        registry.insert_cached(key, Arc::clone(&tpl));
        Ok(tpl)
    }

    /// 模板库名称。
    pub fn template_name(&self) -> &str {
        &self.template_name
    }

    /// 本模板库对应的规范化 schema SHA-256 摘要。
    pub fn schema_hash(&self) -> &str {
        &self.schema_hash
    }

    /// 指向管理库（`postgres`）的连接串。
    pub fn admin_url(&self) -> &str {
        &self.admin_url
    }

    /// Layer 2：通过 `CREATE DATABASE ... WITH TEMPLATE ... STRATEGY = FILE_COPY` 瞬时克隆独立测试库。
    pub async fn clone_isolated(&self) -> Result<IsolatedTestDb, DbError> {
        self.clone_isolated_with_profile(DbConnectProfile::Server)
            .await
    }

    /// Layer 2：指定连接档位克隆独立测试库。
    pub async fn clone_isolated_with_profile(
        &self,
        profile: DbConnectProfile,
    ) -> Result<IsolatedTestDb, DbError> {
        let _clone_guard = self.clone_lock.read().await;
        let uuid_hex = Uuid::new_v4().simple().to_string();
        let db_name = format!("{ISOLATED_DB_PREFIX}{}", &uuid_hex[..16]);
        validate_sql_identifier("isolated_db", &db_name)?;

        let quoted_db = quote_pg_ident(&db_name)?;
        let quoted_tpl = quote_pg_ident(&self.template_name)?;

        let mut admin_conn = PgConnection::connect(&self.admin_url)
            .await
            .map_err(map_sqlx_error)?;
        let create_sql =
            format!("CREATE DATABASE {quoted_db} WITH TEMPLATE {quoted_tpl} STRATEGY = FILE_COPY");
        sqlx::raw_sql(sqlx::AssertSqlSafe(create_sql))
            .execute(&mut admin_conn)
            .await
            .map_err(map_sqlx_error)?;
        if let Err(err) = admin_conn.close().await {
            tracing::debug!(%err, db_name, "closing admin connection after clone failed");
        }
        drop(_clone_guard);

        let db_url = with_database_name(&self.admin_url, &db_name)?;
        let pool_cfg = PgPoolConfig::for_profile(&db_url, profile)
            .with_max_connections(8)
            .with_application_name("stravia-test-isolated");
        let pool = match DbPool::connect(pool_cfg).await {
            Ok(pool) => pool,
            Err(err) => {
                if let Err(drop_err) = drop_database_force(&self.admin_url, &db_name).await {
                    tracing::warn!(%drop_err, db_name, "failed to drop isolated db after pool connect error");
                }
                return Err(err);
            }
        };

        Ok(IsolatedTestDb {
            admin_url: self.admin_url.clone(),
            db_name,
            db_url,
            pool: Some(pool),
            cleaned_up: false,
        })
    }

    /// 消费当前持有句柄并受引用计数保护地回收模板库：
    ///
    /// - 若进程内仍有其他并行测试持有同一 `Arc<TemplateDb>`，则保留进程缓存与模板库不中断在途克隆，返回 `Ok(false)`；
    /// - 当本调用方为最后一位持有者时，原子摘除进程缓存、等待在途克隆结束并执行 `DROP DATABASE ... WITH (FORCE)`，返回 `Ok(true)`。
    pub async fn drop_template(self: Arc<Self>) -> Result<bool, DbError> {
        // 进程内引用计数无法覆盖其它 nextest 进程；共享模板随一次性集群一起销毁。
        if self.cluster_owned {
            return Ok(false);
        }
        let key = (self.admin_url.clone(), self.schema_hash.clone());
        let registry = template_registry();
        let key_lock = registry.key_lock(&key);
        let _init_guard = key_lock.lock().await;

        if !registry.remove_if_last_holder(&key, &self) {
            return Ok(false);
        }

        let _write_guard = self.clone_lock.write().await;
        drop_database_force(&self.admin_url, &self.template_name).await?;
        Ok(true)
    }
}

/// Layer 2：从 [`TemplateDb`] 瞬时克隆的独立 PostgreSQL 18 隔离测试数据库。
///
/// 指向外部共享 PostgreSQL 集群时，强烈建议测试末尾显式调用 [`Self::cleanup`]：
/// `#[tokio::test]` 独立运行时退出或 panic 时可能会中断 `Drop` 派生的异步清理任务，
/// 仅在存活运行时中 `Drop` 才会尽力异步释放连接池并 `DROP DATABASE ... WITH (FORCE)`。
pub struct IsolatedTestDb {
    admin_url: String,
    db_name: String,
    db_url: String,
    pool: Option<DbPool>,
    cleaned_up: bool,
}

impl IsolatedTestDb {
    /// 获取连接到该隔离库的 [`DbPool`]。
    pub fn pool(&self) -> &DbPool {
        self.pool
            .as_ref()
            .expect("IsolatedTestDb pool accessed after cleanup")
    }

    /// 获取该隔离库的连接串。
    pub fn database_url(&self) -> &str {
        &self.db_url
    }

    /// 获取该隔离库名称。
    pub fn database_name(&self) -> &str {
        &self.db_name
    }

    /// Layer 3 快捷入口：在该隔离库上开启单连接强制回滚事务助手。
    pub async fn begin_rollback_tx(&self) -> Result<RollbackTestTx<'static>, DbError> {
        RollbackTestTx::begin(self.pool()).await
    }

    /// 显式关闭连接池并强制删除隔离数据库。
    pub async fn cleanup(mut self) -> Result<(), DbError> {
        self.cleaned_up = true;
        if let Some(pool) = self.pool.take() {
            pool.close().await;
        }
        drop_database_force(&self.admin_url, &self.db_name).await
    }
}

impl Drop for IsolatedTestDb {
    fn drop(&mut self) {
        if self.cleaned_up {
            return;
        }
        self.cleaned_up = true;
        let pool = self.pool.take();
        let admin_url = self.admin_url.clone();
        let db_name = self.db_name.clone();
        if let Ok(handle) = tokio::runtime::Handle::try_current() {
            handle.spawn(async move {
                if let Some(pool) = pool {
                    pool.close().await;
                }
                if let Err(err) = drop_database_force(&admin_url, &db_name).await {
                    tracing::warn!(
                        %err,
                        db_name,
                        "async drop cleanup failed for IsolatedTestDb"
                    );
                }
            });
        } else {
            tracing::warn!(
                db_name,
                "IsolatedTestDb dropped without cleanup() outside a Tokio runtime; isolated database may remain"
            );
        }
    }
}

/// Layer 3：单连接测试用强制回滚事务助手。
///
/// 刻意不暴露 `commit()`：测试中所有写入在 [`Self::rollback`] 或 `Drop` 时均自动回滚，
/// 保证单连接单元测试毫秒级隔离且零残留。
pub struct RollbackTestTx<'a> {
    inner: PgExtensionTx<'a>,
}

impl RollbackTestTx<'static> {
    /// 在指定 [`DbPool`] 主连接池上开启单连接回滚事务。
    pub async fn begin(pool: &DbPool) -> Result<Self, DbError> {
        let inner = pool.begin_tx().await?;
        Ok(Self { inner })
    }
}

impl<'a> RollbackTestTx<'a> {
    /// 访问底层 `PgExtensionTx`（例如传给消费 `&mut dyn ExtensionTx` 的 SPI）。
    pub fn as_extension_tx(&mut self) -> &mut dyn ExtensionTx {
        &mut self.inner
    }

    /// 显式回滚并归还连接。
    pub async fn rollback(self) -> Result<(), DbError> {
        self.inner.rollback().await
    }
}

#[async_trait::async_trait]
impl ExtensionTx for RollbackTestTx<'_> {
    async fn execute(&mut self, sql: &str, params: &[DbValue<'_>]) -> Result<u64, DbError> {
        self.inner.execute(sql, params).await
    }

    async fn fetch_optional(
        &mut self,
        sql: &str,
        params: &[DbValue<'_>],
    ) -> Result<Option<DbRow>, DbError> {
        self.inner.fetch_optional(sql, params).await
    }

    async fn fetch_all(
        &mut self,
        sql: &str,
        params: &[DbValue<'_>],
    ) -> Result<Vec<DbRow>, DbError> {
        self.inner.fetch_all(sql, params).await
    }
}

/// 本地临时隔离 PostgreSQL 18 测试集群引导器（Unix Domain Socket，零硬编码密码，零写死 `/tmp`）。
///
/// 通过环境变量 `STRAVIA_TEST_PG_BIN`（未设置时回退 `PATH`）解析 `initdb` 与 `pg_ctl`，
/// 在 `std::env::temp_dir()` 下初始化 `--locale-provider=builtin --builtin-locale=C.UTF-8` 临时集群；
/// `Drop` 或 [`Self::stop`] 时自动 `pg_ctl -m fast stop` 并清理临时目录。
pub struct LocalPg18Cluster {
    pg_bin_dir: Option<PathBuf>,
    root_dir: PathBuf,
    data_dir: PathBuf,
    socket_dir: PathBuf,
    admin_url: String,
    stopped: bool,
}

impl LocalPg18Cluster {
    /// 静态值不会自动 Drop；由进程退出回调持有并释放唯一的停机权。
    fn shared_admin_url() -> Result<&'static str, DbError> {
        static URL: OnceLock<Result<String, String>> = OnceLock::new();
        static OWNER: std::sync::Mutex<Option<LocalPg18Cluster>> = std::sync::Mutex::new(None);
        extern "C" fn stop() {
            let cluster = OWNER.lock().unwrap_or_else(|p| p.into_inner()).take();
            drop(cluster);
        }
        unsafe extern "C" {
            fn atexit(callback: extern "C" fn()) -> std::ffi::c_int;
        }
        URL.get_or_init(|| {
            let cluster = Self::start().map_err(|err| err.to_string())?;
            // SAFETY: 回调为静态 C 函数，不借用测试线程或 Tokio 运行时；OnceLock 仅注册一次。
            if unsafe { atexit(stop) } != 0 {
                return Err("failed to register PG 18 cluster cleanup".into());
            }
            let url = cluster.admin_url.clone();
            *OWNER.lock().unwrap_or_else(|p| p.into_inner()) = Some(cluster);
            Ok(url)
        })
        .as_deref()
        .map_err(|err| DbError::Connection(err.clone()))
    }
    /// 启动一个新的隔离本地 PG 18 测试集群（开启 `builtin C.UTF-8` 与测试级快写参数）。
    pub fn start() -> Result<Self, DbError> {
        let pg_bin_dir = std::env::var_os("STRAVIA_TEST_PG_BIN")
            .filter(|v| !v.is_empty())
            .map(PathBuf::from);
        Self::start_with_bin_dir(pg_bin_dir)
    }

    /// 指定 PG 18 二进制目录启动隔离本地测试集群。
    pub fn start_with_bin_dir(pg_bin_dir: Option<PathBuf>) -> Result<Self, DbError> {
        let initdb = resolve_pg_tool(pg_bin_dir.as_deref(), "initdb");
        let pg_ctl = resolve_pg_tool(pg_bin_dir.as_deref(), "pg_ctl");

        let unique = format!(
            "stravia-pg18-harness-{}-{}",
            std::process::id(),
            &Uuid::new_v4().simple().to_string()[..16]
        );
        let root_dir = std::env::temp_dir().join(unique);
        let data_dir = root_dir.join("data");
        let socket_dir = root_dir.join("run");
        let log_file = root_dir.join("postgres.log");

        std::fs::create_dir_all(&socket_dir).map_err(|err| {
            DbError::Connection(format!(
                "failed to create temp PG 18 harness dir '{}': {err}",
                socket_dir.display()
            ))
        })?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let perm = std::fs::Permissions::from_mode(0o700);
            std::fs::set_permissions(&root_dir, perm.clone()).map_err(|err| {
                DbError::Connection(format!("failed to chmod harness root dir: {err}"))
            })?;
            std::fs::set_permissions(&socket_dir, perm).map_err(|err| {
                DbError::Connection(format!("failed to chmod harness socket dir: {err}"))
            })?;
        }

        let init_out = Command::new(&initdb)
            .arg("--encoding=UTF8")
            .arg("--locale-provider=builtin")
            .arg("--builtin-locale=C.UTF-8")
            .arg("--auth=trust")
            .arg("--username=postgres")
            .arg("-D")
            .arg(&data_dir)
            .output()
            .map_err(|err| {
                let _ = std::fs::remove_dir_all(&root_dir);
                DbError::Connection(format!(
                    "failed to invoke initdb at '{}': {err}",
                    initdb.display()
                ))
            })?;
        if !init_out.status.success() {
            let stderr = String::from_utf8_lossy(&init_out.stderr);
            let _ = std::fs::remove_dir_all(&root_dir);
            return Err(DbError::Connection(format!(
                "initdb failed with {}: {stderr}",
                init_out.status
            )));
        }

        let quoted_socket_dir = quote_pg_ctl_option_arg(&socket_dir);
        let pg_opts = format!(
            "-k {quoted_socket_dir} -h '' -c fsync=off -c synchronous_commit=off -c full_page_writes=off \
             -c max_connections=100 -c io_method=worker -c io_workers=2 -c autovacuum=off"
        );
        let start_out = Command::new(&pg_ctl)
            .arg("-D")
            .arg(&data_dir)
            .arg("-l")
            .arg(&log_file)
            .arg("-w")
            .arg("-o")
            .arg(pg_opts)
            .arg("start")
            .output()
            .map_err(|err| {
                let _ = std::fs::remove_dir_all(&root_dir);
                DbError::Connection(format!(
                    "failed to invoke pg_ctl at '{}': {err}",
                    pg_ctl.display()
                ))
            })?;
        if !start_out.status.success() {
            let stderr = String::from_utf8_lossy(&start_out.stderr);
            let log_tail = std::fs::read_to_string(&log_file).unwrap_or_default();
            let _ = std::fs::remove_dir_all(&root_dir);
            return Err(DbError::Connection(format!(
                "pg_ctl start failed with {}: {stderr}\nlog:\n{log_tail}",
                start_out.status
            )));
        }

        let mut url = Url::parse("postgresql://postgres@localhost/postgres")
            .map_err(|err| DbError::Connection(format!("failed to build harness URL: {err}")))?;
        url.query_pairs_mut()
            .append_pair("host", &socket_dir.to_string_lossy());

        Ok(Self {
            pg_bin_dir,
            root_dir,
            data_dir,
            socket_dir,
            admin_url: url.into(),
            stopped: false,
        })
    }

    /// 指向集群 `postgres` 管理库的 Unix Socket 连接串。
    pub fn admin_url(&self) -> &str {
        &self.admin_url
    }

    /// 返回集群 Unix Domain Socket 目录路径。
    pub fn socket_dir(&self) -> &Path {
        &self.socket_dir
    }

    /// 显式执行 `pg_ctl -m fast stop` 并删除临时数据目录。
    pub fn stop(mut self) {
        self.stop_inner();
    }

    fn stop_inner(&mut self) {
        if self.stopped {
            return;
        }
        self.stopped = true;
        let pg_ctl = resolve_pg_tool(self.pg_bin_dir.as_deref(), "pg_ctl");
        match Command::new(&pg_ctl)
            .arg("-D")
            .arg(&self.data_dir)
            .arg("-m")
            .arg("fast")
            .arg("-w")
            .arg("stop")
            .output()
        {
            Ok(out) if !out.status.success() => {
                tracing::warn!(
                    status = %out.status,
                    stderr = %String::from_utf8_lossy(&out.stderr),
                    "pg_ctl stop returned non-zero for LocalPg18Cluster"
                );
            }
            Err(err) => {
                tracing::warn!(%err, "failed to run pg_ctl stop for LocalPg18Cluster");
            }
            Ok(_) => {}
        }
        if let Err(err) = std::fs::remove_dir_all(&self.root_dir) {
            tracing::warn!(
                %err,
                path = %self.root_dir.display(),
                "failed to remove LocalPg18Cluster temp directory"
            );
        }
    }
}

impl Drop for LocalPg18Cluster {
    fn drop(&mut self) {
        self.stop_inner();
    }
}

async fn published(conn: &mut PgConnection, name: &str) -> Result<bool, DbError> {
    sqlx::query_scalar(
        "SELECT EXISTS(SELECT FROM pg_database WHERE datname = $1 AND NOT datallowconn)",
    )
    .bind(name)
    .fetch_one(conn)
    .await
    .map_err(map_sqlx_error)
}

// 建库不能在事务里运行。锁绑定到专用 postgres 会话，失败或取消时断开即释放。
// 先在私有名称下迁移并关闭种子池，禁止直连后原子改名；中断不会发布半成品。
async fn publish_template<F: Future<Output = Result<(), DbError>>>(
    admin_url: &str,
    name: &str,
    staging: &str,
    seed: impl FnOnce(DbPool) -> F,
) -> Result<(), DbError> {
    let mut admin = PgConnection::connect(admin_url)
        .await
        .map_err(map_sqlx_error)?;
    if !published(&mut admin, name).await? {
        sqlx::query("SELECT pg_advisory_lock(hashtextextended($1, 0))")
            .bind(name)
            .execute(&mut admin)
            .await
            .map_err(map_sqlx_error)?;
        if !published(&mut admin, name).await? {
            create_template_database(admin_url, staging, seed).await?;
            let staging = quote_pg_ident(staging)?;
            let name = quote_pg_ident(name)?;
            for sql in [
                format!("ALTER DATABASE {staging} ALLOW_CONNECTIONS false"),
                format!("ALTER DATABASE {staging} RENAME TO {name}"),
            ] {
                sqlx::raw_sql(sqlx::AssertSqlSafe(sql))
                    .execute(&mut admin)
                    .await
                    .map_err(map_sqlx_error)?;
            }
        }
    }
    admin.close().await.map_err(map_sqlx_error)
}

async fn create_template_database<F: Future<Output = Result<(), DbError>>>(
    admin_url: &str,
    template_name: &str,
    seed: impl FnOnce(DbPool) -> F,
) -> Result<(), DbError> {
    let quoted_tpl = quote_pg_ident(template_name)?;

    // 若上一次中断遗留同名模板库，先强制清理重建，确保 schema 严格纯净。
    drop_database_force(admin_url, template_name).await?;

    let mut admin_conn = PgConnection::connect(admin_url)
        .await
        .map_err(map_sqlx_error)?;

    let has_builtin_c_utf8: bool = sqlx::query_scalar(
        "SELECT EXISTS( \
             SELECT 1 FROM pg_collation \
             WHERE collprovider = 'b' \
               AND (collname = 'pg_c_utf8' OR colllocale = 'C.UTF-8') \
         )",
    )
    .fetch_one(&mut admin_conn)
    .await
    .map_err(map_sqlx_error)?;

    let create_sql = if has_builtin_c_utf8 {
        format!(
            "CREATE DATABASE {quoted_tpl} \
             WITH TEMPLATE template0 \
             ENCODING 'UTF8' \
             LOCALE_PROVIDER builtin \
             BUILTIN_LOCALE 'C.UTF-8'"
        )
    } else {
        format!("CREATE DATABASE {quoted_tpl} WITH TEMPLATE template0 ENCODING 'UTF8'")
    };
    sqlx::raw_sql(sqlx::AssertSqlSafe(create_sql))
        .execute(&mut admin_conn)
        .await
        .map_err(map_sqlx_error)?;
    if let Err(err) = admin_conn.close().await {
        tracing::debug!(%err, template_name, "closing admin connection after template create failed");
    }

    let tpl_url = with_database_name(admin_url, template_name)?;
    let pool_cfg = PgPoolConfig::server(&tpl_url)
        .with_max_connections(2)
        .with_application_name("stravia-test-template-seed");
    let pool = match DbPool::connect(pool_cfg).await {
        Ok(pool) => pool,
        Err(err) => {
            if let Err(drop_err) = drop_database_force(admin_url, template_name).await {
                tracing::warn!(
                    %drop_err,
                    template_name,
                    "failed to drop empty template db after pool connect error"
                );
            }
            return Err(err);
        }
    };

    let seed_res = seed(pool.clone()).await;

    // 必须彻底关闭全部连接到模板库的会话，后续 CREATE DATABASE ... TEMPLATE 才能瞬间克隆成功。
    pool.close().await;
    if let Err(err) = seed_res {
        if let Err(drop_err) = drop_database_force(admin_url, template_name).await {
            tracing::warn!(%drop_err, template_name, "failed to drop partially seeded template db");
        }
        return Err(err);
    }

    Ok(())
}

fn validate_droppable_test_db_name(db_name: &str) -> Result<(), DbError> {
    validate_sql_identifier("test_database_name", db_name)?;
    if !db_name.starts_with(TEMPLATE_DB_PREFIX) && !db_name.starts_with(ISOLATED_DB_PREFIX) {
        return Err(DbError::Other(format!(
            "refusing to DROP database '{db_name}': only '{TEMPLATE_DB_PREFIX}*' and '{ISOLATED_DB_PREFIX}*' test databases may be dropped"
        )));
    }
    Ok(())
}

async fn drop_database_force(admin_url: &str, db_name: &str) -> Result<(), DbError> {
    validate_droppable_test_db_name(db_name)?;
    let quoted = quote_pg_ident(db_name)?;
    let mut admin_conn = PgConnection::connect(admin_url)
        .await
        .map_err(map_sqlx_error)?;
    let drop_sql = format!("DROP DATABASE IF EXISTS {quoted} WITH (FORCE)");
    sqlx::raw_sql(sqlx::AssertSqlSafe(drop_sql))
        .execute(&mut admin_conn)
        .await
        .map_err(map_sqlx_error)?;
    if let Err(err) = admin_conn.close().await {
        tracing::debug!(%err, db_name, "closing admin connection after drop failed");
    }
    Ok(())
}

fn quote_pg_ctl_option_arg(path: &Path) -> String {
    let raw = path.to_string_lossy();
    let escaped = raw.replace('\'', "'\\''");
    format!("'{escaped}'")
}

fn compute_schema_hash(extra_sql: &[&str]) -> String {
    let mut hasher = Sha256::new();
    hasher.update((CE_MIGRATIONS.len() as u64).to_be_bytes());
    for migration in CE_MIGRATIONS {
        hasher.update(migration.version.to_be_bytes());
        hasher.update((migration.sql.len() as u64).to_be_bytes());
        hasher.update(migration.sql.as_bytes());
    }
    for sql in extra_sql {
        hasher.update((sql.len() as u64).to_be_bytes());
        hasher.update(sql.as_bytes());
    }
    hex::encode(hasher.finalize())
}

/// 严格校验并双引号转义 PostgreSQL 标识符，杜绝任何 DDL 注入。
pub fn quote_pg_ident(ident: &str) -> Result<String, DbError> {
    validate_sql_identifier("database_identifier", ident)?;
    let escaped = ident.replace('"', "\"\"");
    Ok(format!("\"{escaped}\""))
}

/// 将 PostgreSQL 连接 URL 的目标数据库名安全替换为 `db_name`（完整保留 query 参数与 socket `host`）。
pub fn with_database_name(base_url: &str, db_name: &str) -> Result<String, DbError> {
    validate_sql_identifier("database_name", db_name)?;
    let mut parsed = Url::parse(base_url.trim())
        .map_err(|err| DbError::Connection(format!("invalid PostgreSQL URL: {err}")))?;
    if !matches!(parsed.scheme(), "postgres" | "postgresql") {
        return Err(DbError::Connection(format!(
            "unsupported PostgreSQL URL scheme '{}'",
            parsed.scheme()
        )));
    }
    parsed.set_path(&format!("/{db_name}"));
    Ok(parsed.into())
}

fn resolve_pg_tool(bin_dir: Option<&Path>, tool_name: &str) -> PathBuf {
    match bin_dir {
        Some(dir) => dir.join(tool_name),
        None => PathBuf::from(tool_name),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn quote_pg_ident_enforces_strict_whitelist_and_double_quotes() {
        assert_eq!(
            quote_pg_ident("stravia_tpl_abc123").expect("valid"),
            "\"stravia_tpl_abc123\""
        );
        assert!(quote_pg_ident("bad\"; DROP DATABASE postgres; --").is_err());
        assert!(quote_pg_ident("UpperCase").is_err());
        assert!(quote_pg_ident("1leading").is_err());
        assert!(quote_pg_ident("").is_err());
        assert!(quote_pg_ident(&"a".repeat(64)).is_err());
    }

    #[test]
    fn with_database_name_preserves_socket_query_and_auth_params() {
        let sock_url =
            "postgresql://postgres@localhost/old_db?host=%2Ftmp%2Fpg-sock&sslmode=disable";
        let replaced = with_database_name(sock_url, "stravia_iso_1234").expect("replace db");
        assert_eq!(
            replaced,
            "postgresql://postgres@localhost/stravia_iso_1234?host=%2Ftmp%2Fpg-sock&sslmode=disable"
        );
        assert!(with_database_name("sqlite://file.db", "stravia_iso_1234").is_err());
        assert!(with_database_name(sock_url, "bad;name").is_err());
    }

    #[test]
    fn schema_hash_includes_migrations_and_extra_sql_boundaries() {
        assert_ne!(compute_schema_hash(&[]), crate::ce_baseline_sha256());
        assert_ne!(
            compute_schema_hash(&["a", "b"]),
            compute_schema_hash(&["a\0b"])
        );
        assert_ne!(
            compute_schema_hash(&["ab", "c"]),
            compute_schema_hash(&["a", "bc"])
        );
    }

    #[test]
    fn schema_hash_changes_when_extra_sql_changes() {
        let h1 = compute_schema_hash(&[]);
        let h2 = compute_schema_hash(&["CREATE TABLE t1 (id INT);"]);
        let h3 = compute_schema_hash(&["CREATE TABLE t1 (id INT);"]);
        assert_ne!(h1, h2);
        assert_eq!(h2, h3);
        assert_eq!(h1.len(), 64);
    }

    #[test]
    fn drop_database_force_prefix_guard_blocks_non_test_databases() {
        assert!(validate_droppable_test_db_name("stravia_tpl_1234567890ab_deadbeef").is_ok());
        assert!(validate_droppable_test_db_name("stravia_iso_0195000012345678").is_ok());
        assert!(validate_droppable_test_db_name("postgres").is_err());
        assert!(validate_droppable_test_db_name("template0").is_err());
        assert!(validate_droppable_test_db_name("stravia_prod").is_err());
    }

    #[test]
    fn template_db_debug_redacts_admin_url_credentials() {
        let tpl = TemplateDb {
            admin_url:
                "postgresql://admin:super_secret_pw@db.example.com:5432/postgres?password=leak"
                    .to_owned(),
            template_name: "stravia_tpl_1234567890ab_deadbeef".to_owned(),
            cluster_owned: false,
            schema_hash: "0".repeat(64),
            clone_lock: AsyncRwLock::new(()),
        };
        let rendered = format!("{tpl:?}");
        assert!(!rendered.contains("super_secret_pw"));
        assert!(!rendered.contains("leak"));
        assert!(rendered.contains("stravia_tpl_1234567890ab_deadbeef"));
    }

    #[test]
    fn quote_pg_ctl_option_arg_handles_spaces_and_single_quotes() {
        assert_eq!(
            quote_pg_ctl_option_arg(Path::new("/var/tmp/my dir/pg's sock")),
            "'/var/tmp/my dir/pg'\\''s sock'"
        );
    }
}
