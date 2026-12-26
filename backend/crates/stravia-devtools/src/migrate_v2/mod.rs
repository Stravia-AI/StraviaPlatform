//! 离线 v1 → PG18；源必须停写。失败时保留源与原始备份，另建空目标后重试。
mod mapping;
mod source;
mod verify;
use anyhow::{Context, Result, ensure};
use chrono::{DateTime, Datelike, NaiveDate, Utc};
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
    /// Dedicated PostgreSQL 18 database, builtin C.UTF-8, public schema.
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
        .map(|rows| rows.0);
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
        Err(err) if dirty.is_some() => {
            json!({"ok":false,"phase":"preflight","table":"target_attempt_observations","invalid_rows":dirty,"error":err.to_string()})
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
    let mut tx = sqlx::Connection::begin(&mut *db).await?;
    if !migrate {
        exec(
            &mut tx,
            "SET TRANSACTION ISOLATION LEVEL REPEATABLE READ".into(),
        )
        .await?;
    }
    exec(&mut tx,"SET LOCAL search_path=pg_catalog,public; SET LOCAL timezone='UTC'; SET LOCAL DateStyle='ISO, YMD'".into()).await?;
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
    if migrate {
        partitions(&mut tx, &pool)
            .await
            .context("precreating historical partitions")?;
        // 仅替换本次 baseline 在全新目标中插入的种子行。
        exec(&mut tx,"DELETE FROM public.settings; DELETE FROM public.projects; DELETE FROM public.prompt_admission_epoch".into()).await?;
        for (table, columns) in &plan {
            exec(&mut tx,format!("INSERT INTO public.{table} ({columns}) OVERRIDING SYSTEM VALUE SELECT * FROM expected_{table}")).await.with_context(||format!("importing {table}"))?;
        }
        exec(&mut tx, "SET CONSTRAINTS ALL IMMEDIATE".into())
            .await
            .context("checking deferred foreign keys")?;
    }
    let mut rows = serde_json::Map::new();
    for (table, columns) in &plan {
        let summary = verify::compare(&mut tx, table, columns)
            .await
            .with_context(|| format!("verifying {table}"))?;
        rows.insert((*table).into(), summary);
    }
    verify::integrity(&mut tx).await?;
    if migrate {
        reset(&mut tx).await.context("resetting sequences")?;
        for (table, _) in plan {
            exec(&mut tx, format!("ANALYZE public.{table}"))
                .await
                .with_context(|| format!("analyzing {table}"))?;
        }
        tx.commit().await?;
    } else {
        tx.rollback().await?;
    }
    Ok(rows)
}
async fn partitions(db: &mut Pg, pool: &DbPool) -> Result<()> {
    let maintainer = PartitionMaintainer::new(pool.primary().clone());
    let plan = PartitionMaintenancePlan::ce_default();
    let (lo, hi): (Option<NaiveDate>, Option<NaiveDate>) = sqlx::query_as(
        "SELECT min(partition_day),max(partition_day) FROM (
             SELECT partition_day FROM interaction_days UNION ALL
             SELECT partition_day FROM event_days UNION ALL
             SELECT partition_day FROM expected_rejected_request_observations) days",
    )
    .fetch_one(&mut *db)
    .await?;
    if let (Some(lo), Some(hi)) = (lo, hi) {
        for spec in plan.daily_specs {
            maintainer.ensure_daily_partitions(&spec, lo, hi).await?;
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
        let (lo, hi): (Option<DateTime<Utc>>, Option<DateTime<Utc>>) =
            sqlx::query_as(Safe(format!(
                "SELECT min({0}),max({0}) FROM expected_{1}",
                spec.partition_column, spec.parent_table
            )))
            .fetch_one(&mut *db)
            .await?;
        if let (Some(lo), Some(hi)) = (lo, hi) {
            spec.lookahead_units = ((hi.year() - lo.year()) * 12 + hi.month() as i32
                - lo.month() as i32)
                .try_into()?;
            maintainer.ensure_monthly_partitions(&spec, lo).await?;
        }
    }
    Ok(())
}
async fn reset(db: &mut Pg) -> Result<()> {
    exec(db,"DO $$ DECLARE col record; maximum bigint; BEGIN
 FOR col IN SELECT table_name,column_name FROM information_schema.columns WHERE table_schema='public' AND is_identity='YES' LOOP
 EXECUTE format('SELECT max(%I) FROM public.%I',col.column_name,col.table_name) INTO maximum;
 PERFORM setval(pg_get_serial_sequence('public.'||quote_ident(col.table_name),col.column_name),greatest(maximum,1),coalesce(maximum>=1,false));
 END LOOP;
 SELECT greatest((SELECT max(generation::bigint) FROM v1_vendor_plugin_check_sequence),(SELECT max(check_generation) FROM public.vendor_plugin_sources)) INTO maximum;
 PERFORM setval('public.vendor_plugin_check_seq',greatest(maximum,1),coalesce(maximum>=1,false)); END $$".into()).await
}
