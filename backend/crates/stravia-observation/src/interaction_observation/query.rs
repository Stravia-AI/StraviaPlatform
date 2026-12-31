use std::collections::HashSet;
pub(super) mod client_errors;
pub(super) mod upstream;

use anyhow::Context;
use chrono::NaiveDate;
use futures::TryStreamExt;
use sqlx::{FromRow, QueryBuilder, Row};

use super::{store::ObservationStore, types::*};
use serde_json::Value;

/// 取消类终止原因：既不是失败的请求也不是错误的请求；客户端错误据此排除，
/// 上游错误据此把所属运行判为“请求已中断”。
pub(super) const CANCELLED_TERMINAL_REASONS: &str =
    "'cancelled','client_disconnected','websocket_delivery_dropped','request_aborted'";

pub(super) struct BundleRunRecord {
    pub id: String,
    pub debug_enabled: bool,
    pub trace: Option<TraceManifest>,
}

/// 导出摘要中 Interaction 的身份与首个 Route；这些列在创建时写入且不再更新，
/// 因此不受截止水位影响。
#[derive(FromRow)]
pub(super) struct BundleInteractionHeader {
    pub root_id: String,
    pub parent_interaction_id: Option<String>,
    pub first_route_id: String,
    pub first_model_display_name: Option<String>,
}

pub(super) struct BundleInteractionRecords {
    pub header: BundleInteractionHeader,
    pub runs: Vec<BundleRunRecord>,
    pub events: Vec<ObservationEvent>,
}

pub(super) struct BundleRejectionRecords {
    pub id: String,
    pub debug_enabled: bool,
    pub trace: Option<TraceManifest>,
    pub events: Vec<ObservationEvent>,
}

