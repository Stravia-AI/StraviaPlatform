//! 离线 v1 → PG18；源必须停写。失败时保留源与原始备份，另建空目标后重试。
mod copy;
mod ddl;
mod fts;
mod mapping;
pub mod orchestrator;
mod preflight;
mod source;
mod staging;
use staging::Staging;
mod verify;
use anyhow::{Context, Result, ensure};
use chrono::{DateTime, NaiveDate, Utc};
use serde::Serialize;
use serde_json::{Value, json};
use source::{Schema, Source};
use sqlx::AssertSqlSafe as Safe;
use std::{
    path::{Path, PathBuf},
    sync::{
        Arc,
        atomic::{AtomicBool, AtomicI32, Ordering},
    },
    time::{Duration, Instant},
};
use stravia_db::{DbPool, PartitionMaintenancePlan, PgPoolConfig};
pub use stravia_host::SqliteUpgrade;

/// 同时用于迁移的工作数上限和临时 PG 的每工作连接内存预算。
pub fn parallelism() -> usize {
    (std::thread::available_parallelism().map_or(1, usize::from) / 2).clamp(2, 8)
}

type Pg = <sqlx::Postgres as sqlx::Database>::Connection;
pub enum MigrationSource<'a> {
    Postgres(&'a str),
    Sqlite(&'a Path, &'a dyn SqliteUpgrade),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum MigrationStage {
    Preflight,
    CopyAndBackup,
    SqliteUpgrade,
    PgInit,
    FtsExport,
    Load,
    Import,
    Index,
    ValidateFk,
    Verify,
    Analyze,
    Cutover,
}

#[derive(Debug, Clone, Copy, Serialize)]
pub struct MigrationProgress {
    pub stage: MigrationStage,
    pub completed: u64,
    pub total: Option<u64>,
    pub message: &'static str,
}

/// 阶段变更和完成事件不节流。取消只在安全边界生效，不强制丢弃执行中的事务。
pub struct Progress<'a> {
    started: Instant,
    cancelled: &'a AtomicBool,
    callback: Box<dyn FnMut(MigrationProgress) + Send + 'a>,
    last: Option<(Instant, MigrationProgress)>,
}
impl<'a> Progress<'a> {
    pub fn new(
        cancelled: &'a AtomicBool,
        callback: impl FnMut(MigrationProgress) + Send + 'a,
    ) -> Self {
        Self {
            started: Instant::now(),
            cancelled,
            callback: Box::new(callback),
            last: None,
        }
    }
    fn check(&self) -> Result<(), MigrationError> {
        if self.cancelled.load(Ordering::Acquire) {
            Err(MigrationError::Cancelled)
        } else {
            Ok(())
        }
    }
    fn emit(
        &mut self,
        stage: MigrationStage,
        completed: u64,
        total: Option<u64>,
        message: &'static str,
    ) -> Result<(), MigrationError> {
        self.check()?;
        if let Some((at, prev)) = self.last
            && prev.stage == stage
            && prev.message == message
            && prev.total == total
            && (total.is_some() || prev.completed > 0 || completed == 0)
            && total != Some(completed)
            && at.elapsed() < Duration::from_millis(100)
            && total.is_none_or(|n| completed.abs_diff(prev.completed) < n.div_ceil(100))
        {
            return Ok(());
        }
        let event = MigrationProgress {
            stage,
            completed,
            total,
            message,
        };
        self.last = Some((Instant::now(), event));
        (self.callback)(event);
        self.check()
    }
}

#[derive(Debug, Clone, Serialize)]
pub struct MigrationReport {
    pub ok: bool,
    #[serde(skip_serializing_if = "serde_json::Map::is_empty")]
    pub tables: serde_json::Map<String, Value>,
    #[serde(flatten)]
    pub details: serde_json::Map<String, Value>,
}
impl MigrationReport {
    fn failure(message: &str) -> Self {
        Self {
            ok: false,
            tables: Default::default(),
            details: [("error".into(), json!(message))].into_iter().collect(),
        }
    }
}

