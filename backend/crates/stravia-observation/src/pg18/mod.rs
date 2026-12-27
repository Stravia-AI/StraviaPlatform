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

const TIER_B: &str = "SET LOCAL synchronous_commit = off";

async fn tier_b(pool: &DbPool) -> Result<PgTransaction<'static>, sqlx::Error> {
    let mut tx = pool.primary().begin().await?;
    sqlx::query(TIER_B).execute(&mut *tx).await?;
    Ok(tx)
}
