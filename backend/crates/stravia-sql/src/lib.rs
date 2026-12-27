//! Project SQL execution boundary. Query builders and drivers remain upstream SQLx.
//! Pool, connection and transaction ownership makes diagnostics automatic without
//! annotations at business query call sites. Driver-internal migration/control SQL
//! and row decoding performed by query_as/query_scalar are deliberately not claimed.
//! `query_id` is SHA-256 of the exact, unnormalised SQL template UTF-8 bytes; bind
//! values are never read for identity. It is neither a business call-site ID nor a
//! Prometheus label. Dynamic query shape/literal changes produce different IDs.
//! Stream timing covers the consumed driver stream lifetime, including consumer
//! backpressure, rather than claiming database-server CPU time.
//! Runtime SQLite writes go through [`Pool::begin_write`], which queues on a
//! pool-owned write lease and opens `BEGIN IMMEDIATE`; ordinary reads do not
//! acquire the writer gate. Pools built with `require_write_lease` keep
//! connections query-only outside the lease, so ungated writes fail with
//! `SQLITE_READONLY` instead of contending for the database write lock.

use futures::{future::BoxFuture, stream::BoxStream};
use sqlx_native::{ConnectOptions as _, Connection as NativeConnection};
pub use sqlx_native::{Database, Either, Error, Execute, Executor};
use std::{
    fmt,
    future::Future,
    ops::{Deref, DerefMut},
    sync::Arc,
    time::Duration,
};

pub use sqlx_native::*;
mod diagnostics;
mod write;
use write::Lease;
pub use write::{WriteConnection, WriteTransaction};

pub type SqlitePool = Pool<Sqlite>;
pub type PgPool = Pool<Postgres>;
pub type SqliteConnection<'c> = ConnectionHandle<'c, Sqlite>;
pub type PgConnection<'c> = ConnectionHandle<'c, Postgres>;

/// Wall-clock phase spans for explicit transaction wrappers.
///
/// Deliberately never entered: entering would reparent the wrapper's pool/query
/// spans and let SQLite workers keep a phase span alive beyond its future.
fn transaction_begin_phase<DB: Database>(pool: &'static str) -> diagnostics::Phase {
    diagnostics::Phase::new(tracing::info_span!(
        target: "stravia::perf",
        "sql.transaction.begin",
        backend = DB::NAME,
        pool = pool,
        status = tracing::field::Empty,
        error_kind = tracing::field::Empty,
    ))
}

fn transaction_commit_phase<DB: Database>(pool: &'static str) -> diagnostics::Phase {
    diagnostics::Phase::new(tracing::info_span!(
        target: "stravia::perf",
        "sql.transaction.commit",
        backend = DB::NAME,
        pool = pool,
        status = tracing::field::Empty,
        error_kind = tracing::field::Empty,
    ))
}

fn transaction_rollback_phase<DB: Database>(pool: &'static str) -> diagnostics::Phase {
    diagnostics::Phase::new(tracing::info_span!(
        target: "stravia::perf",
        "sql.transaction.rollback",
        backend = DB::NAME,
        pool = pool,
        status = tracing::field::Empty,
        error_kind = tracing::field::Empty,
    ))
}

pub mod sqlite {
    pub use sqlx_native::sqlite::*;
    pub type SqlitePoolOptions = crate::PoolOptions<sqlx_native::Sqlite>;
    pub type SqliteConnection<'c> = crate::ConnectionHandle<'c, sqlx_native::Sqlite>;
    pub type SqlitePool = crate::Pool<sqlx_native::Sqlite>;
}
pub mod postgres {
    pub use sqlx_native::postgres::*;
    pub type PgPoolOptions = crate::PoolOptions<sqlx_native::Postgres>;
    pub type PgConnection<'c> = crate::ConnectionHandle<'c, sqlx_native::Postgres>;
    pub type PgPool = crate::Pool<sqlx_native::Postgres>;
}
pub mod pool {
    pub use crate::{Pool, PoolConnection, PoolOptions};
    pub use sqlx_native::pool::{CloseEvent, PoolConnectionMetadata};
}

