//! PostgreSQL 18 存储路径。包含结算的事务必须同步提交。
pub mod batcher;
pub mod billing;
pub mod events;
pub mod history_search;
pub mod observations;
pub mod retention;
pub mod rollup_worker;

use sqlx::PgTransaction;
use stravia_db::DbPool;

// PG 在第六次执行时即使最终拒绝通用计划，也会为候选计划锁住全部日分区。
pub(crate) const CUSTOM_PLAN: &str = "SET LOCAL plan_cache_mode = force_custom_plan";

const TIER_B: &str = "SET LOCAL synchronous_commit = off";

async fn tier_b(pool: &DbPool) -> Result<PgTransaction<'static>, sqlx::Error> {
    let mut tx = pool.primary().begin().await?;
    sqlx::query(TIER_B).execute(&mut *tx).await?;
    Ok(tx)
}