#[derive(Debug, thiserror::Error)]
pub enum MigrationError {
    #[error(
        "Insufficient space at {path}: need {required_bytes} bytes, available {available_bytes}"
    )]
    DiskSpace {
        required_bytes: u64,
        available_bytes: u64,
        path: PathBuf,
    },
    #[error("{summary}")]
    DirtyData {
        summary: String,
        report: Box<MigrationReport>,
    },
    #[error("verifying {table}: {message}")]
    VerifyFailed { table: String, message: String },
    #[error("{message}")]
    Unsupported { message: String },
    #[error("SQLite source changed during migration")]
    SourceModified,
    #[error("target schema must be empty; use a fresh schema")]
    TargetNotEmpty,
    #[error("Migration cancelled")]
    Cancelled,
    #[error("Migration I/O failed: {0}")]
    Io(std::io::ErrorKind),
    #[error("{message}")]
    Database {
        message: String,
        table: Option<String>,
    },
}

#[derive(Debug, thiserror::Error)]
#[error("{phase} {table}")]
struct TableContext {
    phase: String,
    table: String,
}
fn at_table(phase: impl Into<String>, table: &str) -> TableContext {
    TableContext {
        phase: phase.into(),
        table: table.into(),
    }
}
impl From<std::io::Error> for MigrationError {
    fn from(e: std::io::Error) -> Self {
        Self::Io(e.kind())
    }
}
impl MigrationError {
    pub fn report(&self) -> MigrationReport {
        match self {
            Self::DirtyData { report, .. } => *report.clone(),
            Self::DiskSpace { .. } => MigrationReport::failure("disk_space"),
            _ => MigrationReport::failure(&self.to_string()),
        }
    }
    /// 启动失败诊断不写业务键、冲突分组或原始值。命令行显式预检仍可定位问题行。
    pub fn diagnostic(
        &self,
        event: Option<MigrationProgress>,
        elapsed: Duration,
    ) -> MigrationReport {
        let mut report = self.report();
        report.details.retain(|key, _| {
            matches!(
                key.as_str(),
                "error" | "phase" | "table" | "column" | "category" | "invalid_rows" | "violations"
            )
        });
        let table = match self {
            Self::VerifyFailed { table, .. } if table != "target schema" => Some(table.as_str()),
            Self::Database { table, .. } => table.as_deref(),
            // 进度描述最近完成的任务，不能证明哪个任务失败。
            _ => None,
        };
        report
            .details
            .entry("table")
            .or_insert_with(|| json!(table));
        report.details.insert(
            "stage".into(),
            json!(event.map_or(MigrationStage::Preflight, |e| e.stage)),
        );
        report
            .details
            .insert("elapsed_ms".into(), json!(elapsed.as_millis()));
        report
    }
    fn dirty(summary: String, table: &str) -> Self {
        let mut report = MigrationReport::failure(&summary);
        report.details.insert("phase".into(), json!("preflight"));
        report.details.insert("table".into(), json!(table));
        Self::DirtyData {
            summary,
            report: Box::new(report),
        }
    }
    fn database(message: &str) -> Self {
        Self::Database {
            table: None,
            message: message.into(),
        }
    }
    fn sanitize(err: anyhow::Error) -> Self {
        let table = err.downcast_ref::<TableContext>().map(|c| c.table.clone());
        let err = match err.downcast::<Self>() {
            Ok(e) => return e,
            Err(e) => e,
        };
        // 驱动和依赖的错误链可能包含连接参数或业务行，不透传。
        if let Some(sql) = err
            .chain()
            .find_map(|cause| cause.downcast_ref::<sqlx::Error>())
        {
            let state = sql.as_database_error().and_then(|d| d.code()).filter(|c| {
                c.len() == 5
                    && c.bytes()
                        .all(|b| b.is_ascii_uppercase() || b.is_ascii_digit())
            });
            let phase = if err
                .chain()
                .next()
                .is_some_and(|outer| !outer.is::<sqlx::Error>())
            {
                err.to_string()
            } else {
                "database operation failed".into()
            };
            return Self::Database {
                table,
                message: format!("{phase} ({})", state.as_deref().unwrap_or("driver")),
            };
        }
        if let Some(io) = err.downcast_ref::<std::io::Error>() {
            return Self::Io(io.kind());
        }
        if err.chain().any(|cause| cause.is::<rusqlite::Error>()) {
            let phase = err
                .downcast_ref::<TableContext>()
                .map(ToString::to_string)
                .unwrap_or_else(|| "database operation failed".into());
            return Self::Database {
                table,
                message: format!("{phase} (sqlite)"),
            };
        }
        if table.is_some() {
            let phase = err.to_string();
            let message = match err.chain().nth(1) {
                Some(inner) => format!("{phase}: {inner}"),
                None => phase,
            };
            return Self::Database { message, table };
        }
        Self::Unsupported {
            message: err.to_string(),
        }
    }
}
#[cfg(test)]
#[test]
fn table_errors_keep_contract_reasons_but_redact_drivers() {
    let sanitize =
        |e: anyhow::Error| MigrationError::sanitize(e.context(at_table("exporting", "contents")));
    let io = std::io::Error::new(std::io::ErrorKind::PermissionDenied, "private path");
    assert!(matches!(
        sanitize(io.into()),
        MigrationError::Io(std::io::ErrorKind::PermissionDenied)
    ));
    for (error, expected) in [
        (
            anyhow::Error::new(rusqlite::Error::InvalidColumnName("private data".into()))
                .context("reading SQLite FTS index"),
            "exporting contents (sqlite)",
        ),
        (
            sqlx::Error::Protocol("private data".into()).into(),
            "exporting contents (driver)",
        ),
        (
            anyhow::anyhow!("COPY row count mismatch"),
            "exporting contents: COPY row count mismatch",
        ),
    ] {
        assert!(
            matches!(sanitize(error), MigrationError::Database { table, message } if table.as_deref()==Some("contents") && message==expected)
        );
    }
}

