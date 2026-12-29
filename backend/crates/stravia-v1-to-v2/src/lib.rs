//! 离线 v1 → PG18；源必须停写。失败时保留源与原始备份，另建空目标后重试。
mod copy;
mod ddl;
mod fts;
mod mapping;
pub mod orchestrator;
mod preflight;
mod source;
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
        atomic::{AtomicBool, Ordering},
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
        if let Some(sql) = err.downcast_ref::<sqlx::Error>() {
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
        if table.is_some() {
            return Self::Database {
                message: err.to_string(),
                table,
            };
        }
        if let Some(io) = err.downcast_ref::<std::io::Error>() {
            return Self::Io(io.kind());
        }
        Self::Unsupported {
            message: err.to_string(),
        }
    }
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
async fn workers<I, T, F, Fut>(
    limit: usize,
    items: impl IntoIterator<Item = I>,
    progress: &mut Progress<'_>,
    stage: MigrationStage,
    total: u64,
    work: F,
) -> Result<Vec<T>>
where
    I: Send,
    T: Send + 'static,
    F: Fn(I, Arc<AtomicBool>) -> Fut,
    Fut: Future<Output = Result<(&'static str, T)>> + Send + 'static,
{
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
                tasks.spawn(work(item, stop.clone()));
            }
            tokio::select! {
                _=tick.tick()=>continue,
                next=tasks.join_next()=>{
                    let Some(next)=next else {break;};
                    let (table,value)=next.context("migration worker failed")??;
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
    use MigrationStage::*;
    progress.check()?;
    let sqlite = match &source {
        MigrationSource::Sqlite(path, _) => Some(path.canonicalize()?),
        _ => None,
    };
    let (mut src, skip_fingerprints) = Source::open(source).await?;
    let same = mapping::SAME
        .split_whitespace()
        .filter(|table| !skip_fingerprints || *table != "provider_model_fingerprints");
    let pool = DbPool::connect(PgPoolConfig::server(target_pg_url))
        .await
        .map_err(|_| MigrationError::database("Cannot connect to PostgreSQL 18 target"))?;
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
    if migrate {
        // 延续原来的空库判定：预装扩展会自带函数和类型，不算已有业务关系。
        let empty: bool = sqlx::query_scalar(
            "SELECT NOT EXISTS(SELECT FROM pg_class WHERE relnamespace=pg_catalog.quote_ident(current_schema())::regnamespace)",
        )
        .fetch_one(&mut *db)
        .await?;
        ensure!(empty, MigrationError::TargetNotEmpty);
        progress.check()?;
        stravia_db::apply_ce_baseline(&pool)
            .await
            .map_err(|_| MigrationError::database("failed to apply CE baseline"))?;
    }
    ensure!(
        pool.check_ce_migrations_applied()
            .await
            .map_err(|_| MigrationError::database("target CE migration ledger unavailable"))?,
        "target CE migration mismatch"
    );
    // 投影只针对 PG 0111/0112 或 SQLite 0112 ↔ CE 0001..0008。后续运行时增量不能悄悄改变迁移目标。
    let versions: Vec<i64> =
        sqlx::query_scalar("SELECT version FROM _stravia_migrations ORDER BY version")
            .fetch_all(&mut *db)
            .await?;
    ensure!(
        versions.into_iter().eq(1..=8),
        "Expected CE baseline 0001..0008"
    );
    // 临时快照仅在当前专用连接中保留。分阶段释放关系锁，避免跨历史分区累计。
    // 双方必须保持离线；任何导入失败均不可切流，应换全新空库重做。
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
    let mut warnings = Vec::new();
    let mut schema = Schema::new();
    let mut staged: Vec<_> = same
        .clone()
        .chain(mapping::EXTRA.split_whitespace())
        .filter(|t| !direct.contains(t))
        .collect();
    // 先导出 FTS，再连续报告按表加载，避免加载进度中途回跳。
    if sqlite.is_some() {
        staged.sort_by_key(|&table| table != "history_search_segments");
    }
    for (i, &table) in staged.iter().enumerate() {
        if i != 0 || sqlite.is_none() {
            progress.emit(Load, i as u64, Some(staged.len() as u64), table)?;
        }
        let mut tx = sqlx::Connection::begin(&mut *db).await?;
        let cols = src
            .stage(&mut tx, table, progress, &mut warnings)
            .await
            .with_context(|| at_table("reading v1", table))?;
        tx.commit().await?;
        schema.insert(table.to_owned(), cols);
    }
    progress.emit(
        Load,
        staged.len() as u64,
        Some(staged.len() as u64),
        "Loaded",
    )?;
    progress.emit(Load, 0, None, "Preparing projections")?;
    let mut tx = sqlx::Connection::begin(&mut *db).await?;
    preflight::constraints(&mut tx).await?;
    progress.check()?;
    mapping::prepare(&mut tx, progress)
        .await
        .context("preparing v1 folds")?;
    let mut plan = Vec::new();
    for &table in &tables {
        if direct.contains(&table) {
            continue;
        }
        progress.emit(Load, 0, None, table)?;
        let cols = mapping::project(&mut tx, &schema, table)
            .await
            .with_context(|| at_table("projecting", table))?;
        plan.push((table, cols));
    }
    tx.commit().await?;
    drop(src);
    let deferred = if migrate {
        let deferred = ddl::Deferred::take(&mut db, &tables).await?;
        partitions(&mut db, &pool, progress)
            .await
            .context("precreating historical partitions")?;
        Some(deferred)
    } else {
        None
    };
    let stop = progress.cancelled;
    let total = Some(tables.len() as u64);
    let stage = if migrate { Import } else { Load };
    // 在工作组边界擦除闭包借用的高阶生命周期，保证桌面启动 Future 可跨线程调度。
    use futures::FutureExt;
    let mut expected = Vec::new();
    if let Some(ref path) = sqlite {
        let opts = source::sqlite_options(path);
        progress.emit(stage, 0, total, "contents")?;
        expected = workers(
            parallelism(),
            copy::DIRECT.iter().copied(),
            progress,
            stage,
            tables.len() as u64,
            |table: &'static str, cancel| {
                let options = opts.clone();
                let pool = pool.clone();
                async move {
                    let mut conn = pool.direct().acquire().await?;
                    let mut src = sqlx::SqliteConnection::connect_with(&options).await?;
                    let (columns, fp) = copy::direct(&mut conn, &mut src, table, migrate, &cancel)
                        .await
                        .with_context(|| at_table("copying", table))?;
                    Ok((table, (table, columns, fp)))
                }
            },
        )
        .boxed()
        .await?;
    }
    for (table, columns) in plan {
        progress.emit(stage, expected.len() as u64, total, table)?;
        let mut tx = sqlx::Connection::begin(&mut *db).await?;
        let fp = copy::fingerprint(&mut tx, &format!("expected_{table}"), &columns, stop)
            .await
            .with_context(|| at_table("projecting", table))?;
        if migrate {
            progress.check()?;
            if matches!(table, "settings" | "projects" | "prompt_admission_epoch") {
                exec(&mut tx, format!("DELETE FROM {table}")).await?;
            }
            let insert = format!(
                "INSERT INTO {table} ({columns}) OVERRIDING SYSTEM VALUE SELECT * FROM expected_{table}"
            );
            exec(&mut tx, insert)
                .await
                .with_context(|| at_table("importing", table))?;
        }
        tx.commit().await?;
        if sqlite.is_some() {
            match table {
                "history_search_segments" => exec(&mut db,"DROP VIEW pg_temp.expected_history_search_segments, pg_temp.v1_history_search_segments; DROP TABLE pg_temp.fts_segments, pg_temp.v1_segment_meta".into()).await?,
                "history_search_interactions" => exec(&mut db,"DROP VIEW pg_temp.expected_history_search_interactions, pg_temp.fold_history_search_interactions; DROP TABLE pg_temp.search_words".into()).await?,
                _ => {}
            }
        }
        expected.push((table, columns, fp));
    }
    progress.emit(
        stage,
        expected.len() as u64,
        total,
        if migrate { "Imported" } else { "Loaded" },
    )?;
    if let Some(deferred) = deferred {
        deferred.restore(&pool, &mut db, progress).await?;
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
        lock_parallelism(&pool).await?,
        expected,
        progress,
        Verify,
        tables.len() as u64,
        |(table, columns, fp), cancel| {
            let id = snapshot_id.clone();
            let target = pool.clone();
            async move {
                verify::compare(&target, &id, table, &columns, &fp, &cancel)
                    .await
                    .map_err(|e| verify::failure(table, e))?;
                Ok((table, (table, columns, fp)))
            }
        },
    )
    .boxed()
    .await?;
    for (table, columns, fp) in checks {
        progress.check()?;
        let summary = verify::summary(&mut snapshot, table, &columns, &fp, stop)
            .await
            .map_err(|e| verify::failure(table, e))?;
        rows.insert(table.into(), summary);
    }
    verify::integrity(&mut snapshot)
        .await
        .map_err(|e| MigrationError::VerifyFailed {
            table: "target schema".into(),
            message: MigrationError::sanitize(e).to_string(),
        })?;
    snapshot.commit().await?;
    progress.emit(Verify, rows.len() as u64, total, "Verified")?;
    if migrate {
        ddl::analyze(&pool, &tables, progress).await?;
    }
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
async fn partitions(db: &mut Pg, pool: &DbPool, progress: &mut Progress<'_>) -> Result<()> {
    progress.check()?;
    let maintainer = pool.partition_maintainer();
    let plan = PartitionMaintenancePlan::ce_default();
    // 同一交互后续可能产生新的事件和检索片段。保留其共分区组，不填充历史空窗。
    let days: Vec<NaiveDate> = sqlx::query_scalar(
        "SELECT partition_day FROM interaction_days UNION SELECT partition_day FROM event_days
         UNION SELECT partition_day FROM expected_rejected_request_observations ORDER BY 1",
    )
    .fetch_all(&mut *db)
    .await?;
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
            "SELECT DISTINCT date_trunc('month',{}) FROM expected_{} ORDER BY 1",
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
 EXECUTE format('SELECT max(%I) FROM %I',col.column_name,col.table_name) INTO maximum;
 PERFORM setval(pg_get_serial_sequence(quote_ident(col.table_name),col.column_name),greatest(maximum,1),coalesce(maximum>=1,false));
 END LOOP;
 SELECT greatest((SELECT max(generation::bigint) FROM v1_vendor_plugin_check_sequence),(SELECT max(check_generation) FROM vendor_plugin_sources),
 (SELECT max(revision) FROM vendor_plugins)) INTO maximum;
 PERFORM setval('vendor_plugin_check_seq',greatest(maximum,1),coalesce(maximum>=1,false)); END $$".into()).await
}