/// A low-cardinality name identifies the role, never the database URL.
pub struct Pool<DB: Database> {
    inner: sqlx_native::Pool<DB>,
    /// File-backed SQLite pools with `require_write_lease` isolate writes onto a
    /// dedicated 1-connection pool so pooled read connections stay permanently
    /// `PRAGMA query_only = ON` without toggling the flag (which emits SQLite
    /// `OP_Expire` and invalidates every cached prepared statement on every
    /// write transaction). PostgreSQL can instead reserve one connection from
    /// the configured budget for explicitly serial transactions only.
    writer_pool: Option<sqlx_native::Pool<DB>>,
    name: &'static str,
    write_gate: Option<Arc<tokio::sync::Mutex<()>>>,
    write_mode: Option<WriteMode<DB>>,
}
impl<DB: Database> Clone for Pool<DB> {
    fn clone(&self) -> Self {
        Self {
            inner: self.inner.clone(),
            writer_pool: self.writer_pool.clone(),
            name: self.name,
            write_gate: self.write_gate.clone(),
            write_mode: self.write_mode,
        }
    }
}
impl<DB: Database> fmt::Debug for Pool<DB> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Pool")
            .field("backend", &DB::NAME)
            .field("name", &self.name)
            .finish_non_exhaustive()
    }
}
impl<DB: Database> Pool<DB> {
    fn wrap(
        inner: sqlx_native::Pool<DB>,
        writer_pool: Option<sqlx_native::Pool<DB>>,
        write_mode: Option<WriteMode<DB>>,
    ) -> Self {
        Self {
            inner,
            writer_pool,
            name: "main",
            write_gate: (DB::NAME == <Sqlite as Database>::NAME)
                .then(|| Arc::new(tokio::sync::Mutex::new(()))),
            write_mode,
        }
    }
    pub fn named(mut self, name: &'static str) -> Self {
        self.name = name;
        self
    }
    pub async fn connect(url: &str) -> Result<Self, Error> {
        PoolOptions::new().connect(url).await
    }
    pub async fn connect_with(
        options: <DB::Connection as NativeConnection>::Options,
    ) -> Result<Self, Error> {
        PoolOptions::new().connect_with(options).await
    }
    pub fn connect_lazy(url: &str) -> Result<Self, Error> {
        PoolOptions::new().connect_lazy(url)
    }
    pub fn connect_lazy_with(options: <DB::Connection as NativeConnection>::Options) -> Self {
        PoolOptions::new().connect_lazy_with(options)
    }
    #[track_caller]
    pub fn acquire(&self) -> impl Future<Output = Result<PoolConnection<DB>, Error>> + Send + '_ {
        let acquisition = diagnostics::acquire_named(&self.inner, self.name);
        let name = self.name;
        async move {
            acquisition.await.map(|connection| PoolConnection {
                handle: ConnectionHandle {
                    inner: ConnectionInner::Pooled(connection),
                    name,
                },
            })
        }
    }
    /// 在取得连接前协调同池 SQLite 写入；PostgreSQL 不加全局锁。
    ///
    /// 只用于必须在事务外执行的写入（迁移期的 `PRAGMA foreign_keys`、SQLx 迁移器、
    /// `sqlite3_deserialize`）；业务写入使用 [`Pool::begin_write`]。
    /// 租约只覆盖数据库阶段，不能跨文件、网络 I/O 或再次申请同池写租约。
    /// 正常路径应调用 `WriteConnection::finish`，取消路径自动等候驱动清理。
    /// SQLite 租约须在 Tokio runtime 中获取，取消后的清理继续由该 runtime 执行。
    pub async fn acquire_write(&self) -> Result<WriteConnection<DB>, Error> {
        self.lease_connection().await
    }
    async fn lease_connection(&self) -> Result<WriteConnection<DB>, Error> {
        let guard = match &self.write_gate {
            Some(gate) => Some(
                tracing::Instrument::instrument(
                    Arc::clone(gate).lock_owned(),
                    tracing::info_span!(target: "stravia::perf", "sqlite.write_gate.wait"),
                )
                .await,
            ),
            None => None,
        };
        let Some(guard) = guard else {
            let connection = self.acquire().await?;
            return Ok(WriteConnection::new(connection, None));
        };
        // 只有取得 mutex 后才开始 hold 计时。租约可以跨越请求的 poll 生命周期，
        // 因此不进入此 span，并让它严格随协调权释放而关闭。
        let hold = diagnostics::Phase::new(tracing::info_span!(
            target: "stravia::perf",
            parent: None,
            "sqlite.write_gate.hold",
            causal_registry_parent_id = tracing::Span::current().id().map_or(0, |id| id.into_u64()),
            backend = DB::NAME,
            pool = self.name,
            status = tracing::field::Empty,
            error_kind = tracing::field::Empty,
        ));
        let mut lease = Lease::new(guard, hold, self.name);
        let acquired = match &self.writer_pool {
            Some(writer_pool) => {
                let name = self.name;
                diagnostics::acquire_named(writer_pool, name)
                    .await
                    .map(|connection| PoolConnection {
                        handle: ConnectionHandle {
                            inner: ConnectionInner::Pooled(connection),
                            name,
                        },
                    })
            }
            None => self.acquire().await,
        };
        match acquired {
            Ok(connection) => {
                let mut connection =
                    WriteConnection::new(connection, Some(lease)).with_write_mode(self.write_mode);
                // 先建立 WriteConnection：解除只读失败或被取消时，由析构清理恢复只读或关闭连接。
                connection.enable_writes().await?;
                Ok(connection)
            }
            Err(error) => {
                lease.fail(&error);
                // 先释放协调权，再关闭 hold span。
                drop(lease);
                Err(error)
            }
        }
    }
    /// 开启写事务：SQLite 先按 FIFO 取得同池写租约，再以 `BEGIN IMMEDIATE` 取得数据库
    /// 写锁；PostgreSQL 等同普通 `BEGIN`。读取继续使用池本身或 [`Pool::begin`]。
    ///
    /// 事务只覆盖数据库阶段，不能跨文件、网络 I/O 或再开启同池写事务。
    /// SQLite 写事务须在 Tokio runtime 中开启，取消后的清理继续由该 runtime 执行。
    pub async fn begin_write(&self) -> Result<WriteTransaction<DB>, Error> {
        WriteTransaction::begin(self.lease_connection().await?).await
    }
    #[track_caller]
    pub fn begin(
        &self,
    ) -> impl Future<Output = Result<Transaction<'static, DB>, Error>> + Send + '_ {
        self.begin_inner(None)
    }
    #[track_caller]
    pub fn begin_with(
        &self,
        statement: impl SqlSafeStr,
    ) -> impl Future<Output = Result<Transaction<'static, DB>, Error>> + Send + '_ {
        self.begin_inner(Some(statement.into_sql_str()))
    }
    #[track_caller]
    fn begin_inner(
        &self,
        statement: Option<SqlStr>,
    ) -> impl Future<Output = Result<Transaction<'static, DB>, Error>> + Send + '_ {
        let acquisition = diagnostics::acquire_named(&self.inner, self.name);
        let name = self.name;
        async move {
            let mut phase = transaction_begin_phase::<DB>(name);
            let result = match acquisition.await {
                Ok(connection) => match sqlx_native::Transaction::begin(
                    sqlx_native::pool::MaybePoolConnection::PoolConnection(connection),
                    statement,
                )
                .await
                {
                    Ok(transaction) => Ok(Transaction {
                        handle: ConnectionHandle {
                            inner: ConnectionInner::Transaction(transaction),
                            name,
                        },
                    }),
                    Err(error) => Err(error),
                },
                Err(error) => Err(error),
            };
            phase.finish(result.as_ref().err());
            result
        }
    }
    pub async fn close(&self) {
        self.inner.close().await;
        if let Some(writer_pool) = &self.writer_pool {
            writer_pool.close().await;
        }
    }
    pub fn is_closed(&self) -> bool {
        self.inner.is_closed()
    }
    pub fn size(&self) -> u32 {
        self.inner.size()
    }
    pub fn num_idle(&self) -> usize {
        self.inner.num_idle()
    }
    pub fn connect_options(&self) -> Arc<<DB::Connection as NativeConnection>::Options> {
        self.inner.connect_options()
    }
    /// Native migration entry point only: SQLx's internal migration queries bypass
    /// this executor and are not exported as observed application queries.
    /// 要求写租约的 SQLite 池在租约外只读，不能经此入口迁移。
    pub fn migration_pool(&self) -> &sqlx_native::Pool<DB> {
        &self.inner
    }
}