#[cfg(test)]
#[tokio::test]
#[ignore = "requires isolated PostgreSQL 18"]
async fn failed_worker_releases_peer_lock_before_discard() -> Result<()> {
    let cluster = stravia_db::test_harness::LocalPg18Cluster::start()?;
    let pool = DbPool::connect(PgPoolConfig::server(cluster.admin_url())).await?;
    let mut db = pool.direct().acquire().await?;
    exec(
        &mut db,
        "CREATE TABLE slow_import AS SELECT 1 AS id; CREATE SEQUENCE vendor_plugin_check_seq"
            .into(),
    )
    .await?;
    let oid: i64 = sqlx::query_scalar("SELECT 'slow_import'::regclass::oid::bigint")
        .fetch_one(&mut *db)
        .await?;
    let cancel = AtomicBool::new(false);
    let slow_pid = Arc::new(AtomicI32::new(0));
    let observed = slow_pid.clone();
    tokio::time::timeout(Duration::from_secs(10), async {
        let error =
            workers(
                (&pool, &mut db),
                2,
                [true, false],
                &mut Progress::new(&cancel, |_| {}),
                MigrationStage::Import,
                2,
                move |slow, _, conn| {
                    let observed = observed.clone();
                    Box::pin(async move {
                        if slow {
                            sqlx::query("SELECT pg_sleep(60) FROM slow_import")
                                .execute(conn)
                                .await?;
                            return Ok(("slow_import", ()));
                        }
                        // 等待服务端实际持锁，再让同伴失败，不依赖调度顺序。
                        let pid =
                            loop {
                                if let Some(pid) = sqlx::query_scalar(
                            "SELECT pid FROM pg_locks WHERE relation='slow_import'::regclass
                             AND granted AND mode='AccessShareLock'",
                        ).fetch_optional(&mut *conn).await? {
                            break pid;
                        }
                                tokio::task::yield_now().await;
                            };
                        observed.store(pid, Ordering::Release);
                        anyhow::bail!("peer failed");
                    })
                },
            )
            .await
            .unwrap_err();
        assert_eq!(error.to_string(), "peer failed");
        staging::discard(&mut db, &[oid]).await?;
        let alive: bool =
            sqlx::query_scalar("SELECT EXISTS(SELECT FROM pg_stat_activity WHERE pid=$1)")
                .bind(slow_pid.load(Ordering::Acquire))
                .fetch_one(&mut *db)
                .await?;
        assert!(!alive);
        drop(db);
        pool.close().await;
        Ok::<_, anyhow::Error>(())
    })
    .await?
}

