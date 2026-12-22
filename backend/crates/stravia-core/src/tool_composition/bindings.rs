//! 只写已交付的 ID 归属。外键回收与父标记一致；任何错误都不能触发补发。
use super::*;
use crate::history_marker::HistoryMarkerError;

fn unavailable(_: impl std::fmt::Display) -> HistoryMarkerError {
    HistoryMarkerError::Storage("Child delivery binding unavailable".into())
}

pub(super) async fn record(
    gateway: &Gateway,
    principal: &Principal,
    generation: &str,
    reference: &str,
    ids: &[String],
) -> Result<(), HistoryMarkerError> {
    let owner = principal.continuation_key();
    macro_rules! insert {
        ($pool:expr,$db:ty) => {{
            let mut tx = $pool.begin_write().await.map_err(unavailable)?;
            let valid: Option<i64> = sqlx::query_scalar("SELECT CAST(1 AS BIGINT) FROM history_markers WHERE principal = $1 AND reference = $2 AND execution_state = 'running'")
                .bind(&owner).bind(reference).fetch_optional(&mut *tx).await.map_err(unavailable)?;
            if valid.is_none() { return Err(HistoryMarkerError::TerminalConflict); }
            for chunk in ids.chunks(256) {
                let mut query = sqlx::QueryBuilder::<$db>::new("INSERT INTO tool_child_deliveries(child_id,marker_reference,generation_id) ");
                query.push_values(chunk, |mut row, id| { row.push_bind(id).push_bind(reference).push_bind(generation); });
                query.build().execute(&mut *tx).await.map_err(unavailable)?;
            }
            tx.commit().await.map_err(unavailable)
        }};
    }
    if let Some(pool) = gateway.sqlite_pool() {
        insert!(pool, sqlx::Sqlite)
    } else if let Some(pool) = gateway.postgres_pool() {
        insert!(pool, sqlx::Postgres)
    } else {
        Err(HistoryMarkerError::InvalidPayload)
    }
}

pub(super) struct Binding {
    pub reference: String,
    pub generation: String,
    pub published: bool,
}

pub(super) async fn resolve(
    gateway: &Gateway,
    principal: &Principal,
    candidates: &[String],
) -> Result<HashMap<String, Binding>, HistoryMarkerError> {
    let owner = principal.continuation_key();
    let mut bindings = HashMap::new();
    macro_rules! lookup {
        ($pool:expr,$db:ty) => {{
            for chunk in candidates.chunks(400) {
                let mut query = sqlx::QueryBuilder::<$db>::new("SELECT d.child_id,d.marker_reference,d.generation_id,m.principal,m.published_at FROM tool_child_deliveries d JOIN history_markers m ON m.reference = d.marker_reference WHERE d.child_id IN (");
                let mut list = query.separated(",");
                for id in chunk { list.push_bind(id); }
                list.push_unseparated(")");
                let rows = query.build_query_as::<(String,String,String,String,Option<i64>)>().fetch_all($pool).await.map_err(unavailable)?;
                for (id,reference,generation,principal,published_at) in rows {
                    if owner != principal { return Err(HistoryMarkerError::InvalidPayload); }
                    bindings.insert(id, Binding {reference,generation,published:published_at.is_some()});
                }
            }
        }};
    }
    if let Some(pool) = gateway.sqlite_pool() {
        lookup!(pool, sqlx::Sqlite)
    } else if let Some(pool) = gateway.postgres_pool() {
        lookup!(pool, sqlx::Postgres)
    } else {
        return Err(HistoryMarkerError::InvalidPayload);
    }
    Ok(bindings)
}