const SERIAL_WRITER: &str = "serial_writer";

impl Pool<sqlx_native::Postgres> {
    /// 复用调用方的 PostgreSQL 池，不额外分配写连接。
    pub fn from_native(pool: sqlx_native::PgPool) -> Self {
        Self::wrap(pool, None, None)
    }

    /// 同一个串行消费者重复执行的语句和触发器尽量留在同一个后端进程。
    /// 不是数据库互斥机制；跨实例的顺序仍由事务锁保证。
    pub async fn begin_serial_write(&self) -> Result<WriteTransaction<Postgres>, Error> {
        let Some(writer) = &self.writer_pool else {
            return self.begin_write().await;
        };
        let connection = diagnostics::acquire_named(writer, SERIAL_WRITER).await?;
        let pooled = PoolConnection {
            handle: ConnectionHandle {
                inner: ConnectionInner::Pooled(connection),
                name: SERIAL_WRITER,
            },
        };
        WriteTransaction::begin(WriteConnection::new(pooled, None)).await
    }
}

/// Samples only borrowed pools; no registry prolongs pool or connection lifetime.
pub fn sample_pool<DB: Database>(pool: &Pool<DB>, pool_name: &'static str) {
    diagnostics::sample_pool(&pool.inner, pool_name);
    if DB::NAME == <sqlx_native::Postgres as Database>::NAME
        && let Some(writer) = &pool.writer_pool
    {
        diagnostics::sample_pool(writer, SERIAL_WRITER);
    }
}

type AfterConnect<DB> = Arc<
    dyn for<'c> Fn(
            &'c mut <DB as Database>::Connection,
            sqlx_native::pool::PoolConnectionMetadata,
        ) -> BoxFuture<'c, Result<(), Error>>
        + Send
        + Sync,
>;

