use async_trait::async_trait;
use sqlx::{PgPool, SqlitePool};
use std::time::Duration;
use stravia_runtime_contract::Principal;
use stravia_runtime_contract::turn_chain::*;

// SQLite LEFT JOIN 的 NULL 须在组装逻辑节点时按存储损坏处理，不能变成 SQL 解码错误。
struct AncestorPayload(Option<content::StoredPayload>);

impl From<Option<Vec<u8>>> for AncestorPayload {
    fn from(payload: Option<Vec<u8>>) -> Self {
        Self(payload.map(content::StoredPayload::Encoded))
    }
}

#[derive(sqlx::FromRow)]
struct StoredAncestorRow {
    node_pk: i64,
    scope_id: i64,
    content_references: sqlx::types::Json<Vec<[i64; 3]>>,
    parent_pk: Option<i64>,
    id: String,
    parent_id: Option<String>,
    payload_version: i64,
    #[sqlx(try_from = "Option<Vec<u8>>")]
    payload: AncestorPayload,
    created_at: i64,
}

pub(crate) mod content;
mod gc;
mod sql;
pub(crate) mod upgrade;

pub(crate) use sql::InlineAtomicCheckpoint;
pub use sql::SqlTurnChainStore;

#[cfg(any(test, feature = "test-support"))]
pub(crate) async fn test_store() -> SqlTurnChainStore {
    let pool = crate::test_support::migrated_sqlite_pool()
        .await
        .expect("SQLite Turn Chain test database");
    SqlTurnChainStore::sqlite(
        pool,
        crate::history_retention::HistoryRetention::for_tests(),
    )
}

#[cfg(test)]
mod tests;