#[cfg(test)]
#[test]
fn diagnostic_does_not_blame_last_successful_worker() {
    let event = Some(MigrationProgress {
        stage: MigrationStage::ValidateFk,
        completed: 12,
        total: Some(53),
        message: "history_search_interactions",
    });
    let err = anyhow::Error::new(sqlx::Error::RowNotFound)
        .context(at_table("ValidateFk", "inference_run_observations"));
    assert_eq!(
        MigrationError::sanitize(err)
            .diagnostic(event, Duration::ZERO)
            .details["table"],
        "inference_run_observations"
    );
    assert!(
        MigrationError::database("failed")
            .diagnostic(event, Duration::ZERO)
            .details["table"]
            .is_null()
    );
}

#[cfg(test)]
#[tokio::test]
async fn cancelled_desktop_task_never_connects() {
    let result = tokio::spawn(async {
        let cancel = AtomicBool::new(true);
        migrate_and_verify(
            MigrationSource::Postgres(""),
            "",
            &mut Progress::new(&cancel, |_| {}),
        )
        .await
    })
    .await
    .expect("migration task");
    assert!(matches!(result, Err(MigrationError::Cancelled)));
}

#[cfg(test)]
#[test]
fn progress_forwards_stage_percent_timeout_and_completion() -> Result<()> {
    let cancel = AtomicBool::new(false);
    let mut events = Vec::new();
    let mut progress = Progress::new(&cancel, |event| events.push((event.stage, event.completed)));
    use MigrationStage::{Import, Verify};
    progress.emit(Import, 0, Some(1000), "Import")?;
    // 固定时间窗口，测试不依赖调度延迟。
    progress.last.as_mut().expect("first event").0 = Instant::now() + Duration::from_secs(1);
    progress.emit(Import, 9, Some(1000), "Import")?;
    progress.emit(Import, 10, Some(1000), "Import")?;
    progress.last.as_mut().expect("percent event").0 = Instant::now() - Duration::from_millis(100);
    progress.emit(Import, 11, Some(1000), "Import")?;
    progress.emit(Verify, 999, Some(1000), "Verify")?;
    progress.emit(Verify, 1000, Some(1000), "Verify")?;
    drop(progress);
    assert_eq!(
        events,
        [
            (Import, 0),
            (Import, 10),
            (Import, 11),
            (Verify, 999),
            (Verify, 1000)
        ]
    );
    Ok(())
}

// 外接库不能修改共享锁表。按最宽父表的叶子数为索引、FK 两端和其他会话留余量。
async fn lock_parallelism(pool: &DbPool) -> Result<usize> {
    let capacity: i64 = sqlx::query_scalar("SELECT current_setting('max_connections')::bigint * current_setting('max_locks_per_transaction')::bigint / (16 * coalesce(max(n),1))
        FROM (SELECT count(*) n FROM pg_inherits i JOIN pg_class p ON p.oid=i.inhparent
        WHERE p.relnamespace=quote_ident(current_schema())::regnamespace AND p.relkind='p' GROUP BY p.oid) parents")
        .fetch_one(pool.direct()).await?;
    Ok((capacity as usize).clamp(1, parallelism()))
}

// 独立调度 CPU 密集的行编码与摘要，不能只在一个 Future 中轮询所有 COPY。
// 首个错误或外部取消后先回收同一持锁进程内的所有任务，再向宿主返回。
async fn workers<I, T, F>(
    (pool, db): (&DbPool, &mut Pg),
    limit: usize,
    items: impl IntoIterator<Item = I>,
    progress: &mut Progress<'_>,
    stage: MigrationStage,
    total: u64,
    work: F,
) -> Result<Vec<T>>
where
    I: Send + 'static,
    T: Send + 'static,
    F: Fn(I, Arc<AtomicBool>, &mut Pg) -> futures::future::BoxFuture<'_, Result<(&'static str, T)>>
        + Clone
        + Send
        + 'static,
{
    // 每个并发槽复用同一物理连接，整个阶段只查一次 PID，不按表往返。
    let active: Arc<[_]> = (0..limit).map(|_| AtomicI32::new(0)).collect();
    let mut idle: Vec<_> = (0..limit).map(|slot| (slot, None)).collect();
    let stop = Arc::new(AtomicBool::new(false));
    let mut queue = items.into_iter();
    let mut tasks = tokio::task::JoinSet::new();
    let mut results = Vec::new();
    let mut tick = tokio::time::interval(Duration::from_millis(100));
    let result = async {
        loop {
            progress.check()?;
            while tasks.len() < limit {
                let Some(item) = queue.next() else {
                    break;
                };
                let (slot, cached) = idle.pop().expect("one slot per worker");
                let pool = pool.clone();
                let active = active.clone();
                let work = work.clone();
                let stop = stop.clone();
                tasks.spawn(async move {
                    let (mut conn, pid) = match cached {
                        Some(pair) => pair,
                        None => {
                            let mut conn = pool.direct().acquire().await?;
                            let pid = sqlx::query_scalar("SELECT pg_catalog.pg_backend_pid()")
                                .fetch_one(&mut *conn)
                                .await?;
                            (conn, pid)
                        }
                    };
                    active[slot].store(pid, Ordering::Release);
                    let output = work(item, stop, &mut conn).await?;
                    active[slot].store(0, Ordering::Release);
                    Ok::<_, anyhow::Error>((slot, (conn, pid), output))
                });
            }
            tokio::select! {
                _=tick.tick()=>continue,
                next=tasks.join_next()=>{
                    let Some(next)=next else {break;};
                    let (slot,conn,(table,value))=next.context("migration worker failed")??;
                    idle.push((slot,Some(conn)));
                    results.push(value);
                    // 最后一张表由调用方在附加校验和事务提交后报告。
                    if (results.len() as u64) < total {
                        progress.emit(stage,results.len() as u64,Some(total),table)?;
                    }
                }
            }
        }
        Ok(results)
    }
    .await;
    if result.is_err() {
        stop.store(true, Ordering::Release);
        tasks.shutdown().await;
        // 丢弃 Future 不会取消服务端语句；先终止残留会话，避免清理等待其表锁。
        for slot in active.iter() {
            let pid = slot.load(Ordering::Acquire);
            if pid == 0 {
                continue;
            }
            if sqlx::query_scalar::<_, bool>("SELECT pg_catalog.pg_terminate_backend($1, 1000)")
                .bind(pid)
                .fetch_one(&mut *db)
                .await
                .is_err()
            {
                tracing::warn!(pid, "Could not terminate migration worker");
            }
        }
    }
    result
}