/// 切换池连接是否允许写入；只有要求写租约的 SQLite 池会设置。
type WriteMode<DB> =
    for<'c> fn(&'c mut <DB as Database>::Connection, bool) -> BoxFuture<'c, Result<(), Error>>;

fn sqlite_write_mode(
    connection: &mut sqlx_native::sqlite::SqliteConnection,
    writable: bool,
) -> BoxFuture<'_, Result<(), Error>> {
    Box::pin(async move {
        let statement = if writable {
            "PRAGMA query_only = OFF"
        } else {
            "PRAGMA query_only = ON"
        };
        sqlx_native::query(statement)
            .execute(connection)
            .await
            .map(drop)
    })
}

#[derive(Clone, Default)]
struct WriterPoolSettings {
    acquire_timeout: Option<Duration>,
    idle_timeout: Option<Option<Duration>>,
    max_lifetime: Option<Option<Duration>>,
    test_before_acquire: Option<bool>,
    acquire_time_level: Option<log::LevelFilter>,
}

impl WriterPoolSettings {
    fn build<DB: Database>(
        &self,
        after_connect: Option<AfterConnect<DB>>,
    ) -> sqlx_native::pool::PoolOptions<DB> {
        let mut options = sqlx_native::pool::PoolOptions::<DB>::new()
            .max_connections(1)
            .min_connections(0);
        if let Some(value) = self.acquire_timeout {
            options = options.acquire_timeout(value);
        }
        if let Some(value) = self.idle_timeout {
            options = options.idle_timeout(value);
        }
        if let Some(value) = self.max_lifetime {
            options = options.max_lifetime(value);
        }
        if let Some(value) = self.test_before_acquire {
            options = options.test_before_acquire(value);
        }
        if let Some(value) = self.acquire_time_level {
            options = options.acquire_time_level(value);
        }
        if let Some(callback) = after_connect {
            options =
                options.after_connect(move |connection, metadata| callback(connection, metadata));
        }
        options
    }
}

/// Only writable file-backed SQLite pools can open a dedicated writable
/// connection; in-memory databases without shared cache would isolate each
/// connection into its own empty database, and read-only pools must remain
/// read-only.
fn supports_dedicated_writer<DB: Database>(
    options: &<DB::Connection as NativeConnection>::Options,
) -> bool {
    let any: &dyn std::any::Any = options;
    let Some(sqlite) = any.downcast_ref::<sqlx_native::sqlite::SqliteConnectOptions>() else {
        return false;
    };
    let path = sqlite.get_filename();
    if path == std::path::Path::new(":memory:") || path.as_os_str().is_empty() {
        return false;
    }
    // `sqlx-sqlite`'s `to_url_lossy()` panics on filenames containing `:`
    // (such as `file:...` URIs or Windows drive letters); inspect the mode
    // query pair using a sanitized dummy filename instead.
    let probe = sqlite.clone().filename("stravia-probe.db").to_url_lossy();
    probe
        .query_pairs()
        .any(|(key, value)| key == "mode" && matches!(value.as_ref(), "rw" | "rwc"))
}

