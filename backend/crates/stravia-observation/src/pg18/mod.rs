//! PostgreSQL 18 并行存储路径。观测事务不得复用于结算。
pub mod batcher;
pub mod billing;
pub mod events;
pub mod history_search;
pub mod observations;
pub mod retention;
pub mod rollup_worker;

use sqlx::PgTransaction;
use stravia_db::DbPool;

async fn tier_b(pool: &DbPool) -> Result<PgTransaction<'static>, sqlx::Error> {
    let mut tx = pool.primary().begin().await?;
    sqlx::query("SET LOCAL synchronous_commit = off")
        .execute(&mut *tx)
        .await?;
    Ok(tx)
}
