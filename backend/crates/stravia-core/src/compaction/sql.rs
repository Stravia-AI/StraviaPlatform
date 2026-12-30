use super::*;
use crate::storage::pg18::{
    Pg18DomainStore,
    native_compactions::{NativeState, NewCompaction},
};

#[derive(Clone)]
pub(super) enum Store {
    Sqlite(sqlx::SqlitePool),
    Postgres(sqlx::PgPool),
}

pub(super) struct State {
    pub identity: Option<String>,
    pub fingerprint: String,
    pub payload: Value,
}

pub(super) struct Match {
    pub record: CompactionRecord,
    pub state: Value,
}

#[derive(sqlx::FromRow)]
struct MatchRow {
    payload: String,
    state_payload: String,
}

fn sql_failure(operation: &'static str) -> impl Fn(sqlx::Error) -> CompactionError + Copy {
    move |error| {
        crate::storage::sql::warn_sql_error(operation, &error);
        match error {
            sqlx::Error::Decode(_) | sqlx::Error::ColumnDecode { .. } => CompactionError::Invalid,
            _ => CompactionError::Storage,
        }
    }
}

fn invalid_payload(_: serde_json::Error) -> CompactionError {
    CompactionError::Invalid
}

fn pending_until(now: i64) -> i64 {
    now.saturating_add(i64::try_from(PENDING_RETENTION.as_millis()).unwrap_or(i64::MAX))
}

fn retention_ms(retention: Duration) -> i64 {
    i64::try_from(retention.as_millis()).unwrap_or(i64::MAX)
}

const SWEEP_BATCH: i64 = 512;
const WATERMARK_PENDING: &str = "native_compactions.pending_until";
const WATERMARK_CONFIRMED: &str = "native_compactions.confirmed_at";