pub struct PoolOptions<DB: Database> {
    native: sqlx_native::pool::PoolOptions<DB>,
    after_connect: Option<AfterConnect<DB>>,
    write_mode: Option<WriteMode<DB>>,
    writer_settings: WriterPoolSettings,
}
impl<DB: Database> Default for PoolOptions<DB> {
    fn default() -> Self {
        Self::new()
    }
}
impl<DB: Database> PoolOptions<DB> {
    pub fn new() -> Self {
        Self {
            native: sqlx_native::pool::PoolOptions::new(),
            after_connect: None,
            write_mode: None,
            writer_settings: WriterPoolSettings::default(),
        }
    }
    fn map_native(
        mut self,
        update: impl FnOnce(sqlx_native::pool::PoolOptions<DB>) -> sqlx_native::pool::PoolOptions<DB>,
    ) -> Self {
        self.native = update(self.native);
        self
    }
    pub fn max_connections(self, value: u32) -> Self {
        self.map_native(|native| native.max_connections(value))
    }
    pub fn min_connections(self, value: u32) -> Self {
        self.map_native(|native| native.min_connections(value))
    }
    pub fn acquire_timeout(mut self, value: Duration) -> Self {
        self.writer_settings.acquire_timeout = Some(value);
        self.map_native(|native| native.acquire_timeout(value))
    }
    pub fn idle_timeout(mut self, value: impl Into<Option<Duration>>) -> Self {
        let value = value.into();
        self.writer_settings.idle_timeout = Some(value);
        self.map_native(|native| native.idle_timeout(value))
    }
    pub fn max_lifetime(mut self, value: impl Into<Option<Duration>>) -> Self {
        let value = value.into();
        self.writer_settings.max_lifetime = Some(value);
        self.map_native(|native| native.max_lifetime(value))
    }
    pub fn test_before_acquire(mut self, value: bool) -> Self {
        self.writer_settings.test_before_acquire = Some(value);
        self.map_native(|native| native.test_before_acquire(value))
    }
    pub fn acquire_time_level(mut self, value: log::LevelFilter) -> Self {
        self.writer_settings.acquire_time_level = Some(value);
        self.map_native(|native| native.acquire_time_level(value))
    }
    /// SQLx connection initialization callbacks use native driver connections.
    /// Their driver-internal setup statements are outside application diagnostics.
    pub fn after_connect<F>(mut self, callback: F) -> Self
    where
        F: for<'c> Fn(
                &'c mut DB::Connection,
                sqlx_native::pool::PoolConnectionMetadata,
            ) -> BoxFuture<'c, Result<(), Error>>
            + 'static
            + Send
            + Sync,
    {
        self.after_connect = Some(Arc::new(callback));
        self
    }
    fn split_native(
        self,
        options: Option<&<DB::Connection as NativeConnection>::Options>,
    ) -> (
        sqlx_native::pool::PoolOptions<DB>,
        Option<sqlx_native::pool::PoolOptions<DB>>,
        Option<WriteMode<DB>>,
    ) {
        let Self {
            native,
            after_connect,
            write_mode,
            writer_settings,
        } = self;
        let dedicated_writer = write_mode.is_some()
            && options.is_some_and(|opts| supports_dedicated_writer::<DB>(opts));
        let writer_native = dedicated_writer.then(|| writer_settings.build(after_connect.clone()));
        let native = match (after_connect, write_mode) {
            (None, None) => native,
            (Some(callback), None) => {
                native.after_connect(move |connection, metadata| callback(connection, metadata))
            }
            (callback, Some(write_mode)) => native.after_connect(move |connection, metadata| {
                let callback = callback.clone();
                Box::pin(async move {
                    if let Some(callback) = callback {
                        callback(&mut *connection, metadata).await?;
                    }
                    // 驱动设置（含 journal_mode）和调用方初始化完成后才进入只读。
                    write_mode(connection, false).await
                })
            }),
        };
        let active_write_mode = if dedicated_writer { None } else { write_mode };
        (native, writer_native, active_write_mode)
    }
    pub async fn connect(self, url: &str) -> Result<Pool<DB>, Error> {
        let options: <DB::Connection as NativeConnection>::Options = url.parse()?;
        self.connect_with(options).await
    }
    pub async fn connect_with(
        self,
        options: <DB::Connection as NativeConnection>::Options,
    ) -> Result<Pool<DB>, Error> {
        let (native, writer_native, write_mode) = self.split_native(Some(&options));
        let writer_options = writer_native.as_ref().map(|_| options.clone());
        let inner = native.connect_with(options).await?;
        let writer_pool = writer_native
            .map(|writer| writer.connect_lazy_with(writer_options.expect("cloned writer options")));
        Ok(Pool::wrap(inner, writer_pool, write_mode))
    }
    pub fn connect_lazy(self, url: &str) -> Result<Pool<DB>, Error> {
        let options: <DB::Connection as NativeConnection>::Options = url.parse()?;
        Ok(self.connect_lazy_with(options))
    }
    pub fn connect_lazy_with(
        self,
        options: <DB::Connection as NativeConnection>::Options,
    ) -> Pool<DB> {
        let (native, writer_native, write_mode) = self.split_native(Some(&options));
        let writer_options = writer_native.as_ref().map(|_| options.clone());
        let inner = native.connect_lazy_with(options);
        let writer_pool = writer_native
            .map(|writer| writer.connect_lazy_with(writer_options.expect("cloned writer options")));
        Pool::wrap(inner, writer_pool, write_mode)
    }
}
impl PoolOptions<sqlx_native::Postgres> {
    /// 从上限中划出一条惰性连接，保留主池的最小值和至少三条并发业务连接。
    /// 小池继续共享；两个池继承相同的初始化、存活检查和淘汰策略。
    pub async fn connect_with_serial_writer(self, url: &str) -> Result<PgPool, Error> {
        let max = self.native.get_max_connections();
        if max <= self.native.get_min_connections().max(3) {
            return self.connect(url).await;
        }
        let options: sqlx_native::postgres::PgConnectOptions = url.parse()?;
        let (native, _, _) = self.split_native(Some(&options));
        let writer = native.clone().max_connections(1).min_connections(0);
        let main = native
            .max_connections(max - 1)
            .connect_with(options.clone())
            .await?;
        Ok(Pool::wrap(
            main,
            Some(writer.connect_lazy_with(options)),
            None,
        ))
    }