/// 单条语句 `IN (...)` 列表绑定的参数数，低于 SQLite 的绑定参数限制。
const IN_LIST_BATCH: usize = 400;
/// 语句只绑定根 ID 列表时的批大小，仍低于 SQLite 的绑定参数限制。
const ROOT_ID_BATCH: usize = 900;
const DAY_MS: i64 = 86_400_000;
const DEFAULT_LIMIT: u32 = 50;
const MAX_LIMIT: u32 = 200;
// 统计候选根 DAG 内的全部 Inference Run 数量（含子孙交互），
// 仅聚合 `scope_roots` 中的候选根，避免 count/page/matched 各自扫描全部历史。
const ROOT_RUN_COUNT_SQL: &str = concat!(
    "SELECT m.root_id,CAST(COUNT(r.id) AS BIGINT) AS run_count ",
    "FROM interaction_observations m ",
    "JOIN inference_run_observations r ON r.interaction_id=m.id ",
    "WHERE m.root_id IN (SELECT root_id FROM scope_roots) "
);
// SQLite 的复合 SELECT 默认上限 500；显式 root changes/detail 与批量主体查询
// 按 400 分批，避免 UNION ALL 候选根触顶，同时远低于绑定变量上限。
const ROOT_QUERY_CHUNK: usize = 400;
// 直接从当前窗口的 attempts 派生累计与覆盖信息，旧版持久化的 NULL 汇总无需回填。
macro_rules! interaction_select { ($columns:literal)=>{concat!("SELECT i.id,i.root_id,i.parent_interaction_id,i.generation_root_id,i.first_route_id,i.first_model_display_name,i.project_id,i.project_name,i.status,",$columns,"
CAST(SUM(CASE WHEN a.input_tokens IS NOT NULL AND (a.cache_read_tokens IS NOT NULL OR COALESCE(a.route_purpose,(SELECT mdl.purpose FROM models mdl WHERE mdl.id=r.route_id LIMIT 1),'inference')<>'inference') THEN CASE WHEN a.input_tokens>COALESCE(a.cache_read_tokens,0) THEN a.input_tokens-COALESCE(a.cache_read_tokens,0) ELSE 0 END END) AS BIGINT) input_tokens,
CAST(SUM(a.output_tokens) AS BIGINT) output_tokens,
CAST(SUM(a.cache_read_tokens) AS BIGINT) cache_read_tokens,
CAST(SUM(a.cache_write_tokens) AS BIGINT) cache_write_tokens,
CAST(SUM(a.reasoning_tokens) AS BIGINT) reasoning_tokens,
COUNT(a.id) attempt_count,
COUNT(a.id)-COUNT(CASE WHEN a.input_tokens IS NOT NULL AND (a.cache_read_tokens IS NOT NULL OR COALESCE(a.route_purpose,(SELECT mdl.purpose FROM models mdl WHERE mdl.id=r.route_id LIMIT 1),'inference')<>'inference') THEN 1 END) missing_input_tokens,
COUNT(a.id)-COUNT(a.output_tokens) missing_output_tokens,
COUNT(a.id)-COUNT(a.cache_read_tokens) missing_cache_read_tokens,
COUNT(a.id)-COUNT(a.cache_write_tokens) missing_cache_write_tokens,
COUNT(a.id)-COUNT(a.reasoning_tokens) missing_reasoning_tokens,
i.observation_gap,i.last_event_sequence,
CAST(MAX(CASE WHEN r.status='failed' AND r.finished_at IS NOT NULL AND (r.failure_json IS NOT NULL OR COALESCE(r.terminal_reason,'') NOT IN ('cancelled','client_disconnected','websocket_delivery_dropped','request_aborted')) THEN 1 ELSE 0 END) AS BIGINT) failed_request,
CAST(MAX(CASE WHEN r.client_output_committed THEN 1 ELSE 0 END) AS BIGINT) client_output_delivered,
CASE WHEN SUM(CASE WHEN r.debug_enabled THEN 1 ELSE 0 END)=0 THEN 'none' ELSE 'partial' END debug_status,
MAX(CASE WHEN r.id=i.root_run_id THEN r.grouping_reason END) root_grouping_reason FROM interaction_observations i JOIN inference_run_observations r ON r.interaction_id=i.id LEFT JOIN target_attempt_observations a ON a.run_id=r.id ")};}
const INTERACTION_SELECT:&str=interaction_select!("i.started_at,i.last_active_at,
i.cli_user_id, i.api_key_id, (SELECT owner_user_id FROM personal_key_owners WHERE api_key_id = i.api_key_id) AS key_owner,");
const PG_INTERACTION_SELECT:&str=interaction_select!("(extract(epoch from i.started_at)*1000)::bigint AS started_at,(extract(epoch from i.last_active_at)*1000)::bigint AS last_active_at,
i.cli_user_id, i.api_key_id, COALESCE(i.api_key_owner_user_id, (SELECT owner_user_id FROM api_keys WHERE id = i.api_key_id)) AS key_owner,");
// PostgreSQL promotes SUM(BIGINT) to NUMERIC; keep the public usage contract i64.
macro_rules! run_select { ($columns:literal)=>{concat!("SELECT r.id,r.parent_run_id,r.generation_node_id,r.generation_parent_id,r.route_id,r.model_display_name,r.ingress_protocol,r.status,r.terminal_reason,r.user_interrupted,r.debug_enabled,r.client_output_committed,",$columns,"
CAST(SUM(CASE WHEN a.input_tokens IS NOT NULL AND (a.cache_read_tokens IS NOT NULL OR COALESCE(a.route_purpose,(SELECT mdl.purpose FROM models mdl WHERE mdl.id=r.route_id LIMIT 1),'inference')<>'inference') THEN CASE WHEN a.input_tokens>COALESCE(a.cache_read_tokens,0) THEN a.input_tokens-COALESCE(a.cache_read_tokens,0) ELSE 0 END END) AS BIGINT) input_tokens,
CAST(SUM(a.output_tokens) AS BIGINT) output_tokens,
CAST(SUM(a.cache_read_tokens) AS BIGINT) cache_read_tokens,
CAST(SUM(a.cache_write_tokens) AS BIGINT) cache_write_tokens,
CAST(SUM(a.reasoning_tokens) AS BIGINT) reasoning_tokens,
COUNT(a.id) attempt_count,
COUNT(a.id)-COUNT(CASE WHEN a.input_tokens IS NOT NULL AND (a.cache_read_tokens IS NOT NULL OR COALESCE(a.route_purpose,(SELECT mdl.purpose FROM models mdl WHERE mdl.id=r.route_id LIMIT 1),'inference')<>'inference') THEN 1 END) missing_input_tokens,
COUNT(a.id)-COUNT(a.output_tokens) missing_output_tokens,
COUNT(a.id)-COUNT(a.cache_read_tokens) missing_cache_read_tokens,
COUNT(a.id)-COUNT(a.cache_write_tokens) missing_cache_write_tokens,
COUNT(a.id)-COUNT(a.reasoning_tokens) missing_reasoning_tokens
FROM inference_run_observations r LEFT JOIN target_attempt_observations a ON a.run_id=r.id ")};}
const RUN_SELECT: &str = run_select!("r.started_at,r.finished_at,r.delivery_completed_at,");
const PG_RUN_SELECT: &str = run_select!(
    "(extract(epoch from r.started_at)*1000)::bigint AS started_at,(extract(epoch from r.finished_at)*1000)::bigint AS finished_at,(extract(epoch from r.delivery_completed_at)*1000)::bigint AS delivery_completed_at,"
);

/// 管理读取边界把 attempt 用量里的总输入投影为净输入（总输入 − cache-read，cache-read 未知
/// 则为 null），与摘要由 attempt 行列聚合的口径一致。
fn project_management_usage(usage: Option<&mut Value>) {
    let Some(usage) = usage.and_then(Value::as_object_mut) else {
        return;
    };
    let input = usage.get("input_tokens").and_then(Value::as_i64);
    let cache_read = usage.get("cache_read_tokens").and_then(Value::as_i64);
    let has_physical = usage.get("image_count").and_then(Value::as_i64).is_some()
        || usage
            .get("input_characters")
            .and_then(Value::as_i64)
            .is_some()
        || usage
            .get("audio_duration_ms")
            .and_then(Value::as_i64)
            .is_some();
    let net_input = if has_physical {
        management_input_tokens_non_inference(input, cache_read)
    } else {
        management_input_tokens(input, cache_read)
    };
    usage.insert("input_tokens".into(), net_input.into());
}

struct QueryWindow {
    anchor: i64,
    index: u32,
    start: i64,
    end: i64,
    bounded_end: bool,
}

fn query_window(
    start_at: Option<i64>,
    end_at: Option<i64>,
    anchor_at: Option<i64>,
    window_index: Option<u32>,
) -> anyhow::Result<QueryWindow> {
    match (start_at, end_at) {
        (Some(start), Some(end)) => {
            let duration = end.checked_sub(start);
            anyhow::ensure!(
                duration.is_some_and(|duration| duration > 0 && duration <= DAY_MS),
                ObservationQueryError::InvalidWindow
            );
            Ok(QueryWindow {
                anchor: end,
                index: 0,
                start,
                end,
                bounded_end: true,
            })
        }
        (None, None) => {
            let anchor = anchor_at.unwrap_or_else(|| chrono::Utc::now().timestamp_millis());
            let index = window_index.unwrap_or(0);
            let end = anchor.saturating_sub(i64::from(index).saturating_mul(DAY_MS));
            Ok(QueryWindow {
                anchor,
                index,
                start: end.saturating_sub(DAY_MS),
                end,
                bounded_end: index > 0,
            })
        }
        _ => Err(ObservationQueryError::IncompleteWindow.into()),
    }
}

fn forest_window(query: &ForestQuery) -> anyhow::Result<QueryWindow> {
    let mut window = query_window(
        query.start_at,
        query.end_at,
        query.anchor_at,
        query.window_index,
    )?;
    if query.live_window {
        window.bounded_end = false;
    }
    Ok(window)
}

#[derive(FromRow, Clone)]
struct InteractionRow {
    cli_user_id: Option<String>,
    api_key_id: Option<String>,
    key_owner: Option<String>,
    id: String,
    root_id: String,
    parent_interaction_id: Option<String>,
    generation_root_id: Option<String>,
    first_route_id: String,
    first_model_display_name: Option<String>,
    project_id: Option<String>,
    project_name: Option<String>,
    status: String,
    started_at: i64,
    last_active_at: i64,
    failed_request: i64,
    client_output_delivered: i64,
    input_tokens: Option<i64>,
    output_tokens: Option<i64>,
    cache_read_tokens: Option<i64>,
    cache_write_tokens: Option<i64>,
    reasoning_tokens: Option<i64>,
    #[sqlx(flatten)]
    coverage: UsageCoverage,
    observation_gap: bool,
    last_event_sequence: i64,
    debug_status: String,
    root_grouping_reason: Option<String>,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum RunDebugStatus {
    None,
    Partial,
    Complete,
}

impl RunDebugStatus {
    fn as_str(self) -> &'static str {
        match self {
            Self::None => "none",
            Self::Partial => "partial",
            Self::Complete => "complete",
        }
    }
}

struct RootChangesRead {
    sequence: i64,
    first: Option<i64>,
    total: i64,
    rows: Vec<InteractionRow>,
    member_days: Vec<NaiveDate>,
    matched: HashSet<String>,
    debug: std::collections::HashMap<String, RunDebugStatus>,
    events: Vec<ObservationEvent>,
    root_rows: Vec<(String, i64)>,
}

// 同一组查询既可借用池连接，也可运行在已校验游标的快照事务内。
pub(super) enum InteractionReader<S, P> {
    Sqlite(S),
    Postgres(P),
}
type SnapshotReader = InteractionReader<
    sqlx::Transaction<'static, sqlx::Sqlite>,
    sqlx::Transaction<'static, sqlx::Postgres>,
>;
type PooledReader =
    InteractionReader<sqlx::PoolConnection<sqlx::Sqlite>, sqlx::PoolConnection<sqlx::Postgres>>;

struct SnapshotBounds {
    sequence: i64,
    first: Option<i64>,
}

impl ObservationStore {
    async fn reader(&self) -> anyhow::Result<PooledReader> {
        Ok(match self {
            Self::Sqlite(p, _) => InteractionReader::Sqlite(p.acquire().await?),
            Self::Postgres(p, _) => {
                let start = std::time::Instant::now();
                let conn = p.acquire().await?;
                stravia_db::pool::PG_ACQUIRE.record_since(start);
                InteractionReader::Postgres(conn)
            }
        })
    }

    async fn begin_snapshot(&self) -> anyhow::Result<(SnapshotReader, SnapshotBounds)> {
        match self {
            Self::Sqlite(p, _) => begin_snapshot_sqlite(p, self).await,
            Self::Postgres(p, _) => begin_snapshot_postgres(p, self).await,
        }
    }

    async fn read_roots(
        &self,
        query: &RootChangesQuery,
        window: &QueryWindow,
        forest: bool,
    ) -> anyhow::Result<RootChangesRead> {
        let (mut reader, bounds) = self.begin_snapshot().await?;
        let read = reader.roots(bounds, query, window, forest, self).await?;
        reader.commit().await?;
        Ok(read)
    }
}

impl SnapshotReader {
    async fn roots(
        &mut self,
        bounds: SnapshotBounds,
        query: &RootChangesQuery,
        window: &QueryWindow,
        forest: bool,
        store: &ObservationStore,
    ) -> anyhow::Result<RootChangesRead> {
        match self {
            Self::Sqlite(tx) => root_changes_sqlite(tx, bounds, query, window, forest, store).await,
            Self::Postgres(tx) => {
                root_changes_postgres(tx, bounds, query, window, forest, store).await
            }
        }
    }

    async fn commit(self) -> anyhow::Result<()> {
        match self {
            Self::Sqlite(tx) => tx.commit().await?,
            Self::Postgres(tx) => {
                #[cfg(test)]
                let mut tx = tx;
                #[cfg(test)]
                if tests::ASSERT_AUTO_PLAN.try_with(|_| ()).is_ok() {
                    let mode: String =
                        sqlx::query_scalar("SELECT current_setting('plan_cache_mode')")
                            .fetch_one(&mut *tx)
                            .await?;
                    assert_eq!(mode, "auto");
                }
                tx.commit().await?;
            }
        }
        Ok(())
    }
}

macro_rules! root_changes_reader {
    ($name:ident, $begin:ident, $variant:ident, $db:ty, $pool:ty, $roots:ident, $members:ident, $matching:ident, $run_counts:ident, $flags:ident, $context:ident, $isolation:expr, $bounds:expr) => {
        async fn $begin(pool: &$pool, store: &ObservationStore) -> anyhow::Result<(SnapshotReader, SnapshotBounds)> {
            const MAX_SNAPSHOT_ATTEMPTS: u32 = 3;
            let mut attempt = 0;
            loop {
                attempt += 1;
                let settled = match store {
                    ObservationStore::Postgres(..) => store.snapshot_sequence().await?,
                    ObservationStore::Sqlite(..) => i64::MAX,
                };
                let mut tx = pool.begin().await?;
                if let Some(sql) = $isolation {
                    sqlx::query(sql).execute(&mut *tx).await?;
                    // 在第一次取快照之前阻止卸载抢先删叶；与维护器 NOWAIT 顺序一致，不递归锁叶。
                    sqlx::query("LOCK TABLE ONLY observation_events, ONLY interaction_observations IN ACCESS SHARE MODE")
                        .execute(&mut *tx).await?;
                }
                let (sequence, first): (i64, Option<i64>) =
                    sqlx::query_as($bounds).fetch_one(&mut *tx).await?;
                // 屏障期间提交的交互已在读快照中，不能用旧上界截断其游标。
                // 与 SSE 回放一样，连续后缀可直接交付；有缺口则释放读事务，
                // 等这批发号者结束后重新建立快照，避免越过尚未提交的小序号。
                if sequence > settled {
                    let count: i64 = sqlx::query_scalar(
                        "SELECT count(DISTINCT sequence) FROM observation_event_keys WHERE sequence > $1 AND sequence <= $2",
                    )
                    .bind(settled)
                    .bind(sequence)
                    .fetch_one(&mut *tx)
                    .await?;
                    if count != sequence - settled {
                        tx.rollback().await?;
                        anyhow::ensure!(
                            attempt < MAX_SNAPSHOT_ATTEMPTS,
                            "observation snapshot gaps persisted for {attempt} attempts"
                        );
                        // 退避时不占用读连接，持续出现新缺口时拒绝返回不安全的游标。
                        tokio::time::sleep(std::time::Duration::from_millis(10 * u64::from(attempt))).await;
                        continue;
                    }
                }
                return Ok((InteractionReader::$variant(tx), SnapshotBounds {sequence, first}));
            }
        }

        async fn $name(
            tx: &mut sqlx::ConnectionHandle<'static, $db>,
            SnapshotBounds {sequence, first}: SnapshotBounds,
            query: &RootChangesQuery,
            window: &QueryWindow,
            forest: bool,
            store: &ObservationStore,
        ) -> anyhow::Result<RootChangesRead> {
            let index = store.flight_recorder();
            let mut filters = query.filters.clone();
            if !forest {
                filters.cursor = None;
            }
            let limit = if forest {
                filters.limit.unwrap_or(DEFAULT_LIMIT).clamp(1, MAX_LIMIT) as i64
            } else {
                0
            };
            let (total, root_rows) = $roots(
                &mut *tx,
                &filters,
                window.start,
                window.end,
                window.bounded_end,
                limit,
            )
            .await?;
            let mut root_ids: Vec<_> = if forest {
                root_rows
                    .iter()
                    .take(limit as usize)
                    .map(|(id, _)| id.clone())
                    .collect()
            } else {
                query
                    .roots
                    .iter()
                    .map(|root| root.root_id.clone())
                    .collect()
            };
            let mut read = RootChangesRead {
                sequence,
                first,
                total,
                rows: Vec::new(),
                member_days: Vec::new(),
                matched: HashSet::new(),
                debug: std::collections::HashMap::new(),
                events: Vec::new(),
                root_rows,
            };
            // forest 的分页根已通过轮次阈值；显式 root changes/detail 仍需
            // 用同一份局部聚合判定 matched，但成员本身必须全部返回。
            for chunk in root_ids.chunks(ROOT_ID_BATCH) {
                let (rows, days) = $members(&mut *tx, chunk, filters.project_id.as_deref()).await?;
                read.rows.extend(rows);
                read.member_days.extend(days);
            }
            read.member_days.sort_unstable();
            read.member_days.dedup();
            let days = &read.member_days;
            if let Some(min_runs) = filters.min_runs.filter(|value| !forest && *value > 1) {
                let counts =
                    $run_counts(&mut *tx, &root_ids, filters.project_id.as_deref(), days).await?;
                root_ids.retain(|root_id| counts.get(root_id).copied().unwrap_or(0) >= min_runs);
            }
            for chunk in root_ids.chunks(ROOT_ID_BATCH) {
                read.matched
                    .extend($matching(&mut *tx, &filters, chunk, days).await?);
            }
            let ids: Vec<_> = read.rows.iter().map(|row| row.id.as_str()).collect();
            let mut runs = Vec::new();
            for chunk in ids.chunks(ROOT_ID_BATCH) {
                runs.extend($flags(&mut *tx, chunk, days).await?);
            }
            read.debug = ObservationStore::debug_statuses_from_runs(index, runs);
            let context_ids: Vec<_> = if forest
                || query
                    .roots
                    .iter()
                    .all(|root| root.known_interactions.is_empty())
            {
                ids
            } else {
                read.rows
                    .iter()
                    .filter(|row| {
                        let known = query
                            .roots
                            .iter()
                            .find(|root| root.root_id == row.root_id)
                            .and_then(|root| {
                                root.known_interactions
                                    .iter()
                                    .find(|known| known.id == row.id)
                            });
                        interaction_changed(
                            row,
                            read.matched.contains(&row.id),
                            read.debug
                                .get(&row.id)
                                .copied()
                                .unwrap_or(RunDebugStatus::None)
                                .as_str(),
                            known,
                        )
                    })
                    .map(|row| row.id.as_str())
                    .collect()
            };
            for chunk in context_ids.chunks(ROOT_ID_BATCH) {
                read.events
                    .extend($context(&mut *tx, chunk, sequence, days).await?);
            }
            Ok(read)
        }
    };
}

fn interaction_changed(
    row: &InteractionRow,
    matched: bool,
    debug_status: &str,
    known: Option<&KnownInteraction>,
) -> bool {
    known.is_none_or(|known| {
        known.last_event_sequence != row.last_event_sequence
            || known.matched != matched
            || known.debug_status != debug_status
    })
}

fn group_context_events(
    events: Vec<ObservationEvent>,
) -> std::collections::HashMap<String, Vec<ObservationEvent>> {
    let mut grouped: std::collections::HashMap<String, Vec<ObservationEvent>> =
        std::collections::HashMap::new();
    for event in events {
        if let Some(id) = &event.interaction_id {
            grouped.entry(id.clone()).or_default().push(event);
        }
    }
    grouped
}

root_changes_reader!(
    root_changes_sqlite,
    begin_snapshot_sqlite,
    Sqlite,
    sqlx::Sqlite,
    sqlx::SqlitePool,
    forest_roots_sqlite,
    interactions_for_roots_sqlite,
    matching_in_roots_sqlite,
    root_run_counts_sqlite,
    debug_flags_sqlite,
    context_events_sqlite,
    None::<&str>,
    "SELECT (SELECT COALESCE(MAX(sequence),0) FROM observation_events),(SELECT MIN(sequence) FROM observation_events)"
);
root_changes_reader!(
    root_changes_postgres,
    begin_snapshot_postgres,
    Postgres,
    sqlx::Postgres,
    sqlx::PgPool,
    forest_roots_postgres,
    interactions_for_roots_postgres,
    matching_in_roots_postgres,
    root_run_counts_postgres,
    debug_flags_postgres,
    context_events_postgres,
    Some("SET TRANSACTION ISOLATION LEVEL REPEATABLE READ, READ ONLY"),
    ObservationStore::PG_SEQUENCE_BOUNDS
);

fn interaction_batch_sqlite(query: &mut QueryBuilder<sqlx::Sqlite>, ids: &[&str], _: &[NaiveDate]) {
    query.push("interaction_id IN (");
    let mut separated = query.separated(",");
    for id in ids {
        separated.push_bind(*id);
    }
    query.push(")");
}

fn interaction_batch_postgres(
    query: &mut QueryBuilder<sqlx::Postgres>,
    ids: &[&str],
    days: &[NaiveDate],
) {
    query
        .push("partition_day=ANY(")
        .push_bind(days)
        .push(") AND interaction_id=ANY(")
        .push_bind(ids)
        .push(")");
}

macro_rules! interaction_batch_queries {
    ($db:ty, $connection:ty, $flags:ident, $context:ident, $map:ident, $batch:ident, $persistent:literal) => {
        async fn $flags(executor: &mut $connection, ids: &[&str], days: &[NaiveDate])
            -> anyhow::Result<Vec<(String, String, bool)>> {
            let mut query = QueryBuilder::<$db>::new(
                "SELECT interaction_id,id,debug_enabled FROM inference_run_observations WHERE ");
            $batch(&mut query, ids, days);
            Ok(query.build_query_as().persistent($persistent).fetch_all(executor).await?)
        }
        async fn $context(executor: &mut $connection, ids: &[&str], through: i64, days: &[NaiveDate])
            -> anyhow::Result<Vec<ObservationEvent>> {
            let mut query = QueryBuilder::<$db>::new(
                "SELECT sequence,occurred_at,interaction_id,run_id,rejection_id,kind,attrs FROM observation_events WHERE ");
            $batch(&mut query, ids, days);
            query.push(" AND sequence<=").push_bind(through);
            query.push(" AND kind IN ('compaction_operation','native_compaction_associated','retained_tail_associated') ORDER BY interaction_id,sequence");
            $map(query.build().persistent($persistent).fetch_all(executor).await?)
        }
    };
}
interaction_batch_queries!(
    sqlx::Sqlite,
    sqlx::SqliteConnection<'_>,
    debug_flags_sqlite,
    context_events_sqlite,
    map_sqlite_events,
    interaction_batch_sqlite,
    true
);
interaction_batch_queries!(
    sqlx::Postgres,
    sqlx::PgConnection<'_>,
    debug_flags_postgres,
    context_events_postgres,
    map_postgres_events,
    interaction_batch_postgres,
    false
);

#[derive(FromRow)]
struct RunRow {
    id: String,
    parent_run_id: Option<String>,
    generation_node_id: Option<String>,
    generation_parent_id: Option<String>,
    route_id: String,
    model_display_name: Option<String>,
    ingress_protocol: String,
    status: String,
    terminal_reason: Option<String>,
    user_interrupted: bool,
    debug_enabled: bool,
    client_output_committed: bool,
    started_at: i64,
    finished_at: Option<i64>,
    delivery_completed_at: Option<i64>,
    input_tokens: Option<i64>,
    output_tokens: Option<i64>,
    cache_read_tokens: Option<i64>,
    cache_write_tokens: Option<i64>,
    reasoning_tokens: Option<i64>,
    #[sqlx(flatten)]
    coverage: UsageCoverage,
}
#[derive(FromRow)]
struct RejectionRow {
    id: String,
    occurred_at: i64,
    method: String,
    path: String,
    ingress_protocol: String,
    stage: String,
    code: String,
    status_code: i64,
    project_id: Option<String>,
    project_name: Option<String>,
    debug_enabled: bool,
    debug_status: String,
}

impl super::InteractionObservation {
    /// 按 (id, kind) 稳定翻页，只向授权层交付候选，不作为读取凭据。
    pub async fn target_ids(
        &self,
        target: ObservationTarget,
        project: Option<&str>,
        after: Option<(&str, &str)>,
    ) -> anyhow::Result<Vec<(String, String, Option<String>)>> {
        let source = match target {
            ObservationTarget::Interaction => {
                "SELECT id, '' AS kind, project_id FROM interaction_observations".to_owned()
            }
            ObservationTarget::Rejection => {
                "SELECT id, '' AS kind, project_id FROM rejected_request_observations".to_owned()
            }
            ObservationTarget::ClientError => client_errors::client_error_select(matches!(
                self.inner.store,
                ObservationStore::Postgres(..)
            )),
            ObservationTarget::UpstreamError => format!(
                "SELECT id, '' AS kind, project_id FROM ({}) AS attempts",
                upstream::upstream_error_select(matches!(
                    self.inner.store,
                    ObservationStore::Postgres(..)
                ))
            ),
        };
        macro_rules! page {
            ($pool:expr,$db:ty) => {{
                let mut sql = QueryBuilder::<$db>::new("SELECT id, kind, project_id FROM (");
                sql.push(&source).push(") AS targets WHERE 1=1");
                if let Some(project) = project {
                    sql.push(" AND project_id=").push_bind(project);
                }
                if let Some((id, kind)) = after {
                    sql.push(" AND (id,kind) > (")
                        .push_bind(id)
                        .push(",")
                        .push_bind(kind)
                        .push(")");
                }
                sql.push(" ORDER BY id, kind LIMIT 256");
                sql.build_query_as().fetch_all($pool).await?
            }};
        }
        Ok(match &self.inner.store {
            ObservationStore::Sqlite(pool, _) => page!(pool, sqlx::Sqlite),
            ObservationStore::Postgres(pool, _) => page!(pool, sqlx::Postgres),
        })
    }

    /// 内容端点：只返回被可见 Observation 引用的正文。
    ///
    /// `ids` 必须是 1 至 [`MAX_OBSERVATION_CONTENT_IDS`] 个正整数，否则返回
    /// [`ObservationQueryError::InvalidContentIds`]；重复 id 合并，结果顺序遵循首次出现的请求顺序。
    pub async fn observation_contents(
        &self,
        ids: &[i64],
        interactions: &[String],
        project_id: Option<&str>,
    ) -> anyhow::Result<Vec<VisibleContent>> {
        if ids.is_empty()
            || ids.len() > MAX_OBSERVATION_CONTENT_IDS
            || ids.iter().any(|id| *id <= 0)
        {
            return Err(ObservationQueryError::InvalidContentIds.into());
        }
        if !(1..=MAX_OBSERVATION_CONTENT_INTERACTIONS).contains(&interactions.len())
            || interactions.iter().any(|id| {
                id.is_empty()
                    || id.len() > 256
                    || !id
                        .bytes()
                        .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_'))
            })
        {
            return Err(ObservationQueryError::InvalidFilter.into());
        }
        self.inner
            .store
            .observation_contents(ids, interactions, project_id)
            .await
    }

    /// 读取已落库的命中记录；排队中的命中可能暂不可见，不等待无关观测写入或 Debug 刷盘。
    pub async fn credential_discoveries(
        &self,
        query: CredentialDiscoveryQuery,
    ) -> anyhow::Result<CredentialDiscoveryPage> {
        self.inner.store.credential_discoveries(query).await
    }

    pub async fn credential_discovery_record(
        &self,
        sequence: i64,
        index: usize,
    ) -> anyhow::Result<Option<CredentialDiscoveryRecord>> {
        self.inner
            .store
            .credential_discovery_record(sequence, index)
            .await
    }

    /// 同一来源字段可能同时命中新建与复用映射。缺少位置或事件被截断时不可证明覆盖完整。
    pub async fn credential_field_coverage(
        &self,
        record: &CredentialDiscoveryRecord,
        hit: &CredentialDiscoveryHit,
    ) -> anyhow::Result<Option<Vec<(String, String, i64)>>> {
        let Some(run) = &record.run_id else {
            return Ok(None);
        };
        // 同一快照核对最后一个发布句柄释放后的收据、事件总数和缺口。
        const SQL:&str="SELECT e.occurred_at,e.attrs,f.attrs FROM observation_events e
            JOIN interaction_observations i ON i.id=e.interaction_id
            JOIN inference_run_observations r ON r.id=e.run_id AND r.interaction_id=i.id
            JOIN observation_events f ON f.run_id=r.id AND f.interaction_id=i.id AND f.kind='credential_publication_finished' AND f.sequence>e.sequence
            WHERE e.interaction_id=$1 AND e.run_id=$2 AND NOT i.observation_gap
            AND EXISTS (SELECT 1 FROM observation_events t WHERE t.run_id=r.id AND t.kind='run_finished' AND t.sequence<f.sequence)
            AND r.status IN ('completed','waiting_client','superseded') AND r.finished_at IS NOT NULL AND NOT r.user_interrupted AND r.background_active=0
            AND NOT EXISTS (SELECT 1 FROM observation_events g WHERE g.interaction_id=i.id AND g.kind='observation_gap')
            AND e.kind IN ('credential_mappings_created','credential_mappings_reused')";
        type CredentialCoverageRow = (i64, Option<Vec<u8>>, Option<Vec<u8>>);
        let rows: Vec<CredentialCoverageRow> = match &self.inner.store {
            ObservationStore::Sqlite(pool, _) => {
                sqlx::query_as(SQL)
                    .bind(&record.interaction_id)
                    .bind(run)
                    .fetch_all(pool)
                    .await?
            }
            ObservationStore::Postgres(pool, _) => {
                sqlx::query_as(sqlx::AssertSqlSafe(SQL.replace(
                    "e.occurred_at",
                    "(extract(epoch from e.occurred_at)*1000)::bigint AS occurred_at",
                )))
                .bind(&record.interaction_id)
                .bind(run)
                .fetch_all(pool)
                .await?
            }
        };
        let Some((_, _, Some(receipt))) = rows.first() else {
            return Ok(None);
        };
        if decode_event_attrs(Some(receipt))?["credential_events"].as_u64()
            != Some(rows.len() as u64)
        {
            return Ok(None);
        }
        let mut coverage = Vec::new();
        for (at, attrs, _) in rows {
            let payload = decode_discovery_payload(attrs.as_deref())?;
            if payload.omitted_discoveries != 0 || payload.discoveries.is_empty() {
                return Ok(None);
            }
            for discovery in payload.discoveries {
                if discovery.omitted_locators != 0 || discovery.locators.is_empty() {
                    return Ok(None);
                }
                for location in discovery.locators {
                    if location.source_type == hit.source_type
                        && location.tool_id == hit.tool_id
                        && location.latest_input == hit.latest_input
                    {
                        let Some(marker) = discovery.marker.as_ref().filter(|v| !v.is_empty())
                        else {
                            return Ok(None);
                        };
                        coverage.push((marker.clone(), location.rule_id, at));
                    }
                }
            }
        }
        Ok(Some(coverage))
    }

    pub async fn credential_discovery_hit_context(
        &self,
        record: &CredentialDiscoveryRecord,
        hit: &CredentialDiscoveryHit,
    ) -> anyhow::Result<CredentialDiscoveryHitContext> {
        self.inner
            .store
            .credential_discovery_hit_context(record, hit)
            .await
    }

    pub async fn credential_discovery_reuses(
        &self,
        record: &CredentialDiscoveryRecord,
        marker: &str,
        query: CredentialDiscoveryReuseQuery,
    ) -> anyhow::Result<CredentialDiscoveryReuses> {
        self.inner
            .store
            .credential_discovery_reuses(record, marker, query)
            .await
    }
}

#[derive(FromRow)]
struct DiscoveryEventRow {
    sequence: i64,
    occurred_at: i64,
    interaction_id: String,
    run_id: Option<String>,
    api_key_name: Option<String>,
    attrs: Option<Vec<u8>>,
}

#[derive(serde::Deserialize)]
struct DiscoveryPayload {
    #[serde(default)]
    omitted_discoveries: usize,
    discoveries: Vec<CredentialDiscovery>,
}

const DISCOVERY_EVENT_BATCH: i64 = 200;
/// 复用列表的默认与最大分页大小；0 与超限值按命中记录列表同样的方式收敛。
const REUSE_DEFAULT_LIMIT: u32 = 20;
const REUSE_MAX_LIMIT: u32 = 100;
/// 复用游标编码完整排序键；长度有界，异常大输入直接判为无效。
const REUSE_CURSOR_MAX_BYTES: usize = 4096;

/// 复用分页的排序键：`(last_reused_at, interaction_id, source_type, tool_id, latest_input)`。
type ReuseCursor = (i64, String, String, String, bool);

fn parse_reuse_cursor(cursor: Option<&str>) -> anyhow::Result<Option<ReuseCursor>> {
    cursor
        .map(|cursor| {
            anyhow::ensure!(
                cursor.len() <= REUSE_CURSOR_MAX_BYTES,
                CredentialDiscoveryError::InvalidCursor
            );
            let parsed: ReuseCursor = serde_json::from_str(cursor)
                .map_err(|_| CredentialDiscoveryError::InvalidCursor)?;
            anyhow::ensure!(parsed.0 >= 0, CredentialDiscoveryError::InvalidCursor);
            Ok(parsed)
        })
        .transpose()
}

fn encode_reuse_cursor(key: &ReuseCursor) -> anyhow::Result<String> {
    Ok(serde_json::to_string(key)?)
}

// 键集谓词只保留严格位于游标之后的行；两端用同一组排序键，方向与 ORDER BY 一致。
fn push_reuse_cursor_sqlite(
    builder: &mut QueryBuilder<sqlx::Sqlite>,
    cursor: Option<&ReuseCursor>,
) {
    let Some((last_reused_at, interaction_id, source_type, tool_id, latest_input)) = cursor else {
        return;
    };
    builder
        .push(" AND (r.last_reused_at<")
        .push_bind(*last_reused_at)
        .push(" OR (r.last_reused_at=")
        .push_bind(*last_reused_at)
        .push(" AND (r.interaction_id>")
        .push_bind(interaction_id.as_str())
        .push(" OR (r.interaction_id=")
        .push_bind(interaction_id.as_str())
        .push(" AND (r.source_type>")
        .push_bind(source_type.as_str())
        .push(" OR (r.source_type=")
        .push_bind(source_type.as_str())
        .push(" AND (r.tool_id>")
        .push_bind(tool_id.as_str())
        .push(" OR (r.tool_id=")
        .push_bind(tool_id.as_str())
        .push(" AND r.latest_input>")
        .push_bind(*latest_input)
        .push("))))))))");
}

fn push_reuse_cursor_postgres(
    builder: &mut QueryBuilder<sqlx::Postgres>,
    cursor: Option<&ReuseCursor>,
) {
    let Some((last_reused_at, interaction_id, source_type, tool_id, latest_input)) = cursor else {
        return;
    };
    builder
        .push(" AND (r.last_reused_at<")
        .push_bind(chrono::DateTime::<chrono::Utc>::from_timestamp_millis(
            *last_reused_at,
        ))
        .push(" OR (r.last_reused_at=")
        .push_bind(chrono::DateTime::<chrono::Utc>::from_timestamp_millis(
            *last_reused_at,
        ))
        .push(" AND (r.interaction_id>")
        .push_bind(interaction_id.as_str())
        .push(" OR (r.interaction_id=")
        .push_bind(interaction_id.as_str())
        .push(" AND (r.source_type>")
        .push_bind(source_type.as_str())
        .push(" OR (r.source_type=")
        .push_bind(source_type.as_str())
        .push(" AND (r.tool_id>")
        .push_bind(tool_id.as_str())
        .push(" OR (r.tool_id=")
        .push_bind(tool_id.as_str())
        .push(" AND r.latest_input>")
        .push_bind(*latest_input)
        .push("))))))))");
}

fn decode_discovery_payload(attrs: Option<&[u8]>) -> anyhow::Result<DiscoveryPayload> {
    let Some(attrs) = attrs else {
        return Ok(DiscoveryPayload {
            omitted_discoveries: 0,
            discoveries: Vec::new(),
        });
    };
    Ok(serde_json::from_slice(&crate::storage_codec::decode(
        attrs,
    )?)?)
}

/// 一行映射的「规则 ← 来源」配对。升级前的事件没有逐项位置，用规则集合与来源集合合成。
fn discovery_hits(discovery: &CredentialDiscovery) -> Vec<CredentialDiscoveryHit> {
    let mut hits = std::collections::BTreeSet::new();
    if discovery.locators.is_empty() {
        for rule_id in &discovery.rule_ids {
            for source_type in &discovery.source_types {
                hits.insert(CredentialDiscoveryHit {
                    rule_id: rule_id.clone(),
                    source_type: source_type.clone(),
                    tool_id: None,
                    latest_input: None,
                });
            }
        }
    }
    for locator in &discovery.locators {
        hits.insert(CredentialDiscoveryHit {
            rule_id: locator.rule_id.clone(),
            source_type: locator.source_type.clone(),
            tool_id: locator.tool_id.clone(),
            latest_input: locator.latest_input,
        });
    }
    hits.into_iter().collect()
}

fn discovery_rule_sets(rule_ids: &std::collections::BTreeSet<String>) -> Vec<String> {
    rule_ids
        .iter()
        .map(|rule_id| {
            if rule_id.starts_with(stravia_credential_protection::CUSTOM_RULE_ID_PREFIX) {
                "custom".to_owned()
            } else {
                "builtin".to_owned()
            }
        })
        .collect::<std::collections::BTreeSet<_>>()
        .into_iter()
        .collect()
}

fn discovery_item(
    sequence: i64,
    occurred_at: i64,
    interaction_id: &str,
    run_id: Option<&str>,
    api_key_name: Option<&str>,
    discovery: &CredentialDiscovery,
    index: usize,
) -> CredentialDiscoveryItem {
    let rule_ids: std::collections::BTreeSet<_> = discovery.rule_ids.iter().cloned().collect();
    CredentialDiscoveryItem {
        id: format!("{sequence}.{index}"),
        created_at: occurred_at,
        interaction_id: interaction_id.to_owned(),
        run_id: run_id.map(str::to_owned),
        api_key_name: api_key_name.map(str::to_owned),
        rule_sets: discovery_rule_sets(&rule_ids),
        rule_ids: rule_ids.into_iter().collect(),
        hits: discovery_hits(discovery),
        omitted_hits: discovery.omitted_locators,
        linkable: discovery
            .marker
            .as_deref()
            .is_some_and(|marker| !marker.is_empty()),
    }
}

fn parse_discovery_cursor(cursor: Option<&str>) -> anyhow::Result<Option<(i64, usize)>> {
    cursor
        .map(|cursor| {
            anyhow::ensure!(cursor.len() <= 64, CredentialDiscoveryError::InvalidCursor);
            let parsed: (i64, usize) = serde_json::from_str(cursor)
                .map_err(|_| CredentialDiscoveryError::InvalidCursor)?;
            anyhow::ensure!(parsed.0 >= 0, CredentialDiscoveryError::InvalidCursor);
            Ok(parsed)
        })
        .transpose()
}

fn encode_discovery_cursor(sequence: i64, index: usize) -> anyhow::Result<String> {
    Ok(serde_json::to_string(&(sequence, index))?)
}

fn discovery_event_sql(
    builder: &mut QueryBuilder<sqlx::Sqlite>,
    upper: i64,
    start_at: Option<i64>,
    end_at: Option<i64>,
) {
    builder
        .push("SELECT e.sequence,e.occurred_at,e.interaction_id,e.run_id,i.api_key_name,e.attrs FROM observation_events e JOIN interaction_observations i ON i.id=e.interaction_id WHERE e.kind='credential_mappings_created'");
    // 时间窗在 SQL 内过滤：左闭右开，两端各自可选。
    if let Some(start) = start_at {
        builder.push(" AND e.occurred_at>=").push_bind(start);
    }
    if let Some(end) = end_at {
        builder.push(" AND e.occurred_at<").push_bind(end);
    }
    builder
        .push(" AND e.sequence<=")
        .push_bind(upper)
        .push(" ORDER BY e.sequence DESC LIMIT ")
        .push_bind(DISCOVERY_EVENT_BATCH);
}

fn discovery_event_sql_postgres(
    builder: &mut QueryBuilder<sqlx::Postgres>,
    upper: i64,
    start_at: Option<i64>,
    end_at: Option<i64>,
) {
    builder
        .push("SELECT e.sequence,(extract(epoch from e.occurred_at)*1000)::bigint AS occurred_at,e.interaction_id,e.run_id,i.api_key_name,e.attrs FROM observation_events e JOIN interaction_observations i ON i.id=e.interaction_id WHERE e.kind='credential_mappings_created'");
    // 与 SQLite 版保持同一谓词。
    if let Some(start) = start_at {
        builder.push(" AND e.occurred_at>=").push_bind(
            chrono::DateTime::<chrono::Utc>::from_timestamp_millis(start),
        );
    }
    if let Some(end) = end_at {
        builder
            .push(" AND e.occurred_at<")
            .push_bind(chrono::DateTime::<chrono::Utc>::from_timestamp_millis(end));
    }
    builder
        .push(" AND e.sequence<=")
        .push_bind(upper)
        .push(" ORDER BY e.sequence DESC LIMIT ")
        .push_bind(DISCOVERY_EVENT_BATCH);
}

impl ObservationStore {
    pub(super) async fn observation_root_id(
        &self,
        interaction: &str,
        project: Option<&str>,
    ) -> anyhow::Result<Option<String>> {
        self.reader()
            .await?
            .observation_root_id(interaction, project)
            .await
    }
}

impl<
    S: std::ops::DerefMut<Target = sqlx::SqliteConnection<'static>>,
    P: std::ops::DerefMut<Target = sqlx::PgConnection<'static>>,
> InteractionReader<S, P>
{
    async fn observation_root_id(
        &mut self,
        interaction: &str,
        project: Option<&str>,
    ) -> anyhow::Result<Option<String>> {
        Ok(match self {
            Self::Sqlite(conn) => {
                sqlx::query_scalar("SELECT root_id FROM interaction_observations WHERE id=?1 AND (?2 IS NULL OR project_id=?2)")
                    .bind(interaction)
                    .bind(project)
                    .fetch_optional(&mut **conn)
                    .await?
            }
            Self::Postgres(conn) => {
                sqlx::query_scalar("SELECT root_id FROM observation_member_index WHERE id=$1 AND ($2::text IS NULL OR project_id=$2)")
                    .bind(interaction)
                    .bind(project)
                    .fetch_optional(&mut **conn)
                    .await?
            }
        })
    }
}

impl ObservationStore {
    pub(super) async fn rejection_in_project(
        &self,
        id: &str,
        project: &str,
    ) -> anyhow::Result<bool> {
        Ok(match self {
            Self::Sqlite(pool, _) => sqlx::query_scalar("SELECT EXISTS(SELECT 1 FROM rejected_request_observations WHERE id=? AND project_id=?)").bind(id).bind(project).fetch_one(pool).await?,
            Self::Postgres(pool, _) => sqlx::query_scalar("SELECT EXISTS(SELECT 1 FROM rejected_request_observations WHERE id=$1 AND project_id=$2)").bind(id).bind(project).fetch_one(pool).await?,
        })
    }

    /// 按 `(event sequence DESC, discovery index DESC)` 翻页；一行对应一次新建映射。
    pub async fn credential_discoveries(
        &self,
        query: CredentialDiscoveryQuery,
    ) -> anyhow::Result<CredentialDiscoveryPage> {
        let cursor = parse_discovery_cursor(query.cursor.as_deref())?;
        let start_at = query.start_at;
        let end_at = query.end_at;
        let limit = query.limit.unwrap_or(DEFAULT_LIMIT).clamp(1, MAX_LIMIT) as usize;
        let mut items = Vec::with_capacity(limit + 1);
        let mut upper = cursor.map_or(i64::MAX, |(sequence, _)| sequence);
        'scan: loop {
            let rows: Vec<DiscoveryEventRow> = match self {
                Self::Sqlite(pool, _) => {
                    let mut builder = QueryBuilder::<sqlx::Sqlite>::new("");
                    discovery_event_sql(&mut builder, upper, start_at, end_at);
                    builder.build_query_as().fetch_all(pool).await?
                }
                Self::Postgres(pool, _) => {
                    let mut builder = QueryBuilder::<sqlx::Postgres>::new("");
                    discovery_event_sql_postgres(&mut builder, upper, start_at, end_at);
                    builder.build_query_as().fetch_all(pool).await?
                }
            };
            let Some(last) = rows.last() else {
                break;
            };
            upper = last.sequence.saturating_sub(1);
            for row in rows {
                let payload = decode_discovery_payload(row.attrs.as_deref())?;
                for (index, discovery) in payload.discoveries.iter().enumerate().rev() {
                    if cursor.is_some_and(|(sequence, index_cursor)| {
                        (row.sequence, index) >= (sequence, index_cursor)
                    }) {
                        continue;
                    }
                    items.push(discovery_item(
                        row.sequence,
                        row.occurred_at,
                        &row.interaction_id,
                        row.run_id.as_deref(),
                        row.api_key_name.as_deref(),
                        discovery,
                        index,
                    ));
                    if items.len() > limit {
                        break 'scan;
                    }
                }
            }
        }
        let next_cursor = if items.len() > limit {
            let last = &items[limit - 1];
            let (sequence, index) = last
                .id
                .split_once('.')
                .and_then(|(sequence, index)| {
                    Some((sequence.parse::<i64>().ok()?, index.parse::<usize>().ok()?))
                })
                .ok_or_else(|| anyhow::anyhow!("命中记录行标识无效"))?;
            Some(encode_discovery_cursor(sequence, index)?)
        } else {
            None
        };
        items.truncate(limit);
        Ok(CredentialDiscoveryPage { items, next_cursor })
    }

    /// 读取一行新建映射的落库事实；行不存在时返回 `None`。
    pub(super) async fn credential_discovery_record(
        &self,
        sequence: i64,
        index: usize,
    ) -> anyhow::Result<Option<CredentialDiscoveryRecord>> {
        type DiscoveryRow = (
            i64,
            String,
            Option<String>,
            String,
            Option<String>,
            Option<Vec<u8>>,
        );
        let row: Option<DiscoveryRow> = match self {
            Self::Sqlite(pool, _) => sqlx::query_as(
                "SELECT e.occurred_at,e.interaction_id,e.run_id,i.principal,i.api_key_name,e.attrs FROM observation_events e JOIN interaction_observations i ON i.id=e.interaction_id WHERE e.sequence=? AND e.kind='credential_mappings_created'"
            )
            .bind(sequence)
            .fetch_optional(pool)
            .await?,
            Self::Postgres(pool, _) => sqlx::query_as(
                "SELECT (extract(epoch from e.occurred_at)*1000)::bigint AS occurred_at,e.interaction_id,e.run_id,i.principal,i.api_key_name,e.attrs FROM observation_events e JOIN interaction_observations i ON i.id=e.interaction_id WHERE e.sequence=$1 AND e.kind='credential_mappings_created'"
            )
            .bind(sequence)
            .fetch_optional(pool)
            .await?,
        };
        let Some((_occurred_at, interaction_id, run_id, principal, _api_key_name, attrs)) = row
        else {
            return Ok(None);
        };
        let payload = decode_discovery_payload(attrs.as_deref())?;
        let Some(discovery) = payload.discoveries.get(index) else {
            return Ok(None);
        };
        Ok(Some(CredentialDiscoveryRecord {
            sequence,
            interaction_id,
            run_id,
            principal,
            hits: discovery_hits(discovery),
            discovery: discovery.clone(),
        }))
    }

    /// 解析命中正文：工具来源按 `tool_id` 回溯，用户消息取完整登录文本；其余来源不保留。
    pub(super) async fn credential_discovery_hit_context(
        &self,
        record: &CredentialDiscoveryRecord,
        hit: &CredentialDiscoveryHit,
    ) -> anyhow::Result<CredentialDiscoveryHitContext> {
        const TOOL_NAME_KINDS: &str = "'platform_tool_started','client_tool_handoff'";
        match hit.source_type.as_str() {
            "tool_arguments" | "tool_result" => {
                let Some(tool_id) = hit.tool_id.as_deref() else {
                    return Ok(CredentialDiscoveryHitContext {
                        tool_name: None,
                        body: CredentialDiscoveryBody::NotRetained,
                    });
                };
                let tool_name = self
                    .credential_tool_event(record, TOOL_NAME_KINDS, tool_id)
                    .await?
                    .and_then(|(_, payload)| payload["name"].as_str().map(str::to_owned));
                let body = if hit.source_type == "tool_arguments" {
                    match self
                        .credential_tool_event(record, TOOL_NAME_KINDS, tool_id)
                        .await?
                    {
                        None => CredentialDiscoveryBody::Missing,
                        Some((_, payload)) => match payload.get("input") {
                            Some(value) if !value.is_null() => {
                                CredentialDiscoveryBody::Retained(value.clone())
                            }
                            _ => CredentialDiscoveryBody::NotRetained,
                        },
                    }
                } else {
                    self.credential_tool_result(record, tool_id).await?
                };
                Ok(CredentialDiscoveryHitContext { tool_name, body })
            }
            "user_message" if hit.latest_input == Some(true) => {
                let body = match self.credential_input_text(record).await? {
                    None => CredentialDiscoveryBody::Missing,
                    Some(text) => CredentialDiscoveryBody::Retained(text.into()),
                };
                Ok(CredentialDiscoveryHitContext {
                    tool_name: None,
                    body,
                })
            }
            _ => Ok(CredentialDiscoveryHitContext {
                tool_name: None,
                body: CredentialDiscoveryBody::NotRetained,
            }),
        }
    }

    /// 工具名称来自事件 attrs；先查同一 Interaction，再按主体回溯到记录事件之前。
    async fn credential_tool_event(
        &self,
        record: &CredentialDiscoveryRecord,
        kinds: &'static str,
        tool_id: &str,
    ) -> anyhow::Result<Option<(i64, serde_json::Value)>> {
        let attrs = match self {
            Self::Sqlite(pool, _) => {
                let mut builder = QueryBuilder::<sqlx::Sqlite>::new(
                    "SELECT e.sequence,e.attrs FROM observation_events e WHERE e.interaction_id=",
                );
                builder
                    .push_bind(&record.interaction_id)
                    .push(" AND e.kind IN (")
                    .push(kinds)
                    .push(") AND e.tool_id=")
                    .push_bind(tool_id)
                    .push(" ORDER BY e.sequence DESC LIMIT 1");
                let found: Option<(i64, Option<Vec<u8>>)> =
                    builder.build_query_as().fetch_optional(pool).await?;
                if let Some((sequence, attrs)) = found {
                    return Ok(Some((sequence, decode_event_attrs(attrs.as_deref())?)));
                }
                let mut builder = QueryBuilder::<sqlx::Sqlite>::new(
                    "SELECT e.sequence,e.attrs FROM observation_events e JOIN interaction_observations i ON i.id=e.interaction_id WHERE e.kind IN (",
                );
                builder
                    .push(kinds)
                    .push(") AND e.tool_id=")
                    .push_bind(tool_id)
                    .push(" AND i.principal=")
                    .push_bind(&record.principal)
                    .push(" AND e.sequence<=")
                    .push_bind(record.sequence)
                    .push(" ORDER BY e.sequence DESC LIMIT 1");
                builder
                    .build_query_as::<(i64, Option<Vec<u8>>)>()
                    .fetch_optional(pool)
                    .await?
            }
            Self::Postgres(pool, _) => {
                let mut builder = QueryBuilder::<sqlx::Postgres>::new(
                    "SELECT e.sequence,e.attrs FROM observation_events e WHERE e.interaction_id=",
                );
                builder
                    .push_bind(&record.interaction_id)
                    .push(" AND e.kind IN (")
                    .push(kinds)
                    .push(") AND e.tool_id=")
                    .push_bind(tool_id)
                    .push(" ORDER BY e.sequence DESC LIMIT 1");
                let found: Option<(i64, Option<Vec<u8>>)> =
                    builder.build_query_as().fetch_optional(pool).await?;
                if let Some((sequence, attrs)) = found {
                    return Ok(Some((sequence, decode_event_attrs(attrs.as_deref())?)));
                }
                let mut builder = QueryBuilder::<sqlx::Postgres>::new(
                    "SELECT e.sequence,e.attrs FROM observation_events e JOIN interaction_observations i ON i.id=e.interaction_id WHERE e.kind IN (",
                );
                builder
                    .push(kinds)
                    .push(") AND e.tool_id=")
                    .push_bind(tool_id)
                    .push(" AND i.principal=")
                    .push_bind(&record.principal)
                    .push(" AND e.sequence<=")
                    .push_bind(record.sequence)
                    .push(" ORDER BY e.sequence DESC LIMIT 1");
                builder
                    .build_query_as::<(i64, Option<Vec<u8>>)>()
                    .fetch_optional(pool)
                    .await?
            }
        };
        attrs
            .map(|(sequence, attrs)| Ok((sequence, decode_event_attrs(attrs.as_deref())?)))
            .transpose()
    }

    /// 工具结果正文：`client_tool_result` 在子表里，`platform_tool_finished` 仍在 attrs；
    /// 两者取较新的那条，正文按引用批量读回。
    async fn credential_tool_result(
        &self,
        record: &CredentialDiscoveryRecord,
        tool_id: &str,
    ) -> anyhow::Result<CredentialDiscoveryBody> {
        let stored: Option<(i64, i64)> = match self {
            Self::Sqlite(pool, _) => {
                let mut query = QueryBuilder::<sqlx::Sqlite>::new(
                    "SELECT tr.sequence,tr.content_id FROM observation_event_contents tr JOIN observation_events e ON e.sequence=tr.sequence WHERE e.interaction_id=",
                );
                query
                    .push_bind(&record.interaction_id)
                    .push(" AND tr.tool_id=")
                    .push_bind(tool_id)
                    .push(" ORDER BY tr.sequence DESC LIMIT 1");
                let found: Option<(i64, i64)> = query.build_query_as().fetch_optional(pool).await?;
                if found.is_some() {
                    found
                } else {
                    let mut query = QueryBuilder::<sqlx::Sqlite>::new(
                        "SELECT tr.sequence,tr.content_id FROM observation_event_contents tr JOIN observation_events e ON e.sequence=tr.sequence JOIN interaction_observations i ON i.id=e.interaction_id WHERE tr.tool_id=",
                    );
                    query
                        .push_bind(tool_id)
                        .push(" AND i.principal=")
                        .push_bind(&record.principal)
                        .push(" AND e.sequence<=")
                        .push_bind(record.sequence)
                        .push(" ORDER BY tr.sequence DESC LIMIT 1");
                    query.build_query_as().fetch_optional(pool).await?
                }
            }
            Self::Postgres(pool, _) => {
                let found: Option<(i64,i64)> = sqlx::query_as("SELECT e.sequence,t.content_id FROM observation_events e
                    CROSS JOIN LATERAL unnest(e.tool_ids,e.content_ids) t(tool_id,content_id)
                    WHERE e.interaction_id=$1 AND e.tool_ids IS NOT NULL AND e.tool_ids @> ARRAY[$2::text] AND t.tool_id=$2
                    ORDER BY e.sequence DESC LIMIT 1").bind(&record.interaction_id).bind(tool_id).fetch_optional(pool).await?;
                if found.is_some() {
                    found
                } else {
                    sqlx::query_as("SELECT e.sequence,t.content_id FROM observation_events e
                        JOIN interaction_observations i ON i.id=e.interaction_id AND i.partition_day=e.partition_day
                        CROSS JOIN LATERAL unnest(e.tool_ids,e.content_ids) t(tool_id,content_id)
                        WHERE e.tool_ids IS NOT NULL AND e.tool_ids @> ARRAY[$1::text] AND t.tool_id=$1 AND i.principal=$2 AND e.sequence<=$3
                        ORDER BY e.sequence DESC LIMIT 1").bind(tool_id).bind(&record.principal).bind(record.sequence).fetch_optional(pool).await?
                }
            }
        };
        let finished = self
            .credential_tool_event(record, "'platform_tool_finished'", tool_id)
            .await?;
        match (stored, finished) {
            (Some((sequence, content_id)), Some((finished_sequence, payload))) => {
                if finished_sequence > sequence {
                    Ok(content_body(payload.get("content")))
                } else {
                    self.read_content_body(&record.principal, content_id).await
                }
            }
            (Some((_, content_id)), None) => {
                self.read_content_body(&record.principal, content_id).await
            }
            (None, Some((_, payload))) => Ok(content_body(payload.get("content"))),
            (None, None) => Ok(CredentialDiscoveryBody::Missing),
        }
    }

    async fn read_content_body(
        &self,
        principal: &str,
        content_id: i64,
    ) -> anyhow::Result<CredentialDiscoveryBody> {
        let contents = super::content_refs::read_scoped(self, principal, &[content_id]).await?;
        Ok(match contents.get(content_id) {
            Some(body) => CredentialDiscoveryBody::Retained(body.value()?),
            None => CredentialDiscoveryBody::Missing,
        })
    }

    /// 最新用户输入的完整文本：优先本 Run，其次本 Interaction 内记录事件之前的最近一条。
    async fn credential_input_text(
        &self,
        record: &CredentialDiscoveryRecord,
    ) -> anyhow::Result<Option<String>> {
        let event: Option<(i64, Option<NaiveDate>)> = match self {
            Self::Sqlite(pool, _) => {
                if let Some(run_id) = &record.run_id {
                    let sequence: Option<i64> = sqlx::query_scalar(
                        "SELECT MAX(sequence) FROM observation_events WHERE interaction_id=? AND run_id=? AND kind='user_input_recorded'",
                    )
                    .bind(&record.interaction_id)
                    .bind(run_id)
                    .fetch_one(pool)
                    .await?;
                    if sequence.is_some() {
                        return self
                            .user_input_text_at(&record.principal, sequence.map(|s| (s, None)))
                            .await;
                    }
                }
                sqlx::query_scalar::<_, Option<i64>>(
                    "SELECT MAX(sequence) FROM observation_events WHERE interaction_id=? AND kind='user_input_recorded' AND sequence<?",
                )
                .bind(&record.interaction_id)
                .bind(record.sequence)
                .fetch_one(pool)
                .await?.map(|s| (s, None))
            }
            Self::Postgres(pool, _) => {
                if let Some(run_id) = &record.run_id {
                    let event = sqlx::query_as(
                        "SELECT sequence,partition_day FROM observation_events WHERE interaction_id=$1 AND run_id=$2 AND kind='user_input_recorded' ORDER BY sequence DESC LIMIT 1",
                    )
                    .bind(&record.interaction_id)
                    .bind(run_id)
                    .fetch_optional(pool)
                    .await?;
                    if event.is_some() {
                        return self.user_input_text_at(&record.principal, event).await;
                    }
                }
                sqlx::query_as(
                    "SELECT sequence,partition_day FROM observation_events WHERE interaction_id=$1 AND kind='user_input_recorded' AND sequence<$2 ORDER BY sequence DESC LIMIT 1",
                )
                .bind(&record.interaction_id)
                .bind(record.sequence)
                .fetch_optional(pool)
                .await?
            }
        };
        self.user_input_text_at(&record.principal, event).await
    }

    async fn user_input_text_at(
        &self,
        principal: &str,
        event: Option<(i64, Option<NaiveDate>)>,
    ) -> anyhow::Result<Option<String>> {
        let Some((sequence, day)) = event else {
            return Ok(None);
        };
        let refs = self
            .reader()
            .await?
            .event_refs(&[sequence], day.as_slice())
            .await?;
        let Some(refs) = refs.get(&sequence) else {
            return Ok(Some(String::new()));
        };
        let contents = super::content_refs::read_scoped(self, principal, refs).await?;
        let texts = contents
            .require(refs.iter().copied())?
            .into_iter()
            .map(|body| body.text())
            .collect::<anyhow::Result<Vec<_>>>()?;
        Ok(Some(texts.join("\n")))
    }

    /// 按占位符读取写入时登记的复用位置；登记行已按位置去重，只保留最新一次复用。
    /// 按完整排序键做键集翻页：`last_reused_at` 相同时也不会重复或遗漏。
    pub(super) async fn credential_discovery_reuses(
        &self,
        record: &CredentialDiscoveryRecord,
        marker: &str,
        query: CredentialDiscoveryReuseQuery,
    ) -> anyhow::Result<CredentialDiscoveryReuses> {
        let cursor = parse_reuse_cursor(query.cursor.as_deref())?;
        let limit = query
            .limit
            .unwrap_or(REUSE_DEFAULT_LIMIT)
            .clamp(1, REUSE_MAX_LIMIT) as usize;
        if marker.is_empty() {
            return Ok(CredentialDiscoveryReuses {
                linkable: false,
                items: Vec::new(),
                total: 0,
                next_cursor: None,
            });
        }
        // 总数与游标无关：同一调用者、同一占位符的可见位置数。
        let total: i64 = match self {
            Self::Sqlite(pool, _) => sqlx::query_scalar(
                "SELECT COUNT(*) FROM credential_mapping_reuses r JOIN interaction_observations i ON i.id=r.interaction_id WHERE r.marker=? AND i.principal=?",
            )
            .bind(marker)
            .bind(&record.principal)
            .fetch_one(pool)
            .await?,
            Self::Postgres(pool, _) => sqlx::query_scalar(
                "SELECT COUNT(*) FROM credential_mapping_reuses r JOIN interaction_observations i ON i.id=r.interaction_id WHERE r.marker=$1 AND i.principal=$2",
            )
            .bind(marker)
            .bind(&record.principal)
            .fetch_one(pool)
            .await?,
        };
        type ReuseStoreRow = (
            String,
            Option<String>,
            Option<String>,
            String,
            String,
            bool,
            i64,
        );
        // 多取一行判断是否还有下一页。
        let page_limit = limit as i64 + 1;
        let rows: Vec<ReuseStoreRow> = match self {
            Self::Sqlite(pool, _) => {
                let mut builder = QueryBuilder::<sqlx::Sqlite>::new(
                    "SELECT r.interaction_id,r.run_id,i.api_key_name,r.source_type,r.tool_id,r.latest_input,r.last_reused_at FROM credential_mapping_reuses r JOIN interaction_observations i ON i.id=r.interaction_id WHERE r.marker=",
                );
                builder
                    .push_bind(marker)
                    .push(" AND i.principal=")
                    .push_bind(&record.principal);
                push_reuse_cursor_sqlite(&mut builder, cursor.as_ref());
                builder
                    .push(" ORDER BY r.last_reused_at DESC,r.interaction_id,r.source_type,r.tool_id,r.latest_input LIMIT ")
                    .push_bind(page_limit);
                builder.build_query_as().fetch_all(pool).await?
            }
            Self::Postgres(pool, _) => {
                let mut builder = QueryBuilder::<sqlx::Postgres>::new(
                    "SELECT r.interaction_id,r.run_id,i.api_key_name,r.source_type,r.tool_id,r.latest_input,(extract(epoch from r.last_reused_at)*1000)::bigint AS last_reused_at FROM credential_mapping_reuses r JOIN interaction_observations i ON i.id=r.interaction_id WHERE r.marker=",
                );
                builder
                    .push_bind(marker)
                    .push(" AND i.principal=")
                    .push_bind(&record.principal);
                push_reuse_cursor_postgres(&mut builder, cursor.as_ref());
                builder
                    .push(" ORDER BY r.last_reused_at DESC,r.interaction_id,r.source_type,r.tool_id,r.latest_input LIMIT ")
                    .push_bind(page_limit);
                builder.build_query_as().fetch_all(pool).await?
            }
        };
        let next_cursor = if rows.len() > limit {
            let (interaction_id, _, _, source_type, tool_id, latest_input, last_reused_at) =
                &rows[limit - 1];
            Some(encode_reuse_cursor(&(
                *last_reused_at,
                interaction_id.clone(),
                source_type.clone(),
                tool_id.clone(),
                *latest_input,
            ))?)
        } else {
            None
        };
        let items = rows
            .into_iter()
            .take(limit)
            .map(
                |(
                    interaction_id,
                    run_id,
                    api_key_name,
                    source_type,
                    tool_id,
                    latest_input,
                    last_reused_at,
                )| {
                    // 登记表按去重键归一：工具来源只有 `tool_id`，用户消息只有是否本次输入。
                    let latest_input = (source_type == "user_message").then_some(latest_input);
                    let tool_id = (!tool_id.is_empty()).then_some(tool_id);
                    CredentialDiscoveryReuse {
                        interaction_id,
                        run_id,
                        api_key_name,
                        source_type,
                        tool_id,
                        latest_input,
                        last_reused_at,
                    }
                },
            )
            .collect();
        Ok(CredentialDiscoveryReuses {
            linkable: true,
            items,
            total,
            next_cursor,
        })
    }

    pub async fn query_root_changes(
        &self,
        query: RootChangesQuery,
    ) -> anyhow::Result<RootChangesPage> {
        let window = forest_window(&query.filters)?;
        let read = self.read_roots(&query, &window, false).await?;
        let mut page = RootChangesPage {
            snapshot_sequence: read.sequence,
            root_total: read.total,
            reset_required: false,
            changes: Vec::new(),
        };
        let mut seen_roots = HashSet::new();
        if query.roots.iter().any(|root| {
            !seen_roots.insert(root.root_id.as_str())
                || root.after_sequence < 0
                || root.after_sequence > read.sequence
                || (!root.known_interactions.is_empty()
                    && read
                        .first
                        .is_some_and(|first| root.after_sequence < first - 1))
                || root.known_interactions.iter().any(|known| {
                    known.last_event_sequence < 0 || known.last_event_sequence > root.after_sequence
                })
        }) {
            page.reset_required = true;
            return Ok(page);
        }
        let interaction_ids: Vec<String> = read.rows.iter().map(|row| row.id.clone()).collect();
        let summaries = self
            .reader()
            .await?
            .content_summaries(&interaction_ids, &read.member_days)
            .await?;
        let mut rows_by_root: std::collections::HashMap<String, Vec<InteractionRow>> =
            std::collections::HashMap::new();
        for row in read.rows {
            if let Some(members) = rows_by_root.get_mut(&row.root_id) {
                members.push(row);
            } else {
                rows_by_root.insert(row.root_id.clone(), vec![row]);
            }
        }
        let matched = read.matched;
        let mut debug = read.debug;
        let mut context = group_context_events(read.events);
        for baseline in query.roots {
            let members = rows_by_root.remove(&baseline.root_id).unwrap_or_default();
            let last = members
                .iter()
                .map(|row| row.last_active_at)
                .max()
                .unwrap_or(0);
            let reason = if members.is_empty() {
                Some("deleted")
            } else if !members.iter().any(|row| matched.contains(&row.id)) {
                Some("filter")
            } else if last < window.start || (window.bounded_end && last >= window.end) {
                Some("window")
            } else {
                None
            };
            let mut change = RootChange {
                root_id: baseline.root_id,
                last_active_at: last,
                interactions: Vec::new(),
                removed_interaction_ids: Vec::new(),
                removal_reason: reason.map(str::to_owned),
            };
            for known in &baseline.known_interactions {
                if matches!(reason, Some("deleted" | "filter"))
                    || !members.iter().any(|row| row.id == known.id)
                {
                    change.removed_interaction_ids.push(known.id.clone());
                }
            }
            if reason.is_none()
                || (reason == Some("window") && !baseline.known_interactions.is_empty())
            {
                for row in members {
                    let is_matched = matched.contains(&row.id);
                    let debug_status = debug
                        .get(&row.id)
                        .copied()
                        .unwrap_or(RunDebugStatus::None)
                        .as_str();
                    let known = baseline
                        .known_interactions
                        .iter()
                        .find(|known| known.id == row.id);
                    if interaction_changed(&row, is_matched, debug_status, known) {
                        let events = context.remove(&row.id).unwrap_or_default();
                        let status = debug.remove(&row.id).unwrap_or(RunDebugStatus::None);
                        let input = summaries.input(&row.id);
                        let output = summaries.output(&row.id);
                        let tool_call_count = summaries.tool_call_count(&row.id);
                        let thinking_count = summaries.thinking_count(&row.id);
                        let mut interaction = summary(
                            row,
                            is_matched,
                            input,
                            output,
                            tool_call_count,
                            thinking_count,
                        );
                        interaction.context_events = events;
                        interaction.debug_status = status.as_str().into();
                        change.interactions.push(interaction);
                    }
                }
            }
            page.changes.push(change);
        }
        Ok(page)
    }

    pub async fn query_forest(&self, q: ForestQuery) -> anyhow::Result<ForestPage> {
        let window = forest_window(&q)?;
        let limit = q.limit.unwrap_or(DEFAULT_LIMIT).clamp(1, MAX_LIMIT) as i64;
        use tracing::Instrument as _;
        let span = tracing::info_span!(target: "stravia::perf", "observation.query.forest_roots", status = tracing::field::Empty);
        let query = RootChangesQuery {
            filters: q.clone(),
            roots: Vec::new(),
        };
        let result = self
            .read_roots(&query, &window, true)
            .instrument(span.clone())
            .await;
        span.record("status", if result.is_ok() { "completed" } else { "error" });
        drop(span);
        let read = result?;
        let root_total = read.total;
        let root_rows = read.root_rows;
        let rows = read.rows;
        let interaction_ids: Vec<String> = rows.iter().map(|row| row.id.clone()).collect();
        let summaries = self
            .reader()
            .await?
            .content_summaries(&interaction_ids, &read.member_days)
            .await?;
        let matched = read.matched;
        let mut roots: Vec<ForestRoot> = root_rows
            .iter()
            .take(limit as usize)
            .map(|(id, last)| {
                let mut interactions: Vec<_> = rows
                    .iter()
                    .filter(|row| &row.root_id == id)
                    .cloned()
                    .map(|row| {
                        let hit = matched.contains(&row.id);
                        let input = summaries.input(&row.id);
                        let output = summaries.output(&row.id);
                        let tool_call_count = summaries.tool_call_count(&row.id);
                        let thinking_count = summaries.thinking_count(&row.id);
                        summary(row, hit, input, output, tool_call_count, thinking_count)
                    })
                    .collect();
                interactions.sort_by(|a, b| {
                    a.started_at
                        .cmp(&b.started_at)
                        .then_with(|| a.id.cmp(&b.id))
                });
                ForestRoot {
                    id: id.clone(),
                    last_active_at: *last,
                    interactions,
                }
            })
            .collect();
        let snapshot_sequence = read.sequence;
        let mut context = group_context_events(read.events);
        let mut debug = read.debug;
        for root in &mut roots {
            for interaction in &mut root.interactions {
                interaction.context_events = context.remove(&interaction.id).unwrap_or_default();
                interaction.debug_status = debug
                    .remove(&interaction.id)
                    .unwrap_or(RunDebugStatus::None)
                    .as_str()
                    .into();
            }
        }
        let next_cursor = (root_rows.len() > limit as usize)
            .then(|| serde_json::to_string(&root_rows[limit as usize - 1]))
            .transpose()?;
        Ok(ForestPage {
            anchor_at: window.anchor,
            window_index: window.index,
            window_start: window.start,
            window_end: window.end,
            roots,
            root_total,
            next_cursor,
            snapshot_sequence,
        })
    }

    #[cfg(any(test, feature = "test-support"))]
    pub async fn get_interaction_summary(
        &self,
        id: &str,
        filters: ForestQuery,
    ) -> anyhow::Result<Option<InteractionSnapshot>> {
        let window = forest_window(&filters)?;
        let (mut reader, bounds) = self.begin_snapshot().await?;
        let snapshot = self
            .interaction_summary_on(&mut reader, bounds, id, filters, &window)
            .await?;
        reader.commit().await?;
        Ok(snapshot)
    }

    async fn interaction_summary_on(
        &self,
        reader: &mut SnapshotReader,
        bounds: SnapshotBounds,
        id: &str,
        filters: ForestQuery,
        window: &QueryWindow,
    ) -> anyhow::Result<Option<InteractionSnapshot>> {
        let Some(root_id) = reader
            .observation_root_id(id, filters.project_id.as_deref())
            .await?
        else {
            return Ok(None);
        };
        let query = RootChangesQuery {
            filters,
            roots: vec![RootChangesBaseline {
                root_id: root_id.clone(),
                after_sequence: 0,
                known_interactions: Vec::new(),
            }],
        };
        let read = reader.roots(bounds, &query, window, false, self).await?;
        let root_rows = read.rows;
        let Some(selected_row) = root_rows.iter().find(|row| row.id == id).cloned() else {
            return Ok(None);
        };
        let matched = read.matched;
        let interaction_ids: Vec<String> = root_rows.iter().map(|row| row.id.clone()).collect();
        let summaries = reader
            .content_summaries(&interaction_ids, &read.member_days)
            .await?;
        let selected_input = summaries.input(id);
        let selected_output = summaries.output(id);
        let mut selected = summary(
            selected_row.clone(),
            matched.contains(id),
            selected_input,
            selected_output,
            summaries.tool_call_count(id),
            summaries.thinking_count(id),
        );
        let mut root_interactions: Vec<_> = root_rows
            .into_iter()
            .map(|row| {
                let hit = matched.contains(&row.id);
                let input = summaries.input(&row.id);
                let output = summaries.output(&row.id);
                let tool_call_count = summaries.tool_call_count(&row.id);
                let thinking_count = summaries.thinking_count(&row.id);
                summary(row, hit, input, output, tool_call_count, thinking_count)
            })
            .collect();
        let snapshot_sequence = read.sequence;
        let mut context = group_context_events(read.events);
        let mut debug = read.debug;
        for interaction in &mut root_interactions {
            interaction.context_events = context.remove(&interaction.id).unwrap_or_default();
            interaction.debug_status = debug
                .remove(&interaction.id)
                .unwrap_or(RunDebugStatus::None)
                .as_str()
                .into();
            if interaction.id == id {
                selected.context_events = interaction.context_events.clone();
                selected.debug_status = interaction.debug_status.clone();
            }
        }
        root_interactions.sort_by(|a, b| {
            a.started_at
                .cmp(&b.started_at)
                .then_with(|| a.id.cmp(&b.id))
        });
        let last = root_interactions
            .iter()
            .map(|i| i.last_active_at)
            .max()
            .unwrap_or(selected_row.last_active_at);
        Ok(Some(InteractionSnapshot {
            interaction: selected,
            root: ForestRoot {
                id: root_id,
                last_active_at: last,
                interactions: root_interactions,
            },
            snapshot_sequence,
        }))
    }

    pub async fn get_interaction(
        &self,
        id: &str,
        filters: ForestQuery,
    ) -> anyhow::Result<Option<InteractionDetail>> {
        let window = forest_window(&filters)?;
        let (mut reader, bounds) = self.begin_snapshot().await?;
        let days = reader.interaction_days(id).await?;
        let runs = reader.runs(id, &days).await?;
        #[cfg(test)]
        if tests::RECOVER_AFTER_RUNS.try_with(|_| ()).is_ok() {
            self.recover_after_restart().await?;
        }
        let Some(snapshot) = self
            .interaction_summary_on(&mut reader, bounds, id, filters, &window)
            .await?
        else {
            reader.commit().await?;
            return Ok(None);
        };
        let snapshot_sequence = snapshot.snapshot_sequence;
        let (events, older_events_cursor) = reader
            .event_page(
                id,
                &days,
                &InteractionEventsQuery::default(),
                snapshot_sequence,
            )
            .await?;
        let input_text = reader.input_text(id, snapshot_sequence, &days).await?;
        let output_text = reader
            .visible_output_text(id, snapshot_sequence, &days)
            .await?;
        reader.commit().await?;
        // Flight Recorder 的内存索引和滚动文件不属于数据库快照。
        let runs = self.run_details(runs, events).await?;
        Ok(Some(InteractionDetail {
            interaction: snapshot.interaction,
            root: snapshot.root,
            runs,
            input_text,
            output_text,
            snapshot_sequence,
            older_events_cursor,
        }))
    }

    async fn run_details(
        &self,
        runs: Vec<RunRow>,
        events: Vec<ObservationEvent>,
    ) -> anyhow::Result<Vec<RunDetail>> {
        let mut by_run = std::collections::HashMap::<String, Vec<ObservationEvent>>::new();
        for mut event in events {
            if let Some(run_id) = &event.run_id {
                // 落盘和 Bundle 保持原始 payload；只在管理 RunDetail 读取边界投影一次。
                // 并入 Turn 结束行的最后一个 attempt 带两份同值用量：顶层 `usage` 与 `attempt.usage`。
                match event.kind.as_str() {
                    "target_attempt_finished" => {
                        project_management_usage(event.payload.get_mut("usage"));
                    }
                    "model_turn_finished" => {
                        project_management_usage(event.payload.get_mut("usage"));
                        project_management_usage(
                            event
                                .payload
                                .get_mut("attempt")
                                .and_then(|attempt| attempt.get_mut("usage")),
                        );
                    }
                    _ => {}
                }
                by_run.entry(run_id.clone()).or_default().push(event);
            }
        }
        let mut details = Vec::with_capacity(runs.len());
        for run in runs {
            let trace = self.manifest_for_run(&run.id).await?;
            let linked_ops = self.flight_recorder().linked_ops_for_run(&run.id);
            let prefix_diagnostics = if trace.is_some() {
                self.flight_recorder()
                    .prefix_diagnostics_for_run(&run.id)
                    .await
            } else {
                Vec::new()
            };
            let run_events = by_run.remove(&run.id).unwrap_or_default();
            details.push(RunDetail {
                id: run.id,
                parent_run_id: run.parent_run_id,
                generation_node_id: run.generation_node_id,
                generation_parent_id: run.generation_parent_id,
                route_id: run.route_id,
                model_display_name: run.model_display_name,
                ingress_protocol: run.ingress_protocol,
                status: run.status,
                terminal_reason: run.terminal_reason,
                user_interrupted: run.user_interrupted,
                debug_enabled: run.debug_enabled,
                client_output_committed: run.client_output_committed,
                started_at: run.started_at,
                finished_at: run.finished_at,
                delivery_completed_at: run.delivery_completed_at,
                usage: ConfirmedUsage {
                    input_tokens: run.input_tokens,
                    output_tokens: run.output_tokens,
                    cache_read_tokens: run.cache_read_tokens,
                    cache_write_tokens: run.cache_write_tokens,
                    reasoning_tokens: run.reasoning_tokens,
                    image_count: None,
                    input_characters: None,
                    audio_duration_ms: None,
                    coverage: Some(run.coverage),
                },
                events: run_events,
                trace,
                linked_ops,
                prefix_diagnostics,
            });
        }
        Ok(details)
    }

    pub async fn get_interaction_events(
        &self,
        id: &str,
        query: InteractionEventsQuery,
    ) -> anyhow::Result<Option<InteractionEventsPage>> {
        // 快照前读取 run 行：through_sequence 缺省时快照上界必须不早于行状态已见的终态事件。
        let (days, runs) = {
            let mut reader = self.reader().await?;
            let days = reader.interaction_days(id).await?;
            let runs = reader.runs(id, &days).await?;
            (days, runs)
        };
        let current_sequence = if query.through_sequence.is_some() {
            self.max_sequence().await?
        } else {
            self.snapshot_sequence().await?
        };
        let snapshot_sequence = query.through_sequence.unwrap_or(current_sequence);
        anyhow::ensure!(
            snapshot_sequence >= 0
                && snapshot_sequence <= current_sequence
                && !(query.after_sequence.is_some() && query.before_sequence.is_some())
                && query
                    .after_sequence
                    .is_none_or(|cursor| cursor >= 0 && cursor <= snapshot_sequence)
                && query
                    .before_sequence
                    .is_none_or(|cursor| cursor >= 0 && cursor <= snapshot_sequence)
                && query.limit.is_none_or(|limit| (1..=500).contains(&limit)),
            ObservationQueryError::InvalidEventPage
        );
        let exists = match self {
            Self::Sqlite(pool, _) => interaction_sqlite(pool, id).await?.is_some(),
            Self::Postgres(..) => !runs.is_empty(),
        };
        if !exists {
            return Ok(None);
        }
        let (events, next_cursor) = self
            .reader()
            .await?
            .event_page(id, &days, &query, snapshot_sequence)
            .await?;
        Ok(Some(InteractionEventsPage {
            runs: self.run_details(runs, events).await?,
            snapshot_sequence,
            next_cursor,
        }))
    }

    /// 批量解析交互所属主体，供管理端读取时按主体加载有效映射。
    /// 调用方只在存在未过期映射时才调用；分块避免超出绑定参数上限。
    pub async fn interaction_principals(
        &self,
        ids: &[String],
    ) -> anyhow::Result<std::collections::HashMap<String, String>> {
        let mut principals = std::collections::HashMap::with_capacity(ids.len());
        for chunk in ids.chunks(ROOT_QUERY_CHUNK) {
            let rows: Vec<(String, String)> = match self {
                Self::Sqlite(pool, _) => {
                    let mut query = QueryBuilder::<sqlx::Sqlite>::new(
                        "SELECT id,principal FROM interaction_observations WHERE id IN (",
                    );
                    let mut separated = query.separated(",");
                    for id in chunk {
                        separated.push_bind(id);
                    }
                    query.push(")");
                    if let Some(slot) = super::store::current_sqlite_batch() {
                        let mut guard = slot.tx.lock().await;
                        if let Some(outer) = guard.as_mut() {
                            query.build_query_as().fetch_all(&mut **outer).await?
                        } else {
                            drop(guard);
                            query.build_query_as().fetch_all(pool).await?
                        }
                    } else {
                        query.build_query_as().fetch_all(pool).await?
                    }
                }
                Self::Postgres(pool, _) => {
                    let mut query = QueryBuilder::<sqlx::Postgres>::new(
                        "SELECT id,principal FROM observation_member_index WHERE id IN (",
                    );
                    let mut separated = query.separated(",");
                    for id in chunk {
                        separated.push_bind(id);
                    }
                    query.push(")");
                    super::store::pg_read!(pool, |conn| {
                        query.build_query_as().fetch_all(conn).await?
                    })
                }
            };
            // id 只在日内唯一；跨日同名不能由结果顺序决定脱敏使用哪个主体。
            for (id, principal) in rows {
                if let Some(previous) = principals.get(&id) {
                    anyhow::ensure!(previous == &principal, "ambiguous interaction principal");
                } else {
                    principals.insert(id, principal);
                }
            }
        }
        Ok(principals)
    }
}

impl<
    S: std::ops::DerefMut<Target = sqlx::SqliteConnection<'static>>,
    P: std::ops::DerefMut<Target = sqlx::PgConnection<'static>>,
> InteractionReader<S, P>
{
    // 交互按归属日落盘，续接事件时间不一定同日；复合主键也允许跨日同名。
    async fn interaction_days(&mut self, id: &str) -> anyhow::Result<Vec<NaiveDate>> {
        let Self::Postgres(conn) = self else {
            return Ok(Vec::new());
        };
        let query = sqlx::query_scalar(
            "SELECT ARRAY(SELECT partition_day FROM observation_member_index WHERE id=$1)",
        )
        .bind(id);
        let start = std::time::Instant::now();
        let days = query.fetch_one(&mut **conn).await?;
        stravia_db::pool::PG_FIRST_ROW.record_since(start);
        Ok(days)
    }

    async fn event_page(
        &mut self,
        id: &str,
        days: &[NaiveDate],
        query: &InteractionEventsQuery,
        through: i64,
    ) -> anyhow::Result<(Vec<ObservationEvent>, Option<i64>)> {
        use tracing::Instrument as _;
        let limit = query.limit.unwrap_or(200) as usize;
        let forward = query.after_sequence.is_some();
        // 发布收据仅用于正文完整性校验，不占用时间线页大小或游标。
        const TIMELINE: &str = "SELECT sequence,occurred_at,interaction_id,run_id,rejection_id,kind,attrs FROM observation_events WHERE kind<>'credential_publication_finished' AND interaction_id=";
        let mut events = match self {
            Self::Sqlite(conn) => {
                let mut sql = QueryBuilder::<sqlx::Sqlite>::new(TIMELINE);
                sql.push_bind(id).push(" AND sequence<=").push_bind(through);
                if let Some(after) = query.after_sequence {
                    sql.push(" AND sequence>").push_bind(after);
                }
                if let Some(before) = query.before_sequence {
                    sql.push(" AND sequence<").push_bind(before);
                }
                sql.push(if forward {
                    " ORDER BY sequence ASC LIMIT "
                } else {
                    " ORDER BY sequence DESC LIMIT "
                })
                .push_bind((limit + 1) as i64);
                let span = tracing::info_span!(target: "stravia::perf", "observation.query.interaction_events", status = tracing::field::Empty);
                let rows = sql
                    .build()
                    .fetch_all(&mut **conn)
                    .instrument(span.clone())
                    .await;
                span.record("status", if rows.is_ok() { "completed" } else { "error" });
                drop(span);
                map_sqlite_events(rows?)?
            }
            Self::Postgres(conn) => {
                let mut sql = QueryBuilder::<sqlx::Postgres>::new(TIMELINE);
                sql.push_bind(id)
                    .push(" AND partition_day=ANY(")
                    .push_bind(days)
                    .push(") AND sequence<=")
                    .push_bind(through);
                if let Some(after) = query.after_sequence {
                    sql.push(" AND sequence>").push_bind(after);
                }
                if let Some(before) = query.before_sequence {
                    sql.push(" AND sequence<").push_bind(before);
                }
                sql.push(if forward {
                    " ORDER BY sequence ASC LIMIT "
                } else {
                    " ORDER BY sequence DESC LIMIT "
                })
                .push_bind((limit + 1) as i64);
                let span = tracing::info_span!(target: "stravia::perf", "observation.query.interaction_events", status = tracing::field::Empty);
                let rows = sql
                    .build()
                    .persistent(false)
                    .fetch_all(&mut **conn)
                    .instrument(span.clone())
                    .await;
                span.record("status", if rows.is_ok() { "completed" } else { "error" });
                drop(span);
                map_postgres_events(rows?)?
            }
        };
        let more = events.len() > limit;
        events.truncate(limit);
        super::hydrate::hydrate_interaction(self, id, days, &mut events).await?;
        let next_cursor = if more {
            events.last().map(|event| event.sequence)
        } else {
            None
        };
        if !forward {
            events.reverse();
        }
        Ok((events, next_cursor))
    }
}

impl ObservationStore {
    pub(super) async fn bundle_interaction_records(
        &self,
        id: &str,
        through: i64,
    ) -> anyhow::Result<Option<BundleInteractionRecords>> {
        let header: Option<BundleInteractionHeader> = match self {
            Self::Sqlite(pool, _) => {
                sqlx::query_as("SELECT root_id,parent_interaction_id,first_route_id,first_model_display_name FROM interaction_observations WHERE id=?")
                    .bind(id)
                    .fetch_optional(pool)
                    .await?
            }
            Self::Postgres(pool, _) => {
                sqlx::query_as("SELECT root_id,parent_interaction_id,first_route_id,first_model_display_name FROM interaction_observations WHERE id=$1")
                    .bind(id)
                    .fetch_optional(pool)
                    .await?
            }
        };
        let Some(header) = header else {
            return Ok(None);
        };
        // 准入只决定截止水位前有哪些 Run；生命周期、用量和正文解释由导出模块拥有。
        let runs: Vec<(String, bool)> = match self {
            Self::Sqlite(pool, _) => sqlx::query_as(
                "SELECT r.id,r.debug_enabled FROM inference_run_observations r WHERE r.interaction_id=? AND EXISTS (SELECT 1 FROM observation_events e WHERE e.run_id=r.id AND e.kind='run_admitted' AND e.sequence<=?) ORDER BY r.started_at,r.id",
            )
            .bind(id)
            .bind(through)
            .fetch_all(pool)
            .await?,
            Self::Postgres(pool, _) => sqlx::query_as(
                "SELECT r.id,r.debug_enabled FROM inference_run_observations r WHERE r.interaction_id=$1 AND EXISTS (SELECT 1 FROM observation_events e WHERE e.run_id=r.id AND e.kind='run_admitted' AND e.sequence<=$2) ORDER BY r.started_at,r.id",
            )
            .bind(id)
            .bind(through)
            .fetch_all(pool)
            .await?,
        };
        let events = match self {
            Self::Sqlite(pool, _) => map_sqlite_events(
                sqlx::query("SELECT sequence,occurred_at,interaction_id,run_id,rejection_id,kind,attrs FROM observation_events WHERE interaction_id=? AND sequence<=? ORDER BY sequence")
                    .bind(id).bind(through).fetch_all(pool).await?,
            )?,
            Self::Postgres(pool, _) => map_postgres_events(
                sqlx::query("SELECT sequence,occurred_at,interaction_id,run_id,rejection_id,kind,attrs FROM observation_events WHERE interaction_id=$1 AND sequence<=$2 ORDER BY sequence")
                    .bind(id).bind(through).fetch_all(pool).await?,
            )?,
        };
        let mut events = events;
        super::hydrate::hydrate(self, &mut events).await?;
        let runs = runs
            .into_iter()
            .map(|(id, debug_enabled)| BundleRunRecord {
                trace: if debug_enabled {
                    self.flight_recorder().for_run(&id)
                } else {
                    None
                },
                id,
                debug_enabled,
            })
            .collect();
        Ok(Some(BundleInteractionRecords {
            header,
            runs,
            events,
        }))
    }

    pub(super) async fn bundle_rejection_records(
        &self,
        id: &str,
        through: i64,
    ) -> anyhow::Result<Option<BundleRejectionRecords>> {
        let row: Option<(String, bool)> = match self {
            Self::Sqlite(pool, _) => {
                sqlx::query_as(
                    "SELECT id,debug_enabled FROM rejected_request_observations WHERE id=?",
                )
                .bind(id)
                .fetch_optional(pool)
                .await?
            }
            Self::Postgres(pool, _) => {
                sqlx::query_as(
                    "SELECT id,debug_enabled FROM rejected_request_observations WHERE id=$1",
                )
                .bind(id)
                .fetch_optional(pool)
                .await?
            }
        };
        let Some((id, debug_enabled)) = row else {
            return Ok(None);
        };
        let events = self.rejection_events(&id, through).await?;
        Ok(Some(BundleRejectionRecords {
            trace: if debug_enabled {
                self.flight_recorder().for_rejection(&id)
            } else {
                None
            },
            id,
            debug_enabled,
            events,
        }))
    }

    pub async fn query_rejections(&self, q: RejectionQuery) -> anyhow::Result<RejectionPage> {
        let QueryWindow {
            start,
            end,
            bounded_end,
            ..
        } = query_window(q.start_at, q.end_at, q.anchor_at, q.window_index)?;
        let snapshot_sequence = self.snapshot_sequence().await?;
        let limit = q.limit.unwrap_or(DEFAULT_LIMIT).clamp(1, MAX_LIMIT) as i64;
        let (total, mut rows) = match self {
            Self::Sqlite(p, _) => rejections_sqlite(p, &q, start, end, bounded_end, limit).await?,
            Self::Postgres(p, _) => {
                rejections_postgres(p, &q, start, end, bounded_end, limit).await?
            }
        };
        let next_cursor =
            (rows.len() > limit as usize).then(|| rows[limit as usize - 1].id.clone());
        rows.truncate(limit as usize);
        for row in &mut rows {
            if row.debug_enabled {
                row.debug_status = self
                    .flight_recorder()
                    .for_rejection(&row.id)
                    .map_or_else(|| "partial".into(), |trace| trace.status);
            }
        }
        Ok(RejectionPage {
            items: rows.into_iter().map(rejection_summary).collect(),
            total,
            next_cursor,
            snapshot_sequence,
        })
    }
    pub async fn get_rejection(&self, id: &str) -> anyhow::Result<Option<RejectionDetail>> {
        let row = match self {
            Self::Sqlite(p, _) => rejection_sqlite(p, id).await?,
            Self::Postgres(p, _) => rejection_postgres(p, id).await?,
        };
        let Some(mut row) = row else { return Ok(None) };
        if row.debug_enabled {
            row.debug_status = self
                .flight_recorder()
                .for_rejection(&row.id)
                .map_or_else(|| "partial".into(), |trace| trace.status);
        }
        // 与 interaction 详情相同：快照序列在行读取之后获取，避免截掉行状态已见的终态事件。
        let snapshot_sequence = self.snapshot_sequence().await?;
        let events = self.rejection_events(id, snapshot_sequence).await?;
        Ok(Some(RejectionDetail {
            rejection: rejection_summary(row),
            events,
            trace: self.manifest_for_rejection(id).await?,
            snapshot_sequence,
        }))
    }
}

impl<
    S: std::ops::DerefMut<Target = sqlx::SqliteConnection<'static>>,
    P: std::ops::DerefMut<Target = sqlx::PgConnection<'static>>,
> InteractionReader<S, P>
{
    async fn runs(&mut self, id: &str, days: &[NaiveDate]) -> anyhow::Result<Vec<RunRow>> {
        match self {
            Self::Sqlite(conn) => {
                let mut b = QueryBuilder::<sqlx::Sqlite>::new(RUN_SELECT);
                b.push("WHERE r.interaction_id=")
                    .push_bind(id)
                    .push(" GROUP BY r.id ORDER BY r.started_at,r.id");
                Ok(b.build_query_as().fetch_all(&mut **conn).await?)
            }
            Self::Postgres(conn) => {
                let mut b = QueryBuilder::<sqlx::Postgres>::new(PG_RUN_SELECT);
                b.push("AND a.partition_day=r.partition_day AND a.partition_day=ANY(")
                    .push_bind(days)
                    .push(") WHERE r.partition_day=ANY($1) AND r.interaction_id=")
                    .push_bind(id)
                    .push(" GROUP BY r.partition_day,r.id ORDER BY r.started_at,r.id");
                Ok(b.build_query_as()
                    .persistent(false)
                    .fetch_all(&mut **conn)
                    .await?)
            }
        }
    }
}

impl ObservationStore {
    async fn manifest_for_run(&self, id: &str) -> anyhow::Result<Option<TraceManifest>> {
        Ok(self.flight_recorder().for_run(id))
    }
    async fn manifest_for_rejection(&self, id: &str) -> anyhow::Result<Option<TraceManifest>> {
        Ok(self.flight_recorder().for_rejection(id))
    }

    fn debug_statuses_from_runs(
        index: &crate::flight_recorder::FlightRecorderEngine,
        runs: Vec<(String, String, bool)>,
    ) -> std::collections::HashMap<String, RunDebugStatus> {
        let mut grouped: std::collections::HashMap<String, RunDebugStatus> =
            std::collections::HashMap::new();
        for (interaction, run, _enabled) in runs {
            let run_status = match index.for_run(&run) {
                None => RunDebugStatus::None,
                Some(manifest) if manifest.status == "complete" => RunDebugStatus::Complete,
                Some(_) => RunDebugStatus::Partial,
            };
            match grouped.entry(interaction) {
                std::collections::hash_map::Entry::Vacant(entry) => {
                    entry.insert(run_status);
                }
                std::collections::hash_map::Entry::Occupied(mut entry) => match *entry.get() {
                    RunDebugStatus::None if run_status != RunDebugStatus::None => {
                        entry.insert(RunDebugStatus::Partial);
                    }
                    RunDebugStatus::Complete if run_status != RunDebugStatus::Complete => {
                        entry.insert(RunDebugStatus::Partial);
                    }
                    RunDebugStatus::None | RunDebugStatus::Partial | RunDebugStatus::Complete => {}
                },
            }
        }
        grouped
    }
    async fn rejection_events(
        &self,
        id: &str,
        through: i64,
    ) -> anyhow::Result<Vec<ObservationEvent>> {
        match self {
            Self::Sqlite(pool, _) => map_sqlite_events(sqlx::query("SELECT sequence,occurred_at,interaction_id,run_id,rejection_id,kind,attrs FROM observation_events WHERE rejection_id=? AND sequence<=? ORDER BY sequence").bind(id).bind(through).fetch_all(pool).await?),
            Self::Postgres(pool, _) => map_postgres_events(sqlx::query("SELECT sequence,occurred_at,interaction_id,run_id,rejection_id,kind,attrs FROM observation_events WHERE rejection_id=$1 AND sequence<=$2 ORDER BY sequence").bind(id).bind(through).fetch_all(pool).await?),
        }
    }
}

fn add_filters_sqlite(b: &mut QueryBuilder<sqlx::Sqlite>, q: &ForestQuery) {
    if let Some(v) = &q.status {
        b.push(" AND i.status=").push_bind(v);
    }
    if let Some(v) = &q.api_key {
        b.push(" AND (i.api_key_id=")
            .push_bind(v)
            .push(" OR i.api_key_name=")
            .push_bind(v)
            .push(")");
    }
    if let Some(v) = &q.project_id {
        b.push(" AND i.project_id=").push_bind(v);
    }
    if let Some(v) = &q.model {
        b.push(" AND EXISTS (SELECT 1 FROM model_turn_observations mt WHERE mt.interaction_id=i.id AND (mt.route_id=").push_bind(v).push(" OR mt.model_display_name=").push_bind(v).push("))");
    }
    if let Some(v) = &q.provider {
        b.push(" AND EXISTS (SELECT 1 FROM target_attempt_observations ta WHERE ta.interaction_id=i.id AND (ta.provider_id=").push_bind(v).push(" OR ta.provider_name=").push_bind(v).push("))");
    }
    if let Some(v) = &q.worker {
        b.push(" AND EXISTS (SELECT 1 FROM target_attempt_observations ta WHERE ta.interaction_id=i.id AND ta.backend_kind='worker' AND ta.worker_id=").push_bind(v).push(")");
    }
}
fn add_filters_postgres(b: &mut QueryBuilder<sqlx::Postgres>, q: &ForestQuery) {
    if let Some(v) = &q.status {
        b.push(" AND i.status=").push_bind(v);
    }
    if let Some(v) = &q.api_key {
        b.push(" AND (i.api_key_id=")
            .push_bind(v)
            .push(" OR i.api_key_name=")
            .push_bind(v)
            .push(")");
    }
    if let Some(v) = &q.project_id {
        b.push(" AND i.project_id=").push_bind(v);
    }
    // matching_in_roots_postgres 的首个参数是本页全部成员日，子查询也须在规划期裁剪。
    if let Some(v) = &q.model {
        b.push(" AND EXISTS (SELECT 1 FROM model_turn_observations mt WHERE mt.partition_day=ANY($1) AND mt.interaction_id=i.id AND (mt.route_id=").push_bind(v).push(" OR mt.model_display_name=").push_bind(v).push("))");
    }
    if let Some(v) = &q.provider {
        b.push(" AND EXISTS (SELECT 1 FROM target_attempt_observations ta WHERE ta.partition_day=ANY($1) AND ta.interaction_id=i.id AND (ta.provider_id=").push_bind(v).push(" OR ta.provider_name=").push_bind(v).push("))");
    }
    if let Some(v) = &q.worker {
        b.push(" AND EXISTS (SELECT 1 FROM target_attempt_observations ta WHERE ta.partition_day=ANY($1) AND ta.interaction_id=i.id AND ta.backend_kind='worker' AND ta.worker_id=").push_bind(v).push(")");
    }
}
fn add_root_filters_sqlite(b: &mut QueryBuilder<sqlx::Sqlite>, q: &ForestQuery) {
    if let Some(project) = &q.project_id {
        b.push(" AND i.project_id=").push_bind(project);
    }
    b.push(" AND i.root_id IN (SELECT f.root_id FROM interaction_observations f WHERE 1=1");
    if let Some(v) = &q.status {
        b.push(" AND f.status=").push_bind(v);
    }
    if let Some(v) = &q.api_key {
        b.push(" AND (f.api_key_id=")
            .push_bind(v)
            .push(" OR f.api_key_name=")
            .push_bind(v)
            .push(")");
    }
    if let Some(v) = &q.project_id {
        b.push(" AND f.project_id=").push_bind(v);
    }
    if let Some(v) = &q.model {
        b.push(" AND EXISTS (SELECT 1 FROM model_turn_observations mt WHERE mt.interaction_id=f.id AND (mt.route_id=").push_bind(v).push(" OR mt.model_display_name=").push_bind(v).push("))");
    }
    if let Some(v) = &q.provider {
        b.push(" AND EXISTS (SELECT 1 FROM target_attempt_observations ta WHERE ta.interaction_id=f.id AND (ta.provider_id=").push_bind(v).push(" OR ta.provider_name=").push_bind(v).push("))");
    }
    if let Some(v) = &q.worker {
        b.push(" AND EXISTS (SELECT 1 FROM target_attempt_observations ta WHERE ta.interaction_id=f.id AND ta.backend_kind='worker' AND ta.worker_id=").push_bind(v).push(")");
    }
    b.push(")");
}
fn add_root_filters_postgres(b: &mut QueryBuilder<sqlx::Postgres>, q: &ForestQuery) -> bool {
    if let Some(project) = &q.project_id {
        b.push(" AND i.project_id=").push_bind(project);
    }
    // 单独的状态条件可先检查窗口内成员，再补查窗口外的同根成员。
    // 多个条件必须由同一成员满足，不能拆分为独立聚合。
    if q.api_key.is_none() && q.model.is_none() && q.provider.is_none() && q.worker.is_none() {
        return q.status.is_some();
    }
    b.push(" AND i.root_id IN (SELECT f.root_id FROM interaction_observations f WHERE TRUE");
    if let Some(v) = &q.status {
        b.push(" AND f.status=").push_bind(v);
    }
    if let Some(v) = &q.api_key {
        b.push(" AND (f.api_key_id=")
            .push_bind(v)
            .push(" OR f.api_key_name=")
            .push_bind(v)
            .push(")");
    }
    if let Some(v) = &q.project_id {
        b.push(" AND f.project_id=").push_bind(v);
    }
    if let Some(v) = &q.model {
        b.push(" AND EXISTS (SELECT 1 FROM model_turn_observations mt WHERE mt.interaction_id=f.id AND (mt.route_id=").push_bind(v).push(" OR mt.model_display_name=").push_bind(v).push("))");
    }
    if let Some(v) = &q.provider {
        b.push(" AND EXISTS (SELECT 1 FROM target_attempt_observations ta WHERE ta.interaction_id=f.id AND (ta.provider_id=").push_bind(v).push(" OR ta.provider_name=").push_bind(v).push("))");
    }
    if let Some(v) = &q.worker {
        b.push(" AND EXISTS (SELECT 1 FROM target_attempt_observations ta WHERE ta.interaction_id=f.id AND ta.backend_kind='worker' AND ta.worker_id=").push_bind(v).push(")");
    }
    b.push(")");
    false
}

// 游标只作用于聚合后的根页，不裁剪成员，也不影响总数。
macro_rules! forest_page {
    ($builder:ident, $query:ident, $limit:ident) => {{
        if let Some(cursor) = &$query.cursor {
            anyhow::ensure!(cursor.len() <= 1024, ObservationQueryError::InvalidFilter);
            let (id, latest): (String, i64) =
                serde_json::from_str(cursor).map_err(|_| ObservationQueryError::InvalidFilter)?;
            $builder
                .push(" WHERE (latest, root_id) < (")
                .push_bind(latest)
                .push(", ")
                .push_bind(id)
                .push(")");
        }
        $builder
            .push(" ORDER BY latest DESC, root_id DESC LIMIT ")
            .push_bind($limit + 1);
    }};
}

async fn forest_roots_sqlite(
    connection: &mut sqlx::SqliteConnection<'_>,
    q: &ForestQuery,
    start: i64,
    end: i64,
    bounded_end: bool,
    limit: i64,
) -> anyhow::Result<(i64, Vec<(String, i64)>)> {
    let Some(min_runs) = q.min_runs.filter(|value| *value > 1) else {
        return forest_roots_unfiltered_sqlite(connection, q, start, end, bounded_end, limit).await;
    };
    // 先按完整根窗口和根级筛选选候选，再只对候选根统计整根轮次数。
    let mut b = QueryBuilder::<sqlx::Sqlite>::new(
        "WITH scope_roots AS (SELECT i.root_id,MAX(i.last_active_at) latest FROM interaction_observations i WHERE 1=1",
    );
    add_root_filters_sqlite(&mut b, q);
    b.push(" GROUP BY i.root_id HAVING MAX(i.last_active_at)>=")
        .push_bind(start);
    if bounded_end {
        b.push(" AND MAX(i.last_active_at)<").push_bind(end);
    }
    b.push("), run_counts AS (").push(ROOT_RUN_COUNT_SQL);
    if let Some(project) = &q.project_id {
        b.push(" AND m.project_id=").push_bind(project);
    }
    b.push(" GROUP BY m.root_id), eligible_roots AS (SELECT c.root_id,c.latest FROM scope_roots c LEFT JOIN run_counts rc ON rc.root_id=c.root_id WHERE COALESCE(rc.run_count,0)>=")
        .push_bind(min_runs)
        .push(") SELECT p.root_id,p.latest,c.total FROM (SELECT COUNT(*) AS total FROM eligible_roots) c LEFT JOIN (SELECT root_id,latest FROM eligible_roots");
    forest_page!(b, q, limit);
    b.push(") p ON TRUE ORDER BY p.latest DESC, p.root_id DESC");
    let query = b.build_query_as::<(Option<String>, Option<i64>, i64)>();
    let mut stream = query.fetch(&mut *connection);
    let mut total = 0;
    let mut roots = Vec::new();
    while let Some((id, latest, count)) = stream.try_next().await? {
        total = count;
        if let (Some(id), Some(latest)) = (id, latest) {
            roots.push((id, latest));
        }
    }
    Ok((total, roots))
}
async fn forest_roots_unfiltered_sqlite(
    connection: &mut sqlx::SqliteConnection<'_>,
    q: &ForestQuery,
    start: i64,
    end: i64,
    bounded_end: bool,
    limit: i64,
) -> anyhow::Result<(i64, Vec<(String, i64)>)> {
    let mut base = QueryBuilder::<sqlx::Sqlite>::new(
        "SELECT COUNT(*) FROM (SELECT i.root_id FROM interaction_observations i WHERE 1=1",
    );
    add_root_filters_sqlite(&mut base, q);
    base.push(" GROUP BY i.root_id HAVING MAX(i.last_active_at)>=")
        .push_bind(start);
    if bounded_end {
        base.push(" AND MAX(i.last_active_at)<").push_bind(end);
    }
    base.push(") matched_roots");
    let total = base
        .build_query_scalar::<i64>()
        .fetch_one(&mut *connection)
        .await?;
    let mut page = QueryBuilder::<sqlx::Sqlite>::new(
        "SELECT root_id,latest FROM (SELECT i.root_id,MAX(i.last_active_at) latest FROM interaction_observations i WHERE 1=1",
    );
    add_root_filters_sqlite(&mut page, q);
    page.push(" GROUP BY i.root_id HAVING MAX(i.last_active_at)>=")
        .push_bind(start);
    if bounded_end {
        page.push(" AND MAX(i.last_active_at)<").push_bind(end);
    }
    page.push(") matched_roots");
    forest_page!(page, q, limit);
    Ok((
        total,
        page.build_query_as().fetch_all(&mut *connection).await?,
    ))
}
async fn forest_roots_postgres(
    connection: &mut sqlx::PgConnection<'_>,
    q: &ForestQuery,
    start: i64,
    end: i64,
    bounded_end: bool,
    limit: i64,
) -> anyhow::Result<(i64, Vec<(String, i64)>)> {
    // MAX >= start 可下推，但 MAX < end 必须在整根聚合后判断。
    let mut b = QueryBuilder::<sqlx::Postgres>::new(
        "WITH scope_roots AS (SELECT i.root_id,(extract(epoch from MAX(i.last_active_at))*1000)::bigint latest FROM ",
    );
    // 只有状态快路径需要直接读取 i.status，其余过滤仍按完整事实做子查询。
    b.push(if q.status.is_some() {
        "interaction_observations"
    } else {
        "observation_member_index"
    });
    b.push(" i WHERE i.last_active_at>=");
    b.push_bind(chrono::DateTime::<chrono::Utc>::from_timestamp_millis(
        start,
    ));
    let status_only = add_root_filters_postgres(&mut b, q);
    b.push(" GROUP BY i.root_id");
    if bounded_end {
        b.push(" HAVING MAX(i.last_active_at)<")
            .push_bind(chrono::DateTime::<chrono::Utc>::from_timestamp_millis(end));
    }
    if status_only && let Some(status) = &q.status {
        b.push(if bounded_end { " AND " } else { " HAVING " })
            .push("(BOOL_OR(i.status=").push_bind(status)
            .push(") OR EXISTS (SELECT FROM interaction_observations f WHERE f.root_id=i.root_id AND f.status=")
            .push_bind(status);
        if let Some(project) = &q.project_id {
            b.push(" AND f.project_id=").push_bind(project);
        }
        b.push("))");
    }
    if let Some(min_runs) = q.min_runs.filter(|value| *value > 1) {
        b.push("), run_counts AS (").push(ROOT_RUN_COUNT_SQL);
        if let Some(project) = &q.project_id {
            b.push(" AND m.project_id=").push_bind(project);
        }
        b.push(" GROUP BY m.root_id), counted AS (SELECT c.root_id,c.latest,COUNT(*) OVER() AS total FROM scope_roots c JOIN run_counts rc ON rc.root_id=c.root_id WHERE rc.run_count>=")
            .push_bind(min_runs);
    } else {
        b.push("), counted AS (SELECT root_id,latest,COUNT(*) OVER() AS total FROM scope_roots");
    }
    if q.cursor.is_some() {
        // 越过末页仍要返回游标裁剪之前的总数。
        b.push(") SELECT p.root_id,p.latest,c.total FROM (SELECT total FROM counted LIMIT 1) c LEFT JOIN (SELECT root_id,latest FROM counted");
        forest_page!(b, q, limit);
        b.push(") p ON TRUE ORDER BY p.latest DESC, p.root_id DESC");
    } else {
        b.push(") SELECT root_id,latest,total FROM counted");
        forest_page!(b, q, limit);
    }
    let query = b.build_query_as::<(Option<String>, Option<i64>, i64)>();
    let mut stream = query.fetch(&mut *connection);
    let mut total = 0;
    let mut roots = Vec::new();
    while let Some((id, latest, count)) = stream.try_next().await? {
        total = count;
        if let (Some(id), Some(latest)) = (id, latest) {
            roots.push((id, latest));
        }
    }
    Ok((total, roots))
}

async fn root_run_counts_sqlite(
    connection: &mut sqlx::SqliteConnection<'_>,
    ids: &[String],
    project_id: Option<&str>,
    _days: &[NaiveDate],
) -> anyhow::Result<std::collections::HashMap<String, i64>> {
    let mut counts = std::collections::HashMap::new();
    for chunk in ids.chunks(ROOT_QUERY_CHUNK) {
        let mut b = QueryBuilder::<sqlx::Sqlite>::new(
            "WITH scope_roots(root_id) AS (SELECT DISTINCT root_id FROM (",
        );
        let mut separated = b.separated(" UNION ALL ");
        for id in chunk {
            separated
                .push("SELECT CAST(")
                .push_bind_unseparated(id)
                .push_unseparated(" AS TEXT) AS root_id");
        }
        b.push(") requested) ").push(ROOT_RUN_COUNT_SQL);
        if let Some(project) = project_id {
            b.push(" AND m.project_id=").push_bind(project);
        }
        b.push(" GROUP BY m.root_id");
        let rows: Vec<(String, i64)> = b.build_query_as().fetch_all(&mut *connection).await?;
        counts.extend(rows);
    }
    Ok(counts)
}
async fn root_run_counts_postgres(
    connection: &mut sqlx::PgConnection<'_>,
    ids: &[String],
    project_id: Option<&str>,
    days: &[NaiveDate],
) -> anyhow::Result<std::collections::HashMap<String, i64>> {
    let mut counts = std::collections::HashMap::new();
    for chunk in ids.chunks(ROOT_QUERY_CHUNK) {
        let mut b =
            QueryBuilder::<sqlx::Postgres>::new("WITH scope_roots(root_id) AS (SELECT unnest(");
        b.push_bind(chunk)
            .push("::text[])) ")
            .push(ROOT_RUN_COUNT_SQL)
            .push(" AND m.partition_day=ANY(")
            .push_bind(days)
            .push(") AND r.partition_day=ANY($2)");
        if let Some(project) = project_id {
            b.push(" AND m.project_id=").push_bind(project);
        }
        b.push(" GROUP BY m.root_id");
        let rows: Vec<(String, i64)> = b
            .build_query_as()
            .persistent(false)
            .fetch_all(&mut *connection)
            .await?;
        counts.extend(rows);
    }
    Ok(counts)
}

async fn interactions_for_roots_sqlite(
    p: &mut sqlx::SqliteConnection<'_>,
    ids: &[String],
    project_id: Option<&str>,
) -> anyhow::Result<(Vec<InteractionRow>, Vec<NaiveDate>)> {
    let mut b = QueryBuilder::<sqlx::Sqlite>::new(INTERACTION_SELECT);
    b.push("WHERE i.root_id IN (");
    let mut s = b.separated(",");
    for id in ids {
        s.push_bind(id);
    }
    s.push_unseparated(")");
    if let Some(project) = project_id {
        b.push(" AND i.project_id=").push_bind(project);
    }
    b.push(" GROUP BY i.id");
    Ok((b.build_query_as().fetch_all(p).await?, Vec::new()))
}
async fn interactions_for_roots_postgres(
    p: &mut sqlx::PgConnection<'_>,
    ids: &[String],
    project_id: Option<&str>,
) -> anyhow::Result<(Vec<InteractionRow>, Vec<NaiveDate>)> {
    // 同一 REPEATABLE READ 快照中先定位整根的成员日。活动窗口只决定根入选，
    // 不能代替分区日：历史成员可能在窗口外，旧交互也可能今天仍在运行。
    let days: Vec<chrono::NaiveDate> = sqlx::query_scalar(
        "SELECT DISTINCT partition_day FROM observation_member_index \
         WHERE root_id=ANY($1) AND ($2::text IS NULL OR project_id=$2)",
    )
    .bind(ids)
    .bind(project_id)
    .fetch_all(&mut *p)
    .await?;
    if days.is_empty() {
        return Ok((Vec::new(), days));
    }
    // Run、Attempt 与所属交互同日。三个父表都显式绑定日期，让规划期剪枝；
    // Attempt 约束必须留在 LEFT JOIN 的 ON 中，以保留尚无尝试的 Run。
    let mut b = QueryBuilder::<sqlx::Postgres>::new(PG_INTERACTION_SELECT);
    b.push("AND a.partition_day=ANY(")
        .push_bind(&days)
        .push(") WHERE r.partition_day=ANY($1) AND i.partition_day=ANY($1) AND i.root_id=ANY(")
        .push_bind(ids)
        .push(")");
    if let Some(project) = project_id {
        b.push(" AND i.project_id=").push_bind(project);
    }
    b.push(" GROUP BY i.partition_day,i.id");
    // 日期裁剪查询使用未命名语句，按本批日期规划，不改变共享快照的计划策略。
    Ok((
        b.build_query_as().persistent(false).fetch_all(p).await?,
        days,
    ))
}
async fn interaction_sqlite(
    p: &sqlx::SqlitePool,
    id: &str,
) -> anyhow::Result<Option<InteractionRow>> {
    let mut b = QueryBuilder::<sqlx::Sqlite>::new(INTERACTION_SELECT);
    b.push("WHERE i.id=").push_bind(id).push(" GROUP BY i.id");
    Ok(b.build_query_as().fetch_optional(p).await?)
}
async fn matching_in_roots_sqlite(
    p: &mut sqlx::SqliteConnection<'_>,
    q: &ForestQuery,
    ids: &[String],
    _days: &[NaiveDate],
) -> anyhow::Result<HashSet<String>> {
    if ids.is_empty() {
        return Ok(HashSet::new());
    }
    let mut b = QueryBuilder::<sqlx::Sqlite>::new(
        "SELECT i.id FROM interaction_observations i WHERE i.root_id IN (",
    );
    let mut s = b.separated(",");
    for id in ids {
        s.push_bind(id);
    }
    s.push_unseparated(")");
    add_filters_sqlite(&mut b, q);
    Ok(b.build_query_scalar::<String>()
        .fetch_all(p)
        .await?
        .into_iter()
        .collect())
}
async fn matching_in_roots_postgres(
    p: &mut sqlx::PgConnection<'_>,
    q: &ForestQuery,
    ids: &[String],
    days: &[NaiveDate],
) -> anyhow::Result<HashSet<String>> {
    if days.is_empty() {
        return Ok(HashSet::new());
    }
    let mut b = QueryBuilder::<sqlx::Postgres>::new(
        "SELECT i.id FROM interaction_observations i WHERE i.partition_day=ANY(",
    );
    b.push_bind(days)
        .push(") AND i.root_id=ANY(")
        .push_bind(ids)
        .push(")");
    add_filters_postgres(&mut b, q);
    Ok(b.build_query_scalar::<String>()
        .persistent(false)
        .fetch_all(p)
        .await?
        .into_iter()
        .collect())
}

macro_rules! rejection_select {
    ($columns:literal) => {
        concat!("SELECT r.id,", $columns, "")
    };
}
const REJECTION_SELECT: &str = rejection_select!(
    "r.occurred_at,r.method,r.path,r.ingress_protocol,r.stage,r.code,r.status_code,r.project_id,r.project_name,r.debug_enabled,CASE WHEN NOT r.debug_enabled THEN 'none' ELSE 'partial' END debug_status FROM rejected_request_observations r "
);
const PG_REJECTION_SELECT: &str = rejection_select!(
    "(extract(epoch from r.occurred_at)*1000)::bigint AS occurred_at,r.method,r.path,r.ingress_protocol,r.stage,r.code,r.status_code,r.project_id,r.project_name,r.debug_enabled,CASE WHEN NOT r.debug_enabled THEN 'none' ELSE 'partial' END debug_status FROM rejected_request_observations r "
);
async fn rejections_sqlite(
    p: &sqlx::SqlitePool,
    q: &RejectionQuery,
    start: i64,
    end: i64,
    bounded_end: bool,
    limit: i64,
) -> anyhow::Result<(i64, Vec<RejectionRow>)> {
    let mut count_b = QueryBuilder::<sqlx::Sqlite>::new(
        "SELECT COUNT(*) FROM rejected_request_observations r WHERE r.occurred_at>=",
    );
    count_b.push_bind(start);
    if bounded_end {
        count_b.push(" AND r.occurred_at<").push_bind(end);
    }
    if let Some(v) = &q.project_id {
        count_b.push(" AND r.project_id=").push_bind(v);
    }
    let total: i64 = count_b.build_query_scalar().fetch_one(p).await?;
    let mut b = QueryBuilder::<sqlx::Sqlite>::new(REJECTION_SELECT);
    b.push("WHERE r.occurred_at>=").push_bind(start);
    if bounded_end {
        b.push(" AND r.occurred_at<").push_bind(end);
    }
    if let Some(v) = &q.project_id {
        b.push(" AND r.project_id=").push_bind(v);
    }
    if let Some(c) = &q.cursor {
        b.push(" AND r.id>").push_bind(c);
    }
    b.push(" ORDER BY r.id LIMIT ").push_bind(limit + 1);
    Ok((total, b.build_query_as().fetch_all(p).await?))
}
async fn rejections_postgres(
    p: &sqlx::PgPool,
    q: &RejectionQuery,
    start: i64,
    end: i64,
    bounded_end: bool,
    limit: i64,
) -> anyhow::Result<(i64, Vec<RejectionRow>)> {
    let mut count_b = QueryBuilder::<sqlx::Postgres>::new(
        "SELECT COUNT(*) FROM rejected_request_observations r WHERE r.occurred_at>=",
    );
    count_b.push_bind(chrono::DateTime::<chrono::Utc>::from_timestamp_millis(
        start,
    ));
    if bounded_end {
        count_b
            .push(" AND r.occurred_at<")
            .push_bind(chrono::DateTime::<chrono::Utc>::from_timestamp_millis(end));
    }
    if let Some(v) = &q.project_id {
        count_b.push(" AND r.project_id=").push_bind(v);
    }
    let total: i64 = count_b.build_query_scalar().fetch_one(p).await?;
    let mut b = QueryBuilder::<sqlx::Postgres>::new(PG_REJECTION_SELECT);
    b.push("WHERE r.occurred_at>=").push_bind(
        chrono::DateTime::<chrono::Utc>::from_timestamp_millis(start),
    );
    if bounded_end {
        b.push(" AND r.occurred_at<")
            .push_bind(chrono::DateTime::<chrono::Utc>::from_timestamp_millis(end));
    }
    if let Some(v) = &q.project_id {
        b.push(" AND r.project_id=").push_bind(v);
    }
    if let Some(c) = &q.cursor {
        b.push(" AND r.id>").push_bind(c);
    }
    b.push(" ORDER BY r.id LIMIT ").push_bind(limit + 1);
    Ok((total, b.build_query_as().fetch_all(p).await?))
}
async fn rejection_sqlite(p: &sqlx::SqlitePool, id: &str) -> anyhow::Result<Option<RejectionRow>> {
    let mut b = QueryBuilder::<sqlx::Sqlite>::new(REJECTION_SELECT);
    b.push("WHERE r.id=").push_bind(id);
    Ok(b.build_query_as().fetch_optional(p).await?)
}
async fn rejection_postgres(p: &sqlx::PgPool, id: &str) -> anyhow::Result<Option<RejectionRow>> {
    let mut b = QueryBuilder::<sqlx::Postgres>::new(PG_REJECTION_SELECT);
    b.push("WHERE r.id=").push_bind(id);
    Ok(b.build_query_as().fetch_optional(p).await?)
}

/// 一页 Interaction 的输入/输出引用摘要与活动计数；正文按需经内容端点读取。
#[derive(Default)]
struct ContentSummaries {
    input: std::collections::HashMap<String, ContentSummary>,
    output: std::collections::HashMap<String, ContentSummary>,
    tool_calls: std::collections::HashMap<String, u64>,
    thinking: std::collections::HashMap<String, u64>,
}

impl ContentSummaries {
    fn input(&self, id: &str) -> ContentSummary {
        self.input.get(id).cloned().unwrap_or_default()
    }

    fn output(&self, id: &str) -> ContentSummary {
        self.output.get(id).cloned().unwrap_or_default()
    }

    fn tool_call_count(&self, id: &str) -> u64 {
        self.tool_calls.get(id).copied().unwrap_or(0)
    }

    fn thinking_count(&self, id: &str) -> u64 {
        self.thinking.get(id).copied().unwrap_or(0)
    }
}

fn refs_summary<'a>(
    refs: impl Iterator<Item = &'a i64>,
    lengths: &std::collections::HashMap<i64, i64>,
    skip_empty: bool,
) -> anyhow::Result<ContentSummary> {
    let mut resolved = Vec::with_capacity(refs.size_hint().0);
    for content_id in refs {
        let raw_len = *lengths
            .get(content_id)
            .with_context(|| format!("referenced content {content_id} is missing"))?;
        if skip_empty && raw_len == 0 {
            continue;
        }
        resolved.push(ContentRef {
            content_id: *content_id,
            raw_len,
        });
    }
    Ok(ContentSummary::new(resolved))
}

impl<
    S: std::ops::DerefMut<Target = sqlx::SqliteConnection<'static>>,
    P: std::ops::DerefMut<Target = sqlx::PgConnection<'static>>,
> InteractionReader<S, P>
{
    /// 输入取根 Run 最新 `user_input_recorded` 的引用，输出按 sequence 顺序取全部可见块的非空正文引用；只读引用与长度。
    async fn content_summaries(
        &mut self,
        interactions: &[String],
        member_days: &[NaiveDate],
    ) -> anyhow::Result<ContentSummaries> {
        let mut summaries = ContentSummaries::default();
        if interactions.is_empty() {
            return Ok(summaries);
        }
        #[derive(Hash, PartialEq, Eq)]
        enum ToolKey {
            Id(String),
            Seq(i64),
        }
        struct ThinkingEventRow {
            sequence: i64,
            run_id: String,
            attempt_id: Option<String>,
            item_ordinal: Option<i64>,
        }
        let mut days = HashSet::new();
        let mut inputs: Vec<(String, i64)> = Vec::new();
        let mut outputs: std::collections::HashMap<String, Vec<i64>> =
            std::collections::HashMap::new();
        let mut tool_keys: std::collections::HashMap<String, HashSet<(String, String, ToolKey)>> =
            std::collections::HashMap::new();
        let mut thinking_events: std::collections::HashMap<String, Vec<ThinkingEventRow>> =
            std::collections::HashMap::new();
        for chunk in interactions.chunks(IN_LIST_BATCH) {
            match self {
                Self::Sqlite(conn) => {
                    let mut query = QueryBuilder::<sqlx::Sqlite>::new(
                        "SELECT id,input_sequence FROM interaction_observations WHERE input_sequence IS NOT NULL AND id IN (",
                    );
                    let mut separated = query.separated(",");
                    for id in chunk {
                        separated.push_bind(id);
                    }
                    separated.push_unseparated(")");
                    for row in query.build().fetch_all(&mut **conn).await? {
                        inputs.push((row.try_get("id")?, row.try_get("input_sequence")?));
                    }
                    // 独立查询可见文本事件，精准命中部分索引 `observation_events_visible_idx`。
                    let mut query = QueryBuilder::<sqlx::Sqlite>::new(
                        "SELECT interaction_id,sequence FROM observation_events WHERE interaction_id IN (",
                    );
                    let mut separated = query.separated(",");
                    for id in chunk {
                        separated.push_bind(id);
                    }
                    separated.push_unseparated(
                        ") AND kind='client_visible_content' AND item_ordinal IS NOT NULL ORDER BY interaction_id,sequence",
                    );
                    for row in query.build().fetch_all(&mut **conn).await? {
                        outputs
                            .entry(row.try_get("interaction_id")?)
                            .or_default()
                            .push(row.try_get("sequence")?);
                    }
                    // 独立查询工具调用与规范思考块事件，精准命中部分索引 `observation_events_activity_counts_idx`。
                    // 已知边界：此处为避免回表解压或解析 `attrs` 影响批量摘要性能，未按 `attrs.model_turn_id` 细拆；
                    // 同一 Run 内不同模型轮次若复用相同上游 `tool_id`（如 `call_0`），卡片计数可能比详情页少 1。
                    let mut query = QueryBuilder::<sqlx::Sqlite>::new(
                        "SELECT interaction_id,sequence,run_id,kind,tool_id,attempt_id,item_ordinal FROM observation_events WHERE interaction_id IN (",
                    );
                    let mut separated = query.separated(",");
                    for id in chunk {
                        separated.push_bind(id);
                    }
                    separated.push_unseparated(
                        ") AND kind IN ('client_tool_handoff','platform_tool_started','model_thinking') ORDER BY interaction_id,sequence",
                    );
                    for row in query.build().fetch_all(&mut **conn).await? {
                        let id: String = row.try_get("interaction_id")?;
                        let sequence: i64 = row.try_get("sequence")?;
                        let run_id: String = row
                            .try_get::<Option<String>, _>("run_id")?
                            .unwrap_or_default();
                        let kind: String = row.try_get("kind")?;
                        match kind.as_str() {
                            "client_tool_handoff" | "platform_tool_started" => {
                                // `tool_id` 缺失时用 `ToolKey::Seq(sequence)` 隔离，避免不同匿名调用误合并或与字面量碰撞。
                                let tool_key = row
                                    .try_get::<Option<String>, _>("tool_id")?
                                    .filter(|v| !v.is_empty())
                                    .map_or(ToolKey::Seq(sequence), ToolKey::Id);
                                tool_keys
                                    .entry(id)
                                    .or_default()
                                    .insert((run_id, kind, tool_key));
                            }
                            "model_thinking" => {
                                let attempt_id: Option<String> = row.try_get("attempt_id")?;
                                let item_ordinal: Option<i64> = row.try_get("item_ordinal")?;
                                thinking_events
                                    .entry(id)
                                    .or_default()
                                    .push(ThinkingEventRow {
                                        sequence,
                                        run_id,
                                        attempt_id,
                                        item_ordinal,
                                    });
                            }
                            _ => {}
                        }
                    }
                }
                Self::Postgres(conn) => {
                    // 列表与变更可能已释放读快照，但交互及所属事件的分区日不可变。
                    let query = sqlx::query(
                        "SELECT id,input_sequence,partition_day FROM interaction_observations WHERE input_sequence IS NOT NULL AND partition_day=ANY($1) AND id=ANY($2)",
                    ).bind(member_days).bind(chunk).persistent(false);
                    for row in query.fetch_all(&mut **conn).await? {
                        days.insert(row.try_get::<NaiveDate, _>("partition_day")?);
                        inputs.push((row.try_get("id")?, row.try_get("input_sequence")?));
                    }
                    // 独立查询可见文本事件，精准命中部分索引 `observation_events_visible_idx`。
                    let query = sqlx::query(
                        "SELECT interaction_id,sequence,partition_day FROM observation_events WHERE partition_day=ANY($1) AND interaction_id=ANY($2) AND kind='client_visible_content' AND item_ordinal IS NOT NULL ORDER BY interaction_id,sequence",
                    ).bind(member_days).bind(chunk).persistent(false);
                    for row in query.fetch_all(&mut **conn).await? {
                        days.insert(row.try_get::<NaiveDate, _>("partition_day")?);
                        outputs
                            .entry(row.try_get("interaction_id")?)
                            .or_default()
                            .push(row.try_get("sequence")?);
                    }
                    // 独立查询工具调用与规范思考块事件，精准命中部分索引 `observation_events_activity_counts_idx`。
                    let query = sqlx::query(
                        "SELECT interaction_id,sequence,run_id,kind,tool_id,attempt_id,item_ordinal,partition_day FROM observation_events WHERE partition_day=ANY($1) AND interaction_id=ANY($2) AND kind IN ('client_tool_handoff','platform_tool_started','model_thinking') ORDER BY interaction_id,sequence",
                    ).bind(member_days).bind(chunk).persistent(false);
                    for row in query.fetch_all(&mut **conn).await? {
                        let id: String = row.try_get("interaction_id")?;
                        let sequence: i64 = row.try_get("sequence")?;
                        let run_id: String = row
                            .try_get::<Option<String>, _>("run_id")?
                            .unwrap_or_default();
                        let kind: String = row.try_get("kind")?;
                        match kind.as_str() {
                            "client_tool_handoff" | "platform_tool_started" => {
                                let tool_key = row
                                    .try_get::<Option<String>, _>("tool_id")?
                                    .filter(|v| !v.is_empty())
                                    .map_or(ToolKey::Seq(sequence), ToolKey::Id);
                                tool_keys
                                    .entry(id)
                                    .or_default()
                                    .insert((run_id, kind, tool_key));
                            }
                            "model_thinking" => {
                                days.insert(row.try_get::<NaiveDate, _>("partition_day")?);
                                let attempt_id: Option<String> = row.try_get("attempt_id")?;
                                let item_ordinal: Option<i64> = row.try_get("item_ordinal")?;
                                thinking_events
                                    .entry(id)
                                    .or_default()
                                    .push(ThinkingEventRow {
                                        sequence,
                                        run_id,
                                        attempt_id,
                                        item_ordinal,
                                    });
                            }
                            _ => {}
                        }
                    }
                }
            }
        }
        for (id, keys) in tool_keys {
            summaries.tool_calls.insert(id, keys.len() as u64);
        }
        if inputs.is_empty() && outputs.is_empty() && thinking_events.is_empty() {
            return Ok(summaries);
        }
        let sequences: Vec<i64> = inputs
            .iter()
            .map(|(_, sequence)| *sequence)
            .chain(outputs.values().flatten().copied())
            .chain(thinking_events.values().flatten().map(|row| row.sequence))
            .collect();
        let refs = self
            .event_refs(&sequences, &days.into_iter().collect::<Vec<_>>())
            .await?;
        let content_ids: Vec<i64> = refs.values().flatten().copied().collect();
        let lengths = self.content_lengths(&content_ids).await?;
        for (id, sequence) in inputs {
            let summary = refs
                .get(&sequence)
                .map(|refs| refs_summary(refs.iter(), &lengths, false))
                .transpose()?
                .unwrap_or_default();
            summaries.input.insert(id, summary);
        }
        for (id, sequences) in outputs {
            let block_refs = sequences
                .into_iter()
                .filter_map(|sequence| refs.get(&sequence))
                .flatten();
            let summary = refs_summary(block_refs, &lengths, true)?;
            summaries.output.insert(id, summary);
        }
        for (id, events) in thinking_events {
            let mut blocks: HashSet<(String, String, i64)> = HashSet::new();
            for row in events {
                // 仅统计引用了非空正文的逻辑思考块，避免空块或仅签名占位误计，且不解压正文内容。
                let has_non_empty_content = refs.get(&row.sequence).is_some_and(|ids| {
                    ids.iter()
                        .any(|content_id| lengths.get(content_id).copied().unwrap_or(0) > 0)
                });
                if !has_non_empty_content {
                    continue;
                }
                let scope = row.attempt_id.unwrap_or_else(|| row.run_id.clone());
                let ordinal = row.item_ordinal.unwrap_or(row.sequence);
                blocks.insert((row.run_id, scope, ordinal));
            }
            if !blocks.is_empty() {
                summaries.thinking.insert(id, blocks.len() as u64);
            }
        }
        Ok(summaries)
    }

    /// 内容长度只查元数据，列表摘要不读取正文。
    async fn content_lengths(
        &mut self,
        content_ids: &[i64],
    ) -> anyhow::Result<std::collections::HashMap<i64, i64>> {
        match self {
            Self::Sqlite(conn) => crate::content_store::sqlite::lengths(conn, content_ids).await,
            Self::Postgres(conn) => {
                crate::content_store::postgres::lengths(conn, content_ids).await
            }
        }
    }

    /// 按 Interaction 所属 Principal 的 scope 读取正文；Interaction 不存在时没有正文。
    pub(super) async fn read_interaction_bodies(
        &mut self,
        interaction_id: &str,
        content_ids: &[i64],
    ) -> anyhow::Result<crate::content_store::Bodies> {
        let sql = "SELECT principal FROM interaction_observations WHERE id=$1";
        match self {
            Self::Sqlite(conn) => {
                let principal: Option<String> = sqlx::query_scalar(sql)
                    .bind(interaction_id)
                    .fetch_optional(&mut **conn)
                    .await?;
                match principal {
                    Some(principal) => {
                        super::content_refs::read_scoped_sqlite(conn, &principal, content_ids).await
                    }
                    None => Ok(crate::content_store::Bodies::from_rows(Vec::new())),
                }
            }
            Self::Postgres(conn) => {
                // 与批量脱敏一致：无主体时不读正文，跨日有不同主体时由标量子查询拒绝歧义。
                let principal: Option<String> = sqlx::query_scalar(
                    "SELECT (SELECT DISTINCT principal FROM observation_member_index WHERE id=$1)",
                )
                .bind(interaction_id)
                .fetch_one(&mut **conn)
                .await?;
                match principal {
                    Some(principal) => {
                        super::content_refs::read_scoped_postgres(conn, &principal, content_ids)
                            .await
                    }
                    None => Ok(crate::content_store::Bodies::from_rows(Vec::new())),
                }
            }
        }
    }

    /// 按事件 sequence 批量读取有序引用；调用方保证 content id 只来自可见 Interaction。
    async fn event_refs(
        &mut self,
        sequences: &[i64],
        days: &[NaiveDate],
    ) -> anyhow::Result<std::collections::HashMap<i64, Vec<i64>>> {
        let mut refs: std::collections::HashMap<i64, Vec<i64>> = std::collections::HashMap::new();
        if sequences.is_empty() {
            return Ok(refs);
        }
        for chunk in sequences.chunks(IN_LIST_BATCH) {
            let rows: Vec<(i64, i64)> = match self {
                Self::Sqlite(conn) => {
                    let mut query = QueryBuilder::<sqlx::Sqlite>::new(
                        "SELECT sequence,content_id FROM observation_event_contents WHERE tool_id IS NULL AND sequence IN (",
                    );
                    let mut separated = query.separated(",");
                    for sequence in chunk {
                        separated.push_bind(*sequence);
                    }
                    separated.push_unseparated(") ORDER BY sequence,ordinal");
                    query.build_query_as().fetch_all(&mut **conn).await?
                }
                Self::Postgres(conn) => {
                    // 仅裁剪查询禁用计划复用，不改变外层快照事务的计划策略。
                    let query = if days.is_empty() {
                        sqlx::query_as("SELECT sequence,content_id FROM observation_events e CROSS JOIN LATERAL unnest(e.content_ids,e.tool_ids) WITH ORDINALITY t(content_id,child_tool,ordinal) WHERE child_tool IS NULL AND sequence=ANY($1::bigint[]) ORDER BY sequence,ordinal").bind(chunk)
                    } else {
                        sqlx::query_as("SELECT sequence,content_id FROM observation_events e CROSS JOIN LATERAL unnest(e.content_ids,e.tool_ids) WITH ORDINALITY t(content_id,child_tool,ordinal) WHERE child_tool IS NULL AND partition_day=ANY($1::date[]) AND sequence=ANY($2::bigint[]) ORDER BY sequence,ordinal")
                            .persistent(false).bind(days).bind(chunk)
                    };
                    query.fetch_all(&mut **conn).await?
                }
            };
            for (sequence, content_id) in rows {
                refs.entry(sequence).or_default().push(content_id);
            }
        }
        Ok(refs)
    }

    /// 完整登录文本：Interaction 根 Run（`root_run_id`）的最新 `user_input_recorded` 引用按 `\n` 连接。
    /// 子 Interaction 的根 Run 仍带指向父 Interaction 的 `parent_run_id`，不能以其为空判定根。
    async fn input_text(
        &mut self,
        interaction_id: &str,
        through: i64,
        days: &[NaiveDate],
    ) -> anyhow::Result<String> {
        let event: Option<(i64, Option<NaiveDate>)> = match self {
            Self::Sqlite(conn) => sqlx::query_scalar::<_, Option<i64>>(
                "SELECT MAX(e.sequence) FROM observation_events e JOIN interaction_observations i ON i.id=e.interaction_id AND i.root_run_id=e.run_id WHERE e.interaction_id=? AND e.kind='user_input_recorded' AND e.sequence<=?",
            )
            .bind(interaction_id)
            .bind(through)
            .fetch_one(&mut **conn)
            .await?.map(|s| (s, None)),
            Self::Postgres(conn) => sqlx::query_as(
                "SELECT e.sequence,e.partition_day FROM observation_events e JOIN interaction_observations i ON i.partition_day=e.partition_day AND i.id=e.interaction_id AND i.root_run_id=e.run_id WHERE e.interaction_id=$1 AND e.kind='user_input_recorded' AND e.sequence<=$2 AND e.partition_day=ANY($3) AND i.partition_day=ANY($3) ORDER BY e.sequence DESC LIMIT 1",
            )
            .bind(interaction_id)
            .bind(through)
            .bind(days)
            .persistent(false)
            .fetch_optional(&mut **conn)
            .await?,
        };
        let Some((sequence, day)) = event else {
            return Ok(String::new());
        };
        let refs = self.event_refs(&[sequence], day.as_slice()).await?;
        let Some(refs) = refs.get(&sequence) else {
            return Ok(String::new());
        };
        let contents = self.read_interaction_bodies(interaction_id, refs).await?;
        Ok(contents
            .require(refs.iter().copied())?
            .into_iter()
            .map(|body| body.text())
            .collect::<anyhow::Result<Vec<_>>>()?
            .join("\n"))
    }

    /// 完整可见输出：按 sequence 顺序展开正文，模型轮次之间以空行分隔。
    async fn visible_output_text(
        &mut self,
        interaction_id: &str,
        through: i64,
        member_days: &[NaiveDate],
    ) -> anyhow::Result<String> {
        let blocks = self
            .visible_blocks(interaction_id, through, false, member_days)
            .await?;
        if blocks.is_empty() {
            return Ok(String::new());
        }
        let sequences: Vec<i64> = blocks.iter().map(|block| block.sequence).collect();
        let days: HashSet<_> = blocks.iter().filter_map(|block| block.day).collect();
        let refs = self
            .event_refs(&sequences, &days.into_iter().collect::<Vec<_>>())
            .await?;
        let content_ids: Vec<i64> = refs.values().flatten().copied().collect();
        let contents = self
            .read_interaction_bodies(interaction_id, &content_ids)
            .await?;
        let turns = self
            .model_turn_start_sequences(interaction_id, through, member_days)
            .await?;
        let mut output = String::new();
        let mut current_turn: Option<i64> = None;
        for block in blocks {
            let bodies =
                contents.require(refs.get(&block.sequence).into_iter().flatten().copied())?;
            let text = super::blocks::fill(
                block.envelope.as_ref(),
                &bodies,
                super::blocks::BlockChannel::Visible,
            )?
            .text;
            if text.is_empty() {
                continue;
            }
            let turn = turns
                .get(&block.run_id)
                .and_then(|starts| {
                    starts
                        .iter()
                        .rev()
                        .find(|start| **start < block.sequence)
                        .copied()
                })
                .unwrap_or(0);
            if let Some(previous) = current_turn
                && previous != turn
                && !output.ends_with(super::store::TURN_SEPARATOR)
            {
                output.push_str(super::store::TURN_SEPARATOR);
            }
            output.push_str(&text);
            current_turn = Some(turn);
        }
        Ok(output)
    }

    async fn visible_blocks(
        &mut self,
        interaction_id: &str,
        through: i64,
        latest_only: bool,
        days: &[NaiveDate],
    ) -> anyhow::Result<Vec<VisibleBlockRow>> {
        let (day, predicate) = match self {
            Self::Sqlite(_) => ("NULL", ""),
            Self::Postgres(_) => ("partition_day", "AND partition_day=ANY($3)"),
        };
        let order = if latest_only { "DESC LIMIT 1" } else { "ASC" };
        let sql = sqlx::AssertSqlSafe(format!(
            "SELECT sequence,run_id,envelope,{day} FROM observation_events WHERE interaction_id=$1 AND kind='client_visible_content' AND item_ordinal IS NOT NULL AND sequence<=$2 {predicate} ORDER BY sequence {order}"
        ));
        type Block = (i64, String, Option<Vec<u8>>, Option<NaiveDate>);
        let rows: Vec<Block> = match self {
            Self::Sqlite(conn) => {
                sqlx::query_as(sql)
                    .bind(interaction_id)
                    .bind(through)
                    .fetch_all(&mut **conn)
                    .await?
            }
            Self::Postgres(conn) => {
                sqlx::query_as(sql)
                    .bind(interaction_id)
                    .bind(through)
                    .bind(days)
                    .persistent(false)
                    .fetch_all(&mut **conn)
                    .await?
            }
        };
        rows.into_iter()
            .map(|(sequence, run_id, envelope, day)| {
                Ok(VisibleBlockRow {
                    day,
                    sequence,
                    run_id,
                    envelope: envelope
                        .map(|bytes| -> anyhow::Result<Value> {
                            Ok(serde_json::from_slice(&crate::storage_codec::decode(
                                &bytes,
                            )?)?)
                        })
                        .transpose()?,
                })
            })
            .collect()
    }

    /// 每个 Run 的 `model_turn_started` 序列；块按最近的轮次起点归组。
    async fn model_turn_start_sequences(
        &mut self,
        interaction_id: &str,
        through: i64,
        days: &[NaiveDate],
    ) -> anyhow::Result<std::collections::HashMap<String, Vec<i64>>> {
        let rows: Vec<(Option<String>, i64)> = match self {
            Self::Sqlite(conn) => sqlx::query_as(
                "SELECT run_id,sequence FROM observation_events WHERE interaction_id=? AND kind='model_turn_started' AND sequence<=? ORDER BY sequence",
            )
            .bind(interaction_id)
            .bind(through)
            .fetch_all(&mut **conn)
            .await?,
            Self::Postgres(conn) => sqlx::query_as(
                "SELECT run_id,sequence FROM observation_events WHERE interaction_id=$1 AND partition_day=ANY($3) AND kind='model_turn_started' AND sequence<=$2 ORDER BY sequence",
            )
            .bind(interaction_id)
            .bind(through)
            .bind(days)
            .persistent(false)
            .fetch_all(&mut **conn)
            .await?,
        };
        let mut starts: std::collections::HashMap<String, Vec<i64>> =
            std::collections::HashMap::new();
        for (run_id, sequence) in rows {
            if let Some(run_id) = run_id {
                starts.entry(run_id).or_default().push(sequence);
            }
        }
        Ok(starts)
    }
}

impl ObservationStore {
    /// 最新可见块展开后的正文；供 Bundle 摘要的 `latest_output_text` 使用。
    pub(super) async fn latest_visible_block_text(
        &self,
        interaction_id: &str,
        through: i64,
    ) -> anyhow::Result<String> {
        let mut reader = self.reader().await?;
        let days = reader.interaction_days(interaction_id).await?;
        let blocks = reader
            .visible_blocks(interaction_id, through, true, &days)
            .await?;
        let Some(block) = blocks.last() else {
            return Ok(String::new());
        };
        let refs = reader
            .event_refs(&[block.sequence], block.day.as_slice())
            .await?;
        let content_ids = refs
            .get(&block.sequence)
            .map(Vec::as_slice)
            .unwrap_or_default();
        let contents = reader
            .read_interaction_bodies(interaction_id, content_ids)
            .await?;
        let bodies = contents.require(content_ids.iter().copied())?;
        Ok(super::blocks::fill(
            block.envelope.as_ref(),
            &bodies,
            super::blocks::BlockChannel::Visible,
        )?
        .text)
    }

    /// 内容端点：只返回被 Observation 引用、属于可见 Interaction 的正文；
    /// 正文经共享内容存储读取并校验长度与摘要。
    pub(super) async fn observation_contents(
        &self,
        ids: &[i64],
        interactions: &[String],
        project_id: Option<&str>,
    ) -> anyhow::Result<Vec<VisibleContent>> {
        // 引用、授权归属和正文共用一份快照，避免两次查询间删除或复用 ID。
        type Row = (
            i64,
            Vec<u8>,
            i64,
            i64,
            Vec<u8>,
            sqlx::types::Json<Vec<String>>,
        );
        let bodies: Vec<Row> = match self {
            Self::Sqlite(pool, _) => sqlx::query_as("WITH owners AS (
                SELECT r.content_id,json_group_array(DISTINCT i.id) AS ids
                FROM observation_event_contents r JOIN observation_events e ON e.sequence=r.sequence
                JOIN interaction_observations i ON i.id=e.interaction_id
                WHERE r.content_id IN (SELECT value FROM json_each(?1))
                AND i.id IN (SELECT value FROM json_each(?2)) AND (?3 IS NULL OR i.project_id=?3)
                GROUP BY r.content_id)
                SELECT c.id,c.digest,c.format,c.raw_len,c.body,o.ids FROM owners o JOIN contents c ON c.id=o.content_id")
                .bind(serde_json::to_string(ids)?).bind(serde_json::to_string(interactions)?).bind(project_id).fetch_all(pool).await?,
            Self::Postgres(pool, _) => sqlx::query_as("WITH allowed AS MATERIALIZED (
                SELECT partition_day,id FROM observation_member_index WHERE id=ANY($2::text[])
                AND ($3::text IS NULL OR project_id=$3)), owners AS (
                SELECT cid,json_agg(DISTINCT a.id) AS ids FROM allowed a CROSS JOIN LATERAL (
                    SELECT content_ids FROM observation_events WHERE partition_day=a.partition_day
                    AND interaction_id=a.id AND content_ids IS NOT NULL OFFSET 0
                ) e CROSS JOIN LATERAL unnest(e.content_ids) cid WHERE cid=ANY($1::bigint[]) GROUP BY cid)
                SELECT c.id,c.digest,c.format::bigint,c.raw_len,c.body,o.ids FROM owners o JOIN contents c ON c.id=o.cid")
                .persistent(false).bind(ids).bind(interactions).bind(project_id).fetch_all(pool).await?,
        };
        let mut by_id = std::collections::HashMap::with_capacity(bodies.len());
        for (id, digest, format, len, encoded, owners) in bodies {
            let body = crate::content_store::decode_body((id, digest, format, len, encoded))?;
            let content = ObservationContent {
                content_id: body.id,
                format: body.format.into(),
                raw_len: i64::try_from(body.bytes.len())?,
                body: body.value()?,
            };
            by_id.insert(
                body.id,
                VisibleContent {
                    owners: owners.0,
                    content,
                    digest: body.digest,
                },
            );
        }
        let mut seen = HashSet::new();
        Ok(ids
            .iter()
            .filter(|id| seen.insert(**id))
            .filter_map(|id| by_id.remove(id))
            .collect())
    }
}

struct VisibleBlockRow {
    day: Option<NaiveDate>,
    sequence: i64,
    run_id: String,
    envelope: Option<Value>,
}

fn summary(
    r: InteractionRow,
    matched: bool,
    input: ContentSummary,
    output: ContentSummary,
    tool_call_count: u64,
    thinking_count: u64,
) -> InteractionSummary {
    let parent_link_kind = r.parent_interaction_id.as_ref().map(|_| {
        if r.root_grouping_reason.as_deref() == Some("retained_tail_linked") {
            ParentLinkKind::Inferred
        } else {
            ParentLinkKind::Confirmed
        }
    });
    InteractionSummary {
        context_events: Vec::new(),
        usage_source: if r.cli_user_id.is_some() {
            Some("cli".into())
        } else if r.key_owner.is_some() {
            Some("personal_key".into())
        } else {
            r.api_key_id.map(|_| "shared_key".into())
        },
        owner_user_id: r.cli_user_id.or(r.key_owner),
        id: r.id,
        root_id: r.root_id,
        parent_interaction_id: r.parent_interaction_id,
        parent_link_kind,
        generation_root_id: r.generation_root_id,
        first_route_id: r.first_route_id,
        first_model_display_name: r.first_model_display_name,
        project_id: r.project_id,
        project_name: r.project_name,
        status: r.status,
        started_at: r.started_at,
        last_active_at: r.last_active_at,
        input,
        output,
        failed_request: r.failed_request != 0,
        client_output_delivered: r.client_output_delivered != 0,
        tool_call_count,
        thinking_count,
        usage: ConfirmedUsage {
            input_tokens: r.input_tokens,
            output_tokens: r.output_tokens,
            cache_read_tokens: r.cache_read_tokens,
            cache_write_tokens: r.cache_write_tokens,
            reasoning_tokens: r.reasoning_tokens,
            image_count: None,
            input_characters: None,
            audio_duration_ms: None,
            coverage: Some(r.coverage),
        },
        debug_status: r.debug_status,
        observation_gap: r.observation_gap,
        matched,
        last_event_sequence: r.last_event_sequence,
    }
}
fn rejection_summary(r: RejectionRow) -> RejectionSummary {
    RejectionSummary {
        id: r.id,
        occurred_at: r.occurred_at,
        method: r.method,
        path: r.path,
        ingress_protocol: r.ingress_protocol,
        stage: r.stage,
        code: r.code,
        status_code: u16::try_from(r.status_code).unwrap_or(500),
        project_id: r.project_id,
        project_name: r.project_name,
        debug_enabled: r.debug_enabled,
        debug_status: r.debug_status,
    }
}
fn decode_event_attrs(attrs: Option<&[u8]>) -> anyhow::Result<Value> {
    Ok(match attrs {
        Some(attrs) => serde_json::from_slice(&crate::storage_codec::decode(attrs)?)?,
        None => Value::Object(serde_json::Map::new()),
    })
}

fn content_body(content: Option<&Value>) -> CredentialDiscoveryBody {
    match content {
        Some(value) if !value.is_null() => CredentialDiscoveryBody::Retained(value.clone()),
        _ => CredentialDiscoveryBody::NotRetained,
    }
}

pub(super) fn map_sqlite_events(
    rows: Vec<sqlx::sqlite::SqliteRow>,
) -> anyhow::Result<Vec<ObservationEvent>> {
    rows.into_iter()
        .map(|r| {
            super::store::observation_event_from_row(
                r.try_get(0)?,
                r.try_get(1)?,
                r.try_get(2)?,
                r.try_get(3)?,
                r.try_get(4)?,
                r.try_get(5)?,
                r.try_get(6)?,
            )
        })
        .collect()
}

pub(super) fn map_postgres_events(
    rows: Vec<sqlx::postgres::PgRow>,
) -> anyhow::Result<Vec<ObservationEvent>> {
    rows.into_iter()
        .map(|r| {
            super::store::observation_event_from_row(
                r.try_get(0)?,
                r.try_get::<chrono::DateTime<chrono::Utc>, _>(1)?
                    .timestamp_millis(),
                r.try_get(2)?,
                r.try_get(3)?,
                r.try_get(4)?,
                r.try_get(5)?,
                r.try_get(6)?,
            )
        })
        .collect()
}
#[cfg(test)]
mod tests {
    use super::*;
    use crate::interaction_observation::store::Admission;

    tokio::task_local! { pub(super) static RECOVER_AFTER_RUNS: (); }

    async fn detail_during_recovery(store: &ObservationStore) -> anyhow::Result<()> {
        let id = "restart";
        admit_chain_node(store, id, id, None, chrono::Utc::now().timestamp_millis()).await?;
        // 在 Run 行读完后由另一连接提交恢复，避免依赖调度时机。
        let before = RECOVER_AFTER_RUNS
            .scope((), store.get_interaction(id, ForestQuery::default()))
            .await?
            .unwrap();
        let after = store
            .get_interaction(id, ForestQuery::default())
            .await?
            .unwrap();
        for (detail, status) in [(&before, "running"), (&after, "interrupted")] {
            assert_eq!(detail.interaction.status, status);
            let run = &detail.runs[0];
            assert_eq!(run.status, status);
            assert_eq!(
                run.events
                    .iter()
                    .any(|e| e.kind == "run_state_changed" && e.payload["status"] == "interrupted"),
                status == "interrupted"
            );
        }
        assert!(before.snapshot_sequence < after.snapshot_sequence);
        Ok(())
    }

    #[tokio::test]
    #[ignore = "requires STRAVIA_TEST_POSTGRES_URL pointing to an isolated test database"]
    async fn postgres_event_refs_and_tail_follow_owner_days() -> anyhow::Result<()> {
        use crate::interaction_observation::store::TailSource;
        let url = std::env::var("STRAVIA_TEST_POSTGRES_URL")?;
        let (db, pool) = crate::test_db::pg18_fixture(&url, 0, 1).await?;
        let store = ObservationStore::Postgres(
            pool.clone(),
            crate::flight_recorder::FlightRecorderEngine::degraded(),
        );
        let now = chrono::Utc::now().timestamp_millis();
        let result: anyhow::Result<()> = async {
            for (id, admitted, expiry) in [("old", 0, now + 2), ("recent", now, now + 1)] {
                admit_chain_node(&store, id, id, None, admitted).await?;
                // 两次输入发生在同一天，但引用和尾部候选跟随各自的归属日。
                let seq = store
                    .persist_user_input(id, id, &[id.into(), "second".into()], now)
                    .await?
                    .expect("admitted run")
                    .sequence;
                let mut reader = store.reader().await?;
                let days = reader.interaction_days(id).await?;
                assert_eq!(days, [chrono::DateTime::from_timestamp_millis(admitted).unwrap().date_naive()]);
                assert_eq!(reader.input_text(id, seq, &days).await?, format!("{id}\nsecond"));
                assert_eq!(reader.event_refs(&[seq], &[]).await?[&seq].len(), 2);
                drop(reader);
                let detail = store.get_interaction(id, ForestQuery::default()).await?.expect("active interaction");
                assert_eq!(detail.input_text, format!("{id}\nsecond"));
                let page = store.get_interaction_events(id, InteractionEventsQuery::default()).await?.expect("timeline");
                for runs in [&detail.runs, &page.runs] {
                    let event = runs.iter().flat_map(|run| &run.events).find(|event| event.sequence == seq).expect("input event");
                    assert_eq!(event.payload["text"], format!("{id}\nsecond"));
                }
                store
                    .persist_client_completion(
                        id,
                        id,
                        now,
                        false,
                        Some(TailSource {
                            principal: "owner",
                            last_unit_hash: "same",
                            pending_tool_ids: &[],
                            delivered_markers: &[],
                            expires_at: expiry,
                        }),
                    )
                    .await?;
            }
            let (mut snapshot, _) = store.begin_snapshot().await?;
            let member_days = [chrono::DateTime::UNIX_EPOCH.date_naive(), chrono::DateTime::from_timestamp_millis(now).unwrap().date_naive()];
            let summaries = snapshot.content_summaries(&["old".into(), "recent".into()], &member_days).await?;
            let InteractionReader::Postgres(tx) = &mut snapshot else { unreachable!() };
            let mode: String = sqlx::query_scalar("SELECT current_setting('plan_cache_mode')")
                .fetch_one(&mut **tx).await?;
            assert_eq!(mode, "auto");
            snapshot.commit().await?;
            assert_eq!(summaries.input("old").raw_len, 9);
            assert_eq!(summaries.input("recent").raw_len, 12);
            let rows = store
                .tail_sources_by_hashes("owner", None, "other", &["same".into()], now)
                .await?;
            assert_eq!(
                rows.iter().map(|r| r.0.as_str()).collect::<Vec<_>>(),
                ["old", "recent"]
            );
            // 复合主键允许另一日有同名 Interaction，不得借用它的项目归属。
            sqlx::query("INSERT INTO interaction_observations
                (partition_day,id,principal,project_id,root_id,root_run_id,first_route_id,status,started_at,last_active_at)
                SELECT partition_day,'old',principal,'other',root_id,root_run_id,first_route_id,status,started_at,last_active_at
                FROM interaction_observations WHERE id='recent'")
                .execute(&pool).await?;
            assert!(store.tail_sources_by_hashes("owner",Some("other"),"excluded",&["same".into()],now).await?.is_empty());
            assert_eq!(store.interaction_principals(&["old".into()]).await?["old"], "owner");
            sqlx::query("UPDATE interaction_observations SET principal='other-owner' WHERE id='old' AND project_id='other'")
                .execute(&pool).await?;
            assert!(store.interaction_principals(&["old".into()]).await.unwrap_err().to_string().contains("ambiguous"));
            let (mut snapshot, _) = store.begin_snapshot().await?;
            assert!(snapshot.read_interaction_bodies("old", &[]).await.is_err());
            drop(snapshot);
            sqlx::query("UPDATE interaction_observations SET status='completed', last_active_at='epoch' WHERE id='old' AND project_id IS NULL")
                .execute(&pool).await?;
            store.purge_expired_batch(1).await?;
            let remaining = store.tail_sources_by_hashes("owner",None,"other",&["same".into()],now).await?;
            assert_eq!(remaining.len(), 1);
            assert_eq!(remaining[0].0, "recent");
            sqlx::query("UPDATE interaction_observations SET status='completed' WHERE id='recent'")
                .execute(&pool).await?;
            store.purge_clear_rows().await?;
            assert!(store.tail_sources_by_hashes("owner",None,"other",&["same".into()],now).await?.is_empty());
            Ok(())
        }
        .await;
        pool.close().await;
        db.cleanup().await?;
        result
    }

    #[tokio::test]
    async fn sqlite_detail_during_recovery() -> anyhow::Result<()> {
        let directory = tempfile::tempdir()?;
        let pool = crate::test_db::migrated_sqlite_file_pool(directory.path()).await?;
        detail_during_recovery(&ObservationStore::Sqlite(
            pool,
            crate::flight_recorder::FlightRecorderEngine::degraded(),
        ))
        .await
    }

    #[tokio::test]
    #[ignore = "requires private PostgreSQL 18 cluster"]
    async fn pg18_detail_during_recovery() -> anyhow::Result<()> {
        let (_cluster, db) = crate::test_db::pg18().await?;
        let pool = sqlx::PgPool::from_native(db.pool().primary().clone());
        let result = detail_during_recovery(&ObservationStore::Postgres(
            pool,
            crate::flight_recorder::FlightRecorderEngine::degraded(),
        ))
        .await;
        db.cleanup().await?;
        result
    }

    #[tokio::test]
    async fn client_errors_page_equal_start_times_across_record_kinds() -> anyhow::Result<()> {
        use crate::interaction_observation::store::{Admission, Rejection};

        let pool = crate::test_db::migrated_sqlite_pool_unleased().await?;
        let store = ObservationStore::Sqlite(
            pool,
            crate::flight_recorder::FlightRecorderEngine::degraded(),
        );
        let at = chrono::Utc::now().timestamp_millis();
        let metadata = crate::interaction_observation::RequestMetadata::default();
        // HTTP 到达时间由真实时钟决定；仅在存储边界固定同毫秒，验证跨来源的平局顺序。
        for id in ["b", "a"] {
            let start = RunStart {
                id: id.into(),
                principal: "owner".into(),
                api_key_id: None,
                api_key_name: None,
                route_id: "route".into(),
                model_display_name: None,
                ingress_protocol: "openai".into(),
            };
            store
                .admit(Admission {
                    start: &start,
                    metadata: None,
                    interaction_id: id,
                    generation_root_id: None,
                    generation_parent_id: None,
                    has_new_user: true,
                    ingress_received_at: at,
                    parent_run_id: None,
                    parent_interaction_id: None,
                    debug_enabled: false,
                    inferred_retry: false,
                    grouping_reason: "new_root",
                    diagnostic_source_run_id: None,
                    interrupt_parent: false,
                    follow_ups: &[],
                    now: at,
                })
                .await?;
            store
                .finish_run(
                    id,
                    id,
                    &RunOutcome {
                        status: "failed".into(),
                        terminal_reason: Some("historical_failure".into()),
                        delivery: None,
                        client_output_committed: false,
                        delivery_completed_at: None,
                        generation_node_id: None,
                        generation_root_id: None,
                    },
                    at + 20,
                    false,
                )
                .await?;
            store
                .reject(Rejection {
                    ingress: &IngressStart {
                        id: id.into(),
                        method: "POST".into(),
                        path: "/v1/responses".into(),
                        protocol: "openai".into(),
                    },
                    outcome: &RejectedOutcome {
                        stage: "decode".into(),
                        code: "invalid_request".into(),
                        status_code: 400,
                        failure: None,
                    },
                    metadata: &metadata,
                    debug_enabled: false,
                    occurred_at: at,
                    started_at: at,
                    duration_ms: 0,
                })
                .await?;
        }
        let mut cursor = None;
        let mut seen = Vec::new();
        loop {
            let page = store
                .client_errors(ClientErrorQuery {
                    start_at: Some(at),
                    end_at: Some(at + 1),
                    cursor,
                    limit: Some(1),
                    ..Default::default()
                })
                .await?;
            assert_eq!(page.total, 4);
            let row = page
                .items
                .into_iter()
                .next()
                .expect("remaining failed request");
            if row.kind == "run" {
                assert_eq!(row.duration_ms, Some(20));
                assert_eq!(row.error.source, None);
                assert_eq!(row.error.message, None);
                assert!(row.observation_gap);
            }
            seen.push((row.kind, row.id));
            cursor = page.next_cursor;
            if cursor.is_none() {
                break;
            }
            assert!(seen.len() < 4);
        }
        assert_eq!(
            seen,
            [
                ("rejection", "a"),
                ("rejection", "b"),
                ("run", "a"),
                ("run", "b")
            ]
            .map(|(kind, id)| (kind.to_owned(), id.to_owned())),
        );
        Ok(())
    }

    #[tokio::test]
    async fn client_errors_live_window_ignores_upper_bound_clock_skew() -> anyhow::Result<()> {
        use crate::interaction_observation::store::Rejection;

        let pool = crate::test_db::migrated_sqlite_pool_unleased().await?;
        let store = ObservationStore::Sqlite(
            pool,
            crate::flight_recorder::FlightRecorderEngine::degraded(),
        );
        let at = 1_000i64;
        let metadata = crate::interaction_observation::RequestMetadata::default();
        store
            .reject(Rejection {
                ingress: &IngressStart {
                    id: "skewed-rejection".into(),
                    method: "POST".into(),
                    path: "/v1/responses".into(),
                    protocol: "openai".into(),
                },
                outcome: &RejectedOutcome {
                    stage: "decode".into(),
                    code: "model_not_found".into(),
                    status_code: 404,
                    failure: None,
                },
                metadata: &metadata,
                debug_enabled: false,
                occurred_at: at,
                started_at: at,
                duration_ms: 0,
            })
            .await?;

        // 严格上界（历史窗口）排除 started_at >= end_at 的记录；live_window 放开上界以免疫时钟偏差。
        let historical = store
            .client_errors(ClientErrorQuery {
                start_at: Some(at - 100),
                end_at: Some(at),
                live_window: false,
                ..Default::default()
            })
            .await?;
        assert_eq!(historical.total, 0);
        assert!(historical.items.is_empty());

        let live = store
            .client_errors(ClientErrorQuery {
                start_at: Some(at - 100),
                end_at: Some(at - 10),
                live_window: true,
                ..Default::default()
            })
            .await?;
        assert_eq!(live.total, 1);
        assert_eq!(live.items[0].id, "skewed-rejection");
        Ok(())
    }

    #[tokio::test]
    async fn interaction_summary_flags_failed_request_and_client_delivery() -> anyhow::Result<()> {
        use crate::interaction_observation::store::Admission;

        let pool = crate::test_db::migrated_sqlite_pool_unleased().await?;
        let store = ObservationStore::Sqlite(
            pool.clone(),
            crate::flight_recorder::FlightRecorderEngine::degraded(),
        );
        let at = 1_000i64;
        for (id, status, reason, committed) in [
            (
                "failed-empty",
                "failed",
                Some("protocol_lossy_rejected"),
                false,
            ),
            (
                "failed-delivered",
                "failed",
                Some("protocol_lossy_rejected"),
                true,
            ),
            ("user-stopped", "user_interrupted", None, false),
            ("failed-cancel-reason", "failed", Some("cancelled"), false),
        ] {
            let start = RunStart {
                id: id.into(),
                principal: "owner".into(),
                api_key_id: None,
                api_key_name: None,
                route_id: "route".into(),
                model_display_name: None,
                ingress_protocol: "openai".into(),
            };
            store
                .admit(Admission {
                    start: &start,
                    metadata: None,
                    interaction_id: id,
                    generation_root_id: None,
                    generation_parent_id: None,
                    has_new_user: true,
                    ingress_received_at: at,
                    parent_run_id: None,
                    parent_interaction_id: None,
                    debug_enabled: false,
                    inferred_retry: false,
                    grouping_reason: "new_root",
                    diagnostic_source_run_id: None,
                    interrupt_parent: false,
                    follow_ups: &[],
                    now: at,
                })
                .await?;
            if committed {
                sqlx::query(
                    "UPDATE inference_run_observations SET client_output_committed=1 WHERE id=?",
                )
                .bind(id)
                .execute(&pool)
                .await?;
            }
            store
                .finish_run(
                    id,
                    id,
                    &RunOutcome {
                        status: status.into(),
                        terminal_reason: reason.map(str::to_owned),
                        delivery: None,
                        client_output_committed: committed,
                        delivery_completed_at: None,
                        generation_node_id: None,
                        generation_root_id: None,
                    },
                    at + 10,
                    false,
                )
                .await?;
        }
        for (id, failed_request, delivered) in [
            ("failed-empty", true, false),
            ("failed-delivered", true, true),
            ("user-stopped", false, false),
            ("failed-cancel-reason", false, false),
        ] {
            let snapshot = store
                .get_interaction_summary(id, ForestQuery::default())
                .await?
                .unwrap_or_else(|| panic!("summary for {id}"));
            assert_eq!(snapshot.interaction.failed_request, failed_request, "{id}");
            assert_eq!(
                snapshot.interaction.client_output_delivered, delivered,
                "{id}"
            );
        }
        Ok(())
    }

    #[tokio::test]
    async fn interaction_summary_counts_deduped_tool_calls_and_thinking_blocks()
    -> anyhow::Result<()> {
        use crate::interaction_observation::store::Admission;

        let pool = crate::test_db::migrated_sqlite_pool_unleased().await?;
        let store = ObservationStore::Sqlite(
            pool.clone(),
            crate::flight_recorder::FlightRecorderEngine::degraded(),
        );
        let at = 2_000i64;
        for (id, run_id) in [("i-mixed", "r-mixed"), ("i-empty", "r-empty")] {
            let start = RunStart {
                id: run_id.into(),
                principal: "owner".into(),
                api_key_id: None,
                api_key_name: None,
                route_id: "route".into(),
                model_display_name: None,
                ingress_protocol: "openai".into(),
            };
            store
                .admit(Admission {
                    start: &start,
                    metadata: None,
                    interaction_id: id,
                    generation_root_id: None,
                    generation_parent_id: None,
                    has_new_user: true,
                    ingress_received_at: at,
                    parent_run_id: None,
                    parent_interaction_id: None,
                    debug_enabled: false,
                    inferred_retry: false,
                    grouping_reason: "new_root",
                    diagnostic_source_run_id: None,
                    interrupt_parent: false,
                    follow_ups: &[],
                    now: at,
                })
                .await?;
        }

        // 1) 工具调用 + 思考块 + 流式 delta + 平台工具结束 + 空思考块 + 重复记录去重
        store
            .persist_ordered_run_events(
                "i-mixed",
                "r-mixed",
                &[
                    (
                        RunEvent::ModelThinkingDelta {
                            item_ordinal: 0,
                            part_index: Default::default(),
                            model_turn_id: "turn-1".into(),
                            attempt_id: "attempt-1".into(),
                            text: "delta-1".into(),
                        },
                        None,
                        at + 1,
                    ),
                    (
                        RunEvent::ModelThinking {
                            model_turn_id: "turn-1".into(),
                            attempt_id: "attempt-1".into(),
                            text: "first reasoning".into(),
                            parts: vec![],
                            block_id: "attempt-1:item:0".into(),
                            item: serde_json::Value::Null,
                            complete: true,
                        },
                        None,
                        at + 2,
                    ),
                    // 同一 (attempt_id, item_ordinal) 重复写入应去重为 1 个逻辑思考块
                    (
                        RunEvent::ModelThinking {
                            model_turn_id: "turn-1".into(),
                            attempt_id: "attempt-1".into(),
                            text: "first reasoning revised".into(),
                            parts: vec![],
                            block_id: "attempt-1:item:0".into(),
                            item: serde_json::Value::Null,
                            complete: true,
                        },
                        None,
                        at + 3,
                    ),
                    // 第二个独立思考块
                    (
                        RunEvent::ModelThinking {
                            model_turn_id: "turn-1".into(),
                            attempt_id: "attempt-1".into(),
                            text: "second reasoning".into(),
                            parts: vec![],
                            block_id: "attempt-1:item:1".into(),
                            item: serde_json::Value::Null,
                            complete: true,
                        },
                        None,
                        at + 4,
                    ),
                    // 空思考块（0 字节正文）不计入
                    (
                        RunEvent::ModelThinking {
                            model_turn_id: "turn-1".into(),
                            attempt_id: "attempt-1".into(),
                            text: String::new(),
                            parts: vec![],
                            block_id: "attempt-1:item:2".into(),
                            item: serde_json::Value::Null,
                            complete: true,
                        },
                        None,
                        at + 5,
                    ),
                    (
                        RunEvent::ClientToolHandoff {
                            tool_id: "call-1".into(),
                            name: "read_file".into(),
                            input: None,
                        },
                        None,
                        at + 6,
                    ),
                    // 同一 run 内相同 kind + tool_id 重复写入去重
                    (
                        RunEvent::ClientToolHandoff {
                            tool_id: "call-1".into(),
                            name: "read_file".into(),
                            input: None,
                        },
                        None,
                        at + 7,
                    ),
                    (
                        RunEvent::PlatformToolStarted {
                            model_turn_id: "turn-1".into(),
                            tool_id: "pt-1".into(),
                            name: "web_search".into(),
                            input: None,
                        },
                        None,
                        at + 8,
                    ),
                    // finished / result 不重复计入工具调用
                    (
                        RunEvent::PlatformToolFinished {
                            model_turn_id: "turn-1".into(),
                            tool_id: "pt-1".into(),
                            status: "completed".into(),
                            duration_ms: 5,
                            content: None,
                            diagnostics: None,
                        },
                        None,
                        at + 9,
                    ),
                    (
                        RunEvent::ClientToolHandoff {
                            tool_id: "call-2".into(),
                            name: "grep".into(),
                            input: None,
                        },
                        None,
                        at + 10,
                    ),
                    // 空 tool_id 与形如 `seq:<sequence>` 的真实 tool_id 不应发生去重碰撞
                    (
                        RunEvent::ClientToolHandoff {
                            tool_id: String::new(),
                            name: "anon_tool".into(),
                            input: None,
                        },
                        None,
                        at + 11,
                    ),
                ],
                &[],
            )
            .await?;

        // 取出刚插入的匿名工具调用 sequence，并再插入一条字面量 `tool_id = "seq:<sequence>"`，
        // 验证 `ToolKey::Id` 与 `ToolKey::Seq` 不会碰撞合并。
        let anon_seq: i64 = sqlx::query_scalar(
            "SELECT sequence FROM observation_events WHERE interaction_id = 'i-mixed' AND kind = 'client_tool_handoff' AND (tool_id IS NULL OR tool_id = '') ORDER BY sequence DESC LIMIT 1",
        )
        .fetch_one(&pool)
        .await?;
        store
            .persist_ordered_run_events(
                "i-mixed",
                "r-mixed",
                &[(
                    RunEvent::ClientToolHandoff {
                        tool_id: format!("seq:{anon_seq}"),
                        name: "literal_seq_tool".into(),
                        input: None,
                    },
                    None,
                    at + 12,
                )],
                &[],
            )
            .await?;

        // 2) 无工具也无思考的交互计数为 0
        let mixed = store
            .get_interaction_summary("i-mixed", ForestQuery::default())
            .await?
            .expect("i-mixed summary");
        assert_eq!(mixed.interaction.tool_call_count, 5);
        assert_eq!(mixed.interaction.thinking_count, 2);

        let empty = store
            .get_interaction_summary("i-empty", ForestQuery::default())
            .await?
            .expect("i-empty summary");
        assert_eq!(empty.interaction.tool_call_count, 0);
        assert_eq!(empty.interaction.thinking_count, 0);

        // forest 列表查询也返回一致计数（指定覆盖测试时间戳的时间窗）
        let forest = store
            .query_forest(ForestQuery {
                start_at: Some(at - 1_000),
                end_at: Some(at + 10_000),
                ..ForestQuery::default()
            })
            .await?;
        let by_id: std::collections::HashMap<String, &InteractionSummary> = forest
            .roots
            .iter()
            .flat_map(|root| root.interactions.iter())
            .map(|item| (item.id.clone(), item))
            .collect();
        assert_eq!(by_id["i-mixed"].tool_call_count, 5);
        assert_eq!(by_id["i-mixed"].thinking_count, 2);
        assert_eq!(by_id["i-empty"].tool_call_count, 0);
        assert_eq!(by_id["i-empty"].thinking_count, 0);

        // 验证 SQLite 查询计划：可见正文与活动计数两条批量查询分别命中对应部分索引，
        // 不退化为 `observation_events_interaction_idx`。
        let visible_plan_rows = sqlx::query(
            "EXPLAIN QUERY PLAN SELECT interaction_id,sequence FROM observation_events WHERE interaction_id IN ('i-mixed','i-empty') AND kind='client_visible_content' AND item_ordinal IS NOT NULL ORDER BY interaction_id,sequence",
        )
        .fetch_all(&pool)
        .await?;
        let visible_plan_joined = visible_plan_rows
            .iter()
            .map(|row| row.try_get::<String, _>("detail"))
            .collect::<Result<Vec<_>, _>>()?
            .join("\n");
        assert!(
            visible_plan_joined.contains("observation_events_visible_idx"),
            "visible query should use observation_events_visible_idx, got: {visible_plan_joined}"
        );
        assert!(
            !visible_plan_joined.contains("observation_events_interaction_idx"),
            "visible query must not fall back to observation_events_interaction_idx, got: {visible_plan_joined}"
        );

        let activity_plan_rows = sqlx::query(
            "EXPLAIN QUERY PLAN SELECT interaction_id,sequence,run_id,kind,tool_id,attempt_id,item_ordinal FROM observation_events WHERE interaction_id IN ('i-mixed','i-empty') AND kind IN ('client_tool_handoff','platform_tool_started','model_thinking') ORDER BY interaction_id,sequence",
        )
        .fetch_all(&pool)
        .await?;
        let activity_plan_joined = activity_plan_rows
            .iter()
            .map(|row| row.try_get::<String, _>("detail"))
            .collect::<Result<Vec<_>, _>>()?
            .join("\n");
        assert!(
            activity_plan_joined.contains("observation_events_activity_counts_idx"),
            "activity query should use observation_events_activity_counts_idx, got: {activity_plan_joined}"
        );
        assert!(
            !activity_plan_joined.contains("observation_events_interaction_idx"),
            "activity query must not fall back to observation_events_interaction_idx, got: {activity_plan_joined}"
        );
        Ok(())
    }

    async fn admit_chain_node(
        store: &ObservationStore,
        id: &str,
        root_id: &str,
        parent: Option<&str>,
        now: i64,
    ) -> anyhow::Result<()> {
        admit_chain_run(store, id, id, root_id, parent, now, false).await
    }

    async fn admit_chain_run(
        store: &ObservationStore,
        id: &str,
        run_id: &str,
        root_id: &str,
        parent: Option<&str>,
        now: i64,
        debug_enabled: bool,
    ) -> anyhow::Result<()> {
        admit_chain_run_profile(
            store,
            ChainRunProfile {
                id,
                run_id,
                root_id,
                parent,
                now,
                debug_enabled,
                api_key_name: None,
                route_id: "route",
                model_display_name: None,
            },
        )
        .await
    }

    struct ChainRunProfile<'a> {
        id: &'a str,
        run_id: &'a str,
        root_id: &'a str,
        parent: Option<&'a str>,
        now: i64,
        debug_enabled: bool,
        api_key_name: Option<&'a str>,
        route_id: &'a str,
        model_display_name: Option<&'a str>,
    }

    async fn admit_chain_run_profile(
        store: &ObservationStore,
        profile: ChainRunProfile<'_>,
    ) -> anyhow::Result<()> {
        let ChainRunProfile {
            id,
            run_id,
            root_id,
            parent,
            now,
            debug_enabled,
            api_key_name,
            route_id,
            model_display_name,
        } = profile;
        store
            .admit(Admission {
                metadata: None,
                start: &RunStart {
                    id: run_id.into(),
                    principal: "owner".into(),
                    api_key_id: None,
                    api_key_name: api_key_name.map(str::to_owned),
                    route_id: route_id.into(),
                    model_display_name: model_display_name.map(str::to_owned),
                    ingress_protocol: "responses".into(),
                },
                interaction_id: id,
                generation_root_id: (root_id != id).then_some(root_id),
                generation_parent_id: None,
                has_new_user: true,
                ingress_received_at: now,
                parent_run_id: parent,
                parent_interaction_id: parent,
                debug_enabled,
                inferred_retry: false,
                grouping_reason: if parent.is_some() {
                    "new_user"
                } else {
                    "new_root"
                },
                diagnostic_source_run_id: None,
                interrupt_parent: parent.is_some(),
                follow_ups: &[],
                now,
            })
            .await?;
        Ok(())
    }

    async fn confirm_displayed_tokens(
        store: &ObservationStore,
        id: &str,
        input: i64,
        output: i64,
        cache_read: i64,
        cache_write: i64,
        at: i64,
    ) -> anyhow::Result<()> {
        confirm_tokens_profile(
            store,
            TokenProfile {
                id,
                route_id: "route",
                model_display_name: None,
                provider_id: "provider",
                provider_name: "provider",
                input,
                output,
                cache_read,
                cache_write,
                at,
            },
        )
        .await
    }

    struct TokenProfile<'a> {
        id: &'a str,
        route_id: &'a str,
        model_display_name: Option<&'a str>,
        provider_id: &'a str,
        provider_name: &'a str,
        input: i64,
        output: i64,
        cache_read: i64,
        cache_write: i64,
        at: i64,
    }

    async fn confirm_tokens_profile(
        store: &ObservationStore,
        profile: TokenProfile<'_>,
    ) -> anyhow::Result<()> {
        let TokenProfile {
            id,
            route_id,
            model_display_name,
            provider_id,
            provider_name,
            input,
            output,
            cache_read,
            cache_write,
            at,
        } = profile;
        let turn_id = format!("{id}-turn");
        let attempt_id = format!("{id}-attempt");
        store
            .persist_run_event(
                id,
                id,
                &RunEvent::ModelTurnStarted {
                    retention_detached: false,
                    model_turn_id: turn_id.clone(),
                    route_id: route_id.into(),
                    route_purpose: None,
                    model_display_name: model_display_name.map(str::to_owned),
                    estimated_input_tokens: None,
                },
                at,
            )
            .await?;
        store
            .persist_run_event(
                id,
                id,
                &RunEvent::TargetAttemptStarted {
                    model_turn_id: turn_id.clone(),
                    attempt_id: attempt_id.clone(),
                    target_id: "target".into(),
                    backend_kind: crate::types::BackendKind::Provider,
                    provider_id: Some(provider_id.into()),
                    provider_name: Some(provider_name.into()),
                    worker_id: None,
                    worker_name: None,
                    engine_id: None,
                    route_purpose: None,
                    upstream_model: "model".into(),
                    protocol: "responses".into(),
                    upstream_url: "http://localhost".into(),
                    cost_basis: None,
                },
                at,
            )
            .await?;
        store
            .persist_run_event(
                id,
                id,
                &RunEvent::UsageConfirmed {
                    model_turn_id: turn_id,
                    attempt_id,
                    usage: ConfirmedUsage {
                        input_tokens: Some(input),
                        output_tokens: Some(output),
                        cache_read_tokens: Some(cache_read),
                        cache_write_tokens: Some(cache_write),
                        reasoning_tokens: None,
                        ..Default::default()
                    },
                },
                at,
            )
            .await?;
        Ok(())
    }

    #[tokio::test]
    async fn management_net_input_requires_known_cache_sqlite() -> anyhow::Result<()> {
        let pool = crate::test_db::migrated_sqlite_pool_unleased().await?;
        management_known_input_scenario(&ObservationStore::Sqlite(
            pool,
            crate::flight_recorder::FlightRecorderEngine::degraded(),
        ))
        .await
    }

    async fn management_known_input_scenario(store: &ObservationStore) -> anyhow::Result<()> {
        admit_chain_node(store, "known-input", "known-input", None, 1).await?;
        for event in [
            RunEvent::ModelTurnStarted {
                retention_detached: false,
                model_turn_id: "known-input".into(),
                route_id: "route".into(),
                route_purpose: None,
                model_display_name: None,
                estimated_input_tokens: None,
            },
            RunEvent::TargetAttemptStarted {
                model_turn_id: "known-input".into(),
                attempt_id: "known-input-a".into(),
                target_id: "target".into(),
                backend_kind: crate::types::BackendKind::Provider,
                provider_id: Some("provider".into()),
                provider_name: Some("provider".into()),
                worker_id: None,
                worker_name: None,
                engine_id: None,
                route_purpose: None,
                upstream_model: "model".into(),
                protocol: "responses".into(),
                upstream_url: "http://localhost".into(),
                cost_basis: None,
            },
        ] {
            store
                .persist_run_event("known-input", "known-input", &event, 2)
                .await?;
        }
        store
            .persist_run_event(
                "known-input",
                "known-input",
                &RunEvent::TargetAttemptFinished {
                    model_turn_id: "known-input".into(),
                    attempt_id: "known-input-a".into(),
                    status: "completed".into(),
                    status_code: Some(200),
                    error_code: None,
                    error: None,
                    duration_ms: 13857,
                    first_token_ms: Some(11918),
                    usage: Some(ConfirmedUsage {
                        input_tokens: Some(12528),
                        output_tokens: Some(896),
                        ..Default::default()
                    }),
                    amounts: None,
                },
                3,
            )
            .await?;
        // 已有数据库列的投影不能把真实交付时间替换成更晚的观测完成时间。
        let events = match store {
            ObservationStore::Sqlite(pool, _) => {
                sqlx::query("UPDATE inference_run_observations SET delivery_completed_at=13916,finished_at=14000 WHERE id='known-input'")
                    .execute(pool).await?;
                map_sqlite_events(sqlx::query("SELECT sequence,occurred_at,interaction_id,run_id,rejection_id,kind,attrs FROM observation_events WHERE run_id='known-input' AND kind='target_attempt_finished'")
                    .fetch_all(pool).await?)?
            }
            ObservationStore::Postgres(pool, _) => {
                sqlx::query("UPDATE inference_run_observations SET delivery_completed_at=to_timestamp(13.916),finished_at=to_timestamp(14) WHERE id='known-input'")
                    .execute(pool).await?;
                map_postgres_events(sqlx::query("SELECT sequence,occurred_at,interaction_id,run_id,rejection_id,kind,attrs FROM observation_events WHERE run_id='known-input' AND kind='target_attempt_finished'")
                    .fetch_all(pool).await?)?
            }
        };
        assert_eq!(events.len(), 1);
        assert_eq!(events[0].payload["usage"]["input_tokens"], 12528);
        assert!(events[0].payload["usage"]["cache_read_tokens"].is_null());
        let snapshot = store
            .get_interaction_summary(
                "known-input",
                ForestQuery {
                    start_at: Some(0),
                    end_at: Some(DAY_MS),
                    ..Default::default()
                },
            )
            .await?
            .unwrap();
        assert!(snapshot.interaction.matched);
        assert_eq!(snapshot.interaction.usage.input_tokens, None);
        let coverage = snapshot.interaction.usage.coverage.unwrap();
        assert_eq!(coverage.missing_input_tokens, 1);
        assert_eq!(coverage.missing_cache_read_tokens, 1);
        let runs = {
            let mut reader = store.reader().await?;
            let days = reader.interaction_days("known-input").await?;
            reader.runs("known-input", &days).await?
        };
        let runs = store.run_details(runs, events).await?;
        assert_eq!(runs[0].usage.input_tokens, None);
        assert!(runs[0].events[0].payload["usage"]["input_tokens"].is_null());
        assert_eq!(
            runs[0]
                .usage
                .coverage
                .as_ref()
                .unwrap()
                .missing_input_tokens,
            1
        );
        assert_eq!(runs[0].delivery_completed_at, Some(13916));
        assert_eq!(runs[0].finished_at, Some(14000));

        for (id, cache_read, expected_input) in [("cached-net", 9000, 0), ("partial-net", 40, 60)] {
            admit_chain_node(store, id, id, None, 4).await?;
            confirm_displayed_tokens(store, id, 100, 50, cache_read, 9000, 5).await?;
            let snapshot = store
                .get_interaction_summary(
                    id,
                    ForestQuery {
                        start_at: Some(0),
                        end_at: Some(DAY_MS),
                        ..Default::default()
                    },
                )
                .await?
                .unwrap();
            assert_eq!(
                snapshot.interaction.usage.input_tokens,
                Some(expected_input)
            );
        }
        Ok(())
    }

    #[tokio::test]
    #[ignore = "requires private PostgreSQL 18 cluster"]
    async fn pg18_forest_status_from_before_window_respects_project() -> anyhow::Result<()> {
        let (_cluster, db) = crate::test_db::pg18().await?;
        let pool = sqlx::PgPool::from_native(db.pool().primary().clone());
        let mut tx = pool.begin().await?;
        let start = chrono::Utc::now()
            .date_naive()
            .and_hms_opt(0, 0, 0)
            .unwrap()
            .and_utc();
        // 两根窗口内都只有 completed。第二根的 failed 属于另一个项目。
        sqlx::query("INSERT INTO interaction_observations
            (partition_day,id,principal,root_id,root_run_id,first_route_id,project_id,status,started_at,last_active_at)
            SELECT (at_time AT TIME ZONE 'UTC')::date,id,'owner',root_id,id,'route',project_id,status,at_time,at_time
            FROM (VALUES ('old-a','a','one','failed',$1::timestamptz-interval '1 second'),
                         ('old-b','b','two','failed',$1-interval '1 second'),
                         ('new-a','a','one','completed',$1+interval '2 seconds'),
                         ('new-b','b','one','completed',$1+interval '1 second')) v(id,root_id,project_id,status,at_time)")
            .bind(start).execute(&mut *tx).await?;
        sqlx::query("INSERT INTO inference_run_observations
            (partition_day,id,interaction_id,ingress_protocol,route_id,status,debug_enabled,started_at,last_active_at)
            SELECT partition_day,root_run_id,id,'test',first_route_id,status,id='old-a',started_at,last_active_at
            FROM interaction_observations")
            .execute(&mut *tx).await?;
        sqlx::query("INSERT INTO observation_events(partition_day,interaction_id,occurred_at,kind)
            SELECT partition_day,id,started_at,'compaction_operation' FROM interaction_observations")
            .execute(&mut *tx).await?;
        tx.commit().await?;
        let mut tx = pool.begin().await?;
        for (project_id, expected) in [(None, 2), (Some("one".to_owned()), 1)] {
            let (mut members, member_days) = interactions_for_roots_postgres(
                &mut tx,
                &["a".into(), "b".into()],
                project_id.as_deref(),
            )
            .await?;
            members.sort_by(|a, b| a.id.cmp(&b.id));
            let mut expected_ids = vec!["new-a", "new-b", "old-a"];
            if project_id.is_none() {
                expected_ids.push("old-b");
            }
            assert_eq!(
                members
                    .iter()
                    .map(|row| row.id.as_str())
                    .collect::<Vec<_>>(),
                expected_ids
            );
            let filters = ForestQuery {
                project_id,
                status: Some("failed".into()),
                ..Default::default()
            };
            assert_eq!(member_days.len(), 2);
            let ids = ["a".to_owned(), "b".to_owned()];
            let counts = root_run_counts_postgres(
                &mut tx,
                &ids,
                filters.project_id.as_deref(),
                &member_days,
            )
            .await?;
            assert_eq!((counts["a"], counts["b"]), (2, expected));
            let matched = matching_in_roots_postgres(&mut tx, &filters, &ids, &member_days).await?;
            assert!(matched.contains("old-a"));
            assert_eq!(matched.contains("old-b"), filters.project_id.is_none());
            let member_ids: Vec<_> = members.iter().map(|row| row.id.as_str()).collect();
            let debug = debug_flags_postgres(&mut tx, &member_ids, &member_days).await?;
            assert_eq!(debug.len(), member_ids.len());
            assert!(
                debug
                    .iter()
                    .any(|(id, _, enabled)| id == "old-a" && *enabled)
            );
            let events =
                context_events_postgres(&mut tx, &member_ids, i64::MAX, &member_days).await?;
            assert_eq!(
                events
                    .iter()
                    .filter_map(|e| e.interaction_id.as_deref())
                    .collect::<Vec<_>>(),
                member_ids
            );
            // 定位和选根会锁交互表全叶，但不能把无关日的 Run、事件也卷进快照。
            let extra: i64 = sqlx::query_scalar("SELECT count(*) FROM pg_locks l JOIN pg_class c ON c.oid=l.relation
                WHERE l.pid=pg_backend_pid() AND c.relname IN ('inference_run_observations_p'||$1,'observation_events_p'||$1)")
                .bind((start.date_naive() + chrono::Days::new(1)).format("%Y%m%d").to_string())
                .fetch_one(&mut *tx).await?;
            assert_eq!(extra, 0);
            let (total, rows) = forest_roots_postgres(
                &mut tx,
                &filters,
                start.timestamp_millis(),
                start.timestamp_millis() + 3000,
                true,
                1,
            )
            .await?;
            assert_eq!(total, expected);
            // forest_page 多取一根供上层判定是否还有下一页。
            let mut expected_rows = vec![("a".to_owned(), start.timestamp_millis() + 2000)];
            if filters.project_id.is_none() {
                expected_rows.push(("b".to_owned(), start.timestamp_millis() + 1000));
            }
            assert_eq!(rows, expected_rows);
        }
        tx.rollback().await?;
        db.cleanup().await?;
        Ok(())
    }

    // 必须在同一读快照提交前检查，提交后 SET LOCAL 已自动恢复。
    tokio::task_local! { pub(super) static ASSERT_AUTO_PLAN: (); }

    #[tokio::test]
    async fn forest_run_filter_postgres_when_configured() -> anyhow::Result<()> {
        let Ok(url) = std::env::var("DB_URL") else {
            eprintln!("跳过 PostgreSQL 动态验证：未显式设置 DB_URL");
            return Ok(());
        };
        let (isolated, pool) = crate::test_db::pg18_fixture(&url, 0, 1).await?;
        let result = async {
            let directory = tempfile::tempdir()?;
            let store = ObservationStore::Postgres(
                pool.clone(),
                crate::flight_recorder::FlightRecorderEngine::new(
                    directory.path().to_path_buf(),
                    7,
                )?,
            );
            cleared_snapshot_scenario(&store).await?;
            ASSERT_AUTO_PLAN
                .scope((), root_changes_scenario(&store))
                .await?;
            ASSERT_AUTO_PLAN
                .scope((), batched_debug_scenario(&store))
                .await?;
            management_known_input_scenario(&store).await?;
            outside_window_run_scenario(&store).await?;
            combined_filter_scenario(&store).await?;
            forest_activity_pages(&store).await
        }
        .await;
        pool.close().await;
        let cleanup = isolated.cleanup().await;
        result?;
        cleanup?;
        Ok(())
    }

    #[tokio::test]
    async fn batched_debug_status_tracks_final_manifest_and_clear() -> anyhow::Result<()> {
        let directory = tempfile::tempdir()?;
        let engine =
            crate::flight_recorder::FlightRecorderEngine::new(directory.path().to_path_buf(), 7)?;
        let pool = crate::test_db::migrated_sqlite_pool_unleased().await?;
        let store = ObservationStore::Sqlite(pool.clone(), engine);
        cleared_snapshot_scenario(&store).await?;
        batched_debug_scenario(&store).await
    }

    async fn cleared_snapshot_scenario(store: &ObservationStore) -> anyhow::Result<()> {
        admit_chain_node(store, "clear-root", "clear-root", None, 1).await?;
        store
            .finish_run(
                "clear-root",
                "clear-root",
                &RunOutcome {
                    status: "completed".into(),
                    terminal_reason: None,
                    delivery: None,
                    client_output_committed: false,
                    delivery_completed_at: None,
                    generation_node_id: None,
                    generation_root_id: None,
                },
                2,
                false,
            )
            .await?;
        let filters = ForestQuery {
            start_at: Some(0),
            end_at: Some(DAY_MS),
            ..Default::default()
        };
        let before = store.query_forest(filters.clone()).await?;
        store.mark_clear_tombstones().await?;
        store.purge_clear_rows().await?;
        let after_clear = store
            .query_root_changes(RootChangesQuery {
                filters: filters.clone(),
                roots: vec![RootChangesBaseline {
                    root_id: "clear-root".into(),
                    after_sequence: before.snapshot_sequence,
                    known_interactions: Vec::new(),
                }],
            })
            .await?;
        let empty = store.query_forest(filters.clone()).await?;
        match store {
            ObservationStore::Postgres(..) => {
                // PG 的清理水位仍覆盖最后一条已删除事件，可直接返回根删除增量。
                assert_eq!(empty.snapshot_sequence, before.snapshot_sequence);
                assert!(!after_clear.reset_required);
                assert_eq!(
                    after_clear.changes[0].removal_reason.as_deref(),
                    Some("deleted")
                );
            }
            ObservationStore::Sqlite(..) => {
                assert!(after_clear.reset_required);
                assert_eq!(empty.snapshot_sequence, 0);
            }
        }
        assert_eq!(empty.root_total, 0);
        let recovered = store
            .query_root_changes(RootChangesQuery {
                filters,
                roots: vec![RootChangesBaseline {
                    root_id: "clear-root".into(),
                    after_sequence: empty.snapshot_sequence,
                    known_interactions: Vec::new(),
                }],
            })
            .await?;
        assert!(!recovered.reset_required);
        assert_eq!(
            recovered.changes[0].removal_reason.as_deref(),
            Some("deleted")
        );
        Ok(())
    }

    async fn batched_debug_scenario(store: &ObservationStore) -> anyhow::Result<()> {
        // 先写入根节点，再顺序写入 902 个子节点（带 follow_up 合并提交，避免并发更新同一父行锁争用），保持完整数据规模与真实写路径。
        for n in 0..903 {
            let id = format!("debug-node-{n:04}");
            let parent = (n > 0).then_some("debug-node-0000");
            let follow_up = [RunEvent::NativeCompactionAssociated {
                source_generation_id: None,
                source_operation_id: None,
                registration_id: id.clone(),
            }];
            store
                .admit(Admission {
                    metadata: None,
                    start: &RunStart {
                        id: id.clone(),
                        principal: "owner".into(),
                        api_key_id: None,
                        api_key_name: None,
                        route_id: "route".into(),
                        model_display_name: None,
                        ingress_protocol: "responses".into(),
                    },
                    interaction_id: &id,
                    generation_root_id: (n > 0).then_some("debug-node-0000"),
                    generation_parent_id: None,
                    has_new_user: true,
                    ingress_received_at: 1,
                    parent_run_id: parent,
                    parent_interaction_id: parent,
                    debug_enabled: n != 0,
                    inferred_retry: false,
                    grouping_reason: if n > 0 { "new_user" } else { "new_root" },
                    diagnostic_source_run_id: None,
                    interrupt_parent: n > 0,
                    follow_ups: &follow_up,
                    now: 2,
                })
                .await?;
        }
        let filters = ForestQuery {
            start_at: Some(0),
            end_at: Some(DAY_MS),
            ..Default::default()
        };
        let snapshot = store.query_forest(filters.clone()).await?;
        let root = snapshot
            .roots
            .iter()
            .find(|root| root.id == "debug-node-0000")
            .expect("debug root");
        for item in &root.interactions {
            assert_eq!(
                item.context_events
                    .iter()
                    .map(|event| event.payload["registration_id"].as_str().unwrap())
                    .collect::<Vec<_>>(),
                vec![item.id.as_str()]
            );
            assert!(
                item.context_events
                    .iter()
                    .all(|event| event.sequence <= snapshot.snapshot_sequence
                        && event.interaction_id.as_deref() == Some(item.id.as_str()))
            );
        }
        assert_eq!(
            root.interactions
                .iter()
                .find(|item| item.id == "debug-node-0000")
                .unwrap()
                .debug_status,
            "none"
        );
        assert_eq!(
            root.interactions
                .iter()
                .find(|item| item.id == "debug-node-0900")
                .unwrap()
                .debug_status,
            "none"
        );
        for n in [899, 900, 901, 902] {
            let id = format!("debug-node-{n:04}");
            let handle = store.flight_recorder().create_trace(
                crate::flight_recorder::TraceOwner::InferenceRun {
                    interaction_id: Some(id.clone()),
                    run_id: id.clone(),
                },
                "owner".into(),
                crate::flight_recorder::RedactionMode::Standard,
                chrono::Utc::now().timestamp_millis(),
            );
            let _ = handle.finish().await;
        }
        admit_chain_run(
            store,
            "debug-node-0901",
            "debug-disabled-run",
            "debug-node-0000",
            Some("debug-node-0000"),
            2,
            false,
        )
        .await?;
        let page = store
            .query_root_changes(RootChangesQuery {
                filters: filters.clone(),
                roots: vec![RootChangesBaseline {
                    root_id: root.id.clone(),
                    after_sequence: snapshot.snapshot_sequence,
                    known_interactions: root
                        .interactions
                        .iter()
                        .map(|item| KnownInteraction {
                            id: item.id.clone(),
                            last_event_sequence: item.last_event_sequence,
                            matched: item.matched,
                            debug_status: item.debug_status.clone(),
                        })
                        .collect(),
                }],
            })
            .await?;
        assert!(!page.reset_required);
        for id in ["debug-node-0899", "debug-node-0900", "debug-node-0902"] {
            let item = page.changes[0]
                .interactions
                .iter()
                .find(|item| item.id == id)
                .unwrap();
            assert_eq!(
                item.context_events
                    .iter()
                    .map(|event| event.payload["registration_id"].as_str().unwrap())
                    .collect::<Vec<_>>(),
                vec![id]
            );
            assert_eq!(
                page.changes[0]
                    .interactions
                    .iter()
                    .find(|item| item.id == id)
                    .unwrap()
                    .debug_status,
                "complete"
            );
        }
        assert_eq!(
            page.changes[0]
                .interactions
                .iter()
                .find(|item| item.id == "debug-node-0901")
                .unwrap()
                .debug_status,
            "partial"
        );
        let detail = store
            .get_interaction("debug-node-0902", filters.clone())
            .await?
            .expect("debug detail");
        assert_eq!(detail.interaction.debug_status, "complete");
        store.flight_recorder().clear_all().await?;
        let detail = store
            .get_interaction("debug-node-0902", filters)
            .await?
            .expect("debug detail");
        assert_eq!(detail.interaction.debug_status, "none");
        assert_eq!(
            detail
                .root
                .interactions
                .iter()
                .find(|item| item.id == "debug-node-0900")
                .unwrap()
                .debug_status,
            "none"
        );
        assert_eq!(
            detail
                .root
                .interactions
                .iter()
                .find(|item| item.id == "debug-node-0000")
                .unwrap()
                .debug_status,
            "none"
        );
        Ok(())
    }

    #[tokio::test]
    async fn root_changes_omit_unchanged_siblings_and_update_token_membership() -> anyhow::Result<()>
    {
        let pool = crate::test_db::migrated_sqlite_pool_unleased().await?;
        let store = ObservationStore::Sqlite(
            pool,
            crate::flight_recorder::FlightRecorderEngine::degraded(),
        );
        root_changes_scenario(&store).await
    }

    async fn root_changes_scenario(store: &ObservationStore) -> anyhow::Result<()> {
        admit_chain_node(store, "delta-root", "delta-root", None, 1).await?;
        admit_chain_node(store, "delta-child", "delta-root", Some("delta-root"), 2).await?;
        let filters = ForestQuery {
            start_at: Some(0),
            end_at: Some(DAY_MS),
            ..Default::default()
        };
        let snapshot = store.query_forest(filters.clone()).await?;
        let baseline = RootChangesBaseline {
            root_id: "delta-root".into(),
            after_sequence: snapshot.snapshot_sequence,
            known_interactions: snapshot
                .roots
                .iter()
                .find(|root| root.id == "delta-root")
                .expect("delta root")
                .interactions
                .iter()
                .map(|item| KnownInteraction {
                    id: item.id.clone(),
                    last_event_sequence: item.last_event_sequence,
                    matched: item.matched,
                    debug_status: item.debug_status.clone(),
                })
                .collect(),
        };
        confirm_displayed_tokens(store, "delta-child", 3_000, 2_000, 0, 0, 3).await?;
        let page = store
            .query_root_changes(RootChangesQuery {
                filters: filters.clone(),
                roots: vec![baseline.clone()],
            })
            .await?;
        assert!(!page.reset_required);
        assert_eq!(
            page.changes[0]
                .interactions
                .iter()
                .map(|item| item.id.as_str())
                .collect::<Vec<_>>(),
            vec!["delta-child"]
        );
        let mut nonmatching = baseline;
        for known in &mut nonmatching.known_interactions {
            known.matched = false;
        }
        let page = store
            .query_root_changes(RootChangesQuery {
                filters: ForestQuery {
                    min_runs: Some(2),
                    ..filters
                },
                roots: vec![nonmatching],
            })
            .await?;
        assert!(!page.reset_required);
        assert!(page.root_total >= 1);
        assert_eq!(page.changes[0].interactions.len(), 2);
        assert!(page.changes[0].interactions.iter().all(|item| item.matched));
        let page = store
            .query_root_changes(RootChangesQuery {
                filters: ForestQuery {
                    start_at: Some(10),
                    end_at: Some(20),
                    ..Default::default()
                },
                roots: vec![RootChangesBaseline {
                    root_id: "delta-root".into(),
                    after_sequence: page.snapshot_sequence,
                    known_interactions: Vec::new(),
                }],
            })
            .await?;
        assert_eq!(page.changes[0].removal_reason.as_deref(), Some("window"));
        let page = store
            .query_root_changes(RootChangesQuery {
                filters: ForestQuery {
                    start_at: Some(0),
                    end_at: Some(DAY_MS),
                    min_runs: Some(i64::MAX),
                    ..Default::default()
                },
                roots: vec![RootChangesBaseline {
                    root_id: "delta-root".into(),
                    after_sequence: page.snapshot_sequence,
                    known_interactions: Vec::new(),
                }],
            })
            .await?;
        assert_eq!(page.changes[0].removal_reason.as_deref(), Some("filter"));
        let page = store
            .query_root_changes(RootChangesQuery {
                filters: ForestQuery::default(),
                roots: vec![RootChangesBaseline {
                    root_id: "missing".into(),
                    after_sequence: page.snapshot_sequence,
                    known_interactions: Vec::new(),
                }],
            })
            .await?;
        assert_eq!(page.changes[0].removal_reason.as_deref(), Some("deleted"));
        let page = store
            .query_root_changes(RootChangesQuery {
                filters: ForestQuery::default(),
                roots: vec![RootChangesBaseline {
                    root_id: "delta-root".into(),
                    after_sequence: page.snapshot_sequence + 1,
                    known_interactions: Vec::new(),
                }],
            })
            .await?;
        assert!(page.reset_required);
        assert!(page.changes.is_empty());
        historical_window_scenario(store).await
    }

    async fn historical_window_scenario(store: &ObservationStore) -> anyhow::Result<()> {
        admit_chain_node(store, "window-root", "window-root", None, 10).await?;
        admit_chain_node(
            store,
            "window-child",
            "window-root",
            Some("window-root"),
            11,
        )
        .await?;
        let filters = ForestQuery {
            start_at: Some(0),
            end_at: Some(100),
            ..Default::default()
        };
        let snapshot = store.query_forest(filters.clone()).await?;
        let root = snapshot
            .roots
            .iter()
            .find(|root| root.id == "window-root")
            .expect("historical root");
        let baseline = RootChangesBaseline {
            root_id: root.id.clone(),
            after_sequence: snapshot.snapshot_sequence,
            known_interactions: root
                .interactions
                .iter()
                .map(|item| KnownInteraction {
                    id: item.id.clone(),
                    last_event_sequence: item.last_event_sequence,
                    matched: item.matched,
                    debug_status: item.debug_status.clone(),
                })
                .collect(),
        };
        store
            .finish_run(
                "window-child",
                "window-child",
                &RunOutcome {
                    status: "completed".into(),
                    terminal_reason: None,
                    delivery: None,
                    client_output_committed: false,
                    delivery_completed_at: None,
                    generation_node_id: None,
                    generation_root_id: None,
                },
                150,
                false,
            )
            .await?;
        let historical = store
            .query_root_changes(RootChangesQuery {
                filters: filters.clone(),
                roots: vec![baseline.clone()],
            })
            .await?;
        assert!(!historical.reset_required);
        assert_eq!(
            historical.changes[0].removal_reason.as_deref(),
            Some("window")
        );
        assert!(historical.changes[0].removed_interaction_ids.is_empty());
        assert_eq!(
            historical.changes[0]
                .interactions
                .iter()
                .find(|item| item.id == "window-child")
                .unwrap()
                .status,
            "completed"
        );
        let live_filters = ForestQuery {
            live_window: true,
            ..filters.clone()
        };
        let live = store
            .query_root_changes(RootChangesQuery {
                filters: live_filters.clone(),
                roots: vec![baseline.clone()],
            })
            .await?;
        assert!(!live.reset_required);
        assert_eq!(live.changes[0].removal_reason, None);
        assert_eq!(
            live.changes[0]
                .interactions
                .iter()
                .find(|item| item.id == "window-child")
                .unwrap()
                .status,
            "completed"
        );
        assert!(
            store
                .query_forest(live_filters)
                .await?
                .roots
                .iter()
                .any(|root| root.id == "window-root")
        );
        assert!(
            !store
                .query_forest(filters.clone())
                .await?
                .roots
                .iter()
                .any(|root| root.id == "window-root")
        );
        let filtered = store
            .query_root_changes(RootChangesQuery {
                filters: ForestQuery {
                    status: Some("missing-status".into()),
                    ..filters
                },
                roots: vec![baseline],
            })
            .await?;
        assert_eq!(
            filtered.changes[0].removal_reason.as_deref(),
            Some("filter")
        );
        assert!(filtered.changes[0].interactions.is_empty());
        Ok(())
    }

    #[tokio::test]
    async fn forest_activity_pages_sqlite() -> anyhow::Result<()> {
        let pool = crate::test_db::migrated_sqlite_pool_unleased().await?;
        forest_activity_pages(&ObservationStore::Sqlite(
            pool,
            crate::flight_recorder::FlightRecorderEngine::degraded(),
        ))
        .await
    }

    async fn forest_activity_pages(store: &ObservationStore) -> anyhow::Result<()> {
        for (id, at) in [("page-z", 90100), ("page-b", 90200), ("page-a", 90200)] {
            admit_chain_node(store, id, id, None, 90000).await?;
            admit_chain_node(store, &format!("{id}-child"), id, Some(id), at).await?;
        }
        for min_runs in [None, Some(2)] {
            let mut query = ForestQuery {
                start_at: Some(90000),
                end_at: Some(90300),
                min_runs,
                limit: Some(1),
                ..Default::default()
            };
            for expected in ["page-b", "page-a", "page-z"] {
                let page = store.query_forest(query.clone()).await?;
                assert_eq!(page.root_total, 3);
                assert_eq!(page.roots[0].id, expected);
                query.cursor = page.next_cursor;
            }
            assert!(query.cursor.is_none());
            query.cursor = Some(serde_json::to_string(&("page-z", 90100))?);
            let empty = store.query_forest(query).await?;
            assert!(empty.roots.is_empty());
            assert_eq!(empty.root_total, 3);
        }
        Ok(())
    }

    #[tokio::test]
    async fn forest_hides_roots_below_chain_run_count() -> anyhow::Result<()> {
        let pool = crate::test_db::migrated_sqlite_pool_unleased().await?;
        let store = ObservationStore::Sqlite(
            pool,
            crate::flight_recorder::FlightRecorderEngine::degraded(),
        );
        // 仅 1 轮（R1）的单节点链路
        admit_chain_node(&store, "single", "single", None, 1).await?;
        // 单交互内续接出 R2（2 轮）
        admit_chain_node(&store, "continued", "continued", None, 1).await?;
        admit_chain_run(
            &store,
            "continued",
            "continued-r2",
            "continued",
            Some("continued"),
            2,
            false,
        )
        .await?;
        // 跨父子交互的 2 轮链路
        admit_chain_node(&store, "split", "split", None, 1).await?;
        admit_chain_node(&store, "split-child", "split", Some("split"), 3).await?;

        let window = ForestQuery {
            start_at: Some(0),
            end_at: Some(DAY_MS),
            ..Default::default()
        };
        let unfiltered = store.query_forest(window.clone()).await?;
        assert_eq!(unfiltered.root_total, 3);

        let filtered = store
            .query_forest(ForestQuery {
                min_runs: Some(2),
                ..window.clone()
            })
            .await?;
        let mut ids: Vec<_> = filtered.roots.iter().map(|root| root.id.as_str()).collect();
        ids.sort_unstable();
        assert_eq!(ids, ["continued", "split"]);
        assert_eq!(filtered.root_total, 2);
        let split = filtered
            .roots
            .iter()
            .find(|root| root.id == "split")
            .expect("split chain");
        assert_eq!(split.interactions.len(), 2);

        let stricter = store
            .query_forest(ForestQuery {
                min_runs: Some(3),
                ..window.clone()
            })
            .await?;
        assert!(stricter.roots.is_empty());
        assert_eq!(stricter.root_total, 0);

        // 出现 R3 后达到 3 轮阈值
        admit_chain_run(
            &store,
            "continued",
            "continued-r3",
            "continued",
            Some("continued-r2"),
            4,
            false,
        )
        .await?;
        let three_rounds = store
            .query_forest(ForestQuery {
                min_runs: Some(3),
                ..window.clone()
            })
            .await?;
        assert_eq!(three_rounds.root_total, 1);
        assert_eq!(three_rounds.roots[0].id, "continued");

        let snapshot = store
            .get_interaction_summary(
                "single",
                ForestQuery {
                    min_runs: Some(2),
                    ..window
                },
            )
            .await?
            .expect("single root still readable");
        assert!(snapshot.root.interactions.iter().all(|item| !item.matched));
        Ok(())
    }

    #[tokio::test]
    async fn forest_chain_run_filter_paginates_and_counts_over_all_matching_roots()
    -> anyhow::Result<()> {
        let pool = crate::test_db::migrated_sqlite_pool_unleased().await?;
        let store = ObservationStore::Sqlite(
            pool,
            crate::flight_recorder::FlightRecorderEngine::degraded(),
        );
        for index in 0..3 {
            let id = format!("root-{index}");
            let r2 = format!("root-{index}-r2");
            admit_chain_node(&store, &id, &id, None, 1).await?;
            admit_chain_run(&store, &id, &r2, &id, Some(&id), 2, false).await?;
        }
        admit_chain_node(&store, "root-single", "root-single", None, 1).await?;

        let base = ForestQuery {
            start_at: Some(0),
            end_at: Some(DAY_MS),
            min_runs: Some(2),
            ..Default::default()
        };
        let first = store
            .query_forest(ForestQuery {
                limit: Some(2),
                ..base.clone()
            })
            .await?;
        let first_ids: Vec<_> = first.roots.iter().map(|root| root.id.as_str()).collect();
        assert_eq!(first_ids, ["root-2", "root-1"]);
        assert_eq!(first.root_total, 3);
        let cursor = first.next_cursor.clone().expect("more matching roots");

        let second = store
            .query_forest(ForestQuery {
                limit: Some(2),
                cursor: Some(cursor),
                ..base.clone()
            })
            .await?;
        let second_ids: Vec<_> = second.roots.iter().map(|root| root.id.as_str()).collect();
        assert_eq!(second_ids, ["root-0"]);
        assert_eq!(second.root_total, 3);
        assert_eq!(second.next_cursor, None);

        // min_runs=1 或 0 不拼接轮次聚合：单轮链路 root-single 必须仍在结果中。
        for disabled_threshold in [0, 1] {
            let disabled = store
                .query_forest(ForestQuery {
                    min_runs: Some(disabled_threshold),
                    ..base.clone()
                })
                .await?;
            assert_eq!(disabled.root_total, 4);
            assert!(
                disabled
                    .roots
                    .iter()
                    .any(|root| root.id == "root-single" && root.interactions.len() == 1)
            );
        }
        Ok(())
    }

    #[tokio::test]
    async fn forest_snapshot_watermark_tracks_retained_events_and_cleanup() -> anyhow::Result<()> {
        let pool = crate::test_db::migrated_sqlite_pool_unleased().await?;
        let store = ObservationStore::Sqlite(
            pool,
            crate::flight_recorder::FlightRecorderEngine::degraded(),
        );
        let filters = ForestQuery {
            start_at: Some(0),
            end_at: Some(DAY_MS),
            ..Default::default()
        };
        let empty = store.query_forest(filters.clone()).await?;
        assert_eq!(empty.snapshot_sequence, 0);
        assert_eq!(empty.root_total, 0);
        assert!(empty.roots.is_empty());
        assert!(empty.next_cursor.is_none());
        let missing = store
            .query_root_changes(RootChangesQuery {
                filters: filters.clone(),
                roots: vec![RootChangesBaseline {
                    root_id: "missing".into(),
                    after_sequence: 0,
                    known_interactions: Vec::new(),
                }],
            })
            .await?;
        assert_eq!(missing.snapshot_sequence, 0);
        assert!(!missing.reset_required);
        assert_eq!(
            missing.changes[0].removal_reason.as_deref(),
            Some("deleted")
        );

        admit_chain_node(&store, "snapshot-root", "snapshot-root", None, 10).await?;
        let snapshot = store.query_forest(filters.clone()).await?;
        assert!(snapshot.snapshot_sequence > 0);
        let root = snapshot
            .roots
            .iter()
            .find(|root| root.id == "snapshot-root")
            .expect("snapshot root");
        let baseline = RootChangesBaseline {
            root_id: root.id.clone(),
            after_sequence: snapshot.snapshot_sequence,
            known_interactions: root
                .interactions
                .iter()
                .map(|item| KnownInteraction {
                    id: item.id.clone(),
                    last_event_sequence: item.last_event_sequence,
                    matched: item.matched,
                    debug_status: item.debug_status.clone(),
                })
                .collect(),
        };
        let quiet = store
            .query_root_changes(RootChangesQuery {
                filters: filters.clone(),
                roots: vec![baseline.clone()],
            })
            .await?;
        assert_eq!(quiet.snapshot_sequence, snapshot.snapshot_sequence);
        assert!(!quiet.reset_required);
        assert!(quiet.changes[0].interactions.is_empty());

        store
            .persist_run_event(
                "snapshot-root",
                "snapshot-root",
                &RunEvent::ModelTurnStarted {
                    retention_detached: false,
                    model_turn_id: "snapshot-turn".into(),
                    route_id: "route".into(),
                    route_purpose: None,
                    model_display_name: None,
                    estimated_input_tokens: None,
                },
                11,
            )
            .await?;
        let changed = store
            .query_root_changes(RootChangesQuery {
                filters: filters.clone(),
                roots: vec![baseline],
            })
            .await?;
        assert!(changed.snapshot_sequence > snapshot.snapshot_sequence);
        assert!(!changed.reset_required);
        assert_eq!(changed.changes[0].interactions.len(), 1);
        assert_eq!(changed.changes[0].interactions[0].id, "snapshot-root");
        assert!(
            changed.changes[0].interactions[0].last_event_sequence <= changed.snapshot_sequence
        );

        store
            .persist_run_event(
                "snapshot-root",
                "snapshot-root",
                &RunEvent::ModelTurnFinished {
                    retention_detached: false,
                    model_turn_id: "snapshot-turn".into(),
                    status: "completed".into(),
                },
                12,
            )
            .await?;
        store
            .finish_run(
                "snapshot-root",
                "snapshot-root",
                &RunOutcome {
                    status: "completed".into(),
                    terminal_reason: None,
                    delivery: None,
                    client_output_committed: false,
                    delivery_completed_at: None,
                    generation_node_id: None,
                    generation_root_id: None,
                },
                13,
                false,
            )
            .await?;
        store.mark_clear_tombstones().await?;
        store.purge_clear_rows().await?;
        let cleared = store.query_forest(filters.clone()).await?;
        assert_eq!(cleared.snapshot_sequence, 0);
        assert_eq!(cleared.root_total, 0);
        assert!(cleared.roots.is_empty());
        let reset = store
            .query_root_changes(RootChangesQuery {
                filters: filters.clone(),
                roots: vec![RootChangesBaseline {
                    root_id: "snapshot-root".into(),
                    after_sequence: changed.snapshot_sequence,
                    known_interactions: Vec::new(),
                }],
            })
            .await?;
        assert!(reset.reset_required);

        admit_chain_node(&store, "after-clear", "after-clear", None, 20).await?;
        let fresh = store.query_forest(filters.clone()).await?;
        assert!(fresh.snapshot_sequence > changed.snapshot_sequence);
        let stale = store
            .query_root_changes(RootChangesQuery {
                filters,
                roots: vec![RootChangesBaseline {
                    root_id: "snapshot-root".into(),
                    after_sequence: 0,
                    known_interactions: vec![KnownInteraction {
                        id: "snapshot-root".into(),
                        last_event_sequence: 0,
                        matched: false,
                        debug_status: "none".into(),
                    }],
                }],
            })
            .await?;
        assert!(stale.reset_required);
        Ok(())
    }

    #[tokio::test]
    async fn chain_run_filter_includes_root_history_outside_window() -> anyhow::Result<()> {
        let pool = crate::test_db::migrated_sqlite_pool_unleased().await?;
        outside_window_run_scenario(&ObservationStore::Sqlite(
            pool,
            crate::flight_recorder::FlightRecorderEngine::degraded(),
        ))
        .await
    }

    async fn outside_window_run_scenario(store: &ObservationStore) -> anyhow::Result<()> {
        admit_chain_node(store, "history-child", "history-root", None, 9_950).await?;
        admit_chain_node(
            store,
            "history-parent",
            "history-root",
            Some("history-child"),
            10_050,
        )
        .await?;

        let filters = ForestQuery {
            start_at: Some(10_000),
            end_at: Some(10_200),
            min_runs: Some(2),
            ..Default::default()
        };
        let page = store.query_forest(filters.clone()).await?;
        assert_eq!(page.root_total, 1);
        let root = page
            .roots
            .iter()
            .find(|root| root.id == "history-root")
            .expect("root active in window");
        assert_eq!(root.last_active_at, 10_050);
        assert_eq!(root.interactions.len(), 2);
        assert!(root.interactions.iter().all(|item| item.matched));

        let snapshot = store
            .get_interaction_summary("history-parent", filters.clone())
            .await?
            .expect("history detail");
        assert_eq!(snapshot.root.last_active_at, 10_050);
        assert_eq!(snapshot.root.interactions.len(), 2);
        assert!(snapshot.root.interactions.iter().all(|item| item.matched));

        let changes = store
            .query_root_changes(RootChangesQuery {
                filters: filters.clone(),
                roots: vec![RootChangesBaseline {
                    root_id: "history-root".into(),
                    after_sequence: 0,
                    known_interactions: Vec::new(),
                }],
            })
            .await?;
        assert!(!changes.reset_required);
        assert_eq!(changes.root_total, 1);
        assert_eq!(changes.changes[0].removal_reason, None);
        assert_eq!(changes.changes[0].interactions.len(), 2);

        let stricter = ForestQuery {
            min_runs: Some(3),
            ..filters
        };
        assert_eq!(store.query_forest(stricter.clone()).await?.root_total, 0);
        let snapshot = store
            .get_interaction_summary("history-parent", stricter.clone())
            .await?
            .expect("history detail remains readable");
        assert_eq!(snapshot.root.interactions.len(), 2);
        assert!(snapshot.root.interactions.iter().all(|item| !item.matched));
        let changes = store
            .query_root_changes(RootChangesQuery {
                filters: stricter,
                roots: vec![RootChangesBaseline {
                    root_id: "history-root".into(),
                    after_sequence: 0,
                    known_interactions: Vec::new(),
                }],
            })
            .await?;
        assert_eq!(changes.changes[0].removal_reason.as_deref(), Some("filter"));
        assert!(changes.changes[0].interactions.is_empty());
        Ok(())
    }

    #[tokio::test]
    async fn chain_run_filter_combines_root_member_filters_and_pagination() -> anyhow::Result<()> {
        let pool = crate::test_db::migrated_sqlite_pool_unleased().await?;
        combined_filter_scenario(&ObservationStore::Sqlite(
            pool,
            crate::flight_recorder::FlightRecorderEngine::degraded(),
        ))
        .await
    }

    async fn combined_filter_scenario(store: &ObservationStore) -> anyhow::Result<()> {
        admit_chain_run_profile(
            store,
            ChainRunProfile {
                id: "combo-a",
                run_id: "combo-a",
                root_id: "combo",
                parent: None,
                now: 20_010,
                debug_enabled: false,
                api_key_name: Some("alpha"),
                route_id: "route-a",
                model_display_name: Some("model-a"),
            },
        )
        .await?;
        confirm_tokens_profile(
            store,
            TokenProfile {
                id: "combo-a",
                route_id: "route-a",
                model_display_name: Some("model-a"),
                provider_id: "provider-a",
                provider_name: "provider-a",
                input: 4_000,
                output: 0,
                cache_read: 0,
                cache_write: 0,
                at: 20_011,
            },
        )
        .await?;
        store
            .persist_run_event(
                "combo-a",
                "combo-a",
                &RunEvent::ModelTurnFinished {
                    retention_detached: false,
                    model_turn_id: "combo-a-turn".into(),
                    status: "completed".into(),
                },
                20_012,
            )
            .await?;
        store
            .finish_run(
                "combo-a",
                "combo-a",
                &RunOutcome {
                    status: "completed".into(),
                    terminal_reason: None,
                    delivery: None,
                    client_output_committed: false,
                    delivery_completed_at: None,
                    generation_node_id: None,
                    generation_root_id: None,
                },
                20_012,
                false,
            )
            .await?;
        admit_chain_run_profile(
            store,
            ChainRunProfile {
                id: "combo-b",
                run_id: "combo-b",
                root_id: "combo",
                parent: None,
                now: 20_020,
                debug_enabled: false,
                api_key_name: Some("beta"),
                route_id: "route-b",
                model_display_name: Some("model-b"),
            },
        )
        .await?;
        confirm_tokens_profile(
            store,
            TokenProfile {
                id: "combo-b",
                route_id: "route-b",
                model_display_name: Some("model-b"),
                provider_id: "provider-b",
                provider_name: "provider-b",
                input: 6_000,
                output: 0,
                cache_read: 0,
                cache_write: 0,
                at: 20_021,
            },
        )
        .await?;
        admit_chain_run_profile(
            store,
            ChainRunProfile {
                id: "combo-2-a",
                run_id: "combo-2-a",
                root_id: "combo-2",
                parent: None,
                now: 20_030,
                debug_enabled: false,
                api_key_name: Some("alpha"),
                route_id: "route-a",
                model_display_name: Some("model-a"),
            },
        )
        .await?;
        confirm_tokens_profile(
            store,
            TokenProfile {
                id: "combo-2-a",
                route_id: "route-a",
                model_display_name: Some("model-a"),
                provider_id: "provider-a",
                provider_name: "provider-a",
                input: 15_000,
                output: 0,
                cache_read: 0,
                cache_write: 0,
                at: 20_031,
            },
        )
        .await?;

        admit_chain_run_profile(
            store,
            ChainRunProfile {
                id: "combo-2-a",
                run_id: "combo-2-r2",
                root_id: "combo-2",
                parent: Some("combo-2-a"),
                now: 20_032,
                debug_enabled: false,
                api_key_name: Some("alpha"),
                route_id: "route-a",
                model_display_name: Some("model-a"),
            },
        )
        .await?;
        // 仅 1 轮的单节点链：即便命中全部成员过滤，仍应被 min_runs=2 排除。
        admit_chain_run_profile(
            store,
            ChainRunProfile {
                id: "combo-single",
                run_id: "combo-single",
                root_id: "combo-single",
                parent: None,
                now: 20_035,
                debug_enabled: false,
                api_key_name: Some("alpha"),
                route_id: "route-a",
                model_display_name: Some("model-a"),
            },
        )
        .await?;
        confirm_tokens_profile(
            store,
            TokenProfile {
                id: "combo-single",
                route_id: "route-a",
                model_display_name: Some("model-a"),
                provider_id: "provider-a",
                provider_name: "provider-a",
                input: 15_000,
                output: 0,
                cache_read: 0,
                cache_write: 0,
                at: 20_036,
            },
        )
        .await?;
        store
            .finish_run(
                "combo-single",
                "combo-single",
                &RunOutcome {
                    status: "completed".into(),
                    terminal_reason: None,
                    delivery: None,
                    client_output_committed: false,
                    delivery_completed_at: None,
                    generation_node_id: None,
                    generation_root_id: None,
                },
                20_037,
                false,
            )
            .await?;

        let base = ForestQuery {
            start_at: Some(20_000),
            end_at: Some(20_100),
            min_runs: Some(2),
            ..Default::default()
        };
        let first = store
            .query_forest(ForestQuery {
                limit: Some(1),
                ..base.clone()
            })
            .await?;
        assert_eq!(first.root_total, 2);
        assert_eq!(first.roots[0].id, "combo-2");
        assert!(first.next_cursor.is_some());
        let second = store
            .query_forest(ForestQuery {
                limit: Some(1),
                cursor: first.next_cursor.clone(),
                ..base.clone()
            })
            .await?;
        assert_eq!(second.root_total, 2);
        assert_eq!(second.roots[0].id, "combo");
        assert_eq!(second.roots[0].interactions.len(), 2);
        assert!(second.roots[0].interactions.iter().all(|item| item.matched));
        assert_eq!(second.next_cursor, None);

        for mask in 0..16 {
            let filters = ForestQuery {
                status: (mask & 1 != 0).then(|| "completed".into()),
                api_key: (mask & 2 != 0).then(|| "alpha".into()),
                model: (mask & 4 != 0).then(|| "model-a".into()),
                provider: (mask & 8 != 0).then(|| "provider-a".into()),
                ..base.clone()
            };
            let expected_roots = if mask & 1 != 0 {
                vec!["combo"]
            } else {
                vec!["combo-2", "combo"]
            };
            let expected_members = if mask == 0 {
                vec!["combo-a", "combo-b"]
            } else {
                vec!["combo-a"]
            };
            let page = store.query_forest(filters.clone()).await?;
            assert_eq!(
                page.roots
                    .iter()
                    .map(|root| root.id.as_str())
                    .collect::<Vec<_>>(),
                expected_roots,
                "filter mask {mask}"
            );
            assert_eq!(page.root_total as usize, expected_roots.len());
            let detail = store
                .get_interaction_summary("combo-a", filters.clone())
                .await?
                .expect("filtered summary retains context");
            let changes = store
                .query_root_changes(RootChangesQuery {
                    filters,
                    roots: vec![RootChangesBaseline {
                        root_id: "combo".into(),
                        after_sequence: 0,
                        known_interactions: Vec::new(),
                    }],
                })
                .await?;
            for members in [
                &page
                    .roots
                    .iter()
                    .find(|root| root.id == "combo")
                    .expect("matching combo")
                    .interactions,
                &detail.root.interactions,
                &changes.changes[0].interactions,
            ] {
                assert_eq!(
                    members
                        .iter()
                        .filter(|item| item.matched)
                        .map(|item| item.id.as_str())
                        .collect::<Vec<_>>(),
                    expected_members,
                    "filter mask {mask}"
                );
            }
            assert_eq!(changes.root_total, page.root_total);
        }

        let completed = store
            .query_forest(ForestQuery {
                status: Some("completed".into()),
                ..base.clone()
            })
            .await?;
        assert_eq!(completed.root_total, 1);
        assert_eq!(completed.roots[0].id, "combo");
        assert_eq!(
            completed.roots[0]
                .interactions
                .iter()
                .filter(|item| item.matched)
                .map(|item| item.id.as_str())
                .collect::<Vec<_>>(),
            ["combo-a"]
        );

        let beta = store
            .query_forest(ForestQuery {
                api_key: Some("beta".into()),
                ..base.clone()
            })
            .await?;
        assert_eq!(beta.root_total, 1);
        assert_eq!(beta.roots[0].id, "combo");
        assert_eq!(
            beta.roots[0]
                .interactions
                .iter()
                .filter(|item| item.matched)
                .map(|item| item.id.as_str())
                .collect::<Vec<_>>(),
            ["combo-b"]
        );

        let model_a = store
            .query_forest(ForestQuery {
                model: Some("model-a".into()),
                ..base.clone()
            })
            .await?;
        assert_eq!(model_a.root_total, 2);
        assert_eq!(
            model_a
                .roots
                .iter()
                .find(|root| root.id == "combo")
                .unwrap()
                .interactions
                .iter()
                .filter(|item| item.matched)
                .map(|item| item.id.as_str())
                .collect::<Vec<_>>(),
            ["combo-a"]
        );

        let provider_b = store
            .query_forest(ForestQuery {
                provider: Some("provider-b".into()),
                ..base.clone()
            })
            .await?;
        assert_eq!(provider_b.root_total, 1);
        assert_eq!(provider_b.roots[0].id, "combo");
        assert_eq!(
            provider_b.roots[0]
                .interactions
                .iter()
                .filter(|item| item.matched)
                .map(|item| item.id.as_str())
                .collect::<Vec<_>>(),
            ["combo-b"]
        );

        let combined = store
            .query_forest(ForestQuery {
                status: Some("completed".into()),
                api_key: Some("alpha".into()),
                model: Some("model-a".into()),
                provider: Some("provider-a".into()),
                ..base.clone()
            })
            .await?;
        assert_eq!(combined.root_total, 1);
        assert_eq!(combined.roots[0].id, "combo");
        assert_eq!(
            combined.roots[0]
                .interactions
                .iter()
                .filter(|item| item.matched)
                .map(|item| item.id.as_str())
                .collect::<Vec<_>>(),
            ["combo-a"]
        );

        // 根级筛选要求同一成员同时满足 status 与 provider；跨成员拼接不能入选。
        let incompatible = store
            .query_forest(ForestQuery {
                status: Some("completed".into()),
                provider: Some("provider-b".into()),
                ..base.clone()
            })
            .await?;
        assert_eq!(incompatible.root_total, 0);
        let detail = store
            .get_interaction_summary(
                "combo-a",
                ForestQuery {
                    status: Some("completed".into()),
                    provider: Some("provider-b".into()),
                    ..base
                },
            )
            .await?
            .expect("combo detail");
        assert_eq!(detail.root.interactions.len(), 2);
        assert!(detail.root.interactions.iter().all(|item| !item.matched));
        Ok(())
    }

    async fn insert_test_model(
        store: &ObservationStore,
        route_id: &str,
        model_id: &str,
        display_name: &str,
    ) -> anyhow::Result<()> {
        match store {
            ObservationStore::Sqlite(pool, _) => {
                sqlx::query("INSERT INTO models (id,model_id,display_name) VALUES (?,?,?)")
                    .bind(route_id)
                    .bind(model_id)
                    .bind(display_name)
                    .execute(pool)
                    .await?;
            }
            ObservationStore::Postgres(pool, _) => {
                sqlx::query("INSERT INTO models (id,model_id,display_name) VALUES ($1,$2,$3)")
                    .bind(route_id)
                    .bind(model_id)
                    .bind(display_name)
                    .execute(pool)
                    .await?;
            }
        }
        Ok(())
    }

    async fn set_rejection_failure_json(
        store: &ObservationStore,
        id: &str,
        failure_json: &str,
    ) -> anyhow::Result<()> {
        match store {
            ObservationStore::Sqlite(pool, _) => {
                sqlx::query("UPDATE rejected_request_observations SET failure_json=? WHERE id=?")
                    .bind(failure_json)
                    .bind(id)
                    .execute(pool)
                    .await?;
            }
            ObservationStore::Postgres(pool, _) => {
                // JSONB 禁止非法 JSON，保留损坏文本作为非对象值验证回退。
                sqlx::query("UPDATE rejected_request_observations SET failure_json=to_jsonb($1::text) WHERE id=$2")
                    .bind(failure_json)
                    .bind(id)
                    .execute(pool)
                    .await?;
            }
        }
        Ok(())
    }

    struct SeedFailedRun<'a> {
        id: &'a str,
        project_id: Option<&'a str>,
        api_key_id: Option<&'a str>,
        api_key_name: Option<&'a str>,
        route_id: &'a str,
        request_model: Option<&'a str>,
        model_display_name: Option<&'a str>,
        started_at: i64,
        terminal_reason: Option<&'a str>,
        failure: Option<FailureDiagnostic>,
        rejected_before_target: bool,
        finished: bool,
        provider_id: Option<&'a str>,
        worker_id: Option<&'a str>,
    }

    async fn seed_failed_run(
        store: &ObservationStore,
        run: SeedFailedRun<'_>,
    ) -> anyhow::Result<()> {
        let start = RunStart {
            id: run.id.into(),
            principal: "owner".into(),
            api_key_id: run.api_key_id.map(str::to_owned),
            api_key_name: run.api_key_name.map(str::to_owned),
            route_id: run.route_id.into(),
            model_display_name: run.model_display_name.map(str::to_owned),
            ingress_protocol: "openai".into(),
        };
        let metadata = crate::interaction_observation::RequestMetadata {
            model: run.request_model.map(str::to_owned),
            api_key_id: run.api_key_id.map(str::to_owned),
            api_key_name: run.api_key_name.map(str::to_owned),
            project_id: run.project_id.map(str::to_owned),
            project_name: run.project_id.map(|p| format!("Name {p}")),
            ..Default::default()
        };
        store
            .admit(Admission {
                start: &start,
                metadata: Some(&metadata),
                interaction_id: run.id,
                generation_root_id: None,
                generation_parent_id: None,
                has_new_user: true,
                ingress_received_at: run.started_at,
                parent_run_id: None,
                parent_interaction_id: None,
                debug_enabled: false,
                inferred_retry: false,
                grouping_reason: "new_root",
                diagnostic_source_run_id: None,
                interrupt_parent: false,
                follow_ups: &[],
                now: run.started_at,
            })
            .await?;
        if run.provider_id.is_some() || run.worker_id.is_some() {
            let turn_id = format!("{}-turn", run.id);
            let attempt_id = format!("{}-attempt", run.id);
            store
                .persist_run_event(
                    run.id,
                    run.id,
                    &RunEvent::ModelTurnStarted {
                        retention_detached: false,
                        model_turn_id: turn_id.clone(),
                        route_id: run.route_id.into(),
                        route_purpose: None,
                        model_display_name: run.model_display_name.map(str::to_owned),
                        estimated_input_tokens: None,
                    },
                    run.started_at + 1,
                )
                .await?;
            store
                .persist_run_event(
                    run.id,
                    run.id,
                    &RunEvent::TargetAttemptStarted {
                        model_turn_id: turn_id,
                        attempt_id,
                        target_id: "target-1".into(),
                        backend_kind: if run.worker_id.is_some() {
                            crate::types::BackendKind::Worker
                        } else {
                            crate::types::BackendKind::Provider
                        },
                        provider_id: run.provider_id.map(str::to_owned),
                        provider_name: run.provider_id.map(|p| format!("Provider {p}")),
                        worker_id: run.worker_id.map(str::to_owned),
                        worker_name: run.worker_id.map(|w| format!("Worker {w}")),
                        engine_id: run.worker_id.map(|_| "engine-1".into()),
                        route_purpose: None,
                        upstream_model: "upstream".into(),
                        protocol: "responses".into(),
                        upstream_url: "http://localhost".into(),
                        cost_basis: None,
                    },
                    run.started_at + 2,
                )
                .await?;
        }
        if let Some(error) = run.failure {
            store
                .persist_run_event(
                    run.id,
                    run.id,
                    &RunEvent::RequestFailed { error },
                    run.started_at + 3,
                )
                .await?;
        }
        if run.finished {
            store
                .finish_run(
                    run.id,
                    run.id,
                    &RunOutcome {
                        status: "failed".into(),
                        terminal_reason: run.terminal_reason.map(str::to_owned),
                        delivery: None,
                        client_output_committed: false,
                        delivery_completed_at: None,
                        generation_node_id: None,
                        generation_root_id: None,
                    },
                    run.started_at + 5,
                    run.rejected_before_target,
                )
                .await?;
        }
        Ok(())
    }

    async fn client_error_groups_scenario(store: &ObservationStore) -> anyhow::Result<()> {
        use crate::interaction_observation::store::Rejection;

        let base = 1_700_000_000_000i64;
        let window_start = base;
        let window_end = base + 60_000;

        // 1. 参数校验：缺少/空白 project_id、非法 type、半边/非法窗口均须被拒绝。
        for bad_project in [None, Some(String::new()), Some("   ".into())] {
            let err = store
                .client_error_groups(ClientErrorGroupQuery {
                    project_id: bad_project,
                    start_at: Some(window_start),
                    end_at: Some(window_end),
                    ..Default::default()
                })
                .await
                .expect_err("missing/blank project_id must be rejected");
            assert!(
                matches!(
                    err.downcast_ref::<ObservationQueryError>(),
                    Some(ObservationQueryError::InvalidFilter)
                ),
                "unexpected error: {err:?}"
            );
        }
        let bad_type = store
            .client_error_groups(ClientErrorGroupQuery {
                project_id: Some("proj-a".into()),
                start_at: Some(window_start),
                end_at: Some(window_end),
                request_type: Some("bogus".into()),
                ..Default::default()
            })
            .await
            .expect_err("invalid type must be rejected");
        assert!(matches!(
            bad_type.downcast_ref::<ObservationQueryError>(),
            Some(ObservationQueryError::InvalidFilter)
        ));
        let incomplete = store
            .client_error_groups(ClientErrorGroupQuery {
                project_id: Some("proj-a".into()),
                start_at: Some(window_start),
                ..Default::default()
            })
            .await
            .expect_err("incomplete window must be rejected");
        assert!(matches!(
            incomplete.downcast_ref::<ObservationQueryError>(),
            Some(ObservationQueryError::IncompleteWindow)
        ));
        let invalid_window = store
            .client_error_groups(ClientErrorGroupQuery {
                project_id: Some("proj-a".into()),
                start_at: Some(window_end),
                end_at: Some(window_start),
                ..Default::default()
            })
            .await
            .expect_err("reversed window must be rejected");
        assert!(matches!(
            invalid_window.downcast_ref::<ObservationQueryError>(),
            Some(ObservationQueryError::InvalidWindow)
        ));

        // 2. 空项目返回 total=0, items=[]。
        let empty = store
            .client_error_groups(ClientErrorGroupQuery {
                project_id: Some("proj-empty".into()),
                start_at: Some(window_start),
                end_at: Some(window_end),
                ..Default::default()
            })
            .await?;
        assert_eq!(
            empty,
            ClientErrorGroupPage {
                items: Vec::new(),
                total: 0
            }
        );

        insert_test_model(store, "route-a", "gpt-5", "GPT-5").await?;
        insert_test_model(store, "route-b", "claude-4", "Claude 4").await?;

        // Group 1 (count=2, started_at=base+5000): 同一 (route-a, gpt-5, rejected, forbidden, 403)
        // 由较早的 rejected_before_target run（带 display_name）与较晚的 rejection（无 display_name）合并。
        seed_failed_run(
            store,
            SeedFailedRun {
                id: "g1-run",
                project_id: Some("proj-a"),
                api_key_id: Some("key-1"),
                api_key_name: Some("Alpha Key"),
                route_id: "route-a",
                request_model: Some("gpt-5"),
                model_display_name: Some("GPT-5"),
                started_at: base + 4_000,
                terminal_reason: Some("forbidden"),
                failure: Some(FailureDiagnostic::platform("forbidden", "denied", 403)),
                rejected_before_target: true,
                finished: true,
                provider_id: None,
                worker_id: None,
            },
        )
        .await?;
        store
            .reject(Rejection {
                ingress: &IngressStart {
                    id: "g1-rej".into(),
                    method: "POST".into(),
                    path: "/v1/responses".into(),
                    protocol: "openai".into(),
                },
                outcome: &RejectedOutcome {
                    stage: "auth".into(),
                    code: "forbidden".into(),
                    status_code: 403,
                    failure: None,
                },
                metadata: &crate::interaction_observation::RequestMetadata {
                    model: Some("gpt-5".into()),
                    api_key_id: Some("key-1".into()),
                    api_key_name: Some("Alpha Key".into()),
                    project_id: Some("proj-a".into()),
                    project_name: Some("Name proj-a".into()),
                    ..Default::default()
                },
                debug_enabled: false,
                occurred_at: base + 5_000,
                started_at: base + 5_000,
                duration_ms: 2,
            })
            .await?;

        // Group 2 (count=3, started_at=base+4500): display_name 更新时取组内最新非空名称。
        for (id, at, name, prov) in [
            ("g2-1", base + 1_500, Some("GPT-5 Old"), Some("prov-1")),
            ("g2-2", base + 3_500, Some("GPT-5 New"), Some("prov-1")),
            ("g2-3", base + 4_500, None, Some("prov-2")),
        ] {
            seed_failed_run(
                store,
                SeedFailedRun {
                    id,
                    project_id: Some("proj-a"),
                    api_key_id: Some("key-2"),
                    api_key_name: Some("Beta Key"),
                    route_id: "route-a",
                    request_model: Some("gpt-5"),
                    model_display_name: name,
                    started_at: at,
                    terminal_reason: Some("rate_limited"),
                    failure: Some(FailureDiagnostic {
                        source: Some("upstream".into()),
                        code: Some("rate_limited".into()),
                        message: Some("slow down".into()),
                        status_code: Some(429),
                        upstream_code: Some("rate_limit_exceeded".into()),
                    }),
                    rejected_before_target: false,
                    finished: true,
                    provider_id: prov,
                    worker_id: None,
                },
            )
            .await?;
        }

        // Group 3 (count=2, started_at=base+4000): 同 started_at=base+4000，比 Group 4 count 更大。
        for (id, at) in [("g3-1", base + 3_900), ("g3-2", base + 4_000)] {
            seed_failed_run(
                store,
                SeedFailedRun {
                    id,
                    project_id: Some("proj-a"),
                    api_key_id: Some("key-2"),
                    api_key_name: Some("Beta Key"),
                    route_id: "route-b",
                    request_model: Some("claude-4"),
                    model_display_name: Some("Claude 4"),
                    started_at: at,
                    terminal_reason: Some("upstream_error"),
                    failure: Some(FailureDiagnostic {
                        source: Some("upstream".into()),
                        code: Some("upstream_error".into()),
                        message: Some("bad gateway".into()),
                        status_code: Some(502),
                        upstream_code: None,
                    }),
                    rejected_before_target: false,
                    finished: true,
                    provider_id: None,
                    worker_id: Some("worker-1"),
                },
            )
            .await?;
        }

        // Group 4 & Group 5 (均为 count=1, started_at=base+4000): 验证 NULL 稳定排序与 route_id/model 共分组。
        // Group 4: route_id=Some("route-a"), model=None, type=failed, code=Some("no_json_reason"), status_code=None (failure_json IS NULL)
        seed_failed_run(
            store,
            SeedFailedRun {
                id: "g4-1",
                project_id: Some("proj-a"),
                api_key_id: None,
                api_key_name: None,
                route_id: "route-a",
                request_model: None,
                model_display_name: Some("GPT-5"),
                started_at: base + 4_000,
                terminal_reason: Some("no_json_reason"),
                failure: None,
                rejected_before_target: false,
                finished: true,
                provider_id: None,
                worker_id: None,
            },
        )
        .await?;
        // Group 5: route_id=None (未知模型), model=Some("ghost-model"), type=rejected, code=Some("model_not_found"), status_code=Some(404)
        store
            .reject(Rejection {
                ingress: &IngressStart {
                    id: "g5-1".into(),
                    method: "POST".into(),
                    path: "/v1/responses".into(),
                    protocol: "openai".into(),
                },
                outcome: &RejectedOutcome {
                    stage: "route".into(),
                    code: "model_not_found".into(),
                    status_code: 404,
                    failure: Some(FailureDiagnostic::platform(
                        "model_not_found",
                        "missing",
                        404,
                    )),
                },
                metadata: &crate::interaction_observation::RequestMetadata {
                    model: Some("ghost-model".into()),
                    api_key_id: Some("key-1".into()),
                    api_key_name: Some("Alpha Key".into()),
                    project_id: Some("proj-a".into()),
                    project_name: Some("Name proj-a".into()),
                    ..Default::default()
                },
                debug_enabled: false,
                occurred_at: base + 4_000,
                started_at: base + 4_000,
                duration_ms: 1,
            })
            .await?;

        // Group 6 (count=1, started_at=base+2000): 损坏的 failure_json 应安全回退到外层列，不报错。
        store
            .reject(Rejection {
                ingress: &IngressStart {
                    id: "g6-corrupt".into(),
                    method: "POST".into(),
                    path: "/v1/responses".into(),
                    protocol: "openai".into(),
                },
                outcome: &RejectedOutcome {
                    stage: "decode".into(),
                    code: "invalid_request".into(),
                    status_code: 400,
                    failure: None,
                },
                metadata: &crate::interaction_observation::RequestMetadata {
                    model: Some("gpt-5".into()),
                    project_id: Some("proj-a".into()),
                    project_name: Some("Name proj-a".into()),
                    ..Default::default()
                },
                debug_enabled: false,
                occurred_at: base + 2_000,
                started_at: base + 2_000,
                duration_ms: 1,
            })
            .await?;
        set_rejection_failure_json(store, "g6-corrupt", "{not-valid-json").await?;

        // Group 7 (count=1, started_at=base+1000): 落在 top 5 之外，但应计入 total。
        seed_failed_run(
            store,
            SeedFailedRun {
                id: "g7-old",
                project_id: Some("proj-a"),
                api_key_id: None,
                api_key_name: None,
                route_id: "route-b",
                request_model: Some("claude-4"),
                model_display_name: Some("Claude 4"),
                started_at: base + 1_000,
                terminal_reason: Some("timeout"),
                failure: Some(FailureDiagnostic {
                    source: Some("upstream".into()),
                    code: Some("timeout".into()),
                    message: Some("timed out".into()),
                    status_code: None,
                    upstream_code: None,
                }),
                rejected_before_target: false,
                finished: true,
                provider_id: None,
                worker_id: None,
            },
        )
        .await?;

        // 应被排除的噪音：其他项目、无归属项目、取消类拒绝/运行、未结束运行、窗口外（>= window_end）。
        seed_failed_run(
            store,
            SeedFailedRun {
                id: "noise-other-project",
                project_id: Some("proj-b"),
                api_key_id: None,
                api_key_name: None,
                route_id: "route-a",
                request_model: Some("gpt-5"),
                model_display_name: Some("GPT-5"),
                started_at: base + 5_500,
                terminal_reason: Some("upstream_error"),
                failure: Some(FailureDiagnostic::platform("upstream_error", "other", 500)),
                rejected_before_target: false,
                finished: true,
                provider_id: None,
                worker_id: None,
            },
        )
        .await?;
        seed_failed_run(
            store,
            SeedFailedRun {
                id: "noise-unattributed",
                project_id: None,
                api_key_id: None,
                api_key_name: None,
                route_id: "route-a",
                request_model: Some("gpt-5"),
                model_display_name: Some("GPT-5"),
                started_at: base + 5_600,
                terminal_reason: Some("upstream_error"),
                failure: Some(FailureDiagnostic::platform("upstream_error", "none", 500)),
                rejected_before_target: false,
                finished: true,
                provider_id: None,
                worker_id: None,
            },
        )
        .await?;
        seed_failed_run(
            store,
            SeedFailedRun {
                id: "noise-cancelled-run",
                project_id: Some("proj-a"),
                api_key_id: None,
                api_key_name: None,
                route_id: "route-a",
                request_model: Some("gpt-5"),
                model_display_name: Some("GPT-5"),
                started_at: base + 5_700,
                terminal_reason: Some("client_disconnected"),
                failure: None,
                rejected_before_target: false,
                finished: true,
                provider_id: None,
                worker_id: None,
            },
        )
        .await?;
        seed_failed_run(
            store,
            SeedFailedRun {
                id: "noise-unfinished",
                project_id: Some("proj-a"),
                api_key_id: None,
                api_key_name: None,
                route_id: "route-a",
                request_model: Some("gpt-5"),
                model_display_name: Some("GPT-5"),
                started_at: base + 5_800,
                terminal_reason: Some("upstream_error"),
                failure: Some(FailureDiagnostic::platform(
                    "upstream_error",
                    "running",
                    500,
                )),
                rejected_before_target: false,
                finished: false,
                provider_id: None,
                worker_id: None,
            },
        )
        .await?;
        store
            .reject(Rejection {
                ingress: &IngressStart {
                    id: "noise-499".into(),
                    method: "POST".into(),
                    path: "/v1/responses".into(),
                    protocol: "openai".into(),
                },
                outcome: &RejectedOutcome {
                    stage: "ingress".into(),
                    code: "client_disconnected".into(),
                    status_code: 499,
                    failure: None,
                },
                metadata: &crate::interaction_observation::RequestMetadata {
                    model: Some("gpt-5".into()),
                    project_id: Some("proj-a".into()),
                    project_name: Some("Name proj-a".into()),
                    ..Default::default()
                },
                debug_enabled: false,
                occurred_at: base + 5_900,
                started_at: base + 5_900,
                duration_ms: 0,
            })
            .await?;
        store
            .reject(Rejection {
                ingress: &IngressStart {
                    id: "skewed-after-end".into(),
                    method: "POST".into(),
                    path: "/v1/responses".into(),
                    protocol: "openai".into(),
                },
                outcome: &RejectedOutcome {
                    stage: "decode".into(),
                    code: "after_end".into(),
                    status_code: 400,
                    failure: None,
                },
                metadata: &crate::interaction_observation::RequestMetadata {
                    model: Some("gpt-5".into()),
                    project_id: Some("proj-a".into()),
                    project_name: Some("Name proj-a".into()),
                    ..Default::default()
                },
                debug_enabled: false,
                occurred_at: window_end,
                started_at: window_end,
                duration_ms: 0,
            })
            .await?;

        // 3. 默认最多返回 5 组，但 total 覆盖整个窗口内的全部 7 组（2+3+2+1+1+1+1 = 11）。
        let page = store
            .client_error_groups(ClientErrorGroupQuery {
                project_id: Some("proj-a".into()),
                start_at: Some(window_start),
                end_at: Some(window_end),
                ..Default::default()
            })
            .await?;
        assert_eq!(page.total, 11);
        assert_eq!(
            page.items,
            vec![
                ClientErrorGroupSummary {
                    route_id: Some("route-a".into()),
                    model: Some("gpt-5".into()),
                    model_display_name: Some("GPT-5".into()),
                    request_type: "rejected".into(),
                    code: Some("forbidden".into()),
                    status_code: Some(403),
                    count: 2,
                    started_at: base + 5_000,
                },
                ClientErrorGroupSummary {
                    route_id: Some("route-a".into()),
                    model: Some("gpt-5".into()),
                    model_display_name: Some("GPT-5 New".into()),
                    request_type: "failed".into(),
                    code: Some("rate_limited".into()),
                    status_code: Some(429),
                    count: 3,
                    started_at: base + 4_500,
                },
                ClientErrorGroupSummary {
                    route_id: Some("route-b".into()),
                    model: Some("claude-4".into()),
                    model_display_name: Some("Claude 4".into()),
                    request_type: "failed".into(),
                    code: Some("upstream_error".into()),
                    status_code: Some(502),
                    count: 2,
                    started_at: base + 4_000,
                },
                ClientErrorGroupSummary {
                    route_id: Some("route-a".into()),
                    model: None,
                    model_display_name: Some("GPT-5".into()),
                    request_type: "failed".into(),
                    code: Some("no_json_reason".into()),
                    status_code: None,
                    count: 1,
                    started_at: base + 4_000,
                },
                ClientErrorGroupSummary {
                    route_id: None,
                    model: Some("ghost-model".into()),
                    model_display_name: None,
                    request_type: "rejected".into(),
                    code: Some("model_not_found".into()),
                    status_code: Some(404),
                    count: 1,
                    started_at: base + 4_000,
                },
            ]
        );

        // 4. 放开 limit=10 可见损坏 JSON 回退组（g6）与旧组（g7），total 不变。
        let all_groups = store
            .client_error_groups(ClientErrorGroupQuery {
                project_id: Some("proj-a".into()),
                start_at: Some(window_start),
                end_at: Some(window_end),
                limit: Some(10),
                ..Default::default()
            })
            .await?;
        assert_eq!(all_groups.total, 11);
        assert_eq!(all_groups.items.len(), 7);
        assert_eq!(all_groups.items[5].code.as_deref(), Some("invalid_request"));
        assert_eq!(all_groups.items[5].status_code, Some(400));
        assert_eq!(all_groups.items[6].code.as_deref(), Some("timeout"));
        assert_eq!(all_groups.items[6].status_code, None);

        // 5. 过滤器与 client-errors 口径一致：type / model(route_id) / api_key / provider / worker / live_window。
        let rejected_only = store
            .client_error_groups(ClientErrorGroupQuery {
                project_id: Some("proj-a".into()),
                start_at: Some(window_start),
                end_at: Some(window_end),
                request_type: Some("rejected".into()),
                ..Default::default()
            })
            .await?;
        assert_eq!(rejected_only.total, 4);
        assert!(
            rejected_only
                .items
                .iter()
                .all(|item| item.request_type == "rejected")
        );

        let by_route = store
            .client_error_groups(ClientErrorGroupQuery {
                project_id: Some("proj-a".into()),
                start_at: Some(window_start),
                end_at: Some(window_end),
                model: Some("route-b".into()),
                ..Default::default()
            })
            .await?;
        assert_eq!(by_route.total, 3);
        assert_eq!(by_route.items.len(), 2);
        assert!(
            by_route
                .items
                .iter()
                .all(|item| item.route_id.as_deref() == Some("route-b"))
        );

        let by_api_key_name = store
            .client_error_groups(ClientErrorGroupQuery {
                project_id: Some("proj-a".into()),
                start_at: Some(window_start),
                end_at: Some(window_end),
                api_key: Some("Alpha Key".into()),
                ..Default::default()
            })
            .await?;
        assert_eq!(by_api_key_name.total, 3);
        assert_eq!(by_api_key_name.items.len(), 2);

        let by_provider = store
            .client_error_groups(ClientErrorGroupQuery {
                project_id: Some("proj-a".into()),
                start_at: Some(window_start),
                end_at: Some(window_end),
                provider: Some("prov-1".into()),
                ..Default::default()
            })
            .await?;
        assert_eq!(by_provider.total, 2);
        assert_eq!(by_provider.items.len(), 1);
        assert_eq!(by_provider.items[0].count, 2);
        assert_eq!(by_provider.items[0].started_at, base + 3_500);

        let by_worker = store
            .client_error_groups(ClientErrorGroupQuery {
                project_id: Some("proj-a".into()),
                start_at: Some(window_start),
                end_at: Some(window_end),
                worker: Some("worker-1".into()),
                ..Default::default()
            })
            .await?;
        assert_eq!(by_worker.total, 2);
        assert_eq!(by_worker.items.len(), 1);
        assert_eq!(by_worker.items[0].route_id.as_deref(), Some("route-b"));

        let live = store
            .client_error_groups(ClientErrorGroupQuery {
                project_id: Some("proj-a".into()),
                start_at: Some(window_start),
                end_at: Some(window_end),
                live_window: true,
                ..Default::default()
            })
            .await?;
        assert_eq!(live.total, 12);
        assert_eq!(live.items[0].code.as_deref(), Some("after_end"));
        assert_eq!(live.items[0].started_at, window_end);

        // 6. 同 started_at、同 count、同 type 时，非空键排在 NULL 前，且双后端字节序一致。
        let tie_at = base + 9_000;
        for (id, model, failure) in [
            (
                "tie-null-route-null-model",
                None,
                FailureDiagnostic {
                    source: Some("platform".into()),
                    code: Some("bad_request".into()),
                    message: None,
                    status_code: Some(400),
                    upstream_code: None,
                },
            ),
            (
                "tie-null-route-has-model",
                Some("unknown-z"),
                FailureDiagnostic {
                    source: Some("platform".into()),
                    code: Some("bad_request".into()),
                    message: None,
                    status_code: Some(400),
                    upstream_code: None,
                },
            ),
            (
                "tie-route-a-null-code",
                Some("gpt-5"),
                FailureDiagnostic {
                    source: Some("platform".into()),
                    code: None,
                    message: None,
                    status_code: Some(400),
                    upstream_code: None,
                },
            ),
            (
                "tie-route-a-null-status",
                Some("gpt-5"),
                FailureDiagnostic {
                    source: Some("platform".into()),
                    code: Some("alpha".into()),
                    message: None,
                    status_code: None,
                    upstream_code: None,
                },
            ),
            (
                "tie-route-a-status-400",
                Some("gpt-5"),
                FailureDiagnostic {
                    source: Some("platform".into()),
                    code: Some("alpha".into()),
                    message: None,
                    status_code: Some(400),
                    upstream_code: None,
                },
            ),
        ] {
            store
                .reject(Rejection {
                    ingress: &IngressStart {
                        id: id.into(),
                        method: "POST".into(),
                        path: "/v1/responses".into(),
                        protocol: "openai".into(),
                    },
                    outcome: &RejectedOutcome {
                        stage: "decode".into(),
                        code: "fallback".into(),
                        status_code: 400,
                        failure: Some(failure),
                    },
                    metadata: &crate::interaction_observation::RequestMetadata {
                        model: model.map(str::to_owned),
                        project_id: Some("proj-ties".into()),
                        project_name: Some("Name proj-ties".into()),
                        ..Default::default()
                    },
                    debug_enabled: false,
                    occurred_at: tie_at,
                    started_at: tie_at,
                    duration_ms: 1,
                })
                .await?;
        }
        let ties = store
            .client_error_groups(ClientErrorGroupQuery {
                project_id: Some("proj-ties".into()),
                start_at: Some(window_start),
                end_at: Some(window_end),
                ..Default::default()
            })
            .await?;
        assert_eq!(ties.total, 5);
        assert_eq!(
            ties.items
                .iter()
                .map(|item| (
                    item.route_id.as_deref(),
                    item.model.as_deref(),
                    item.code.as_deref(),
                    item.status_code,
                ))
                .collect::<Vec<_>>(),
            vec![
                (Some("route-a"), Some("gpt-5"), Some("alpha"), Some(400)),
                (Some("route-a"), Some("gpt-5"), Some("alpha"), None),
                (Some("route-a"), Some("gpt-5"), None, Some(400)),
                (None, Some("unknown-z"), Some("bad_request"), Some(400)),
                (None, None, Some("bad_request"), Some(400)),
            ]
        );
        Ok(())
    }

    #[tokio::test]
    async fn client_error_groups_sqlite_contract() -> anyhow::Result<()> {
        let pool = crate::test_db::migrated_sqlite_pool_unleased().await?;
        let store = ObservationStore::Sqlite(
            pool,
            crate::flight_recorder::FlightRecorderEngine::degraded(),
        );
        client_error_groups_scenario(&store).await
    }

    #[tokio::test]
    async fn client_error_groups_postgres_when_configured() -> anyhow::Result<()> {
        let Ok(url) =
            std::env::var("STRAVIA_TEST_POSTGRES_URL").or_else(|_| std::env::var("DB_URL"))
        else {
            eprintln!("跳过 PostgreSQL 动态验证：未显式设置 STRAVIA_TEST_POSTGRES_URL 或 DB_URL");
            return Ok(());
        };
        let (isolated, pool) = crate::test_db::pg18_fixture(&url, 1_700_000_000_000, 4).await?;
        let store = ObservationStore::Postgres(
            pool.clone(),
            crate::flight_recorder::FlightRecorderEngine::degraded(),
        );
        let result = client_error_groups_scenario(&store).await;
        pool.close().await;
        let cleanup = isolated.cleanup().await;
        result?;
        cleanup?;
        Ok(())
    }
}