impl Store {
    /// 登记自己的状态与来源边；来源必须存在且仍在同一 Principal 下。
    pub(super) async fn insert(
        &self,
        principal: &Principal,
        record: &CompactionRecord,
        states: &[State],
    ) -> Result<(), CompactionError> {
        let storage = sql_failure("compaction.insert");
        let principal = principal.continuation_key();
        let now = chrono::Utc::now().timestamp_millis();
        let pending_until = pending_until(now);
        let pool = match self {
            Self::Sqlite(pool) => pool,
            Self::Postgres(pool) => {
                let states = states
                    .iter()
                    .map(|state| NativeState {
                        identity: state.identity.as_deref(),
                        fingerprint: &state.fingerprint,
                        payload: &state.payload,
                    })
                    .collect::<Vec<_>>();
                let sources = record
                    .source_record_ids
                    .iter()
                    .map(String::as_str)
                    .collect::<Vec<_>>();
                return Pg18DomainStore::insert_compaction_for(
                    pool,
                    &principal,
                    &NewCompaction {
                        id: &record.id,
                        generation: record.source_generation_id.as_deref(),
                        sources: &sources,
                        operation: &record.operation_id,
                        payload: &serde_json::to_value(record).map_err(invalid_payload)?,
                        pending_until: chrono::DateTime::from_timestamp_millis(pending_until)
                            .ok_or(CompactionError::Storage)?,
                        checkpoint: record.atomic_checkpoint_id.as_deref(),
                        states: &states,
                    },
                )
                .await
                .map_err(|error| match error.downcast::<sqlx::Error>() {
                    Ok(error) => storage(error),
                    Err(_) => CompactionError::Unavailable,
                });
            }
        };
        let payload = serde_json::to_string(record).map_err(invalid_payload)?;
        let state_payloads = states
            .iter()
            .map(|state| serde_json::to_string(&state.payload).map_err(invalid_payload))
            .collect::<Result<Vec<_>, _>>()?;
        macro_rules! insert {
            ($pool:expr, $for_key_share:literal, $lease_lock:literal, $lock_turn_nodes:expr) => {{
                let mut tx = $pool.begin_write().await.map_err(storage)?;
                if let Some(source) = record.source_generation_id.as_deref() {
                    if $lock_turn_nodes {
                        sqlx::query("LOCK TABLE turn_nodes IN ROW EXCLUSIVE MODE")
                            .execute(&mut *tx)
                            .await
                            .map_err(storage)?;
                    }
                    let query = format!(
                        "SELECT CAST(1 AS BIGINT) FROM turn_nodes n \
                         JOIN content_scopes s ON s.id=n.scope_id \
                         WHERE n.id=$1 AND s.principal=$2 AND n.kind='response' \
                         AND NOT EXISTS(SELECT 1 FROM turn_node_retention r WHERE r.node_pk=n.node_pk AND r.deleting){}",
                        $for_key_share,
                    );
                    let exists: Option<i64> = sqlx::query_scalar::<_, i64>(sqlx::AssertSqlSafe(query.as_str()))
                        .bind(source).bind(&principal).fetch_optional(&mut *tx).await.map_err(storage)?;
                    if exists.is_none() { return Err(CompactionError::Unavailable); }
                }
                for predecessor in &record.source_record_ids {
                    let query = format!(
                        "SELECT CAST(1 AS BIGINT) FROM native_compactions \
                         WHERE id=$1 AND principal=$2{}",
                        $for_key_share,
                    );
                    let exists: Option<i64> = sqlx::query_scalar::<_, i64>(sqlx::AssertSqlSafe(query.as_str()))
                        .bind(predecessor).bind(&principal).fetch_optional(&mut *tx).await.map_err(storage)?;
                    if exists.is_none() { return Err(CompactionError::Unavailable); }
                }
                sqlx::query("INSERT INTO native_compactions (id, principal, source_generation_id, operation_id, payload, created_at, pending_until) VALUES ($1, $2, $3, $4, $5, $6, $7)")
                    .bind(&record.id).bind(&principal).bind(&record.source_generation_id).bind(&record.operation_id).bind(&payload).bind(now).bind(pending_until)
                    .execute(&mut *tx).await.map_err(storage)?;
                if let Some(checkpoint) = record.atomic_checkpoint_id.as_deref() {
                    // Hold the exact lease and checkpoint rows through reference insertion.
                    let query = format!(
                        "SELECT l.expires_at_ms FROM vendor_atomic_leases l \
                         JOIN vendor_atomic_checkpoints c ON c.principal=l.principal AND c.admission_id=l.admission_id AND c.lease_id=l.lease_id \
                         WHERE c.principal=$1 AND c.checkpoint_id=$2{}",
                        $lease_lock,
                    );
                    let expires_at: Option<i64> = sqlx::query_scalar::<_, i64>(sqlx::AssertSqlSafe(query.as_str()))
                        .bind(&principal).bind(checkpoint).fetch_optional(&mut *tx).await.map_err(storage)?;
                    if !expires_at.is_some_and(|expiry| expiry > chrono::Utc::now().timestamp_millis()) {
                        return Err(CompactionError::Unavailable);
                    }
                    let query = format!("SELECT CAST(1 AS BIGINT) FROM vendor_atomic_checkpoints WHERE principal=$1 AND checkpoint_id=$2{}", $for_key_share);
                    let exists: Option<i64> = sqlx::query_scalar::<_, i64>(sqlx::AssertSqlSafe(query.as_str()))
                        .bind(&principal).bind(checkpoint).fetch_optional(&mut *tx).await.map_err(storage)?;
                    if exists.is_none() { return Err(CompactionError::Unavailable); }
                    sqlx::query("INSERT INTO native_compaction_atomic_checkpoints (record_id, principal, checkpoint_id) VALUES ($1, $2, $3)")
                        .bind(&record.id).bind(&principal).bind(checkpoint).execute(&mut *tx).await.map_err(storage)?;
                }
                for predecessor in &record.source_record_ids {
                    sqlx::query("INSERT INTO native_compaction_sources (record_id, source_id) VALUES ($1, $2)")
                        .bind(&record.id).bind(predecessor).execute(&mut *tx).await.map_err(storage)?;
                }
                for (state, state_payload) in states.iter().zip(&state_payloads) {
                    sqlx::query("INSERT INTO native_compaction_states (record_id, principal, native_identity, fingerprint, state_payload) VALUES ($1, $2, $3, $4, $5)")
                        .bind(&record.id).bind(&principal).bind(&state.identity).bind(&state.fingerprint).bind(state_payload)
                        .execute(&mut *tx).await.map_err(storage)?;
                }
                tx.commit().await.map_err(storage)?;
                Ok(())
            }};
        }
        insert!(pool, "", "", false)
    }