    /// SQLx 归还连接时已做 ping 并完成取消清理。热连接直接复用，闲置后仍先检查存活。
    /// 只影响取用时的探测，不重试已经发出的业务 SQL。
    pub fn ping_after_idle(self, idle: Duration) -> Self {
        self.map_native(|native| {
            native
                .test_before_acquire(false)
                .before_acquire(move |conn, meta| {
                    Box::pin(async move {
                        if meta.idle_for >= idle {
                            conn.ping().await?;
                        }
                        Ok(true)
                    })
                })
        })
    }
}
impl PoolOptions<Sqlite> {
    /// 池连接在写租约外保持 `PRAGMA query_only`，只有 [`Pool::begin_write`] 与
    /// [`Pool::acquire_write`] 取得的连接可写；绕过写租约的写入以 `SQLITE_READONLY`
    /// 立即失败，而不是在并发时与持租约的写者争用数据库写锁。
    /// [`Pool::connect_options`] 建立的直连不受此约束。
    pub fn require_write_lease(mut self) -> Self {
        self.write_mode = Some(sqlite_write_mode);
        self
    }
}

// The lifetime belongs to a native SQLx transaction, not to a stored fabricated
// reference. Every variant safely borrows its original driver's connection.
enum ConnectionInner<'c, DB: Database> {
    Direct(DB::Connection),
    Pooled(sqlx_native::pool::PoolConnection<DB>),
    Transaction(sqlx_native::Transaction<'c, DB>),
}
pub struct ConnectionHandle<'c, DB: Database> {
    inner: ConnectionInner<'c, DB>,
    name: &'static str,
}
impl<DB: Database> fmt::Debug for ConnectionHandle<'_, DB> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("ConnectionHandle")
            .field("backend", &DB::NAME)
            .field("pool", &self.name)
            .finish_non_exhaustive()
    }
}
impl<DB: Database> ConnectionHandle<'_, DB> {
    fn raw(&mut self) -> &mut DB::Connection {
        match &mut self.inner {
            ConnectionInner::Direct(connection) => connection,
            ConnectionInner::Pooled(connection) => connection,
            ConnectionInner::Transaction(transaction) => transaction,
        }
    }
    pub async fn begin(&mut self) -> Result<Transaction<'_, DB>, Error> {
        let name = self.name;
        let mut phase = transaction_begin_phase::<DB>(name);
        let result = match self.raw().begin().await {
            Ok(transaction) => Ok(Transaction {
                handle: ConnectionHandle {
                    inner: ConnectionInner::Transaction(transaction),
                    name,
                },
            }),
            Err(error) => Err(error),
        };
        phase.finish(result.as_ref().err());
        result
    }
    pub fn begin_with(
        &mut self,
        statement: impl SqlSafeStr,
    ) -> impl Future<Output = Result<Transaction<'_, DB>, Error>> + Send + '_ {
        let name = self.name;
        let future = self.raw().begin_with(statement.into_sql_str());
        async move {
            let mut phase = transaction_begin_phase::<DB>(name);
            let result = match future.await {
                Ok(transaction) => Ok(Transaction {
                    handle: ConnectionHandle {
                        inner: ConnectionInner::Transaction(transaction),
                        name,
                    },
                }),
                Err(error) => Err(error),
            };
            phase.finish(result.as_ref().err());
            result
        }
    }
    pub fn close_on_drop(&mut self) {
        if let ConnectionInner::Pooled(connection) = &mut self.inner {
            connection.close_on_drop();
        }
    }
    pub async fn ping(&mut self) -> Result<(), Error> {
        self.raw().ping().await
    }
    pub async fn close(self) -> Result<(), Error> {
        let name = self.name;
        match self.inner {
            ConnectionInner::Direct(connection) => connection.close().await,
            ConnectionInner::Pooled(connection) => connection.close().await,
            ConnectionInner::Transaction(transaction) => {
                let mut phase = transaction_rollback_phase::<DB>(name);
                let result = transaction.rollback().await;
                phase.finish(result.as_ref().err());
                result
            }
        }
    }
}
impl<DB: Database> ConnectionHandle<'static, DB> {
    pub async fn connect(url: &str) -> Result<Self, Error> {
        DB::Connection::connect(url).await.map(|connection| Self {
            inner: ConnectionInner::Direct(connection),
            name: "direct",
        })
    }
    pub async fn connect_with(
        options: &<DB::Connection as NativeConnection>::Options,
    ) -> Result<Self, Error> {
        options.connect().await.map(|connection| Self {
            inner: ConnectionInner::Direct(connection),
            name: "direct",
        })
    }
}
impl ConnectionHandle<'_, Sqlite> {
    pub async fn lock_handle(
        &mut self,
    ) -> Result<sqlx_native::sqlite::LockedSqliteHandle<'_>, Error> {
        self.raw().lock_handle().await
    }
    #[cfg(feature = "sqlite-deserialize")]
    pub async fn serialize(
        &mut self,
        schema: Option<&str>,
    ) -> Result<sqlx_native::sqlite::SqliteOwnedBuf, Error> {
        self.raw().serialize(schema).await
    }
    #[cfg(feature = "sqlite-deserialize")]
    pub async fn deserialize(
        &mut self,
        schema: Option<&str>,
        data: sqlx_native::sqlite::SqliteOwnedBuf,
        read_only: bool,
    ) -> Result<(), Error> {
        self.raw().deserialize(schema, data, read_only).await
    }
}