async fn exec(db: &mut Pg, sql: String) -> Result<()> {
    sqlx::raw_sql(Safe(sql)).execute(db).await?;
    Ok(())
}

pub async fn migrate_and_verify(
    source: MigrationSource<'_>,
    target_pg_url: &str,
    progress: &mut Progress<'_>,
) -> Result<MigrationReport, MigrationError> {
    execute(source, target_pg_url, true, progress)
        .await
        .map_err(MigrationError::sanitize)
}
pub async fn verify_only(
    source: MigrationSource<'_>,
    target_pg_url: &str,
    progress: &mut Progress<'_>,
) -> Result<MigrationReport, MigrationError> {
    execute(source, target_pg_url, false, progress)
        .await
        .map_err(MigrationError::sanitize)
}
async fn execute(
    source: MigrationSource<'_>,
    target_pg_url: &str,
    migrate: bool,
    progress: &mut Progress<'_>,
) -> Result<MigrationReport> {
    progress.check()?;
    let sqlite = match &source {
        MigrationSource::Sqlite(path, _) => Some(path.canonicalize()?),
        _ => None,
    };
    let pg_url = match &source {
        MigrationSource::Postgres(url) => Some(*url),
        _ => None,
    };
    let (src, skip_fingerprints) = Source::open(source).await?;
    let pool = DbPool::connect(PgPoolConfig::server(target_pg_url))
        .await
        .map_err(|_| MigrationError::database("Cannot connect to PostgreSQL 18 target"))?;
    let result = execute_connected(
        pool.clone(),
        src,
        skip_fingerprints,
        sqlite,
        pg_url,
        migrate,
        progress,
    )
    .await;
    pool.close().await;
    result
}