    /// 只按行存在读取；到期但尚未扫描的记录仍可解析。
    pub(super) async fn lookup(
        &self,
        principal: &Principal,
        identity: Option<&str>,
        fingerprint: &str,
    ) -> Result<Vec<Match>, CompactionError> {
        let storage = sql_failure("compaction.lookup");
        let principal = principal.continuation_key();
        const SQL: &str = "SELECT c.payload, s.state_payload FROM native_compaction_states s
            JOIN native_compactions c ON c.id = s.record_id
            WHERE s.principal = $1 AND c.principal = $1
            AND (s.fingerprint = $2 OR ($3 IS NOT NULL AND s.native_identity = $3)) LIMIT 257";
        macro_rules! fetch {
            ($pool:expr) => {
                sqlx::query_as::<_, MatchRow>(SQL)
                    .bind(&principal)
                    .bind(fingerprint)
                    .bind(identity)
                    .fetch_all($pool)
                    .await
                    .map_err(storage)?
            };
        }
        let rows = match self {
            Self::Sqlite(pool) => fetch!(pool),
            Self::Postgres(pool) => {
                return Pg18DomainStore::match_compactions_for(
                    pool,
                    &principal,
                    fingerprint,
                    identity,
                )
                .await
                .map_err(storage)?
                .into_iter()
                .map(|(payload, state)| {
                    Ok(Match {
                        record: serde_json::from_value(payload).map_err(invalid_payload)?,
                        state,
                    })
                })
                .collect();
            }
        };
        rows.into_iter()
            .map(|row| {
                Ok(Match {
                    record: serde_json::from_str(&row.payload).map_err(invalid_payload)?,
                    state: serde_json::from_str(&row.state_payload).map_err(invalid_payload)?,
                })
            })
            .collect()
    }

    pub(super) async fn get(
        &self,
        principal: &Principal,
        id: &str,
    ) -> Result<Option<CompactionRecord>, CompactionError> {
        let storage = sql_failure("compaction.get");
        let principal = principal.continuation_key();
        const SQL: &str = "SELECT payload FROM native_compactions WHERE id = $1 AND principal = $2";
        macro_rules! fetch {
            ($pool:expr) => {
                sqlx::query_scalar::<_, String>(SQL)
                    .bind(id)
                    .bind(&principal)
                    .fetch_optional($pool)
                    .await
                    .map_err(storage)?
            };
        }
        let payload = match self {
            Self::Sqlite(pool) => fetch!(pool),
            Self::Postgres(pool) => sqlx::query_scalar::<_, String>(
                "SELECT payload::text FROM native_compactions WHERE id=$1 AND principal=$2",
            )
            .bind(id)
            .bind(&principal)
            .fetch_optional(pool)
            .await
            .map_err(storage)?,
        };
        payload
            .map(|payload| serde_json::from_str(&payload).map_err(invalid_payload))
            .transpose()
    }

