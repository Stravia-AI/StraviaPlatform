//! 只有迁入空库时才在当前 schema 共享中间关系。复核已有库只使用本会话 pg_temp。
use super::{
    DbPool, MigrationStage, Pg, Progress, Result, Schema, Source, at_table, copy, exec, source,
    workers,
};
use anyhow::Context;
use futures::FutureExt;
use sqlx::Connection;
use std::{path::Path, sync::atomic::AtomicBool};

#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum Staging {
    Private,
    Shared,
}
impl Staging {
    // 仅用于仓库内固定的 DDL 模板；不改写来自源库的值。
    pub async fn ddl(self, db: &mut Pg, sql: String) -> Result<()> {
        let sql = match self {
            Self::Private => sql,
            Self::Shared => sql
                .replace("CREATE TEMP TABLE ", "CREATE UNLOGGED TABLE ")
                .replace("CREATE TEMP VIEW ", "CREATE VIEW ")
                .replace("pg_temp._stravia_v1_", "_stravia_v1_"),
        };
        exec(db, sql).await
    }
}

// 演练样本按估计字节量降序，大表先派发；避免为调度再读一遍快照。
pub fn priority(table: &str) -> usize {
    [
        "contents",
        "history_search_segments",
        "observation_events",
        "turn_node_contents",
        "turn_nodes",
        "turn_node_payloads",
        "history_search_interactions",
        "vendor_atomic_cells",
        "target_attempt_observations",
        "history_markers",
        "inference_run_observations",
        "model_turn_observations",
        "observation_event_contents",
        "stats_model_breakdown_buckets",
        "model_rollups_15m",
        "prompt_admissions",
        "observation_ephemeral_refs",
        "observation_pending_tools",
        "vendor_atomic_checkpoints",
        "vendor_atomic_lineages",
        "observation_tail_sources",
    ]
    .iter()
    .position(|&t| t == table)
    .unwrap_or(usize::MAX)
}

pub async fn load(
    pool: &DbPool,
    db: &mut Pg,
    src: &mut Source,
    mut staged: Vec<&'static str>,
    pg_url: Option<&str>,
    staging: Staging,
    progress: &mut Progress<'_>,
) -> Result<Schema> {
    let total = staged.len() as u64;
    progress.emit(MigrationStage::Load, 0, Some(total), "Loading")?;
    staged.sort_by_key(|t| priority(t));
    let schema = if staging == Staging::Shared {
        // PG v1 与 SQLite 一样必须读同一快照，主连接一直保留到工作组退出。
        let reader = src.reader(pg_url).await?;
        workers(
            crate::parallelism(),
            staged,
            progress,
            MigrationStage::Load,
            total,
            |table, stop| {
                let pool = pool.clone();
                let reader = reader.clone();
                async move {
                    async {
                        let mut src = reader.open().await?;
                        let mut tx = pool.direct().begin().await?;
                        let cols = src
                            .stage(&mut tx, table, &mut Progress::new(&stop, |_| {}), staging)
                            .await?;
                        tx.commit().await?;
                        Ok::<_, anyhow::Error>((table, (table.to_owned(), cols)))
                    }
                    .await
                    .with_context(|| at_table("reading v1", table))
                }
            },
        )
        .boxed()
        .await?
        .into_iter()
        .collect()
    } else {
        let mut schema = Schema::new();
        for table in staged {
            let mut tx = db.begin().await?;
            let cols = src
                .stage(&mut tx, table, progress, staging)
                .await
                .with_context(|| at_table("reading v1", table))?;
            tx.commit().await?;
            schema.insert(table.to_owned(), cols);
            if (schema.len() as u64) < total {
                progress.emit(
                    MigrationStage::Load,
                    schema.len() as u64,
                    Some(total),
                    table,
                )?;
            }
        }
        schema
    };
    progress.emit(MigrationStage::Load, total, Some(total), "Loaded")?;
    Ok(schema)
}

