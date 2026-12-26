//! 离线 v1 → PG18；源必须停写。失败时保留源与原始备份，另建空目标后重试。
mod mapping;
mod source;
mod verify;
use anyhow::{Context, Result, ensure};
use chrono::{DateTime, NaiveDate, Utc};
use serde_json::{Value, json};
use source::{Schema, Source};
use sqlx::AssertSqlSafe as Safe;
use std::path::PathBuf;
use stravia_db::{DbPool, PartitionMaintainer, PartitionMaintenancePlan, PgPoolConfig};

type Pg = <sqlx::Postgres as sqlx::Database>::Connection;
#[derive(clap::Args)]
pub struct Args {
    /// Frozen PostgreSQL v1 source. Uses a read-only snapshot.
    #[arg(
        long,
        required_unless_present = "source_sqlite",
        conflicts_with = "source_sqlite"
    )]
    source_pg_url: Option<String>,
    /// Stopped and checkpointed v1 SQLite database file.
    #[arg(long)]
    source_sqlite: Option<PathBuf>,
    /// Dedicated offline PostgreSQL 18 database (builtin C.UTF-8, public).
    /// Imports commit per table. After a failure do not cut over; retry with a fresh target.
    #[arg(long)]
    target_pg_url: String,
    /// Write a JSON summary to a new file, including on preflight failure.
    #[arg(long)]
    report_json: Option<PathBuf>,
}
async fn exec(db: &mut Pg, sql: String) -> Result<()> {
    sqlx::raw_sql(Safe(sql)).execute(db).await?;
    Ok(())
}

pub async fn run(args: Args, migrate: bool) -> Result<()> {
    let result = execute(&args, migrate).await;
    let dirty = result
        .as_ref()
        .err()
        .and_then(|err| err.downcast_ref::<source::InvalidAttempts>())
        .map(|rows| (rows.invalid_rows, json!(rows)));
    let result = result.map_err(|err| {
        // 驱动原始错误可能携带 DSN、脏行或凭据，只保留阶段、表和 SQLSTATE。
        if let Some(sql) = err.downcast_ref::<sqlx::Error>() {
            let state = sql
                .as_database_error()
                .and_then(|d| d.code())
                .map_or_else(|| "driver".into(), |s| s.to_string());
            let phase = if err
                .chain()
                .next()
                .is_some_and(|outer| !outer.is::<sqlx::Error>())
            {
                err.to_string()
            } else {
                "database operation failed".into()
            };
            anyhow::anyhow!("{phase} ({state})")
        } else {
            anyhow::anyhow!("{err:#}")
        }
    });
    let report = match &result {
        Ok(rows) => json!({"ok":true,"tables":rows}),
        Err(err) if let Some((total, counts)) = dirty => {
            json!({"ok":false,"phase":"preflight","table":"target_attempt_observations","invalid_rows":total,"violations":counts,"error":err.to_string()})
        }
        Err(err) => json!({"ok":false,"error":err.to_string()}),
    };
    if let Some(path) = args.report_json {
        serde_json::to_writer_pretty(std::fs::File::create_new(path)?, &report)?;
    }
    let rows = result?;
    println!(
        "Verified {} projected tables; constraints and SHA-256 match.",
        rows.len()
    );
    Ok(())
}