    /// 客户端回传解析：只确认仍未确认的登记（已确认的不写库）。
    pub(super) async fn confirm_pending(
        &self,
        principal: &Principal,
        ids: &[String],
    ) -> Result<(), CompactionError> {
        let storage = sql_failure("compaction.confirm_pending");
        let key = principal.continuation_key();
        // 一次读取取回全部登记的确认状态（超长列表按 400 个一批）；缺失的 ID 整体不可用。
        macro_rules! fetch {
            ($pool:expr, $db:ty) => {{
                let mut states: std::collections::HashMap<String, bool> =
                    std::collections::HashMap::with_capacity(ids.len());
                for chunk in ids.chunks(400) {
                    let mut query = sqlx::QueryBuilder::<$db>::new(
                        "SELECT id, confirmed_at IS NULL FROM native_compactions WHERE principal = ",
                    );
                    query.push_bind(&key).push(" AND id IN (");
                    let mut list = query.separated(",");
                    for id in chunk {
                        list.push_bind(id.as_str());
                    }
                    list.push_unseparated(")");
                    let rows: Vec<(String, bool)> =
                        query.build_query_as().fetch_all($pool).await.map_err(storage)?;
                    states.extend(rows);
                }
                states
            }};
        }
        let states = match self {
            Self::Sqlite(pool) => fetch!(pool, sqlx::Sqlite),
            Self::Postgres(pool) => fetch!(pool, sqlx::Postgres),
        };
        let mut pending = Vec::new();
        for id in ids {
            match states.get(id) {
                Some(true) => pending.push(id.clone()),
                Some(false) => {}
                None => return Err(CompactionError::Unavailable),
            }
        }
        self.confirm(principal, &pending).await
    }

    /// 首次交付确认或被客户端回传解析：置 `confirmed_at` 并清空未确认下限。
    pub(super) async fn confirm(
        &self,
        principal: &Principal,
        ids: &[String],
    ) -> Result<(), CompactionError> {
        if ids.is_empty() {
            return Ok(());
        }
        let storage = sql_failure("compaction.confirm");
        let principal = principal.continuation_key();
        let now = chrono::Utc::now().timestamp_millis();
        macro_rules! confirm {
            ($pool:expr, $lock:expr) => {{
                let mut tx = $pool.begin_write().await.map_err(storage)?;
                if !$lock.is_empty() {
                    sqlx::query($lock)
                        .execute(&mut *tx)
                        .await
                        .map_err(storage)?;
                }
                for id in ids {
                    let updated = sqlx::query(
                        "UPDATE native_compactions SET confirmed_at = COALESCE(confirmed_at, $3), \
                         pending_until = NULL WHERE id = $1 AND principal = $2",
                    )
                    .bind(id)
                    .bind(&principal)
                    .bind(now)
                    .execute(&mut *tx)
                    .await
                    .map_err(storage)?
                    .rows_affected();
                    if updated != 1 {
                        return Err(CompactionError::Unavailable);
                    }
                }
                tx.commit().await.map_err(storage)?;
                Ok(())
            }};
        }
        match self {
            Self::Sqlite(pool) => confirm!(pool, ""),
            Self::Postgres(pool) => {
                let mut tx = pool.begin().await.map_err(storage)?;
                for id in ids {
                    // 确认时没有动态保留期句柄；先按可配置下限排期，回收仍复核实际期限。
                    let updated = sqlx::query("UPDATE native_compactions SET confirmed_at=coalesce(confirmed_at,statement_timestamp()),pending_until=NULL,gc_candidate_at=coalesce(confirmed_at,statement_timestamp())+$3::bigint*interval '24 hours' WHERE id=$1 AND principal=$2")
                        .bind(id).bind(&principal).bind(i64::from(crate::history_retention::MIN_RETENTION_DAYS))
                        .execute(&mut *tx).await.map_err(storage)?;
                    if updated.rows_affected() != 1 {
                        return Err(CompactionError::Unavailable);
                    }
                }
                tx.commit().await.map_err(storage)
            }
        }
    }