pub type Job = (&'static str, Option<String>);
async fn transfer(
    db: &mut Pg,
    (table, columns): Job,
    sqlite: Option<&Path>,
    migrate: bool,
    stop: &AtomicBool,
) -> Result<(String, copy::Fingerprint)> {
    let mut tx = db.begin().await?;
    if migrate {
        // 与写入同事务创建新 relfilenode，minimal 才能省掉数据 WAL；同时移除基线种子行。
        exec(
            &mut tx,
            format!(
                "SET LOCAL timezone='UTC'; SET LOCAL DateStyle='ISO, YMD'; TRUNCATE TABLE {table}"
            ),
        )
        .await?;
    }
    let result = if let Some(columns) = columns {
        let view = format!("_stravia_v1_expected_{table}");
        let fp = copy::fingerprint(&mut tx, &view, &columns, stop).await?;
        if migrate {
            copy::check(stop)?;
            exec(
                &mut tx,
                format!(
                    "INSERT INTO {table} ({columns}) OVERRIDING SYSTEM VALUE SELECT * FROM {view}"
                ),
            )
            .await?;
        }
        (columns, fp)
    } else {
        let options = source::sqlite_options(sqlite.context("missing SQLite snapshot")?);
        let mut src = sqlx::SqliteConnection::connect_with(&options).await?;
        copy::direct(&mut tx, &mut src, table, migrate, stop).await?
    };
    tx.commit().await?;
    Ok(result)
}

pub async fn import(
    pool: &DbPool,
    db: &mut Pg,
    mut jobs: Vec<Job>,
    sqlite: Option<&Path>,
    migrate: bool,
    progress: &mut Progress<'_>,
) -> Result<Vec<(&'static str, String, copy::Fingerprint)>> {
    let stage = if migrate {
        MigrationStage::Import
    } else {
        MigrationStage::Load
    };
    let total = jobs.len() as u64;
    progress.emit(stage, 0, Some(total), "Projecting")?;
    jobs.sort_by_key(|job| priority(job.0));
    let results = if migrate {
        workers(
            crate::lock_parallelism(pool).await?,
            jobs,
            progress,
            stage,
            total,
            |job, stop| {
                let pool = pool.clone();
                let sqlite = sqlite.map(Path::to_owned);
                async move {
                    let table = job.0;
                    async {
                        let mut conn = pool.direct().acquire().await?;
                        let (columns, fp) =
                            transfer(&mut conn, job, sqlite.as_deref(), true, &stop).await?;
                        Ok::<_, anyhow::Error>((table, (table, columns, fp)))
                    }
                    .await
                    .with_context(|| at_table("importing", table))
                }
            },
        )
        .boxed()
        .await?
    } else {
        let mut results = Vec::new();
        for job in jobs {
            let table = job.0;
            let (columns, fp) = transfer(db, job, sqlite, false, progress.cancelled)
                .await
                .with_context(|| at_table("projecting", table))?;
            results.push((table, columns, fp));
            if (results.len() as u64) < total {
                progress.emit(stage, results.len() as u64, Some(total), table)?;
            }
        }
        results
    };
    progress.emit(
        stage,
        total,
        Some(total),
        if migrate { "Imported" } else { "Loaded" },
    )?;
    Ok(results)
}

// 失败时始终先清暂存，再以单条 DROP 清本次基线。若目录漂移或其他对象依赖它，保留现场并报错。
pub async fn discard(db: &mut Pg, owned: &[i64]) -> Result<()> {
    cleanup(db).await?;
    let names:Vec<String>=sqlx::query_scalar("SELECT quote_ident(relname) FROM pg_class WHERE oid::bigint=ANY($1) AND relnamespace=quote_ident(current_schema())::regnamespace").bind(owned).fetch_all(&mut *db).await?;
    anyhow::ensure!(
        !names.is_empty() && names.len() == owned.len(),
        "target catalog changed"
    );
    exec(
        db,
        format!(
            "DROP TABLE {}; DROP SEQUENCE vendor_plugin_check_seq",
            names.join(",")
        ),
    )
    .await
}

pub async fn cleanup(db: &mut Pg) -> Result<()> {
    // 同类依赖对象一次 DROP；不使用 CASCADE，绝不连带删除其他对象。
    exec(db,"DO $$ DECLARE names text; BEGIN
        SELECT string_agg(quote_ident(relname),',') INTO names FROM pg_class WHERE relnamespace=quote_ident(current_schema())::regnamespace AND relkind='v' AND starts_with(relname,'_stravia_v1_');
        IF names IS NOT NULL THEN EXECUTE 'DROP VIEW '||names; END IF;
        SELECT string_agg(quote_ident(relname),',') INTO names FROM pg_class WHERE relnamespace=quote_ident(current_schema())::regnamespace AND relkind='r' AND relpersistence='u' AND starts_with(relname,'_stravia_v1_');
        IF names IS NOT NULL THEN EXECUTE 'DROP TABLE '||names; END IF;
    END $$; DROP FUNCTION IF EXISTS _stravia_v1_ms(text), _stravia_v1_us(text)".into()).await
}