#[derive(Debug)]
pub struct PoolConnection<DB: Database> {
    handle: ConnectionHandle<'static, DB>,
}
impl<DB: Database> Deref for PoolConnection<DB> {
    type Target = ConnectionHandle<'static, DB>;
    fn deref(&self) -> &Self::Target {
        &self.handle
    }
}
impl<DB: Database> DerefMut for PoolConnection<DB> {
    fn deref_mut(&mut self) -> &mut Self::Target {
        &mut self.handle
    }
}
#[derive(Debug)]
pub struct Transaction<'c, DB: Database> {
    handle: ConnectionHandle<'c, DB>,
}
impl<'c, DB: Database> Deref for Transaction<'c, DB> {
    type Target = ConnectionHandle<'c, DB>;
    fn deref(&self) -> &Self::Target {
        &self.handle
    }
}
impl<DB: Database> DerefMut for Transaction<'_, DB> {
    fn deref_mut(&mut self) -> &mut Self::Target {
        &mut self.handle
    }
}
impl<DB: Database> Transaction<'_, DB> {
    pub async fn commit(self) -> Result<(), Error> {
        let name = self.handle.name;
        let mut phase = transaction_commit_phase::<DB>(name);
        let result = match self.handle.inner {
            ConnectionInner::Transaction(transaction) => transaction.commit().await,
            _ => unreachable!("transaction handle invariant"),
        };
        phase.finish(result.as_ref().err());
        result
    }
    pub async fn rollback(self) -> Result<(), Error> {
        let name = self.handle.name;
        let mut phase = transaction_rollback_phase::<DB>(name);
        let result = match self.handle.inner {
            ConnectionInner::Transaction(transaction) => transaction.rollback().await,
            _ => unreachable!("transaction handle invariant"),
        };
        phase.finish(result.as_ref().err());
        result
    }
}

macro_rules! executor {
    ($db:ty) => {
        impl<'c> Executor<'c> for &'c Pool<$db> {
            type Database = $db;
            fn fetch_many<'e, 'q: 'e, Q>(
                self,
                query: Q,
            ) -> BoxStream<
                'e,
                Result<Either<<$db as Database>::QueryResult, <$db as Database>::Row>, Error>,
            >
            where
                'c: 'e,
                Q: 'q + Execute<'q, $db>,
            {
                diagnostics::observe_named(&self.inner, self.name).fetch_many(query)
            }
            fn fetch_optional<'e, 'q: 'e, Q>(
                self,
                query: Q,
            ) -> BoxFuture<'e, Result<Option<<$db as Database>::Row>, Error>>
            where
                'c: 'e,
                Q: 'q + Execute<'q, $db>,
            {
                diagnostics::observe_named(&self.inner, self.name).fetch_optional(query)
            }
            fn prepare_with<'e>(
                self,
                sql: SqlStr,
                parameters: &'e [<$db as Database>::TypeInfo],
            ) -> BoxFuture<'e, Result<<$db as Database>::Statement, Error>>
            where
                'c: 'e,
            {
                (&self.inner).prepare_with(sql, parameters)
            }
            fn describe<'e>(self, sql: SqlStr) -> BoxFuture<'e, Result<Describe<$db>, Error>>
            where
                'c: 'e,
            {
                (&self.inner).describe(sql)
            }
            delegate_executor_methods!($db, pool);
        }
        impl<'c, 'owned> Executor<'c> for &'c mut ConnectionHandle<'owned, $db> {
            type Database = $db;
            fn fetch_many<'e, 'q: 'e, Q>(
                self,
                query: Q,
            ) -> BoxStream<
                'e,
                Result<Either<<$db as Database>::QueryResult, <$db as Database>::Row>, Error>,
            >
            where
                'c: 'e,
                Q: 'q + Execute<'q, $db>,
            {
                let name = self.name;
                diagnostics::observe_named(self.raw(), name).fetch_many(query)
            }
            fn fetch_optional<'e, 'q: 'e, Q>(
                self,
                query: Q,
            ) -> BoxFuture<'e, Result<Option<<$db as Database>::Row>, Error>>
            where
                'c: 'e,
                Q: 'q + Execute<'q, $db>,
            {
                let name = self.name;
                diagnostics::observe_named(self.raw(), name).fetch_optional(query)
            }
            fn prepare_with<'e>(
                self,
                sql: SqlStr,
                parameters: &'e [<$db as Database>::TypeInfo],
            ) -> BoxFuture<'e, Result<<$db as Database>::Statement, Error>>
            where
                'c: 'e,
            {
                self.raw().prepare_with(sql, parameters)
            }
            fn describe<'e>(self, sql: SqlStr) -> BoxFuture<'e, Result<Describe<$db>, Error>>
            where
                'c: 'e,
            {
                self.raw().describe(sql)
            }
            delegate_executor_methods!($db, connection);
        }
    };
}

