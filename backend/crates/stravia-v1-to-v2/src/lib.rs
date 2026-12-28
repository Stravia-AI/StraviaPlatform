//! 离线 v1 → PG18；源必须停写。失败时保留源与原始备份，另建空目标后重试。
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
    sync::atomic::{AtomicBool, Ordering},
    time::{Duration, Instant},
};
use stravia_db::{DbPool, PartitionMaintenancePlan, PgPoolConfig};
pub use stravia_host::SqliteUpgrade;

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
    Import,
    Verify,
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
            && prev.total == total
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
    Database { message: String },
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
            message: message.into(),
        }
    }
    fn sanitize(err: anyhow::Error) -> Self {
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
                message: format!("{phase} ({})", state.as_deref().unwrap_or("driver")),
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
    // 投影只针对 PG 0111/0112 或 SQLite 0112 ↔ CE 0001..0007。后续运行时增量不能悄悄改变迁移目标。
    let versions: Vec<i64> =
        sqlx::query_scalar("SELECT version FROM _stravia_migrations ORDER BY version")
            .fetch_all(&mut *db)
            .await?;
    ensure!(
        versions == [1, 2, 3, 4, 5, 6, 7],
        "Expected CE baseline 0001..0007"
    );
    // 临时快照仅在当前专用连接中保留。分阶段释放关系锁，避免跨历史分区累计。
    // 双方必须保持离线；任何导入失败均不可切流，应换全新空库重做。
    exec(
        &mut db,
        "SET timezone='UTC'; SET DateStyle='ISO, YMD'".into(),
    )
    .await?;
    let mut tx = sqlx::Connection::begin(&mut *db).await?;
    progress.emit(
        if migrate { Import } else { Verify },
        0,
        None,
        "Preparing projections",
    )?;
    let mut warnings = Vec::new();
    let mut schema = Schema::new();
    for table in same.clone().chain(mapping::EXTRA.split_whitespace()) {
        let cols = src
            .stage(&mut tx, table, progress, &mut warnings)
            .await
            .with_context(|| format!("reading v1 {table}"))?;
        schema.insert(table.to_owned(), cols);
    }
    preflight::constraints(&mut tx).await?;
    mapping::prepare(&mut tx)
        .await
        .context("preparing v1 folds")?;
    let mut plan = Vec::new();
    for table in same.chain(mapping::MERGED.split_whitespace()) {
        progress.check()?;
        let cols = mapping::project(&mut tx, &schema, table)
            .await
            .with_context(|| format!("projecting {table}"))?;
        plan.push((table, cols));
    }
    tx.commit().await?;
    drop(src);
    if migrate {
        partitions(&mut db, &pool, progress)
            .await
            .context("precreating historical partitions")?;
        // 每张表的 INSERT SELECT 是一个独立事务，自引用约束在该表提交时检查。
        for (index, (table, columns)) in plan.iter().enumerate() {
            progress.emit(Import, index as u64, Some(plan.len() as u64), table)?;
            let mut tx = sqlx::Connection::begin(&mut *db).await?;
            if matches!(*table, "settings" | "projects" | "prompt_admission_epoch") {
                exec(&mut tx, format!("DELETE FROM {table}")).await?;
            }
            exec(&mut tx,format!("INSERT INTO {table} ({columns}) OVERRIDING SYSTEM VALUE SELECT * FROM expected_{table}"))
                .await.with_context(||format!("importing {table}"))?;
            tx.commit()
                .await
                .with_context(|| format!("committing {table}"))?;
        }
        progress.emit(
            Import,
            plan.len() as u64,
            Some(plan.len() as u64),
            "Imported",
        )?;
    }
    let mut rows = serde_json::Map::new();
    for (table, columns) in &plan {
        progress.emit(Verify, rows.len() as u64, Some(plan.len() as u64), table)?;
        let mut tx = sqlx::Connection::begin(&mut *db).await?;
        exec(
            &mut tx,
            "SET TRANSACTION ISOLATION LEVEL REPEATABLE READ READ ONLY".into(),
        )
        .await?;
        let summary = verify::compare(&mut tx, table, columns)
            .await
            .map_err(|e| MigrationError::VerifyFailed {
                table: (*table).into(),
                message: MigrationError::sanitize(e).to_string(),
            })?;
        rows.insert((*table).into(), summary);
        tx.commit().await?;
    }
    verify::integrity(&mut db)
        .await
        .map_err(|e| MigrationError::VerifyFailed {
            table: "target schema".into(),
            message: MigrationError::sanitize(e).to_string(),
        })?;
    if migrate {
        reset(&mut db).await.context("resetting sequences")?;
        for (table, _) in plan {
            progress.check()?;
            exec(&mut db, format!("ANALYZE {table}"))
                .await
                .with_context(|| format!("analyzing {table}"))?;
        }
    }
    db.close().await?;
    progress.emit(
        Verify,
        rows.len() as u64,
        Some(rows.len() as u64),
        "Verified",
    )?;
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
        for &day in &days {
            progress.check()?;
            maintainer.ensure_daily_partitions(&spec, day, day).await?;
        }
    }
    for mut spec in plan.monthly_specs {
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
        spec.lookahead_units = 0;
        for month in months {
            progress.check()?;
            maintainer.ensure_monthly_partitions(&spec, month).await?;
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