async fn execute(args: &Args, migrate: bool) -> Result<serde_json::Map<String, Value>> {
    let mut src = Source::open(args).await?;
    let pool = DbPool::connect(PgPoolConfig::server(&args.target_pg_url))
        .await
        .map_err(|_| anyhow::anyhow!("Cannot connect to PostgreSQL 18 target"))?;
    let mut db = pool
        .primary()
        .acquire()
        .await
        .context("Cannot acquire target connection")?;
    let version: i32 = sqlx::query_scalar("SELECT current_setting('server_version_num')::int")
        .fetch_one(&mut *db)
        .await?;
    ensure!(version >= 180000, "target requires PostgreSQL >=18");
    let ok:bool=sqlx::query_scalar("SELECT datlocprovider='b' AND datlocale='C.UTF-8' AND current_schema()='public' FROM pg_database WHERE datname=current_database()").fetch_one(&mut *db).await?;
    ensure!(ok, "target requires builtin / C.UTF-8 and public schema");
    let ee: bool =
        sqlx::query_scalar("SELECT to_regclass('public._stravia_ee_migrations') IS NOT NULL")
            .fetch_one(&mut *db)
            .await?;
    ensure!(!ee, "EE target requires the EE migration tool");
    if migrate {
        let empty: bool = sqlx::query_scalar(
            "SELECT NOT EXISTS(SELECT FROM pg_class WHERE relnamespace='public'::regnamespace)",
        )
        .fetch_one(&mut *db)
        .await?;
        ensure!(
            empty,
            "target public schema must be empty; use a fresh database"
        );
        stravia_db::apply_ce_baseline(&pool)
            .await
            .map_err(|_| anyhow::anyhow!("failed to apply CE baseline"))?;
    }
    ensure!(
        stravia_db::baseline::check_ce_migrations_applied(&mut db)
            .await
            .map_err(|_| anyhow::anyhow!("target CE migration ledger unavailable"))?,
        "target CE migration mismatch"
    );
    // 临时快照仅在当前专用连接中保留。分阶段释放关系锁，避免跨历史分区累计。
    // 双方必须保持离线；任何导入失败均不可切流，应换全新空库重做。
    exec(
        &mut db,
        "SET search_path=pg_catalog,public; SET timezone='UTC'; SET DateStyle='ISO, YMD'".into(),
    )
    .await?;
    let mut tx = sqlx::Connection::begin(&mut *db).await?;
    let mut schema = Schema::new();
    for table in mapping::SAME
        .split_whitespace()
        .chain(mapping::EXTRA.split_whitespace())
    {
        let cols = src
            .stage(&mut tx, table)
            .await
            .with_context(|| format!("reading v1 {table}"))?;
        schema.insert(table.to_owned(), cols);
    }
    mapping::prepare(&mut tx)
        .await
        .context("preparing v1 folds")?;
    let mut plan = Vec::new();
    for table in mapping::SAME
        .split_whitespace()
        .chain(mapping::MERGED.split_whitespace())
    {
        let cols = mapping::project(&mut tx, &schema, table)
            .await
            .with_context(|| format!("projecting {table}"))?;
        plan.push((table, cols));
    }
    tx.commit().await?;
    drop(src);
    if migrate {
        partitions(&mut db, &pool)
            .await
            .context("precreating historical partitions")?;
        // 每张表的 INSERT SELECT 是一个独立事务，自引用约束在该表提交时检查。
        for (table, columns) in &plan {
            let mut tx = sqlx::Connection::begin(&mut *db).await?;
            if matches!(*table, "settings" | "projects" | "prompt_admission_epoch") {
                exec(&mut tx, format!("DELETE FROM public.{table}")).await?;
            }
            exec(&mut tx,format!("INSERT INTO public.{table} ({columns}) OVERRIDING SYSTEM VALUE SELECT * FROM expected_{table}"))
                .await.with_context(||format!("importing {table}"))?;
            tx.commit()
                .await
                .with_context(|| format!("committing {table}"))?;
        }
    }
    let mut rows = serde_json::Map::new();
    for (table, columns) in &plan {
        let mut tx = sqlx::Connection::begin(&mut *db).await?;
        exec(
            &mut tx,
            "SET TRANSACTION ISOLATION LEVEL REPEATABLE READ READ ONLY".into(),
        )
        .await?;
        let summary = verify::compare(&mut tx, table, columns)
            .await
            .with_context(|| format!("verifying {table}"))?;
        rows.insert((*table).into(), summary);
        tx.commit().await?;
    }
    verify::integrity(&mut db).await?;
    if migrate {
        reset(&mut db).await.context("resetting sequences")?;
        for (table, _) in plan {
            exec(&mut db, format!("ANALYZE public.{table}"))
                .await
                .with_context(|| format!("analyzing {table}"))?;
        }
    }
    db.close().await?;
    Ok(rows)
}
async fn partitions(db: &mut Pg, pool: &DbPool) -> Result<()> {
    let maintainer = PartitionMaintainer::new(pool.primary().clone());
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
            maintainer.ensure_monthly_partitions(&spec, month).await?;
        }
    }
    Ok(())
}
async fn reset(db: &mut Pg) -> Result<()> {
    exec(db,"DO $$ DECLARE col record; maximum bigint; BEGIN
 FOR col IN SELECT r.relname AS table_name,a.attname AS column_name FROM pg_class r
 JOIN pg_attribute a ON a.attrelid=r.oid WHERE r.relnamespace='public'::regnamespace
 AND NOT r.relispartition AND a.attidentity<>'' AND NOT a.attisdropped LOOP
 EXECUTE format('SELECT max(%I) FROM public.%I',col.column_name,col.table_name) INTO maximum;
 PERFORM setval(pg_get_serial_sequence('public.'||quote_ident(col.table_name),col.column_name),greatest(maximum,1),coalesce(maximum>=1,false));
 END LOOP;
 SELECT greatest((SELECT max(generation::bigint) FROM v1_vendor_plugin_check_sequence),(SELECT max(check_generation) FROM public.vendor_plugin_sources),
 (SELECT max(revision) FROM public.vendor_plugins)) INTO maximum;
 PERFORM setval('public.vendor_plugin_check_seq',greatest(maximum,1),coalesce(maximum>=1,false)); END $$".into()).await
}