    /// 期限跨越扫描 + 队列回收：扫描负责入队，回收是唯一删除方。
    pub(super) async fn sweep(
        &self,
        now: i64,
        retention: Duration,
    ) -> Result<u64, CompactionError> {
        let storage = sql_failure("compaction.sweep");
        let threshold = now.saturating_sub(retention_ms(retention));
        macro_rules! sweep {
            ($pool:expr, $lock:expr, $skip_locked:literal) => {{
                let mut recovered = 0u64;
                {
                    let mut tx = $pool.begin_write().await.map_err(storage)?;
                    if !$lock.is_empty() { sqlx::query($lock).execute(&mut *tx).await.map_err(storage)?; }
                    for (name, column, horizon) in [
                        (WATERMARK_PENDING, "pending_until", now),
                        (WATERMARK_CONFIRMED, "confirmed_at", threshold),
                    ] {
                        let watermark: i64 = sqlx::query_scalar(
                            "SELECT position FROM history_retention_watermarks WHERE name = $1",
                        ).bind(name).fetch_one(&mut *tx).await.map_err(storage)?;
                        if horizon < watermark {
                            sqlx::query("UPDATE history_retention_watermarks SET position = $2 WHERE name = $1")
                                .bind(name).bind(horizon).execute(&mut *tx).await.map_err(storage)?;
                            continue;
                        }
                        let query = format!(
                            "INSERT INTO native_compaction_gc(record_id) \
                             SELECT c.id FROM native_compactions c \
                             WHERE c.{column} > $1 AND c.{column} <= $2 \
                             AND NOT EXISTS(SELECT 1 FROM turn_node_compactions r WHERE r.record_id=c.id) \
                             AND NOT EXISTS(SELECT 1 FROM native_compaction_sources s WHERE s.source_id=c.id) \
                             ON CONFLICT(record_id) DO NOTHING",
                        );
                        sqlx::query(sqlx::AssertSqlSafe(query))
                            .bind(watermark).bind(horizon)
                            .execute(&mut *tx).await.map_err(storage)?;
                        sqlx::query("UPDATE history_retention_watermarks SET position = $2 WHERE name = $1")
                            .bind(name).bind(horizon).execute(&mut *tx).await.map_err(storage)?;
                    }
                    tx.commit().await.map_err(storage)?;
                }
                loop {
                    let mut tx = $pool.begin_write().await.map_err(storage)?;
                    if !$lock.is_empty() { sqlx::query($lock).execute(&mut *tx).await.map_err(storage)?; }
                    let claim = format!(
                        "SELECT g.record_id FROM native_compaction_gc g \
                         JOIN native_compactions c ON c.id = g.record_id \
                         ORDER BY g.record_id LIMIT {SWEEP_BATCH}{}",
                        $skip_locked,
                    );
                    let claimed: Vec<String> = sqlx::query_scalar(sqlx::AssertSqlSafe(claim))
                        .fetch_all(&mut *tx).await.map_err(storage)?;
                    if claimed.is_empty() {
                        tx.commit().await.map_err(storage)?;
                        break;
                    }
                    for id in &claimed {
                        let deleted = sqlx::query(
                            "DELETE FROM native_compactions WHERE id = $1 \
                             AND ((confirmed_at IS NULL AND pending_until <= $2) \
                                  OR (confirmed_at IS NOT NULL AND confirmed_at <= $3)) \
                             AND NOT EXISTS(SELECT 1 FROM turn_node_compactions r WHERE r.record_id=native_compactions.id) \
                             AND NOT EXISTS(SELECT 1 FROM native_compaction_sources s WHERE s.source_id=native_compactions.id)",
                        )
                        .bind(id).bind(now).bind(threshold)
                        .execute(&mut *tx).await.map_err(storage)?.rows_affected();
                        if deleted == 0 {
                            sqlx::query("DELETE FROM native_compaction_gc WHERE record_id = $1")
                                .bind(id).execute(&mut *tx).await.map_err(storage)?;
                        } else {
                            // 来源边随记录级联删除，来源记录由释放触发器重新入队。
                            recovered = recovered.saturating_add(deleted);
                        }
                    }
                    tx.commit().await.map_err(storage)?;
                }
                Ok(recovered)
            }};
        }
        match self {
            Self::Sqlite(pool) => sweep!(pool, "", ""),
            Self::Postgres(pool) => Pg18DomainStore::collect_compactions(pool, now, retention)
                .await
                .map_err(|error| match error.downcast::<sqlx::Error>() {
                    Ok(error) => storage(error),
                    Err(_) => CompactionError::Storage,
                }),
        }
    }
}