// Override defaults so the disabled path returns the upstream future/stream
// directly, rather than layering an additional collect/filter allocation.
macro_rules! delegated {
    (pool, $self:ident, $method:ident, $query:ident) => {
        diagnostics::observe_named(&$self.inner, $self.name).$method($query)
    };
    (connection, $self:ident, $method:ident, $query:ident) => {{
        let name = $self.name;
        diagnostics::observe_named($self.raw(), name).$method($query)
    }};
}
macro_rules! delegate_executor_methods {
    ($db:ty, $kind:ident) => {
        fn execute<'e, 'q: 'e, Q>(
            self,
            query: Q,
        ) -> BoxFuture<'e, Result<<$db as Database>::QueryResult, Error>>
        where
            'c: 'e,
            Q: 'q + Execute<'q, $db>,
        {
            delegated!($kind, self, execute, query)
        }
        fn execute_many<'e, 'q: 'e, Q>(
            self,
            query: Q,
        ) -> BoxStream<'e, Result<<$db as Database>::QueryResult, Error>>
        where
            'c: 'e,
            Q: 'q + Execute<'q, $db>,
        {
            delegated!($kind, self, execute_many, query)
        }
        fn fetch<'e, 'q: 'e, Q>(
            self,
            query: Q,
        ) -> BoxStream<'e, Result<<$db as Database>::Row, Error>>
        where
            'c: 'e,
            Q: 'q + Execute<'q, $db>,
        {
            delegated!($kind, self, fetch, query)
        }
        fn fetch_all<'e, 'q: 'e, Q>(
            self,
            query: Q,
        ) -> BoxFuture<'e, Result<Vec<<$db as Database>::Row>, Error>>
        where
            'c: 'e,
            Q: 'q + Execute<'q, $db>,
        {
            delegated!($kind, self, fetch_all, query)
        }
        fn fetch_one<'e, 'q: 'e, Q>(
            self,
            query: Q,
        ) -> BoxFuture<'e, Result<<$db as Database>::Row, Error>>
        where
            'c: 'e,
            Q: 'q + Execute<'q, $db>,
        {
            delegated!($kind, self, fetch_one, query)
        }
    };
}
executor!(Sqlite);
executor!(Postgres);

// Only migration control delegates directly to the native driver. No Acquire or
// Connection implementation exposes an accidental unobserved application path.
impl<DB: Database> sqlx_native::migrate::Migrate for ConnectionHandle<'_, DB>
where
    DB::Connection: sqlx_native::migrate::Migrate,
{
    fn create_schema_if_not_exists<'e>(
        &'e mut self,
        name: &'e str,
    ) -> BoxFuture<'e, Result<(), sqlx_native::migrate::MigrateError>> {
        self.raw().create_schema_if_not_exists(name)
    }
    fn ensure_migrations_table<'e>(
        &'e mut self,
        name: &'e str,
    ) -> BoxFuture<'e, Result<(), sqlx_native::migrate::MigrateError>> {
        self.raw().ensure_migrations_table(name)
    }
    fn dirty_version<'e>(
        &'e mut self,
        name: &'e str,
    ) -> BoxFuture<'e, Result<Option<i64>, sqlx_native::migrate::MigrateError>> {
        self.raw().dirty_version(name)
    }
    fn list_applied_migrations<'e>(
        &'e mut self,
        name: &'e str,
    ) -> BoxFuture<
        'e,
        Result<Vec<sqlx_native::migrate::AppliedMigration>, sqlx_native::migrate::MigrateError>,
    > {
        self.raw().list_applied_migrations(name)
    }
    fn lock(&mut self) -> BoxFuture<'_, Result<(), sqlx_native::migrate::MigrateError>> {
        self.raw().lock()
    }
    fn unlock(&mut self) -> BoxFuture<'_, Result<(), sqlx_native::migrate::MigrateError>> {
        self.raw().unlock()
    }
    fn apply<'e>(
        &'e mut self,
        name: &'e str,
        migration: &'e sqlx_native::migrate::Migration,
    ) -> BoxFuture<'e, Result<Duration, sqlx_native::migrate::MigrateError>> {
        self.raw().apply(name, migration)
    }
    fn revert<'e>(
        &'e mut self,
        name: &'e str,
        migration: &'e sqlx_native::migrate::Migration,
    ) -> BoxFuture<'e, Result<Duration, sqlx_native::migrate::MigrateError>> {
        self.raw().revert(name, migration)
    }
    fn skip<'e>(
        &'e mut self,
        name: &'e str,
        migration: &'e sqlx_native::migrate::Migration,
    ) -> BoxFuture<'e, Result<(), sqlx_native::migrate::MigrateError>> {
        self.raw().skip(name, migration)
    }
}