async fn execute_connected(
    pool: DbPool,
    mut src: Source,
    skip_fingerprints: bool,
    sqlite: Option<PathBuf>,
    pg_url: Option<&str>,
    migrate: bool,
    progress: &mut Progress<'_>,
) -> Result<MigrationReport> {
    use MigrationStage::*;
    let same = mapping::SAME
        .split_whitespace()
        .filter(|table| !skip_fingerprints || *table != "provider_model_fingerprints");
    let mut db = pool
        .direct()
        .acquire()
        .await
        .context("Cannot acquire target connection")?;
    let version: i32 = sqlx::query_scalar("SELECT current_setting('server_version_num')::int")
        .fetch_one(&mut *db)
        .await?;
    ensure!(version >= 180000, "target requires PostgreSQL >=18");
    let ok: bool = sqlx::query_scalar("SELECT datlocprovider='b' AND datlocale='C.UTF-8' FROM pg_database WHERE datname=current_database()")
        .fetch_one(&mut *db).await?;
    ensure!(ok, "target requires builtin / C.UTF-8");
    // 基线、分区维护与导入使用池中的不同连接。只允许一个有效目标，禁止跨 schema 回退。
    let isolated: bool = sqlx::query_scalar("SELECT cardinality(current_schemas(false))=1 AND current_schema() NOT LIKE 'pg\\_%' AND current_schema() <> 'information_schema'")
        .fetch_one(&mut *db).await?;
    ensure!(
        isolated,
        "target search_path must resolve to a single application schema"
    );
    let ee: bool = sqlx::query_scalar("SELECT to_regclass('_stravia_ee_migrations') IS NOT NULL")
        .fetch_one(&mut *db)
        .await?;
    ensure!(!ee, "EE target requires the EE migration tool");
    let owned_tables = if migrate {
        // 延续原来的空库判定：预装扩展会自带函数和类型，不算已有业务关系。
        let empty: bool = sqlx::query_scalar(
            "SELECT NOT EXISTS(SELECT FROM pg_class WHERE relnamespace=pg_catalog.quote_ident(current_schema())::regnamespace) AND NOT EXISTS(SELECT FROM pg_proc WHERE pronamespace=quote_ident(current_schema())::regnamespace AND starts_with(proname,'_stravia_v1_'))",
        )
        .fetch_one(&mut *db)
        .await?;
        ensure!(empty, MigrationError::TargetNotEmpty);
        progress.check()?;
        let baseline = stravia_db::apply_ce_baseline(&pool)
            .await
            .map_err(|_| MigrationError::database("failed to apply CE baseline"))?;
        ensure!(baseline.applied_now, MigrationError::TargetNotEmpty);
        // 只登记本次在空 schema 创建的顶层表，不按失败时的目录通配删除。
        sqlx::query_scalar::<_,i64>("SELECT oid::bigint FROM pg_class WHERE relnamespace=quote_ident(current_schema())::regnamespace AND relkind IN ('p','r') AND NOT relispartition").fetch_all(&mut *db).await?
    } else {
        Vec::new()
    };
    let result = async {
        ensure!(
            pool.check_ce_migrations_applied()
                .await
                .map_err(|_| MigrationError::database("target CE migration ledger unavailable"))?,
            "target CE migration mismatch"
        );
        // v1 投影只支持明确核验过的 CE 版本，不能随运行时自动扩大目标。
        let versions: Vec<i64> =
            sqlx::query_scalar("SELECT version FROM _stravia_migrations ORDER BY version")
                .fetch_all(&mut *db)
                .await?;
        ensure!(
            versions.into_iter().eq(1..=mapping::CE_TARGET_VERSION),
            "Expected CE baseline 0001..{:04}",
            mapping::CE_TARGET_VERSION
        );
        // 只读复核的暂存对象只在此连接中可见。迁移期间双方必须离线，失败禁止切流。
        exec(
            &mut db,
            "SET timezone='UTC'; SET DateStyle='ISO, YMD'".into(),
        )
        .await?;
        let tables: Vec<_> = same
            .clone()
            .chain(mapping::MERGED.split_whitespace())
            .collect();
        let direct = if sqlite.is_some() { copy::DIRECT } else { &[] };
        let staging = if migrate {
            Staging::Shared
        } else {
            Staging::Private
        };
        let staged: Vec<_> = same
            .clone()
            .chain(mapping::EXTRA.split_whitespace())
            .filter(|t| !(direct.contains(t) || sqlite.is_some() && copy::NODE_PARTS.contains(t)))
            .collect();
        // 先导出 FTS，再连续报告按表加载，避免加载进度中途回跳。
        let warnings = src
            .export_fts(&mut db, staging, progress)
            .await
            .with_context(|| at_table("exporting", "history_search_segments"))?;
        let schema =
            staging::load(&pool, &mut db, &mut src, staged, pg_url, staging, progress).await?;
        progress.emit(Load, 0, None, "Preparing projections")?;
        let mut tx = sqlx::Connection::begin(&mut *db).await?;
        preflight::constraints(&mut tx, staging).await?;
        progress.check()?;
        mapping::prepare(&mut tx, progress, staging, &mut src)
            .await
            .context("preparing v1 folds")?;
        let mut plan = Vec::new();
        for &table in &tables {
            if direct.contains(&table) {
                plan.push((table, None));
                continue;
            }
            progress.emit(Load, 0, None, table)?;
            let cols = mapping::project(&mut tx, &schema, table, staging)
                .await
                .with_context(|| at_table("projecting", table))?;
            plan.push((table, Some(cols)));
        }
        tx.commit().await?;
        let mut source_db = match src {
            Source::Pg(_) => None,
            Source::Sqlite(db) => Some(db),
        };
        let deferred = if migrate {
            // 0013 的外键定义在同日叶子上。必须在所有历史日期建齐后才捕获，
            // 否则并行 TRUNCATE / COPY 时仍有约束，或恢复时遗漏历史叶子。
            partitions(&mut db, &pool, progress, source_db.as_mut())
                .await
                .context("precreating historical partitions")?;
            Some(ddl::Deferred::take(&mut db, &tables).await?)
        } else {
            None
        };
        let stop = progress.cancelled;
        let total = Some(tables.len() as u64);
        use futures::FutureExt;
        let expected =
            staging::import(&pool, &mut db, plan, sqlite.as_deref(), migrate, progress).await?;
        if let Some(deferred) = deferred {
            deferred.restore(&pool, &mut db, progress).await?;
            // 两种导入都保留 0015 日叶触发器；只有 0014 需要显式构建。
            mapping::build_tail_index(&mut db)
                .await
                .context("building observation_tail_source_index")?;
            reset(&mut db).await.context("resetting sequences")?;
        }
        let mut rows = serde_json::Map::new();
        progress.emit(Verify, 0, total, "PostgreSQL")?;
        let mut snapshot = sqlx::Connection::begin(&mut *db).await?;
        exec(
            &mut snapshot,
            "SET TRANSACTION ISOLATION LEVEL REPEATABLE READ READ ONLY".into(),
        )
        .await?;
        let snapshot_id: String = sqlx::query_scalar("SELECT quote_literal(pg_export_snapshot())")
            .fetch_one(&mut *snapshot)
            .await?;
        let checks = workers(
            (&pool, &mut snapshot),
            lock_parallelism(&pool).await?,
            expected,
            progress,
            Verify,
            tables.len() as u64,
            move |(table, columns, fp), cancel, conn| {
                let id = snapshot_id.clone();
                Box::pin(async move {
                    verify::compare(conn, &id, table, &columns, &fp, &cancel)
                        .await
                        .map_err(|e| verify::failure(table, e))?;
                    Ok((table, (table, columns, fp)))
                })
            },
        )
        .boxed()
        .await?;
        for (table, columns, fp) in checks {
            progress.check()?;
            let summary = verify::summary(
                &mut snapshot,
                table,
                &columns,
                &fp,
                stop,
                source_db.as_mut(),
            )
            .await
            .map_err(|e| verify::failure(table, e))?;
            rows.insert(table.into(), summary);
        }
        verify::integrity(&mut snapshot, source_db.as_mut())
            .await
            .map_err(|e| match MigrationError::sanitize(e) {
                error @ MigrationError::VerifyFailed { .. } => error,
                MigrationError::Database {
                    table: Some(table),
                    message,
                } => MigrationError::VerifyFailed { table, message },
                error => MigrationError::VerifyFailed {
                    table: "target schema".into(),
                    message: error.to_string(),
                },
            })?;
        snapshot.commit().await?;
        progress.emit(Verify, rows.len() as u64, total, "Verified")?;
        if migrate {
            staging::cleanup(&mut db)
                .await
                .context("cleaning up v1 staging objects")?;
            ddl::analyze(&pool, &mut db, &tables, progress).await?;
        }
        Ok::<_, anyhow::Error>((rows, warnings))
    }
    .await;
    if result.is_err() && migrate && staging::discard(&mut db, &owned_tables).await.is_err() {
        tracing::warn!("Cannot discard failed migration; use a fresh empty target");
    }
    let (rows, warnings) = result?;
    db.close().await?;
    let mut details = serde_json::Map::new();
    if !warnings.is_empty() {
        details.insert("warnings".into(), Value::Array(warnings));
    }
    Ok(MigrationReport {
        ok: true,
        tables: rows,
        details,
    })
}
async fn partitions(
    db: &mut Pg,
    pool: &DbPool,
    progress: &mut Progress<'_>,
    sqlite: Option<&mut sqlx::SqliteConnection<'_>>,
) -> Result<()> {
    progress.check()?;
    let maintainer = pool.partition_maintainer();
    let plan = PartitionMaintenancePlan::ce_default();
    // 同一交互后续可能产生新的事件和检索片段。保留其共分区组，不填充历史空窗。
    let mut days: Vec<NaiveDate> = sqlx::query_scalar(
        "SELECT partition_day FROM _stravia_v1_interaction_days UNION SELECT partition_day FROM _stravia_v1_expected_rejected_request_observations",
    ).fetch_all(&mut *db).await?;
    if let Some(src) = sqlite {
        // 无归属事件才以自身时间分区；负毫秒需向下取整。
        let standalone:Vec<i64>=sqlx::query_scalar("SELECT DISTINCT occurred_at/86400000-(occurred_at%86400000<0) FROM observation_events WHERE interaction_id IS NULL AND rejection_id IS NULL").fetch_all(src).await?;
        for day in standalone {
            days.push(
                NaiveDate::from_epoch_days(i32::try_from(day)?)
                    .context("event date out of range")?,
            );
        }
    } else {
        days.extend(
            sqlx::query_scalar::<_, NaiveDate>(
                "SELECT DISTINCT partition_day FROM _stravia_v1_event_days",
            )
            .fetch_all(&mut *db)
            .await?,
        );
    }
    days.sort_unstable();
    days.dedup();
    for spec in plan.daily_specs {
        for batch in days.chunks(16) {
            progress.check()?;
            maintainer.ensure_import_partitions(&spec, batch).await?;
        }
    }
    for spec in plan.monthly_specs {
        if !matches!(
            spec.parent_table,
            "provider_allowance_samples"
                | "worker_telemetry_buckets"
                | "worker_telemetry_gpu_buckets"
        ) {
            continue;
        }
        let months: Vec<DateTime<Utc>> = sqlx::query_scalar(Safe(format!(
            "SELECT DISTINCT date_trunc('month',{}) FROM _stravia_v1_expected_{} ORDER BY 1",
            spec.partition_column, spec.parent_table
        )))
        .fetch_all(&mut *db)
        .await?;
        let dates: Vec<_> = months.into_iter().map(|m| m.date_naive()).collect();
        for batch in dates.chunks(16) {
            progress.check()?;
            maintainer.ensure_import_partitions(&spec, batch).await?;
        }
    }
    Ok(())
}
async fn reset(db: &mut Pg) -> Result<()> {
    exec(db,"DO $$ DECLARE col record; maximum bigint; BEGIN
 FOR col IN SELECT r.relname AS table_name,a.attname AS column_name FROM pg_class r
 JOIN pg_attribute a ON a.attrelid=r.oid WHERE r.relnamespace=pg_catalog.quote_ident(current_schema())::regnamespace
 AND NOT r.relispartition AND a.attidentity<>'' AND NOT a.attisdropped LOOP
 EXECUTE format('SELECT max(%I) FROM %I',col.column_name,CASE WHEN col.table_name='observation_events' THEN 'observation_event_keys' ELSE col.table_name END) INTO maximum;
 PERFORM setval(pg_get_serial_sequence(quote_ident(col.table_name),col.column_name),greatest(maximum,1),coalesce(maximum>=1,false));
 END LOOP;
 SELECT greatest((SELECT max(generation::bigint) FROM _stravia_v1_vendor_plugin_check_sequence),(SELECT max(check_generation) FROM vendor_plugin_sources),
 (SELECT max(revision) FROM vendor_plugins)) INTO maximum;
 PERFORM setval('vendor_plugin_check_seq',greatest(maximum,1),coalesce(maximum>=1,false)); END $$".into()).await
}
