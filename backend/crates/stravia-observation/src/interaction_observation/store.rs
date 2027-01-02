mod activity;
mod model_rollup;
mod spend;

use super::partition;
use crate::flight_recorder::FlightRecorderEngine;
use anyhow::Context;
use chrono::NaiveDate;
use serde_json::Value;
use sqlx::{PgPool, Row, SqlitePool};
use std::collections::{HashMap, HashSet};
use std::sync::Arc;
use stravia_runtime_contract::protocol::ir::content::ContentFormat;

use super::content_refs::{text_content, value_content};
use super::event_writes::{BlockRow, EventWrites, Progress};
use super::types::{
    ConfirmedUsage, CredentialDiscovery, IngressStart, ObservationEvent, RejectedOutcome, RunEvent,
    RunOutcome, RunStart, parse_item_block_id,
};
use crate::billing::{AttemptAmounts, BillingOutcome, CostBasis};
use crate::content_store::Content;

/// 读取侧拼接可见输出时，不同 Model Turn 的输出以空行分隔，才能按 Markdown 段落换行。
pub(super) const TURN_SEPARATOR: &str = "\n\n";

#[derive(Debug, thiserror::Error, PartialEq, Eq)]
#[error("observation invariant: {code}")]
pub(super) struct PersistInvariantError {
    pub code: &'static str,
}

pub(super) const MISSING_ATTEMPT_AND_TERMINAL: PersistInvariantError =
    invariant("usage_confirmation_missing_attempt_and_terminal");

const fn invariant(code: &'static str) -> PersistInvariantError {
    PersistInvariantError { code }
}

#[derive(Clone)]
pub enum ObservationStore {
    Sqlite(SqlitePool, FlightRecorderEngine),
    Postgres(PgPool, FlightRecorderEngine),
}

// 一个 writer 只有一个有序提交点。两个后端都在首写时开事务，纯文本预览不占连接。
pub(super) struct BatchSlot<DB: sqlx::Database> {
    pub(super) tx: tokio::sync::Mutex<Option<sqlx::WriteTransaction<DB>>>,
    opened: parking_lot::Mutex<Option<std::time::Instant>>,
    batch_usage: bool,
    activity: parking_lot::Mutex<activity::ActivityBatch>,
    // 归属读可能早于首写（会重置 activity），也可能是纯读批次。
    generation_days: parking_lot::Mutex<HashMap<(String, String), NaiveDate>>,
    point: parking_lot::Mutex<SavepointState>,
}

// 观测批只保留一个已确认的命令边界。成功时把释放旧点与建立下一点合成一次
// round trip；ROLLBACK TO 自身保留目标点。SQLx 仍拥有外层事务和诊断子事务，
// 这个中间层使用独立名称，不读写驱动的嵌套深度。外层 COMMIT/ROLLBACK 回收末点。
#[derive(Clone, Copy)]
enum SavepointState {
    Empty,
    Ready,
    // 开点、命令或结算中途取消，或数据库未确认边界：整批只允许回滚。
    Pending,
}

/// 当前命令独占的批事务借用；调用方须交回 `settle` 或 `settle_read`，中途丢弃使整批不能提交。
pub(super) struct CommandPoint<'a, DB: sqlx::Database>(&'a mut sqlx::WriteTransaction<DB>);

impl<DB: sqlx::Database> std::ops::Deref for CommandPoint<'_, DB> {
    type Target = sqlx::ConnectionHandle<'static, DB>;
    fn deref(&self) -> &Self::Target {
        self.0
    }
}
impl<DB: sqlx::Database> std::ops::DerefMut for CommandPoint<'_, DB> {
    fn deref_mut(&mut self) -> &mut Self::Target {
        self.0
    }
}

impl<DB: sqlx::Database> BatchSlot<DB>
where
    for<'c> &'c mut sqlx::ConnectionHandle<'static, DB>: sqlx::Executor<'c, Database = DB>,
{
    /// 在持有外层事务锁时进入新命令；上一个命令未结算或无法建立保存点时拒绝继续。
    pub(super) async fn savepoint<'a>(
        &self,
        outer: &'a mut sqlx::WriteTransaction<DB>,
    ) -> anyhow::Result<CommandPoint<'a, DB>> {
        let previous = std::mem::replace(&mut *self.point.lock(), SavepointState::Pending);
        match previous {
            SavepointState::Empty => {
                sqlx::raw_sql("SAVEPOINT observation_command")
                    .execute(&mut **outer)
                    .await?;
            }
            SavepointState::Ready => {}
            SavepointState::Pending => anyhow::bail!(invariant("unsettled_savepoint")),
        }
        Ok(CommandPoint(outer))
    }

    /// 只允许无副作用且逐句传播错误的 SELECT。成功时没有需要保护的新写入，下一命令
    /// 可以从原保存点回滚。失败和取消仍分别走回滚、禁止整批提交的路径。
    pub(super) async fn settle_read<T>(
        &self,
        tx: CommandPoint<'_, DB>,
        result: anyhow::Result<T>,
    ) -> anyhow::Result<T> {
        if result.is_err() {
            return self.settle(tx, result).await;
        }
        *self.point.lock() = SavepointState::Ready;
        result
    }

    /// 保留成功命令或回滚失败命令。数据库未确认新边界时返回错误并禁止批提交。
    pub(super) async fn settle<T>(
        &self,
        mut tx: CommandPoint<'_, DB>,
        result: anyhow::Result<T>,
    ) -> anyhow::Result<T> {
        let statement = if result.is_ok() {
            "RELEASE SAVEPOINT observation_command; SAVEPOINT observation_command"
        } else {
            "ROLLBACK TO SAVEPOINT observation_command"
        };
        sqlx::raw_sql(statement).execute(&mut *tx).await?;
        *self.point.lock() = SavepointState::Ready;
        result
    }
}

tokio::task_local! {
    static SQLITE_BATCH_TX: Arc<BatchSlot<sqlx::Sqlite>>;
    static POSTGRES_BATCH_TX: Arc<BatchSlot<sqlx::Postgres>>;
}

pub(super) fn current_sqlite_batch() -> Option<Arc<BatchSlot<sqlx::Sqlite>>> {
    SQLITE_BATCH_TX.try_with(Arc::clone).ok()
}

pub(super) fn current_postgres_batch() -> Option<Arc<BatchSlot<sqlx::Postgres>>> {
    POSTGRES_BATCH_TX.try_with(Arc::clone).ok()
}

async fn scoped_batch<DB: sqlx::Database, T, F: Future<Output = anyhow::Result<bool>>>(
    key: &'static tokio::task::LocalKey<Arc<BatchSlot<DB>>>,
    batch_usage: bool,
    work: impl Future<Output = T>,
    commit: impl FnOnce(sqlx::WriteTransaction<DB>, activity::ActivityBatch, bool) -> F,
) -> (T, anyhow::Result<bool>) {
    let slot = Arc::new(BatchSlot {
        batch_usage,
        tx: tokio::sync::Mutex::new(None),
        opened: parking_lot::Mutex::new(None),
        activity: parking_lot::Mutex::default(),
        generation_days: parking_lot::Mutex::default(),
        point: parking_lot::Mutex::new(SavepointState::Empty),
    });
    let output = key.scope(Arc::clone(&slot), work).await;
    let tx = slot.tx.lock().await.take();
    let result = match tx {
        Some(tx) if matches!(*slot.point.lock(), SavepointState::Pending) => tx
            .rollback()
            .await
            .map_err(anyhow::Error::from)
            .and_then(|_| Err(invariant("unsettled_savepoint").into())),
        Some(tx) => {
            let activity = std::mem::take(&mut *slot.activity.lock());
            commit(tx, activity, batch_usage).await
        }
        None => Ok(false),
    };
    if result.is_ok() {
        for (key, day) in slot.generation_days.lock().drain() {
            partition::remember_generation(key, day);
        }
    }
    (output, result)
}

impl ObservationStore {
    /// 批内按 FIFO 执行；调用方只在外层提交成功后发布结果。
    pub(super) async fn with_batch<T>(
        &self,
        batch_usage: bool,
        work: impl Future<Output = T>,
    ) -> (T, anyhow::Result<bool>) {
        match self {
            Self::Sqlite(..) => {
                scoped_batch(&SQLITE_BATCH_TX, batch_usage, work, activity::commit_sqlite).await
            }
            Self::Postgres(..) => {
                scoped_batch(
                    &POSTGRES_BATCH_TX,
                    batch_usage,
                    work,
                    activity::commit_postgres,
                )
                .await
            }
        }
    }

    pub(super) fn batch_hold_exceeded(&self, limit: std::time::Duration) -> bool {
        let since = match self {
            Self::Sqlite(..) => SQLITE_BATCH_TX.try_with(|slot| *slot.opened.lock()),
            Self::Postgres(..) => POSTGRES_BATCH_TX.try_with(|slot| *slot.opened.lock()),
        };
        matches!(since, Ok(Some(started)) if started.elapsed() >= limit)
    }
}

// 来源登记随命令保存点一起回滚；不能在 Rust 的待发布队列中单独维护。
async fn begin_sqlite_write(
    pool: &SqlitePool,
    batch_usage: bool,
) -> anyhow::Result<sqlx::WriteTransaction<sqlx::Sqlite>> {
    let mut tx = pool.begin_write().await?;
    if batch_usage {
        sqlx::query("INSERT INTO stats_usage_batch(id) VALUES (1)")
            .execute(&mut *tx)
            .await?;
    }
    Ok(tx)
}

async fn begin_postgres_write(
    pool: &PgPool,
    _batch_usage: bool,
) -> anyhow::Result<sqlx::WriteTransaction<sqlx::Postgres>> {
    let mut tx = pool.begin_write().await?;
    sqlx::query(crate::pg18::CUSTOM_PLAN)
        .execute(&mut *tx)
        .await?;
    Ok(tx)
}

// 同名 Run 可跨日重复；SQLite 证据没有分区日。
pub(super) type ReferenceRow = (String, String, String, Option<NaiveDate>);
pub(super) type SourceRow = (String, String, Option<String>, Option<NaiveDate>);

#[derive(sqlx::FromRow)]
struct RunOwner {
    partition_day: NaiveDate,
    principal: String,
    root_run_id: String,
    last_event_sequence: i64,
}

// 同批可见的分区日优先于共享提示；命令取消或保存点回滚不能发布路由。
tokio::task_local! {
    static COMMAND_DAY: std::cell::RefCell<Option<(String, NaiveDate)>>;
}

fn stage_day(id: &str, day: NaiveDate) {
    COMMAND_DAY.with(|entry| entry.replace(Some((id.to_owned(), day))));
}

fn publish_day(id: String, day: NaiveDate) {
    if let Some(slot) = current_postgres_batch() {
        slot.activity.lock().days.insert(id, day);
    } else {
        // 独立写由 batch_write! 在返回前提交。
        partition::remember(&id, day);
    }
}

fn publish_generation_day(key: (String, String), day: NaiveDate) {
    if let Some(slot) = current_postgres_batch() {
        slot.generation_days.lock().insert(key, day);
    } else {
        partition::remember_generation(key, day);
    }
}

fn write_candidates(id: &str) -> impl Iterator<Item = Option<NaiveDate>> {
    let pending =
        current_postgres_batch().and_then(|slot| slot.activity.lock().days.get(id).copied());
    partition::candidates_with_pending(id, pending)
}

async fn run_owner(
    tx: &mut sqlx::PgConnection<'_>,
    iid: &str,
    rid: &str,
    lock: bool,
) -> anyhow::Result<Option<RunOwner>> {
    let sql = format!(
        "SELECT r.partition_day,i.principal,i.root_run_id,r.last_event_sequence
        FROM inference_run_observations r JOIN interaction_observations i
          ON (i.partition_day,i.id)=(r.partition_day,r.interaction_id)
        WHERE r.id=$1 AND i.id=$2 AND ($3::date IS NULL OR r.partition_day=$3) {}",
        if lock { "FOR UPDATE OF r" } else { "" }
    );
    for hint in write_candidates(iid) {
        if let Some(owner) = sqlx::query_as::<_, RunOwner>(sqlx::AssertSqlSafe(sql.as_str()))
            .bind(rid)
            .bind(iid)
            .bind(hint)
            .fetch_optional(&mut *tx)
            .await?
        {
            if hint.is_none() {
                stage_day(iid, owner.partition_day);
            }
            return Ok(Some(owner));
        }
    }
    Ok(None)
}

// 首写失败时外层还没有其他修改，可直接回滚；后续写入各有一个保存点。
// 批外调用仍独立提交。写锁计时从真正取得连接开始，不含等待锁的时间。
macro_rules! batch_write {
    ($current:ident, $begin:ident, $pool:expr, |$tx:ident| $body:block) => {{
        let slot = $current();
        let mut guard = match &slot {
            Some(slot) => Some(slot.tx.lock().await),
            None => None,
        };
        if let Some(outer) = guard.as_deref_mut().and_then(Option::as_mut) {
            let slot = slot.as_ref().expect("batch transaction");
            let mut $tx = slot.savepoint(outer).await?;
            let result: anyhow::Result<_> = async { $body }.await;
            slot.settle($tx, result).await
        } else {
            let mut $tx = $begin(&$pool, slot.as_ref().is_some_and(|s| s.batch_usage)).await?;
            if let Some(slot) = &slot {
                // 首写 future 可在预占序号后被取消。缓存只属于取得写锁的这笔事务，
                // 不得沿用上一次已被驱动回滚的水位。
                *slot.activity.lock() = activity::ActivityBatch::default();
                *slot.opened.lock() = Some(std::time::Instant::now());
            }
            let result: anyhow::Result<_> = async { $body }.await;
            match result {
                Ok(value) => {
                    if let Some(mut guard) = guard {
                        *guard = Some($tx);
                    } else {
                        $tx.commit().await?;
                    }
                    Ok(value)
                }
                Err(error) => {
                    if let Some(slot) = &slot {
                        *slot.opened.lock() = None;
                    }
                    // 回滚失败意味着事务边界未知，不能再依据原命令错误降级。
                    $tx.rollback().await?;
                    Err(error)
                }
            }
        }
    }};
}

macro_rules! sqlite_write {
    ($pool:expr, $($args:tt)*) => { batch_write!(current_sqlite_batch, begin_sqlite_write, $pool, $($args)*) };
}

macro_rules! pg_write {
    ($pool:expr, $($args:tt)*) => {{
        let mut command = std::pin::pin!(COMMAND_DAY.scope(Default::default(), async {
            batch_write!(current_postgres_batch, begin_postgres_write, $pool, $($args)*)
        }));
        let result = command.as_mut().await;
        if result.is_ok() && let Some((id, day)) = command.take_value().and_then(std::cell::RefCell::into_inner) {
            publish_day(id, day);
        }
        result
    }};
}

// PostgreSQL 的只读语句也可能令整笔事务进入 aborted 状态。可降级的归属查询
// 必须既看见前一命令写入的证据，也能在查询失败时只回滚到自己的保存点。
macro_rules! pg_read {
    ($pool:expr, |$conn:ident| $body:block) => {
        $crate::interaction_observation::store::pg_read!(@read |$conn| $body, {
            let mut pooled = $pool.acquire().await?;
            let $conn: &mut sqlx::PgConnection<'_> = &mut *pooled;
            $body
        })
    };
    ($pool:expr, custom, |$conn:ident| $body:block) => {
        $crate::interaction_observation::store::pg_read!(@read |$conn| $body, {
            let mut read = $pool.begin_with("BEGIN READ ONLY").await?;
            sqlx::query(crate::pg18::CUSTOM_PLAN).execute(&mut *read).await?;
            let $conn: &mut sqlx::PgConnection<'_> = &mut *read;
            let result = $body;
            read.commit().await?;
            result
        })
    };
    (@read |$conn:ident| $body:block, $standalone:block) => {{
        let slot = $crate::interaction_observation::store::current_postgres_batch();
        let mut guard = match &slot {
            Some(slot) => Some(slot.tx.lock().await),
            None => None,
        };
        if let Some(outer) = guard.as_deref_mut().and_then(Option::as_mut) {
            let slot = slot.as_ref().expect("batch transaction");
            let mut read = slot.savepoint(outer).await?;
            let $conn: &mut sqlx::PgConnection<'_> = &mut *read;
            let result: anyhow::Result<_> = async { Ok($body) }.await;
            slot.settle_read(read, result).await?
        } else {
            drop(guard);
            $standalone
        }
    }};
}
pub(super) use pg_read;

macro_rules! sqlite_read {
    ($pool:expr, |$conn:ident| $body:block) => {{
        if let Some(_slot) = current_sqlite_batch() {
            let mut _guard = _slot.tx.lock().await;
            if let Some(_outer) = _guard.as_mut() {
                let $conn: &mut sqlx::SqliteConnection<'_> = &mut **_outer;
                $body
            } else {
                drop(_guard);
                let mut _pooled = $pool.acquire().await?;
                let $conn: &mut sqlx::SqliteConnection<'_> = &mut *_pooled;
                $body
            }
        } else {
            let mut _pooled = $pool.acquire().await?;
            let $conn: &mut sqlx::SqliteConnection<'_> = &mut *_pooled;
            $body
        }
    }};
}

pub struct Admission<'a> {
    pub start: &'a RunStart,
    pub metadata: Option<&'a super::RequestMetadata>,
    pub interaction_id: &'a str,
    pub generation_root_id: Option<&'a str>,
    pub generation_parent_id: Option<&'a str>,
    pub has_new_user: bool,
    /// Ingress receipt stamped by Run Attribution; the run's started_at and the
    /// merge windows derive from it.
    pub ingress_received_at: i64,
    pub parent_run_id: Option<&'a str>,
    pub parent_interaction_id: Option<&'a str>,
    pub debug_enabled: bool,
    pub inferred_retry: bool,
    pub grouping_reason: &'a str,
    pub diagnostic_source_run_id: Option<&'a str>,
    pub interrupt_parent: bool,
    pub now: i64,
    /// 与准入同一事务落库的随附事件（父链缺口、Retained Tail 诊断），按序紧随 `run_admitted`。
    /// 它们是可选诊断：写入失败只回滚随附部分，准入本身照常提交。
    pub follow_ups: &'a [RunEvent],
}

/// 准入结果。`event`（`run_admitted`）必定已提交；随附事件整体成败，失败原因留在
/// `follow_up_failure`，由调用方决定记缺口还是只告警。
#[derive(Debug)]
pub struct Admitted {
    pub event: ObservationEvent,
    pub follow_ups: Vec<ObservationEvent>,
    pub follow_up_failure: Option<anyhow::Error>,
}

pub(super) struct Rejection<'a> {
    pub ingress: &'a IngressStart,
    pub outcome: &'a RejectedOutcome,
    pub metadata: &'a super::RequestMetadata,
    pub debug_enabled: bool,
    pub occurred_at: i64,
    pub started_at: i64,
    pub duration_ms: i64,
}

/// 一轮 Model Turn 的首个源批次：Turn 开始、首个 attempt 开始、用户输入与工具结果。
pub(super) struct TurnStart<'a> {
    pub turn: &'a RunEvent,
    pub at: i64,
    pub attempt: Option<&'a RunEvent>,
    pub attempt_at: i64,
    pub input: Option<&'a [String]>,
    pub input_at: i64,
    pub tool_results: &'a [(RunEvent, i64)],
    /// 客户端工具结果先于用户输入到达：事件序号按生产方到达顺序分配。
    pub tools_first: bool,
    pub leading: &'a [(RunEvent, i64)],
}

/// 首轮写入里输入事件与工具结果事件在“额外事件”中的位置（0 或 1）。
/// 序号按生产方到达顺序分配，而不是按存储实现的写入顺序。
fn extra_slots(start: &TurnStart<'_>) -> (usize, usize) {
    let has_input = start.input.is_some();
    let has_tools = !start.tool_results.is_empty();
    if start.tools_first {
        (usize::from(has_tools), 0)
    } else {
        (0, usize::from(has_input))
    }
}

/// 一次收到的客户端工具结果在写入前的准备：逐项元数据与待登记正文。
/// 首轮写入与独立的工具结果写入共用，保证两条路径对同一批事件的取舍一致。
struct PreparedTools {
    /// `(tool_id, is_error)`，与 `units` 同序，下标即 ordinal。
    tools: Vec<(String, bool)>,
    units: Vec<Content>,
    /// 合成事件行的发生时间：批内首个结果的到达时间。
    first_at: i64,
    /// 批内最晚的到达时间。
    latest_at: i64,
}

impl PreparedTools {
    fn new(events: &[(RunEvent, i64)]) -> anyhow::Result<Self> {
        let first_at = events
            .first()
            .map(|(_, at)| *at)
            .context("client tool result batch is empty")?;
        let mut tools = Vec::with_capacity(events.len());
        let mut units = Vec::with_capacity(events.len());
        let mut latest_at = first_at;
        for (event, at) in events {
            let RunEvent::ClientToolResult {
                tool_id,
                content,
                is_error,
            } = event
            else {
                anyhow::bail!("client tool result batch contains another event kind");
            };
            tools.push((tool_id.clone(), *is_error));
            units.push(value_content(content));
            latest_at = latest_at.max(*at);
        }
        Ok(Self {
            tools,
            units,
            first_at,
            latest_at,
        })
    }
}

/// Turn 开始前缓冲的普通事件（凭据映射），序列化在开启事务之前完成。
struct PreparedLeading<'a> {
    event: &'a RunEvent,
    at: i64,
    kind: String,
    payload: Value,
}

/// 首轮写入里与后端无关的准备：序列化、拆分正文单元、汇总活动时间与事件条数。
struct PreparedTurnStart<'a> {
    /// 合并了首个 attempt 的 `model_turn_started` 载荷。
    turn_payload: Value,
    leading: Vec<PreparedLeading<'a>>,
    input_units: Option<Vec<Content>>,
    tools: Option<PreparedTools>,
    /// 本次写入涉及的最晚事件时间（不含 attempt 开始时间）。
    latest_at: i64,
    /// 本次写入产生的事件行数，即需要预占的序号个数。
    durable_count: usize,
}

impl<'a> PreparedTurnStart<'a> {
    fn new(start: &TurnStart<'a>) -> anyhow::Result<Self> {
        let mut turn_attrs = attrs_without_kind(start.turn)?;
        if let Some(attempt) = start.attempt {
            turn_attrs.insert(
                "attempt".into(),
                Value::Object(attrs_without_kind(attempt)?),
            );
            turn_attrs.insert("attempt_at".into(), Value::from(start.attempt_at));
        }
        let mut latest_at = start.at;
        let mut leading = Vec::with_capacity(start.leading.len());
        // 不携带发现的凭据映射没有可展示内容，与批量落库路径一样不占事件行。
        for (event, at) in start
            .leading
            .iter()
            .filter(|(event, _)| !is_empty_credential_mapping(event))
        {
            let payload = serde_json::to_value(event)?;
            let kind = event_kind(&payload)?;
            latest_at = latest_at.max(*at);
            leading.push(PreparedLeading {
                event,
                at: *at,
                kind,
                payload,
            });
        }
        let input_units = start.input.map(split_user_input);
        if input_units.is_some() {
            latest_at = latest_at.max(start.input_at);
        }
        let tools = (!start.tool_results.is_empty())
            .then(|| PreparedTools::new(start.tool_results))
            .transpose()?;
        if let Some(tools) = &tools {
            latest_at = latest_at.max(tools.latest_at);
        }
        let durable_count =
            1 + leading.len() + usize::from(input_units.is_some()) + usize::from(tools.is_some());
        Ok(Self {
            turn_payload: Value::Object(turn_attrs),
            leading,
            input_units,
            tools,
            latest_at,
            durable_count,
        })
    }
}

/// 一次首轮写入分到的事件序号按角色排开：Turn 开始，随后是前置事件，
/// 最后是输入与工具结果两个额外事件（先后按生产方到达顺序）。序号取自后端实际分配的值，不假设连续。
struct TurnLayout<'s> {
    turn: i64,
    leading: &'s [i64],
    /// 首个 attempt 并入 Turn 开始行，它的投影行记录最后一个前置事件（无前置则 Turn 开始）的序号。
    attempt: i64,
    input: Option<i64>,
    tools: Option<i64>,
    last: i64,
}

impl<'s> TurnLayout<'s> {
    fn new(start: &TurnStart<'_>, leading: usize, sequences: &'s [i64]) -> anyhow::Result<Self> {
        let has_input = start.input.is_some();
        let has_tools = !start.tool_results.is_empty();
        anyhow::ensure!(
            sequences.len() == 1 + leading + usize::from(has_input) + usize::from(has_tools),
            "turn start allocated an unexpected number of event sequences"
        );
        let (input_slot, tool_slot) = extra_slots(start);
        let extras = &sequences[1 + leading..];
        Ok(Self {
            turn: sequences[0],
            leading: &sequences[1..=leading],
            attempt: sequences[leading],
            input: has_input.then(|| extras[input_slot]),
            tools: has_tools.then(|| extras[tool_slot]),
            last: sequences.iter().copied().max().unwrap_or(sequences[0]),
        })
    }
}

impl ObservationStore {
    pub fn new(
        sqlite: Option<SqlitePool>,
        postgres: Option<PgPool>,
        flight_recorder: FlightRecorderEngine,
    ) -> anyhow::Result<Self> {
        match (sqlite, postgres) {
            (Some(pool), None) => Ok(Self::Sqlite(pool, flight_recorder)),
            (None, Some(pool)) => Ok(Self::Postgres(pool, flight_recorder)),
            _ => anyhow::bail!("interaction observation requires exactly one SQL backend"),
        }
    }

    pub(super) fn flight_recorder(&self) -> &FlightRecorderEngine {
        match self {
            Self::Sqlite(_, fr) | Self::Postgres(_, fr) => fr,
        }
    }

    /// 批量按内容摘要从共享数据库 `contents` 表还原原始字节（用于 Bundle Export 无损回填与固化补存）。
    pub(super) async fn resolve_contents_by_digests(
        &self,
        digests: &[[u8; 32]],
    ) -> anyhow::Result<HashMap<String, Vec<u8>>> {
        if digests.is_empty() {
            return Ok(HashMap::new());
        }
        type DigestLookupRow = (Vec<u8>, Vec<u8>, i64, i64, Vec<u8>);
        let mut out = HashMap::new();
        for chunk in digests.chunks(200) {
            let rows: Vec<DigestLookupRow> = match self {
                Self::Sqlite(pool, _) => {
                    let mut qb = sqlx::QueryBuilder::<sqlx::Sqlite>::new(
                        "SELECT digest, digest, CAST(format AS BIGINT), raw_len, body FROM contents WHERE digest IN (",
                    );
                    let mut sep = qb.separated(",");
                    for d in chunk {
                        sep.push_bind(d.as_slice());
                    }
                    sep.push_unseparated(")");
                    qb.build_query_as().fetch_all(pool).await?
                }
                Self::Postgres(pool, _) => {
                    // 旧帧保存 SHA-256 键；仅用其定位，正文仍按迁移后的 BLAKE3 校验。
                    sqlx::query_as("SELECT digest, digest, format::bigint, raw_len, body FROM contents WHERE digest=ANY($1::bytea[])
                        UNION ALL SELECT legacy_digest, digest, format::bigint, raw_len, body FROM contents WHERE legacy_digest=ANY($1::bytea[])")
                        .bind(chunk.iter().map(|d| d.as_slice()).collect::<Vec<_>>())
                        .fetch_all(pool).await?
                }
            };
            for (key, digest_bytes, format_code, raw_len, body) in rows {
                let hex_key = super::hex(&key);
                if let Ok(decoded) =
                    crate::content_store::decode_body((0, digest_bytes, format_code, raw_len, body))
                {
                    out.insert(hex_key, decoded.bytes);
                }
            }
        }
        Ok(out)
    }

    /// 校验给定的内容摘要集合中，哪些已经被指定 `interaction_id` 的数据库观测行直接引用保护。
    /// 未在返回集合中的摘要在 Error Promotion 时必须补存到本地 `pinned/cas/`，防止跨交互删除产生悬空引用。
    pub(super) async fn content_digests_protected_by_interaction(
        &self,
        interaction_id: &str,
        digests: &[[u8; 32]],
    ) -> anyhow::Result<HashSet<String>> {
        if digests.is_empty() {
            return Ok(HashSet::new());
        }
        let mut protected = HashSet::new();
        for chunk in digests.chunks(200) {
            let rows: Vec<Vec<u8>> = match self {
                Self::Sqlite(pool, _) => {
                    let mut qb = sqlx::QueryBuilder::<sqlx::Sqlite>::new(
                        "SELECT DISTINCT c.digest FROM contents c WHERE c.digest IN (",
                    );
                    let mut sep = qb.separated(",");
                    for d in chunk {
                        sep.push_bind(d.as_slice());
                    }
                    sep.push_unseparated(") AND EXISTS(SELECT 1 FROM observation_event_contents ec JOIN observation_events e ON e.sequence=ec.sequence WHERE ec.content_id=c.id AND e.interaction_id=");
                    qb.push_bind(interaction_id);
                    qb.push(")");
                    qb.build_query_scalar().fetch_all(pool).await?
                }
                Self::Postgres(pool, _) => {
                    // 这里只读已提交的保护引用。提示只加速正命中，未决摘要仍须跨日复核。
                    let mut pending: HashSet<&[u8]> = chunk.iter().map(|d| d.as_slice()).collect();
                    let mut found = Vec::new();
                    for day in partition::candidates(interaction_id) {
                        let keys: Vec<_> = pending.iter().copied().collect();
                        let hits: Vec<Vec<u8>> = sqlx::query_scalar(
                            "SELECT DISTINCT c.digest FROM observation_events e CROSS JOIN LATERAL unnest(e.content_ids) cid
                             JOIN contents c ON c.id=cid WHERE c.digest=ANY($1::bytea[]) AND e.interaction_id=$2
                               AND ($3::date IS NULL OR e.partition_day=$3)",
                        ).bind(keys).bind(interaction_id).bind(day).persistent(false).fetch_all(pool).await?;
                        for hit in hits {
                            pending.remove(hit.as_slice());
                            found.push(hit);
                        }
                        if pending.is_empty() {
                            break;
                        }
                    }
                    found
                }
            };
            for d in rows {
                protected.insert(super::hex(&d));
            }
        }
        Ok(protected)
    }

    /// 多实例共享数据库孤儿对账：返回给定本地固化清单归属 ID 中仍在数据库存活的集合。
    pub(super) async fn existing_owner_ids(
        &self,
        interaction_ids: &[String],
        rejection_ids: &[String],
    ) -> anyhow::Result<(HashSet<String>, HashSet<String>)> {
        let mut live_interactions = HashSet::new();
        for chunk in interaction_ids.chunks(200) {
            let rows: Vec<String> = match self {
                Self::Sqlite(pool, _) => {
                    let mut qb = sqlx::QueryBuilder::<sqlx::Sqlite>::new(
                        "SELECT id FROM interaction_observations WHERE id IN (",
                    );
                    let mut sep = qb.separated(",");
                    for id in chunk {
                        sep.push_bind(id);
                    }
                    sep.push_unseparated(")");
                    qb.build_query_scalar().fetch_all(pool).await?
                }
                Self::Postgres(pool, _) => {
                    let mut qb = sqlx::QueryBuilder::<sqlx::Postgres>::new(
                        "SELECT id FROM interaction_observations WHERE id IN (",
                    );
                    let mut sep = qb.separated(",");
                    for id in chunk {
                        sep.push_bind(id);
                    }
                    sep.push_unseparated(")");
                    qb.build_query_scalar().fetch_all(pool).await?
                }
            };
            live_interactions.extend(rows);
        }
        let mut live_rejections = HashSet::new();
        for chunk in rejection_ids.chunks(200) {
            let rows: Vec<String> = match self {
                Self::Sqlite(pool, _) => {
                    let mut qb = sqlx::QueryBuilder::<sqlx::Sqlite>::new(
                        "SELECT id FROM rejected_request_observations WHERE id IN (",
                    );
                    let mut sep = qb.separated(",");
                    for id in chunk {
                        sep.push_bind(id);
                    }
                    sep.push_unseparated(")");
                    qb.build_query_scalar().fetch_all(pool).await?
                }
                Self::Postgres(pool, _) => {
                    let mut qb = sqlx::QueryBuilder::<sqlx::Postgres>::new(
                        "SELECT id FROM rejected_request_observations WHERE id IN (",
                    );
                    let mut sep = qb.separated(",");
                    for id in chunk {
                        sep.push_bind(id);
                    }
                    sep.push_unseparated(")");
                    qb.build_query_scalar().fetch_all(pool).await?
                }
            };
            live_rejections.extend(rows);
        }
        Ok((live_interactions, live_rejections))
    }

    #[cfg(test)]
    async fn attempt_usage(&self, attempt_id: &str) -> anyhow::Result<Option<ConfirmedUsage>> {
        type UsageRow = (
            Option<i64>,
            Option<i64>,
            Option<i64>,
            Option<i64>,
            Option<i64>,
            Option<i64>,
            Option<i64>,
            Option<i64>,
        );
        let row: Option<UsageRow> = match self {
            Self::Sqlite(pool, _) => sqlite_read!(pool, |conn| {
                sqlx::query_as("SELECT input_tokens,output_tokens,cache_read_tokens,cache_write_tokens,reasoning_tokens,image_count,input_characters,audio_duration_ms FROM target_attempt_observations WHERE id=? AND usage_recorded=1").bind(attempt_id).fetch_optional(conn).await?
            }),
            Self::Postgres(pool, _) => pg_read!(pool, |conn| {
                sqlx::query_as("SELECT input_tokens,output_tokens,cache_read_tokens,cache_write_tokens,reasoning_tokens,image_count,input_characters,audio_duration_ms FROM target_attempt_observations WHERE id=$1 AND usage_recorded").bind(attempt_id).fetch_optional(conn).await?
            }),
        };
        Ok(row.map(
            |(
                input_tokens,
                output_tokens,
                cache_read_tokens,
                cache_write_tokens,
                reasoning_tokens,
                image_count,
                input_characters,
                audio_duration_ms,
            )| ConfirmedUsage {
                input_tokens,
                output_tokens,
                cache_read_tokens,
                cache_write_tokens,
                reasoning_tokens,
                image_count,
                input_characters,
                audio_duration_ms,
                coverage: None,
            },
        ))
    }

    pub(super) async fn artifact_available(&self, id: &str, now: i64) -> anyhow::Result<bool> {
        Ok(match self {
            Self::Sqlite(pool, _) => sqlx::query_scalar::<_, bool>(
                "SELECT EXISTS(SELECT 1 FROM artifacts WHERE id=? AND state='ready' AND expires_at>?)")
                .bind(id).bind(now).fetch_one(pool).await?,
            Self::Postgres(pool, _) => sqlx::query_scalar::<_, bool>(
                "SELECT EXISTS(SELECT 1 FROM artifacts WHERE id=$1 AND state='ready' AND expires_at>to_timestamp($2::bigint/1000.0))")
                .bind(id).bind(now).fetch_one(pool).await?,
        })
    }

    /// 成功交付先结算客户端分支，尾源与待回传工具 ID 在同一事务落盘；Finish 再补齐执行度量，
    /// 后台活动独立保留。交付时间是幂等键，既有失败和真实 User 中断均不可被晚到收据覆盖。
    /// 事务失败时结算与尾源一起回滚，由调用方记为一个观察缺口。
    #[tracing::instrument(
        target = "stravia::perf",
        name = "observation.writer.persist_client_completion",
        skip_all
    )]
    pub(super) async fn persist_client_completion(
        &self,
        run_id: &str,
        interaction_id: &str,
        delivered_at: i64,
        waiting_client: bool,
        tail: Option<TailSource<'_>>,
    ) -> anyhow::Result<Option<ObservationEvent>> {
        let completion = ClientCompletionWrite {
            delivered_at,
            waiting_client,
            tail,
        };
        match self {
            Self::Sqlite(pool, _) => {
                sqlite_write!(pool, |tx| {
                    let seq = next_sqlite(&mut tx).await?;
                    if let Some((status, recorded_at)) = apply_client_completion_sqlite(
                        &mut tx,
                        run_id,
                        interaction_id,
                        &completion,
                        seq,
                    )
                    .await?
                    {
                        recompute_status_sqlite(&mut tx, interaction_id, seq).await?;
                        let payload = state_payload(&status, None);
                        insert_event_sqlite(
                            &mut tx,
                            EventInsert {
                                sequence: seq,
                                occurred_at: recorded_at,
                                interaction_id: Some(interaction_id),
                                run_id: Some(run_id),
                                rejection_id: None,
                                kind: "run_state_changed",
                                payload: &payload,
                            },
                        )
                        .await?;
                        Ok(Some(event(
                            seq,
                            recorded_at,
                            Some(interaction_id),
                            Some(run_id),
                            None,
                            "run_state_changed",
                            payload,
                        )))
                    } else {
                        Ok(None)
                    }
                })
            }
            Self::Postgres(pool, _) => pg_write!(pool, |tx| {
                let Some(RunOwner {
                    partition_day: day, ..
                }) = run_owner(&mut tx, interaction_id, run_id, false).await?
                else {
                    return Ok(None);
                };
                let Some((status, recorded_at)) = apply_client_completion_postgres(
                    &mut tx,
                    day,
                    run_id,
                    interaction_id,
                    &completion,
                )
                .await?
                else {
                    return Ok(None);
                };
                let payload = state_payload(&status, None);
                let seq = append_on_day(
                    &mut tx,
                    Some(day),
                    interaction_id,
                    run_id,
                    recorded_at,
                    "run_state_changed",
                    &payload,
                )
                .await?;
                set_run_sequence(&mut tx, day, run_id, seq).await?;
                refresh_interaction_postgres(&mut tx, interaction_id, seq, None, Some(day)).await?;
                Ok(Some(event(
                    seq,
                    recorded_at,
                    Some(interaction_id),
                    Some(run_id),
                    None,
                    "run_state_changed",
                    payload,
                )))
            }),
        }
    }

    pub(super) async fn tail_sources_by_hashes(
        &self,
        principal: &str,
        project_id: Option<&str>,
        excluding: &str,
        hashes: &[String],
        now: i64,
    ) -> anyhow::Result<Vec<SourceRow>> {
        if hashes.is_empty() {
            return Ok(Vec::new());
        }
        // 只多取 1 行用于保留上层 `> MAX_CANDIDATES` 的 resource_limit 语义，同时按最新优先返回以复用单次祖先链展开。
        let limit = (crate::history_tail::MAX_CANDIDATES + 1) as i64;
        Ok(match self {
            Self::Sqlite(pool, _) => sqlite_read!(pool, |conn| {
                let mut builder = sqlx::QueryBuilder::new(
                    "SELECT run_id,interaction_id,generation_node_id,NULL FROM observation_tail_sources s JOIN interaction_observations i ON i.id=s.interaction_id WHERE s.principal=",
                );
                builder.push_bind(principal);
                builder
                    .push(" AND i.project_id IS NOT DISTINCT FROM ")
                    .push_bind(project_id);
                builder.push(" AND run_id<>");
                builder.push_bind(excluding);
                builder.push(" AND expires_at>");
                builder.push_bind(now);
                builder.push(" AND last_unit_hash IN (");
                let mut separated = builder.separated(", ");
                for hash in hashes {
                    separated.push_bind(hash);
                }
                separated.push_unseparated(") ORDER BY expires_at DESC, run_id DESC LIMIT ");
                builder.push_bind(limit);
                builder.build_query_as().fetch_all(conn).await?
            }),
            Self::Postgres(pool, _) => pg_read!(pool, |conn| {
                // 全局投影已按同日归属写入项目；单语句快照包含同批次尚未提交的写入。
                sqlx::query_as(
                    "SELECT run_id,interaction_id,generation_node_id,partition_day
                     FROM observation_tail_source_index
                     WHERE principal=$1 AND last_unit_hash=ANY($5::text[]) AND expires_at>$4
                       AND project_id IS NOT DISTINCT FROM $2 AND run_id<>$3
                     ORDER BY expires_at DESC,run_id DESC LIMIT $6",
                )
                .bind(principal)
                .bind(project_id)
                .bind(excluding)
                .bind(pg_time(now)?)
                .bind(hashes)
                .bind(limit)
                .fetch_all(conn)
                .await?
            }),
        })
    }

    pub(super) async fn pending_tool_sources(
        &self,
        principal: &str,
        project_id: Option<&str>,
        tool_ids: &[String],
        now: i64,
    ) -> anyhow::Result<Vec<ReferenceRow>> {
        if tool_ids.is_empty() {
            return Ok(Vec::new());
        }
        Ok(match self {
            Self::Sqlite(pool, _) => sqlite_read!(pool, |conn| {
                let mut builder = sqlx::QueryBuilder::new(
                    "SELECT tool_id,run_id,interaction_id,NULL FROM observation_pending_tools s JOIN interaction_observations i ON i.id=s.interaction_id WHERE s.principal=",
                );
                builder.push_bind(principal);
                builder
                    .push(" AND i.project_id IS NOT DISTINCT FROM ")
                    .push_bind(project_id);
                builder.push(" AND expires_at>");
                builder.push_bind(now);
                builder.push(" AND tool_id IN (");
                let mut separated = builder.separated(", ");
                for id in tool_ids {
                    separated.push_bind(id);
                }
                separated.push_unseparated(") ORDER BY expires_at DESC, run_id DESC");
                builder.build_query_as().fetch_all(conn).await?
            }),
            Self::Postgres(pool, _) => pg_read!(pool, |conn| {
                let mut builder = sqlx::QueryBuilder::new(
                    "SELECT s.ref_key,run_id,interaction_id,s.partition_day FROM observation_ephemeral_refs s JOIN interaction_observations i ON i.id=s.interaction_id AND i.partition_day=s.partition_day WHERE s.ref_kind=2 AND s.principal=",
                );
                builder.push_bind(principal);
                builder
                    .push(" AND i.project_id IS NOT DISTINCT FROM ")
                    .push_bind(project_id);
                builder.push(" AND expires_at>");
                builder.push_bind(pg_time(now)?);
                builder.push(" AND s.ref_key IN (");
                let mut separated = builder.separated(", ");
                for id in tool_ids {
                    separated.push_bind(id);
                }
                separated.push_unseparated(") ORDER BY expires_at DESC, run_id DESC");
                builder.build_query_as().fetch_all(conn).await?
            }),
        })
    }

    pub(super) async fn delivered_marker_sources(
        &self,
        principal: &str,
        project_id: Option<&str>,
        excluding: &str,
        marker_references: &[String],
        now: i64,
    ) -> anyhow::Result<Vec<ReferenceRow>> {
        if marker_references.is_empty() {
            return Ok(Vec::new());
        }
        Ok(match self {
            Self::Sqlite(pool, _) => sqlite_read!(pool, |conn| {
                let mut builder = sqlx::QueryBuilder::new(
                    "SELECT marker_reference,run_id,interaction_id,NULL FROM observation_delivered_markers s JOIN interaction_observations i ON i.id=s.interaction_id WHERE s.principal=",
                );
                builder.push_bind(principal);
                builder
                    .push(" AND i.project_id IS NOT DISTINCT FROM ")
                    .push_bind(project_id);
                builder.push(" AND run_id<>");
                builder.push_bind(excluding);
                builder.push(" AND expires_at>");
                builder.push_bind(now);
                builder.push(" AND marker_reference IN (");
                let mut separated = builder.separated(", ");
                for reference in marker_references {
                    separated.push_bind(reference);
                }
                separated.push_unseparated(") ORDER BY expires_at DESC, run_id DESC");
                builder.build_query_as().fetch_all(conn).await?
            }),
            Self::Postgres(pool, _) => pg_read!(pool, |conn| {
                let mut builder = sqlx::QueryBuilder::new(
                    "SELECT s.ref_key,run_id,interaction_id,s.partition_day FROM observation_ephemeral_refs s JOIN interaction_observations i ON i.id=s.interaction_id AND i.partition_day=s.partition_day WHERE s.ref_kind=1 AND s.principal=",
                );
                builder.push_bind(principal);
                builder
                    .push(" AND i.project_id IS NOT DISTINCT FROM ")
                    .push_bind(project_id);
                builder.push(" AND run_id<>");
                builder.push_bind(excluding);
                builder.push(" AND expires_at>");
                builder.push_bind(pg_time(now)?);
                builder.push(" AND s.ref_key IN (");
                let mut separated = builder.separated(", ");
                for reference in marker_references {
                    separated.push_bind(reference);
                }
                separated.push_unseparated(") ORDER BY expires_at DESC, run_id DESC");
                builder.build_query_as().fetch_all(conn).await?
            }),
        })
    }

    pub(super) async fn client_tool_result_sources(
        &self,
        principal: &str,
        project_id: Option<&str>,
        tool_ids: &[String],
    ) -> anyhow::Result<Vec<SourceRow>> {
        if tool_ids.is_empty() {
            return Ok(Vec::new());
        }
        // 保留部分索引的 IN 谓词；完整输入证明由 Attribution 校验，不能按 ID 全局去重。
        const SELECT: &str = "SELECT DISTINCT r.id,r.interaction_id,r.generation_node_id,NULL
            FROM observation_events e
            JOIN inference_run_observations r ON r.id=e.run_id
            JOIN interaction_observations i ON i.id=r.interaction_id
            JOIN observation_event_contents tr ON tr.sequence=e.sequence AND tr.tool_id IS NOT NULL
            WHERE e.kind='client_tool_result' AND i.principal=";
        Ok(match self {
            Self::Sqlite(pool, _) => sqlite_read!(pool, |conn| {
                let mut builder = sqlx::QueryBuilder::new(SELECT);
                builder.push_bind(principal);
                builder
                    .push(" AND i.project_id IS NOT DISTINCT FROM ")
                    .push_bind(project_id);
                builder.push(" AND tr.tool_id IN (");
                let mut separated = builder.separated(", ");
                for id in tool_ids {
                    separated.push_bind(id);
                }
                separated.push_unseparated(")");
                builder.push(" ORDER BY r.id LIMIT ");
                builder.push(super::tail::MAX_CANDIDATES + 1);
                builder.build_query_as().fetch_all(conn).await?
            }),
            Self::Postgres(pool, _) => pg_read!(pool, |conn| {
                let mut builder = sqlx::QueryBuilder::new("SELECT DISTINCT r.id,r.interaction_id,r.generation_node_id,r.partition_day
                    FROM observation_events e
                    JOIN inference_run_observations r ON r.id=e.run_id AND r.partition_day=e.partition_day
                    JOIN interaction_observations i ON i.id=r.interaction_id AND i.partition_day=r.partition_day
                    WHERE e.kind='client_tool_result' AND i.principal=");
                builder.push_bind(principal);
                builder
                    .push(" AND i.project_id IS NOT DISTINCT FROM ")
                    .push_bind(project_id);
                builder
                    .push(" AND e.tool_ids IS NOT NULL AND e.tool_ids && ")
                    .push_bind(tool_ids);
                builder.push(" ORDER BY r.id LIMIT ");
                builder.push(super::tail::MAX_CANDIDATES + 1);
                builder.build_query_as().fetch_all(conn).await?
            }),
        })
    }

    pub(super) async fn tail_generation_node(
        &self,
        run_id: &str,
        principal: &str,
        interaction_id: &str,
        day: Option<NaiveDate>,
    ) -> anyhow::Result<Option<String>> {
        Ok(match self {
            Self::Sqlite(pool, _) => sqlite_read!(pool, |conn| {
                sqlx::query_scalar(
                    "SELECT generation_node_id FROM observation_tail_sources WHERE run_id=?",
                )
                .bind(run_id)
                .fetch_optional(conn)
                .await?
                .flatten()
            }),
            Self::Postgres(pool, _) => pg_read!(pool, |conn| {
                if let Some(day) = day {
                    sqlx::query_scalar("SELECT generation_node_id FROM observation_tail_source_index
                        WHERE partition_day=$1 AND run_id=$2 AND principal=$3 AND interaction_id=$4")
                        .bind(day).bind(run_id).bind(principal).bind(interaction_id)
                        .fetch_optional(conn).await?.flatten()
                } else {
                    sqlx::query_scalar(
                        "SELECT generation_node_id FROM observation_tail_sources WHERE run_id=$1",
                    )
                    .bind(run_id)
                    .fetch_optional(conn)
                    .await?
                    .flatten()
                }
            }),
        })
    }

    pub(super) async fn delivery_completed_at(&self, run_id: &str) -> anyhow::Result<Option<i64>> {
        Ok(match self {
            Self::Sqlite(pool, _) => sqlite_read!(pool, |conn| {
                sqlx::query_scalar(
                    "SELECT delivery_completed_at FROM inference_run_observations WHERE id=?",
                )
                .bind(run_id)
                .fetch_optional(conn)
                .await?
                .flatten()
            }),
            Self::Postgres(pool, _) => pg_read!(pool, |conn| {
                sqlx::query_scalar(
                    "SELECT (extract(epoch from delivery_completed_at)*1000)::bigint FROM inference_run_observations WHERE id=$1",
                )
                .bind(run_id)
                .fetch_optional(conn)
                .await?
                .flatten()
            }),
        })
    }

    // 只有 GroupingIndex::assign 能证明无父 Run 或跨交互分支的 ID 是刚生成的。
    // 直接传入的 Admission 允许同一交互内无父 Run 的兄弟，不能据此重定分区。
    pub(super) async fn admit_assigned(
        &self,
        admission: Admission<'_>,
    ) -> anyhow::Result<Admitted> {
        // 两条路径共享一个准入 future，避免写入循环在栈上嵌套两份完整事务。
        let fresh = admission.parent_run_id.is_none() || admission.parent_interaction_id.is_some();
        Box::pin(self.persist_admission(admission, fresh)).await
    }

    #[cfg(any(test, feature = "test-support"))]
    pub async fn admit(&self, admission: Admission<'_>) -> anyhow::Result<Admitted> {
        self.persist_admission(admission, false).await
    }

    #[tracing::instrument(
        target = "stravia::perf",
        name = "observation.writer.admit_persist",
        skip_all
    )]
    async fn persist_admission(
        &self,
        admission: Admission<'_>,
        fresh: bool,
    ) -> anyhow::Result<Admitted> {
        let admitted = serde_json::json!({
            "inferred_retry": admission.inferred_retry,
            "grouping_reason": admission.grouping_reason,
            "diagnostic_source_run_id": admission.diagnostic_source_run_id,
            "has_new_user": admission.has_new_user,
        });
        // A generation parent may outlive the project binding. Keep its provenance,
        // but an unlinked continuation must start its own observation tree.
        let generation_fallback = admission.generation_root_id.filter(|_| {
            admission.generation_parent_id.is_none() || admission.parent_run_id.is_some()
        });
        let mut admitted_day = None;
        let result = match self {
            Self::Sqlite(pool, _) => sqlite_write!(pool, |tx| {
                if admission.interrupt_parent
                    && let Some(parent) = admission.parent_interaction_id
                {
                    interrupt_predecessors_sqlite(&mut tx, parent, admission.now).await?;
                }
                if admission.parent_interaction_id.is_none()
                    && let Some(parent_run) = admission.parent_run_id
                {
                    supersede_waiting_parent_sqlite(
                        &mut tx,
                        admission.interaction_id,
                        parent_run,
                        &admission.start.id,
                        admission.now,
                    )
                    .await?;
                }
                // 准入事件与随附事件一次预占连续序号。
                let first = next_sqlite_batch(&mut tx, 1 + admission.follow_ups.len()).await?;
                let sequence = first;
                let follow_up_sequences: Vec<i64> =
                    (first + 1..=first + i64::try_from(admission.follow_ups.len())?).collect();
                // SQLite 驱动按分号顺序执行并连续绑定匿名参数。两个摘要直接使用
                // 本命令的末序号；可选诊断回滚时才需把水位恢复到准入事件。
                let last = follow_up_sequences.last().copied().unwrap_or(first);
                sqlx::query(
                    "INSERT INTO interaction_observations (id,principal,api_key_id,api_key_name,project_id,project_name,cli_user_id,generation_root_id,parent_interaction_id,root_id,root_run_id,first_route_id,first_model_display_name,status,started_at,last_active_at,last_event_sequence)
                        VALUES (?,?,?,?,?,?,?,?,?,COALESCE((SELECT root_id FROM interaction_observations WHERE id=?),?,?),?,?,?,'running',?,?,?)
                        ON CONFLICT(id) DO UPDATE SET status='running',last_active_at=MAX(interaction_observations.last_active_at,excluded.last_active_at),last_event_sequence=excluded.last_event_sequence;
                     INSERT INTO inference_run_observations (id,interaction_id,parent_run_id,generation_parent_id,ingress_protocol,route_id,model_display_name,status,debug_enabled,started_at,last_active_at,last_event_sequence,request_model,grouping_reason)
                        VALUES (?,?,?,?,?,?,?,'running',?,?,?,?,?,?);
                     INSERT INTO observation_events (sequence,occurred_at,interaction_id,run_id,kind,attrs)
                        VALUES (?,?,?,?,'run_admitted',?)",
                )
                .bind(admission.interaction_id).bind(&admission.start.principal).bind(&admission.start.api_key_id).bind(&admission.start.api_key_name)
                .bind(admission.metadata.and_then(|m| m.project_id.as_deref()))
                .bind(admission.metadata.and_then(|m| m.project_name.as_deref()))
                .bind(admission.metadata.and_then(|m| m.cli_user_id.as_deref()))
                .bind(admission.generation_root_id).bind(admission.parent_interaction_id)
                .bind(admission.parent_interaction_id).bind(generation_fallback).bind(admission.interaction_id)
                .bind(&admission.start.id).bind(&admission.start.route_id).bind(&admission.start.model_display_name)
                .bind(admission.now).bind(admission.now).bind(last)
                .bind(&admission.start.id).bind(admission.interaction_id).bind(admission.parent_run_id).bind(admission.generation_parent_id)
                .bind(&admission.start.ingress_protocol).bind(&admission.start.route_id).bind(&admission.start.model_display_name)
                .bind(admission.debug_enabled).bind(admission.ingress_received_at).bind(admission.now).bind(last)
                .bind(admission.metadata.and_then(|metadata| metadata.model.as_deref()))
                .bind(admission.grouping_reason)
                .bind(first).bind(admission.now).bind(admission.interaction_id).bind(&admission.start.id).bind(encode_attrs(&admitted)?)
                .execute(&mut *tx).await?;
                let mut follow_ups = Vec::new();
                let mut follow_up_failure = None;
                if !admission.follow_ups.is_empty() {
                    // 随附事件是可选诊断：失败时只回滚到保存点，准入照常提交。
                    let mut savepoint = tx.begin().await?;
                    match write_follow_ups_sqlite(
                        &mut savepoint,
                        &admission,
                        &follow_up_sequences,
                        None,
                    )
                    .await
                    {
                        Ok(events) => {
                            savepoint.commit().await?;
                            follow_ups = events;
                        }
                        Err(error) => {
                            savepoint.rollback().await?;
                            EventWrites::new(admission.interaction_id, &admission.start.id)
                                .flush_sqlite(&mut tx, Some(Progress::RestoreAdmission(sequence)))
                                .await?;
                            follow_up_failure = Some(error);
                        }
                    }
                }
                Ok(Admitted {
                    event: event(
                        sequence,
                        admission.now,
                        Some(admission.interaction_id),
                        Some(&admission.start.id),
                        None,
                        "run_admitted",
                        admitted,
                    ),
                    follow_ups,
                    follow_up_failure,
                })
            }),
            Self::Postgres(pool, _) => pg_write!(pool, |tx| {
                let ingress = pg_time(admission.ingress_received_at)?;
                let mut root = None;
                let mut parent_hint = None;
                if let Some(parent) = admission.parent_interaction_id
                    && let Some((day, root_id)) = interaction_location(&mut tx, parent).await?
                {
                    if admission.interrupt_parent {
                        interrupt_predecessors_postgres(&mut tx, parent, day, admission.now)
                            .await?;
                    }
                    root = Some(root_id);
                    parent_hint = Some(day);
                }
                let parent = match admission.parent_run_id {
                    Some(run) => {
                        // 同批父 Run 尚未发布槽位。先用已查到的父交互日或批内日探测，未命中仍复核。
                        let hint = parent_hint
                            .or_else(|| write_candidates(admission.interaction_id).next().flatten())
                            .unwrap_or(ingress.date_naive());
                        locate_postgres_run(&mut tx, run, None, hint).await?
                    }
                    None => None,
                };
                if admission.parent_interaction_id.is_none()
                    && let Some(parent_run) = admission.parent_run_id
                    && let Some(parent) = &parent
                {
                    supersede_waiting_parent_postgres(
                        &mut tx,
                        parent.partition_day,
                        admission.interaction_id,
                        parent_run,
                        &admission.start.id,
                        admission.now,
                    )
                    .await?;
                }
                let parent_day = parent
                    .as_ref()
                    .filter(|p| p.interaction_id == admission.interaction_id)
                    .map(|p| p.partition_day);
                let day = match parent_day {
                    Some(day) => day,
                    None if fresh => ingress.date_naive(),
                    None => interaction_location(&mut tx, admission.interaction_id)
                        .await?
                        .map_or(ingress.date_naive(), |(day, _)| day),
                };
                let (sequence,day):(i64,NaiveDate) = sqlx::query_as(
"WITH owner AS (
 INSERT INTO interaction_observations (partition_day,id,principal,api_key_id,api_key_name,project_id,project_name,cli_user_id,generation_root_id,parent_interaction_id,root_id,root_run_id,first_route_id,first_model_display_name,status,started_at,last_active_at,owner_replica_id,api_key_owner_user_id,tool_lineage_tip)
 SELECT $25::date,$1,$2,$3,$4,$5,$6,$22,$7,$8,COALESCE($9,$1),$10,$11,$12,'running',$13,$13,$23,(SELECT owner_user_id FROM api_keys WHERE id=$3),$10
 ON CONFLICT (partition_day,id) DO UPDATE SET status='running',last_active_at=GREATEST(interaction_observations.last_active_at,EXCLUDED.last_active_at),owner_replica_id=EXCLUDED.owner_replica_id,
 tool_lineage_tip=CASE WHEN interaction_observations.tool_lineage_tip=$14 THEN EXCLUDED.tool_lineage_tip END
 RETURNING partition_day,id
 ), admitted AS (
 INSERT INTO inference_run_observations (partition_day,id,interaction_id,parent_run_id,parent_partition_day,generation_parent_id,ingress_protocol,route_id,model_display_name,status,debug_enabled,started_at,last_active_at,request_model,grouping_reason)
 SELECT partition_day,$10,id,$14,$24,$15,$16,$11,$12,'running',$17,$18,$13,$19,$20 FROM owner RETURNING partition_day,id,interaction_id)
 INSERT INTO observation_events(partition_day,occurred_at,interaction_id,run_id,kind,attrs)
 SELECT partition_day,$13,interaction_id,id,'run_admitted',$21 FROM admitted RETURNING sequence,partition_day",
                )
                .bind(admission.interaction_id).bind(&admission.start.principal).bind(&admission.start.api_key_id).bind(&admission.start.api_key_name)
                .bind(admission.metadata.and_then(|m| m.project_id.as_deref()))
                .bind(admission.metadata.and_then(|m| m.project_name.as_deref()))
                .bind(admission.generation_root_id).bind(admission.parent_interaction_id)
                .bind(root.as_deref().or(generation_fallback)).bind(&admission.start.id)
                .bind(&admission.start.route_id).bind(&admission.start.model_display_name).bind(pg_time(admission.now)?)
                .bind(admission.parent_run_id).bind(admission.generation_parent_id)
                .bind(&admission.start.ingress_protocol).bind(admission.debug_enabled).bind(ingress)
                .bind(admission.metadata.and_then(|metadata| metadata.model.as_deref()))
                .bind(admission.grouping_reason).bind(encode_attrs(&admitted)?)
                .bind(admission.metadata.and_then(|m| m.cli_user_id.as_deref()))
                .bind(crate::replica_id())
                .bind(parent.as_ref().map(|p| p.partition_day))
                .bind(day)
                .fetch_one(&mut *tx).await?;
                admitted_day = Some(day);
                stage_day(admission.interaction_id, day);
                let mut follow_ups = Vec::new();
                let mut follow_up_failure = None;
                if !admission.follow_ups.is_empty() {
                    // 随附事件是可选诊断：失败时只回滚到保存点，准入照常提交。
                    let mut savepoint = tx.begin().await?;
                    match write_follow_ups_postgres(&mut savepoint, &admission, &[], Some(day))
                        .await
                    {
                        Ok(events) => {
                            savepoint.commit().await?;
                            follow_ups = events;
                        }
                        Err(error) => {
                            savepoint.rollback().await?;

                            follow_up_failure = Some(error);
                        }
                    }
                }
                sqlx::query("INSERT INTO stats_rollup_outbox(source_kind,source_id,bucket_start,payload)
                    SELECT 1,r.id,date_bin('15 minutes',r.started_at,timestamptz 'epoch'),
                      jsonb_build_object('charged_at',r.started_at,'cli_user_id',i.cli_user_id,
                        'project_id',CASE WHEN i.cli_user_id IS NOT NULL THEN i.project_id END,'project_name',i.project_name)
                    FROM inference_run_observations r JOIN interaction_observations i
                      ON (i.partition_day,i.id)=(r.partition_day,r.interaction_id) WHERE r.id=$1 AND r.partition_day=$2")
                    .bind(&admission.start.id).bind(day).execute(&mut *tx).await?;
                let last = follow_ups.last().map_or(sequence, |e| e.sequence);
                EventWrites::new(admission.interaction_id, &admission.start.id)
                    .on_day(Some(day))
                    .flush_postgres(&mut tx, Some(Progress::RestoreAdmission(last)))
                    .await?;
                Ok(Admitted {
                    event: event(
                        sequence,
                        admission.now,
                        Some(admission.interaction_id),
                        Some(&admission.start.id),
                        None,
                        "run_admitted",
                        admitted,
                    ),
                    follow_ups,
                    follow_up_failure,
                })
            }),
        }?;
        if let Some(day) = admitted_day {
            let slot = run_day_slot(&admission.start.id);
            if let Some(batch) = current_postgres_batch() {
                batch.activity.lock().run_days.push((slot, day));
            } else {
                // 批外 pg_write! 成功返回时已提交。
                remember_run_day(slot, day);
            }
        }
        Ok(result)
    }

    #[tracing::instrument(
        target = "stravia::perf",
        name = "observation.writer.mark_gap",
        skip_all
    )]
    pub async fn mark_observation_gap(&self, interaction_id: &str) -> anyhow::Result<bool> {
        let affected = match self {
            Self::Sqlite(pool, _) => sqlite_write!(pool, |tx| {
                let affected =
                    sqlx::query("UPDATE interaction_observations SET observation_gap=1 WHERE id=?")
                        .bind(interaction_id)
                        .execute(&mut *tx)
                        .await?
                        .rows_affected();
                Ok(affected != 0)
            })?,
            Self::Postgres(pool, _) => pg_write!(pool, |tx| {
                for hint in write_candidates(interaction_id) {
                    let day: Option<NaiveDate> = sqlx::query_scalar(
                        "UPDATE interaction_observations SET observation_gap=TRUE
                         WHERE id=$1 AND ($2::date IS NULL OR partition_day=$2) RETURNING partition_day",
                    )
                    .bind(interaction_id)
                    .bind(hint)
                    .persistent(false)
                    .fetch_optional(&mut *tx)
                    .await?;
                    if let Some(day) = day {
                        if hint.is_none() {
                            stage_day(interaction_id, day);
                        }
                        return Ok(true);
                    }
                }
                Ok(false)
            })?,
        };
        if !affected {
            return Ok(false);
        }
        // 缺口先提交，避免统计写故障抹掉故障本身；投影失败仍向上传播，清理屏障不能放行。
        if let Self::Sqlite(pool, _) = self {
            sqlite_write!(pool, |tx| {
                crate::recovery::refresh_sqlite(&mut tx, interaction_id).await?;
                Ok(())
            })?;
        }
        Ok(true)
    }

    /// 首轮写入：Turn 开始行合并首个 attempt 开始，并携带用户输入与客户端工具结果。
    /// 四类事实来自同一源批次，必须一次事务落库；任何一步失败都不能留下半轮观测。
    /// Run 行不存在（准入未能落库）时返回 `None`：没有父行就没有可挂靠的子事实。
    #[tracing::instrument(
        target = "stravia::perf",
        name = "observation.writer.persist_turn_start",
        skip_all
    )]
    pub(super) async fn persist_turn_start(
        &self,
        interaction_id: &str,
        run_id: &str,
        start: TurnStart<'_>,
    ) -> anyhow::Result<Option<Vec<ObservationEvent>>> {
        let prepared = PreparedTurnStart::new(&start)?;
        let count = prepared.durable_count;
        match self {
            Self::Sqlite(pool, _) => sqlite_write!(pool, |tx| {
                let owner: Option<(String, String)> = sqlx::query_as(
                    "SELECT i.principal,i.root_run_id FROM inference_run_observations r JOIN interaction_observations i ON i.id=r.interaction_id WHERE r.id=? AND i.id=?",
                )
                .bind(run_id)
                .bind(interaction_id)
                .fetch_optional(&mut *tx)
                .await?;
                if let Some((principal, root_run_id)) = owner {
                    let first = next_sqlite_batch(&mut tx, count).await?;
                    let sequences: Vec<i64> = (first..first + i64::try_from(count)?).collect();
                    let result = write_turn_start_sqlite(
                        &mut tx,
                        None,
                        interaction_id,
                        run_id,
                        &principal,
                        root_run_id == run_id,
                        &start,
                        prepared,
                        &sequences,
                    )
                    .await?;
                    Ok(Some(result))
                } else {
                    Ok(None)
                }
            }),
            Self::Postgres(pool, _) => pg_write!(pool, |tx| {
                let Some(RunOwner {
                    partition_day: day,
                    principal,
                    root_run_id,
                    ..
                }) = run_owner(&mut tx, interaction_id, run_id, true).await?
                else {
                    return Ok(None);
                };
                let mut sequences = Vec::with_capacity(count);
                sequences.push(
                    append_header(
                        &mut tx,
                        day,
                        interaction_id,
                        run_id,
                        start.at,
                        "model_turn_started",
                    )
                    .await?,
                );
                for item in &prepared.leading {
                    sequences.push(
                        append_header(&mut tx, day, interaction_id, run_id, item.at, &item.kind)
                            .await?,
                    );
                }
                let tools = prepared
                    .tools
                    .as_ref()
                    .map(|t| (t.first_at, "client_tool_result"));
                let input = prepared
                    .input_units
                    .as_ref()
                    .map(|_| (start.input_at, "user_input_recorded"));
                let headers = if start.tools_first {
                    [tools, input]
                } else {
                    [input, tools]
                };
                for (at, kind) in headers.into_iter().flatten() {
                    sequences
                        .push(append_header(&mut tx, day, interaction_id, run_id, at, kind).await?);
                }
                let result = write_turn_start_postgres(
                    &mut tx,
                    Some(day),
                    interaction_id,
                    run_id,
                    &principal,
                    root_run_id == run_id,
                    &start,
                    prepared,
                    &sequences,
                )
                .await?;
                Ok(Some(result))
            }),
        }
    }

    /// The observation writer is the sole caller: one lineage lookup per received batch,
    /// then persist in input order. Only live, same-principal parent_run_id ancestors qualify.
    #[tracing::instrument(
        target = "stravia::perf",
        name = "observation.writer.filter_client_tool_results",
        skip_all
    )]
    pub(super) async fn filter_client_tool_results(
        &self,
        interaction_id: &str,
        run_id: &str,
        events: Vec<RunEvent>,
        now: i64,
    ) -> anyhow::Result<Vec<RunEvent>> {
        let mut first_values = std::collections::HashMap::new();
        let mut ids: Vec<&str> = events
            .iter()
            .filter_map(|event| match event {
                RunEvent::ClientToolResult {
                    tool_id, content, ..
                } if !tool_id.is_empty() => {
                    first_values.entry(tool_id.as_str()).or_insert(content);
                    Some(tool_id.as_str())
                }
                _ => None,
            })
            .collect();
        ids.sort_unstable();
        ids.dedup();
        let mut identities = std::collections::HashMap::new();
        // 同一工具在血缘里只取最新一行结果；handoff 行用于确认这些结果确实被要求过。
        // (tool_id, kind, is_error, content_id, 是否有 handoff)
        type LineageResultRow = (String, String, Option<bool>, Option<i64>, bool);
        let rows: Vec<LineageResultRow> = match self {
            Self::Sqlite(pool, _) => sqlite_read!(pool, |conn| {
                sqlx::query_as(
                "WITH RECURSIVE lineage(id,parent_run_id,principal) AS (
                    SELECT r.id,r.parent_run_id,i.principal
                    FROM inference_run_observations r JOIN interaction_observations i ON i.id=r.interaction_id
                    WHERE r.id=?1 AND r.interaction_id=?2
                    UNION
                    SELECT r.id,r.parent_run_id,i.principal
                    FROM inference_run_observations r JOIN interaction_observations i ON i.id=r.interaction_id
                    JOIN lineage child ON r.id=child.parent_run_id AND i.principal=child.principal
                ), ranked AS (
                    SELECT COALESCE(tr.tool_id, e.tool_id) AS tool_id, e.kind, tr.is_error, tr.content_id,
                        ROW_NUMBER() OVER (PARTITION BY COALESCE(tr.tool_id, e.tool_id) ORDER BY e.sequence DESC, tr.ordinal DESC) AS position,
                        MAX(CASE WHEN e.kind='client_tool_handoff' THEN e.sequence END)
                            OVER (PARTITION BY COALESCE(tr.tool_id, e.tool_id)) AS handoff_sequence
                    FROM lineage l
                    JOIN observation_events e ON e.run_id=l.id
                    LEFT JOIN observation_event_contents tr ON tr.sequence=e.sequence AND tr.tool_id IS NOT NULL
                    WHERE e.kind IN ('client_tool_handoff','client_tool_result')
                        AND COALESCE(tr.tool_id, e.tool_id) IN (SELECT value FROM json_each(?3))
                )
                SELECT tool_id,kind,is_error,content_id,handoff_sequence IS NOT NULL FROM ranked WHERE position=1",
            )
                .bind(run_id).bind(interaction_id).bind(serde_json::to_string(&ids)?).fetch_all(conn).await?
            }),
            Self::Postgres(pool, _) => pg_read!(pool, |conn| {
                let mut results = Vec::new();
                for row in postgres_tool_lineage(
                    conn,
                    run_id,
                    interaction_id,
                    &ids,
                    pg_time(now)?.date_naive(),
                )
                .await?
                {
                    if let (Some(id), Some(format), Some(digest), Some(len)) =
                        (row.content_id, row.format, row.digest, row.raw_len)
                    {
                        identities.insert(id, (format, digest, len));
                    }
                    results.push((
                        row.tool_id.context("missing lineage tool id")?,
                        row.kind.context("missing lineage kind")?,
                        row.is_error,
                        row.content_id,
                        row.called,
                    ));
                }
                results
            }),
        };
        enum PreviousResult {
            Stored(Value, bool),
            Text(Vec<u8>, i64, bool),
            Batch(usize),
        }
        let mut latest = std::collections::HashMap::new();
        let mut known_calls = std::collections::HashSet::new();
        let mut stored = Vec::new();
        // 每个 tool_id 只看最近一条（调用或结果）：最近的是调用，说明同 ID 重新发起，
        // 先前的结果不再用于去重。
        for (tool_id, kind, is_error, content_id, has_handoff) in rows {
            if has_handoff {
                known_calls.insert(tool_id.clone());
            }
            if kind == "client_tool_result"
                && let (Some(is_error), Some(content_id)) = (is_error, content_id)
            {
                if let Some((format, digest, len)) = identities.get(&content_id)
                    && crate::content_store::format_from_code(i64::from(*format))
                        == Some(ContentFormat::Text)
                {
                    latest.insert(
                        tool_id,
                        PreviousResult::Text(digest.clone(), *len, is_error),
                    );
                } else if let Some((format, digest, len)) = identities.get(&content_id)
                    && crate::content_store::format_from_code(i64::from(*format))
                        == Some(ContentFormat::Json)
                    && let Some(&value) = first_values.get(tool_id.as_str())
                    && !value.is_null()
                    && !value.is_string()
                    && let raw = serde_json::to_vec(value)?
                    && raw.len() as i64 == *len
                    && crate::content_store::content_digest(ContentFormat::Json, &raw).as_slice()
                        == digest
                {
                    latest.insert(tool_id, PreviousResult::Stored(value.clone(), is_error));
                } else {
                    // JSON 的值相等不要求键顺序或数字序列化完全相同。
                    stored.push((tool_id, is_error, content_id));
                }
            }
        }
        // 祖先链只含同 Principal 的 Run，正文都在该 Principal 的 scope 内。
        let bodies = if stored.is_empty() {
            crate::content_store::Bodies::from_rows(Vec::new())
        } else {
            let principals = self
                .interaction_principals(&[interaction_id.to_owned()])
                .await?;
            match principals.get(interaction_id) {
                Some(principal) => {
                    super::content_refs::read_scoped(
                        self,
                        principal,
                        &stored.iter().map(|(_, _, id)| *id).collect::<Vec<_>>(),
                    )
                    .await?
                }
                None => crate::content_store::Bodies::from_rows(Vec::new()),
            }
        };
        for (tool_id, is_error, content_id) in stored {
            let Some(body) = bodies.get(content_id) else {
                continue;
            };
            let content = body.value()?;
            // 空正文的结果只是占位，不作为去重基准。
            if content.is_null() {
                continue;
            }
            latest.insert(tool_id, PreviousResult::Stored(content, is_error));
        }
        let mut persisted: Vec<RunEvent> = Vec::new();
        // 批内只保留已接收事件的位置，避免历史工具正文在逐项去重时再次复制。
        for event in events {
            let RunEvent::ClientToolResult {
                tool_id,
                content,
                is_error,
            } = &event
            else {
                anyhow::bail!("client tool result batch contains another event kind");
            };
            if !tool_id.is_empty()
                && latest.get(tool_id).is_some_and(|previous| match previous {
                    PreviousResult::Stored(previous, error) => {
                        previous == content && error == is_error
                    }
                    PreviousResult::Text(digest, len, error) => {
                        error == is_error
                            && content.as_str().is_some_and(|text| {
                                text.len() as i64 == *len
                                    && crate::content_store::content_digest(
                                        ContentFormat::Text,
                                        text.as_bytes(),
                                    )
                                    .as_slice()
                                        == digest
                            })
                    }
                    PreviousResult::Batch(index) => matches!(
                        &persisted[*index],
                        RunEvent::ClientToolResult { content: previous, is_error: error, .. }
                            if previous == content && error == is_error
                    ),
                })
            {
                continue;
            }
            if content.is_null() {
                latest.remove(tool_id);
            } else if known_calls.contains(tool_id) {
                latest.insert(tool_id.clone(), PreviousResult::Batch(persisted.len()));
            }
            persisted.push(event);
        }
        Ok(persisted)
    }

    pub async fn persist_run_event(
        &self,
        interaction_id: &str,
        run_id: &str,
        run_event: &RunEvent,
        now: i64,
    ) -> anyhow::Result<Option<ObservationEvent>> {
        Ok(self
            .persist_run_events(interaction_id, run_id, &[(run_event.clone(), None, now)])
            .await?
            .pop())
    }
    #[tracing::instrument(target = "stravia::perf", name = "observation.writer.persist_events", skip_all, fields(event_count = events.len()))]
    pub async fn persist_run_events(
        &self,
        interaction_id: &str,
        run_id: &str,
        events: &[(RunEvent, Option<String>, i64)],
    ) -> anyhow::Result<Vec<ObservationEvent>> {
        self.persist_ordered_run_events(interaction_id, run_id, events, &[])
            .await
    }

    /// 一次收到的客户端工具结果合成一行事件，逐项结果与正文落到子表。
    pub(super) async fn persist_tool_results(
        &self,
        interaction_id: &str,
        run_id: &str,
        events: &[(RunEvent, i64)],
    ) -> anyhow::Result<Option<ObservationEvent>> {
        if events.is_empty() {
            return Ok(None);
        }
        let mut tools = PreparedTools::new(events)?;
        let sequence = match self {
            Self::Sqlite(pool, _) => sqlite_write!(pool, |tx| {
                let mut writes = EventWrites::new(interaction_id, run_id);
                let principal: String =
                    sqlx::query_scalar("SELECT principal FROM interaction_observations WHERE id=?")
                        .bind(interaction_id)
                        .fetch_one(&mut *tx)
                        .await?;
                let sequence = next_sqlite(&mut tx).await?;
                // 同批工具结果一次解析所有正文，避免逐条往返。
                let content_ids =
                    super::content_refs::intern_sqlite(&mut tx, &principal, &mut tools.units)
                        .await?;
                writes.push_event(sequence, tools.first_at, "client_tool_result", &Value::Null)?;
                writes.push_tool_results(sequence, tools.tools.into_iter(), &content_ids)?;
                writes
                    .flush_sqlite(
                        &mut tx,
                        Some(Progress::Refresh {
                            sequence,
                            at: tools.latest_at,
                            background_delta: 0,
                            input_sequence: None,
                            defer_projection: false,
                        }),
                    )
                    .await?;
                Ok(sequence)
            })?,
            Self::Postgres(pool, _) => pg_write!(pool, |tx| {
                let RunOwner {
                    partition_day: day,
                    principal,
                    ..
                } = run_owner(&mut tx, interaction_id, run_id, false)
                    .await?
                    .ok_or(sqlx::Error::RowNotFound)?;
                let mut writes = EventWrites::new(interaction_id, run_id).on_day(Some(day));
                let sequence = append_header(
                    &mut tx,
                    day,
                    interaction_id,
                    run_id,
                    tools.first_at,
                    "client_tool_result",
                )
                .await?;
                let content_ids =
                    super::content_refs::intern_postgres(&mut tx, &principal, &mut tools.units)
                        .await?;
                writes.push_event(sequence, tools.first_at, "client_tool_result", &Value::Null)?;
                writes.push_tool_results(sequence, tools.tools.into_iter(), &content_ids)?;
                writes
                    .flush_postgres(
                        &mut tx,
                        Some(Progress::Refresh {
                            sequence,
                            at: tools.latest_at,
                            background_delta: 0,
                            input_sequence: None,
                            defer_projection: false,
                        }),
                    )
                    .await?;
                Ok(sequence)
            })?,
        };
        Ok(Some(event(
            sequence,
            tools.first_at,
            Some(interaction_id),
            Some(run_id),
            None,
            "client_tool_result",
            Value::Null,
        )))
    }

    /// 轮次结算：最后一个 attempt 的结束与用量并入 Turn 结束行，同一事务只写一行事件。
    /// 合入属性与 `upgrade_normalize` 产出的存量布局一致。
    pub(super) async fn persist_turn_finish(
        &self,
        interaction_id: &str,
        run_id: &str,
        turn: &RunEvent,
        at: i64,
        attempt: Option<(&RunEvent, i64)>,
    ) -> anyhow::Result<Option<ObservationEvent>> {
        let (seq, payload) = match self {
            Self::Sqlite(pool, _) => sqlite_write!(pool, |tx| {
                let seq = next_sqlite(&mut tx).await?;
                // 非分离轮次的 background_active 扣减并入下方同 Run 的活动时间更新，减少一次 SQL 往返。
                let decrement_background = match turn {
                    RunEvent::ModelTurnFinished {
                        retention_detached,
                        model_turn_id,
                        status,
                    } => {
                        finish_model_turn_sqlite(&mut tx, model_turn_id, status, at, seq).await?;
                        !retention_detached
                    }
                    _ => {
                        apply_sqlite(&mut tx, None, interaction_id, run_id, turn, seq, at).await?;
                        false
                    }
                };
                let usage = match attempt {
                    Some((attempt, attempt_at)) => {
                        finish_attempt_sqlite(&mut tx, None, attempt, seq, attempt_at).await?
                    }
                    None => None,
                };
                let payload = turn_finish_payload(turn, attempt, usage)?;
                let mut writes = EventWrites::new(interaction_id, run_id);
                writes.push_event(seq, at, "model_turn_finished", &payload)?;
                writes
                    .flush_sqlite(
                        &mut tx,
                        Some(Progress::Refresh {
                            sequence: seq,
                            at,
                            background_delta: if decrement_background { -1 } else { 0 },
                            input_sequence: None,
                            defer_projection: true,
                        }),
                    )
                    .await?;
                Ok((seq, payload))
            })?,
            Self::Postgres(pool, _) => pg_write!(pool, |tx| {
                let day = run_owner(&mut tx, interaction_id, run_id, false)
                    .await?
                    .ok_or(sqlx::Error::RowNotFound)?
                    .partition_day;
                let seq = append_header(
                    &mut tx,
                    day,
                    interaction_id,
                    run_id,
                    at,
                    "model_turn_finished",
                )
                .await?;
                let background_delta = if let RunEvent::ModelTurnFinished {
                    model_turn_id,
                    status,
                    retention_detached,
                } = turn
                {
                    sqlx::query("UPDATE model_turn_observations SET status=$1,finished_at=$2,last_event_sequence=$3 WHERE id=$4 AND partition_day=$5").bind(status).bind(pg_time(at)?).bind(seq).bind(model_turn_id).bind(day).execute(&mut *tx).await?;
                    if *retention_detached { 0 } else { -1 }
                } else {
                    apply_postgres(&mut tx, Some(day), interaction_id, run_id, turn, seq, at)
                        .await?;
                    0
                };
                let usage = match attempt {
                    Some((attempt, attempt_at)) => {
                        finish_attempt_postgres(&mut tx, Some(day), attempt, seq, attempt_at)
                            .await?
                    }
                    None => None,
                };
                let payload = turn_finish_payload(turn, attempt, usage)?;
                let mut writes = EventWrites::new(interaction_id, run_id).on_day(Some(day));
                writes.push_event(seq, at, "model_turn_finished", &payload)?;
                writes
                    .flush_postgres(
                        &mut tx,
                        Some(Progress::Refresh {
                            sequence: seq,
                            at,
                            background_delta,
                            input_sequence: None,
                            defer_projection: true,
                        }),
                    )
                    .await?;
                Ok((seq, payload))
            })?,
        };
        Ok(Some(event(
            seq,
            at,
            Some(interaction_id),
            Some(run_id),
            None,
            "model_turn_finished",
            payload,
        )))
    }

    /// 轮次开始前的用户输入登记；正文按内容单元寻址，只有根 Run 的输入成为中断恢复输入。
    pub(super) async fn persist_user_input(
        &self,
        interaction_id: &str,
        run_id: &str,
        units: &[String],
        at: i64,
    ) -> anyhow::Result<Option<ObservationEvent>> {
        let mut units = split_user_input(units);
        match self {
            Self::Sqlite(pool, _) => sqlite_write!(pool, |tx| {
                let mut writes = EventWrites::new(interaction_id, run_id);
                let (principal, is_root): (String, bool) = sqlx::query_as("SELECT i.principal,i.root_run_id=? FROM interaction_observations i WHERE i.id=?")
                    .bind(run_id)
                    .bind(interaction_id)
                    .fetch_one(&mut *tx)
                    .await?;
                let seq = next_sqlite(&mut tx).await?;
                let content_ids =
                    super::content_refs::intern_sqlite(&mut tx, &principal, &mut units).await?;
                writes.push_event(seq, at, "user_input_recorded", &Value::Null)?;
                writes.push_refs(seq, &content_ids)?;
                // Run 先推进活动时间，Interaction 的状态重算随后一次写入状态、活动、序号与输入序号。
                writes
                    .flush_sqlite(
                        &mut tx,
                        Some(Progress::Refresh {
                            sequence: seq,
                            at,
                            background_delta: 0,
                            input_sequence: is_root.then_some(seq),
                            defer_projection: false,
                        }),
                    )
                    .await?;
                Ok(Some(event(
                    seq,
                    at,
                    Some(interaction_id),
                    Some(run_id),
                    None,
                    "user_input_recorded",
                    Value::Null,
                )))
            }),
            Self::Postgres(pool, _) => pg_write!(pool, |tx| {
                let RunOwner {
                    partition_day: day,
                    principal,
                    root_run_id,
                    ..
                } = run_owner(&mut tx, interaction_id, run_id, false)
                    .await?
                    .ok_or(sqlx::Error::RowNotFound)?;
                let is_root = root_run_id == run_id;
                let mut writes = EventWrites::new(interaction_id, run_id).on_day(Some(day));
                let seq = append_header(
                    &mut tx,
                    day,
                    interaction_id,
                    run_id,
                    at,
                    "user_input_recorded",
                )
                .await?;
                let content_ids =
                    super::content_refs::intern_postgres(&mut tx, &principal, &mut units).await?;
                writes.push_event(seq, at, "user_input_recorded", &Value::Null)?;
                writes.push_refs(seq, &content_ids)?;
                writes
                    .flush_postgres(
                        &mut tx,
                        Some(Progress::Refresh {
                            sequence: seq,
                            at,
                            background_delta: 0,
                            input_sequence: is_root.then_some(seq),
                            defer_projection: false,
                        }),
                    )
                    .await?;
                Ok(Some(event(
                    seq,
                    at,
                    Some(interaction_id),
                    Some(run_id),
                    None,
                    "user_input_recorded",
                    Value::Null,
                )))
            }),
        }
    }

    /// 先为必写事实预占序号；已结算尝试的用量确有变化时才在事务内补号。
    /// 返回按提交顺序待发布的事件，提前确认与同值重报不发布。
    pub async fn persist_ordered_run_events(
        &self,
        interaction_id: &str,
        run_id: &str,
        events: &[(RunEvent, Option<String>, i64)],
        received: &[(i64, u64)],
    ) -> anyhow::Result<Vec<ObservationEvent>> {
        #[cfg(feature = "test-support")]
        crate::storage_test_faults::inject_io("observation")?;
        #[cfg(feature = "test-support")]
        match self {
            Self::Sqlite(_, _) => crate::storage_test_faults::inject_sqlite("observation").await?,
            Self::Postgres(pool, _) => {
                crate::storage_test_faults::inject_postgres(pool, "observation").await?;
            }
        }
        let batch = self.prepare_ordered_events(events, received).await?;
        if batch.events.is_empty() {
            return Ok(Vec::new());
        }
        let count = batch.durable_count;
        match self {
            Self::Sqlite(pool, _) => sqlite_write!(pool, |tx| {
                // 过滤后才按批预占：被跳过的 Wire/空 credential 不占号。
                let (current_sequence, principal): (i64, String) = sqlx::query_as(
                    "SELECT r.last_event_sequence,i.principal FROM inference_run_observations r JOIN interaction_observations i ON i.id=r.interaction_id WHERE i.id=? AND r.id=?",
                )
                .bind(interaction_id)
                .bind(run_id)
                .fetch_one(&mut *tx)
                .await?;
                let sequences: Vec<i64> = if count > 0 {
                    let first = next_sqlite_batch(&mut tx, count).await?;
                    (first..first + i64::try_from(count)?).collect()
                } else {
                    Vec::new()
                };
                let result = write_ordered_sqlite(
                    &mut tx,
                    OrderedRun {
                        day: None,
                        interaction_id,
                        run_id,
                        principal: &principal,
                    },
                    batch,
                    &sequences,
                    current_sequence,
                )
                .await?;
                Ok(result)
            }),
            Self::Postgres(pool, _) => pg_write!(pool, |tx| {
                // 仅有用量确认时不预占序号，是否需要追加修订由事务内的尝试状态决定。
                let RunOwner {
                    partition_day: day,
                    last_event_sequence: current_sequence,
                    principal,
                    ..
                } = run_owner(&mut tx, interaction_id, run_id, false)
                    .await?
                    .ok_or(sqlx::Error::RowNotFound)?;
                let result = write_ordered_postgres(
                    &mut tx,
                    OrderedRun {
                        day: Some(day),
                        interaction_id,
                        run_id,
                        principal: &principal,
                    },
                    batch,
                    &[],
                    current_sequence,
                )
                .await?;
                Ok(result)
            }),
        }
    }

    /// 事务外的批准备：过滤、序列化、解析来源。两个后端共用同一份结果。
    async fn prepare_ordered_events<'a>(
        &self,
        events: &'a [(RunEvent, Option<String>, i64)],
        received: &[(i64, u64)],
    ) -> anyhow::Result<PreparedBatch<'a>> {
        let mut prepared = Vec::with_capacity(events.len());
        let mut content_units = Vec::new();
        for (index, (run_event, _block_id, now)) in events.iter().enumerate() {
            let now = *now;
            if is_empty_credential_mapping(run_event) {
                continue;
            }
            if matches!(
                run_event,
                RunEvent::Wire { .. }
                    | RunEvent::ModelThinkingDelta { .. }
                    | RunEvent::ModelThinkingFinished { .. }
                    | RunEvent::ClientVisibleContentDelta { .. }
            ) {
                continue;
            }
            if projection_signal(run_event) {
                continue;
            }
            // 正文直接进入规范块与引用表。不能为提取 kind 序列化大对象后再丢弃。
            let mut block = None;
            let mut tool_result = None;
            let (kind, mut payload) = match run_event {
                // 事务内确认是否需要修订；不序列化独立确认事件。
                RunEvent::UsageConfirmed { .. } => (String::new(), Value::Null),
                RunEvent::ModelThinking {
                    model_turn_id,
                    attempt_id,
                    text,
                    block_id,
                    item,
                    complete,
                    ..
                } => {
                    let split = super::blocks::split(Some(item), text);
                    let unit_count = split.units.len();
                    content_units.extend(split.units);
                    block = Some(PreparedBlock {
                        model_turn_id: Some(model_turn_id.clone()),
                        attempt_id: Some(attempt_id.clone()),
                        item_ordinal: item_ordinal(block_id)?,
                        complete: *complete,
                        envelope: split.envelope,
                        unit_count,
                    });
                    ("model_thinking".into(), Value::Null)
                }
                RunEvent::ClientVisibleContent {
                    text,
                    block_id,
                    item,
                    complete,
                    ..
                } => {
                    let split = super::blocks::split(Some(item), text);
                    let unit_count = split.units.len();
                    content_units.extend(split.units);
                    block = Some(PreparedBlock {
                        model_turn_id: None,
                        attempt_id: None,
                        item_ordinal: item_ordinal(block_id)?,
                        complete: *complete,
                        envelope: split.envelope,
                        unit_count,
                    });
                    ("client_visible_content".into(), Value::Null)
                }
                RunEvent::ClientToolResult {
                    tool_id,
                    content,
                    is_error,
                } => {
                    tool_result = Some((tool_id.clone(), *is_error));
                    content_units.push(value_content(content));
                    ("client_tool_result".into(), Value::Null)
                }
                _ => {
                    let payload = serde_json::to_value(run_event)?;
                    (event_kind(&payload)?, payload)
                }
            };
            if let RunEvent::NativeCompactionAssociated {
                source_generation_id,
                source_operation_id,
                ..
            } = run_event
            {
                let source = if let Some(generation) = source_generation_id {
                    self.generation_parent(generation).await?
                } else if let Some(operation) = source_operation_id {
                    match self {
                        Self::Sqlite(pool, _) => sqlite_read!(pool, |conn| {
                            sqlx::query_as("SELECT e.interaction_id,e.run_id FROM observation_events e JOIN inference_run_observations r ON r.id=e.run_id WHERE e.kind='compaction_operation' AND e.operation_id=? ORDER BY e.sequence LIMIT 1").bind(operation).fetch_optional(conn).await?
                        }),
                        Self::Postgres(pool, _) => pg_read!(pool, |conn| {
                            sqlx::query_as("SELECT e.interaction_id,e.run_id FROM observation_events e JOIN inference_run_observations r ON r.id=e.run_id WHERE e.kind='compaction_operation' AND e.operation_id=$1 ORDER BY e.sequence LIMIT 1").bind(operation).fetch_optional(conn).await?
                        }),
                    }
                } else {
                    None
                };
                if let Some((interaction, run)) = source {
                    payload["source_interaction_id"] = Value::String(interaction);
                    payload["source_run_id"] = Value::String(run);
                }
            }
            // 首次接收时间与接收顺序随事件落盘：块与迟到的规范收尾可能晚于其后到达的事件写入，
            // 读取方只能靠这两个值还原客户端实际看到的先后。批落库独有：Turn 开始前的前置事件
            // 与准入随附事件在到达时已按序落库，没有迟到问题，不带这两个值。
            if let Some((first_received_at, receive_order)) = received.get(index) {
                if !payload.is_object() {
                    payload = Value::Object(serde_json::Map::new());
                }
                payload["first_received_at"] = Value::from(*first_received_at);
                payload["receive_order"] = Value::from(*receive_order);
            }
            prepared.push(PreparedEvent {
                event: run_event,
                at: now,
                kind,
                payload,
                block,
                tool_result,
            });
        }
        let durable_count = prepared
            .iter()
            .filter(|item| !matches!(item.event, RunEvent::UsageConfirmed { .. }))
            .count();
        Ok(PreparedBatch {
            events: prepared,
            content_units,
            durable_count,
        })
    }

    #[tracing::instrument(
        target = "stravia::perf",
        name = "observation.writer.disconnect_waiting_client",
        skip_all
    )]
    pub(super) async fn disconnect_waiting_client(
        &self,
        run_id: &str,
        now: i64,
    ) -> anyhow::Result<Option<ObservationEvent>> {
        match self {
            Self::Sqlite(pool, _) => sqlite_write!(pool, |tx| {
                let interaction: Option<String> = sqlx::query_scalar("SELECT interaction_id FROM inference_run_observations WHERE id=? AND status='waiting_client' AND NOT EXISTS(SELECT 1 FROM inference_run_observations c WHERE c.parent_run_id=inference_run_observations.id AND c.interaction_id=inference_run_observations.interaction_id)")
                    .bind(run_id)
                    .fetch_optional(&mut *tx).await?;
                let Some(interaction) = interaction else {
                    return Ok(None);
                };
                let evidence = client_tool_evidence_sqlite(&mut tx, &interaction).await?;
                if resolved_evidence(&evidence).contains(run_id) {
                    return Ok(None);
                }
                let row: Option<String> = sqlx::query_scalar(
                    "UPDATE inference_run_observations SET status='disconnected',terminal_reason='client_disconnected' WHERE id=? AND status='waiting_client' AND NOT EXISTS(SELECT 1 FROM inference_run_observations c WHERE c.parent_run_id=inference_run_observations.id AND c.interaction_id=inference_run_observations.interaction_id) RETURNING interaction_id",
                ).bind(run_id).fetch_optional(&mut *tx).await?;
                let Some(interaction) = row else {
                    return Ok(None);
                };
                let seq = next_sqlite(&mut tx).await?;
                sqlx::query(
                    "UPDATE inference_run_observations SET last_event_sequence=? WHERE id=?",
                )
                .bind(seq)
                .bind(run_id)
                .execute(&mut *tx)
                .await?;
                recompute_status_sqlite(&mut tx, &interaction, seq).await?;
                let payload = state_payload("disconnected", None);
                insert_event_sqlite(
                    &mut tx,
                    EventInsert {
                        sequence: seq,
                        occurred_at: now,
                        interaction_id: Some(&interaction),
                        run_id: Some(run_id),
                        rejection_id: None,
                        kind: "run_state_changed",
                        payload: &payload,
                    },
                )
                .await?;
                Ok(Some(event(
                    seq,
                    now,
                    Some(&interaction),
                    Some(run_id),
                    None,
                    "run_state_changed",
                    payload,
                )))
            }),
            Self::Postgres(pool, _) => pg_write!(pool, |tx| {
                let interaction: Option<(String,chrono::NaiveDate)> = sqlx::query_as("SELECT interaction_id,partition_day FROM inference_run_observations WHERE id=$1 AND status='waiting_client' AND NOT EXISTS(SELECT 1 FROM inference_run_observations c WHERE c.parent_run_id=inference_run_observations.id AND c.interaction_id=inference_run_observations.interaction_id)")
                    .bind(run_id).fetch_optional(&mut *tx).await?;
                let Some((interaction, day)) = interaction else {
                    return Ok(None);
                };
                let evidence = client_tool_evidence_postgres(&mut tx, &interaction, day).await?;
                if resolved_evidence(&evidence).contains(run_id) {
                    return Ok(None);
                }
                let row: Option<String> = sqlx::query_scalar(
                    "UPDATE inference_run_observations SET status='disconnected',terminal_reason='client_disconnected' WHERE id=$1 AND status='waiting_client' AND NOT EXISTS(SELECT 1 FROM inference_run_observations c WHERE c.parent_run_id=inference_run_observations.id AND c.interaction_id=inference_run_observations.interaction_id) RETURNING interaction_id",
                ).bind(run_id).fetch_optional(&mut *tx).await?;
                let Some(interaction) = row else {
                    return Ok(None);
                };
                let payload = state_payload("disconnected", None);
                let seq = append_postgres(
                    &mut tx,
                    &interaction,
                    run_id,
                    now,
                    "run_state_changed",
                    &payload,
                )
                .await?;
                sqlx::query(
                    "UPDATE inference_run_observations SET last_event_sequence=$1 WHERE id=$2",
                )
                .bind(seq)
                .bind(run_id)
                .execute(&mut *tx)
                .await?;
                recompute_status_postgres(&mut tx, &interaction, seq).await?;

                Ok(Some(event(
                    seq,
                    now,
                    Some(&interaction),
                    Some(run_id),
                    None,
                    "run_state_changed",
                    payload,
                )))
            }),
        }
    }

    /// 超时未收到工具回传的等待叶 Run 按 client_wait_expired 转为 disconnected。
    /// HTTP 客户端没有连接关闭信号，闲置窗口是平台唯一能用的判定；
    /// 已收齐回传或仍有 child 的 Run 不算等待叶，不在此转换。
    #[tracing::instrument(
        target = "stravia::perf",
        name = "observation.maintenance.expire_idle_waiting_client",
        skip_all
    )]
    pub(super) async fn expire_idle_waiting_client(
        &self,
        now: i64,
        idle_ms: i64,
    ) -> anyhow::Result<Vec<ObservationEvent>> {
        let cutoff = now.saturating_sub(idle_ms);
        match self {
            Self::Sqlite(pool, _) => {
                let mut tx = pool.begin_write().await?;
                let candidates: Vec<(String, String)> = sqlx::query_as("SELECT interaction_id,id FROM inference_run_observations r WHERE r.status='waiting_client' AND r.last_active_at<=? AND NOT EXISTS(SELECT 1 FROM inference_run_observations c WHERE c.parent_run_id=r.id) ORDER BY r.interaction_id,r.id")
                .bind(cutoff)
                .fetch_all(&mut *tx).await?;
                let mut events = Vec::new();
                let mut index = 0;
                while index < candidates.len() {
                    let iid = candidates[index].0.clone();
                    let evidence = client_tool_evidence_sqlite(&mut tx, &iid).await?;
                    let resolved = resolved_evidence(&evidence);
                    let mut last_seq = None;
                    while index < candidates.len() && candidates[index].0 == iid {
                        let rid = candidates[index].1.clone();
                        index += 1;
                        if resolved.contains(rid.as_str()) {
                            continue;
                        }
                        let changed = sqlx::query("UPDATE inference_run_observations SET status='disconnected',terminal_reason='client_wait_expired' WHERE id=? AND status='waiting_client'").bind(&rid).execute(&mut *tx).await?;
                        if changed.rows_affected() == 0 {
                            continue;
                        }
                        let seq = next_sqlite(&mut tx).await?;
                        sqlx::query("UPDATE inference_run_observations SET last_event_sequence=? WHERE id=?").bind(seq).bind(&rid).execute(&mut *tx).await?;
                        let payload = state_payload("disconnected", None);
                        insert_event_sqlite(
                            &mut tx,
                            EventInsert {
                                sequence: seq,
                                occurred_at: now,
                                interaction_id: Some(&iid),
                                run_id: Some(&rid),
                                rejection_id: None,
                                kind: "run_state_changed",
                                payload: &payload,
                            },
                        )
                        .await?;
                        events.push(event(
                            seq,
                            now,
                            Some(&iid),
                            Some(&rid),
                            None,
                            "run_state_changed",
                            payload,
                        ));
                        last_seq = Some(seq);
                    }
                    if let Some(seq) = last_seq {
                        recompute_status_sqlite(&mut tx, &iid, seq).await?;
                    }
                }
                tx.commit().await?;
                Ok(events)
            }
            Self::Postgres(pool, _) => {
                let mut tx = begin_postgres_write(pool, false).await?;
                let candidates: Vec<(String, String,chrono::NaiveDate)> = sqlx::query_as("SELECT interaction_id,id,partition_day FROM inference_run_observations r WHERE r.status='waiting_client' AND r.last_active_at<=$1 AND NOT EXISTS(SELECT 1 FROM inference_run_observations c WHERE c.parent_run_id=r.id) ORDER BY r.interaction_id,r.id").bind(pg_time(cutoff)?).fetch_all(&mut *tx).await?;
                let mut events = Vec::new();
                let mut index = 0;
                while index < candidates.len() {
                    let iid = candidates[index].0.clone();
                    let evidence =
                        client_tool_evidence_postgres(&mut tx, &iid, candidates[index].2).await?;
                    let resolved = resolved_evidence(&evidence);
                    let mut last_seq = None;
                    while index < candidates.len() && candidates[index].0 == iid {
                        let rid = candidates[index].1.clone();
                        index += 1;
                        if resolved.contains(rid.as_str()) {
                            continue;
                        }
                        let changed = sqlx::query("UPDATE inference_run_observations SET status='disconnected',terminal_reason='client_wait_expired' WHERE id=$1 AND status='waiting_client'").bind(&rid).execute(&mut *tx).await?;
                        if changed.rows_affected() == 0 {
                            continue;
                        }
                        let payload = state_payload("disconnected", None);
                        let seq = append_postgres(
                            &mut tx,
                            &iid,
                            &rid,
                            now,
                            "run_state_changed",
                            &payload,
                        )
                        .await?;
                        sqlx::query("UPDATE inference_run_observations SET last_event_sequence=$1 WHERE id=$2").bind(seq).bind(&rid).execute(&mut *tx).await?;

                        events.push(event(
                            seq,
                            now,
                            Some(&iid),
                            Some(&rid),
                            None,
                            "run_state_changed",
                            payload,
                        ));
                        last_seq = Some(seq);
                    }
                    if let Some(seq) = last_seq {
                        recompute_status_postgres(&mut tx, &iid, seq).await?;
                    }
                }
                tx.commit().await?;
                Ok(events)
            }
        }
    }

    /// Finish 可能早于异步复用。最后一个句柄释放后追加不可变的发布收据，
    /// 只推进事件水位，不把后台收尾算作请求活动。预期数来自生产端而非数据库。
    pub(super) async fn seal_credential_publication(
        &self,
        interaction_id: &str,
        run_id: &str,
        expected: i64,
        at: i64,
    ) -> anyhow::Result<ObservationEvent> {
        let kind = "credential_publication_finished";
        let payload = serde_json::json!({"kind":kind,"credential_events":expected});
        let receipt = |sequence| EventInsert {
            sequence,
            occurred_at: at,
            interaction_id: Some(interaction_id),
            run_id: Some(run_id),
            rejection_id: None,
            kind,
            payload: &payload,
        };
        let seq = match self {
            Self::Sqlite(pool, _) => sqlite_write!(pool, |tx| {
                let seq = next_sqlite(&mut tx).await?;
                insert_event_sqlite(&mut tx, receipt(seq)).await?;
                finish_ordered_sqlite(&mut tx, None, interaction_id, i64::MIN, seq, true).await?;
                Ok(seq)
            })?,
            Self::Postgres(pool, _) => pg_write!(pool, |tx| {
                let day = run_owner(&mut tx, interaction_id, run_id, false)
                    .await?
                    .ok_or(sqlx::Error::RowNotFound)?
                    .partition_day;
                let seq = append_on_day(
                    &mut tx,
                    Some(day),
                    interaction_id,
                    run_id,
                    at,
                    kind,
                    &payload,
                )
                .await?;
                finish_ordered_postgres(&mut tx, Some(day), interaction_id, i64::MIN, seq, true)
                    .await?;
                Ok(seq)
            })?,
        };
        Ok(event(
            seq,
            at,
            Some(interaction_id),
            Some(run_id),
            None,
            kind,
            payload,
        ))
    }

    /// 最后一个观察句柄释放后才收口残留活动，不能在响应结束时取消合法后台工具。
    #[tracing::instrument(
        target = "stravia::perf",
        name = "observation.writer.finalize_activity",
        skip_all
    )]
    pub(super) async fn finalize_activity(
        &self,
        interaction_id: &str,
        run_id: &str,
        now: i64,
    ) -> anyhow::Result<Option<ObservationEvent>> {
        let mut day = None;
        let previous: Option<i64> = match self {
            Self::Sqlite(pool, _) => sqlite_read!(pool, |conn| {
                sqlx::query_scalar("SELECT last_active_at FROM inference_run_observations r WHERE r.id=? AND (r.background_active>0 OR EXISTS(SELECT 1 FROM model_turn_observations m WHERE m.run_id=r.id AND m.status='running') OR EXISTS(SELECT 1 FROM target_attempt_observations a WHERE a.run_id=r.id AND a.status='running'))").bind(run_id).fetch_optional(conn).await?
            }),
            Self::Postgres(pool, _) => {
                let row: Option<(NaiveDate, i64, bool)> = pg_read!(pool, custom, |conn| {
                    // 必须区分「提示失效」与「命中但已无活动」，后者无需再扫全历史。
                    let mut row = None;
                    for hint in write_candidates(interaction_id) {
                        row = sqlx::query_as("SELECT r.partition_day,(extract(epoch from r.last_active_at)*1000)::bigint,
                            r.background_active>0 OR EXISTS(SELECT FROM model_turn_observations m WHERE m.partition_day=r.partition_day AND ($2::date IS NULL OR m.partition_day=$2) AND m.run_id=r.id AND m.status='running')
                            OR EXISTS(SELECT FROM target_attempt_observations a WHERE a.partition_day=r.partition_day AND ($2::date IS NULL OR a.partition_day=$2) AND a.run_id=r.id AND a.status='running')
                            FROM inference_run_observations r WHERE r.id=$1 AND ($2::date IS NULL OR r.partition_day=$2) AND r.interaction_id=$3")
                            .bind(run_id).bind(hint).bind(interaction_id).fetch_optional(&mut *conn).await?;
                        if row.is_some() {
                            break;
                        }
                    }
                    row
                });
                let Some((owner_day, previous, true)) = row else {
                    return Ok(None);
                };
                day = Some(owner_day);
                Some(previous)
            }
        };
        let Some(previous) = previous else {
            return Ok(None);
        };
        let at = now.max(previous);
        let payload = serde_json::to_value(RunEvent::ObservationGap {
            reason: "unfinished_observation_activity".into(),
        })?;
        let seq = match self {
            Self::Sqlite(pool, _) => sqlite_write!(pool, |tx| {
                let attempts = sqlx::query_as::<_, InterruptedAttempt>("SELECT id,model_turn_id,started_at,first_token_ms,input_tokens,output_tokens,cache_read_tokens,cache_write_tokens,reasoning_tokens,image_count,input_characters,audio_duration_ms,usage_recorded FROM target_attempt_observations WHERE run_id=? AND status='running' ORDER BY id")
                .bind(run_id)
                .fetch_all(&mut *tx).await?;
                let sink = super::attempt_usage::sink();
                let mut deliveries = Vec::new();
                for attempt in attempts {
                    let terminal_sequence: i64 = next_sqlite(&mut tx).await?;
                    if attempt.usage_recorded && sink.is_some() {
                        deliveries.push((
                            attempt.id.clone(),
                            terminal_sequence,
                            at.max(attempt.started_at),
                        ));
                    }
                    let terminal_payload = attempt.terminal_payload(at)?;
                    insert_event_sqlite(
                        &mut tx,
                        EventInsert {
                            sequence: terminal_sequence,
                            occurred_at: at,
                            interaction_id: Some(interaction_id),
                            run_id: Some(run_id),
                            rejection_id: None,
                            kind: "target_attempt_finished",
                            payload: &terminal_payload,
                        },
                    )
                    .await?;
                }

                let seq = next_sqlite(&mut tx).await?;
                sqlx::query("UPDATE target_attempt_observations SET status='interrupted',error_code=COALESCE(error_code,'observation_gap'),finished_at=MAX(started_at,?),last_event_sequence=? WHERE run_id=? AND status='running'").bind(at).bind(seq).bind(run_id).execute(&mut *tx).await?;
                if let Some(sink) = sink {
                    for (id, revision, finished_at) in deliveries {
                        Box::pin(super::AttemptUsageTx::Sqlite(&mut tx).deliver(
                            sink.as_ref(),
                            &id,
                            revision,
                            finished_at,
                        ))
                        .await?;
                    }
                }
                sqlx::query("UPDATE model_turn_observations SET status='interrupted',finished_at=MAX(started_at,?),last_event_sequence=? WHERE run_id=? AND status='running'").bind(at).bind(seq).bind(run_id).execute(&mut *tx).await?;
                sqlx::query("UPDATE inference_run_observations SET background_active=0,last_event_sequence=? WHERE id=?").bind(seq).bind(run_id).execute(&mut *tx).await?;
                sqlx::query("UPDATE interaction_observations SET observation_gap=1 WHERE id=?")
                    .bind(interaction_id)
                    .execute(&mut *tx)
                    .await?;
                crate::recovery::refresh_sqlite(&mut tx, interaction_id).await?;
                recompute_status_sqlite(&mut tx, interaction_id, seq).await?;
                insert_event_sqlite(
                    &mut tx,
                    EventInsert {
                        sequence: seq,
                        occurred_at: at,
                        interaction_id: Some(interaction_id),
                        run_id: Some(run_id),
                        rejection_id: None,
                        kind: "observation_gap",
                        payload: &payload,
                    },
                )
                .await?;
                Ok(seq)
            })?,
            Self::Postgres(pool, _) => pg_write!(pool, |tx| {
                let attempts = sqlx::query_as::<_, InterruptedAttempt>("SELECT id,model_turn_id,(extract(epoch from started_at)*1000)::bigint AS started_at,first_token_ms,input_tokens,output_tokens,cache_read_tokens,cache_write_tokens,reasoning_tokens,image_count,input_characters,audio_duration_ms,usage_recorded FROM target_attempt_observations WHERE run_id=$1 AND partition_day=$2 AND status='running' ORDER BY id").bind(run_id).bind(day).fetch_all(&mut *tx).await?;
                let sink = super::attempt_usage::sink();
                let mut deliveries = Vec::new();
                for attempt in attempts {
                    let delivery = (attempt.usage_recorded && sink.is_some())
                        .then(|| (attempt.id.clone(), at.max(attempt.started_at)));
                    let terminal_payload = attempt.terminal_payload(at)?;
                    let revision = append_on_day(
                        &mut tx,
                        day,
                        interaction_id,
                        run_id,
                        at,
                        "target_attempt_finished",
                        &terminal_payload,
                    )
                    .await?;
                    if let Some((id, finished_at)) = delivery {
                        deliveries.push((id, revision, finished_at));
                    }
                }

                let seq = append_on_day(
                    &mut tx,
                    day,
                    interaction_id,
                    run_id,
                    at,
                    "observation_gap",
                    &payload,
                )
                .await?;
                sqlx::query("UPDATE target_attempt_observations SET status='interrupted',error_code=COALESCE(error_code,'observation_gap'),finished_at=GREATEST(started_at,$1),last_event_sequence=$2 WHERE run_id=$3 AND partition_day=$4 AND status='running'").bind(pg_time(at)?).bind(seq).bind(run_id).bind(day).execute(&mut *tx).await?;
                if let Some(sink) = sink {
                    for (id, revision, finished_at) in deliveries {
                        Box::pin(super::AttemptUsageTx::Postgres(&mut tx).deliver(
                            sink.as_ref(),
                            &id,
                            revision,
                            finished_at,
                        ))
                        .await?;
                    }
                }
                sqlx::query("UPDATE model_turn_observations SET status='interrupted',finished_at=GREATEST(started_at,$1),last_event_sequence=$2 WHERE run_id=$3 AND partition_day=$4 AND status='running'").bind(pg_time(at)?).bind(seq).bind(run_id).bind(day).execute(&mut *tx).await?;
                sqlx::query("UPDATE inference_run_observations SET background_active=0,last_event_sequence=$1 WHERE id=$2 AND partition_day=$3").bind(seq).bind(run_id).bind(day).execute(&mut *tx).await?;
                sqlx::query("UPDATE interaction_observations SET observation_gap=TRUE WHERE id=$1 AND partition_day=$2")
                    .bind(interaction_id).bind(day)
                    .execute(&mut *tx)
                    .await?;
                refresh_interaction_postgres(&mut tx, interaction_id, seq, None, day).await?;

                Ok(seq)
            })?,
        };
        Ok(Some(event(
            seq,
            at,
            Some(interaction_id),
            Some(run_id),
            None,
            "observation_gap",
            payload,
        )))
    }

    #[cfg(test)]
    pub async fn finish_run(
        &self,
        interaction_id: &str,
        run_id: &str,
        outcome: &RunOutcome,
        now: i64,
        rejected_before_target: bool,
    ) -> anyhow::Result<ObservationEvent> {
        self.finish_run_with_completion(
            interaction_id,
            run_id,
            outcome,
            now,
            rejected_before_target,
            None,
        )
        .await
    }

    /// 收尾事务：客户端交付结算与尾源、尾源的 Generation 节点、`run_finished` 同事务提交。
    /// 交付结算在同一事务内不再单独写 `run_state_changed` 行，状态随 `run_finished` 发布。
    pub async fn finish_run_with_completion(
        &self,
        interaction_id: &str,
        run_id: &str,
        outcome: &RunOutcome,
        now: i64,
        rejected_before_target: bool,
        completion: Option<ClientCompletionWrite<'_>>,
    ) -> anyhow::Result<ObservationEvent> {
        match self {
            Self::Sqlite(pool, _) => sqlite_write!(pool, |tx| {
                let seq = next_sqlite(&mut tx).await?;
                let completion_delivered_at = completion.as_ref().map(|c| c.delivered_at);
                let effective_delivered_at =
                    completion_delivered_at.or(outcome.delivery_completed_at);
                // 耗时采用实际结束时刻；终态事件不能排到延迟记录的前序事件之前。
                // 将客户端交付结算与 Run 收尾合并为单次 UPDATE，避免同事务内重复触发 stats_usage_run_update。
                type FinishedRunRow = (
                    bool,
                    i64,
                    bool,
                    Option<String>,
                    String,
                    Option<String>,
                    Option<i64>,
                    bool,
                    bool,
                );
                let (interrupted, recorded_at, committed, parent, status, reason, delivered_at, background, only_run): FinishedRunRow = sqlx::query_as(
                    "UPDATE inference_run_observations SET \
                        status=CASE \
                            WHEN user_interrupted=1 AND ?1!='failed' THEN 'user_interrupted' \
                            WHEN ?1='waiting_client' AND EXISTS(SELECT 1 FROM inference_run_observations c WHERE c.parent_run_id=inference_run_observations.id AND c.interaction_id=inference_run_observations.interaction_id) THEN 'superseded' \
                            ELSE ?1 END,\
                        terminal_reason=CASE \
                            WHEN user_interrupted=1 AND ?1!='failed' THEN 'user_interrupted' \
                            WHEN ?1='superseded' OR (?1='waiting_client' AND EXISTS(SELECT 1 FROM inference_run_observations c WHERE c.parent_run_id=inference_run_observations.id AND c.interaction_id=inference_run_observations.interaction_id)) THEN 'superseded' \
                            ELSE ?2 END,\
                        generation_node_id=COALESCE(?3,generation_node_id),\
                        finished_at=?4,\
                        last_active_at=MAX(last_active_at,CASE WHEN delivery_completed_at IS NULL AND ?9 IS NOT NULL THEN MAX(?5,?9) ELSE ?5 END),\
                        last_event_sequence=?6,\
                        rejected_before_target=MAX(rejected_before_target,?8),\
                        delivery_completed_at=COALESCE(delivery_completed_at,?10),\
                        client_output_committed=MAX(client_output_committed,?11) \
                     WHERE id=?7 \
                     RETURNING user_interrupted,last_active_at,client_output_committed,generation_parent_id,status,terminal_reason,delivery_completed_at,background_active>0,
                          NOT EXISTS(SELECT 1 FROM inference_run_observations sibling WHERE sibling.interaction_id=?12 AND sibling.id<>?7)",
                )
                .bind(&outcome.status)
                .bind(&outcome.terminal_reason)
                .bind(&outcome.generation_node_id)
                .bind(now)
                .bind(now)
                .bind(seq)
                .bind(run_id)
                .bind(rejected_before_target)
                .bind(completion_delivered_at)
                .bind(effective_delivered_at)
                .bind(outcome.client_output_committed)
                .bind(interaction_id)
                .fetch_one(&mut *tx)
                .await?;
                // 只有唯一 Run 且无需客户端工具证据时，RETURNING 已包含汇总所需的全部事实。
                let projection =
                    current_sqlite_batch().filter(|_| only_run && status != "waiting_client");
                let rolled = projection.as_ref().map(|_| {
                    super::grouping::rollup_status([(
                        if background {
                            "running"
                        } else {
                            status.as_str()
                        },
                        true,
                    )])
                });
                let mut payload = finish_payload(outcome, interrupted)?;
                payload["finished_at"] = Value::from(now);
                payload["status"] = Value::String(status);
                payload["terminal_reason"] = serde_json::to_value(reason)?;
                payload["delivery_completed_at"] = serde_json::to_value(delivered_at)?;
                payload["client_output_committed"] = Value::Bool(committed);
                payload["generation_parent_id"] = serde_json::to_value(parent)?;
                if projection.is_none() {
                    recompute_status_sqlite(&mut tx, interaction_id, seq).await?;
                }
                if let Some(tail) = completion.as_ref().and_then(|c| c.tail.as_ref()) {
                    write_tail_source_sqlite(
                        &mut tx,
                        run_id,
                        interaction_id,
                        tail,
                        outcome.generation_node_id.as_deref(),
                    )
                    .await?;
                } else if let Some(node) = outcome.generation_node_id.as_deref() {
                    sqlx::query(
                        "UPDATE observation_tail_sources SET generation_node_id=? WHERE run_id=?",
                    )
                    .bind(node)
                    .bind(run_id)
                    .execute(&mut *tx)
                    .await?;
                }
                insert_event_sqlite(
                    &mut tx,
                    EventInsert {
                        sequence: seq,
                        occurred_at: recorded_at,
                        interaction_id: Some(interaction_id),
                        run_id: Some(run_id),
                        rejection_id: None,
                        kind: "run_finished",
                        payload: &payload,
                    },
                )
                .await?;
                // 必须是本保存点最后一步；前面的尾源或事件若失败，不能在外层提交虚假终态。
                if let Some(slot) = projection {
                    slot.activity.lock().record(
                        None,
                        interaction_id,
                        recorded_at,
                        seq,
                        rolled,
                        None,
                    );
                }
                Ok(event(
                    seq,
                    recorded_at,
                    Some(interaction_id),
                    Some(run_id),
                    None,
                    "run_finished",
                    payload,
                ))
            }),
            Self::Postgres(pool, _) => pg_write!(pool, |tx| {
                let completion_delivered_at = completion.as_ref().map(|c| c.delivered_at);
                let effective_delivered_at =
                    completion_delivered_at.or(outcome.delivery_completed_at);
                // 耗时采用实际结束时刻；终态事件不能排到延迟记录的前序事件之前。
                type FinishedRunRow = (
                    bool,
                    i64,
                    bool,
                    Option<String>,
                    String,
                    Option<String>,
                    Option<i64>,
                    bool,
                    bool,
                    bool,
                );
                let owner = run_owner(&mut tx, interaction_id, run_id, false)
                    .await?
                    .ok_or(sqlx::Error::RowNotFound)?;
                let day = owner.partition_day;
                let (interrupted, recorded_at, committed, parent, status, reason, delivered_at, background,only_run,first_finish): FinishedRunRow = sqlx::query_as(
                    "UPDATE inference_run_observations SET \
                        status=CASE \
                            WHEN user_interrupted AND $1!='failed' THEN 'user_interrupted' \
                            WHEN $1='waiting_client' AND EXISTS(SELECT 1 FROM inference_run_observations c WHERE c.partition_day=$12 AND c.parent_run_id=inference_run_observations.id AND c.interaction_id=inference_run_observations.interaction_id) THEN 'superseded' \
                            ELSE $1 END,\
                        terminal_reason=CASE \
                            WHEN user_interrupted AND $1!='failed' THEN 'user_interrupted' \
                            WHEN $1='superseded' OR ($1='waiting_client' AND EXISTS(SELECT 1 FROM inference_run_observations c WHERE c.partition_day=$12 AND c.parent_run_id=inference_run_observations.id AND c.interaction_id=inference_run_observations.interaction_id)) THEN 'superseded' \
                            ELSE $2 END,\
                        generation_node_id=COALESCE($3,generation_node_id),\
                        finished_at=$4,stats_rolled_up=TRUE,\
                        last_active_at=GREATEST(last_active_at,CASE WHEN delivery_completed_at IS NULL AND $8::timestamptz IS NOT NULL THEN GREATEST($5,$8) ELSE $5 END),\
                        rejected_before_target=rejected_before_target OR $7,\
                        delivery_completed_at=COALESCE(delivery_completed_at,$9),\
                        client_output_committed=client_output_committed OR $10 \
                     WHERE id=$6 AND partition_day=$12 \
                     RETURNING user_interrupted,(extract(epoch from last_active_at)*1000)::bigint,client_output_committed,generation_parent_id,status,terminal_reason,(extract(epoch from delivery_completed_at)*1000)::bigint,background_active>0,
                          NOT EXISTS(SELECT 1 FROM inference_run_observations sibling WHERE sibling.partition_day=$12 AND sibling.interaction_id=$11 AND sibling.id<>$6), NOT OLD.stats_rolled_up",
                )
                .bind(&outcome.status)
                .bind(&outcome.terminal_reason)
                .bind(&outcome.generation_node_id)
                .bind(pg_time(now)?)
                .bind(pg_time(now)?)
                .bind(run_id)
                .bind(rejected_before_target)
                .bind(completion_delivered_at.map(pg_time).transpose()?)
                .bind(effective_delivered_at.map(pg_time).transpose()?)
                .bind(outcome.client_output_committed)
                .bind(interaction_id).bind(day)
                .fetch_one(&mut *tx)
                .await?;
                // 只有唯一 Run 且无需客户端工具证据时，RETURNING 已包含汇总所需的全部事实。
                if first_finish {
                    sqlx::query(include_str!("store/run_rollup.sql"))
                        .bind(run_id)
                        .bind(day)
                        .execute(&mut *tx)
                        .await?;
                }
                let projection =
                    current_postgres_batch().filter(|_| only_run && status != "waiting_client");
                let rolled = projection.as_ref().map(|_| {
                    super::grouping::rollup_status([(
                        if background {
                            "running"
                        } else {
                            status.as_str()
                        },
                        true,
                    )])
                });
                let mut payload = finish_payload(outcome, interrupted)?;
                payload["finished_at"] = Value::from(now);
                payload["status"] = Value::String(status);
                payload["terminal_reason"] = serde_json::to_value(reason)?;
                payload["delivery_completed_at"] = serde_json::to_value(delivered_at)?;
                payload["client_output_committed"] = Value::Bool(committed);
                payload["generation_parent_id"] = serde_json::to_value(parent)?;
                let seq = append_on_day(
                    &mut tx,
                    Some(day),
                    interaction_id,
                    run_id,
                    recorded_at,
                    "run_finished",
                    &payload,
                )
                .await?;
                set_run_sequence(&mut tx, day, run_id, seq).await?;
                if projection.is_none() {
                    refresh_interaction_postgres(&mut tx, interaction_id, seq, None, Some(day))
                        .await?;
                }
                if let Some(tail) = completion.as_ref().and_then(|c| c.tail.as_ref()) {
                    write_tail_source_postgres(
                        &mut tx,
                        day,
                        run_id,
                        interaction_id,
                        tail,
                        outcome.generation_node_id.as_deref(),
                    )
                    .await?;
                } else if let Some(node) = outcome.generation_node_id.as_deref() {
                    sqlx::query(crate::pg18::events::project_tail!(
                        "UPDATE observation_tail_sources SET generation_node_id=$3 WHERE run_id=$2 AND partition_day=$1"
                    ))
                    .bind(day)
                    .bind(run_id).bind(node)
                    .execute(&mut *tx)
                    .await?;
                }
                // 必须是本保存点最后一步；前面的尾源或事件若失败，不能在外层提交虚假终态。
                if let Some(slot) = projection {
                    slot.activity.lock().record(
                        Some(day),
                        interaction_id,
                        recorded_at,
                        seq,
                        rolled,
                        None,
                    );
                }
                Ok((event(
                    seq,
                    recorded_at,
                    Some(interaction_id),
                    Some(run_id),
                    None,
                    "run_finished",
                    payload,
                ), owner.principal, day))
            }).map(|(event, principal, day)| {
                if let Some(node) = &outcome.generation_node_id {
                    publish_generation_day((principal, node.clone()), day);
                }
                event
            }),
        }
    }

    #[tracing::instrument(target = "stravia::perf", name = "observation.writer.reject", skip_all)]
    pub(super) async fn reject(
        &self,
        rejection: Rejection<'_>,
    ) -> anyhow::Result<ObservationEvent> {
        #[cfg(feature = "test-support")]
        crate::storage_test_faults::inject_io("observation")?;
        #[cfg(feature = "test-support")]
        match self {
            Self::Sqlite(_, _) => crate::storage_test_faults::inject_sqlite("observation").await?,
            Self::Postgres(pool, _) => {
                crate::storage_test_faults::inject_postgres(pool, "observation").await?;
            }
        }
        let Rejection {
            ingress,
            outcome,
            metadata,
            debug_enabled: debug,
            occurred_at: now,
            started_at,
            duration_ms,
        } = rejection;
        let payload = serde_json::to_value(outcome)?;
        let failure = outcome
            .failure
            .as_ref()
            .map(serde_json::to_string)
            .transpose()?;
        match self {
            Self::Sqlite(pool, _) => sqlite_write!(pool, |tx| {
                let seq = next_sqlite(&mut tx).await?;
                sqlx::query("INSERT INTO rejected_request_observations (id,occurred_at,method,path,ingress_protocol,stage,code,status_code,debug_enabled,last_event_sequence,started_at,duration_ms,failure_json,request_model,api_key_id,api_key_name,project_id,project_name) VALUES (?,?,?,?,?,?,?,?,?,?,?,?,?,?,?,?,?,?)")
                    .bind(&ingress.id)
                    .bind(now)
                    .bind(&ingress.method)
                    .bind(&ingress.path)
                    .bind(&ingress.protocol)
                    .bind(&outcome.stage)
                    .bind(&outcome.code)
                    .bind(outcome.status_code)
                    .bind(debug)
                    .bind(seq)
                    .bind(started_at)
                    .bind(duration_ms)
                    .bind(&failure)
                    .bind(&metadata.model)
                    .bind(&metadata.api_key_id)
                    .bind(&metadata.api_key_name)
                    .bind(&metadata.project_id)
                    .bind(&metadata.project_name)
                    .execute(&mut *tx).await?;
                insert_event_sqlite(
                    &mut tx,
                    EventInsert {
                        sequence: seq,
                        occurred_at: now,
                        interaction_id: None,
                        run_id: None,
                        rejection_id: Some(&ingress.id),
                        kind: "request_rejected",
                        payload: &payload,
                    },
                )
                .await?;
                Ok(event(
                    seq,
                    now,
                    None,
                    None,
                    Some(&ingress.id),
                    "request_rejected",
                    payload,
                ))
            }),
            Self::Postgres(pool, _) => {
                pg_write!(pool, |tx| {
                    let day: NaiveDate = sqlx::query_scalar("INSERT INTO rejected_request_observations (partition_day,id,occurred_at,method,path,ingress_protocol,stage,code,status_code,debug_enabled,last_event_sequence,started_at,duration_ms,failure_json,request_model,api_key_id,api_key_name,project_id,project_name) VALUES (($2::timestamptz AT TIME ZONE 'UTC')::date,$1,$2,$3,$4,$5,$6,$7,$8,$9,$10,$11,$12,$13::text::jsonb,$14,$15,$16,$17,$18) RETURNING partition_day")
                    .bind(&ingress.id).bind(pg_time(now)?).bind(&ingress.method).bind(&ingress.path).bind(&ingress.protocol).bind(&outcome.stage).bind(&outcome.code).bind(i64::from(outcome.status_code)).bind(debug).bind(0_i64)
                    .bind(pg_time(started_at)?).bind(duration_ms).bind(&failure).bind(&metadata.model).bind(&metadata.api_key_id).bind(&metadata.api_key_name).bind(&metadata.project_id).bind(&metadata.project_name).fetch_one(&mut *tx).await?;
                    let seq:i64=sqlx::query_scalar("INSERT INTO observation_events(partition_day,occurred_at,rejection_id,kind,attrs) SELECT partition_day,occurred_at,id,'request_rejected',$2 FROM rejected_request_observations WHERE id=$1 AND partition_day=$3 RETURNING sequence").bind(&ingress.id).bind(encode_attrs(&payload)?).bind(day).fetch_one(&mut *tx).await?;
                    sqlx::query("INSERT INTO stats_rollup_outbox(source_kind,source_id,bucket_start,payload)
                        VALUES (4,$1,date_bin('15 minutes',$2::timestamptz,timestamptz 'epoch'),jsonb_build_object('charged_at',$2::timestamptz))")
                        .bind(&ingress.id).bind(pg_time(started_at)?).execute(&mut *tx).await?;
                    sqlx::query("UPDATE rejected_request_observations SET last_event_sequence=$1 WHERE id=$2 AND partition_day=$3").bind(seq).bind(&ingress.id).bind(day).execute(&mut *tx).await?;
                    Ok(event(
                        seq,
                        now,
                        None,
                        None,
                        Some(&ingress.id),
                        "request_rejected",
                        payload,
                    ))
                })
            }
        }
    }

    pub(super) async fn observed_generation_parent(
        &self,
        generation_node_id: &str,
        principal: &str,
    ) -> anyhow::Result<Option<super::grouping::ObservedParent>> {
        // Immutable transport evidence survives late observation work and restart recovery.
        // Old rows without this evidence cannot qualify for time-based grouping.
        match self {
            Self::Sqlite(pool, _) => Ok(sqlite_read!(pool, |conn| {
                sqlx::query_as("SELECT i.project_id,r.interaction_id,r.id AS run_id,r.delivery_completed_at AS delivery_completed_at FROM inference_run_observations r JOIN interaction_observations i ON i.id=r.interaction_id WHERE r.generation_node_id=? AND i.principal=? LIMIT 1")
                    .bind(generation_node_id).bind(principal).fetch_optional(conn).await?
            })),
            Self::Postgres(pool, _) => {
                let key = (principal.to_owned(), generation_node_id.to_owned());
                let hint = current_postgres_batch()
                    .and_then(|slot| slot.generation_days.lock().get(&key).copied())
                    .or_else(|| partition::generation_day(&key));
                let parent = pg_read!(pool, |conn| {
                    let mut parent = None;
                    for day in hint.into_iter().map(Some).chain(std::iter::once(None)) {
                        parent = sqlx::query_as::<_, super::grouping::ObservedParent>(
                            "SELECT r.partition_day,i.project_id,r.interaction_id,r.id AS run_id,
                                    (extract(epoch from r.delivery_completed_at)*1000)::bigint AS delivery_completed_at
                             FROM inference_run_observations r JOIN interaction_observations i
                               ON i.id=r.interaction_id AND i.partition_day=r.partition_day
                             WHERE r.generation_node_id=$1 AND i.principal=$2
                               AND ($3::date IS NULL OR r.partition_day=$3) LIMIT 1",
                        ).bind(generation_node_id).bind(principal).bind(day).persistent(false)
                            .fetch_optional(&mut *conn).await?;
                        if parent.is_some() {
                            break;
                        }
                    }
                    parent
                });
                if let Some(day) = parent.as_ref().and_then(|p| p.partition_day)
                    && hint != Some(day)
                {
                    publish_generation_day(key, day);
                }
                Ok(parent)
            }
        }
    }

    pub async fn generation_parent(
        &self,
        generation_node_id: &str,
    ) -> anyhow::Result<Option<(String, String)>> {
        match self {
            Self::Sqlite(pool, _) => Ok(sqlite_read!(pool, |conn| {
                sqlx::query_as("SELECT interaction_id,id FROM inference_run_observations WHERE generation_node_id=? LIMIT 1").bind(generation_node_id).fetch_optional(conn).await?
            })),
            Self::Postgres(pool, _) => Ok(pg_read!(pool, |conn| {
                sqlx::query_as("SELECT interaction_id,id FROM inference_run_observations WHERE generation_node_id=$1 LIMIT 1").bind(generation_node_id).fetch_optional(conn).await?
            })),
        }
    }

    pub(super) async fn recover_expired_replicas(&self) -> anyhow::Result<()> {
        let Self::Postgres(pool, _) = self else {
            return Ok(());
        };
        // 常规巡检仅探测活动交互的部分索引；有候选才做完整对账，写事务内再次检查租约。
        let stale: bool = sqlx::query_scalar("SELECT EXISTS(SELECT FROM interaction_observations i
            WHERE i.owner_replica_id IS NOT NULL AND i.status IN ('running','waiting_client')
            AND NOT EXISTS (SELECT FROM replica_leases l WHERE l.replica_id=i.owner_replica_id AND l.expires_at>now()))")
            .fetch_one(pool).await?;
        if stale {
            self.recover_after_restart().await?;
        }
        Ok(())
    }

    pub async fn recover_after_restart(&self) -> anyhow::Result<()> {
        let now = chrono::Utc::now().timestamp_millis();
        match self {
            Self::Sqlite(pool, _) => {
                let mut tx = pool.begin_write().await?;
                let mut runs:Vec<(String,String,String)>=sqlx::query_as("SELECT r.interaction_id,r.id,r.status FROM inference_run_observations r WHERE r.status='running' OR r.background_active>0 OR EXISTS(SELECT 1 FROM model_turn_observations mt WHERE mt.run_id=r.id AND mt.status='running') OR EXISTS(SELECT 1 FROM target_attempt_observations ta WHERE ta.run_id=r.id AND ta.status='running')")
                    .fetch_all(&mut *tx).await?;
                let old_interactions: Vec<(String, i64)> = sqlx::query_as("SELECT id,last_event_sequence FROM interaction_observations WHERE status IN ('running','waiting_client')")
                    .fetch_all(&mut *tx).await?;
                let mut affected: std::collections::HashMap<String, i64> =
                    old_interactions.into_iter().collect();
                let waiting: Vec<(String, String, String)> = sqlx::query_as("SELECT r.interaction_id,r.id,r.status FROM inference_run_observations r WHERE r.status='waiting_client' AND EXISTS(SELECT 1 FROM interaction_observations i WHERE i.id=r.interaction_id AND i.status IN ('running','waiting_client')) AND NOT EXISTS(SELECT 1 FROM inference_run_observations c WHERE c.parent_run_id=r.id AND c.interaction_id=r.interaction_id) ORDER BY r.interaction_id,r.id")
                    .fetch_all(&mut *tx).await?;
                let existing: std::collections::HashSet<_> =
                    runs.iter().map(|run| run.1.as_str()).collect();
                let mut pending = Vec::new();
                let mut unresolved = std::collections::HashSet::new();
                let mut index = 0;
                while index < waiting.len() {
                    let iid = &waiting[index].0;
                    let evidence = client_tool_evidence_sqlite(&mut tx, iid).await?;
                    let resolved = resolved_evidence(&evidence);
                    while index < waiting.len() && &waiting[index].0 == iid {
                        if !resolved.contains(waiting[index].1.as_str()) {
                            unresolved.insert(waiting[index].1.as_str());
                            if !existing.contains(waiting[index].1.as_str()) {
                                pending.push(waiting[index].clone());
                            }
                        }
                        index += 1;
                    }
                }
                drop(existing);
                runs.extend(pending);

                for (iid, rid, old_status) in &runs {
                    let seq = next_sqlite(&mut tx).await?;
                    let status = if old_status == "running" || unresolved.contains(rid.as_str()) {
                        "interrupted"
                    } else {
                        old_status.as_str()
                    };
                    sqlx::query("UPDATE inference_run_observations SET status=?,terminal_reason=CASE WHEN status='running' OR (status='waiting_client' AND ?='interrupted') THEN 'process_restarted' ELSE terminal_reason END,finished_at=CASE WHEN status='running' THEN COALESCE(finished_at,?) ELSE finished_at END,background_active=0,last_event_sequence=? WHERE id=?").bind(status).bind(status).bind(now).bind(seq).bind(rid).execute(&mut *tx).await?;
                    affected.insert(iid.clone(), seq);
                    insert_event_sqlite(
                        &mut tx,
                        EventInsert {
                            sequence: seq,
                            occurred_at: now,
                            interaction_id: Some(iid),
                            run_id: Some(rid),
                            rejection_id: None,
                            kind: "run_state_changed",
                            payload: &state_payload(status, None),
                        },
                    )
                    .await?;
                }
                sqlx::query("UPDATE target_attempt_observations SET status='interrupted',error_code=COALESCE(error_code,'process_restarted'),finished_at=COALESCE(finished_at,?),last_event_sequence=(SELECT r.last_event_sequence FROM inference_run_observations r WHERE r.id=target_attempt_observations.run_id) WHERE status='running'").bind(now).execute(&mut *tx).await?;
                sqlx::query("UPDATE model_turn_observations SET status='interrupted',finished_at=COALESCE(finished_at,?),last_event_sequence=(SELECT r.last_event_sequence FROM inference_run_observations r WHERE r.id=model_turn_observations.run_id) WHERE status='running'").bind(now).execute(&mut *tx).await?;
                for (id, seq) in affected {
                    recompute_status_sqlite(&mut tx, &id, seq).await?;
                }
                tx.commit().await?;
            }
            Self::Postgres(pool, _) => {
                let mut tx = pool.begin_write().await?;
                let now =
                    chrono::DateTime::from_timestamp_millis(now).context("invalid restart time")?;
                // 只恢复没有存活租约的交互；锁住所属交互，避免并发启动重复结算。
                let old_interactions: Vec<(String, i64)> = sqlx::query_as("SELECT i.id,i.last_event_sequence FROM interaction_observations i
                    WHERE NOT EXISTS (SELECT 1 FROM replica_leases l WHERE l.replica_id=i.owner_replica_id AND l.expires_at>now())
                    AND (i.status IN ('running','waiting_client') OR EXISTS (
                      SELECT 1 FROM inference_run_observations r WHERE r.partition_day=i.partition_day AND r.interaction_id=i.id
                      AND (r.status='running' OR r.background_active>0 OR NOT r.stats_rolled_up
                        OR EXISTS (SELECT 1 FROM model_turn_observations mt WHERE mt.partition_day=r.partition_day AND mt.run_id=r.id AND mt.status='running')
                        OR EXISTS (SELECT 1 FROM target_attempt_observations ta WHERE ta.partition_day=r.partition_day AND ta.run_id=r.id AND ta.status='running'))))
                    ORDER BY i.id FOR UPDATE OF i SKIP LOCKED").fetch_all(&mut *tx).await?;
                if old_interactions.is_empty() {
                    tx.commit().await?;
                    return Ok(());
                }
                let mut affected: std::collections::HashMap<String, i64> =
                    old_interactions.into_iter().collect();
                let ids: Vec<_> = affected.keys().collect();
                let mut runs: Vec<(String,String,String)> = sqlx::query_as("SELECT r.interaction_id,r.id,r.status FROM inference_run_observations r
                    WHERE r.interaction_id=ANY($1) AND (r.status='running' OR r.background_active>0 OR NOT r.stats_rolled_up
                    OR EXISTS (SELECT 1 FROM model_turn_observations mt WHERE mt.partition_day=r.partition_day AND mt.run_id=r.id AND mt.status='running')
                    OR EXISTS (SELECT 1 FROM target_attempt_observations ta WHERE ta.partition_day=r.partition_day AND ta.run_id=r.id AND ta.status='running'))")
                    .bind(&ids).fetch_all(&mut *tx).await?;
                let waiting: Vec<(String, String, String,chrono::NaiveDate)> = sqlx::query_as("SELECT r.interaction_id,r.id,r.status,r.partition_day FROM inference_run_observations r
                    WHERE r.interaction_id=ANY($1) AND r.status='waiting_client'
                    AND NOT EXISTS (SELECT 1 FROM inference_run_observations c WHERE c.partition_day=r.partition_day AND c.parent_run_id=r.id AND c.interaction_id=r.interaction_id)
                    ORDER BY r.interaction_id,r.id").bind(&ids).fetch_all(&mut *tx).await?;
                let existing: std::collections::HashSet<_> =
                    runs.iter().map(|run| run.1.as_str()).collect();
                let mut pending = Vec::new();
                let mut unresolved = std::collections::HashSet::new();
                let mut index = 0;
                while index < waiting.len() {
                    let iid = &waiting[index].0;
                    let evidence =
                        client_tool_evidence_postgres(&mut tx, iid, waiting[index].3).await?;
                    let resolved = resolved_evidence(&evidence);
                    while index < waiting.len() && &waiting[index].0 == iid {
                        if !resolved.contains(waiting[index].1.as_str()) {
                            unresolved.insert(waiting[index].1.as_str());
                            if !existing.contains(waiting[index].1.as_str()) {
                                let (iid, rid, status, _) = &waiting[index];
                                pending.push((iid.clone(), rid.clone(), status.clone()));
                            }
                        }
                        index += 1;
                    }
                }
                drop(existing);
                runs.extend(pending);

                for (iid, rid, old_status) in &runs {
                    let status = if old_status == "running" || unresolved.contains(rid.as_str()) {
                        "interrupted"
                    } else {
                        old_status.as_str()
                    };
                    let attrs = encode_attrs(&state_payload(status, None))?;
                    let (seq,day): (i64,NaiveDate) = sqlx::query_as("INSERT INTO observation_events (partition_day,occurred_at,interaction_id,run_id,kind,attrs)
                        SELECT partition_day,$1,interaction_id,id,'run_state_changed',$2 FROM inference_run_observations WHERE id=$3 AND interaction_id=$4 RETURNING sequence,partition_day")
                        .bind(now).bind(attrs).bind(rid).bind(iid).fetch_one(&mut *tx).await?;
                    let first_finish: bool = sqlx::query_scalar("UPDATE inference_run_observations SET status=$1,terminal_reason=CASE WHEN status='running' OR (status='waiting_client' AND $1='interrupted') THEN 'process_restarted' ELSE terminal_reason END,finished_at=CASE WHEN status='running' THEN COALESCE(finished_at,$2) ELSE finished_at END,background_active=0,last_event_sequence=$3,stats_rolled_up=TRUE WHERE id=$4 RETURNING NOT OLD.stats_rolled_up").bind(status).bind(now).bind(seq).bind(rid).fetch_one(&mut *tx).await?;
                    affected.insert(iid.clone(), seq);
                    // 恢复只有展示状态，没有结算事实。不能抢占另一副本尚在提交的幂等键，
                    // 也不能为同一次尝试额外生成一条成本未知的 outbox。
                    sqlx::query("UPDATE target_attempt_observations SET status='interrupted',error_code=COALESCE(error_code,'process_restarted'),finished_at=COALESCE(finished_at,$1),last_event_sequence=$2 WHERE status='running' AND run_id=$3").bind(now).bind(seq).bind(rid).execute(&mut *tx).await?;
                    if first_finish {
                        sqlx::query(include_str!("store/run_rollup.sql"))
                            .bind(rid)
                            .bind(day)
                            .execute(&mut *tx)
                            .await?;
                    }
                    sqlx::query("UPDATE model_turn_observations SET status='interrupted',finished_at=COALESCE(finished_at,$1),last_event_sequence=$2 WHERE status='running' AND run_id=$3").bind(now).bind(seq).bind(rid).execute(&mut *tx).await?;
                }
                for (id, seq) in affected {
                    recompute_status_postgres(&mut tx, &id, seq).await?;
                }
                tx.commit().await?;
            }
        }
        Ok(())
    }

    // 同一 MVCC 快照下读取存活事件和清理水位，不能使用非事务性的 IDENTITY 序列。
    pub(super) const PG_SEQUENCE_BOUNDS: &'static str = "SELECT greatest(
        coalesce((SELECT max(sequence) FROM observation_event_keys),0),
        (SELECT position FROM history_retention_watermarks WHERE name='observation_events.sequence')),
        (SELECT min(sequence) FROM observation_event_keys)";

    pub async fn max_sequence(&self) -> anyhow::Result<i64> {
        match self {
            Self::Sqlite(pool, _) => Ok(sqlx::query_scalar(
                "SELECT next_sequence-1 FROM observation_sequence WHERE singleton_id=1",
            )
            .fetch_one(pool)
            .await?),
            Self::Postgres(pool, _) => Ok(sqlx::query_scalar(Self::PG_SEQUENCE_BOUNDS)
                .fetch_one(pool)
                .await?),
        }
    }
    // 用作 SSE 起点的快照，先记下上界并等更早的发号者结束，再读业务数据。
    // 先读数据后取 MAX 会跳过两次读取之间刚刚提交的事件。
    pub(super) async fn snapshot_sequence(&self) -> anyhow::Result<i64> {
        let upper = self.max_sequence().await?;
        if upper > 0
            && let Self::Postgres(pool, _) = self
        {
            wait_for_event_inserts(pool).await?;
        }
        // 屏障只覆盖采样时的写者。等待后重新取 MAX 可能越过新写者尚未提交的小序号。
        Ok(upper)
    }

    pub async fn min_sequence(&self) -> anyhow::Result<Option<i64>> {
        match self {
            Self::Sqlite(p, _) => Ok(sqlx::query_scalar(
                "SELECT MIN(sequence) FROM observation_events",
            )
            .fetch_one(p)
            .await?),
            Self::Postgres(p, _) => Ok(sqlx::query_scalar(
                "SELECT MIN(sequence) FROM observation_event_keys",
            )
            .fetch_one(p)
            .await?),
        }
    }
    pub async fn replay(&self, after: i64) -> anyhow::Result<Vec<ObservationEvent>> {
        let mut events = match self {
            Self::Sqlite(p, _) => load_events_sqlite(p, after).await?,
            Self::Postgres(p, _) => load_events_postgres(p, after).await?,
        };
        super::hydrate::hydrate(self, &mut events).await?;
        Ok(events)
    }
}

#[derive(sqlx::FromRow)]
struct InterruptedAttempt {
    id: String,
    model_turn_id: String,
    started_at: i64,
    first_token_ms: Option<i64>,
    input_tokens: Option<i64>,
    output_tokens: Option<i64>,
    cache_read_tokens: Option<i64>,
    cache_write_tokens: Option<i64>,
    reasoning_tokens: Option<i64>,
    image_count: Option<i64>,
    input_characters: Option<i64>,
    audio_duration_ms: Option<i64>,
    usage_recorded: bool,
}

impl InterruptedAttempt {
    fn terminal_payload(self, at: i64) -> anyhow::Result<Value> {
        let finished_at = at.max(self.started_at);
        let mut payload = serde_json::to_value(RunEvent::TargetAttemptFinished {
            model_turn_id: self.model_turn_id,
            attempt_id: self.id,
            status: "interrupted".into(),
            status_code: None,
            error_code: Some("observation_gap".into()),
            error: None,
            duration_ms: finished_at.saturating_sub(self.started_at),
            first_token_ms: self.first_token_ms,
            usage: self.usage_recorded.then_some(ConfirmedUsage {
                input_tokens: self.input_tokens,
                output_tokens: self.output_tokens,
                cache_read_tokens: self.cache_read_tokens,
                cache_write_tokens: self.cache_write_tokens,
                reasoning_tokens: self.reasoning_tokens,
                image_count: self.image_count,
                input_characters: self.input_characters,
                audio_duration_ms: self.audio_duration_ms,
                coverage: None,
            }),
            amounts: None,
        })?;
        payload["finished_at"] = Value::from(finished_at);
        Ok(payload)
    }
}

fn turn_finish_payload(
    turn: &RunEvent,
    attempt: Option<(&RunEvent, i64)>,
    merged_usage: Option<ConfirmedUsage>,
) -> anyhow::Result<Value> {
    let mut attrs = attrs_without_kind(turn)?;
    let usage = merged_usage.as_ref();
    if let Some((attempt, attempt_at)) = attempt {
        let mut attempt_attrs = attrs_without_kind(attempt)?;
        if let Some(usage) = usage {
            attempt_attrs.insert("usage".into(), serde_json::to_value(usage)?);
        }
        if let Some(usage) = attempt_attrs.get("usage") {
            attrs.insert("usage".into(), usage.clone());
        }
        attrs.insert("attempt".into(), Value::Object(attempt_attrs));
        attrs.insert("attempt_at".into(), Value::from(attempt_at));
    }
    Ok(Value::Object(attrs))
}

fn finish_payload(outcome: &RunOutcome, interrupted: bool) -> anyhow::Result<Value> {
    let mut payload = serde_json::to_value(outcome)?;
    if interrupted && outcome.status != "failed" {
        payload["status"] = Value::String("user_interrupted".into());
        payload["terminal_reason"] = Value::String("user_interrupted".into());
    }
    Ok(payload)
}

/// 新增 User 输入打断父 Interaction 时的前驱清扫：仍在执行的 Run 仅打标记、终态
/// 由 finish 写入；叶子等待分支真正被输入中断记 user_interrupted；已有续接 Run 的
/// 等待分支其实早被接替，记 superseded 而非误标中断。
async fn interrupt_predecessors_sqlite(
    tx: &mut sqlx::SqliteConnection<'_>,
    interaction_id: &str,
    now: i64,
) -> anyhow::Result<()> {
    let runs:Vec<(String,String,bool)>=sqlx::query_as("SELECT id,status,NOT EXISTS(SELECT 1 FROM inference_run_observations c WHERE c.parent_run_id=inference_run_observations.id AND c.interaction_id=inference_run_observations.interaction_id) FROM inference_run_observations WHERE interaction_id=? AND status IN ('running','waiting_client')").bind(interaction_id).fetch_all(&mut *tx).await?;
    let mut last = None;
    for (rid, old_status, leaf) in runs {
        let seq = next_sqlite(tx).await?;
        let (status, reason) = match (old_status.as_str(), leaf) {
            ("waiting_client", true) => ("user_interrupted", "user_interrupted"),
            ("waiting_client", false) => ("superseded", "superseded"),
            _ => (old_status.as_str(), "user_interrupted"),
        };
        let interrupted = reason == "user_interrupted";
        sqlx::query("UPDATE inference_run_observations SET user_interrupted=?,status=?,terminal_reason=?,finished_at=CASE WHEN ?='user_interrupted' THEN COALESCE(finished_at,?) ELSE finished_at END,last_event_sequence=? WHERE id=?").bind(interrupted).bind(status).bind(reason).bind(status).bind(now).bind(seq).bind(&rid).execute(&mut *tx).await?;
        insert_event_sqlite(
            tx,
            EventInsert {
                sequence: seq,
                occurred_at: now,
                interaction_id: Some(interaction_id),
                run_id: Some(&rid),
                rejection_id: None,
                kind: "run_state_changed",
                payload: &state_payload(status, None),
            },
        )
        .await?;
        last = Some(seq);
    }
    if let Some(seq) = last {
        recompute_status_sqlite(tx, interaction_id, seq).await?;
    }
    Ok(())
}
async fn interaction_location(
    tx: &mut sqlx::PgConnection<'_>,
    id: &str,
) -> anyhow::Result<Option<(NaiveDate, String)>> {
    for hint in write_candidates(id) {
        let row = sqlx::query_as("SELECT partition_day,root_id FROM interaction_observations WHERE id=$1 AND ($2::date IS NULL OR partition_day=$2)")
            .bind(id).bind(hint).fetch_optional(&mut *tx).await?;
        if row.is_some() {
            return Ok(row);
        }
    }
    Ok(None)
}

async fn interrupt_predecessors_postgres(
    tx: &mut sqlx::PgConnection<'_>,
    interaction_id: &str,
    day: NaiveDate,
    now: i64,
) -> anyhow::Result<()> {
    let runs:Vec<(String,String,bool)>=sqlx::query_as("SELECT id,status,NOT EXISTS(SELECT 1 FROM inference_run_observations c WHERE c.partition_day=$2 AND c.parent_run_id=inference_run_observations.id AND c.interaction_id=inference_run_observations.interaction_id) FROM inference_run_observations WHERE interaction_id=$1 AND partition_day=$2 AND status IN ('running','waiting_client')").bind(interaction_id).bind(day).fetch_all(&mut *tx).await?;
    let mut last = None;
    for (rid, old_status, leaf) in runs {
        let (status, reason) = match (old_status.as_str(), leaf) {
            ("waiting_client", true) => ("user_interrupted", "user_interrupted"),
            ("waiting_client", false) => ("superseded", "superseded"),
            _ => (old_status.as_str(), "user_interrupted"),
        };
        let interrupted = reason == "user_interrupted";
        let seq = append_on_day(
            tx,
            Some(day),
            interaction_id,
            &rid,
            now,
            "run_state_changed",
            &state_payload(status, None),
        )
        .await?;
        sqlx::query("UPDATE inference_run_observations SET user_interrupted=$1,status=$2,terminal_reason=$3,finished_at=CASE WHEN $2='user_interrupted' THEN COALESCE(finished_at,$4) ELSE finished_at END,last_event_sequence=$5 WHERE id=$6 AND partition_day=$7").bind(interrupted).bind(status).bind(reason).bind(pg_time(now)?).bind(seq).bind(&rid).bind(day).execute(&mut *tx).await?;

        last = Some(seq);
    }
    if let Some(seq) = last {
        refresh_interaction_postgres(tx, interaction_id, seq, None, Some(day)).await?;
    }
    Ok(())
}

/// 续接准入证明客户端已经回来：仍停在 waiting_client 的父 Run 直接终结为
/// superseded，不再滞留到被后续新输入清扫或断连清扫误标。
async fn supersede_waiting_parent_sqlite(
    tx: &mut sqlx::SqliteConnection<'_>,
    interaction_id: &str,
    parent_run_id: &str,
    superseded_by: &str,
    now: i64,
) -> anyhow::Result<()> {
    let parent: Option<String> = sqlx::query_scalar(
        "SELECT status FROM inference_run_observations WHERE id=? AND interaction_id=?",
    )
    .bind(parent_run_id)
    .bind(interaction_id)
    .fetch_optional(&mut *tx)
    .await?;
    let Some(status) = parent else {
        return Ok(());
    };
    if status != "waiting_client" {
        return Ok(());
    }
    let seq = next_sqlite(tx).await?;
    let changed = sqlx::query("UPDATE inference_run_observations SET status='superseded',terminal_reason='superseded',last_event_sequence=? WHERE id=? AND status='waiting_client'")
        .bind(seq).bind(parent_run_id).execute(&mut *tx).await?.rows_affected();
    if changed == 0 {
        return Ok(());
    }
    insert_event_sqlite(
        tx,
        EventInsert {
            sequence: seq,
            occurred_at: now,
            interaction_id: Some(interaction_id),
            run_id: Some(parent_run_id),
            rejection_id: None,
            kind: "run_state_changed",
            payload: &state_payload("superseded", Some(superseded_by)),
        },
    )
    .await?;
    Ok(())
}
async fn supersede_waiting_parent_postgres(
    tx: &mut sqlx::PgConnection<'_>,
    day: chrono::NaiveDate,
    interaction_id: &str,
    parent_run_id: &str,
    superseded_by: &str,
    now: i64,
) -> anyhow::Result<()> {
    let parent: Option<String> = sqlx::query_scalar(
        "SELECT status FROM inference_run_observations WHERE id=$1 AND interaction_id=$2 AND partition_day=$3 FOR UPDATE",
    )
    .bind(parent_run_id)
    .bind(interaction_id)
    .bind(day)
    .fetch_optional(&mut *tx)
    .await?;
    let Some(status) = parent else {
        return Ok(());
    };
    if status != "waiting_client" {
        return Ok(());
    }
    let seq:i64 = sqlx::query_scalar("INSERT INTO observation_events(partition_day,interaction_id,run_id,occurred_at,kind,attrs) VALUES($1,$2,$3,$4,'run_state_changed',$5) RETURNING sequence")
        .bind(day).bind(interaction_id).bind(parent_run_id).bind(pg_time(now)?)
        .bind(encode_attrs(&state_payload("superseded", Some(superseded_by)))?).fetch_one(&mut *tx).await?;
    let changed = sqlx::query("UPDATE inference_run_observations SET status='superseded',terminal_reason='superseded',last_event_sequence=$1 WHERE id=$2 AND partition_day=$3 AND status='waiting_client'")
        .bind(seq).bind(parent_run_id).bind(day).execute(&mut *tx).await?.rows_affected();
    if changed == 0 {
        return Ok(());
    }

    Ok(())
}

async fn next_sqlite(tx: &mut sqlx::SqliteConnection<'_>) -> anyhow::Result<i64> {
    next_sqlite_batch(tx, 1).await
}

fn checked_event_count(len: usize) -> anyhow::Result<i64> {
    let count = i64::try_from(len)
        .map_err(|_| anyhow::anyhow!("observation event batch size overflows i64"))?;
    anyhow::ensure!(count > 0, invariant("empty_sequence_batch"));
    Ok(count)
}

/// WHERE 先比较上界再进位：序列耗尽显式报错，i64::MAX 边界也不会隐式提升为
/// REAL；RETURNING 的末端减回条数即首序列，不存在 end+1 溢出点。
async fn next_sqlite_batch(
    tx: &mut sqlx::SqliteConnection<'_>,
    count: usize,
) -> anyhow::Result<i64> {
    let count = checked_event_count(count)?;
    if let Some(slot) = current_sqlite_batch() {
        // BEGIN IMMEDIATE 已排除其他写者。只读一次水位，批末和事件一起推进；
        // 保存点回滚允许留下未发布的空号，外层回滚则整批水位作废。
        let next = slot.activity.lock().sqlite_next;
        let first: i64 = match next {
            Some(value) => value,
            None => {
                sqlx::query_scalar(
                    "SELECT next_sequence FROM observation_sequence WHERE singleton_id=1",
                )
                .fetch_one(&mut *tx)
                .await?
            }
        };
        let next = first
            .checked_add(count)
            .context(invariant("sequence_exhausted"))?;
        slot.activity.lock().sqlite_next = Some(next);
        return Ok(first);
    }
    sqlx::query_scalar(
        "UPDATE observation_sequence SET next_sequence=next_sequence+?1 WHERE singleton_id=1 AND next_sequence<=?2 RETURNING next_sequence-?1",
    )
    .bind(count)
    .bind(i64::MAX - count)
    .fetch_optional(&mut *tx)
    .await?
    .ok_or_else(|| anyhow::anyhow!("observation event sequence is exhausted"))
}

fn state_payload(status: &str, superseded_by: Option<&str>) -> Value {
    serde_json::json!({"status": status, "superseded_by": superseded_by})
}

struct EventInsert<'a> {
    sequence: i64,
    occurred_at: i64,
    interaction_id: Option<&'a str>,
    run_id: Option<&'a str>,
    rejection_id: Option<&'a str>,
    kind: &'a str,
    /// kind 独有的小属性；无属性的 kind 传 `Value::Null`，落库为 NULL。
    payload: &'a Value,
}

/// 事件的工具关联列从 attrs 派生，查询侧不再解析正文。
pub(super) fn event_tool_id(attrs: Option<&Value>) -> Option<&str> {
    attrs
        .and_then(|attrs| attrs.get("tool_id"))
        .and_then(Value::as_str)
}

pub(super) fn event_operation_id(attrs: Option<&Value>) -> Option<&str> {
    attrs
        .and_then(|attrs| attrs.get("operation_id"))
        .and_then(Value::as_str)
}

/// 只保留 kind 独有属性；`kind` 由列单独保存，读取时再拼回事件视图。
pub(super) fn encode_attrs(payload: &Value) -> anyhow::Result<Option<Vec<u8>>> {
    encode_event_attrs(
        payload
            .get("kind")
            .and_then(Value::as_str)
            .unwrap_or_default(),
        payload,
    )
}

fn item_ordinal(id: &str) -> anyhow::Result<i64> {
    let ordinal = parse_item_block_id(id).context(invariant("invalid_block_id"))?;
    i64::try_from(ordinal).context(invariant("invalid_block_id"))
}

/// 上游地址仅供调试，不能随开始事件落盘；计费投影仍消费原始 RunEvent。
pub(super) fn encode_event_attrs(kind: &str, payload: &Value) -> anyhow::Result<Option<Vec<u8>>> {
    let Value::Object(object) = payload else {
        return Ok(None);
    };
    let mut bytes = Vec::with_capacity(128);
    serde::Serializer::collect_map(
        &mut serde_json::Serializer::new(&mut bytes),
        object.iter().filter(|(key, _)| {
            *key != "kind" && !(kind == "target_attempt_started" && *key == "upstream_url")
        }),
    )?;
    Ok(Some(
        crate::storage_codec::encode(bytes.into()).context(invariant("codec_error"))?,
    ))
}

pub(super) fn attrs_value(payload: &Value) -> Option<&Value> {
    match payload {
        Value::Null => None,
        other => Some(other),
    }
}

/// 事件去掉 `kind` 后的独有属性；合并行（如 Turn 开始）用它拼装 attrs。
fn attrs_without_kind(event: &RunEvent) -> anyhow::Result<serde_json::Map<String, Value>> {
    let Value::Object(mut object) = serde_json::to_value(event)? else {
        return Ok(serde_json::Map::new());
    };
    object.remove("kind");
    // 合并到 model_turn_started.attempt 之前即移除，避免复制整份载荷。
    if matches!(event, RunEvent::TargetAttemptStarted { .. }) {
        object.remove("upstream_url");
    }
    Ok(object)
}

/// 用户 item 的文本正文；空字符串同样寻址。
fn split_user_input(units: &[String]) -> Vec<Content> {
    units.iter().map(text_content).collect()
}

async fn insert_event_sqlite(
    tx: &mut sqlx::SqliteConnection<'_>,
    event: EventInsert<'_>,
) -> anyhow::Result<()> {
    let attrs = attrs_value(event.payload);
    sqlx::query("INSERT INTO observation_events (sequence,occurred_at,interaction_id,run_id,rejection_id,kind,attrs,tool_id,operation_id) VALUES (?,?,?,?,?,?,?,?,?)").bind(event.sequence).bind(event.occurred_at).bind(event.interaction_id).bind(event.run_id).bind(event.rejection_id).bind(event.kind).bind(encode_event_attrs(event.kind, event.payload)?).bind(event_tool_id(attrs)).bind(event_operation_id(attrs)).execute(&mut *tx).await?;
    Ok(())
}
fn pg_time(at: i64) -> anyhow::Result<chrono::DateTime<chrono::Utc>> {
    chrono::DateTime::from_timestamp_millis(at).context(invariant("invalid_observation_timestamp"))
}

// 事件的时间、类型与归属先写入，投影和正文引用使用数据库实际返回的序号。
async fn append_header(
    tx: &mut sqlx::PgConnection<'_>,
    day: NaiveDate,
    iid: &str,
    rid: &str,
    at: i64,
    kind: &str,
) -> anyhow::Result<i64> {
    Ok(sqlx::query_scalar("INSERT INTO observation_events(partition_day,interaction_id,run_id,occurred_at,kind) SELECT partition_day,interaction_id,id,$3,$4 FROM inference_run_observations WHERE id=$2 AND interaction_id=$1 AND partition_day=$5 RETURNING sequence").bind(iid).bind(rid).bind(pg_time(at)?).bind(kind).bind(day).fetch_one(tx).await?)
}
async fn append_postgres(
    tx: &mut sqlx::PgConnection<'_>,
    iid: &str,
    rid: &str,
    at: i64,
    kind: &str,
    payload: &Value,
) -> anyhow::Result<i64> {
    append_on_day(tx, None, iid, rid, at, kind, payload).await
}

async fn append_on_day(
    tx: &mut sqlx::PgConnection<'_>,
    day: Option<NaiveDate>,
    iid: &str,
    rid: &str,
    at: i64,
    kind: &str,
    payload: &Value,
) -> anyhow::Result<i64> {
    let attrs = attrs_value(payload);
    Ok(sqlx::query_scalar("INSERT INTO observation_events(partition_day,interaction_id,run_id,occurred_at,kind,attrs,tool_id,operation_id) SELECT partition_day,interaction_id,id,$3,$4,$5,$6,$7 FROM inference_run_observations WHERE id=$2 AND interaction_id=$1 AND ($8::date IS NULL OR partition_day=$8) RETURNING sequence").bind(iid).bind(rid).bind(pg_time(at)?).bind(kind).bind(encode_event_attrs(kind, payload)?).bind(event_tool_id(attrs)).bind(event_operation_id(attrs)).bind(day).fetch_one(tx).await?)
}

/// 一个复用事件最多 50 个映射 × 50 个位置；按块写入，绑定参数数留有余量。
const REUSE_ROW_BATCH: usize = 100;

struct ReuseRow<'a> {
    marker: &'a str,
    interaction_id: &'a str,
    run_id: Option<&'a str>,
    source_type: &'a str,
    tool_id: &'a str,
    latest_input: bool,
    last_reused_at: i64,
}

/// 把复用事件展开成登记行。没有占位符的映射无法关联回创建行，不登记；
/// `tool_id` 与 `latest_input` 按去重键归一，与读取侧返回的来源字段一致。
/// 位置携带 `rule_id`，不同规则可以在同一位置命中同一秘密，归一后就会落到同一主键；
/// 一条 INSERT 不能对同一行执行两次 `ON CONFLICT`（PostgreSQL 直接报错），
/// 而同一事件的登记行共享时间与 Run，所以这里按主键先取第一条。
fn reuse_rows<'a>(
    interaction_id: &'a str,
    run_id: Option<&'a str>,
    occurred_at: i64,
    discoveries: &'a [CredentialDiscovery],
) -> Vec<ReuseRow<'a>> {
    let mut rows = Vec::new();
    let mut seen = std::collections::HashSet::new();
    for discovery in discoveries {
        let Some(marker) = discovery
            .marker
            .as_deref()
            .filter(|marker| !marker.is_empty())
        else {
            continue;
        };
        for locator in &discovery.locators {
            let source_type = locator.source_type.as_str();
            let tool_id = locator.tool_id.as_deref().unwrap_or_default();
            let latest_input = locator.tool_id.is_none() && locator.latest_input.unwrap_or(false);
            if !seen.insert((marker, interaction_id, source_type, tool_id, latest_input)) {
                continue;
            }
            rows.push(ReuseRow {
                marker,
                interaction_id,
                run_id,
                source_type,
                tool_id,
                latest_input,
                last_reused_at: occurred_at,
            });
        }
    }
    rows
}

/// 登记行的写入语句；两种后端只差绑定风格，冲突处理必须完全一致。
const REUSE_INSERT: &str = "INSERT INTO credential_mapping_reuses(marker,interaction_id,run_id,source_type,tool_id,latest_input,last_reused_at)";
/// 只有更晚的复用能覆盖时间与 Run：乱序到达的旧事件不得回退最新事实，时间相同时保留先写入的 Run。
const REUSE_CONFLICT: &str = " ON CONFLICT(marker,interaction_id,source_type,tool_id,latest_input) DO UPDATE SET run_id=excluded.run_id,last_reused_at=excluded.last_reused_at WHERE excluded.last_reused_at>credential_mapping_reuses.last_reused_at";

fn insert_reuse_sql(builder: &mut sqlx::QueryBuilder<sqlx::Sqlite>, rows: &[ReuseRow<'_>]) {
    builder.push(REUSE_INSERT);
    builder.push_values(rows, |mut values, row| {
        values
            .push_bind(row.marker)
            .push_bind(row.interaction_id)
            .push_bind(row.run_id)
            .push_bind(row.source_type)
            .push_bind(row.tool_id)
            .push_bind(row.latest_input)
            .push_bind(row.last_reused_at);
    });
    builder.push(REUSE_CONFLICT);
}

fn insert_reuse_sql_postgres(
    builder: &mut sqlx::QueryBuilder<sqlx::Postgres>,
    day: chrono::NaiveDate,
    rows: &[ReuseRow<'_>],
) {
    builder.push("INSERT INTO credential_mapping_reuses(partition_day,marker,interaction_id,run_id,source_type,tool_id,latest_input,last_reused_at)");
    builder.push_values(rows, |mut values, row| {
        values
            .push_bind(day)
            .push_bind(row.marker)
            .push_bind(row.interaction_id)
            .push_bind(row.run_id)
            .push_bind(row.source_type)
            .push_bind(row.tool_id)
            .push_bind(row.latest_input)
            .push_bind(chrono::DateTime::<chrono::Utc>::from_timestamp_millis(
                row.last_reused_at,
            ));
    });
    builder.push(" ON CONFLICT(marker,interaction_id,source_type,tool_id,latest_input,partition_day) DO UPDATE SET run_id=excluded.run_id,last_reused_at=excluded.last_reused_at WHERE excluded.last_reused_at>credential_mapping_reuses.last_reused_at");
}

/// 与复用事件同一事务登记，任何一步失败都会连同事件一起回滚。
pub(super) async fn upsert_credential_mapping_reuses_sqlite(
    tx: &mut sqlx::SqliteConnection<'_>,
    interaction_id: &str,
    run_id: Option<&str>,
    occurred_at: i64,
    discoveries: &[CredentialDiscovery],
) -> anyhow::Result<()> {
    for chunk in
        reuse_rows(interaction_id, run_id, occurred_at, discoveries).chunks(REUSE_ROW_BATCH)
    {
        let mut insert = sqlx::QueryBuilder::<sqlx::Sqlite>::new("");
        insert_reuse_sql(&mut insert, chunk);
        insert.build().execute(&mut *tx).await?;
    }
    Ok(())
}

pub(super) async fn upsert_credential_mapping_reuses_postgres(
    tx: &mut sqlx::PgConnection<'_>,
    interaction_id: &str,
    run_id: Option<&str>,
    occurred_at: i64,
    discoveries: &[CredentialDiscovery],
) -> anyhow::Result<()> {
    let day = sqlx::query_scalar("SELECT partition_day FROM interaction_observations WHERE id=$1")
        .bind(interaction_id)
        .fetch_one(&mut *tx)
        .await?;
    for chunk in
        reuse_rows(interaction_id, run_id, occurred_at, discoveries).chunks(REUSE_ROW_BATCH)
    {
        let mut insert = sqlx::QueryBuilder::<sqlx::Postgres>::new("");
        insert_reuse_sql_postgres(&mut insert, day, chunk);
        insert.build().execute(&mut *tx).await?;
    }
    Ok(())
}

fn cost_basis_column(basis: Option<CostBasis>) -> Option<&'static str> {
    match basis?.attempt_basis()? {
        CostBasis::Usage => Some("usage"),
        CostBasis::Subscription => Some("subscription"),
        // attempt_basis 已把不计算成本的 Provider 归为 None。
        CostBasis::Untracked => None,
    }
}

type AttemptAmountColumns = (
    Option<&'static str>,
    Option<i64>,
    Option<i64>,
    Option<&'static str>,
    Option<i64>,
    Option<i64>,
);

/// Recovery terminals preserve the start-time basis without fabricating amounts.
fn attempt_amount_columns(amounts: &AttemptAmounts) -> AttemptAmountColumns {
    // 不计算成本的 Provider 不写基准也不写金额；Route 计费与成本基准无关，照常记录。
    let basis = cost_basis_column(Some(amounts.cost_basis));
    let (cost_usd, cost_custom) = match amounts
        .cost_basis
        .attempt_basis()
        .and(amounts.cost.as_ref())
    {
        Some(amount) => (Some(amount.usd_nanos), amount.custom_nanos),
        None => (None, None),
    };
    let (billing_state, billing_usd, billing_custom) = match &amounts.billing {
        Some(BillingOutcome::Charged(amount)) => {
            (Some("charged"), Some(amount.usd_nanos), amount.custom_nanos)
        }
        Some(BillingOutcome::Unknown) => (Some("unknown"), None, None),
        None => (None, None, None),
    };
    (
        basis,
        cost_usd,
        cost_custom,
        billing_state,
        billing_usd,
        billing_custom,
    )
}

/// 只读取尝试投影和它指向的一条终态。事务内尚未 flush 的终态从待发布队列取。
/// 修订复用原 kind 和非用量属性，不重新执行终态结算，也不重放费用或后台计数。
struct UsageRevision {
    kind: String,
    payload: Value,
}

impl UsageRevision {
    fn from_terminal(
        kind: String,
        mut payload: Value,
        attempt_id: &str,
        usage: &ConfirmedUsage,
    ) -> anyhow::Result<Option<Self>> {
        let target = match kind.as_str() {
            "target_attempt_finished" => &mut payload,
            "model_turn_finished" => &mut payload["attempt"],
            _ => return Ok(None),
        };
        if target["attempt_id"].as_str() != Some(attempt_id) {
            return Ok(None);
        }
        target["usage"] = serde_json::to_value(usage)?;
        if kind == "model_turn_finished" {
            payload["usage"] = payload["attempt"]["usage"].clone();
        }
        if let Some(attrs) = payload.as_object_mut() {
            attrs.remove("first_received_at");
            attrs.remove("receive_order");
        }
        Ok(Some(Self { kind, payload }))
    }
}

enum UsageChange {
    Unchanged,
    Early,
    Revised(UsageRevision),
    MissingAttempt(UsageRevision),
}

// 缺失开始投影时仍可能有结束事实。只走同一 Run 的倒序索引，遇到匹配的最新
// 事实即止；绝不把别的尝试或同一 ID 在其他 Run 上的统计归到这里。
fn missing_attempt_revision(
    kind: &str,
    payload: &Value,
    attempt_id: &str,
    usage: &ConfirmedUsage,
) -> anyhow::Result<Option<UsageChange>> {
    let attrs = match kind {
        "target_attempt_finished" => payload,
        "model_turn_finished" => &payload["attempt"],
        _ => return Ok(None),
    };
    if attrs["attempt_id"].as_str() != Some(attempt_id) {
        return Ok(None);
    }
    let mut current = serde_json::from_value::<Option<ConfirmedUsage>>(attrs["usage"].clone())?;
    if let Some(previous) = &mut current {
        let old = previous.clone();
        merge_usage_fields(previous, usage);
        if *previous == old {
            return Ok(Some(UsageChange::Unchanged));
        }
    }
    let revision = UsageRevision::from_terminal(
        kind.into(),
        payload.clone(),
        attempt_id,
        current.as_ref().unwrap_or(usage),
    )?
    .context(invariant("observation_terminal_lost_attempt"))?;
    Ok(Some(UsageChange::MissingAttempt(revision)))
}

macro_rules! bind_day {
    (Sqlite, $query:expr, $day:expr) => {{
        let _: Option<NaiveDate> = $day;
        $query
    }};
    (Postgres, $query:expr, $day:expr) => {
        $query.bind($day.context(invariant("missing_partition_day"))?)
    };
}

macro_rules! usage_change {
    ($name:ident, $backend:ident, $conn:ty, $predicate:literal, $terminal:literal, $finished_at:literal, $scope:literal) => {
        async fn $name(
            tx: &mut $conn,
            day: Option<NaiveDate>,
            run_id: &str,
            attempt_id: &str,
            usage: &ConfirmedUsage,
            pending: &[ObservationEvent],
        ) -> anyhow::Result<UsageChange> {
            let row = bind_day!($backend, sqlx::query(concat!(
                "SELECT model_turn_id,status,status_code,error_code,",
                $finished_at,
                ",duration_ms,first_token_ms,",
                "last_event_sequence,usage_recorded,input_tokens,output_tokens,cache_read_tokens,cache_write_tokens,",
                "reasoning_tokens,image_count,input_characters,audio_duration_ms FROM target_attempt_observations WHERE ",
                $predicate
            ))
            .bind(attempt_id)
            .bind(run_id), day)
            .fetch_optional(&mut *tx)
            .await?;
            let Some(row) = row else {
                use futures::TryStreamExt;
                for event in pending.iter().rev() {
                    if let Some(change) = missing_attempt_revision(&event.kind, &event.payload, attempt_id, usage)? {
                        return Ok(change);
                    }
                }
                let mut rows = bind_day!($backend, sqlx::query_as::<_,(String,Vec<u8>)>(concat!(
                    "SELECT kind,attrs FROM observation_events WHERE run_id=$1 ", $scope, " AND kind IN ('target_attempt_finished','model_turn_finished') AND attrs IS NOT NULL ORDER BY sequence DESC"
                )).bind(run_id),day).fetch(&mut *tx);
                while let Some((kind, bytes)) = rows.try_next().await? {
                    let payload = serde_json::from_slice(&crate::storage_codec::decode(&bytes).context(invariant("codec_error"))?)?;
                    if let Some(change) = missing_attempt_revision(&kind, &payload, attempt_id, usage)? {
                        return Ok(change);
                    }
                }
                anyhow::bail!(MISSING_ATTEMPT_AND_TERMINAL);
            };
            let previous = ConfirmedUsage {
                input_tokens: row.try_get("input_tokens")?,
                output_tokens: row.try_get("output_tokens")?,
                cache_read_tokens: row.try_get("cache_read_tokens")?,
                cache_write_tokens: row.try_get("cache_write_tokens")?,
                reasoning_tokens: row.try_get("reasoning_tokens")?,
                image_count: row.try_get("image_count")?,
                input_characters: row.try_get("input_characters")?,
                audio_duration_ms: row.try_get("audio_duration_ms")?,
                coverage: None,
            };
            let mut merged = previous.clone();
            merge_usage_fields(&mut merged, usage);
            if row.try_get::<bool, _>("usage_recorded")? && merged == previous {
                return Ok(UsageChange::Unchanged);
            }
            let Some(finished_at) = row.try_get::<Option<i64>, _>("finished_at")? else {
                return Ok(UsageChange::Early);
            };
            let sequence = row.try_get::<i64, _>("last_event_sequence")?;
            let terminal = match pending.binary_search_by_key(&sequence, |e| e.sequence) {
                Ok(i) => Some((pending[i].kind.clone(), pending[i].payload.clone())),
                Err(_) => {
                    let stored: Option<(String, Vec<u8>)> = bind_day!($backend,sqlx::query_as($terminal)
                        .bind(sequence)
                        .bind(run_id),day)
                        .fetch_optional(&mut *tx)
                        .await?;
                    match stored {
                        Some((kind, bytes)) => {
                            let attrs = serde_json::from_slice(&crate::storage_codec::decode(&bytes).context(invariant("codec_error"))?)?;
                            Some((kind, attrs))
                        }
                        None => None,
                    }
                }
            };
            if let Some((kind, attrs)) = terminal
                && let Some(revision) = UsageRevision::from_terminal(kind, attrs, attempt_id, &merged)?
            {
                return Ok(UsageChange::Revised(revision));
            }
            // 缺口收尾或旧投影的游标可能指向 Run 事件。仅从已结算尝试恢复已知字段，
            // 不扫描整段历史，也不把其他尝试的结束事实当作当前尝试。

            Ok(UsageChange::Revised(UsageRevision {
                kind: "target_attempt_finished".into(),
                payload: serde_json::json!({
                    "model_turn_id": row.try_get::<String, _>("model_turn_id")?,
                    "attempt_id": attempt_id,
                    "status": row.try_get::<String, _>("status")?,
                    "status_code": row.try_get::<Option<i64>, _>("status_code")?,
                    "error_code": row.try_get::<Option<String>, _>("error_code")?,
                    "duration_ms": row.try_get::<Option<i64>, _>("duration_ms")?,
                    "first_token_ms": row.try_get::<Option<i64>, _>("first_token_ms")?,
                    "finished_at": finished_at,
                    "usage": merged,
                }),
            }))
        }
    };
}

usage_change!(
    usage_change_sqlite,
    Sqlite,
    sqlx::SqliteConnection<'_>,
    "id=? AND run_id=?",
    "SELECT kind,attrs FROM observation_events WHERE sequence=? AND run_id=? AND kind IN ('target_attempt_finished','model_turn_finished')",
    "finished_at",
    ""
);
usage_change!(
    usage_change_postgres,
    Postgres,
    sqlx::PgConnection<'_>,
    "id=$1 AND run_id=$2 AND partition_day=$3 FOR UPDATE",
    "SELECT kind,attrs FROM observation_events WHERE sequence=$1 AND run_id=$2 AND partition_day=$3 AND kind IN ('target_attempt_finished','model_turn_finished')",
    "(extract(epoch from finished_at)*1000)::bigint AS finished_at",
    "AND partition_day=$2"
);
async fn set_run_sequence(
    tx: &mut sqlx::PgConnection<'_>,
    day: NaiveDate,
    rid: &str,
    seq: i64,
) -> anyhow::Result<()> {
    sqlx::query("UPDATE inference_run_observations SET last_event_sequence=$1 WHERE id=$2 AND partition_day=$3")
        .bind(seq)
        .bind(rid).bind(day)
        .execute(tx)
        .await?;
    Ok(())
}
macro_rules! event_sequence {
    (next_sqlite,$tx:expr,$day:expr,$iid:expr,$rid:expr,$at:expr,$kind:expr) => {
        next_sqlite($tx).await?
    };
    (next_postgres,$tx:expr,$day:expr,$iid:expr,$rid:expr,$at:expr,$kind:expr) => {
        append_header(
            $tx,
            $day.context(invariant("missing_partition_day"))?,
            $iid,
            $rid,
            $at,
            $kind,
        )
        .await?
    };
}

/// 把较新的用量修订并入累计值：已知字段覆盖旧值，未知字段保留旧值。
pub(super) fn coalesce_usage(into: &mut Option<ConfirmedUsage>, newer: &ConfirmedUsage) {
    match into {
        Some(current) => merge_usage_fields(current, newer),
        None => *into = Some(newer.clone()),
    }
}

fn merge_usage_fields(current: &mut ConfirmedUsage, newer: &ConfirmedUsage) {
    current.input_tokens = newer.input_tokens.or(current.input_tokens);
    current.output_tokens = newer.output_tokens.or(current.output_tokens);
    current.cache_read_tokens = newer.cache_read_tokens.or(current.cache_read_tokens);
    current.cache_write_tokens = newer.cache_write_tokens.or(current.cache_write_tokens);
    current.reasoning_tokens = newer.reasoning_tokens.or(current.reasoning_tokens);
    current.image_count = newer.image_count.or(current.image_count);
    current.input_characters = newer.input_characters.or(current.input_characters);
    current.audio_duration_ms = newer.audio_duration_ms.or(current.audio_duration_ms);
    if newer.coverage.is_some() {
        current.coverage = newer.coverage.clone();
    }
}

// 首个尝试直接继承同一轮次的归属。独立或跨轮次到达的尝试仍查询其所属轮次，
// 不能把当前 Run 的项目当成另一轮次的初始快照。
macro_rules! insert_start {
    ($name:ident, $db:ty, $postgres:literal) => {
        async fn $name(
            tx: &mut sqlx::ConnectionHandle<'_, $db>,
            day: Option<NaiveDate>,
            iid: &str,
            rid: &str,
            turn: Option<(&RunEvent, i64, i64)>,
            attempt: Option<(&RunEvent, i64, i64)>,
        ) -> anyhow::Result<()> {
            let mut sql = sqlx::QueryBuilder::<$db>::new("");
            let paired = turn.is_some() && attempt.is_some();
            if let Some((event, at, seq)) = turn {
                let RunEvent::ModelTurnStarted {
                    model_turn_id, route_id, model_display_name, route_purpose,
                    estimated_input_tokens, ..
                } = event else { anyhow::bail!(invariant("expected_turn_start")) };
                if paired && $postgres {
                    sql.push("WITH created AS (");
                }
                sql.push("INSERT INTO model_turn_observations (id,run_id,interaction_id,route_id,model_display_name,route_purpose,api_key_id,api_key_name,project_id,project_name,status,started_at,last_event_sequence,estimated_input_tokens");
                if $postgres { sql.push(",partition_day"); }
                sql.push(") SELECT ")
                    .push_bind(model_turn_id).push(",").push_bind(rid).push(",id,")
                    .push_bind(route_id).push(",").push_bind(model_display_name).push(",")
                    .push_bind(route_purpose.map(crate::types::RoutePurpose::as_str))
                    .push(",api_key_id,api_key_name,project_id,project_name,'running',");
                if $postgres { sql.push("to_timestamp(").push_bind(at).push("::bigint/1000.0)"); } else { sql.push_bind(at); }
                sql.push(",").push_bind(seq).push(",").push_bind(*estimated_input_tokens);
                if $postgres { sql.push(",partition_day"); }
                sql.push(" FROM interaction_observations WHERE id=").push_bind(iid);
                if $postgres { sql.push(" AND partition_day=").push_bind(day); }
                if paired {
                    sql.push(if $postgres {
                        " RETURNING partition_day,id,run_id,interaction_id,project_id), attempted AS ("
                    } else { "; " });
                }
            }
            if let Some((event, at, seq)) = attempt {
                let RunEvent::TargetAttemptStarted {
                    model_turn_id, attempt_id, target_id, backend_kind, provider_id, provider_name,
                    worker_id, worker_name, engine_id, upstream_model, protocol, route_purpose,
                    cost_basis, ..
                } = event else { anyhow::bail!(invariant("expected_attempt_start")) };
                sql.push(if $postgres { "INSERT INTO " } else { "INSERT OR IGNORE INTO " })
                    .push("target_attempt_observations (id,model_turn_id,run_id,interaction_id,project_id,target_id,backend_kind,provider_id,provider_name,worker_id,worker_name,engine_id,upstream_model,protocol,route_purpose,cost_basis,status,started_at,last_event_sequence");
                if $postgres { sql.push(",partition_day"); }
                sql.push(") SELECT ")
                    .push_bind(attempt_id);
                if paired {
                    sql.push(",id,run_id,interaction_id,project_id,");
                } else {
                    sql.push(",").push_bind(model_turn_id).push(",").push_bind(rid).push(",").push_bind(iid)
                        .push(",COALESCE((SELECT project_id FROM model_turn_observations WHERE id=")
                        .push_bind(model_turn_id);
                    if $postgres { sql.push(" AND partition_day=").push_bind(day); }
                    sql.push("),(SELECT project_id FROM interaction_observations WHERE id=").push_bind(iid);
                    if $postgres { sql.push(" AND partition_day=").push_bind(day); }
                    sql.push(")),");
                }
                sql.push_bind(target_id).push(",").push_bind(backend_kind.as_str()).push(",")
                    .push_bind(provider_id).push(",").push_bind(provider_name).push(",")
                    .push_bind(worker_id).push(",").push_bind(worker_name).push(",")
                    .push_bind(engine_id).push(",").push_bind(upstream_model).push(",").push_bind(protocol)
                    .push(",").push_bind(route_purpose.map(crate::types::RoutePurpose::as_str))
                    .push(",").push_bind(cost_basis_column(*cost_basis)).push(",'running',");
                if $postgres { sql.push("to_timestamp(").push_bind(at).push("::bigint/1000.0)"); } else { sql.push_bind(at); }
                sql.push(",").push_bind(seq);
                if $postgres {
                    if paired {
                        sql.push(",partition_day");
                    } else {
                        sql.push(",").push_bind(day);
                    }
                    sql.push(if paired {
                        " FROM created ON CONFLICT (partition_day,id) DO NOTHING) SELECT 1 FROM created"
                    } else { " ON CONFLICT (partition_day,id) DO NOTHING" });
                } else if paired {
                    // SQLite 逐句执行，changes() 只计前一条直接插入的行（不计触发器）。
                    sql.push(" FROM model_turn_observations WHERE changes()>0 AND id=").push_bind(model_turn_id);
                }
            }
            let inserted = sql.build().execute(&mut *tx).await?;
            if turn.is_some() && inserted.rows_affected() == 0 {
                return Err(sqlx::Error::RowNotFound.into());
            }
            if $postgres && let Some((RunEvent::ModelTurnStarted { model_turn_id, .. }, _, _)) = turn {
                sqlx::query("INSERT INTO stats_rollup_outbox(source_kind,source_id,bucket_start,payload)
                    SELECT 2,t.id,date_bin('15 minutes',t.started_at,timestamptz 'epoch'),
                        jsonb_build_object('charged_at',t.started_at,'route_id',t.route_id,'model_display_name',t.model_display_name,
                            'api_key_id',CASE WHEN i.cli_user_id IS NULL THEN t.api_key_id END,'api_key_name',t.api_key_name,
                            'project_id',CASE WHEN i.cli_user_id IS NULL THEN t.project_id END,'project_name',t.project_name,
                            'owner_user_id',i.api_key_owner_user_id)
                    FROM model_turn_observations t JOIN interaction_observations i
                      ON (i.partition_day,i.id)=(t.partition_day,t.interaction_id)
                    WHERE t.id=$1 AND t.partition_day=$2")
                    .bind(model_turn_id).bind(day).execute(&mut *tx).await?;
            }
            Ok(())
        }
    };
}
insert_start!(insert_start_sqlite, sqlx::Sqlite, false);
insert_start!(insert_start_postgres, sqlx::Postgres, true);

async fn finish_model_turn_sqlite(
    tx: &mut sqlx::SqliteConnection<'_>,
    model_turn_id: &str,
    status: &str,
    now: i64,
    seq: i64,
) -> anyhow::Result<()> {
    sqlx::query("UPDATE model_turn_observations SET status=?,finished_at=?,last_event_sequence=? WHERE id=?")
        .bind(status).bind(now).bind(seq).bind(model_turn_id).execute(&mut *tx).await?;
    Ok(())
}

// 获取 UPDATE 已经逐字段合并的用量，不在结算写事务外再读一次 attempt。
// 独立终态与合并终态使用同一份 RETURNING 快照。
type StoredUsage = (
    bool,
    Option<chrono::NaiveDate>,
    Option<i64>,
    Option<i64>,
    Option<i64>,
    Option<i64>,
    Option<i64>,
    Option<i64>,
    Option<i64>,
    Option<i64>,
);

macro_rules! rollover {
    (Sqlite,$tx:expr,$id:expr,$state:expr) => {
        if $state == Some("charged") {
            spend::sqlite($tx, $id, chrono::Utc::now().timestamp()).await?;
        }
    };
    (Postgres,$tx:expr,$id:expr,$state:expr) => {};
}
macro_rules! settlement_day {
    (Sqlite) => {
        "NULL"
    };
    (Postgres) => {
        "partition_day"
    };
}
macro_rules! settle_attempt {
    (Sqlite,$tx:expr,$id:expr,$amounts:expr,$row:expr) => {};
    (Postgres,$tx:expr,$id:expr,$amounts:expr,$row:expr) => {
        if super::writer::DISPLAY_ONLY.try_with(|_| ()).is_err()
            && let Some(amounts) = $amounts
            && let Some((_, Some(day), ..)) = $row.as_ref()
        {
            spend::postgres($tx, $id, *day, amounts).await?;
        }
    };
}
macro_rules! finish_attempt {
    ($name:ident,$backend:ident,$conn:ty,$all:literal,$cost:literal,$tokens:literal,$plain:literal) => {
        async fn $name(tx: &mut $conn,day:Option<NaiveDate>,event:&RunEvent,seq:i64,now:i64)->anyhow::Result<Option<ConfirmedUsage>> {
        let RunEvent::TargetAttemptFinished {
            attempt_id,
            status,
            status_code,
            error_code,
            error,
            duration_ms,
            first_token_ms,
            usage,
            amounts,
            ..
        } = event else { anyhow::bail!(invariant("expected_terminal_attempt")) };
            let usage=usage.as_ref();
            macro_rules! returning {
                ($update:literal) => {concat!($update," RETURNING usage_recorded,",settlement_day!($backend),",input_tokens,output_tokens,cache_read_tokens,cache_write_tokens,reasoning_tokens,image_count,input_characters,audio_duration_ms")};
            }
            let sql=match (amounts.is_some(),usage.is_some()) {
                (true,true)=>returning!($all), (true,false)=>returning!($cost),
                (false,true)=>returning!($tokens), (false,false)=>returning!($plain),
            };
            let mut query = sqlx::query_as::<_,StoredUsage>(sqlx::AssertSqlSafe(sql))
                .bind(status)
                .bind(status_code.map(i64::from))
                .bind(error_code)
                .bind(error.as_ref().and_then(|error| error.source.as_deref()))
                .bind(error.as_ref().and_then(|error| error.message.as_deref()))
                .bind(
                    error
                        .as_ref()
                        .and_then(|error| error.upstream_code.as_deref()),
                )
                .bind(now)
                .bind(duration_ms)
                .bind(first_token_ms);
            if let Some(amounts) = amounts {
                let (cost_basis, cost_usd, cost_custom, billing_state, billing_usd, billing_custom) =
                    attempt_amount_columns(amounts);
                rollover!($backend,&mut *tx,attempt_id,billing_state);
                query = query
                    .bind(cost_basis)
                    .bind(cost_usd)
                    .bind(cost_custom)
                    .bind(billing_state)
                    .bind(billing_usd)
                    .bind(billing_custom);
            }
            if let Some(usage) = usage {
                query = query
                    .bind(usage.input_tokens)
                    .bind(usage.output_tokens)
                    .bind(usage.cache_read_tokens)
                    .bind(usage.cache_write_tokens)
                    .bind(usage.reasoning_tokens)
                    .bind(usage.image_count)
                    .bind(usage.input_characters)
                    .bind(usage.audio_duration_ms);
            }

            let row=bind_day!($backend,query.bind(seq).bind(attempt_id),day).fetch_optional(&mut *tx).await?;
            settle_attempt!($backend,&mut *tx,attempt_id,amounts,row);
            if row.as_ref().is_some_and(|row| row.0) && let Some(sink) = super::attempt_usage::sink() {
                Box::pin(super::AttemptUsageTx::$backend(tx).deliver(sink.as_ref(), attempt_id, seq, now)).await?;
            }
            Ok(row.and_then(|(recorded,_,input_tokens,output_tokens,cache_read_tokens,cache_write_tokens,reasoning_tokens,image_count,input_characters,audio_duration_ms)| recorded.then(|| ConfirmedUsage {
                input_tokens,output_tokens,cache_read_tokens,cache_write_tokens,reasoning_tokens,image_count,input_characters,audio_duration_ms,coverage:usage.and_then(|v|v.coverage.clone()),
            })))
        }
    };
}
finish_attempt!(
    finish_attempt_sqlite,
    Sqlite,
    sqlx::SqliteConnection<'_>,
    "UPDATE target_attempt_observations SET status=?,status_code=?,error_code=?,error_source=?,error_message=?,upstream_error_code=?,finished_at=?,duration_ms=?,first_token_ms=?,cost_basis=?,cost_usd_nanos=?,cost_custom_nanos=?,billing_state=?,billing_usd_nanos=?,billing_custom_nanos=?,input_tokens=COALESCE(?,input_tokens),output_tokens=COALESCE(?,output_tokens),cache_read_tokens=COALESCE(?,cache_read_tokens),cache_write_tokens=COALESCE(?,cache_write_tokens),reasoning_tokens=COALESCE(?,reasoning_tokens),image_count=COALESCE(?,image_count),input_characters=COALESCE(?,input_characters),audio_duration_ms=COALESCE(?,audio_duration_ms),usage_recorded=1,last_event_sequence=? WHERE id=?",
    "UPDATE target_attempt_observations SET status=?,status_code=?,error_code=?,error_source=?,error_message=?,upstream_error_code=?,finished_at=?,duration_ms=?,first_token_ms=?,cost_basis=?,cost_usd_nanos=?,cost_custom_nanos=?,billing_state=?,billing_usd_nanos=?,billing_custom_nanos=?,last_event_sequence=? WHERE id=?",
    "UPDATE target_attempt_observations SET status=?,status_code=?,error_code=?,error_source=?,error_message=?,upstream_error_code=?,finished_at=?,duration_ms=?,first_token_ms=?,input_tokens=COALESCE(?,input_tokens),output_tokens=COALESCE(?,output_tokens),cache_read_tokens=COALESCE(?,cache_read_tokens),cache_write_tokens=COALESCE(?,cache_write_tokens),reasoning_tokens=COALESCE(?,reasoning_tokens),image_count=COALESCE(?,image_count),input_characters=COALESCE(?,input_characters),audio_duration_ms=COALESCE(?,audio_duration_ms),usage_recorded=1,last_event_sequence=? WHERE id=?",
    "UPDATE target_attempt_observations SET status=?,status_code=?,error_code=?,error_source=?,error_message=?,upstream_error_code=?,finished_at=?,duration_ms=?,first_token_ms=?,last_event_sequence=? WHERE id=?"
);
finish_attempt!(
    finish_attempt_postgres,
    Postgres,
    sqlx::PgConnection<'_>,
    "UPDATE target_attempt_observations SET status=$1,status_code=$2,error_code=$3,error_source=$4,error_message=$5,upstream_error_code=$6,finished_at=to_timestamp($7::bigint/1000.0),duration_ms=$8,first_token_ms=$9,cost_basis=$10,cost_usd_nanos=$11,cost_custom_nanos=$12,billing_state=$13,billing_usd_nanos=$14,billing_custom_nanos=$15,input_tokens=COALESCE($16,input_tokens),output_tokens=COALESCE($17,output_tokens),cache_read_tokens=COALESCE($18,cache_read_tokens),cache_write_tokens=COALESCE($19,cache_write_tokens),reasoning_tokens=COALESCE($20,reasoning_tokens),image_count=COALESCE($21,image_count),input_characters=COALESCE($22,input_characters),audio_duration_ms=COALESCE($23,audio_duration_ms),usage_recorded=TRUE,last_event_sequence=$24 WHERE id=$25 AND partition_day=$26",
    "UPDATE target_attempt_observations SET status=$1,status_code=$2,error_code=$3,error_source=$4,error_message=$5,upstream_error_code=$6,finished_at=to_timestamp($7::bigint/1000.0),duration_ms=$8,first_token_ms=$9,cost_basis=$10,cost_usd_nanos=$11,cost_custom_nanos=$12,billing_state=$13,billing_usd_nanos=$14,billing_custom_nanos=$15,last_event_sequence=$16 WHERE id=$17 AND partition_day=$18",
    "UPDATE target_attempt_observations SET status=$1,status_code=$2,error_code=$3,error_source=$4,error_message=$5,upstream_error_code=$6,finished_at=to_timestamp($7::bigint/1000.0),duration_ms=$8,first_token_ms=$9,input_tokens=COALESCE($10,input_tokens),output_tokens=COALESCE($11,output_tokens),cache_read_tokens=COALESCE($12,cache_read_tokens),cache_write_tokens=COALESCE($13,cache_write_tokens),reasoning_tokens=COALESCE($14,reasoning_tokens),image_count=COALESCE($15,image_count),input_characters=COALESCE($16,input_characters),audio_duration_ms=COALESCE($17,audio_duration_ms),usage_recorded=TRUE,last_event_sequence=$18 WHERE id=$19 AND partition_day=$20",
    "UPDATE target_attempt_observations SET status=$1,status_code=$2,error_code=$3,error_source=$4,error_message=$5,upstream_error_code=$6,finished_at=to_timestamp($7::bigint/1000.0),duration_ms=$8,first_token_ms=$9,last_event_sequence=$10 WHERE id=$11 AND partition_day=$12"
);

async fn gap_sqlite(
    tx: &mut sqlx::SqliteConnection<'_>,
    _day: Option<NaiveDate>,
    interaction_id: &str,
) -> anyhow::Result<()> {
    sqlx::query("UPDATE interaction_observations SET observation_gap=TRUE WHERE id=$1 AND NOT observation_gap")
        .bind(interaction_id).execute(&mut *tx).await?;
    crate::recovery::refresh_sqlite(tx, interaction_id).await?;
    Ok(())
}

async fn gap_postgres(
    tx: &mut sqlx::PgConnection<'_>,
    day: Option<NaiveDate>,
    interaction_id: &str,
) -> anyhow::Result<()> {
    sqlx::query("UPDATE interaction_observations SET observation_gap=TRUE WHERE id=$1 AND partition_day=$2 AND NOT observation_gap")
        .bind(interaction_id)
        .bind(day.context(invariant("missing_partition_day"))?)
        .persistent(false)
        .execute(tx).await?;
    Ok(())
}

async fn apply_sqlite(
    tx: &mut sqlx::SqliteConnection<'_>,
    day: Option<NaiveDate>,
    iid: &str,
    rid: &str,
    e: &RunEvent,
    seq: i64,
    now: i64,
) -> anyhow::Result<Option<ConfirmedUsage>> {
    match e {
        RunEvent::RequestFailed { error } => {
            sqlx::query("UPDATE inference_run_observations SET failure_json=? WHERE id=?")
                .bind(serde_json::to_string(error)?)
                .bind(rid)
                .execute(&mut *tx)
                .await?;
        }
        RunEvent::ModelTurnStarted {
            retention_detached, ..
        } => {
            insert_start_sqlite(tx, day, iid, rid, Some((e, now, seq)), None).await?;
            if !retention_detached {
                sqlx::query("UPDATE inference_run_observations SET background_active=background_active+1 WHERE id=?").bind(rid).execute(&mut *tx).await?;
            }
        }
        RunEvent::ModelTurnFinished {
            retention_detached,
            model_turn_id,
            status,
        } => {
            finish_model_turn_sqlite(tx, model_turn_id, status, now, seq).await?;
            if !retention_detached {
                sqlx::query("UPDATE inference_run_observations SET background_active=MAX(background_active-1,0) WHERE id=?").bind(rid).execute(&mut *tx).await?;
            }
        }
        RunEvent::TargetAttemptStarted { .. } => {
            insert_start_sqlite(tx, day, iid, rid, None, Some((e, now, seq))).await?;
        }
        RunEvent::TargetAttemptFinished { .. } => {
            return finish_attempt_sqlite(tx, day, e, seq, now).await;
        }
        RunEvent::PlatformToolStarted { .. } => {
            sqlx::query("UPDATE inference_run_observations SET background_active=background_active+1 WHERE id=?").bind(rid).execute(&mut *tx).await?;
        }
        RunEvent::PlatformToolFinished { .. } => {
            sqlx::query("UPDATE inference_run_observations SET background_active=MAX(background_active-1,0) WHERE id=?").bind(rid).execute(&mut *tx).await?;
        }
        RunEvent::ClientToolHandoff { .. } => {
            sqlx::query("UPDATE inference_run_observations SET status='waiting_client' WHERE id=?")
                .bind(rid)
                .execute(&mut *tx)
                .await?;
        }
        RunEvent::ObservationGap { .. } => gap_sqlite(tx, day, iid).await?,
        _ => {}
    }
    Ok(None)
}

async fn apply_postgres(
    tx: &mut sqlx::PgConnection<'_>,
    day: Option<NaiveDate>,
    iid: &str,
    rid: &str,
    e: &RunEvent,
    seq: i64,
    now: i64,
) -> anyhow::Result<Option<ConfirmedUsage>> {
    match e {
        RunEvent::RequestFailed { error } => {
            sqlx::query("UPDATE inference_run_observations SET failure_json=$1 WHERE id=$2 AND partition_day=$3")
                .bind(sqlx::types::Json(error))
                .bind(rid).bind(day)
                .execute(&mut *tx)
                .await?;
        }
        RunEvent::ModelTurnStarted {
            retention_detached, ..
        } => {
            insert_start_postgres(tx, day, iid, rid, Some((e, now, seq)), None).await?;
            if !retention_detached {
                sqlx::query("UPDATE inference_run_observations SET background_active=background_active+1 WHERE id=$1 AND partition_day=$2").bind(rid).bind(day).execute(&mut *tx).await?;
            }
        }
        RunEvent::ModelTurnFinished {
            retention_detached,
            model_turn_id,
            status,
        } => {
            sqlx::query("UPDATE model_turn_observations SET status=$1,finished_at=$2,last_event_sequence=$3 WHERE id=$4 AND partition_day=$5").bind(status).bind(pg_time(now)?).bind(seq).bind(model_turn_id).bind(day).execute(&mut *tx).await?;
            if !retention_detached {
                sqlx::query("UPDATE inference_run_observations SET background_active=GREATEST(background_active-1,0) WHERE id=$1 AND partition_day=$2").bind(rid).bind(day).execute(&mut *tx).await?;
            }
        }
        RunEvent::TargetAttemptStarted { .. } => {
            insert_start_postgres(tx, day, iid, rid, None, Some((e, now, seq))).await?;
        }
        RunEvent::TargetAttemptFinished { .. } => {
            return finish_attempt_postgres(tx, day, e, seq, now).await;
        }
        RunEvent::PlatformToolStarted { .. } => {
            sqlx::query("UPDATE inference_run_observations SET background_active=background_active+1 WHERE id=$1 AND partition_day=$2").bind(rid).bind(day).execute(&mut *tx).await?;
        }
        RunEvent::PlatformToolFinished { .. } => {
            sqlx::query("UPDATE inference_run_observations SET background_active=GREATEST(background_active-1,0) WHERE id=$1 AND partition_day=$2").bind(rid).bind(day).execute(&mut *tx).await?;
        }
        RunEvent::ClientToolHandoff { .. } => {
            sqlx::query(
                "UPDATE inference_run_observations SET status='waiting_client' WHERE id=$1 AND partition_day=$2",
            )
            .bind(rid).bind(day)
            .execute(&mut *tx)
            .await?;
        }
        RunEvent::ObservationGap { .. } => gap_postgres(tx, day, iid).await?,
        _ => {}
    }
    Ok(None)
}

// 仅更新已知字段与游标，不重写成本和计费；事务内已通过尝试主键确认归属并锁定。
async fn usage_sqlite(
    tx: &mut sqlx::SqliteConnection<'_>,
    _day: Option<NaiveDate>,
    aid: &str,
    u: &ConfirmedUsage,
    seq: i64,
) -> anyhow::Result<()> {
    let updated = sqlx::query("UPDATE target_attempt_observations SET input_tokens=COALESCE(?,input_tokens),output_tokens=COALESCE(?,output_tokens),cache_read_tokens=COALESCE(?,cache_read_tokens),cache_write_tokens=COALESCE(?,cache_write_tokens),reasoning_tokens=COALESCE(?,reasoning_tokens),image_count=COALESCE(?,image_count),input_characters=COALESCE(?,input_characters),audio_duration_ms=COALESCE(?,audio_duration_ms),usage_recorded=1,last_event_sequence=? WHERE id=?").bind(u.input_tokens).bind(u.output_tokens).bind(u.cache_read_tokens).bind(u.cache_write_tokens).bind(u.reasoning_tokens).bind(u.image_count).bind(u.input_characters).bind(u.audio_duration_ms).bind(seq).bind(aid).execute(&mut *tx).await?.rows_affected();
    anyhow::ensure!(updated == 1, invariant("usage_projection_missing_attempt"));
    Ok(())
}
async fn usage_postgres(
    tx: &mut sqlx::PgConnection<'_>,
    day: Option<NaiveDate>,
    aid: &str,
    u: &ConfirmedUsage,
    seq: i64,
) -> anyhow::Result<()> {
    let updated = sqlx::query("UPDATE target_attempt_observations SET input_tokens=COALESCE($1,input_tokens),output_tokens=COALESCE($2,output_tokens),cache_read_tokens=COALESCE($3,cache_read_tokens),cache_write_tokens=COALESCE($4,cache_write_tokens),reasoning_tokens=COALESCE($5,reasoning_tokens),image_count=COALESCE($6,image_count),input_characters=COALESCE($7,input_characters),audio_duration_ms=COALESCE($8,audio_duration_ms),usage_recorded=TRUE,last_event_sequence=$9 WHERE id=$10 AND partition_day=$11").bind(u.input_tokens).bind(u.output_tokens).bind(u.cache_read_tokens).bind(u.cache_write_tokens).bind(u.reasoning_tokens).bind(u.image_count).bind(u.input_characters).bind(u.audio_duration_ms).bind(seq).bind(aid).bind(day).execute(&mut *tx).await?.rows_affected();
    anyhow::ensure!(updated == 1, invariant("usage_projection_missing_attempt"));
    Ok(())
}
fn resolved_evidence(
    events: &[(i64, String, Option<String>, bool)],
) -> std::collections::HashSet<&str> {
    super::grouping::resolved_client_tool_runs(events.iter().map(
        |(sequence, run_id, tool_id, is_handoff)| super::grouping::ClientToolEvidence {
            sequence: *sequence,
            run_id,
            tool_id: tool_id.as_deref(),
            is_handoff: *is_handoff,
        },
    ))
}

async fn client_tool_evidence_sqlite(
    tx: &mut sqlx::SqliteConnection<'_>,
    iid: &str,
) -> anyhow::Result<Vec<(i64, String, Option<String>, bool)>> {
    Ok(sqlx::query_as("SELECT e.sequence,e.run_id,COALESCE(tr.tool_id,e.tool_id),e.kind='client_tool_handoff' FROM observation_events e LEFT JOIN observation_event_contents tr ON tr.sequence=e.sequence AND tr.tool_id IS NOT NULL WHERE e.interaction_id=? AND e.run_id IS NOT NULL AND e.kind IN ('client_tool_handoff','client_tool_result') ORDER BY e.sequence,tr.ordinal")
        .bind(iid).fetch_all(&mut *tx).await?)
}

/// 活动时间只聚合 Run 行上真实请求事件写入的 last_active_at；断连判定、闲置超时、
/// 重启恢复、残留收口等终态收尾只重算状态与序列，不得推进窗口归属时间。
async fn recompute_status_sqlite(
    tx: &mut sqlx::SqliteConnection<'_>,
    iid: &str,
    seq: i64,
) -> anyhow::Result<()> {
    refresh_interaction_sqlite(tx, iid, seq, None).await
}

/// Run 更新后的活动状态足以证明 Interaction 仍在运行时，避免扫描同一交互全部 Run。
pub(super) async fn project_touched_sqlite(
    tx: &mut sqlx::SqliteConnection<'_>,
    interaction_id: &str,
    seq: i64,
    input_sequence: Option<i64>,
    updated: Option<(String, i64, i64)>,
    defer_projection: bool,
) -> anyhow::Result<()> {
    if let Some((status, background_active, run_last_active_at)) = updated
        && (status == "running" || background_active > 0)
    {
        if defer_projection && let Some(slot) = current_sqlite_batch() {
            slot.activity.lock().record(
                None,
                interaction_id,
                run_last_active_at,
                seq,
                Some("running"),
                input_sequence,
            );
            return Ok(());
        }
        sqlx::query(
            "UPDATE interaction_observations SET status='running',last_active_at=MAX(last_active_at,?),last_event_sequence=?,input_sequence=COALESCE(?,input_sequence) WHERE id=?",
        )
        .bind(run_last_active_at)
        .bind(seq)
        .bind(input_sequence)
        .bind(interaction_id)
        .execute(&mut *tx)
        .await?;
    } else {
        refresh_interaction_sqlite(tx, interaction_id, seq, input_sequence).await?;
    }
    Ok(())
}

pub(super) async fn project_touched_postgres(
    tx: &mut sqlx::PgConnection<'_>,
    day: NaiveDate,
    interaction_id: &str,
    seq: i64,
    input_sequence: Option<i64>,
    updated: Option<(String, i64, i64)>,
    defer_projection: bool,
) -> anyhow::Result<()> {
    if let Some((status, background_active, run_last_active_at)) = updated
        && (status == "running" || background_active > 0)
    {
        if defer_projection && let Some(slot) = current_postgres_batch() {
            slot.activity.lock().record(
                Some(day),
                interaction_id,
                run_last_active_at,
                seq,
                Some("running"),
                input_sequence,
            );
            return Ok(());
        }
        sqlx::query(
            "UPDATE interaction_observations SET status='running',last_active_at=GREATEST(last_active_at,$1),last_event_sequence=$2,input_sequence=COALESCE($3,input_sequence) WHERE id=$4 AND partition_day=$5",
        )
        .bind(pg_time(run_last_active_at)?)
        .bind(seq)
        .bind(input_sequence)
        .bind(interaction_id).bind(day)
        .execute(&mut *tx)
        .await?;
    } else {
        refresh_interaction_postgres(tx, interaction_id, seq, input_sequence, Some(day)).await?;
    }
    Ok(())
}

/// 重算 Interaction 状态、活动时间与末事件序号，并可在同一条 UPDATE 里登记输入事件序号，
/// 使一个事务对 Interaction 行只写一次。
async fn refresh_interaction_sqlite(
    tx: &mut sqlx::SqliteConnection<'_>,
    iid: &str,
    seq: i64,
    input_sequence: Option<i64>,
) -> anyhow::Result<()> {
    let runs: Vec<(String, String, bool, bool, i64)> = sqlx::query_as("SELECT r.id,r.status,r.background_active>0,NOT EXISTS(SELECT 1 FROM inference_run_observations c WHERE c.parent_run_id=r.id AND c.interaction_id=r.interaction_id),r.last_active_at FROM inference_run_observations r WHERE r.interaction_id=?")
        .bind(iid).fetch_all(&mut *tx).await?;
    let status = if runs
        .iter()
        .any(|(_, status, background, _, _)| *background || status == "running")
    {
        "running"
    } else {
        let evidence = if runs
            .iter()
            .any(|(_, status, _, leaf, _)| status == "waiting_client" && *leaf)
        {
            client_tool_evidence_sqlite(tx, iid).await?
        } else {
            Vec::new()
        };
        let resolved = resolved_evidence(&evidence);
        super::grouping::rollup_status(runs.iter().map(|(id, status, background, leaf, _)| {
            (
                if *background {
                    "running"
                } else {
                    status.as_str()
                },
                *leaf && !(status == "waiting_client" && resolved.contains(id.as_str())),
            )
        }))
    };
    let activity: Option<i64> = runs.iter().map(|run| run.4).max();
    sqlx::query("UPDATE interaction_observations SET status=?,last_active_at=MAX(last_active_at,COALESCE(?,last_active_at)),last_event_sequence=?,input_sequence=COALESCE(?,input_sequence) WHERE id=?")
        .bind(status).bind(activity).bind(seq).bind(input_sequence).bind(iid).execute(&mut *tx).await?;
    Ok(())
}

#[derive(sqlx::FromRow, Debug, PartialEq)]
struct LineageTool {
    tool_id: Option<String>,
    kind: Option<String>,
    is_error: Option<bool>,
    content_id: Option<i64>,
    called: bool,
    sequence: i64,
    format: Option<i16>,
    digest: Option<Vec<u8>>,
    raw_len: Option<i64>,
    principal: String,
    parent_day: Option<chrono::NaiveDate>,
}

// 只缓存分区提示，不缓存授权、存活或事件。槽冲突、回滚、跨库及清理均由真实行复核。
type RunDaySlot = &'static parking_lot::Mutex<Option<chrono::NaiveDate>>;

fn run_day_slot(run: &str) -> RunDaySlot {
    use std::hash::BuildHasher;
    static HASH: std::sync::LazyLock<std::hash::RandomState> =
        std::sync::LazyLock::new(std::hash::RandomState::new);
    static DAYS: [parking_lot::Mutex<Option<chrono::NaiveDate>>; 16384] =
        [const { parking_lot::Mutex::new(None) }; 16384];
    &DAYS[HASH.hash_one(run) as usize % DAYS.len()]
}

fn remember_run_day(slot: RunDaySlot, day: chrono::NaiveDate) {
    *slot.lock() = Some(day);
}

#[derive(sqlx::FromRow)]
struct RunLocation {
    partition_day: chrono::NaiveDate,
    interaction_id: String,
    is_linear_tip: bool,
}

async fn locate_postgres_run(
    conn: &mut sqlx::PgConnection<'_>,
    run: &str,
    known_day: Option<chrono::NaiveDate>,
    today: chrono::NaiveDate,
) -> anyhow::Result<Option<RunLocation>> {
    let hint = known_day.unwrap_or_else(|| run_day_slot(run).lock().unwrap_or(today));
    let probe = |day: chrono::NaiveDate| {
        sqlx::query_as::<_, RunLocation>("SELECT r.partition_day,r.interaction_id,coalesce(i.tool_lineage_tip=r.id,false) AS is_linear_tip
            FROM inference_run_observations r JOIN interaction_observations i ON i.partition_day=$2 AND i.id=r.interaction_id
            WHERE r.id=$1 AND r.partition_day=$2")
            .bind(run).bind(day)
    };
    let hit = probe(hint).fetch_optional(&mut *conn).await?;
    if hit.is_some() || known_day.is_some() {
        return Ok(hit);
    }
    // 冷定位只查 Run 的日期，避免把第二张表的全部日分区一起带入计划。
    let day = sqlx::query_scalar(
        "SELECT partition_day FROM inference_run_observations WHERE id=$1 LIMIT 1",
    )
    .bind(run)
    .fetch_optional(&mut *conn)
    .await?;
    let Some(day) = day else { return Ok(None) };
    probe(day).fetch_optional(conn).await.map_err(Into::into)
}

const LINEAR_TOOL: &str = concat!(
    include_str!("client_tool_anchor.sql"),
    ", requested AS (SELECT $1::text AS interaction_id,unnest($3::text[]) AS tool_id),\n",
    include_str!("client_tool_probes.sql"),
    ", matched AS (SELECT p.*,b.principal FROM probes p CROSS JOIN boundary b)\n",
    include_str!("client_tool_results.sql")
);
const LINEAR_TOOL_BATCH: &str = concat!(
    include_str!("client_tool_anchor.sql"),
    include_str!("client_tool_batch.sql"),
    include_str!("client_tool_results.sql")
);
const ANCESTOR_TOOLS: &str = concat!(
    include_str!("client_tool_lineage.sql"),
    include_str!("client_tool_results.sql")
);

async fn postgres_tool_segment(
    conn: &mut sqlx::PgConnection<'_>,
    run: &str,
    location: &RunLocation,
    principal: Option<&str>,
    tools: &[&str],
) -> anyhow::Result<Vec<LineageTool>> {
    let query = |sql: &'static str| {
        sqlx::query_as::<_, LineageTool>(sql)
            .bind(&location.interaction_id)
            .bind(location.partition_day)
            .bind(tools)
            .bind(run)
            .bind(principal)
    };
    if location.is_linear_tip {
        // 单工具保留点查，避免为一次续接读取整段；批量历史只扫描一次本交互。
        let sql = if tools.len() <= 1 {
            LINEAR_TOOL
        } else {
            LINEAR_TOOL_BATCH
        };
        let rows = query(sql).fetch_all(&mut *conn).await?;
        if !rows.is_empty() {
            return Ok(rows);
        }
        // 定位后可能有其他副本准入了分支；不能把失效的证明当作没有证据。
    }
    Ok(query(ANCESTOR_TOOLS).fetch_all(conn).await?)
}

async fn postgres_tool_lineage(
    conn: &mut sqlx::PgConnection<'_>,
    run: &str,
    interaction: &str,
    tools: &[&str],
    today: chrono::NaiveDate,
) -> anyhow::Result<Vec<LineageTool>> {
    let mut next = Some((run.to_owned(), None));
    let mut seen = std::collections::HashSet::new();
    let mut principal: Option<String> = None;
    let mut latest = std::collections::HashMap::<String, LineageTool>::new();
    while let Some((id, day)) = next.take() {
        if !seen.insert(id.clone()) {
            break;
        }
        let Some(location) = locate_postgres_run(conn, &id, day, today).await? else {
            break;
        };
        if principal.is_none() && location.interaction_id != interaction {
            break;
        }
        let rows = postgres_tool_segment(conn, &id, &location, principal.as_deref(), tools).await?;
        for mut row in rows {
            if row.kind.is_none() {
                principal = Some(row.principal);
                next = row.tool_id.map(|parent| (parent, row.parent_day));
                continue;
            }
            // 跨分区仍按全局 sequence 判新旧，不能假定祖先没有迟到的事件。
            let tool_id = row.tool_id.as_ref().context("missing lineage tool id")?;
            if let Some(old) = latest.get_mut(tool_id) {
                old.called |= row.called;
                if old.sequence >= row.sequence {
                    continue;
                }
                row.called = old.called;
            }
            latest.insert(tool_id.clone(), row);
        }
    }
    Ok(latest.into_values().collect())
}

async fn client_tool_evidence_postgres(
    tx: &mut sqlx::PgConnection<'_>,
    iid: &str,
    day: chrono::NaiveDate,
) -> anyhow::Result<Vec<(i64, String, Option<String>, bool)>> {
    Ok(sqlx::query_as(concat!(
        include_str!("client_tool_active.sql"),
        include_str!("client_tool_probes.sql"),
        include_str!("client_tool_evidence.sql")
    ))
    .bind(iid)
    .bind(day)
    .fetch_all(&mut *tx)
    .await?)
}

async fn recompute_status_postgres(
    tx: &mut sqlx::PgConnection<'_>,
    iid: &str,
    seq: i64,
) -> anyhow::Result<()> {
    refresh_interaction_postgres(tx, iid, seq, None, None).await
}

async fn refresh_interaction_postgres(
    tx: &mut sqlx::PgConnection<'_>,
    iid: &str,
    seq: i64,
    input_sequence: Option<i64>,
    day: Option<NaiveDate>,
) -> anyhow::Result<()> {
    let runs: Vec<(String, String, bool, bool, chrono::DateTime<chrono::Utc>,NaiveDate)> = sqlx::query_as("SELECT r.id,r.status,r.background_active>0,NOT EXISTS(SELECT 1 FROM inference_run_observations c WHERE c.partition_day=r.partition_day AND ($2::date IS NULL OR c.partition_day=$2) AND c.parent_run_id=r.id AND c.interaction_id=r.interaction_id),r.last_active_at,r.partition_day FROM inference_run_observations r WHERE r.interaction_id=$1 AND ($2::date IS NULL OR r.partition_day=$2)")
        .bind(iid).bind(day).fetch_all(&mut *tx).await?;
    let evidence = if let Some(run) = runs
        .iter()
        .find(|(_, status, _, leaf, ..)| status == "waiting_client" && *leaf)
    {
        client_tool_evidence_postgres(tx, iid, run.5).await?
    } else {
        Vec::new()
    };
    let resolved = resolved_evidence(&evidence);
    let status =
        super::grouping::rollup_status(runs.iter().map(|(id, status, background, leaf, ..)| {
            (
                if *background {
                    "running"
                } else {
                    status.as_str()
                },
                *leaf && !(status == "waiting_client" && resolved.contains(id.as_str())),
            )
        }));
    let activity = runs.iter().map(|run| run.4).max();
    sqlx::query("UPDATE interaction_observations SET status=$1,last_active_at=GREATEST(last_active_at,COALESCE($2,last_active_at)),last_event_sequence=GREATEST(last_event_sequence,$3),input_sequence=COALESCE($4,input_sequence) WHERE id=$5 AND ($6::date IS NULL OR partition_day=$6)")
        .bind(status).bind(activity).bind(seq).bind(input_sequence).bind(iid).bind(day).execute(&mut *tx).await?;
    Ok(())
}

/// 客户端交付结算：Run 交付时刻与终态候选、可选的尾源。可单独提交，
/// 也可并入 `finish_run_with_completion` 的收尾事务。
pub struct ClientCompletionWrite<'a> {
    pub delivered_at: i64,
    pub waiting_client: bool,
    pub tail: Option<TailSource<'a>>,
}

/// 交付结算的事务内语句（不含 Interaction 状态重算与事件行）。
/// 返回 `(状态, 记录时刻)`；Run 已结算过交付时返回 `None`，尾源仍照常写入。
async fn apply_client_completion_sqlite(
    tx: &mut sqlx::SqliteConnection<'_>,
    run_id: &str,
    interaction_id: &str,
    completion: &ClientCompletionWrite<'_>,
    seq: i64,
) -> anyhow::Result<Option<(String, i64)>> {
    let requested = if completion.waiting_client {
        "waiting_client"
    } else {
        "completed"
    };
    let row: Option<(String, i64)> = sqlx::query_as(
        "UPDATE inference_run_observations SET
            status=CASE
                WHEN status='failed' THEN status
                WHEN user_interrupted=1 THEN 'user_interrupted'
                WHEN status NOT IN ('running','waiting_client') THEN status
                WHEN ?1='waiting_client' AND EXISTS(SELECT 1 FROM inference_run_observations c WHERE c.parent_run_id=inference_run_observations.id AND c.interaction_id=inference_run_observations.interaction_id) THEN 'superseded'
                ELSE ?1 END,
            terminal_reason=CASE
                WHEN status='failed' THEN terminal_reason
                WHEN user_interrupted=1 THEN 'user_interrupted'
                WHEN status IN ('user_interrupted','superseded') THEN status
                WHEN status NOT IN ('running','waiting_client') THEN terminal_reason
                WHEN ?1='waiting_client' AND EXISTS(SELECT 1 FROM inference_run_observations c WHERE c.parent_run_id=inference_run_observations.id AND c.interaction_id=inference_run_observations.interaction_id) THEN 'superseded'
                ELSE terminal_reason END,
            delivery_completed_at=?2,finished_at=COALESCE(finished_at,MAX(started_at,?2)),
            last_active_at=MAX(last_active_at,?2),last_event_sequence=?3
        WHERE id=?4 AND delivery_completed_at IS NULL
        RETURNING status,last_active_at",
    )
    .bind(requested)
    .bind(completion.delivered_at)
    .bind(seq)
    .bind(run_id)
    .fetch_optional(&mut *tx)
    .await?;
    if let Some(tail) = &completion.tail {
        write_tail_source_sqlite(tx, run_id, interaction_id, tail, None).await?;
    }
    Ok(row)
}

async fn apply_client_completion_postgres(
    tx: &mut sqlx::PgConnection<'_>,
    day: NaiveDate,
    run_id: &str,
    interaction_id: &str,
    completion: &ClientCompletionWrite<'_>,
) -> anyhow::Result<Option<(String, i64)>> {
    let requested = if completion.waiting_client {
        "waiting_client"
    } else {
        "completed"
    };
    let row: Option<(String, i64)> = sqlx::query_as(
        "UPDATE inference_run_observations SET
            status=CASE
                WHEN status='failed' THEN status
                WHEN user_interrupted THEN 'user_interrupted'
                WHEN status NOT IN ('running','waiting_client') THEN status
                WHEN $1='waiting_client' AND EXISTS(SELECT 1 FROM inference_run_observations c WHERE c.partition_day=$4 AND c.parent_run_id=inference_run_observations.id AND c.interaction_id=inference_run_observations.interaction_id) THEN 'superseded'
                ELSE $1 END,
            delivery_completed_at=$2,finished_at=COALESCE(finished_at,GREATEST(started_at,$2)),
            last_active_at=GREATEST(last_active_at,$2)
        WHERE id=$3 AND partition_day=$4 AND delivery_completed_at IS NULL
        RETURNING status,(extract(epoch from last_active_at)*1000)::bigint",
    )
    .bind(requested)
    .bind(pg_time(completion.delivered_at)?)
    .bind(run_id).bind(day)
    .fetch_optional(&mut *tx)
    .await?;
    if let Some(tail) = &completion.tail {
        write_tail_source_postgres(tx, day, run_id, interaction_id, tail, None).await?;
    }
    let Some((status, recorded_at)) = row else {
        return Ok(None);
    };
    if matches!(status.as_str(), "user_interrupted" | "superseded") {
        sqlx::query("UPDATE inference_run_observations SET terminal_reason=$1 WHERE id=$2 AND partition_day=$3")
            .bind(&status)
            .bind(run_id).bind(day)
            .execute(&mut *tx)
            .await?;
    }
    Ok(Some((status, recorded_at)))
}

/// 尾源、待回传工具 ID 与已交付 History Marker；随客户端交付事务一起落盘。
pub struct TailSource<'a> {
    pub principal: &'a str,
    pub last_unit_hash: &'a str,
    pub pending_tool_ids: &'a [String],
    pub delivered_markers: &'a [String],
    pub expires_at: i64,
}

const INSERT_PENDING_TOOLS: &str =
    "INSERT INTO observation_pending_tools (principal,tool_id,run_id,interaction_id,expires_at) ";
const INSERT_DELIVERED_MARKERS: &str = "INSERT INTO observation_delivered_markers (principal,marker_reference,run_id,interaction_id,expires_at) ";
// 五列一组，给 SQLite 旧版本的 999 个绑定参数上限留余量。
const PENDING_TOOLS_BATCH_SIZE: usize = 180;

async fn write_tail_source_sqlite(
    tx: &mut sqlx::SqliteConnection<'_>,
    run_id: &str,
    interaction_id: &str,
    tail: &TailSource<'_>,
    generation_node_id: Option<&str>,
) -> anyhow::Result<()> {
    let inserted = sqlx::query("INSERT INTO observation_tail_sources (run_id,interaction_id,principal,last_unit_hash,generation_node_id,expires_at) VALUES (?,?,?,?,?,?) ON CONFLICT(run_id) DO NOTHING")
        .bind(run_id)
        .bind(interaction_id)
        .bind(tail.principal)
        .bind(tail.last_unit_hash)
        .bind(generation_node_id)
        .bind(tail.expires_at)
        .execute(&mut *tx)
        .await?
        .rows_affected();
    if inserted == 0 {
        sqlx::query("UPDATE observation_tail_sources SET interaction_id=?,principal=?,last_unit_hash=?,generation_node_id=COALESCE(?,generation_node_id),expires_at=? WHERE run_id=?")
            .bind(interaction_id)
            .bind(tail.principal)
            .bind(tail.last_unit_hash)
            .bind(generation_node_id)
            .bind(tail.expires_at)
            .bind(run_id)
            .execute(&mut *tx)
            .await?;
        sqlx::query("DELETE FROM observation_pending_tools WHERE run_id=?")
            .bind(run_id)
            .execute(&mut *tx)
            .await?;
        sqlx::query("DELETE FROM observation_delivered_markers WHERE run_id=?")
            .bind(run_id)
            .execute(&mut *tx)
            .await?;
    }
    for tools in tail.pending_tool_ids.chunks(PENDING_TOOLS_BATCH_SIZE) {
        let mut insert = sqlx::QueryBuilder::<sqlx::Sqlite>::new(INSERT_PENDING_TOOLS);
        insert.push_values(tools, |mut row, tool_id| {
            row.push_bind(tail.principal)
                .push_bind(tool_id)
                .push_bind(run_id)
                .push_bind(interaction_id)
                .push_bind(tail.expires_at);
        });
        insert.build().execute(&mut *tx).await?;
    }
    for markers in tail.delivered_markers.chunks(PENDING_TOOLS_BATCH_SIZE) {
        let mut insert = sqlx::QueryBuilder::<sqlx::Sqlite>::new(INSERT_DELIVERED_MARKERS);
        insert.push_values(markers, |mut row, marker_reference| {
            row.push_bind(tail.principal)
                .push_bind(marker_reference)
                .push_bind(run_id)
                .push_bind(interaction_id)
                .push_bind(tail.expires_at);
        });
        insert.build().execute(&mut *tx).await?;
    }
    Ok(())
}

async fn write_tail_source_postgres(
    tx: &mut sqlx::PgConnection<'_>,
    day: NaiveDate,
    run_id: &str,
    interaction_id: &str,
    tail: &TailSource<'_>,
    generation_node_id: Option<&str>,
) -> anyhow::Result<()> {
    let expiry = pg_time(tail.expires_at)?;
    sqlx::query(crate::pg18::events::project_tail!(
        "INSERT INTO observation_tail_sources(partition_day,run_id,interaction_id,principal,last_unit_hash,generation_node_id,expires_at)
         SELECT partition_day,id,interaction_id,$4,$5,$6,$7 FROM inference_run_observations
         WHERE partition_day=$1 AND id=$2 AND interaction_id=$3
         ON CONFLICT(run_id,partition_day) DO UPDATE SET principal=excluded.principal,last_unit_hash=excluded.last_unit_hash,
         generation_node_id=COALESCE(excluded.generation_node_id,observation_tail_sources.generation_node_id),expires_at=excluded.expires_at"
    ))
    .bind(day).bind(run_id).bind(interaction_id).bind(tail.principal).bind(tail.last_unit_hash)
    .bind(generation_node_id).bind(expiry).fetch_one(&mut *tx).await?;
    sqlx::query("DELETE FROM observation_ephemeral_refs WHERE run_id=$1 AND partition_day=$2")
        .bind(run_id)
        .bind(day)
        .execute(&mut *tx)
        .await?;
    for (kind, keys) in [(1_i16, tail.delivered_markers), (2, tail.pending_tool_ids)] {
        if !keys.is_empty() {
            sqlx::query("INSERT INTO observation_ephemeral_refs(partition_day,principal,ref_kind,ref_key,run_id,interaction_id,expires_at) SELECT $1,$2,$3,unnest($4::text[]),$5,$6,$7").bind(day).bind(tail.principal).bind(kind).bind(keys).bind(run_id).bind(interaction_id).bind(expiry).execute(&mut *tx).await?;
        }
    }
    Ok(())
}

fn event(
    seq: i64,
    at: i64,
    interaction_id: Option<&str>,
    run_id: Option<&str>,
    rejection_id: Option<&str>,
    kind: &str,
    payload: Value,
) -> ObservationEvent {
    ObservationEvent {
        sequence: seq,
        occurred_at: at,
        interaction_id: interaction_id.map(str::to_owned),
        run_id: run_id.map(str::to_owned),
        rejection_id: rejection_id.map(str::to_owned),
        kind: kind.to_owned(),
        payload,
    }
}
/// 把 `attrs` 行解码成事件视图；`kind` 由列拼回 payload。
pub(super) fn observation_event_from_row(
    sequence: i64,
    occurred_at: i64,
    interaction_id: Option<String>,
    run_id: Option<String>,
    rejection_id: Option<String>,
    kind: String,
    attrs: Option<Vec<u8>>,
) -> anyhow::Result<ObservationEvent> {
    let mut payload = match attrs {
        Some(bytes) => serde_json::from_slice::<Value>(&crate::storage_codec::decode(&bytes)?)?,
        None => Value::Object(serde_json::Map::new()),
    };
    payload["kind"] = Value::String(kind.clone());
    Ok(ObservationEvent {
        sequence,
        occurred_at,
        interaction_id,
        run_id,
        rejection_id,
        kind,
        payload,
    })
}

async fn load_events_sqlite(
    pool: &SqlitePool,
    after: i64,
) -> anyhow::Result<Vec<ObservationEvent>> {
    let rows=sqlx::query("SELECT sequence,occurred_at,interaction_id,run_id,rejection_id,kind,attrs FROM observation_events WHERE sequence > ? ORDER BY sequence LIMIT 512").bind(after).fetch_all(pool).await?;
    rows.into_iter()
        .map(|r| {
            observation_event_from_row(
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
// INSERT 在 IDENTITY 发号前取得父表 RowExclusiveLock，直到提交或回滚才释放。
// 0005 的 CACHE 1 保证读页后才开始的 INSERT 不会填补页内缺口。只等这批写者，
// 不持有连接或阻挡后续写入；即使回滚没有广播，订阅也能独立恢复。
async fn wait_for_event_inserts(pool: &PgPool) -> anyhow::Result<()> {
    const WRITERS: &str = "SELECT virtualtransaction FROM pg_catalog.pg_locks
        WHERE locktype='relation' AND relation='observation_events'::regclass
          AND database=(SELECT oid FROM pg_catalog.pg_database WHERE datname=current_database())
          AND mode='RowExclusiveLock' AND granted
          AND ($1::text[] IS NULL OR virtualtransaction=ANY($1))";
    // 整个屏障共用截止时间，包含获取连接和查询锁的时间。
    const BARRIER_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(5);
    tokio::time::timeout(BARRIER_TIMEOUT, async {
        let mut pending: Option<Vec<String>> = None;
        let mut interval = tokio::time::interval(std::time::Duration::from_millis(100));
        interval.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
        loop {
            interval.tick().await;
            let writers = sqlx::query_scalar(WRITERS)
                .bind(pending)
                .fetch_all(pool)
                .await?;
            if writers.is_empty() {
                return Ok(());
            }
            pending = Some(writers);
        }
    })
    .await
    .context("observation event insert barrier timed out")?
}

async fn load_events_postgres(pool: &PgPool, after: i64) -> anyhow::Result<Vec<ObservationEvent>> {
    // XID 分配顺序不一定等于 IDENTITY 顺序。未过 xmin 的行不能直接过滤掉再
    // 发送后续行；已过 xmin 的行也可能排在更晚取得 XID 的未提交事件之后。
    // 连续前缀本身就安全；有缺口时仅为已看到的这一页建立写入屏障，再取新快照。
    const PAGE: &str = "SELECT sequence,occurred_at,interaction_id,run_id,rejection_id,kind,attrs,
        commit_xid < pg_snapshot_xmin(pg_current_snapshot()) AS settled
        FROM observation_events WHERE sequence > $1 AND sequence <= $2 ORDER BY sequence LIMIT 512";
    let mut rows = sqlx::query(PAGE)
        .bind(after)
        .bind(i64::MAX)
        .fetch_all(pool)
        .await?;
    let mut previous = after;
    for (index, row) in rows.iter().enumerate() {
        let sequence: i64 = row.try_get(0)?;
        if sequence != previous.saturating_add(1) {
            // 尚未越过事务水位的缺口可能需要等待，先交付已连续的前缀。
            if index > 0 && !row.try_get::<bool, _>("settled")? {
                rows.truncate(index);
                break;
            }
            let through: i64 = rows.last().unwrap().try_get(0)?;
            wait_for_event_inserts(pool).await?;
            rows = sqlx::query(PAGE)
                .bind(after)
                .bind(through)
                .fetch_all(pool)
                .await?;
            break;
        }
        previous = sequence;
    }
    rows.into_iter()
        .map(|r| {
            observation_event_from_row(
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

fn projection_signal(event: &RunEvent) -> bool {
    matches!(
        event,
        RunEvent::GenerationAssociated { .. }
            | RunEvent::ClientOutputCommitted
            | RunEvent::DeliveryFinished { .. }
    )
}

fn status_event(event: &RunEvent) -> bool {
    matches!(
        event,
        RunEvent::ModelTurnStarted { .. }
            | RunEvent::ModelTurnFinished { .. }
            | RunEvent::PlatformToolStarted { .. }
            | RunEvent::PlatformToolFinished { .. }
            | RunEvent::ClientToolHandoff { .. }
            | RunEvent::ClientToolResult { .. }
    )
}

/// 序列化后的事件载荷里的 `kind`。`RunEvent` 恒带 `kind` 标签；缺失说明序列化契约被破坏，
/// 直接报错，不再落成 `observation_gap` 掩盖缺陷。
fn event_kind(payload: &Value) -> anyhow::Result<String> {
    payload["kind"]
        .as_str()
        .map(str::to_owned)
        .context(invariant("missing_event_kind"))
}

/// 不携带任何发现的凭据映射事件没有可展示的内容，所有写入路径一律不落库。
/// 事件在到达写入路径之前（Turn 开始前置缓冲、批量落库）就按此谓词过滤，
/// 保证各路径对同一事件的取舍一致。
pub(super) fn is_empty_credential_mapping(event: &RunEvent) -> bool {
    matches!(
        event,
        RunEvent::CredentialMappingsCreated { discoveries, .. }
            | RunEvent::CredentialMappingsReused { discoveries, .. }
            if discoveries.is_empty()
    )
}

/// 事务内要落库的一个普通事件（不含正文块、工具结果与用量确认：它们各有专门的写入路径）。
struct PlainEvent<'a> {
    event: &'a RunEvent,
    sequence: i64,
    at: i64,
    kind: &'a str,
    payload: Value,
}

/// 各后端的“普通事件落库”与“准入随附事件落库”。
///
/// 普通事件的写入步骤——更新投影行、收集事件行、同事务登记凭据映射复用、产出给订阅方的
/// 事件——在 Turn 开始前置事件、批量落库与准入随附事件之间共用同一份定义。
macro_rules! backend_event_writers {
    (
        $record:ident,
        $follow_ups:ident,
        $db:ty,
        $apply:ident,
        $upsert:ident,
        $flush:ident,$next:ident
    ) => {
        async fn $record(
            tx: &mut sqlx::ConnectionHandle<'_, $db>,
            writes: &mut EventWrites<'_>,
            interaction_id: &str,
            run_id: &str,
            mut record: PlainEvent<'_>,
        ) -> anyhow::Result<ObservationEvent> {
            if let Some(usage) = $apply(
                tx,
                writes.day,
                interaction_id,
                run_id,
                record.event,
                record.sequence,
                record.at,
            )
            .await?
            {
                record.payload["usage"] = serde_json::to_value(usage)?;
            }
            writes.push_event(record.sequence, record.at, record.kind, &record.payload)?;
            // 复用与事件同一事务登记：侧栏只读登记表，事件与登记行不能分叉。
            if let RunEvent::CredentialMappingsReused { discoveries, .. } = record.event {
                $upsert(tx, interaction_id, Some(run_id), record.at, discoveries).await?;
            }
            let observed = event(
                record.sequence,
                record.at,
                Some(interaction_id),
                Some(run_id),
                None,
                record.kind,
                record.payload,
            );
            Ok(observed)
        }

        /// 只写随附事件，两个摘要已在本命令的准入写入中指向最后一个序号。
        async fn $follow_ups(
            tx: &mut sqlx::ConnectionHandle<'_, $db>,
            admission: &Admission<'_>,
            sequences: &[i64],
            day: Option<NaiveDate>,
        ) -> anyhow::Result<Vec<ObservationEvent>> {
            let interaction_id = admission.interaction_id;
            let run_id = admission.start.id.as_str();
            let mut writes = EventWrites::new(interaction_id, run_id).on_day(day);
            let mut events = Vec::with_capacity(sequences.len());
            for (index, follow_up) in admission.follow_ups.iter().enumerate() {
                let payload = serde_json::to_value(follow_up)?;
                let kind = event_kind(&payload)?;
                let sequence = match sequences.get(index) {
                    Some(s) => *s,
                    None => {
                        event_sequence!(
                            $next,
                            tx,
                            day,
                            interaction_id,
                            run_id,
                            admission.now,
                            &kind
                        )
                    }
                };
                let observed = $record(
                    tx,
                    &mut writes,
                    interaction_id,
                    run_id,
                    PlainEvent {
                        event: follow_up,
                        sequence,
                        at: admission.now,
                        kind: &kind,
                        payload,
                    },
                )
                .await?;
                events.push(observed);
            }
            writes.$flush(tx, None).await?;
            Ok(events)
        }
    };
}

backend_event_writers!(
    record_event_sqlite,
    write_follow_ups_sqlite,
    sqlx::Sqlite,
    apply_sqlite,
    upsert_credential_mapping_reuses_sqlite,
    flush_sqlite,
    next_sqlite
);
backend_event_writers!(
    record_event_postgres,
    write_follow_ups_postgres,
    sqlx::Postgres,
    apply_postgres,
    upsert_credential_mapping_reuses_postgres,
    flush_postgres,
    next_postgres
);

// 在前置事件不会扣减后台活动计数时，递增可以与末尾的 Run 活动更新合并。

// 匹配的首个尝试与轮次一同写入；跨轮次的尝试独立按原归属处理。
fn defer_turn_increment(start: &TurnStart<'_>) -> bool {
    matches!(
        start.turn,
        RunEvent::ModelTurnStarted {
            retention_detached: false,
            ..
        }
    ) && start.leading.iter().all(|(event, _)| {
        !matches!(
            event,
            RunEvent::PlatformToolFinished { .. } | RunEvent::ModelTurnFinished { .. }
        )
    })
}

/// 首轮写入在事务内的全部写入：Turn 开始（含首个 attempt）、前置事件、输入与工具结果，
/// 最后各推进一次 Run 与 Interaction 的活动字段。
macro_rules! backend_turn_start_writer {
    (
        $write:ident,
        $db:ty,
        $record:ident,
        $insert:ident,
        $apply:ident,
        $intern:path,
        $flush:ident
    ) => {
        #[allow(clippy::too_many_arguments)]
        async fn $write(
            tx: &mut sqlx::ConnectionHandle<'_, $db>,
            day: Option<NaiveDate>,
            interaction_id: &str,
            run_id: &str,
            principal: &str,
            is_root_run: bool,
            start: &TurnStart<'_>,
            prepared: PreparedTurnStart<'_>,
            sequences: &[i64],
        ) -> anyhow::Result<Vec<ObservationEvent>> {
            let layout = TurnLayout::new(start, prepared.leading.len(), sequences)?;
            let PreparedTurnStart {
                turn_payload,
                leading,
                input_units,
                mut tools,
                latest_at,
                ..
            } = prepared;
            let mut writes = EventWrites::new(interaction_id, run_id).on_day(day);
            let mut result = Vec::with_capacity(sequences.len());
            let defer = defer_turn_increment(start);
            let paired = defer && matches!(
                (start.turn, start.attempt),
                (RunEvent::ModelTurnStarted { model_turn_id, .. },
                 Some(RunEvent::TargetAttemptStarted { model_turn_id: target_turn, .. }))
                    if model_turn_id == target_turn
            );
            if defer {
                $insert(
                    tx, day, interaction_id, run_id,
                    Some((start.turn, start.at, layout.turn)),
                    start.attempt.filter(|_| paired).map(|attempt| (attempt, start.attempt_at, layout.attempt)),
                ).await?;
            } else {
                $apply(tx, day, interaction_id, run_id, start.turn, layout.turn, start.at).await?;
            }
            if !paired && let Some(attempt) = start.attempt {
                $apply(tx, day, interaction_id, run_id, attempt, layout.attempt, start.attempt_at).await?;
            }
            writes.push_event(layout.turn, start.at, "model_turn_started", &turn_payload)?;
            result.push(event(
                layout.turn,
                start.at,
                Some(interaction_id),
                Some(run_id),
                None,
                "model_turn_started",
                turn_payload,
            ));
            for (item, sequence) in leading.into_iter().zip(layout.leading) {
                let observed = $record(
                    tx,
                    &mut writes,
                    interaction_id,
                    run_id,
                    PlainEvent {
                        event: item.event,
                        sequence: *sequence,
                        at: item.at,
                        kind: &item.kind,
                        payload: item.payload,
                    },
                )
                .await?;
                result.push(observed);
            }
            let mut root_input_sequence = None;
            // 按输入、工具结果的顺序一次登记；同一正文只做一次查找，各自的 ordinal 从零开始。
            let mut units = input_units.unwrap_or_default();
            let input_count = units.len();
            if let Some(tools) = &mut tools {
                if units.is_empty() {
                    units = std::mem::take(&mut tools.units);
                } else {
                    units.append(&mut tools.units);
                }
            }
            let ids = $intern(tx, principal, &mut units).await?;
            let (input_ids, tool_ids) = ids.split_at(input_count);
            if let Some(sequence) = layout.input {
                writes.push_event(
                    sequence,
                    start.input_at,
                    "user_input_recorded",
                    &Value::Null,
                )?;
                writes.push_refs(sequence, input_ids)?;
                if is_root_run {
                    root_input_sequence = Some(sequence);
                }
                result.push(event(
                    sequence,
                    start.input_at,
                    Some(interaction_id),
                    Some(run_id),
                    None,
                    "user_input_recorded",
                    Value::Null,
                ));
            }
            if let (Some(tools), Some(sequence)) = (tools, layout.tools) {
                writes.push_event(sequence, tools.first_at, "client_tool_result", &Value::Null)?;
                writes.push_tool_results(sequence, tools.tools.into_iter(), tool_ids)?;
                result.push(event(
                    sequence,
                    tools.first_at,
                    Some(interaction_id),
                    Some(run_id),
                    None,
                    "client_tool_result",
                    Value::Null,
                ));
            }
            writes.$flush(tx, Some(Progress::Refresh {
                sequence: layout.last,
                at: latest_at,
                background_delta: i8::from(defer),
                input_sequence: root_input_sequence,
                defer_projection: true,
            })).await?;
            result.sort_by_key(|event| event.sequence);
            Ok(result)
        }
    };
}

backend_turn_start_writer!(
    write_turn_start_sqlite,
    sqlx::Sqlite,
    record_event_sqlite,
    insert_start_sqlite,
    apply_sqlite,
    super::content_refs::intern_sqlite,
    flush_sqlite
);
backend_turn_start_writer!(
    write_turn_start_postgres,
    sqlx::Postgres,
    record_event_postgres,
    insert_start_postgres,
    apply_postgres,
    super::content_refs::intern_postgres,
    flush_postgres
);

struct PreparedBlock {
    model_turn_id: Option<String>,
    attempt_id: Option<String>,
    item_ordinal: i64,
    complete: bool,
    envelope: Option<Value>,
    /// 本块在 `PreparedBatch::content_units` 中占用的连续正文单元数。
    unit_count: usize,
}

struct PreparedEvent<'a> {
    event: &'a RunEvent,
    at: i64,
    kind: String,
    payload: Value,
    block: Option<PreparedBlock>,
    /// `(tool_id, is_error)`；正文单元在 `PreparedBatch::content_units` 里按事件顺序排列。
    tool_result: Option<(String, bool)>,
}

/// 一批有序事件在进入事务前的准备结果。
struct PreparedBatch<'a> {
    events: Vec<PreparedEvent<'a>>,
    /// 全批块正文与工具结果正文按事件顺序排列，写入时一次登记。
    content_units: Vec<Content>,
    /// 不含事务内才可判定的迟到修订。
    durable_count: usize,
}

// 可选事件的投影必须和事件本身共用保存点。若已有待提交的状态，按原序号门控
// 一起带入；不提前移除批内值，诊断失败时仍由批末提交此前成功的命令。
macro_rules! finish_ordered {
    ($name:ident, $backend:ident, $scope:literal, $conn:ty, $current:ident,$time:expr) => {
        async fn $name(
            tx: &mut $conn,
            day: Option<NaiveDate>,
            interaction_id: &str,
            latest_at: i64,
            last_sequence: i64,
            defer_projection: bool,
        ) -> anyhow::Result<()> {
            let mut status = None;
            if let Some(slot) = $current() {
                let mut pending = slot.activity.lock();
                if defer_projection {
                    pending.record(day, interaction_id, latest_at, last_sequence, None, None);
                    return Ok(());
                }
                status = pending.pending_status(day, interaction_id);
            }
            bind_day!($backend, sqlx::query(concat!("UPDATE interaction_observations SET
                last_active_at=CASE WHEN $1 > last_active_at THEN $1 ELSE last_active_at END,
                last_event_sequence=$2, status=CASE WHEN $3 >= last_event_sequence THEN $4 ELSE status END
                WHERE id=$5",$scope))
                .bind(($time)(latest_at)).bind(last_sequence).bind(status.map(|s| s.0))
                .bind(status.map(|s| s.1)).bind(interaction_id),day).execute(&mut *tx).await?;
            Ok(())
        }
    };
}

finish_ordered!(
    finish_ordered_sqlite,
    Sqlite,
    "",
    sqlx::SqliteConnection<'_>,
    current_sqlite_batch,
    std::convert::identity
);
finish_ordered!(
    finish_ordered_postgres,
    Postgres,
    " AND partition_day=$6",
    sqlx::PgConnection<'_>,
    current_postgres_batch,
    chrono::DateTime::<chrono::Utc>::from_timestamp_millis
);

struct OrderedRun<'a> {
    day: Option<NaiveDate>,
    interaction_id: &'a str,
    run_id: &'a str,
    principal: &'a str,
}

/// 有序事件批在事务内的写入。块、工具结果与用量确认各有专门步骤，其余事件走共用的
/// `record_event_*`。
macro_rules! backend_ordered_writer {
    (
        $write:ident,
        $backend:ident,
        $db:ty,
        $record:ident,
        $usage:ident,
        $intern:path,
        $flush:ident,
        $change:ident,
        $gap:ident,
        $next:ident,
        $finish:ident,
        $turn_exists:literal
    ) => {
        async fn $write(
            tx: &mut sqlx::ConnectionHandle<'_, $db>,
            OrderedRun {
                day,
                interaction_id,
                run_id,
                principal,
            }: OrderedRun<'_>,
            batch: PreparedBatch<'_>,
            sequences: &[i64],
            mut current_sequence: i64,
        ) -> anyhow::Result<Vec<ObservationEvent>> {
            let PreparedBatch {
                events,
                mut content_units,
                ..
            } = batch;
            let mut sequences = sequences.iter().copied();
            // 全批块正文与工具结果正文一次登记，按事件顺序领取。
            let content_ids = $intern(tx, principal, &mut content_units).await?;
            let mut content_cursor = 0usize;
            let mut result = Vec::with_capacity(events.len());
            let mut status_changed = false;
            let mut usage_bearing = false;
            let mut latest_at = i64::MIN;
            let mut writes = EventWrites::new(interaction_id, run_id).on_day(day);
            for PreparedEvent {
                event: run_event,
                at,
                mut kind,
                mut payload,
                block,
                tool_result,
            } in events
            {
                usage_bearing |= super::writer::affects_usage(run_event);
                // 有界队列可能丢失父 Turn 开始；不能捏造父事实，也不能让子事件外键回滚整批。
                // 检查位于事务内，能观察到本批已写入的父 Turn。
                let gap;
                let run_event =
                    if let RunEvent::TargetAttemptStarted { model_turn_id, .. } = run_event {
                        let exists: bool = bind_day!(
                            $backend,
                            sqlx::query_scalar($turn_exists)
                                .bind(model_turn_id)
                                .bind(run_id),
                            day
                        )
                        .fetch_one(&mut *tx)
                        .await?;
                        if exists {
                            run_event
                        } else {
                            gap = RunEvent::ObservationGap {
                                reason: "model_turn_start_unavailable".into(),
                            };
                            kind = "observation_gap".into();
                            payload = serde_json::to_value(&gap)?;
                            &gap
                        }
                    } else {
                        run_event
                    };
                let mut missing_attempt = false;
                if let RunEvent::UsageConfirmed {
                    attempt_id, usage, ..
                } = run_event
                {
                    let change = $change(tx, day, run_id, attempt_id, usage, &result).await?;
                    missing_attempt = matches!(&change, UsageChange::MissingAttempt(_));
                    match change {
                        UsageChange::Unchanged => continue,
                        UsageChange::Early => {
                            $usage(tx, day, attempt_id, usage, current_sequence).await?;
                            continue;
                        }
                        UsageChange::Revised(revision) | UsageChange::MissingAttempt(revision) => {
                            kind = revision.kind;
                            let mut attrs = revision.payload;
                            attrs["kind"] = Value::String(kind.clone());
                            if let Value::Object(received) = payload {
                                attrs
                                    .as_object_mut()
                                    .expect("terminal attributes")
                                    .extend(received);
                            }
                            payload = attrs;
                        }
                    }
                }
                // 迟到修订与普通事件共用预占号，按实际写入顺序取号；耗尽后只补本条。
                let sequence = match sequences.next() {
                    Some(sequence) => sequence,
                    None => event_sequence!($next, tx, day, interaction_id, run_id, at, &kind),
                };
                current_sequence = sequence;
                if let RunEvent::UsageConfirmed {
                    attempt_id, usage, ..
                } = run_event
                {
                    if missing_attempt {
                        $gap(tx, day, interaction_id).await?;
                    } else {
                        $usage(tx, day, attempt_id, usage, sequence).await?;
                        if let Some(sink) = super::attempt_usage::sink() {
                            Box::pin(super::AttemptUsageTx::$backend(tx).deliver(
                                sink.as_ref(),
                                attempt_id,
                                sequence,
                                at,
                            ))
                            .await?;
                        }
                    }
                    writes.push_event(sequence, at, &kind, &payload)?;
                    result.push(event(
                        sequence,
                        at,
                        Some(interaction_id),
                        Some(run_id),
                        None,
                        &kind,
                        payload,
                    ));
                    continue;
                }
                // 补报发布时间不是请求活动；纯修订保留最大值运算的幺元，不续期历史。
                latest_at = latest_at.max(at);
                if let Some(block) = block {
                    let end = content_cursor + block.unit_count;
                    let block_content_ids = content_ids
                        .get(content_cursor..end)
                        .context(invariant("missing_interned_block"))?;
                    content_cursor = end;
                    let envelope = block
                        .envelope
                        .map(|envelope| {
                            crate::storage_codec::encode(serde_json::to_vec(&envelope)?.into())
                                .context(invariant("codec_error"))
                        })
                        .transpose()?;
                    writes.push_fact(
                        sequence,
                        at,
                        &kind,
                        &payload,
                        Some(BlockRow {
                            model_turn_id: block.model_turn_id,
                            attempt_id: block.attempt_id,
                            item_ordinal: block.item_ordinal,
                            complete: block.complete,
                            envelope,
                        }),
                    )?;
                    writes.push_refs(sequence, block_content_ids)?;
                    result.push(event(
                        sequence,
                        at,
                        Some(interaction_id),
                        Some(run_id),
                        None,
                        &kind,
                        Value::Null,
                    ));
                    continue;
                }
                if let Some(tool) = tool_result {
                    let content_id = *content_ids
                        .get(content_cursor)
                        .context(invariant("missing_interned_tool"))?;
                    content_cursor += 1;
                    writes.push_event(sequence, at, &kind, &payload)?;
                    writes.push_tool_results(sequence, std::iter::once(tool), &[content_id])?;
                    status_changed = true;
                    result.push(event(
                        sequence,
                        at,
                        Some(interaction_id),
                        Some(run_id),
                        None,
                        &kind,
                        Value::Null,
                    ));
                    continue;
                }
                let observed = $record(
                    tx,
                    &mut writes,
                    interaction_id,
                    run_id,
                    PlainEvent {
                        event: run_event,
                        sequence,
                        at,
                        kind: &kind,
                        payload,
                    },
                )
                .await?;
                status_changed |= status_event(run_event);
                result.push(observed);
            }
            // 独立补报只推进尝试和交互可见水位，并非新的 Run 活动；不重写 Run，
            // 也不能让同批可选诊断的 Run 水位故障回滚本次计量。
            if let Some(last) = result.last() {
                let sequence = last.sequence;
                if status_changed {
                    writes
                        .$flush(
                            tx,
                            Some(Progress::Refresh {
                                sequence,
                                at: latest_at,
                                background_delta: 0,
                                input_sequence: None,
                                defer_projection: usage_bearing,
                            }),
                        )
                        .await?;
                } else {
                    let progress = (batch.durable_count != 0).then_some(Progress::Activity {
                        sequence,
                        at: latest_at,
                    });
                    writes.$flush(tx, progress).await?;
                    $finish(tx, day, interaction_id, latest_at, sequence, usage_bearing).await?;
                }
            }
            Ok(result)
        }
    };
}

backend_ordered_writer!(
    write_ordered_sqlite,
    Sqlite,
    sqlx::Sqlite,
    record_event_sqlite,
    usage_sqlite,
    super::content_refs::intern_sqlite,
    flush_sqlite,
    usage_change_sqlite,
    gap_sqlite,
    next_sqlite,
    finish_ordered_sqlite,
    "SELECT EXISTS(SELECT 1 FROM model_turn_observations WHERE id=? AND run_id=?)"
);
backend_ordered_writer!(
    write_ordered_postgres,
    Postgres,
    sqlx::Postgres,
    record_event_postgres,
    usage_postgres,
    super::content_refs::intern_postgres,
    flush_postgres,
    usage_change_postgres,
    gap_postgres,
    next_postgres,
    finish_ordered_postgres,
    "SELECT EXISTS(SELECT 1 FROM model_turn_observations WHERE id=$1 AND run_id=$2 AND partition_day=$3)"
);

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use super::*;
    use crate::interaction_observation::types::{ClientErrorQuery, ForestQuery};

    #[tokio::test]
    #[ignore = "pg18"]
    async fn pg18_rollback_failure_supersedes_missing_attempt() -> anyhow::Result<()> {
        let (_cluster, db) = crate::test_db::pg18().await?;
        let pool = PgPool::from_native(db.pool().primary().clone());
        let result: anyhow::Result<()> = pg_write!(pool, |tx| {
            let pid: i32 = sqlx::query_scalar("SELECT pg_backend_pid()")
                .fetch_one(&mut *tx)
                .await?;
            let stopped: bool = sqlx::query_scalar("SELECT pg_terminate_backend($1,5000)")
                .bind(pid)
                .fetch_one(&pool)
                .await?;
            assert!(stopped);
            Err(MISSING_ATTEMPT_AND_TERMINAL.into())
        });
        let error = result.unwrap_err();
        assert!(error.is::<sqlx::Error>());
        assert!(!error.is::<PersistInvariantError>());
        db.cleanup().await?;
        Ok(())
    }

    #[tokio::test]
    #[ignore = "requires private PostgreSQL 18 cluster"]
    async fn pg18_snapshot_excludes_pending_events_and_survives_retention() -> anyhow::Result<()> {
        let (_cluster, db) = crate::test_db::pg18().await?;
        let pool = PgPool::from_native(db.pool().primary().clone());
        let store = ObservationStore::Postgres(pool.clone(), FlightRecorderEngine::degraded());
        sqlx::query("INSERT INTO interaction_observations(partition_day,id,principal,root_id,root_run_id,first_route_id,status,started_at,last_active_at)
            VALUES (CURRENT_DATE,'i','p','i','r','route','completed',now(),now())").execute(&pool).await?;
        let insert = "INSERT INTO observation_events(partition_day, occurred_at, kind, interaction_id) SELECT partition_day,now(),'run_state_changed',id FROM interaction_observations RETURNING sequence";
        let mut tx = pool.begin().await?;
        let sequence: i64 = sqlx::query_scalar(insert).fetch_one(&mut *tx).await?;
        assert_eq!(store.max_sequence().await?, 0);
        tx.commit().await?;
        assert_eq!(store.max_sequence().await?, sequence);
        let mut tx = pool.begin().await?;
        sqlx::query(insert).execute(&mut *tx).await?;
        tx.rollback().await?;
        assert_eq!(store.purge_clear_rows().await?.0, ["i"]);
        assert_eq!(store.min_sequence().await?, None);
        assert_eq!(store.max_sequence().await?, sequence);
        let next: i64 = sqlx::query_scalar("INSERT INTO observation_events(partition_day, occurred_at, kind) VALUES (CURRENT_DATE, now(), 'run_state_changed') RETURNING sequence").fetch_one(&pool).await?;
        let suffix: String = sqlx::query_scalar(
            "SELECT to_char(partition_day,'YYYYMMDD') FROM observation_events WHERE sequence=$1",
        )
        .bind(next)
        .fetch_one(&pool)
        .await?;
        let maintainer = db.pool().partition_maintainer();
        {
            let parent = "observation_events";
            let read = "SELECT 1 FROM inference_run_observations LIMIT 1";
            let child = format!("{parent}_p{suffix}");
            let mut reader = pool.begin().await?;
            sqlx::query(read).execute(&mut *reader).await?;
            let busy = maintainer
                .detach_and_drop_partition_concurrently(parent, &child)
                .await
                .unwrap_err();
            assert!(busy.to_string().contains("55P03"), "{busy}");
            assert!(
                maintainer
                    .list_child_partitions(parent)
                    .await?
                    .contains(&child)
            );
            reader.commit().await?;
            maintainer
                .detach_and_drop_partition_concurrently(parent, &child)
                .await?;
        }
        assert_eq!(store.min_sequence().await?, None);
        assert_eq!(store.max_sequence().await?, next);
        assert_eq!(store.snapshot_sequence().await?, next);
        assert_eq!(
            store
                .query_forest(ForestQuery::default())
                .await?
                .snapshot_sequence,
            next
        );
        db.cleanup().await?;
        Ok(())
    }

    #[tokio::test]
    #[ignore = "requires private PostgreSQL 18 cluster"]
    async fn pg18_interaction_events_wait_for_earlier_uncommitted_sequence() -> anyhow::Result<()> {
        use crate::interaction_observation::types::InteractionEventsQuery;
        use crate::pg18::observations::ObservationTx;
        let (_cluster, db) = crate::test_db::pg18().await?;
        let pool = PgPool::from_native(db.pool().primary().clone());
        let store = ObservationStore::Postgres(pool.clone(), FlightRecorderEngine::degraded());
        let mut tx = ObservationTx::begin(db.pool()).await?;
        let now = chrono::Utc::now();
        let interaction = tx.interaction("i", "p", "i", "run", "route", now).await?;
        tx.run(&interaction, "run", "http", "route", now, false)
            .await?;
        tx.commit().await?;
        let after = store.max_sequence().await?;
        let insert = "INSERT INTO observation_events(partition_day,interaction_id,run_id,occurred_at,kind)
            SELECT partition_day,interaction_id,id,now(),'run_state_changed' FROM inference_run_observations WHERE id='run' RETURNING sequence";
        let mut pending = pool.begin().await?;
        let first: i64 = sqlx::query_scalar(insert).fetch_one(&mut *pending).await?;
        let second: i64 = sqlx::query_scalar(insert).fetch_one(&pool).await?;
        let page = store.get_interaction_events(
            "i",
            InteractionEventsQuery {
                after_sequence: Some(after),
                ..Default::default()
            },
        );
        tokio::pin!(page);
        assert!(
            tokio::time::timeout(Duration::from_millis(200), &mut page)
                .await
                .is_err()
        );
        pending.commit().await?;
        let page = page.await?.expect("interaction");
        assert_eq!(page.snapshot_sequence, second);
        assert_eq!(
            page.runs[0]
                .events
                .iter()
                .map(|event| event.sequence)
                .collect::<Vec<_>>(),
            [first, second]
        );
        db.cleanup().await?;
        Ok(())
    }

    #[tokio::test]
    #[ignore = "requires private PostgreSQL 18 cluster"]
    async fn pg18_delivery_before_finish_rolls_up_once() -> anyhow::Result<()> {
        use crate::pg18::observations::ObservationTx;
        let (_cluster, db) = crate::test_db::pg18().await?;
        let pool = PgPool::from_native(db.pool().primary().clone());
        let store = ObservationStore::Postgres(pool.clone(), FlightRecorderEngine::degraded());
        let mut tx = ObservationTx::begin(db.pool()).await?;
        let now = chrono::Utc::now();
        let interaction = tx
            .interaction("i", "p", "root", "run", "route", now)
            .await?;
        tx.run(&interaction, "run", "http", "route", now, false)
            .await?;
        tx.commit().await?;
        let at = now.timestamp_millis() + 10;
        assert!(
            store
                .persist_client_completion("run", "i", at, false, None)
                .await?
                .is_some()
        );
        for _ in 0..2 {
            store
                .finish_run_with_completion(
                    "i",
                    "run",
                    &RunOutcome {
                        client_output_committed: true,
                        delivery: None,
                        delivery_completed_at: Some(at),
                        status: "completed".into(),
                        terminal_reason: None,
                        generation_node_id: None,
                        generation_root_id: None,
                    },
                    at,
                    false,
                    None,
                )
                .await?;
        }
        let terminal_sql = "SELECT source_id FROM stats_rollup_outbox WHERE source_kind=1 AND payload->>'terminal'='true' ORDER BY source_id";
        let terminal: Vec<String> = sqlx::query_scalar(terminal_sql).fetch_all(&pool).await?;
        assert_eq!(terminal, ["run"]);
        // 另一条 Run 在交付后、FinishRun 前崩溃，由重启恢复补齐且不能重算第一条。
        let mut tx = ObservationTx::begin(db.pool()).await?;
        let other = tx
            .interaction("other", "p", "other", "pending", "route", now)
            .await?;
        tx.run(&other, "pending", "http", "route", now, false)
            .await?;
        tx.commit().await?;
        assert!(
            store
                .persist_client_completion("pending", "other", at, false, None)
                .await?
                .is_some()
        );
        store.recover_after_restart().await?;
        store.recover_after_restart().await?;
        let terminal: Vec<String> = sqlx::query_scalar(terminal_sql).fetch_all(&pool).await?;
        assert_eq!(terminal, ["pending", "run"]);
        db.cleanup().await?;
        Ok(())
    }

    #[tokio::test]
    #[ignore = "requires private PostgreSQL 18 cluster"]
    async fn pg18_restart_recovers_once_and_reads_committed_sequence() -> anyhow::Result<()> {
        use crate::pg18::observations::ObservationTx;
        let (_cluster, db) = crate::test_db::pg18().await?;
        let pool = PgPool::from_native(db.pool().primary().clone());
        let store = ObservationStore::Postgres(pool.clone(), FlightRecorderEngine::degraded());
        assert_eq!(store.max_sequence().await?, 0);
        let mut tx = ObservationTx::begin(db.pool()).await?;
        let now = chrono::Utc::now();
        let interaction = tx
            .interaction("i", "p", "root", "run", "route", now)
            .await?;
        tx.run(&interaction, "run", "http", "route", now, false)
            .await?;
        tx.commit().await?;
        store.recover_after_restart().await?;
        store.recover_after_restart().await?;
        let rows: Vec<(String, String, i64)> = sqlx::query_as("SELECT i.status,r.status,e.sequence FROM interaction_observations i JOIN inference_run_observations r ON r.interaction_id=i.id AND r.partition_day=i.partition_day JOIN observation_events e ON e.run_id=r.id AND e.partition_day=r.partition_day WHERE e.kind='run_state_changed'").fetch_all(&pool).await?;
        assert_eq!(
            rows,
            vec![(
                "interrupted".into(),
                "interrupted".into(),
                store.max_sequence().await?
            )]
        );
        assert!(store.mark_observation_gap("i").await?);
        db.cleanup().await?;
        Ok(())
    }

    #[tokio::test]
    async fn confirmed_usage_aggregates_all_runs_without_foreign_interactions() -> anyhow::Result<()>
    {
        let directory = tempfile::tempdir()?;
        let pool = crate::test_db::migrated_sqlite_file_pool(directory.path()).await?;
        let store = ObservationStore::Sqlite(pool, FlightRecorderEngine::degraded());
        for (interaction, run, parent, input, output, cache) in [
            ("usage-root", "usage-first", None, Some(11), None, Some(0)),
            (
                "usage-root",
                "usage-child",
                Some("usage-first"),
                None,
                Some(3),
                None,
            ),
            (
                "usage-foreign",
                "usage-other",
                None,
                Some(99),
                Some(99),
                Some(99),
            ),
        ] {
            admit_waiting_scenario_run(&store, interaction, run, parent).await?;
            store
                .persist_run_event(
                    interaction,
                    run,
                    &RunEvent::ModelTurnStarted {
                        retention_detached: false,
                        model_turn_id: run.into(),
                        route_id: "route".into(),
                        route_purpose: None,
                        model_display_name: None,
                        estimated_input_tokens: None,
                    },
                    2,
                )
                .await?;
            store
                .persist_run_event(
                    interaction,
                    run,
                    &RunEvent::TargetAttemptStarted {
                        model_turn_id: run.into(),
                        attempt_id: run.into(),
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
                    3,
                )
                .await?;
            store
                .persist_run_event(
                    interaction,
                    run,
                    &RunEvent::UsageConfirmed {
                        model_turn_id: run.into(),
                        attempt_id: run.into(),
                        usage: ConfirmedUsage {
                            input_tokens: input,
                            output_tokens: output,
                            cache_read_tokens: cache,
                            cache_write_tokens: None,
                            reasoning_tokens: None,
                            ..Default::default()
                        },
                    },
                    4,
                )
                .await?;
            store
                .persist_run_event(
                    interaction,
                    run,
                    &RunEvent::UsageConfirmed {
                        model_turn_id: run.into(),
                        attempt_id: run.into(),
                        usage: ConfirmedUsage {
                            // An identical confirmation is idempotent; changed confirmations
                            // are revisions (covered by durable_usage_revisions_replace_contributions_and_reclaim_work).
                            input_tokens: input,
                            output_tokens: output,
                            cache_read_tokens: cache,
                            cache_write_tokens: None,
                            reasoning_tokens: None,
                            ..Default::default()
                        },
                    },
                    5,
                )
                .await?;
        }
        let detail = store
            .get_interaction("usage-root", ForestQuery::default())
            .await?
            .unwrap();
        assert_eq!(detail.interaction.usage.input_tokens, Some(11));
        assert_eq!(detail.interaction.usage.output_tokens, Some(3));
        assert_eq!(detail.interaction.usage.cache_read_tokens, Some(0));
        assert_eq!(detail.interaction.usage.cache_write_tokens, None);
        assert_eq!(detail.interaction.usage.reasoning_tokens, None);
        let coverage = detail.interaction.usage.coverage.unwrap();
        assert_eq!(coverage.attempt_count, 2);
        assert_eq!(coverage.missing_input_tokens, 1);
        assert_eq!(coverage.missing_output_tokens, 1);
        assert_eq!(coverage.missing_cache_read_tokens, 1);
        assert_eq!(coverage.missing_cache_write_tokens, 2);
        assert_eq!(coverage.missing_reasoning_tokens, 2);
        Ok(())
    }

    async fn confirmed_usage_scenario(store: &ObservationStore) -> anyhow::Result<()> {
        use crate::interaction_observation::types::UsageCoverage;

        let id = "partial-usage";
        admit_tool_run(store, id, None, "alice").await?;
        store
            .persist_run_event(
                id,
                id,
                &RunEvent::ModelTurnStarted {
                    retention_detached: false,
                    model_turn_id: id.into(),
                    route_id: "route".into(),
                    route_purpose: None,
                    model_display_name: None,
                    estimated_input_tokens: None,
                },
                2,
            )
            .await?;
        for attempt in ["unknown", "reported", "overcached", "unknown-cache"] {
            store
                .persist_run_event(
                    id,
                    id,
                    &RunEvent::TargetAttemptStarted {
                        model_turn_id: id.into(),
                        attempt_id: format!("{id}-{attempt}"),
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
                    3,
                )
                .await?;
        }
        let before = store
            .get_interaction(id, ForestQuery::default())
            .await?
            .unwrap();
        assert_eq!(before.interaction.usage.input_tokens, None);
        assert_eq!(
            before
                .interaction
                .usage
                .coverage
                .as_ref()
                .unwrap()
                .missing_input_tokens,
            4
        );

        for (attempt, input_tokens, cache_read_tokens) in [
            ("reported", 12, Some(5)),
            ("overcached", 3, Some(9)),
            ("unknown-cache", 8, None),
        ] {
            let event = RunEvent::UsageConfirmed {
                model_turn_id: id.into(),
                attempt_id: format!("{id}-{attempt}"),
                usage: ConfirmedUsage {
                    input_tokens: Some(input_tokens),
                    output_tokens: Some(3),
                    cache_read_tokens,
                    cache_write_tokens: None,
                    reasoning_tokens: Some(1),
                    ..Default::default()
                },
            };
            store.persist_run_event(id, id, &event, 4).await?;
            store.persist_run_event(id, id, &event, 5).await?;
        }
        for (attempt, status) in [
            ("unknown", "failed"),
            ("reported", "completed"),
            ("overcached", "failed"),
            ("unknown-cache", "completed"),
        ] {
            store
                .persist_run_event(
                    id,
                    id,
                    &RunEvent::TargetAttemptFinished {
                        model_turn_id: id.into(),
                        attempt_id: format!("{id}-{attempt}"),
                        status: status.into(),
                        status_code: None,
                        error_code: (status == "failed").then(|| "attempt_aborted".into()),
                        error: None,
                        duration_ms: 10,
                        first_token_ms: None,
                        usage: None,
                        amounts: None,
                    },
                    6,
                )
                .await?;
        }
        let detail = store
            .get_interaction(id, ForestQuery::default())
            .await?
            .unwrap();
        let expected = ConfirmedUsage {
            // Clamp per attempt before summing; unknown cache leaves net input unknown.
            input_tokens: Some(7),
            // Output already includes reasoning; reasoning remains a diagnostic breakdown only.
            output_tokens: Some(9),
            cache_read_tokens: Some(14),
            cache_write_tokens: None,
            reasoning_tokens: Some(3),
            image_count: None,
            input_characters: None,
            audio_duration_ms: None,
            coverage: Some(UsageCoverage {
                attempt_count: 4,
                missing_input_tokens: 2,
                missing_output_tokens: 1,
                missing_cache_read_tokens: 2,
                missing_cache_write_tokens: 4,
                missing_reasoning_tokens: 1,
            }),
        };
        assert_eq!(detail.interaction.usage, expected);
        assert_eq!(detail.runs[0].usage, expected);
        let events = &detail.runs[0].events;
        let reported_usage = events
            .iter()
            .find(|event| {
                matches!(
                    event.kind.as_str(),
                    "target_attempt_finished" | "run_finished"
                ) && event.payload["attempt_id"] == "partial-usage-reported"
            })
            .expect("reported management usage event");
        assert_eq!(reported_usage.payload["usage"]["input_tokens"], 7);
        assert_eq!(reported_usage.payload["usage"]["cache_read_tokens"], 5);
        let overcached_usage = events
            .iter()
            .find(|event| {
                matches!(
                    event.kind.as_str(),
                    "target_attempt_finished" | "run_finished"
                ) && event.payload["attempt_id"] == "partial-usage-overcached"
            })
            .expect("overcached management usage event");
        assert_eq!(overcached_usage.payload["usage"]["input_tokens"], 0);
        let unknown_cache_usage = events
            .iter()
            .find(|event| {
                matches!(
                    event.kind.as_str(),
                    "target_attempt_finished" | "run_finished"
                ) && event.payload["attempt_id"] == "partial-usage-unknown-cache"
            })
            .expect("unknown-cache management usage event");
        assert!(unknown_cache_usage.payload["usage"]["input_tokens"].is_null());
        // 管理事件分页在历史 watermark 上同样投影；原始 attempt 仍为总输入。
        let through = reported_usage.sequence;
        let historical = store
            .get_interaction_events(
                id,
                crate::interaction_observation::types::InteractionEventsQuery {
                    through_sequence: Some(through),
                    ..Default::default()
                },
            )
            .await?
            .unwrap();
        assert_eq!(historical.snapshot_sequence, through);
        let historical_events = &historical.runs[0].events;
        assert!(
            historical_events
                .iter()
                .all(|event| event.sequence <= through)
        );
        let historical_usage = historical_events
            .iter()
            .find(|event| event.sequence == through)
            .unwrap();
        assert_eq!(historical_usage.payload["usage"]["input_tokens"], 7);
        for (attempt, raw_input) in [("reported", 12), ("overcached", 3), ("unknown-cache", 8)] {
            assert_eq!(
                store
                    .attempt_usage(&format!("{id}-{attempt}"))
                    .await?
                    .unwrap()
                    .input_tokens,
                Some(raw_input)
            );
        }
        Ok(())
    }

    // 两库共享：旧水位重读、合并终态、同批部分修订和重复确认必须给出同一条时间线。
    async fn late_usage_snapshot_scenario(store: &ObservationStore) -> anyhow::Result<()> {
        let id = "usage-snapshot";
        admit_tool_run_at(store, id, None, "alice", 1).await?;
        let turn = RunEvent::ModelTurnStarted {
            retention_detached: false,
            model_turn_id: id.into(),
            route_id: "route".into(),
            route_purpose: None,
            model_display_name: None,
            estimated_input_tokens: None,
        };
        let attempt = RunEvent::TargetAttemptStarted {
            model_turn_id: id.into(),
            attempt_id: id.into(),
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
        };
        let start = store
            .persist_run_events(id, id, &[(turn, None, 2), (attempt, None, 3)])
            .await?;
        let confirm = |input_tokens, output_tokens| RunEvent::UsageConfirmed {
            model_turn_id: id.into(),
            attempt_id: id.into(),
            usage: ConfirmedUsage {
                input_tokens,
                output_tokens,
                ..Default::default()
            },
        };
        // 首次报告即便所有值均未知也要保留确认标记。
        store
            .persist_run_event(id, id, &confirm(None, None), 3)
            .await?;
        assert!(store.attempt_usage(id).await?.is_some());
        let early = confirm(Some(12), Some(4));
        assert!(store.persist_run_event(id, id, &early, 4).await?.is_none());
        let finish = RunEvent::TargetAttemptFinished {
            model_turn_id: id.into(),
            attempt_id: id.into(),
            status: "completed".into(),
            status_code: Some(200),
            error_code: None,
            error: None,
            duration_ms: 2,
            first_token_ms: Some(1),
            usage: Some(ConfirmedUsage {
                cache_read_tokens: Some(5),
                ..Default::default()
            }),
            amounts: None,
        };
        let terminal = store
            .persist_turn_finish(
                id,
                id,
                &RunEvent::ModelTurnFinished {
                    retention_detached: false,
                    model_turn_id: id.into(),
                    status: "completed".into(),
                },
                6,
                Some((&finish, 5)),
            )
            .await?
            .unwrap();
        let through = terminal.sequence;
        assert_eq!(through, start.last().unwrap().sequence + 1);
        let revised = store
            .persist_ordered_run_events(
                id,
                id,
                &[
                    (early, None, 7),
                    (confirm(Some(15), None), None, 8),
                    (confirm(Some(15), None), None, 9),
                    (confirm(None, Some(0)), None, 10),
                    (
                        RunEvent::ObservationGap {
                            reason: "test".into(),
                        },
                        None,
                        11,
                    ),
                ],
                &[(7, 1), (8, 2), (9, 3), (10, 4), (11, 5)],
            )
            .await?;
        assert_eq!(revised.len(), 3);
        for (i, output) in [4, 0].into_iter().enumerate() {
            let event = &revised[i];
            assert_eq!(event.sequence, through + 1 + i as i64);
            assert_eq!(event.kind, "model_turn_finished");
            assert_eq!(event.payload["receive_order"], (i + 1) * 2);
            assert_eq!(event.payload["attempt_at"], 5);
            assert_eq!(event.payload["attempt"]["first_token_ms"], 1);
            assert_eq!(event.payload["attempt"]["usage"], event.payload["usage"]);
            assert_eq!(event.payload["usage"]["input_tokens"], 15);
            assert_eq!(event.payload["usage"]["output_tokens"], output);
            assert_eq!(event.payload["usage"]["cache_read_tokens"], 5);
        }
        assert_eq!(revised[2].sequence, through + 3);
        assert_eq!(revised[2].kind, "observation_gap");
        let history = store
            .get_interaction_events(
                id,
                crate::interaction_observation::types::InteractionEventsQuery {
                    through_sequence: Some(through),
                    ..Default::default()
                },
            )
            .await?
            .unwrap();
        assert_eq!(history.snapshot_sequence, through);
        let original = history.runs[0].events.last().unwrap();
        assert_eq!(original.sequence, through);
        assert_eq!(original.payload["usage"]["input_tokens"], 7);
        assert_eq!(original.payload["attempt"]["usage"]["output_tokens"], 4);
        let detail = store
            .get_interaction(id, ForestQuery::default())
            .await?
            .unwrap();
        assert_eq!(detail.interaction.usage.input_tokens, Some(10));
        assert_eq!(detail.interaction.usage.output_tokens, Some(0));
        assert_eq!(detail.interaction.last_event_sequence, through + 3);

        // 无尝试开始投影时，独立终态仍可成为事实来源；未知、零和未确认不同。
        let mut orphan = finish;
        if let RunEvent::TargetAttemptFinished {
            attempt_id, usage, ..
        } = &mut orphan
        {
            *attempt_id = "orphan".into();
            *usage = None;
        }
        store.persist_run_event(id, id, &orphan, 12).await?;
        let mut report = confirm(None, None);
        if let RunEvent::UsageConfirmed { attempt_id, .. } = &mut report {
            *attempt_id = "orphan".into();
        }
        let unknown = store.persist_run_event(id, id, &report, 13).await?.unwrap();
        assert!(unknown.payload["usage"].is_object());
        assert!(
            store
                .persist_run_event(id, id, &report, 14)
                .await?
                .is_none()
        );
        if let RunEvent::UsageConfirmed { usage, .. } = &mut report {
            usage.input_tokens = Some(0);
        }
        let zero = store.persist_run_event(id, id, &report, 15).await?.unwrap();
        assert_eq!(zero.payload["usage"]["input_tokens"], 0);
        assert_eq!(zero.sequence, unknown.sequence + 1);
        let detail = store
            .get_interaction(id, ForestQuery::default())
            .await?
            .unwrap();
        assert!(detail.interaction.observation_gap);
        assert_eq!(detail.interaction.last_event_sequence, zero.sequence);
        assert_eq!(detail.interaction.last_active_at, 12);
        Ok(())
    }

    #[tokio::test]
    async fn sqlite_late_usage_preserves_published_snapshot() -> anyhow::Result<()> {
        let pool = crate::test_db::migrated_sqlite_pool_unleased().await?;
        let store = ObservationStore::Sqlite(pool, FlightRecorderEngine::degraded());
        late_usage_snapshot_scenario(&store).await
    }

    #[tokio::test]
    async fn confirmed_usage_survives_unknown_and_failed_attempts() -> anyhow::Result<()> {
        let directory = tempfile::tempdir()?;
        let pool = crate::test_db::migrated_sqlite_file_pool(directory.path()).await?;
        let store = ObservationStore::Sqlite(pool.clone(), FlightRecorderEngine::degraded());
        confirmed_usage_scenario(&store).await?;
        let payloads: Vec<Vec<u8>> = sqlx::query_scalar(
            "SELECT attrs FROM observation_events WHERE kind='target_attempt_finished'",
        )
        .fetch_all(&pool)
        .await?;
        let raw = payloads
            .into_iter()
            .map(|bytes| -> anyhow::Result<Value> {
                Ok(serde_json::from_slice(&crate::storage_codec::decode(
                    &bytes,
                )?)?)
            })
            .collect::<anyhow::Result<Vec<_>>>()?
            .into_iter()
            .find(|value| value["attempt_id"] == "partial-usage-reported")
            .unwrap();
        assert_eq!(raw["usage"]["input_tokens"], 12);
        assert_eq!(raw["usage"]["cache_read_tokens"], 5);
        // 公共读取只从 attempt 明细派生，不依赖任何持久化汇总投影。
        assert_eq!(
            store
                .get_interaction("partial-usage", ForestQuery::default())
                .await?
                .unwrap()
                .interaction
                .usage
                .input_tokens,
            Some(7)
        );
        pool.close().await;
        Ok(())
    }

    #[tokio::test]
    async fn diagnostic_interaction_failure_keeps_other_usage_in_batch() -> anyhow::Result<()> {
        let pool = crate::test_db::migrated_sqlite_pool_unleased().await?;
        let store = ObservationStore::Sqlite(pool.clone(), FlightRecorderEngine::degraded());
        confirmed_usage_scenario(&store).await?;
        admit_tool_run(&store, "diagnostic", None, "alice").await?;
        let mut tx = pool.begin_write().await?;
        sqlx::query("CREATE TRIGGER fail_diagnostic BEFORE UPDATE OF last_event_sequence ON interaction_observations WHEN NEW.id='diagnostic' BEGIN SELECT RAISE(ABORT,'diagnostic unavailable'); END;")
            .execute(&mut *tx).await?;
        tx.commit().await?;
        let revision = RunEvent::UsageConfirmed {
            model_turn_id: "partial-usage".into(),
            attempt_id: "partial-usage-reported".into(),
            usage: ConfirmedUsage {
                output_tokens: Some(99),
                ..Default::default()
            },
        };
        let (result, commit) = store
            .with_batch(true, async {
                store
                    .persist_run_event("partial-usage", "partial-usage", &revision, 90)
                    .await?;
                let diagnostic = RunEvent::CredentialMappingsCreated {
                    discoveries: vec![CredentialDiscovery::default()],
                    omitted_discoveries: 0,
                };
                store
                    .persist_run_event("diagnostic", "diagnostic", &diagnostic, 91)
                    .await
            })
            .await;
        commit?;
        assert!(
            result
                .unwrap_err()
                .to_string()
                .contains("diagnostic unavailable")
        );
        let stored: (i64, i64, i64) = sqlx::query_as("SELECT output_tokens,
                (SELECT last_active_at FROM interaction_observations WHERE id='partial-usage'),
                (SELECT COUNT(*) FROM observation_events WHERE run_id='diagnostic' AND kind='credential_mappings_created')
            FROM target_attempt_observations WHERE id='partial-usage-reported'")
            .fetch_one(&pool).await?;
        assert_eq!(stored, (99, 6, 0));
        Ok(())
    }

    #[tokio::test]
    async fn missing_attempt_revision_invalidates_recovery_coverage() -> anyhow::Result<()> {
        let pool = crate::test_db::migrated_sqlite_pool_unleased().await?;
        let store = ObservationStore::Sqlite(pool.clone(), FlightRecorderEngine::degraded());
        confirmed_usage_scenario(&store).await?;
        let id = "partial-usage";
        let outcome = RunOutcome {
            client_output_committed: true,
            delivery: None,
            delivery_completed_at: Some(7),
            status: "completed".into(),
            terminal_reason: None,
            generation_node_id: None,
            generation_root_id: None,
        };
        store.finish_run(id, id, &outcome, 7, false).await?;
        let finish = RunEvent::TargetAttemptFinished {
            model_turn_id: id.into(),
            attempt_id: "missing".into(),
            status: "completed".into(),
            status_code: Some(200),
            error_code: None,
            error: None,
            duration_ms: 2,
            first_token_ms: None,
            usage: None,
            amounts: None,
        };
        store.persist_run_event(id, id, &finish, 8).await?;
        let coverage = || async {
            sqlx::query_as::<_, (i64, i64)>("SELECT recovery_known_request_count,
                (SELECT SUM(recovery_known_request_count) FROM stats_usage_buckets WHERE scope='global')
                FROM stats_usage_checkpoints WHERE scope='global' AND source_kind='run' AND source_id='partial-usage'")
                .fetch_one(&pool).await
        };
        assert_eq!(coverage().await?, (1, 1));
        let revision = RunEvent::UsageConfirmed {
            model_turn_id: id.into(),
            attempt_id: "missing".into(),
            usage: ConfirmedUsage::default(),
        };
        store.persist_run_event(id, id, &revision, 9).await?;
        assert_eq!(coverage().await?, (0, 0));
        Ok(())
    }

    #[tokio::test]
    async fn durable_usage_revisions_replace_contributions_and_reclaim_work() -> anyhow::Result<()>
    {
        let directory = tempfile::tempdir()?;
        let pool = crate::test_db::migrated_sqlite_file_pool(directory.path()).await?;
        let store = ObservationStore::Sqlite(pool.clone(), FlightRecorderEngine::degraded());
        confirmed_usage_scenario(&store).await?;
        let totals = |pool: SqlitePool| async move {
            sqlx::query_as::<_, (i64, i64, i64)>(
                "SELECT SUM(request_count), SUM(input_tokens_sum), SUM(output_tokens_sum) FROM stats_usage_buckets WHERE scope='global'",
            ).fetch_one(&pool).await
        };
        assert_eq!(totals(pool.clone()).await?, (1, 7, 6));
        let revision = RunEvent::UsageConfirmed {
            model_turn_id: "partial-usage".into(),
            attempt_id: "partial-usage-reported".into(),
            usage: ConfirmedUsage {
                input_tokens: Some(15),
                output_tokens: Some(0),
                cache_read_tokens: None,
                cache_write_tokens: None,
                reasoning_tokens: None,
                ..Default::default()
            },
        };
        for timestamp in [8, 9] {
            store
                .persist_run_event("partial-usage", "partial-usage", &revision, timestamp)
                .await?;
        }
        assert_eq!(totals(pool.clone()).await?, (1, 10, 3));
        // A transaction interrupted before commit cannot leak a revised contribution.
        let mut tx = pool.begin_write().await?;
        sqlx::query("UPDATE target_attempt_observations SET output_tokens=999 WHERE id='partial-usage-reported'")
            .execute(&mut *tx).await?;
        tx.rollback().await?;
        assert_eq!(totals(pool.clone()).await?, (1, 10, 3));
        let mut connection = pool.begin_write().await?;
        sqlx::query("DELETE FROM interaction_observations WHERE id='partial-usage'")
            .execute(&mut *connection)
            .await?;
        connection.commit().await?;
        assert_eq!(totals(pool.clone()).await?, (1, 10, 3));
        let checkpoints: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM stats_usage_checkpoints")
            .fetch_one(&pool)
            .await?;
        assert_eq!(checkpoints, 0);
        crate::test_db::run_sqlite_migrations(&pool).await?;
        assert_eq!(totals(pool.clone()).await?, (1, 10, 3));
        pool.close().await;
        Ok(())
    }

    #[tokio::test]
    #[ignore = "requires private PostgreSQL 18 cluster"]
    async fn pg18_batch_settles_and_reads_back() -> anyhow::Result<()> {
        let (_cluster, db) = crate::test_db::pg18().await?;
        let pool = PgPool::from_native(db.pool().primary().clone());
        let store = ObservationStore::Postgres(pool.clone(), FlightRecorderEngine::degraded());
        let id = "batch";
        let now = chrono::Utc::now().timestamp_millis();
        store
            .admit(Admission {
                metadata: Some(&super::super::RequestMetadata {
                    project_id: Some("project".into()),
                    cli_user_id: Some("operator".into()),
                    ..Default::default()
                }),
                start: &RunStart {
                    id: id.into(),
                    principal: "owner".into(),
                    api_key_id: Some("key".into()),
                    api_key_name: None,
                    route_id: "route".into(),
                    model_display_name: None,
                    ingress_protocol: "responses".into(),
                },
                interaction_id: id,
                generation_root_id: None,
                generation_parent_id: None,
                has_new_user: true,
                ingress_received_at: now,
                parent_run_id: None,
                parent_interaction_id: None,
                debug_enabled: false,
                inferred_retry: false,
                grouping_reason: "new_root",
                diagnostic_source_run_id: None,
                interrupt_parent: false,
                follow_ups: &[],
                now,
            })
            .await?;

        store
            .persist_user_input(id, id, &["needle history".into()], now)
            .await?;
        let events = vec![
            (
                RunEvent::ModelTurnStarted {
                    retention_detached: false,
                    model_turn_id: id.into(),
                    route_id: "route".into(),
                    route_purpose: None,
                    model_display_name: None,
                    estimated_input_tokens: None,
                },
                None,
                now,
            ),
            (
                RunEvent::TargetAttemptStarted {
                    model_turn_id: id.into(),
                    attempt_id: "attempt".into(),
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
                None,
                now,
            ),
            (
                RunEvent::TargetAttemptFinished {
                    model_turn_id: id.into(),
                    attempt_id: "attempt".into(),
                    status: "completed".into(),
                    status_code: None,
                    error_code: None,
                    error: None,
                    duration_ms: 10,
                    first_token_ms: None,
                    usage: None,
                    amounts: Some(AttemptAmounts {
                        cost_basis: CostBasis::Usage,
                        cost: None,
                        billing: Some(BillingOutcome::Charged(crate::billing::Amount {
                            usd_nanos: 5,
                            custom_nanos: Some(7),
                        })),
                    }),
                },
                None,
                now,
            ),
        ];
        let (written, commit) = store
            .with_batch(true, store.persist_ordered_run_events(id, id, &events, &[]))
            .await;
        assert_eq!(written?.len(), 3);
        assert!(commit?);
        store
            .persist_client_completion(
                id,
                id,
                now,
                false,
                Some(TailSource {
                    principal: "owner",
                    last_unit_hash: "hash",
                    pending_tool_ids: &["tool".into()],
                    delivered_markers: &["marker".into()],
                    expires_at: now + 5000,
                }),
            )
            .await?;
        assert_eq!(
            store
                .pending_tool_sources("owner", Some("project"), &["tool".into()], now)
                .await?
                .len(),
            1
        );
        assert_eq!(
            store
                .delivered_marker_sources(
                    "owner",
                    Some("project"),
                    "other",
                    &["marker".into()],
                    now
                )
                .await?
                .len(),
            1
        );
        let counts:(i64,i64,i64)=sqlx::query_as("SELECT (SELECT count(*) FROM spend_ledgers WHERE spent_custom_nanos=7),(SELECT count(*) FROM stats_rollup_outbox),(SELECT coalesce(sum(cardinality(content_ids)),0)::bigint FROM observation_events)").fetch_one(&pool).await?;
        assert_eq!(counts, (3, 3, 1));
        let worker = crate::pg18::rollup_worker::StatsRollupWorker::from_pool(pool.clone());
        assert_eq!(worker.fold_once().await?, 3);
        assert_eq!(worker.fold_once().await?, 0);
        let totals: (i64, i64, i64) = sqlx::query_as(
            "SELECT request_count, upstream_request_count, billing_custom_nanos FROM usage_rollups_15m WHERE scope='global'",
        ).fetch_one(&pool).await?;
        assert_eq!(totals, (1, 1, 7));
        assert!(
            store
                .get_interaction(id, ForestQuery::default())
                .await?
                .is_some()
        );
        assert_eq!(
            store
                .query_forest(ForestQuery::default())
                .await?
                .roots
                .len(),
            1
        );
        assert_eq!(store.replay(0).await?.len(), 6);
        // 另一个写事务挡住终态的 xmin：即使只消费了短页也不能停止调度。
        let mut blocker = pool.begin().await?;
        sqlx::query("SELECT pg_current_xact_id()")
            .execute(&mut *blocker)
            .await?;
        store
            .finish_run(
                id,
                id,
                &RunOutcome {
                    client_output_committed: true,
                    delivery: None,
                    delivery_completed_at: Some(now),
                    status: "completed".into(),
                    terminal_reason: None,
                    generation_node_id: None,
                    generation_root_id: None,
                },
                now,
                false,
            )
            .await?;
        assert!(crate::history_recall::index::index_postgres(&pool, id).await?);
        blocker.rollback().await?;
        super::super::search_index_task::reconcile(
            &store,
            &stravia_runtime_contract::CancellationToken::new(),
        )
        .await?;
        let indexed:i64=sqlx::query_scalar("SELECT count(*) FROM history_search_interactions WHERE interaction_id=$1 AND merged_tokens @@ 'needle'::tsquery").bind(id).fetch_one(&pool).await?;
        assert_eq!(indexed, 1);
        store
            .reject(Rejection {
                ingress: &IngressStart {
                    id: "reject".into(),
                    method: "POST".into(),
                    path: "/".into(),
                    protocol: "http".into(),
                },
                outcome: &RejectedOutcome {
                    stage: "validation".into(),
                    code: "bad_request".into(),
                    status_code: 400,
                    failure: Some(Default::default()),
                },
                metadata: &Default::default(),
                debug_enabled: false,
                occurred_at: now,
                started_at: now - 1,
                duration_ms: 1,
            })
            .await?;
        assert_eq!(store.query_rejections(Default::default()).await?.total, 1);
        assert_eq!(store.client_errors(Default::default()).await?.total, 1);
        let rejection = store.get_rejection("reject").await?.expect("rejection");
        let detail = store
            .client_error_detail("rejection", "reject", None)
            .await?
            .expect("client error");
        assert_eq!(detail.snapshot_sequence, rejection.snapshot_sequence);
        assert_eq!(detail.events[0].kind, "request_rejected");
        assert!(detail.events[0].sequence <= detail.snapshot_sequence);
        db.cleanup().await?;
        Ok(())
    }
    #[tokio::test]
    #[ignore = "requires private PostgreSQL 18 cluster"]
    async fn pg18_recovery_keeps_interaction_owned_by_live_replica() -> anyhow::Result<()> {
        let (_cluster, db) = crate::test_db::pg18().await?;
        let pool = PgPool::from_native(db.pool().primary().clone());
        let store = ObservationStore::Postgres(pool.clone(), FlightRecorderEngine::degraded());
        admit_tool_run(&store, "owned-live", None, "owner").await?;
        let lease = db.pool().replica_lease(
            stravia_runtime_contract::replica_lease::ReplicaLeaseRegistration::new(
                crate::replica_id(),
                stravia_runtime_contract::replica_lease::ReplicaRole::Gateway,
            ),
        );
        use stravia_runtime_contract::replica_lease::ReplicaLease;
        lease.acquire().await?;
        store.recover_after_restart().await?;
        let status: String =
            sqlx::query_scalar("SELECT status FROM interaction_observations WHERE id=$1")
                .bind("owned-live")
                .fetch_one(&pool)
                .await?;
        assert_eq!(status, "running");
        store.recover_expired_replicas().await?;
        lease.release().await?;
        store.recover_expired_replicas().await?;
        let reason: String = sqlx::query_scalar(
            "SELECT terminal_reason FROM inference_run_observations WHERE interaction_id='owned-live'",
        )
        .fetch_one(&pool)
        .await?;
        assert_eq!(reason, "process_restarted");
        db.cleanup().await?;
        Ok(())
    }
    #[tokio::test]
    #[ignore = "requires private PostgreSQL 18 cluster"]
    async fn pg18_turn_start_tools_first_keeps_kind_and_content_alignment() -> anyhow::Result<()> {
        let (_cluster, db) = crate::test_db::pg18().await?;
        let pool = PgPool::from_native(db.pool().primary().clone());
        let store = ObservationStore::Postgres(pool.clone(), FlightRecorderEngine::degraded());
        admit_tool_run(&store, "tools-first-pg", None, "owner").await?;
        let turn = RunEvent::ModelTurnStarted {
            retention_detached: false,
            model_turn_id: "tools-turn".into(),
            route_id: "route".into(),
            route_purpose: None,
            model_display_name: None,
            estimated_input_tokens: None,
        };
        let events = store
            .persist_turn_start(
                "tools-first-pg",
                "tools-first-pg",
                TurnStart {
                    turn: &turn,
                    at: 2,
                    attempt: None,
                    attempt_at: 2,
                    input: Some(&["question".into()]),
                    input_at: 4,
                    tool_results: &[(
                        RunEvent::ClientToolResult {
                            tool_id: "call".into(),
                            content: serde_json::json!("result"),
                            is_error: false,
                        },
                        3,
                    )],
                    tools_first: true,
                    leading: &[],
                },
            )
            .await?
            .context("turn start missing")?;
        assert_eq!(
            events.iter().map(|e| e.kind.as_str()).collect::<Vec<_>>(),
            vec![
                "model_turn_started",
                "client_tool_result",
                "user_input_recorded"
            ]
        );
        let rows: Vec<(String, Option<String>)> = sqlx::query_as("SELECT e.kind,c.tool_id FROM observation_events e LEFT JOIN LATERAL unnest(e.tool_ids) c(tool_id) ON true WHERE e.interaction_id=$1 AND e.kind IN ('client_tool_result','user_input_recorded') ORDER BY e.sequence").bind("tools-first-pg").fetch_all(&pool).await?;
        assert_eq!(rows[0].0, "client_tool_result");
        assert_eq!(rows[0].1.as_deref(), Some("call"));
        assert_eq!(rows[1].0, "user_input_recorded");
        let ids:Vec<i64>=sqlx::query_scalar("SELECT unnest(content_ids) FROM observation_events WHERE interaction_id='tools-first-pg' ORDER BY sequence").fetch_all(&pool).await?;
        assert_eq!(ids.len(), 2);
        let owners = ["tools-first-pg".to_owned()];
        let visible = store.observation_contents(&ids, &owners, None).await?;
        assert_eq!(visible.len(), 2);
        assert_eq!(visible[0].owners, owners);
        assert_eq!(visible[0].content.body, serde_json::json!("result"));
        assert_eq!(visible[1].content.body, serde_json::json!("question"));
        assert!(
            store
                .observation_contents(&ids, &["unrelated".into()], None)
                .await?
                .is_empty()
        );
        assert!(
            store
                .observation_contents(&ids, &owners, Some("unrelated"))
                .await?
                .is_empty()
        );
        db.cleanup().await?;
        Ok(())
    }
    #[tokio::test]
    #[ignore = "requires private PostgreSQL 18 cluster"]
    async fn pg18_usage_confirmed_handles_timestamptz_before_and_after_finish() -> anyhow::Result<()>
    {
        let (_cluster, db) = crate::test_db::pg18().await?;
        let pool = PgPool::from_native(db.pool().primary().clone());
        let store = ObservationStore::Postgres(pool, FlightRecorderEngine::degraded());
        admit_tool_run(&store, "usage-times", None, "owner").await?;
        let turn = RunEvent::ModelTurnStarted {
            retention_detached: false,
            model_turn_id: "usage-turn".into(),
            route_id: "route".into(),
            route_purpose: None,
            model_display_name: None,
            estimated_input_tokens: None,
        };
        store
            .persist_run_event("usage-times", "usage-times", &turn, 1)
            .await?;
        let started = RunEvent::TargetAttemptStarted {
            model_turn_id: "usage-turn".into(),
            attempt_id: "usage-attempt".into(),
            target_id: "target".into(),
            backend_kind: crate::types::BackendKind::Provider,
            provider_id: Some("provider".into()),
            provider_name: Some("provider".into()),
            worker_id: None,
            worker_name: None,
            engine_id: None,
            upstream_model: "model".into(),
            protocol: "responses".into(),
            route_purpose: None,
            upstream_url: "http://localhost".into(),
            cost_basis: None,
        };
        store
            .persist_run_event("usage-times", "usage-times", &started, 2)
            .await?;
        let usage = || RunEvent::UsageConfirmed {
            model_turn_id: "usage-turn".into(),
            attempt_id: "usage-attempt".into(),
            usage: ConfirmedUsage {
                input_tokens: Some(3),
                output_tokens: Some(2),
                ..Default::default()
            },
        };
        store
            .persist_run_event("usage-times", "usage-times", &usage(), 3)
            .await?;
        let finished = RunEvent::TargetAttemptFinished {
            model_turn_id: "usage-turn".into(),
            attempt_id: "usage-attempt".into(),
            status: "completed".into(),
            status_code: None,
            error_code: None,
            error: None,
            duration_ms: 1,
            first_token_ms: None,
            usage: None,
            amounts: None,
        };
        store
            .persist_run_event("usage-times", "usage-times", &finished, 4)
            .await?;
        store
            .persist_run_event("usage-times", "usage-times", &usage(), 5)
            .await?;
        db.cleanup().await?;
        Ok(())
    }

    const SQLITE_TOOL_RUN_STARTED_AT: i64 = 1;

    async fn admit_tool_run(
        store: &ObservationStore,
        id: &str,
        parent: Option<&str>,
        principal: &str,
    ) -> anyhow::Result<()> {
        let now = match store {
            ObservationStore::Postgres(..) => chrono::Utc::now().timestamp_millis(),
            ObservationStore::Sqlite(..) => SQLITE_TOOL_RUN_STARTED_AT,
        };
        admit_tool_run_at(store, id, parent, principal, now).await
    }

    #[tokio::test]
    #[ignore = "requires private PostgreSQL 18 cluster with capacity for 800 days"]
    async fn pg18_gap_and_search_lock_only_selected_leaves() -> anyhow::Result<()> {
        use super::super::search_index_task::{behind_postgres, reconcile, reconcile_sql};
        let (_cluster, db) = crate::test_db::pg18().await?;
        let pool = PgPool::from_native(db.pool().primary().clone());
        let store = ObservationStore::Postgres(pool.clone(), FlightRecorderEngine::degraded());
        let today = chrono::Utc::now().date_naive();
        let first = today - chrono::Days::new(799);
        let maintainer = db.pool().partition_maintainer();
        for spec in &stravia_db::PartitionMaintenancePlan::ce_default().daily_specs {
            let last = if matches!(
                spec.parent_table,
                "interaction_observations" | "history_search_interactions"
            ) {
                today
            } else {
                first
            };
            maintainer
                .ensure_daily_partitions(spec, first, last)
                .await?;
        }
        for (id, day) in [("old", first), ("new", today)] {
            admit_tool_run_at(
                &store,
                id,
                None,
                "alice",
                day.and_hms_opt(1, 0, 0)
                    .unwrap()
                    .and_utc()
                    .timestamp_millis(),
            )
            .await?;
        }
        const LEAVES: &str = "SELECT count(*) FROM pg_locks l JOIN pg_class c ON c.oid=l.relation WHERE pid=pg_backend_pid() AND c.relispartition AND c.relkind='r'";
        let mut tx = pool.begin().await?;
        gap_postgres(&mut tx, Some(first), "old").await?;
        let locks: i64 = sqlx::query_scalar(LEAVES).fetch_one(&mut *tx).await?;
        assert_eq!(locks, 1);
        let marked: bool = sqlx::query_scalar("SELECT observation_gap FROM interaction_observations WHERE partition_day=$1 AND id='old'").bind(first).fetch_one(&mut *tx).await?;
        assert!(marked);
        tx.commit().await?;
        // 持久化重试先纠正错误提示，后续重复标记也只锁定真实分区。
        partition::HINTS
            .scope(Default::default(), async {
                partition::remember("new", first);
                assert!(store.mark_observation_gap("new").await?);
                assert_eq!(partition::candidates("new").next(), Some(Some(today)));
                let (writes, commit) = store
                    .with_batch(false, async {
                        for _ in 0..7 {
                            assert!(store.mark_observation_gap("new").await?);
                        }
                        let locks: i64 = pg_read!(pool, |conn| {
                            sqlx::query_scalar(LEAVES).fetch_one(conn).await?
                        });
                        assert_eq!(locks, 1);
                        Ok::<_, anyhow::Error>(())
                    })
                    .await;
                writes?;
                assert!(commit?);
                Ok::<_, anyhow::Error>(())
            })
            .await?;
        let mut tx = pool.begin().await?;
        let sql = reconcile_sql(true);
        for _ in 0..7 {
            assert_eq!(
                behind_postgres(&mut tx, &sql, "", 32, first).await?,
                ["old"]
            );
        }
        let locks: i64 = sqlx::query_scalar(LEAVES).fetch_one(&mut *tx).await?;
        assert!(locks <= 5, "unexpected sibling locks: {locks}");
        tx.commit().await?;
        let cancellation = stravia_runtime_contract::CancellationToken::new();
        reconcile(&store, &cancellation).await?;
        reconcile(&store, &cancellation).await?;
        let ids: Vec<String> = sqlx::query_scalar(
            "SELECT interaction_id FROM history_search_interactions ORDER BY partition_day",
        )
        .fetch_all(&pool)
        .await?;
        assert_eq!(ids, ["old", "new"]);
        db.cleanup().await?;
        Ok(())
    }

    #[tokio::test]
    #[ignore = "requires private PostgreSQL 18 cluster"]
    async fn pg18_search_index_task_reconciles_historical_days() -> anyhow::Result<()> {
        let (_cluster, db) = crate::test_db::pg18().await?;
        let pool = PgPool::from_native(db.pool().primary().clone());
        let store = ObservationStore::Postgres(pool.clone(), FlightRecorderEngine::degraded());
        let today = chrono::Utc::now().date_naive();
        let old = today - chrono::Days::new(30);
        let maintainer = db.pool().partition_maintainer();
        for spec in &stravia_db::PartitionMaintenancePlan::ce_default().daily_specs {
            maintainer.ensure_daily_partitions(spec, old, old).await?;
        }
        for (id, day) in [("past", old), ("today", today)] {
            admit_tool_run_at(
                &store,
                id,
                None,
                "alice",
                day.and_hms_opt(0, 0, 0)
                    .unwrap()
                    .and_utc()
                    .timestamp_millis(),
            )
            .await?;
        }
        super::super::search_index_task::reconcile(
            &store,
            &stravia_runtime_contract::CancellationToken::new(),
        )
        .await?;
        let ids: Vec<String> = sqlx::query_scalar(
            "SELECT interaction_id FROM history_search_interactions ORDER BY partition_day",
        )
        .fetch_all(&pool)
        .await?;
        assert_eq!(ids, ["past", "today"]);
        db.cleanup().await?;
        Ok(())
    }

    #[tokio::test]
    #[ignore = "requires private PostgreSQL 18 cluster"]
    async fn pg18_events_prune_siblings_and_recheck_stale_partition_hints() -> anyhow::Result<()> {
        let (_cluster, db) = crate::test_db::pg18().await?;
        let pool = PgPool::from_native(db.pool().primary().clone());
        let store = ObservationStore::Postgres(pool.clone(), FlightRecorderEngine::degraded());
        let id = "partition-route";
        partition::HINTS.scope(Default::default(), async {
            admit_tool_run(&store, id, None, "alice").await?;
            let day: NaiveDate = sqlx::query_scalar("SELECT partition_day FROM interaction_observations WHERE id=$1").bind(id).fetch_one(&pool).await?;
            let tomorrow = day.succ_opt().unwrap();
            let after_midnight = tomorrow.and_hms_opt(0,0,1).unwrap().and_utc().timestamp_millis();
            let content = RunEvent::ClientVisibleContent {
                text: "cross midnight".into(), parts: Vec::new(), block_id: "partition:item:0".into(), item: Value::Null, complete: true,
            };
            let (writes, commit) = store.with_batch(true, async {
                for _ in 0..7 {
                    store.persist_run_event(id, id, &content, after_midnight).await?;
                }
                let locked: Vec<String> = pg_read!(pool, |conn| {
                    sqlx::query_scalar("SELECT c.relname::text FROM pg_locks l JOIN pg_class c ON c.oid=l.relation
                        JOIN pg_inherits h ON h.inhrelid=c.oid WHERE l.pid=pg_backend_pid()
                        AND h.inhparent IN ('interaction_observations'::regclass,'inference_run_observations'::regclass,'observation_events'::regclass)
                        AND right(c.relname,8)<>to_char($1::date,'YYYYMMDD')")
                        .bind(day).fetch_all(conn).await?
                });
                assert!(locked.is_empty(), "unexpected sibling locks: {locked:?}");
                Ok::<_, anyhow::Error>(())
            }).await;
            writes?;
            commit?;
            partition::remember(id, tomorrow);
            store.persist_run_event(id, id, &content, after_midnight + 1).await?;
            // 首批事件与新正文同事务，必须先跨过集群 xmin，历史消费者才可见。
            crate::content_store::postgres::wait_for_fixture_watermark(&pool).await?;
            partition::remember(id, tomorrow);
            crate::history_recall::index::index_postgres(&pool, id).await?;
            let counts: (i64,i64) = sqlx::query_as("SELECT (SELECT count(*) FROM observation_events WHERE partition_day=$1 AND run_id=$2 AND kind='client_visible_content'), (SELECT count(*) FROM history_search_interactions WHERE partition_day=$1 AND interaction_id=$2)").bind(day).bind(id).fetch_one(&pool).await?;
            assert_eq!(counts, (8,1));
            // 已有索引变为不可检索时仍能取回真实分区，纠正陈旧路由并清理两表。
            sqlx::query("UPDATE inference_run_observations SET ingress_protocol='cli' WHERE id=$1 AND partition_day=$2")
                .bind(id).bind(day).execute(&pool).await?;
            partition::remember(id, tomorrow);
            assert!(!crate::history_recall::index::index_postgres(&pool, id).await?);
            assert_eq!(partition::candidates(id).next(), Some(Some(day)));
            let remaining: bool = sqlx::query_scalar("SELECT EXISTS(SELECT FROM history_search_interactions WHERE interaction_id=$1) OR EXISTS(SELECT FROM history_search_segments WHERE interaction_id=$1)")
                .bind(id).fetch_one(&pool).await?;
            assert!(!remaining);
            Ok::<_, anyhow::Error>(())
        }).await?;
        db.cleanup().await?;
        Ok(())
    }

    #[tokio::test]
    #[ignore = "requires private PostgreSQL 18 cluster"]
    async fn pg18_protected_digests_recheck_partial_hits_without_cross_day_sequence_matches()
    -> anyhow::Result<()> {
        let (_cluster, db) = crate::test_db::pg18().await?;
        let pool = PgPool::from_native(db.pool().primary().clone());
        let store = ObservationStore::Postgres(pool.clone(), FlightRecorderEngine::degraded());
        let today = chrono::Utc::now().date_naive();
        let old = today.pred_opt().unwrap();
        partition::HINTS.scope(Default::default(), async {
            let mut digests = Vec::new();
            for (day, id, text) in [(old, "owner", "first"), (today, "owner", "second"), (today, "other", "unprotected")] {
                let at = day.and_hms_opt(0,0,1).unwrap().and_utc().timestamp_millis();
                admit_tool_run_at(&store, id, None, "alice", at).await?;
                store.persist_run_event(id, id, &RunEvent::ClientVisibleContent {
                    text: text.into(), parts: Vec::new(), block_id: "block:item:0".into(), item: Value::Null, complete: true,
                }, at+1).await?;
                let (seq, bytes): (i64, Vec<u8>) = sqlx::query_as("SELECT e.sequence,c.digest FROM observation_events e
                    CROSS JOIN LATERAL unnest(e.content_ids) cid JOIN contents c ON c.id=cid
                    WHERE e.partition_day=$1 AND e.interaction_id=$2 AND e.kind='client_visible_content'")
                    .bind(day).bind(id).fetch_one(&pool).await?;
                digests.push(<[u8;32]>::try_from(bytes).unwrap());
                if id == "other" {
                    // 另一日同序号的事件本身没有引用，不能把它当成 owner 的保护。
                    sqlx::query("INSERT INTO observation_events(partition_day,sequence,occurred_at,interaction_id,kind)
                        OVERRIDING SYSTEM VALUE VALUES($1,$2,now(),'owner','run_admitted')")
                        .bind(old).bind(seq).execute(&pool).await?;
                }
            }
            let expected = HashSet::from([super::super::hex(&digests[0]), super::super::hex(&digests[1])]);
            for hint in [today, old, today.succ_opt().unwrap()] {
                partition::remember("owner", hint);
                assert_eq!(store.content_digests_protected_by_interaction("owner", &digests).await?, expected);
            }
            Ok::<_, anyhow::Error>(())
        }).await?;
        db.cleanup().await?;
        Ok(())
    }

    #[tokio::test]
    #[ignore = "requires private PostgreSQL 18 cluster"]
    async fn pg18_attribution_rechecks_days_and_publishes_only_committed_routes()
    -> anyhow::Result<()> {
        let (_cluster, db) = crate::test_db::pg18().await?;
        let pool = PgPool::from_native(db.pool().primary().clone());
        let store = ObservationStore::Postgres(pool.clone(), FlightRecorderEngine::degraded());
        // 固定跨年边界，模拟两天均有真实写入时已预建的日分区和统计月分区。
        let now = chrono::TimeZone::with_ymd_and_hms(&chrono::Utc, 2027, 1, 1, 12, 0, 0).unwrap();
        let today = now.date_naive();
        let old = today.pred_opt().unwrap();
        let maintainer = db.pool().partition_maintainer();
        let plan = stravia_db::PartitionMaintenancePlan::ce_default();
        for spec in &plan.daily_specs {
            maintainer.ensure_daily_partitions(spec, old, today).await?;
        }
        for spec in &plan.monthly_specs {
            if matches!(spec.parent_table, "usage_rollups_15m" | "model_rollups_15m") {
                maintainer
                    .ensure_monthly_partitions(spec, old.and_time(now.time()).and_utc())
                    .await?;
            }
        }
        let id = "same-run";
        let key = ("alice".to_owned(), "old-node".to_owned());
        let outcome = |node: &str| RunOutcome {
            client_output_committed: true,
            delivery: None,
            delivery_completed_at: None,
            status: "completed".into(),
            terminal_reason: None,
            generation_node_id: Some(node.into()),
            generation_root_id: None,
        };
        partition::HINTS.scope(Default::default(), async {
            let at = old.and_hms_opt(1, 0, 0).unwrap().and_utc().timestamp_millis();
            admit_tool_run_at(&store, id, None, "alice", at).await?;
            persist_tail(&store, id, "alice", "old", &[]).await?;
            let lookup = || store.tail_generation_node(id, "alice", id, Some(old));
            assert_eq!(lookup().await?, None);
            let (writes, commit) = store.with_batch(false, async {
                store.finish_run(id, id, &outcome("old-node"), at+2, false).await?;
                assert_eq!(lookup().await?.as_deref(), Some("old-node"));
                assert_eq!(store.observed_generation_parent("old-node", "alice").await?.unwrap().partition_day, Some(old));
                assert_eq!(partition::generation_day(&key), None);
                pg_write!(pool, |tx| {
                    sqlx::raw_sql("CREATE TEMP TABLE reject_route (v int UNIQUE DEFERRABLE INITIALLY DEFERRED) ON COMMIT DROP; INSERT INTO reject_route VALUES (1),(1)")
                        .execute(&mut *tx).await?;
                    Ok(())
                })
            }).await;
            writes?;
            let error = commit.expect_err("deferred uniqueness must reject the batch");
            assert!(error.downcast_ref::<sqlx::Error>().and_then(sqlx::Error::as_database_error).is_some_and(|e| e.is_unique_violation()));
            assert_eq!(partition::generation_day(&key), None);
            assert_eq!(lookup().await?, None);
            assert!(store.observed_generation_parent("old-node", "alice").await?.is_none());
            let (write, commit) = store.with_batch(false, store.finish_run(id, id, &outcome("old-node"), at+2, false)).await;
            write?;
            assert!(commit?);
            assert_eq!(partition::generation_day(&key), Some(old));
            admit_tool_run_at(&store, id, None, "bob", now.timestamp_millis()).await?;
            persist_tail(&store, id, "bob", "new", &[]).await?;
            store.finish_run(id, id, &outcome("new-node"), now.timestamp_millis()+2, false).await?;
            let current = || store.tail_generation_node(id, "bob", id, Some(today));
            assert_eq!(current().await?.as_deref(), Some("new-node"));
            assert_eq!(lookup().await?.as_deref(), Some("old-node"));
            assert_eq!(store.tail_generation_node(id, "alice", "other", Some(old)).await?, None);
            assert_eq!(store.tail_generation_node(id, "bob", id, Some(old)).await?, None);
            assert!(store.observed_generation_parent("old-node", "bob").await?.is_none());
            partition::remember_generation(key.clone(), today);
            let (parent, read) = store.with_batch(false, store.observed_generation_parent("old-node", "alice")).await;
            assert!(!read?);
            assert_eq!(parent?.unwrap().partition_day, Some(old));
            assert_eq!(partition::generation_day(&key), Some(old));
            // 生产清理要求先结清归属日的统计 outbox，不能绕过 detach 守卫。
            let worker = crate::pg18::rollup_worker::StatsRollupWorker::from_pool(pool.clone());
            assert!(worker.fold_once().await? > 0);
            let removed = maintainer.drop_history_day(old, now, std::time::Duration::from_secs(10)).await?;
            assert_eq!(removed.unwrap().0, [id]);
            assert_eq!(lookup().await?, None);
            assert!(store.observed_generation_parent("old-node", "alice").await?.is_none());
            assert_eq!(current().await?.as_deref(), Some("new-node"));
            Ok::<_, anyhow::Error>(())
        }).await?;
        db.cleanup().await?;
        Ok(())
    }

    #[tokio::test]
    #[ignore = "requires private PostgreSQL 18 cluster"]
    async fn pg18_admission_routes_publish_only_after_commit() -> anyhow::Result<()> {
        let (_cluster, db) = crate::test_db::pg18().await?;
        let pool = PgPool::from_native(db.pool().primary().clone());
        let store = ObservationStore::Postgres(pool.clone(), FlightRecorderEngine::degraded());
        let day = chrono::Utc::now().date_naive();
        let tomorrow = day.succ_opt().unwrap();
        let midnight = tomorrow
            .and_hms_opt(0, 0, 0)
            .unwrap()
            .and_utc()
            .timestamp_millis();
        let id = "before-midnight";
        partition::HINTS.scope(Default::default(), async {
            // 让错误发生在 COMMIT 而不是命令内，以覆盖批提交失败路径。
            let (writes, commit) = store.with_batch(false, async {
                admit_tool_run_at(&store, id, None, "alice", midnight - 1).await?;
                assert_eq!(write_candidates(id).next(), Some(Some(day)));
                assert_eq!(partition::candidates(id).next(), Some(None));
                pg_write!(pool, |tx| {
                    sqlx::raw_sql("CREATE TEMP TABLE reject_commit (v int UNIQUE DEFERRABLE INITIALLY DEFERRED) ON COMMIT DROP; INSERT INTO reject_commit VALUES (1),(1)")
                        .execute(&mut *tx).await?;
                    Ok(())
                })
            }).await;
            writes?;
            let error = commit.expect_err("deferred uniqueness must reject the batch");
            assert!(error.downcast_ref::<sqlx::Error>().and_then(sqlx::Error::as_database_error).is_some_and(|e| e.is_unique_violation()));
            assert_eq!(partition::candidates(id).next(), Some(None));
            let (writes, commit) = store.with_batch(false, async {
                admit_tool_run_at(&store, id, None, "alice", midnight - 1).await?;
                assert!(store.finalize_activity(id, id, midnight).await?.is_none());
                admit_new_user_after_receipt(&store, id, midnight).await?;
                let days: Vec<String> = pg_read!(pool, |conn| {
                    sqlx::query_scalar("SELECT DISTINCT right(c.relname,8) FROM pg_locks l JOIN pg_class c ON c.oid=l.relation JOIN pg_inherits h ON h.inhrelid=c.oid WHERE l.pid=pg_backend_pid() AND h.inhparent IN ('interaction_observations'::regclass,'inference_run_observations'::regclass) ORDER BY 1")
                        .fetch_all(conn).await?
                });
                assert_eq!(days, [day.format("%Y%m%d").to_string(), tomorrow.format("%Y%m%d").to_string()]);
                Ok::<_,anyhow::Error>(())
            }).await;
            writes?;
            assert!(commit?);
            assert_eq!(partition::candidates(id).next(), Some(Some(day)));
            let child = format!("{id}-new-user");
            let root: String = sqlx::query_scalar("SELECT root_id FROM interaction_observations WHERE id=$1 AND partition_day=$2")
                .bind(&child).bind(tomorrow).fetch_one(&pool).await?;
            assert_eq!(root, id);
            let (result, commit) = store.with_batch(false,store.finalize_activity(&child,&child,midnight)).await;
            assert!(result?.is_none());
            assert!(!commit?, "inactive read must not open a batch write");
            Ok::<_,anyhow::Error>(())
        }).await?;
        // 调用方给定的交互 ID 即使没有父 Run，也能在无提示的情况下跨日复用。
        admit_waiting_scenario_run(&store, id, "sibling", None).await?;
        let sibling: NaiveDate = sqlx::query_scalar(
            "SELECT partition_day FROM inference_run_observations WHERE id='sibling'",
        )
        .fetch_one(&pool)
        .await?;
        assert_eq!(sibling, day);
        db.cleanup().await?;
        Ok(())
    }

    #[tokio::test]
    #[ignore = "requires private PostgreSQL 18 cluster"]
    async fn pg18_cross_midnight_lineage_survives_detach_but_not_row_deletion() -> anyhow::Result<()>
    {
        let (_cluster, db) = crate::test_db::pg18().await?;
        let pool = PgPool::from_native(db.pool().primary().clone());
        let store = ObservationStore::Postgres(pool.clone(), FlightRecorderEngine::degraded());
        let maintainer = db.pool().partition_maintainer();
        let plan = stravia_db::PartitionMaintenancePlan::ce_default();
        let midnight = 1_706_745_600_000;
        let day = chrono::DateTime::from_timestamp_millis(midnight - 1)
            .unwrap()
            .date_naive();
        for spec in &plan.daily_specs {
            maintainer
                .ensure_daily_partitions(spec, day, day.succ_opt().unwrap())
                .await?;
        }
        for spec in &plan.monthly_specs {
            maintainer
                .ensure_monthly_partitions(spec, day.and_hms_opt(0, 0, 0).unwrap().and_utc())
                .await?;
        }
        for action in ["expire", "clear", "detach"] {
            let child = format!("child-{action}");
            admit_tool_run_at(&store, action, None, "alice", midnight - 1).await?;
            let handoff = RunEvent::ClientToolHandoff {
                tool_id: "probe".into(),
                name: "tool".into(),
                input: None,
            };
            let result = RunEvent::ClientToolResult {
                tool_id: "probe".into(),
                content: Value::String("same".into()),
                is_error: false,
            };
            store
                .persist_run_event(action, action, &handoff, midnight - 1)
                .await?;
            store
                .persist_tool_results(action, action, &[(result.clone(), midnight - 1)])
                .await?;
            admit_tool_run_at(&store, &child, Some(action), "alice", midnight).await?;
            let saved_day: Option<chrono::NaiveDate> = sqlx::query_scalar(
                "SELECT parent_partition_day FROM inference_run_observations WHERE id=$1",
            )
            .bind(&child)
            .fetch_one(&pool)
            .await?;
            assert_eq!(saved_day, Some(day));
            // 文本命中应有完整摘要，不能因 scope 连接失败而回读正文。
            let rows = pg_read!(pool, |conn| {
                postgres_tool_lineage(conn, &child, &child, &["probe"], day.succ_opt().unwrap())
                    .await?
            });
            assert_eq!(rows.len(), 1);
            assert_eq!(rows[0].raw_len, Some(4));
            assert_eq!(rows[0].digest.as_ref().map(Vec::len), Some(32));
            assert_eq!(
                crate::content_store::format_from_code(i64::from(rows[0].format.unwrap())),
                Some(ContentFormat::Text)
            );
            if action == "clear" {
                sqlx::query(
                    "UPDATE inference_run_observations SET parent_partition_day=NULL WHERE id=$1",
                )
                .bind(&child)
                .execute(&pool)
                .await?;
            }
            assert!(
                store
                    .filter_client_tool_results(&child, &child, vec![result.clone()], midnight)
                    .await?
                    .is_empty()
            );
            let parent = || {
                sqlx::query_scalar::<_,Option<String>>("SELECT parent_run_id FROM inference_run_observations WHERE id=$1 AND partition_day='2024-02-01'").bind(&child).fetch_one(&pool)
            };
            assert_eq!(parent().await?.as_deref(), Some(action));
            sqlx::query("UPDATE interaction_observations SET status='completed' WHERE id=$1")
                .bind(action)
                .execute(&pool)
                .await?;
            match action {
                "expire" => {
                    store.purge_expired_batch(midnight - 1).await?;
                }
                "clear" => {
                    assert_eq!(store.purge_clear_rows().await?.0, [action]);
                }
                _ => {
                    // 准入会写统计 outbox，摘分区前必须先按生产路径完成折叠。
                    let worker =
                        crate::pg18::rollup_worker::StatsRollupWorker::new(db.pool().clone());
                    assert!(worker.fold_once().await? > 0);
                    for table in &plan.daily_detach_order {
                        maintainer
                            .detach_and_drop_partition_concurrently(
                                table,
                                &format!("{table}_p20240131"),
                            )
                            .await?;
                    }
                }
            }
            assert_eq!(
                parent().await?.as_deref(),
                (action == "detach").then_some(action)
            );
            assert_eq!(
                store
                    .filter_client_tool_results(&child, &child, vec![result], midnight)
                    .await?
                    .len(),
                1
            );
        }
        Ok(())
    }

    #[tokio::test]
    #[ignore = "requires private PostgreSQL 18 cluster"]
    async fn pg18_tool_tip_falls_back_after_concurrent_fork() -> anyhow::Result<()> {
        let (_cluster, db) = crate::test_db::pg18().await?;
        let pool = PgPool::from_native(db.pool().primary().clone());
        let store = ObservationStore::Postgres(pool.clone(), FlightRecorderEngine::degraded());
        let now = chrono::Utc::now();
        let day = now.date_naive();
        let now = now.timestamp_millis();
        let mut reader = pool.acquire().await?;
        for depth in [1, 1000] {
            let iid = format!("line-{depth}");
            let root = format!("{iid}-1");
            let tip = format!("{iid}-{depth}");
            admit_tool_run_in(&store, &iid, &root, None, "alice", now).await?;
            let handoff = RunEvent::ClientToolHandoff {
                tool_id: "early".into(),
                name: "tool".into(),
                input: None,
            };
            store.persist_run_event(&iid, &root, &handoff, now).await?;
            if depth > 1 {
                // 批量填入中间节点，首轮 handoff 仍是唯一的有效证据。
                sqlx::query("WITH chain AS (
                    INSERT INTO inference_run_observations(partition_day,id,interaction_id,parent_run_id,parent_partition_day,ingress_protocol,route_id,status,debug_enabled,started_at,last_active_at)
                    SELECT $1,$2||'-'||n,$2,$2||'-'||(n-1),$1,'responses','route','completed',false,now(),now() FROM generate_series(2,$3) n)
                    UPDATE interaction_observations SET tool_lineage_tip=$4 WHERE partition_day=$1 AND id=$2")
                    .bind(day).bind(&iid).bind(depth).bind(&tip).execute(&pool).await?;
            }
            let tools = ["early"];
            let hint = locate_postgres_run(&mut reader, &tip, None, day)
                .await?
                .unwrap();
            assert!(hint.is_linear_tip);
            let expected = postgres_tool_lineage(&mut reader, &tip, &iid, &tools, day).await?;
            assert_eq!(expected.len(), 1);
            assert!(expected[0].called);
            assert!(
                postgres_tool_lineage(&mut reader, &tip, &iid, &["absent"], day)
                    .await?
                    .is_empty()
            );
            // 保持 reader 连接，另一连接在定位和实际查询之间提交兄弟分支及其结果。
            let sibling = format!("fork-{depth}");
            admit_tool_run_in(
                &store,
                &iid,
                &sibling,
                (depth > 1).then_some(root.as_str()),
                "alice",
                now,
            )
            .await?;
            let result = RunEvent::ClientToolResult {
                tool_id: "early".into(),
                content: Value::String("other".into()),
                is_error: false,
            };
            store
                .persist_tool_results(&iid, &sibling, &[(result, now)])
                .await?;
            let current = locate_postgres_run(&mut reader, &tip, None, day)
                .await?
                .unwrap();
            assert!(!current.is_linear_tip);
            let fallback = postgres_tool_segment(&mut reader, &tip, &hint, None, &tools).await?;
            assert_eq!(fallback, expected);
            assert_eq!(
                postgres_tool_segment(&mut reader, &tip, &hint, None, &["early", "absent"]).await?,
                expected
            );
            assert_eq!(
                fallback,
                postgres_tool_segment(&mut reader, &tip, &current, None, &tools).await?
            );
        }
        Ok(())
    }

    #[tokio::test]
    #[ignore = "requires private PostgreSQL 18 cluster"]
    async fn pg18_tool_run_day_is_not_published_on_batch_rollback() -> anyhow::Result<()> {
        let (_cluster, db) = crate::test_db::pg18().await?;
        let pool = PgPool::from_native(db.pool().primary().clone());
        let store = ObservationStore::Postgres(pool.clone(), FlightRecorderEngine::degraded());
        let run = "rollback-tool-day";
        let now = chrono::Utc::now();
        let previous = now.date_naive().pred_opt();
        *run_day_slot(run).lock() = previous;
        let (commands, commit) = store.with_batch(false, async {
            admit_tool_run_at(&store,run,None,"alice",now.timestamp_millis()).await?;
            assert_eq!(*run_day_slot(run).lock(),previous);
            pg_write!(pool, |tx| {
                sqlx::query("CREATE TEMP TABLE deferred_failure(id int PRIMARY KEY, parent int REFERENCES deferred_failure(id) DEFERRABLE INITIALLY DEFERRED) ON COMMIT DROP").execute(&mut *tx).await?;
                sqlx::query("INSERT INTO deferred_failure VALUES (1,2)").execute(&mut *tx).await?;
                Ok(())
            })
        }).await;
        commands?;
        assert!(commit.unwrap_err().to_string().contains("deferred_failure"));
        assert_eq!(*run_day_slot(run).lock(), previous);
        let (command, commit) = store
            .with_batch(
                false,
                admit_tool_run_at(&store, run, None, "alice", now.timestamp_millis()),
            )
            .await;
        command?;
        assert!(commit?);
        assert_eq!(*run_day_slot(run).lock(), Some(now.date_naive()));
        Ok(())
    }

    #[tokio::test]
    #[ignore = "requires private PostgreSQL 18 cluster"]
    async fn pg18_tool_tip_reads_committed_history_and_rejects_siblings() -> anyhow::Result<()> {
        let (_cluster, db) = crate::test_db::pg18().await?;
        let pool = PgPool::from_native(db.pool().primary().clone());
        let store = ObservationStore::Postgres(pool.clone(), FlightRecorderEngine::degraded());
        let now = chrono::Utc::now();
        let day = now.date_naive();
        let now = now.timestamp_millis();
        let call = RunEvent::ClientToolHandoff {
            tool_id: "early".into(),
            name: "tool".into(),
            input: None,
        };
        let result = RunEvent::ClientToolResult {
            tool_id: "early".into(),
            content: Value::String("same".into()),
            is_error: false,
        };
        admit_tool_run_at(&store, "root", None, "alice", now).await?;
        store.persist_run_event("root", "root", &call, now).await?;
        admit_tool_run_in(&store, "root", "tip", Some("root"), "alice", now).await?;
        store
            .persist_tool_results("root", "tip", &[(result.clone(), now)])
            .await?;
        sqlx::query(
            "UPDATE inference_run_observations SET status='waiting_client' WHERE id='root'",
        )
        .execute(&pool)
        .await?;
        // 即使事件级 ID 匹配，也必须以该事件的工具子项为准。
        let updated = sqlx::query("UPDATE observation_events SET tool_id='shadow' WHERE interaction_id='root' AND kind='client_tool_result'")
            .execute(&pool)
            .await?;
        assert_eq!(updated.rows_affected(), 1);
        pg_read!(&pool, |conn| {
            let evidence = client_tool_evidence_postgres(conn, "root", day).await?;
            assert!(resolved_evidence(&evidence).contains("root"));
            let rows = postgres_tool_lineage(conn, "tip", "root", &["early"], day).await?;
            assert_eq!(rows.len(), 1);
            let batch = ["early", "shadow", "early", "absent"];
            assert_eq!(
                postgres_tool_lineage(conn, "tip", "root", &batch, day).await?,
                rows
            );
            assert!(
                rows[0].called
                    && rows[0].digest.is_some()
                    && rows[0].format.is_some()
                    && rows[0].raw_len == Some(4)
            );
        });
        // 破坏测试库中的正文：若回表读取，解码失败或不再相等。
        assert_eq!(sqlx::query("UPDATE contents SET body='\\x00' WHERE id IN (SELECT t.content_id FROM observation_events e CROSS JOIN LATERAL unnest(e.content_ids,e.tool_ids) t(content_id,tool_id) WHERE t.tool_id='early')").execute(&pool).await?.rows_affected(),1);
        let filter = || store.filter_client_tool_results("root", "tip", vec![result.clone()], now);
        assert!(filter().await?.is_empty());
        // 另一连接迟到的重新调用仅在提交后可见；不能复用旧结果。
        let mut tx = pool.begin().await?;
        sqlx::query("INSERT INTO observation_events(partition_day,sequence,occurred_at,interaction_id,run_id,kind,tool_id) OVERRIDING SYSTEM VALUE SELECT $1,max(sequence)+1,now(),'root','root','client_tool_handoff','early' FROM observation_events").bind(day).execute(&mut *tx).await?;
        assert!(filter().await?.is_empty());
        tx.commit().await?;
        assert_eq!(filter().await?.len(), 1);
        pg_read!(&pool, |conn| {
            let evidence = client_tool_evidence_postgres(conn, "root", day).await?;
            assert!(!resolved_evidence(&evidence).contains("root"));
        });
        sqlx::query("DELETE FROM observation_events WHERE sequence=(SELECT max(sequence) FROM observation_events)").execute(&pool).await?;
        assert!(filter().await?.is_empty());
        admit_tool_run_in(&store, "root", "fork", Some("root"), "alice", now).await?;
        assert_eq!(
            store
                .filter_client_tool_results("root", "fork", vec![result.clone()], now)
                .await?
                .len(),
            1
        );
        assert!(filter().await?.is_empty());
        admit_tool_run_at(&store, "foreign", Some("tip"), "bob", now).await?;
        assert_eq!(
            store
                .filter_client_tool_results("foreign", "foreign", vec![result], now)
                .await?
                .len(),
            1
        );
        Ok(())
    }

    async fn admit_tool_run_at(
        store: &ObservationStore,
        id: &str,
        parent: Option<&str>,
        principal: &str,
        now: i64,
    ) -> anyhow::Result<()> {
        admit_tool_run_in(store, id, id, parent, principal, now).await
    }

    async fn admit_tool_run_in(
        store: &ObservationStore,
        interaction_id: &str,
        id: &str,
        parent: Option<&str>,
        principal: &str,
        now: i64,
    ) -> anyhow::Result<()> {
        store
            .admit_assigned(Admission {
                metadata: None,
                start: &RunStart {
                    id: id.into(),
                    principal: principal.into(),
                    api_key_id: None,
                    api_key_name: None,
                    route_id: "route".into(),
                    model_display_name: None,
                    ingress_protocol: "responses".into(),
                },
                interaction_id,
                generation_root_id: None,
                generation_parent_id: None,
                has_new_user: true,
                ingress_received_at: now,
                parent_run_id: parent,
                parent_interaction_id: None,
                debug_enabled: false,
                inferred_retry: false,
                grouping_reason: "new_root",
                diagnostic_source_run_id: None,
                interrupt_parent: false,
                follow_ups: &[],
                now,
            })
            .await?;
        Ok(())
    }

    /// 尾源随客户端交付事务落盘；这里的 Run 以 `run_id` 同名的交互承载。
    async fn persist_tail_with_markers(
        store: &ObservationStore,
        run: &str,
        principal: &str,
        hash: &str,
        pending: &[String],
        markers: &[String],
    ) -> anyhow::Result<()> {
        store
            .persist_client_completion(
                run,
                run,
                3,
                false,
                Some(TailSource {
                    principal,
                    last_unit_hash: hash,
                    pending_tool_ids: pending,
                    delivered_markers: markers,
                    expires_at: 10,
                }),
            )
            .await?;
        Ok(())
    }

    async fn persist_tail(
        store: &ObservationStore,
        run: &str,
        principal: &str,
        hash: &str,
        pending: &[String],
    ) -> anyhow::Result<()> {
        persist_tail_with_markers(store, run, principal, hash, pending, &[]).await
    }

    async fn delivered_markers_replacement_scenario(
        store: &ObservationStore,
    ) -> anyhow::Result<()> {
        let day = matches!(store, ObservationStore::Postgres(..))
            .then_some(chrono::DateTime::UNIX_EPOCH.date_naive());
        admit_tool_run_at(store, "marker-root", None, "alice", 1).await?;
        admit_tool_run_at(store, "marker-foreign", None, "bob", 1).await?;
        let markers: Vec<String> = (0..367)
            .map(|index| format!("markerref{index:019}"))
            .collect();
        persist_tail_with_markers(store, "marker-root", "alice", "m-first", &[], &markers).await?;
        persist_tail_with_markers(
            store,
            "marker-foreign",
            "bob",
            "m-foreign",
            &[],
            &markers[..1],
        )
        .await?;
        let mut actual = store
            .delivered_marker_sources("alice", None, "next-run", &markers, 9)
            .await?;
        actual.sort();
        assert_eq!(
            actual,
            markers
                .iter()
                .map(|m| (m.clone(), "marker-root".into(), "marker-root".into(), day))
                .collect::<Vec<_>>()
        );
        // Self run must be excluded.
        assert!(
            store
                .delivered_marker_sources("alice", None, "marker-root", &markers, 9)
                .await?
                .is_empty()
        );
        // Overwrite shrinks set atomically and rejects duplicate PK without corrupting previous rows.
        persist_tail_with_markers(
            store,
            "marker-root",
            "alice",
            "m-second",
            &[],
            &markers[359..],
        )
        .await?;
        let duplicate = vec!["duplicatemarkerrefaaaaaaaaaa".to_owned(); 2];
        assert!(
            persist_tail_with_markers(store, "marker-root", "alice", "m-failed", &[], &duplicate)
                .await
                .is_err()
        );
        let mut remaining = store
            .delivered_marker_sources("alice", None, "next-run", &markers, 9)
            .await?;
        remaining.sort();
        assert_eq!(
            remaining,
            markers[359..]
                .iter()
                .map(|m| (m.clone(), "marker-root".into(), "marker-root".into(), day))
                .collect::<Vec<_>>()
        );
        // Expiry boundary & principal isolation.
        assert!(
            store
                .delivered_marker_sources("alice", None, "next-run", &markers, 10)
                .await?
                .is_empty()
        );
        assert_eq!(
            store
                .delivered_marker_sources("bob", None, "next-run", &markers, 9)
                .await?,
            [(
                markers[0].clone(),
                "marker-foreign".into(),
                "marker-foreign".into(),
                day
            )]
        );
        Ok(())
    }

    async fn pending_tools_replacement_scenario(store: &ObservationStore) -> anyhow::Result<()> {
        let day = matches!(store, ObservationStore::Postgres(..))
            .then_some(chrono::DateTime::UNIX_EPOCH.date_naive());
        admit_tool_run_at(store, "pending-root", None, "alice", 1).await?;
        admit_tool_run_at(store, "pending-foreign", None, "bob", 1).await?;
        let tools: Vec<String> = (0..367).map(|index| format!("call-{index:03}")).collect();
        persist_tail(store, "pending-root", "alice", "first", &tools).await?;
        persist_tail(store, "pending-foreign", "bob", "foreign", &tools[..1]).await?;
        let mut actual = store.pending_tool_sources("alice", None, &tools, 9).await?;
        actual.sort();
        assert_eq!(
            actual,
            tools
                .iter()
                .map(|id| (
                    id.clone(),
                    "pending-root".into(),
                    "pending-root".into(),
                    day
                ))
                .collect::<Vec<_>>()
        );
        persist_tail(store, "pending-root", "alice", "second", &tools[359..]).await?;
        let duplicate = vec!["duplicate".to_owned(); 2];
        assert!(
            persist_tail(store, "pending-root", "alice", "failed", &duplicate)
                .await
                .is_err()
        );
        let mut remaining = store.pending_tool_sources("alice", None, &tools, 9).await?;
        remaining.sort();
        assert_eq!(
            remaining,
            tools[359..]
                .iter()
                .map(|id| (
                    id.clone(),
                    "pending-root".into(),
                    "pending-root".into(),
                    day
                ))
                .collect::<Vec<_>>()
        );
        assert_eq!(
            store
                .tail_sources_by_hashes("alice", None, "other-run", &["second".into()], 9)
                .await?,
            [("pending-root".into(), "pending-root".into(), None, day)]
        );
        assert!(
            store
                .pending_tool_sources("alice", None, &tools, 10)
                .await?
                .is_empty()
        );
        persist_tail(store, "pending-root", "alice", "empty", &[]).await?;
        assert!(
            store
                .pending_tool_sources("alice", None, &tools, 9)
                .await?
                .is_empty()
        );
        assert_eq!(
            store.pending_tool_sources("bob", None, &tools, 9).await?,
            [(
                tools[0].clone(),
                "pending-foreign".into(),
                "pending-foreign".into(),
                day
            )]
        );
        Ok(())
    }

    #[tokio::test]
    async fn pending_tools_replacement_is_atomic_across_batches() -> anyhow::Result<()> {
        let directory = tempfile::tempdir()?;
        let pool = crate::test_db::migrated_sqlite_file_pool(directory.path()).await?;
        let store = ObservationStore::Sqlite(pool.clone(), FlightRecorderEngine::degraded());
        pending_tools_replacement_scenario(&store).await?;
        delivered_markers_replacement_scenario(&store).await?;
        pool.close().await;
        Ok(())
    }

    #[tokio::test]
    async fn tail_sources_by_hashes_caps_rows_and_orders_newest_first() -> anyhow::Result<()> {
        let directory = tempfile::tempdir()?;
        let pool = crate::test_db::migrated_sqlite_file_pool(directory.path()).await?;
        let store = ObservationStore::Sqlite(pool.clone(), FlightRecorderEngine::degraded());
        tail_candidates_scenario(&store).await?;
        pool.close().await;
        Ok(())
    }

    async fn tail_candidates_scenario(store: &ObservationStore) -> anyhow::Result<()> {
        let total = crate::history_tail::MAX_CANDIDATES + 5;
        for i in 0..total {
            let run_id = format!("tail-{i:04}");
            let expires_at = 1_000 + i as i64;
            admit_tool_run(store, &run_id, None, "alice").await?;
            store
                .persist_client_completion(
                    &run_id,
                    &run_id,
                    3,
                    false,
                    Some(TailSource {
                        principal: "alice",
                        last_unit_hash: if i % 2 == 0 { "even" } else { "odd" },
                        pending_tool_ids: &[],
                        delivered_markers: &[],
                        expires_at,
                    }),
                )
                .await?;
        }

        let hashes = ["even".to_owned(), "even".to_owned(), "odd".to_owned()];
        let rows = store
            .tail_sources_by_hashes("alice", None, "excluding-run", &hashes, 100)
            .await?;
        assert_eq!(rows.len(), crate::history_tail::MAX_CANDIDATES + 1);
        assert_eq!(rows[0].0, format!("tail-{:04}", total - 1));
        assert_eq!(rows[1].0, format!("tail-{:04}", total - 2));
        // 重复摘要不能消耗候选名额。排除当前 Run、恰好过期以及同主体的其他项目。
        let cutoff = 1_000 + total as i64 - 4;
        let rows = store
            .tail_sources_by_hashes(
                "alice",
                None,
                &format!("tail-{:04}", total - 1),
                &hashes,
                cutoff,
            )
            .await?;
        assert_eq!(
            rows.into_iter().map(|row| row.0).collect::<Vec<_>>(),
            [
                format!("tail-{:04}", total - 2),
                format!("tail-{:04}", total - 3)
            ]
        );
        assert!(
            store
                .tail_sources_by_hashes("alice", Some("other"), "other-run", &hashes, cutoff)
                .await?
                .is_empty()
        );
        Ok(())
    }

    /// 首轮写入的事件序号按生产方到达顺序分配：工具结果先到则先于用户输入事件，
    /// 反之亦然；与存储实现里先写哪一块无关。
    #[tokio::test]
    async fn turn_start_sequences_follow_producer_order() -> anyhow::Result<()> {
        let directory = tempfile::tempdir()?;
        let pool = crate::test_db::migrated_sqlite_file_pool(directory.path()).await?;
        let store = ObservationStore::Sqlite(pool.clone(), FlightRecorderEngine::degraded());
        let tool = [(
            RunEvent::ClientToolResult {
                tool_id: "call".into(),
                content: serde_json::json!("result"),
                is_error: false,
            },
            3,
        )];
        let input = vec!["question".to_owned()];
        for (run, tools_first) in [("tools-first", true), ("input-first", false)] {
            admit_tool_run(&store, run, None, "owner").await?;
            let turn = RunEvent::ModelTurnStarted {
                retention_detached: false,
                model_turn_id: format!("turn-{run}"),
                route_id: "route".into(),
                route_purpose: None,
                model_display_name: None,
                estimated_input_tokens: None,
            };
            let events = store
                .persist_turn_start(
                    run,
                    run,
                    TurnStart {
                        turn: &turn,
                        at: 2,
                        attempt: None,
                        attempt_at: 2,
                        input: Some(&input),
                        input_at: 4,
                        tool_results: &tool,
                        tools_first,
                        leading: &[],
                    },
                )
                .await?
                .expect("run row exists");
            let kinds: Vec<_> = events.iter().map(|event| event.kind.as_str()).collect();
            let expected = if tools_first {
                [
                    "model_turn_started",
                    "client_tool_result",
                    "user_input_recorded",
                ]
            } else {
                [
                    "model_turn_started",
                    "user_input_recorded",
                    "client_tool_result",
                ]
            };
            assert_eq!(kinds, expected, "{run}: published in sequence order");
            assert!(
                events
                    .windows(2)
                    .all(|pair| pair[0].sequence < pair[1].sequence)
            );
            let stored: Vec<String> = store
                .replay(0)
                .await?
                .into_iter()
                .filter(|event| event.run_id.as_deref() == Some(run))
                .map(|event| event.kind)
                .filter(|kind| expected.contains(&kind.as_str()))
                .collect();
            assert_eq!(stored, expected, "{run}: replay follows the same order");
        }
        pool.close().await;
        Ok(())
    }

    #[tokio::test]
    async fn queued_observations_preserve_terminal_order_without_inflating_duration()
    -> anyhow::Result<()> {
        let pool = crate::test_db::migrated_sqlite_pool_unleased().await?;
        let store = ObservationStore::Sqlite(pool, FlightRecorderEngine::degraded());
        admit_tool_run(&store, "queued", None, "owner").await?;
        // writer 在请求结束后才记录排队事件；耗时仍应使用真实结束时刻。
        let finished_at = SQLITE_TOOL_RUN_STARTED_AT + 10;
        let failure = store
            .persist_run_event(
                "queued",
                "queued",
                &RunEvent::RequestFailed {
                    error: crate::interaction_observation::FailureDiagnostic::platform(
                        "provider_unavailable",
                        "provider unavailable",
                        503,
                    ),
                },
                20,
            )
            .await?
            .expect("failure event");
        let finished = store
            .finish_run(
                "queued",
                "queued",
                &RunOutcome {
                    status: "failed".into(),
                    terminal_reason: Some("provider_unavailable".into()),
                    delivery_completed_at: None,
                    delivery: None,
                    client_output_committed: false,
                    generation_node_id: None,
                    generation_root_id: None,
                },
                finished_at,
                false,
            )
            .await?;
        assert!(finished.sequence > failure.sequence);
        assert!(finished.occurred_at >= failure.occurred_at);
        let page = store
            .client_errors(ClientErrorQuery {
                start_at: Some(0),
                end_at: Some(30),
                ..Default::default()
            })
            .await?;
        let item = &page.items[0];
        assert_eq!(item.started_at, SQLITE_TOOL_RUN_STARTED_AT);
        assert_eq!(item.duration_ms, Some(finished_at - item.started_at));
        Ok(())
    }

    #[tokio::test]
    async fn final_failure_survives_user_interruption_but_pure_cancellation_does_not()
    -> anyhow::Result<()> {
        let pool = crate::test_db::migrated_sqlite_pool_unleased().await?;
        let store = ObservationStore::Sqlite(pool.clone(), FlightRecorderEngine::degraded());
        // 固定中断与终态写入的先后顺序，避免用 HTTP 并发时序制造偶发测试。
        for (id, status) in [("failed", "failed"), ("cancelled", "cancelled")] {
            admit_tool_run(&store, id, None, "owner").await?;
            let mut tx = pool.begin_write().await?;
            interrupt_predecessors_sqlite(&mut tx, id, 2).await?;
            tx.commit().await?;
            store
                .finish_run(
                    id,
                    id,
                    &RunOutcome {
                        status: status.into(),
                        terminal_reason: Some(
                            if status == "failed" {
                                "upstream_error"
                            } else {
                                "client_disconnected"
                            }
                            .into(),
                        ),
                        delivery_completed_at: None,
                        delivery: None,
                        client_output_committed: false,
                        generation_node_id: None,
                        generation_root_id: None,
                    },
                    3,
                    false,
                )
                .await?;
        }
        let page = store
            .client_errors(ClientErrorQuery {
                start_at: Some(0),
                end_at: Some(10),
                ..Default::default()
            })
            .await?;
        assert_eq!(
            page.items
                .iter()
                .map(|item| item.id.as_str())
                .collect::<Vec<_>>(),
            ["failed"]
        );
        Ok(())
    }

    async fn admit_waiting_scenario_run(
        store: &ObservationStore,
        interaction: &str,
        id: &str,
        parent: Option<&str>,
    ) -> anyhow::Result<()> {
        store
            .admit(Admission {
                metadata: None,
                start: &RunStart {
                    id: id.into(),
                    principal: "alice".into(),
                    api_key_id: None,
                    api_key_name: None,
                    route_id: "route".into(),
                    model_display_name: None,
                    ingress_protocol: "responses".into(),
                },
                interaction_id: interaction,
                generation_root_id: Some(interaction),
                generation_parent_id: parent,
                has_new_user: false,
                ingress_received_at: 1,
                parent_run_id: parent,
                parent_interaction_id: None,
                debug_enabled: false,
                inferred_retry: false,
                grouping_reason: "exact_parent",
                diagnostic_source_run_id: None,
                interrupt_parent: false,
                follow_ups: &[],
                now: 1,
            })
            .await?;
        Ok(())
    }

    async fn finish_scenario_run(
        store: &ObservationStore,
        interaction: &str,
        run: &str,
        status: &str,
    ) -> anyhow::Result<()> {
        store
            .finish_run(
                interaction,
                run,
                &RunOutcome {
                    delivery_completed_at: Some(3),
                    delivery: None,
                    client_output_committed: false,
                    status: status.into(),
                    terminal_reason: None,
                    generation_node_id: Some(run.into()),
                    generation_root_id: Some(interaction.into()),
                },
                3,
                false,
            )
            .await?;
        Ok(())
    }

    #[tokio::test]
    async fn new_user_admission_and_finish_order_preserve_interruption_and_failure()
    -> anyhow::Result<()> {
        let pool = crate::test_db::migrated_sqlite_pool().await?;
        let store = ObservationStore::Sqlite(pool.clone(), FlightRecorderEngine::degraded());
        for (case, waiting, user_first, finish_first, failed, expected) in [
            ("sent-admit-finish", false, false, false, false, "completed"),
            ("sent-finish-admit", false, false, true, false, "completed"),
            (
                "admit-sent-finish",
                false,
                true,
                false,
                false,
                "user_interrupted",
            ),
            ("undelivered", false, true, false, false, "user_interrupted"),
            (
                "tool-handoff",
                true,
                false,
                false,
                false,
                "user_interrupted",
            ),
            ("failure-wins", false, true, false, true, "failed"),
        ] {
            admit_waiting_scenario_run(&store, case, case, None).await?;
            store
                .persist_run_event(
                    case,
                    case,
                    &RunEvent::PlatformToolStarted {
                        model_turn_id: "background".into(),
                        tool_id: format!("background-{case}"),
                        name: "probe".into(),
                        input: None,
                    },
                    1,
                )
                .await?;
            if waiting {
                store
                    .persist_run_event(
                        case,
                        case,
                        &RunEvent::ClientToolHandoff {
                            tool_id: format!("call-{case}"),
                            name: "probe".into(),
                            input: None,
                        },
                        1,
                    )
                    .await?;
            }
            if user_first {
                admit_new_user_after_receipt(&store, case, 2).await?;
            }
            if case != "undelivered" {
                assert!(
                    store
                        .persist_client_completion(case, case, 3, waiting, None)
                        .await?
                        .is_some()
                );
                assert!(
                    store
                        .persist_client_completion(case, case, 4, waiting, None)
                        .await?
                        .is_none()
                );
            }
            if finish_first {
                finish_scenario_run(&store, case, case, "completed").await?;
            }
            if !user_first {
                admit_new_user_after_receipt(&store, case, 5).await?;
            }
            if !finish_first {
                store
                    .finish_run(
                        case,
                        case,
                        &RunOutcome {
                            client_output_committed: false,
                            delivery: None,
                            delivery_completed_at: (case != "undelivered").then_some(3),
                            status: if failed {
                                "failed"
                            } else if waiting {
                                "waiting_client"
                            } else if case == "undelivered" {
                                "interrupted"
                            } else {
                                "completed"
                            }
                            .into(),
                            terminal_reason: None,
                            generation_node_id: Some(case.into()),
                            generation_root_id: Some(case.into()),
                        },
                        6,
                        false,
                    )
                    .await?;
            }
            let detail = store
                .get_interaction(case, ForestQuery::default())
                .await?
                .unwrap();
            let run = &detail.runs[0];
            assert_eq!(run.status, expected, "{case}");
            assert_eq!(
                run.delivery_completed_at,
                (case != "undelivered").then_some(3),
                "{case}"
            );
            assert!(run.finished_at.is_some(), "{case}");
            let background: i64 = sqlx::query_scalar(
                "SELECT background_active FROM inference_run_observations WHERE id=?",
            )
            .bind(case)
            .fetch_one(&pool)
            .await?;
            assert_eq!(background, 1, "{case}");
        }
        admit_waiting_scenario_run(&store, "resolved", "resolved-parent", None).await?;
        admit_waiting_scenario_run(
            &store,
            "resolved",
            "resolved-child",
            Some("resolved-parent"),
        )
        .await?;
        store
            .persist_client_completion("resolved-parent", "resolved", 3, true, None)
            .await?;
        store
            .finish_run(
                "resolved",
                "resolved-parent",
                &RunOutcome {
                    delivery_completed_at: Some(3),
                    delivery: None,
                    client_output_committed: true,
                    status: "waiting_client".into(),
                    terminal_reason: None,
                    generation_node_id: Some("resolved-parent".into()),
                    generation_root_id: Some("resolved".into()),
                },
                3,
                false,
            )
            .await?;
        let detail = store
            .get_interaction("resolved", ForestQuery::default())
            .await?
            .unwrap();
        let parent = detail
            .runs
            .iter()
            .find(|run| run.id == "resolved-parent")
            .unwrap();
        assert_eq!(parent.status, "superseded");
        assert!(!parent.user_interrupted);
        // 已经失败的 Run 保持失败，不会被后续的成功交付事实洗成成功。
        admit_waiting_scenario_run(
            &store,
            "failed-before-receipt",
            "failed-before-receipt",
            None,
        )
        .await?;
        store
            .finish_run(
                "failed-before-receipt",
                "failed-before-receipt",
                &RunOutcome {
                    client_output_committed: false,
                    delivery: None,
                    delivery_completed_at: None,
                    status: "failed".into(),
                    terminal_reason: Some("terminal_fault".into()),
                    generation_node_id: None,
                    generation_root_id: None,
                },
                3,
                false,
            )
            .await?;
        assert!(
            store
                .persist_client_completion(
                    "failed-before-receipt",
                    "failed-before-receipt",
                    4,
                    false,
                    None
                )
                .await?
                .is_some()
        );
        let detail = store
            .get_interaction("failed-before-receipt", ForestQuery::default())
            .await?
            .unwrap();
        assert_eq!(detail.runs[0].status, "failed");
        admit_waiting_scenario_run(&store, "restart-receipt", "restart-receipt", None).await?;
        store
            .persist_client_completion("restart-receipt", "restart-receipt", 3, false, None)
            .await?;
        store.recover_after_restart().await?;
        let detail = store
            .get_interaction("restart-receipt", ForestQuery::default())
            .await?
            .unwrap();
        assert_eq!(detail.runs[0].status, "completed");
        assert_eq!(detail.runs[0].finished_at, Some(3));
        Ok(())
    }

    async fn admit_new_user_after_receipt(
        store: &ObservationStore,
        parent: &str,
        at: i64,
    ) -> anyhow::Result<()> {
        let child = format!("{parent}-new-user");
        store
            .admit_assigned(Admission {
                metadata: None,
                start: &RunStart {
                    id: child.clone(),
                    principal: "alice".into(),
                    api_key_id: None,
                    api_key_name: None,
                    route_id: "route".into(),
                    model_display_name: None,
                    ingress_protocol: "responses".into(),
                },
                interaction_id: &child,
                generation_root_id: Some(&child),
                generation_parent_id: Some(parent),
                has_new_user: true,
                ingress_received_at: at,
                parent_run_id: Some(parent),
                parent_interaction_id: Some(parent),
                debug_enabled: false,
                inferred_retry: false,
                grouping_reason: "new_user",
                diagnostic_source_run_id: None,
                interrupt_parent: true,
                follow_ups: &[],
                now: at,
            })
            .await?;
        Ok(())
    }

    async fn sibling_result_scenario(
        store: &ObservationStore,
        prefix: &str,
        final_status: &str,
    ) -> anyhow::Result<()> {
        let waiting = format!("{prefix}-waiting");
        let result = format!("{prefix}-result");
        admit_waiting_scenario_run(store, prefix, prefix, None).await?;
        finish_scenario_run(store, prefix, prefix, "failed").await?;
        admit_waiting_scenario_run(store, prefix, &waiting, Some(prefix)).await?;
        for tool in ["a", "b"] {
            store
                .persist_run_event(
                    prefix,
                    &waiting,
                    &RunEvent::ClientToolHandoff {
                        tool_id: tool.into(),
                        name: "probe".into(),
                        input: None,
                    },
                    2,
                )
                .await?;
        }
        finish_scenario_run(store, prefix, &waiting, "waiting_client").await?;
        admit_waiting_scenario_run(store, prefix, &result, Some(prefix)).await?;
        store
            .persist_run_event(
                prefix,
                &result,
                &RunEvent::ClientToolResult {
                    tool_id: "a".into(),
                    content: Value::Null,
                    is_error: false,
                },
                4,
            )
            .await?;
        finish_scenario_run(store, prefix, &result, final_status).await?;
        let partial = store
            .get_interaction(prefix, ForestQuery::default())
            .await?
            .unwrap();
        assert_eq!(partial.interaction.status, "waiting_client");
        store
            .persist_run_event(
                prefix,
                &result,
                &RunEvent::ClientToolResult {
                    tool_id: "b".into(),
                    content: Value::Null,
                    is_error: true,
                },
                5,
            )
            .await?;
        let detail = store
            .get_interaction(prefix, ForestQuery::default())
            .await?
            .unwrap();
        assert_eq!(
            detail.interaction.status,
            if final_status == "completed" {
                "completed"
            } else {
                "interrupted"
            }
        );
        let historical = detail.runs.iter().find(|run| run.id == waiting).unwrap();
        assert_eq!(historical.status, "waiting_client");
        assert_eq!(historical.parent_run_id.as_deref(), Some(prefix));
        assert!(
            !detail
                .runs
                .iter()
                .any(|run| run.parent_run_id.as_deref() == Some(waiting.as_str()))
        );
        let forest = store
            .query_forest(ForestQuery {
                anchor_at: Some(10),
                ..Default::default()
            })
            .await?;
        let summary = forest
            .roots
            .iter()
            .flat_map(|root| &root.interactions)
            .find(|item| item.id == prefix)
            .unwrap();
        assert_eq!(summary.status, detail.interaction.status);
        assert!(
            store
                .disconnect_waiting_client(&waiting, 6)
                .await?
                .is_none()
        );
        assert_eq!(
            store
                .get_interaction(prefix, ForestQuery::default())
                .await?
                .unwrap()
                .runs
                .iter()
                .find(|run| run.id == waiting)
                .unwrap()
                .status,
            "waiting_client"
        );
        Ok(())
    }

    #[tokio::test]
    async fn sibling_tool_results_release_waiting_interaction() -> anyhow::Result<()> {
        let directory = tempfile::tempdir()?;
        let pool = crate::test_db::migrated_sqlite_file_pool(directory.path()).await?;
        sibling_result_scenario(
            &ObservationStore::Sqlite(pool.clone(), FlightRecorderEngine::degraded()),
            "sibling",
            "completed",
        )
        .await?;
        pool.close().await;
        Ok(())
    }

    #[tokio::test]
    async fn foreign_interaction_result_does_not_release_waiting_leaf() -> anyhow::Result<()> {
        let directory = tempfile::tempdir()?;
        let pool = crate::test_db::migrated_sqlite_file_pool(directory.path()).await?;
        let store = ObservationStore::Sqlite(pool.clone(), FlightRecorderEngine::degraded());
        admit_waiting_scenario_run(&store, "owner", "owner", None).await?;
        store
            .persist_run_event(
                "owner",
                "owner",
                &RunEvent::ClientToolHandoff {
                    tool_id: "shared-id".into(),
                    name: "probe".into(),
                    input: None,
                },
                2,
            )
            .await?;
        finish_scenario_run(&store, "owner", "owner", "waiting_client").await?;
        admit_waiting_scenario_run(&store, "foreign", "foreign", None).await?;
        store
            .persist_run_event(
                "foreign",
                "foreign",
                &RunEvent::ClientToolResult {
                    tool_id: "shared-id".into(),
                    content: Value::Null,
                    is_error: false,
                },
                4,
            )
            .await?;
        finish_scenario_run(&store, "foreign", "foreign", "completed").await?;
        // 强制重算原交互，确保不是遗漏触发让错误的跨交互匹配碰巧未生效。
        finish_scenario_run(&store, "owner", "owner", "waiting_client").await?;
        assert_eq!(
            store
                .get_interaction("owner", ForestQuery::default())
                .await?
                .unwrap()
                .interaction
                .status,
            "waiting_client"
        );
        assert!(store.disconnect_waiting_client("owner", 5).await?.is_some());
        pool.close().await;
        Ok(())
    }

    #[tokio::test]
    async fn resolved_tools_do_not_fabricate_final_completion() -> anyhow::Result<()> {
        let directory = tempfile::tempdir()?;
        let pool = crate::test_db::migrated_sqlite_file_pool(directory.path()).await?;
        sibling_result_scenario(
            &ObservationStore::Sqlite(pool.clone(), FlightRecorderEngine::degraded()),
            "failed-sibling",
            "failed",
        )
        .await?;
        pool.close().await;
        Ok(())
    }

    async fn close_and_priority_scenario(store: &ObservationStore) -> anyhow::Result<()> {
        for close_first in [true, false] {
            let iid = if close_first {
                "close-first"
            } else {
                "result-first"
            };
            let result = format!("{iid}-result");
            admit_waiting_scenario_run(store, iid, iid, None).await?;
            store
                .persist_run_event(
                    iid,
                    iid,
                    &RunEvent::ClientToolHandoff {
                        tool_id: "call".into(),
                        name: "probe".into(),
                        input: None,
                    },
                    2,
                )
                .await?;
            finish_scenario_run(store, iid, iid, "waiting_client").await?;
            if close_first {
                assert!(store.disconnect_waiting_client(iid, 4).await?.is_some());
            }
            // sibling 结果不能依靠结构 child 消除原等待。
            admit_waiting_scenario_run(store, iid, &result, None).await?;
            store
                .persist_run_event(
                    iid,
                    &result,
                    &RunEvent::ClientToolResult {
                        tool_id: "call".into(),
                        content: Value::Null,
                        is_error: false,
                    },
                    5,
                )
                .await?;
            if !close_first {
                assert!(store.disconnect_waiting_client(iid, 6).await?.is_none());
            }
            finish_scenario_run(store, iid, &result, "completed").await?;
            let detail = store
                .get_interaction(iid, ForestQuery::default())
                .await?
                .unwrap();
            assert_eq!(detail.interaction.status, "completed");
            assert_eq!(
                detail.runs.iter().find(|run| run.id == iid).unwrap().status,
                if close_first {
                    "disconnected"
                } else {
                    "waiting_client"
                }
            );
            let pending = format!("{iid}-pending");
            admit_waiting_scenario_run(store, iid, &pending, None).await?;
            assert_eq!(
                store
                    .get_interaction(iid, ForestQuery::default())
                    .await?
                    .unwrap()
                    .interaction
                    .status,
                "running"
            );
            store
                .persist_run_event(
                    iid,
                    &pending,
                    &RunEvent::ClientToolHandoff {
                        tool_id: "unreturned".into(),
                        name: "probe".into(),
                        input: None,
                    },
                    7,
                )
                .await?;
            finish_scenario_run(store, iid, &pending, "waiting_client").await?;
            assert_eq!(
                store
                    .get_interaction(iid, ForestQuery::default())
                    .await?
                    .unwrap()
                    .interaction
                    .status,
                "waiting_client"
            );
            store
                .persist_run_event(
                    iid,
                    &result,
                    &RunEvent::ModelTurnStarted {
                        retention_detached: false,
                        model_turn_id: format!("{iid}-background"),
                        route_id: "route".into(),
                        route_purpose: None,
                        model_display_name: None,
                        estimated_input_tokens: None,
                    },
                    8,
                )
                .await?;
            assert_eq!(
                store
                    .get_interaction(iid, ForestQuery::default())
                    .await?
                    .unwrap()
                    .interaction
                    .status,
                "running"
            );
        }
        Ok(())
    }

    #[tokio::test]
    async fn resolved_results_and_connection_close_preserve_history_and_priority()
    -> anyhow::Result<()> {
        let directory = tempfile::tempdir()?;
        let pool = crate::test_db::migrated_sqlite_file_pool(directory.path()).await?;
        close_and_priority_scenario(&ObservationStore::Sqlite(
            pool.clone(),
            FlightRecorderEngine::degraded(),
        ))
        .await?;
        pool.close().await;
        Ok(())
    }

    #[tokio::test]
    async fn idle_waiting_client_leaf_expires_but_active_and_resolved_do_not() -> anyhow::Result<()>
    {
        let directory = tempfile::tempdir()?;
        let pool = crate::test_db::migrated_sqlite_file_pool(directory.path()).await?;
        let store = ObservationStore::Sqlite(pool.clone(), FlightRecorderEngine::degraded());
        let handoff = || RunEvent::ClientToolHandoff {
            tool_id: "call".into(),
            name: "probe".into(),
            input: None,
        };
        for id in ["stale", "fresh", "resolved", "parent"] {
            admit_waiting_scenario_run(&store, id, id, None).await?;
            store.persist_run_event(id, id, &handoff(), 2).await?;
            finish_scenario_run(&store, id, id, "waiting_client").await?;
        }
        // resolved：同交互后续 Run 回传了同一工具 ID。
        admit_waiting_scenario_run(&store, "resolved", "resolved-next", None).await?;
        store
            .persist_run_event(
                "resolved",
                "resolved-next",
                &RunEvent::ClientToolResult {
                    tool_id: "call".into(),
                    content: Value::Null,
                    is_error: false,
                },
                4,
            )
            .await?;
        finish_scenario_run(&store, "resolved", "resolved-next", "completed").await?;
        // parent：续接准入已使父 Run 终结为 superseded，超时清理不得改写该终态。
        admit_waiting_scenario_run(&store, "parent", "parent-child", Some("parent")).await?;
        // 固定闲置窗口两侧：stale/resolved/parent 上次活动远在窗口外，fresh 在窗口内。
        // resolved 与 parent 仅靠各自豁免条件存活，不能用活动时间掩盖。
        let mut connection = pool.begin_write().await?;
        sqlx::query("UPDATE inference_run_observations SET last_active_at=0 WHERE id IN ('stale','resolved','parent')")
            .execute(&mut *connection)
            .await?;
        sqlx::query("UPDATE inference_run_observations SET last_active_at=100 WHERE id='fresh'")
            .execute(&mut *connection)
            .await?;
        sqlx::query("UPDATE interaction_observations SET last_active_at=100 WHERE id='fresh'")
            .execute(&mut *connection)
            .await?;
        connection.commit().await?;
        let events = store.expire_idle_waiting_client(110, 20).await?;
        assert_eq!(events.len(), 1);
        assert_eq!(events[0].kind, "run_state_changed");
        assert_eq!(events[0].run_id.as_deref(), Some("stale"));
        assert_eq!(events[0].payload["status"], "disconnected");
        let detail = store
            .get_interaction("stale", ForestQuery::default())
            .await?
            .unwrap();
        assert_eq!(detail.interaction.status, "disconnected");
        let run = detail.runs.iter().find(|run| run.id == "stale").unwrap();
        assert_eq!(run.status, "disconnected");
        assert_eq!(run.terminal_reason.as_deref(), Some("client_wait_expired"));
        for (iid, rid, expected_status) in [
            ("fresh", "fresh", "waiting_client"),
            ("resolved", "resolved", "waiting_client"),
            ("parent", "parent", "superseded"),
        ] {
            let run = store
                .get_interaction(iid, ForestQuery::default())
                .await?
                .unwrap()
                .runs
                .into_iter()
                .find(|run| run.id == rid)
                .unwrap();
            assert_eq!(run.status, expected_status, "{rid}");
        }
        // 超时判定只推进状态与序列，活动时间仍是最后真实请求时刻。
        let activity: (i64, i64) = sqlx::query_as(
            "SELECT i.last_active_at,r.last_active_at FROM interaction_observations i JOIN inference_run_observations r ON r.interaction_id=i.id WHERE r.id='stale'",
        )
        .fetch_one(&pool)
        .await?;
        assert_eq!(activity, (3, 0));
        let recent = store
            .query_forest(ForestQuery {
                start_at: Some(90),
                end_at: Some(120),
                ..Default::default()
            })
            .await?;
        assert_eq!(
            recent
                .roots
                .iter()
                .map(|root| root.id.as_str())
                .collect::<Vec<_>>(),
            ["fresh"],
            "expired waiting run must stay in its historical page"
        );
        pool.close().await;
        Ok(())
    }

    async fn run_activity_snapshot(
        store: &ObservationStore,
    ) -> anyhow::Result<Vec<(String, i64, i64)>> {
        let sql = "SELECT r.id,r.last_active_at,i.last_active_at FROM inference_run_observations r JOIN interaction_observations i ON i.id=r.interaction_id WHERE r.id IN ('pending','active') ORDER BY r.id";
        Ok(match store {
            ObservationStore::Sqlite(pool, _) => sqlx::query_as(sql).fetch_all(pool).await?,
            ObservationStore::Postgres(pool, _) => sqlx::query_as("SELECT r.id,(extract(epoch FROM r.last_active_at)*1000)::bigint,(extract(epoch FROM i.last_active_at)*1000)::bigint FROM inference_run_observations r JOIN interaction_observations i ON i.id=r.interaction_id WHERE r.id IN ('pending','active') ORDER BY r.id").fetch_all(pool).await?,
        })
    }

    async fn restart_reconciliation_scenario(store: &ObservationStore) -> anyhow::Result<()> {
        sibling_result_scenario(store, "resolved", "completed").await?;
        // 模拟旧版本已收齐结果但未重算的缓存投影。
        match store {
            ObservationStore::Sqlite(pool, _) => {
                let mut connection = pool.begin_write().await?;
                sqlx::query("UPDATE interaction_observations SET status='waiting_client' WHERE id='resolved'").execute(&mut *connection).await?;
                connection.commit().await?;
            }
            ObservationStore::Postgres(pool, _) => {
                sqlx::query("UPDATE interaction_observations SET status='waiting_client' WHERE id='resolved'").execute(pool).await?;
            }
        }
        admit_waiting_scenario_run(store, "pending", "pending", None).await?;
        store
            .persist_run_event(
                "pending",
                "pending",
                &RunEvent::ClientToolHandoff {
                    tool_id: "pending-call".into(),
                    name: "probe".into(),
                    input: None,
                },
                2,
            )
            .await?;
        // 客户端收到工具调用后的交付结算先于 Run 收尾，已写过一次状态转换（重启前即存在）。
        store
            .persist_client_completion("pending", "pending", 3, true, None)
            .await?;
        finish_scenario_run(store, "pending", "pending", "waiting_client").await?;
        admit_waiting_scenario_run(store, "active", "active", None).await?;
        let before = store
            .get_interaction("resolved", ForestQuery::default())
            .await?
            .unwrap();
        let old_pending = store
            .get_interaction("pending", ForestQuery::default())
            .await?
            .unwrap();
        let activity_before = run_activity_snapshot(store).await?;
        let transitions = |events: &[ObservationEvent], id: &str| -> Vec<i64> {
            events
                .iter()
                .filter(|event| {
                    event.kind == "run_state_changed" && event.run_id.as_deref() == Some(id)
                })
                .map(|event| event.sequence)
                .collect()
        };
        let transitions_before = transitions(&store.replay(0).await?, "pending");
        assert_eq!(transitions_before.len(), 1, "交付结算的状态转换");
        let delivery_before = store
            .replay(0)
            .await?
            .into_iter()
            .find(|event| {
                event.run_id.as_deref() == Some("pending") && event.kind == "run_finished"
            })
            .unwrap();
        store.recover_after_restart().await?;
        let resolved = store
            .get_interaction("resolved", ForestQuery::default())
            .await?
            .unwrap();
        assert_eq!(resolved.interaction.status, "completed");
        assert_eq!(
            resolved.interaction.last_active_at,
            before.interaction.last_active_at
        );
        assert_eq!(
            resolved.interaction.last_event_sequence,
            before.interaction.last_event_sequence
        );
        for id in ["pending", "active"] {
            let detail = store
                .get_interaction(id, ForestQuery::default())
                .await?
                .unwrap();
            assert_eq!(detail.interaction.status, "interrupted");
            assert_eq!(detail.runs[0].status, "interrupted");
            assert_eq!(
                detail.runs[0].terminal_reason.as_deref(),
                Some("process_restarted")
            );
        }
        // 重启判定只推进状态与序列，活动时间仍是中断前的最后请求时刻。
        assert_eq!(run_activity_snapshot(store).await?, activity_before);
        let recovered_at = chrono::Utc::now().timestamp_millis();
        let recent = store
            .query_forest(ForestQuery {
                start_at: Some(recovered_at - 600_000),
                end_at: Some(recovered_at + 60_000),
                ..Default::default()
            })
            .await?;
        assert!(
            !recent
                .roots
                .iter()
                .any(|root| root.id == "pending" || root.id == "active"),
            "interrupted history must not enter the recent window"
        );
        let pending = store
            .get_interaction("pending", ForestQuery::default())
            .await?
            .unwrap();
        assert_eq!(pending.runs[0].finished_at, old_pending.runs[0].finished_at);
        assert_eq!(
            pending.runs[0].generation_node_id,
            old_pending.runs[0].generation_node_id
        );
        assert_eq!(
            pending.runs[0].generation_parent_id,
            old_pending.runs[0].generation_parent_id
        );
        assert_eq!(
            pending.runs[0].client_output_committed,
            old_pending.runs[0].client_output_committed
        );
        assert_eq!(
            serde_json::to_value(&pending.runs[0].usage)?,
            serde_json::to_value(&old_pending.runs[0].usage)?
        );
        let events = store.replay(0).await?;
        let delivery_after = events
            .iter()
            .find(|event| event.sequence == delivery_before.sequence)
            .unwrap();
        assert_eq!(delivery_after.payload, delivery_before.payload);
        // 状态变化以 Run 行为准；重放里每个被重启中断的 Run 都有状态变化事件可供通知。
        for id in ["pending", "active"] {
            assert!(
                events.iter().any(|event| event.kind == "run_state_changed"
                    && event.run_id.as_deref() == Some(id)
                    && event.payload["status"] == "interrupted"),
                "{id}"
            );
        }
        let sequence = store.max_sequence().await?;
        // 每次重启恰好为被中断的等待 Run 追加一次状态转换；已有的转换行原样保留，再次对账不重复追加。
        let transitions_after = transitions(&events, "pending");
        assert_eq!(
            transitions_after.len(),
            transitions_before.len() + 1,
            "{transitions_before:?} -> {transitions_after:?}"
        );
        assert_eq!(
            transitions_after[..transitions_before.len()],
            transitions_before[..]
        );
        store.recover_after_restart().await?;
        assert_eq!(store.max_sequence().await?, sequence);
        assert_eq!(
            transitions(&store.replay(0).await?, "pending"),
            transitions_after
        );
        admit_waiting_scenario_run(store, "pending", "continuation", Some("pending")).await?;
        assert_eq!(
            store
                .get_interaction("pending", ForestQuery::default())
                .await?
                .unwrap()
                .interaction
                .status,
            "running"
        );
        finish_scenario_run(store, "pending", "continuation", "completed").await?;
        assert_eq!(
            store
                .get_interaction("pending", ForestQuery::default())
                .await?
                .unwrap()
                .interaction
                .status,
            "completed"
        );
        Ok(())
    }

    #[tokio::test]
    async fn restart_reconciles_waiting_interactions() -> anyhow::Result<()> {
        let directory = tempfile::tempdir()?;
        let pool = crate::test_db::migrated_sqlite_file_pool(directory.path()).await?;
        restart_reconciliation_scenario(&ObservationStore::Sqlite(
            pool.clone(),
            FlightRecorderEngine::degraded(),
        ))
        .await?;
        pool.close().await;
        Ok(())
    }

    #[tokio::test]
    async fn postgres_waiting_reconciliation_when_configured() -> anyhow::Result<()> {
        let Ok(url) = std::env::var("DB_URL") else {
            eprintln!("跳过 PostgreSQL 动态验证：未显式设置 DB_URL");
            return Ok(());
        };
        let (isolated, pool) = crate::test_db::pg18_fixture(&url, 0, 1).await?;
        let result = async {
            let store = ObservationStore::Postgres(pool.clone(), FlightRecorderEngine::degraded());
            confirmed_usage_scenario(&store).await?;
            late_usage_snapshot_scenario(&store).await?;
            sibling_result_scenario(&store, "failed-sibling", "failed").await?;
            restart_reconciliation_scenario(&store).await?;
            close_and_priority_scenario(&store).await?;
            paired_start_scenario(&store).await?;
            run_watermark_scenario(&store).await
        }
        .await;
        pool.close().await;
        let cleanup = isolated.cleanup().await;
        result?;
        cleanup?;
        Ok(())
    }

    async fn store_tool_batch(
        store: &ObservationStore,
        run: &str,
        events: Vec<RunEvent>,
    ) -> anyhow::Result<Vec<Value>> {
        let mut stored = Vec::new();
        for event in store
            .filter_client_tool_results(run, run, events, 2)
            .await?
        {
            let written = store
                .persist_run_event(run, run, &event, 2)
                .await?
                .expect("result event");
            // 经公开重放视图观察落盘结果：逐项 tool_id / content / is_error。
            let replayed = store.replay(written.sequence - 1).await?;
            let event = replayed
                .into_iter()
                .find(|candidate| candidate.sequence == written.sequence)
                .expect("replayed result event");
            stored.extend(
                event.payload["results"]
                    .as_array()
                    .cloned()
                    .unwrap_or_default(),
            );
        }
        Ok(stored)
    }

    #[tokio::test]
    async fn content_batches_commit_in_order_and_rollback_together() -> anyhow::Result<()> {
        let directory = tempfile::tempdir()?;
        let pool = crate::test_db::migrated_sqlite_file_pool(directory.path()).await?;
        let store = ObservationStore::Sqlite(pool.clone(), FlightRecorderEngine::degraded());
        admit_tool_run(&store, "batch", None, "alice").await?;
        let batch = vec![
            (
                RunEvent::ClientVisibleContent {
                    text: "你好".repeat(1024),
                    parts: Vec::new(),
                    block_id: "test-block:item:0".into(),
                    item: Value::Null,
                    complete: true,
                },
                Some("block-a".into()),
                2,
            ),
            (
                RunEvent::ClientVisibleContent {
                    text: "世界".into(),
                    parts: Vec::new(),
                    block_id: "test-block:item:0".into(),
                    item: Value::Null,
                    complete: true,
                },
                Some("block-b".into()),
                3,
            ),
        ];
        let committed = store.persist_run_events("batch", "batch", &batch).await?;
        assert!(committed[0].sequence < committed[1].sequence);
        let replay = store.replay(committed[0].sequence - 1).await?;
        assert_eq!(replay[0].payload["text"], "你好".repeat(1024));
        assert_eq!(replay[1].payload["text"], "世界");
        let boundary = committed[1].sequence;
        let invalid = vec![
            (
                RunEvent::ClientVisibleContent {
                    text: "must rollback".into(),
                    parts: Vec::new(),
                    block_id: "test-block:item:0".into(),
                    item: Value::Null,
                    complete: true,
                },
                Some("rollback".into()),
                4,
            ),
            (
                RunEvent::ModelTurnStarted {
                    retention_detached: false,
                    model_turn_id: "duplicate".into(),
                    route_id: "route".into(),
                    route_purpose: None,
                    model_display_name: None,
                    estimated_input_tokens: None,
                },
                None,
                4,
            ),
            (
                RunEvent::ModelTurnStarted {
                    retention_detached: false,
                    model_turn_id: "duplicate".into(),
                    route_id: "route".into(),
                    route_purpose: None,
                    model_display_name: None,
                    estimated_input_tokens: None,
                },
                None,
                4,
            ),
        ];
        assert!(
            store
                .persist_run_events("batch", "batch", &invalid)
                .await
                .is_err()
        );
        assert!(store.replay(boundary).await?.is_empty());
        assert!(
            !store
                .replay(0)
                .await?
                .iter()
                .any(|event| event.payload.to_string().contains("must rollback"))
        );
        store
            .persist_run_events(
                "batch",
                "batch",
                &[(
                    RunEvent::ClientVisibleContent {
                        text: "delayed block".into(),
                        parts: Vec::new(),
                        block_id: "test-block:item:0".into(),
                        item: Value::Null,
                        complete: true,
                    },
                    Some("late".into()),
                    2,
                )],
            )
            .await?;
        let activity: (i64, i64) = sqlx::query_as(
            "SELECT i.last_active_at,r.last_active_at FROM interaction_observations i JOIN inference_run_observations r ON r.interaction_id=i.id WHERE r.id='batch'",
        ).fetch_one(&pool).await?;
        assert_eq!(
            activity,
            (3, 3),
            "late content must not move activity backwards"
        );
        pool.close().await;
        Ok(())
    }

    /// 事件边界合同：过滤事件不占号，批次与夹入单事件严格递增，
    /// 失败批次整体回滚且游标/last_event_sequence 停在最新提交事件。
    async fn interleaved_batch_scenario(store: &ObservationStore) -> anyhow::Result<()> {
        let wire = || RunEvent::Wire {
            direction: "outbound".into(),
            transport: "sse".into(),
            protocol: "responses".into(),
            message_type: "request".into(),
            model_turn_id: None,
            attempt_id: None,
            status_code: None,
            url: None,
            headers: crate::flight_recorder::WireHeaders::Empty,
            payload: Value::Null.into(),
        };
        let empty_credentials = || RunEvent::CredentialMappingsCreated {
            discoveries: Vec::new(),
            omitted_discoveries: 0,
        };
        admit_tool_run_at(store, "interleaved", None, "alice", 1).await?;

        let first = store
            .persist_run_events(
                "interleaved",
                "interleaved",
                &[
                    (wire(), None, 2),
                    (empty_credentials(), None, 2),
                    (
                        RunEvent::ClientVisibleContent {
                            text: "a".into(),
                            parts: Vec::new(),
                            block_id: "test-block:item:0".into(),
                            item: Value::Null,
                            complete: true,
                        },
                        None,
                        2,
                    ),
                ],
            )
            .await?;
        assert_eq!(first.len(), 1, "filtered events must not persist");

        let skipped = store
            .persist_run_events(
                "interleaved",
                "interleaved",
                &[(wire(), None, 2), (empty_credentials(), None, 2)],
            )
            .await?;
        assert!(skipped.is_empty());

        let single = store
            .persist_run_event(
                "interleaved",
                "interleaved",
                &RunEvent::ObservationGap {
                    reason: "single".into(),
                },
                3,
            )
            .await?
            .expect("single event");
        assert_eq!(single.sequence, first[0].sequence + 1);

        let second = store
            .persist_run_events(
                "interleaved",
                "interleaved",
                &[
                    (wire(), None, 4),
                    (
                        RunEvent::ModelTurnStarted {
                            retention_detached: false,
                            model_turn_id: "interleaved-turn".into(),
                            route_id: "route".into(),
                            route_purpose: None,
                            model_display_name: None,
                            estimated_input_tokens: None,
                        },
                        None,
                        4,
                    ),
                    (
                        RunEvent::ClientVisibleContent {
                            text: "b".into(),
                            parts: Vec::new(),
                            block_id: "test-block:item:0".into(),
                            item: Value::Null,
                            complete: true,
                        },
                        None,
                        4,
                    ),
                ],
            )
            .await?;
        assert_eq!(second.len(), 2);
        assert_eq!(second[0].sequence, single.sequence + 1);
        assert!(second[0].sequence < second[1].sequence);

        // 批内 Model Turn 主键冲突令整批回滚。
        let boundary = second[1].sequence;
        let failing = vec![
            (
                RunEvent::ClientVisibleContent {
                    text: "x".into(),
                    parts: Vec::new(),
                    block_id: "test-block:item:0".into(),
                    item: Value::Null,
                    complete: true,
                },
                None,
                5,
            ),
            (
                RunEvent::ModelTurnStarted {
                    retention_detached: false,
                    model_turn_id: "interleaved-turn".into(),
                    route_id: "route".into(),
                    route_purpose: None,
                    model_display_name: None,
                    estimated_input_tokens: None,
                },
                None,
                5,
            ),
        ];
        assert!(
            store
                .persist_run_events("interleaved", "interleaved", &failing)
                .await
                .is_err()
        );
        assert!(store.replay(boundary).await?.is_empty());

        let after = store
            .persist_run_event(
                "interleaved",
                "interleaved",
                &RunEvent::ObservationGap {
                    reason: "single".into(),
                },
                6,
            )
            .await?
            .expect("post-rollback event");
        if matches!(store, ObservationStore::Sqlite(..)) {
            assert_eq!(after.sequence, boundary + 1);
        } else {
            assert!(after.sequence > boundary);
        }
        assert_eq!(store.max_sequence().await?, after.sequence);
        let last_sequence: i64 = match store {
            ObservationStore::Sqlite(pool, _) => sqlx::query_scalar(
                "SELECT last_event_sequence FROM inference_run_observations WHERE id='interleaved'",
            )
            .fetch_one(pool)
            .await?,
            ObservationStore::Postgres(pool, _) => sqlx::query_scalar(
                "SELECT last_event_sequence FROM inference_run_observations WHERE id='interleaved'",
            )
            .fetch_one(pool)
            .await?,
        };
        assert_eq!(last_sequence, after.sequence);

        // 生产者时间可以与入队顺序不同：保留原事件时间和序号，但活跃时间取最大值。
        let reordered = store
            .persist_run_events(
                "interleaved",
                "interleaved",
                &[
                    (
                        RunEvent::ObservationGap {
                            reason: "newer".into(),
                        },
                        None,
                        10,
                    ),
                    (
                        RunEvent::ObservationGap {
                            reason: "older".into(),
                        },
                        None,
                        9,
                    ),
                ],
            )
            .await?;
        assert_eq!(
            (reordered[0].occurred_at, reordered[1].occurred_at),
            (10, 9)
        );
        assert!(reordered[0].sequence < reordered[1].sequence);
        let sql = match store {
            ObservationStore::Sqlite(..) => {
                "SELECT i.last_active_at,r.last_active_at FROM interaction_observations i JOIN inference_run_observations r ON r.interaction_id=i.id WHERE r.id='interleaved'"
            }
            ObservationStore::Postgres(..) => {
                "SELECT (extract(epoch FROM i.last_active_at)*1000)::bigint,(extract(epoch FROM r.last_active_at)*1000)::bigint FROM interaction_observations i JOIN inference_run_observations r ON r.interaction_id=i.id WHERE r.id='interleaved'"
            }
        };
        let activity: (i64, i64) = match store {
            ObservationStore::Sqlite(pool, _) => sqlx::query_as(sql).fetch_one(pool).await?,
            ObservationStore::Postgres(pool, _) => sqlx::query_as(sql).fetch_one(pool).await?,
        };
        assert_eq!(activity, (10, 10), "late events cannot hide newer activity");

        admit_waiting_scenario_run(
            store,
            "interleaved",
            "delayed-admission",
            Some("interleaved"),
        )
        .await?;
        let activity: (i64, i64) = match store {
            ObservationStore::Sqlite(pool, _) => sqlx::query_as(sql).fetch_one(pool).await?,
            ObservationStore::Postgres(pool, _) => sqlx::query_as(sql).fetch_one(pool).await?,
        };
        assert_eq!(
            activity,
            (10, 10),
            "late admission cannot move interaction activity backwards"
        );
        Ok(())
    }

    #[tokio::test]
    async fn filtered_events_and_interleaved_batches_share_one_sequence_order() -> anyhow::Result<()>
    {
        let directory = tempfile::tempdir()?;
        let pool = crate::test_db::migrated_sqlite_file_pool(directory.path()).await?;
        let store = ObservationStore::Sqlite(pool.clone(), FlightRecorderEngine::degraded());
        interleaved_batch_scenario(&store).await?;
        pool.close().await;
        Ok(())
    }

    #[tokio::test]
    async fn postgres_interleaved_batches_when_configured() -> anyhow::Result<()> {
        let Ok(url) = std::env::var("DB_URL") else {
            eprintln!("跳过 PostgreSQL 动态验证：未显式设置 DB_URL");
            return Ok(());
        };
        let (isolated, pool) = crate::test_db::pg18_fixture(&url, 0, 1).await?;
        let result = async {
            let store = ObservationStore::Postgres(pool.clone(), FlightRecorderEngine::degraded());
            interleaved_batch_scenario(&store).await?;
            pending_tools_replacement_scenario(&store).await?;
            delivered_markers_replacement_scenario(&store).await?;
            // 先交付后结束时，节点补写和项目内候选必须在同批次立即可见。
            let (result, committed) = store
                .with_batch(false, async {
                    store
                        .finish_run_with_completion(
                            "pending-root",
                            "pending-root",
                            &RunOutcome {
                                client_output_committed: true,
                                delivery: None,
                                delivery_completed_at: Some(3),
                                status: "completed".into(),
                                terminal_reason: None,
                                generation_node_id: Some("final-node".into()),
                                generation_root_id: None,
                            },
                            5,
                            false,
                            None,
                        )
                        .await?;
                    // pending_tools_replacement_scenario 最后用 empty 覆盖了 second。
                    assert!(
                        store
                            .tail_sources_by_hashes("alice", None, "other", &["second".into()], 9)
                            .await?
                            .is_empty()
                    );
                    store
                        .tail_sources_by_hashes("alice", None, "other", &["empty".into()], 9)
                        .await
                })
                .await;
            assert_eq!(
                result?,
                [(
                    "pending-root".into(),
                    "pending-root".into(),
                    Some("final-node".into()),
                    Some(chrono::DateTime::UNIX_EPOCH.date_naive())
                )]
            );
            assert!(committed?);
            tail_candidates_scenario(&store).await
        }
        .await;
        pool.close().await;
        let cleanup = isolated.cleanup().await;
        result?;
        cleanup?;
        Ok(())
    }

    #[tokio::test]
    async fn replay_lists_client_visible_content_across_model_turns() -> anyhow::Result<()> {
        let directory = tempfile::tempdir()?;
        let pool = crate::test_db::migrated_sqlite_file_pool(directory.path()).await?;
        let store = ObservationStore::Sqlite(pool.clone(), FlightRecorderEngine::degraded());
        admit_tool_run(&store, "turns", None, "alice").await?;
        let turn = |id: &str| RunEvent::ModelTurnStarted {
            retention_detached: false,
            model_turn_id: id.into(),
            route_id: "route".into(),
            route_purpose: None,
            model_display_name: None,
            estimated_input_tokens: None,
        };
        let text = |text: &str| RunEvent::ClientVisibleContent {
            text: text.into(),
            parts: Vec::new(),
            block_id: "test-block:item:0".into(),
            item: Value::Null,
            complete: true,
        };
        // 首个 Turn 之前无输出：不产生前导分隔；同批与跨批的 Turn 边界都要分隔；无输出的 Turn 不叠加分隔。
        for batch in [
            vec![turn("t1"), text("first")],
            vec![turn("t2")],
            vec![turn("t3"), text("second"), turn("t4"), text("third")],
        ] {
            let events: Vec<_> = batch.into_iter().map(|event| (event, None, 2)).collect();
            store.persist_run_events("turns", "turns", &events).await?;
        }
        let visible: Vec<String> = store
            .replay(0)
            .await?
            .into_iter()
            .filter(|event| event.kind == "client_visible_content")
            .map(|event| {
                event.payload["text"]
                    .as_str()
                    .unwrap_or_default()
                    .to_owned()
            })
            .collect();
        assert_eq!(visible, ["first", "second", "third"]);
        pool.close().await;
        Ok(())
    }

    #[tokio::test]
    async fn unknown_tool_result_breaks_replay_baseline() -> anyhow::Result<()> {
        let directory = tempfile::tempdir()?;
        let pool = crate::test_db::migrated_sqlite_file_pool(directory.path()).await?;
        let store = ObservationStore::Sqlite(pool.clone(), FlightRecorderEngine::degraded());
        admit_tool_run(&store, "root", None, "alice").await?;
        store
            .persist_run_event(
                "root",
                "root",
                &RunEvent::ClientToolHandoff {
                    tool_id: "call".into(),
                    name: "probe".into(),
                    input: None,
                },
                2,
            )
            .await?;
        let result = |content| RunEvent::ClientToolResult {
            tool_id: "call".into(),
            content,
            is_error: false,
        };
        let known = serde_json::json!("known");
        store_tool_batch(&store, "root", vec![result(known.clone())]).await?;
        let batch = store_tool_batch(
            &store,
            "root",
            vec![result(Value::Null), result(known.clone())],
        )
        .await?;
        assert_eq!(
            batch
                .iter()
                .map(|event| &event["content"])
                .collect::<Vec<_>>(),
            [&Value::Null, &known]
        );
        store_tool_batch(&store, "root", vec![result(Value::Null)]).await?;
        let after_unknown = store_tool_batch(&store, "root", vec![result(known.clone())]).await?;
        assert_eq!(
            after_unknown
                .iter()
                .map(|event| &event["content"])
                .collect::<Vec<_>>(),
            [&known]
        );
        pool.close().await;
        Ok(())
    }

    #[tokio::test]
    async fn tool_results_follow_call_boundaries_and_principal_lineage_after_restart()
    -> anyhow::Result<()> {
        let directory = tempfile::tempdir()?;
        let pool = crate::test_db::migrated_sqlite_file_pool(directory.path()).await?;
        let store = ObservationStore::Sqlite(pool.clone(), FlightRecorderEngine::degraded());
        let handoff = || RunEvent::ClientToolHandoff {
            tool_id: "call".into(),
            name: "probe".into(),
            input: None,
        };
        let result = |text: &str, is_error| RunEvent::ClientToolResult {
            tool_id: "call".into(),
            content: serde_json::json!({"result": text}),
            is_error,
        };
        admit_tool_run(&store, "root", None, "alice").await?;
        store
            .persist_run_event("root", "root", &handoff(), 2)
            .await?;
        let first = store_tool_batch(
            &store,
            "root",
            vec![result("original", false), result("original", false)],
        )
        .await?;
        assert_eq!(
            first,
            [
                serde_json::json!({"tool_id":"call", "content":{"result":"original"}, "is_error":false})
            ]
        );
        admit_tool_run(&store, "child", Some("root"), "alice").await?;
        assert!(
            store_tool_batch(&store, "child", vec![result("original", false)])
                .await?
                .is_empty()
        );
        let transitions = store_tool_batch(
            &store,
            "child",
            vec![
                result("changed", false),
                result("changed", false),
                result("changed", true),
                result("original", false),
            ],
        )
        .await?;
        assert_eq!(
            transitions
                .iter()
                .map(|event| (&event["content"]["result"], &event["is_error"]))
                .collect::<Vec<_>>(),
            [
                (&serde_json::json!("changed"), &serde_json::json!(false)),
                (&serde_json::json!("changed"), &serde_json::json!(true)),
                (&serde_json::json!("original"), &serde_json::json!(false)),
            ]
        );
        // Same ID is a new call after a new handoff, even with the same result body.
        store
            .persist_run_event("child", "child", &handoff(), 2)
            .await?;
        assert_eq!(
            store_tool_batch(&store, "child", vec![result("original", false)]).await?,
            first
        );
        store_tool_batch(&store, "child", vec![result("branch-only", false)]).await?;
        admit_tool_run(&store, "sibling", Some("root"), "alice").await?;
        assert_eq!(
            store_tool_batch(&store, "sibling", vec![result("branch-only", false)]).await?[0]["content"],
            serde_json::json!({"result":"branch-only"})
        );
        admit_tool_run(&store, "foreign", Some("child"), "bob").await?;
        assert_eq!(
            store_tool_batch(&store, "foreign", vec![result("branch-only", false)]).await?[0]["content"],
            serde_json::json!({"result":"branch-only"})
        );
        // No observed handoff means call identity is unknown, not a dedup permission.
        admit_tool_run(&store, "unknown", None, "alice").await?;
        let unknown = store_tool_batch(
            &store,
            "unknown",
            vec![result("original", false), result("original", false)],
        )
        .await?;
        assert_eq!(unknown, [first[0].clone(), first[0].clone()]);
        drop(store);
        pool.close().await;
        let pool = crate::test_db::migrated_sqlite_file_pool(directory.path()).await?;
        let store = ObservationStore::Sqlite(pool.clone(), FlightRecorderEngine::degraded());
        admit_tool_run(&store, "restarted", Some("child"), "alice").await?;
        assert!(
            store_tool_batch(&store, "restarted", vec![result("branch-only", false)])
                .await?
                .is_empty()
        );
        let mut connection = pool.begin_write().await?;
        sqlx::query("DROP TABLE observation_events")
            .execute(&mut *connection)
            .await?;
        connection.commit().await?;
        assert!(
            store
                .filter_client_tool_results(
                    "restarted",
                    "restarted",
                    vec![result("branch-only", false)],
                    2
                )
                .await
                .is_err()
        );
        pool.close().await;
        Ok(())
    }

    #[tokio::test]
    async fn event_batch_waits_for_concurrent_sqlite_commit_before_reading_cursor()
    -> anyhow::Result<()> {
        let directory = tempfile::tempdir()?;
        let pool = crate::test_db::migrated_sqlite_file_pool(directory.path()).await?;
        let store = ObservationStore::Sqlite(pool.clone(), FlightRecorderEngine::degraded());
        admit_tool_run(&store, "batch-race", None, "alice").await?;
        let mut writer_tx = pool.begin_write().await?;
        sqlx::query("UPDATE inference_run_observations SET last_active_at=2 WHERE id='batch-race'")
            .execute(&mut *writer_tx)
            .await?;
        let batch_store = store.clone();
        let (started_tx, started_rx) = tokio::sync::oneshot::channel();
        let mut batch = tokio::spawn(async move {
            started_tx.send(()).expect("signal event batch start");
            batch_store
                .persist_run_events(
                    "batch-race",
                    "batch-race",
                    &[(
                        RunEvent::ClientVisibleContent {
                            text: "preserved output".into(),
                            parts: Vec::new(),
                            block_id: "race-block:item:0".into(),
                            item: Value::Null,
                            complete: true,
                        },
                        None,
                        3,
                    )],
                )
                .await
        });
        started_rx.await?;
        let pending = tokio::time::timeout(Duration::from_millis(250), &mut batch).await;
        writer_tx.commit().await?;
        assert!(
            pending.is_err(),
            "event batch must wait rather than fail a WAL snapshot upgrade: {pending:?}"
        );
        let committed = batch.await??;
        assert_eq!(committed[0].kind, "client_visible_content");
        let visible: Vec<String> = store
            .replay(0)
            .await?
            .into_iter()
            .filter(|event| event.kind == "client_visible_content")
            .map(|event| {
                event.payload["text"]
                    .as_str()
                    .unwrap_or_default()
                    .to_owned()
            })
            .collect();
        assert_eq!(visible, ["preserved output"]);
        pool.close().await;
        Ok(())
    }

    #[tokio::test]
    async fn child_admission_waits_for_a_concurrent_sqlite_writer() -> anyhow::Result<()> {
        let directory = tempfile::tempdir()?;
        let pool = crate::test_db::migrated_sqlite_file_pool(directory.path()).await?;
        let store = ObservationStore::Sqlite(pool.clone(), FlightRecorderEngine::degraded());
        let start = |id: &str| RunStart {
            id: id.into(),
            principal: "test-principal".into(),
            api_key_id: None,
            api_key_name: None,
            route_id: "test-route".into(),
            model_display_name: None,
            ingress_protocol: "responses".into(),
        };
        store
            .admit(Admission {
                metadata: None,
                start: &start("parent-run"),
                interaction_id: "parent",
                generation_root_id: Some("root"),
                generation_parent_id: None,
                has_new_user: true,
                ingress_received_at: 0,
                parent_run_id: None,
                parent_interaction_id: None,
                debug_enabled: false,
                inferred_retry: false,
                grouping_reason: "new_root",
                diagnostic_source_run_id: None,
                interrupt_parent: false,
                follow_ups: &[],
                now: 1,
            })
            .await?;

        let writer_tx = pool.begin_write().await?;
        let child_store = store.clone();
        let child_start = start("child-run");
        let (started_tx, started_rx) = tokio::sync::oneshot::channel();
        let mut admission = tokio::spawn(async move {
            started_tx.send(()).expect("signal admission start");
            child_store
                .admit(Admission {
                    metadata: None,
                    start: &child_start,
                    interaction_id: "child",
                    generation_root_id: Some("root"),
                    generation_parent_id: None,
                    has_new_user: true,
                    ingress_received_at: 0,
                    parent_run_id: Some("parent-run"),
                    parent_interaction_id: Some("parent"),
                    debug_enabled: false,
                    inferred_retry: false,
                    grouping_reason: "new_root",
                    diagnostic_source_run_id: None,
                    interrupt_parent: true,
                    follow_ups: &[],
                    now: 2,
                })
                .await
        });
        started_rx.await?;
        let pending = tokio::time::timeout(Duration::from_millis(250), &mut admission).await;
        writer_tx.commit().await?;
        assert!(
            pending.is_err(),
            "child admission must wait for the writer, not lose its observation: {pending:?}"
        );
        admission.await??;

        let child = store
            .get_interaction("child", ForestQuery::default())
            .await?
            .expect("persisted child Interaction");
        assert_eq!(
            child.interaction.parent_interaction_id.as_deref(),
            Some("parent")
        );
        assert_eq!(
            child
                .root
                .interactions
                .iter()
                .map(|item| item.id.as_str())
                .collect::<Vec<_>>(),
            ["parent", "child"]
        );
        assert_eq!(child.runs[0].parent_run_id.as_deref(), Some("parent-run"));
        let parent = store
            .get_interaction("parent", ForestQuery::default())
            .await?
            .expect("persisted parent Interaction");
        assert!(parent.runs[0].user_interrupted);
        pool.close().await;
        Ok(())
    }

    #[tokio::test]
    async fn continuation_admission_supersedes_waiting_parent_run() -> anyhow::Result<()> {
        let pool = crate::test_db::migrated_sqlite_pool_unleased().await?;
        let store = ObservationStore::Sqlite(pool.clone(), FlightRecorderEngine::degraded());
        admit_waiting_scenario_run(&store, "chain", "parent", None).await?;
        finish_scenario_run(&store, "chain", "parent", "waiting_client").await?;
        admit_waiting_scenario_run(&store, "chain", "child", Some("parent")).await?;
        let detail = store
            .get_interaction("chain", ForestQuery::default())
            .await?
            .unwrap();
        let parent = detail.runs.iter().find(|run| run.id == "parent").unwrap();
        assert_eq!(parent.status, "superseded");
        assert_eq!(parent.terminal_reason.as_deref(), Some("superseded"));
        assert!(!parent.user_interrupted);
        let supersession = parent
            .events
            .iter()
            .find(|e| e.kind == "run_state_changed")
            .unwrap();
        assert_eq!(supersession.payload["superseded_by"], "child");
        assert_eq!(supersession.payload["status"], "superseded");
        assert_eq!(
            detail
                .runs
                .iter()
                .find(|run| run.id == "child")
                .unwrap()
                .status,
            "running"
        );
        // 接替判定不回写被接替 Run 的请求活动时间（新活动归属续接 Run）。
        let parent_activity: i64 = sqlx::query_scalar(
            "SELECT last_active_at FROM inference_run_observations WHERE id='parent'",
        )
        .fetch_one(&pool)
        .await?;
        assert_eq!(parent_activity, 3);
        pool.close().await;
        Ok(())
    }

    #[tokio::test]
    async fn interrupt_sweep_marks_only_leaf_waits_interrupted() -> anyhow::Result<()> {
        let pool = crate::test_db::migrated_sqlite_pool_unleased().await?;
        let store = ObservationStore::Sqlite(pool.clone(), FlightRecorderEngine::degraded());
        admit_waiting_scenario_run(&store, "swept", "leafwait", None).await?;
        finish_scenario_run(&store, "swept", "leafwait", "waiting_client").await?;
        admit_waiting_scenario_run(&store, "swept", "supwait", None).await?;
        finish_scenario_run(&store, "swept", "supwait", "waiting_client").await?;
        // 修复前的遗留形态：等待 Run 已有续接子节点但状态仍停在 waiting_client。
        let mut tx = pool.begin_write().await?;
        sqlx::query("INSERT INTO inference_run_observations (id,interaction_id,parent_run_id,ingress_protocol,route_id,status,debug_enabled,started_at,last_active_at) VALUES ('supchild','swept','supwait','responses','route','running',0,1,1)")
            .execute(&mut *tx).await?;
        tx.commit().await?;
        admit_waiting_scenario_run(&store, "swept", "crosswait", None).await?;
        finish_scenario_run(&store, "swept", "crosswait", "waiting_client").await?;
        // 其他 Interaction 的新分支不算续接，不解除本交互内的等待叶。
        admit_waiting_scenario_run(&store, "other", "xchild", Some("crosswait")).await?;
        let mut tx = pool.begin_write().await?;
        interrupt_predecessors_sqlite(&mut tx, "swept", 9).await?;
        tx.commit().await?;
        let detail = store
            .get_interaction("swept", ForestQuery::default())
            .await?
            .unwrap();
        let leaf = detail.runs.iter().find(|run| run.id == "leafwait").unwrap();
        assert_eq!(leaf.status, "user_interrupted");
        assert!(leaf.user_interrupted);
        let superseded = detail.runs.iter().find(|run| run.id == "supwait").unwrap();
        assert_eq!(superseded.status, "superseded");
        assert_eq!(superseded.terminal_reason.as_deref(), Some("superseded"));
        assert!(!superseded.user_interrupted);
        let cross = detail
            .runs
            .iter()
            .find(|run| run.id == "crosswait")
            .unwrap();
        assert_eq!(cross.status, "user_interrupted");
        assert!(cross.user_interrupted);
        // 新输入打断属于新 Interaction 的活动：被打断 Run 与 Interaction
        // 保留各自的最后请求时刻，不被判定时刻推到当前窗口。
        let activity: Vec<(String, i64, i64)> = sqlx::query_as(
            "SELECT r.id,r.last_active_at,i.last_active_at FROM inference_run_observations r JOIN interaction_observations i ON i.id=r.interaction_id WHERE r.interaction_id='swept' ORDER BY r.id",
        )
        .fetch_all(&pool)
        .await?;
        assert_eq!(
            activity,
            [
                ("crosswait".to_string(), 3, 3),
                ("leafwait".to_string(), 3, 3),
                ("supchild".to_string(), 1, 3),
                ("supwait".to_string(), 3, 3)
            ]
        );
        pool.close().await;
        Ok(())
    }

    #[tokio::test]
    async fn delayed_terminal_cleanup_preserves_last_request_activity() -> anyhow::Result<()> {
        let pool = crate::test_db::migrated_sqlite_pool_unleased().await?;
        let store = ObservationStore::Sqlite(pool.clone(), FlightRecorderEngine::degraded());
        // waiting_client Run 的真实活动停在 t=3；连接关闭判定远晚于它。
        admit_waiting_scenario_run(&store, "closed", "closed", None).await?;
        store
            .persist_run_event(
                "closed",
                "closed",
                &RunEvent::ClientToolHandoff {
                    tool_id: "call".into(),
                    name: "probe".into(),
                    input: None,
                },
                2,
            )
            .await?;
        finish_scenario_run(&store, "closed", "closed", "waiting_client").await?;
        // 已完成 Run 残留 running model turn，最后一个观察句柄延迟释放。
        admit_tool_run(&store, "gap", None, "alice").await?;
        store
            .persist_run_event(
                "gap",
                "gap",
                &RunEvent::ModelTurnStarted {
                    retention_detached: false,
                    model_turn_id: "gap-turn".into(),
                    route_id: "route".into(),
                    route_purpose: None,
                    model_display_name: None,
                    estimated_input_tokens: None,
                },
                2,
            )
            .await?;
        finish_scenario_run(&store, "gap", "gap", "completed").await?;
        let disconnected = store
            .disconnect_waiting_client("closed", 1_000_000)
            .await?
            .expect("waiting leaf disconnects");
        // 判定时刻仍记录在事件上用于展示，但不能写成请求活动时间。
        assert_eq!(disconnected.occurred_at, 1_000_000);
        let gap = store
            .finalize_activity("gap", "gap", 2_000_000)
            .await?
            .expect("residual activity closes as observation gap");
        assert_eq!(gap.kind, "observation_gap");
        assert_eq!(gap.occurred_at, 2_000_000);
        let activity: Vec<(String, i64, i64)> = sqlx::query_as(
            "SELECT r.id,r.last_active_at,i.last_active_at FROM inference_run_observations r JOIN interaction_observations i ON i.id=r.interaction_id WHERE r.id IN ('closed','gap') ORDER BY r.id",
        )
        .fetch_all(&pool)
        .await?;
        assert_eq!(
            activity,
            [("closed".to_string(), 3, 3), ("gap".to_string(), 3, 3)],
            "delayed cleanup is a judgment, not new request activity"
        );
        let recent = store
            .query_forest(ForestQuery {
                start_at: Some(900_000),
                end_at: Some(2_100_000),
                ..Default::default()
            })
            .await?;
        assert!(
            recent.roots.is_empty(),
            "interrupted history must stay out of the recent window"
        );
        let history = store
            .query_forest(ForestQuery {
                start_at: Some(0),
                end_at: Some(600_000),
                ..Default::default()
            })
            .await?;
        assert_eq!(
            history
                .roots
                .iter()
                .map(|root| root.id.as_str())
                .collect::<Vec<_>>(),
            ["gap", "closed"],
            "interrupted roots stay on their last real activity page"
        );
        pool.close().await;
        Ok(())
    }

    #[test]
    fn attempt_attrs_drop_debug_url_but_preserve_cost() -> anyhow::Result<()> {
        let payload =
            serde_json::json!({"upstream_url":"local", "cost_basis":"usage", "attempt_id":"a"});
        let attrs = encode_event_attrs("target_attempt_started", &payload)?.unwrap();
        let decoded: Value = serde_json::from_slice(&crate::storage_codec::decode(&attrs)?)?;
        assert_eq!(
            decoded,
            serde_json::json!({"attempt_id":"a", "cost_basis":"usage"})
        );
        let terminal = encode_event_attrs("target_attempt_finished", &payload)?.unwrap();
        assert_eq!(
            serde_json::from_slice::<Value>(&crate::storage_codec::decode(&terminal)?)?,
            payload
        );
        Ok(())
    }

    #[test]
    fn attrs_exclude_only_top_level_kind() -> anyhow::Result<()> {
        let nested = serde_json::json!({"kind": "tool_input", "args": [{"kind": 1}]});
        let payload = serde_json::json!({"kind": "platform_tool_started", "input": nested});
        let attrs = encode_attrs(&payload)?.unwrap();
        let decoded: Value = serde_json::from_slice(&crate::storage_codec::decode(&attrs)?)?;
        assert_eq!(decoded, serde_json::json!({"input": nested}));
        assert!(encode_attrs(&Value::Null)?.is_none());
        Ok(())
    }

    #[tokio::test]
    async fn sqlite_finish_preserves_first_delivery_tail_and_terminal_stats() -> anyhow::Result<()>
    {
        let directory = tempfile::tempdir()?;
        let pool = crate::test_db::migrated_sqlite_file_pool(directory.path()).await?;
        let store = ObservationStore::Sqlite(pool.clone(), FlightRecorderEngine::degraded());

        // 交付晚于收尾时，活动时间取交付时间，完成时间仍取实际结束时刻。
        admit_waiting_scenario_run(&store, "merged-ok", "merged-ok", None).await?;
        let pending_tools = vec!["tool-1".to_owned()];
        let delivered_markers = vec!["marker-1".to_owned()];
        let finished = store
            .finish_run_with_completion(
                "merged-ok",
                "merged-ok",
                &RunOutcome {
                    client_output_committed: true,
                    delivery: None,
                    delivery_completed_at: Some(12),
                    status: "completed".into(),
                    terminal_reason: None,
                    generation_node_id: Some("gen-ok".into()),
                    generation_root_id: Some("merged-ok".into()),
                },
                10,
                false,
                Some(ClientCompletionWrite {
                    delivered_at: 15,
                    waiting_client: false,
                    tail: Some(TailSource {
                        principal: "alice",
                        last_unit_hash: "hash-ok",
                        pending_tool_ids: &pending_tools,
                        delivered_markers: &delivered_markers,
                        expires_at: 99_999,
                    }),
                }),
            )
            .await?;
        assert_eq!(finished.occurred_at, 15);
        assert_eq!(finished.payload["status"], "completed");
        assert_eq!(finished.payload["finished_at"], 10);
        assert_eq!(finished.payload["delivery_completed_at"], 15);
        assert_eq!(finished.payload["client_output_committed"], true);
        let tail_node: Option<String> = sqlx::query_scalar(
            "SELECT generation_node_id FROM observation_tail_sources WHERE run_id='merged-ok'",
        )
        .fetch_one(&pool)
        .await?;
        assert_eq!(tail_node.as_deref(), Some("gen-ok"));
        let (req_count, term_count, fail_count): (i64, i64, i64) = sqlx::query_as(
            "SELECT request_count, terminal_request_count, failed_request_count \
             FROM stats_usage_checkpoints WHERE source_kind='run' AND source_id='merged-ok' AND scope='global'",
        )
        .fetch_one(&pool)
        .await?;
        assert_eq!((req_count, term_count, fail_count), (1, 1, 0));

        // 重复交付（先 persist_client_completion 再 finish_run_with_completion 带更大 delivered_at）：
        // delivery_completed_at 保持首次值，last_active_at 不吸收重复的 completion.delivered_at。
        admit_waiting_scenario_run(&store, "dup-deliv", "dup-deliv", None).await?;
        assert!(
            store
                .persist_client_completion("dup-deliv", "dup-deliv", 5, false, None)
                .await?
                .is_some()
        );
        let dup_event = store
            .finish_run_with_completion(
                "dup-deliv",
                "dup-deliv",
                &RunOutcome {
                    client_output_committed: true,
                    delivery: None,
                    delivery_completed_at: Some(9),
                    status: "completed".into(),
                    terminal_reason: None,
                    generation_node_id: None,
                    generation_root_id: None,
                },
                8,
                false,
                Some(ClientCompletionWrite {
                    delivered_at: 50,
                    waiting_client: false,
                    tail: None,
                }),
            )
            .await?;
        assert_eq!(dup_event.occurred_at, 8);
        assert_eq!(dup_event.payload["delivery_completed_at"], 5);

        // 已有子 Run 的 waiting_client 必须同时更新状态和原因。
        admit_waiting_scenario_run(&store, "sup-case", "sup-parent", None).await?;
        admit_waiting_scenario_run(&store, "sup-case", "sup-child", Some("sup-parent")).await?;
        let sup_event = store
            .finish_run_with_completion(
                "sup-case",
                "sup-parent",
                &RunOutcome {
                    client_output_committed: true,
                    delivery: None,
                    delivery_completed_at: Some(12),
                    status: "waiting_client".into(),
                    terminal_reason: None,
                    generation_node_id: Some("gen-sup".into()),
                    generation_root_id: Some("sup-case".into()),
                },
                14,
                false,
                Some(ClientCompletionWrite {
                    delivered_at: 12,
                    waiting_client: true,
                    tail: None,
                }),
            )
            .await?;
        assert_eq!(sup_event.payload["status"], "superseded");
        assert_eq!(sup_event.payload["terminal_reason"], "superseded");

        // 中断后的独立交付不能覆盖原有的中断原因。
        admit_waiting_scenario_run(&store, "ui-comp", "ui-comp", None).await?;
        admit_new_user_after_receipt(&store, "ui-comp", 4).await?;
        let comp_event = store
            .persist_client_completion("ui-comp", "ui-comp", 6, false, None)
            .await?
            .expect("first completion records state");
        assert_eq!(comp_event.payload["status"], "user_interrupted");
        let ui_reason: Option<String> = sqlx::query_scalar(
            "SELECT terminal_reason FROM inference_run_observations WHERE id='ui-comp'",
        )
        .fetch_one(&pool)
        .await?;
        assert_eq!(ui_reason.as_deref(), Some("user_interrupted"));

        // 轮次结束既扣减后台任务，也推进活动时间。
        admit_waiting_scenario_run(&store, "turn-merge", "turn-merge", None).await?;
        store
            .persist_run_event(
                "turn-merge",
                "turn-merge",
                &RunEvent::ModelTurnStarted {
                    retention_detached: false,
                    model_turn_id: "turn-merge-1".into(),
                    route_id: "route".into(),
                    route_purpose: None,
                    model_display_name: None,
                    estimated_input_tokens: None,
                },
                5,
            )
            .await?;
        let bg_before: i64 = sqlx::query_scalar(
            "SELECT background_active FROM inference_run_observations WHERE id='turn-merge'",
        )
        .fetch_one(&pool)
        .await?;
        assert_eq!(bg_before, 1);
        store
            .persist_turn_finish(
                "turn-merge",
                "turn-merge",
                &RunEvent::ModelTurnFinished {
                    retention_detached: false,
                    model_turn_id: "turn-merge-1".into(),
                    status: "completed".into(),
                },
                20,
                None,
            )
            .await?;
        let (bg_after, last_active): (i64, i64) = sqlx::query_as(
            "SELECT background_active, last_active_at FROM inference_run_observations WHERE id='turn-merge'",
        )
        .fetch_one(&pool)
        .await?;
        assert_eq!((bg_after, last_active), (0, 20));

        pool.close().await;
        Ok(())
    }

    #[tokio::test]
    #[ignore = "requires STRAVIA_TEST_POSTGRES_URL pointing to an isolated test database"]
    async fn postgres_batch_reads_own_writes_and_isolates_statement_errors() -> anyhow::Result<()> {
        let url = std::env::var("STRAVIA_TEST_POSTGRES_URL")?;
        let pool = sqlx::postgres::PgPoolOptions::new()
            .max_connections(2)
            .connect(&url)
            .await?;
        let store = ObservationStore::Postgres(pool.clone(), FlightRecorderEngine::degraded());
        let (writes, commit) = store
            .with_batch(false, async {
                // 临时表只能在当前连接读取，外部连接通过事务状态核对可见边界。
                let xid: String = pg_write!(pool, |tx| {
                    sqlx::query(
                        "CREATE TEMP TABLE batch_events (sequence INT PRIMARY KEY) ON COMMIT DROP",
                    )
                    .execute(&mut *tx)
                    .await?;
                    let id = sqlx::query_scalar(
                        "INSERT INTO batch_events VALUES (1) RETURNING pg_current_xact_id()::text",
                    )
                    .fetch_one(&mut *tx)
                    .await?;
                    Ok(id)
                })?;
                let state: String = sqlx::query_scalar("SELECT pg_xact_status($1::text::xid8)")
                    .bind(&xid)
                    .fetch_one(&pool)
                    .await?;
                assert_eq!(state, "in progress");
                let first: i32 = pg_read!(pool, |conn| {
                    sqlx::query_scalar("SELECT sequence FROM batch_events")
                        .fetch_one(conn)
                        .await?
                });
                assert_eq!(first, 1);
                let invalid_read: anyhow::Result<i32> = async {
                    Ok(pg_read!(pool, |conn| {
                        sqlx::query_scalar("SELECT 1/0").fetch_one(conn).await?
                    }))
                }
                .await;
                assert!(invalid_read.is_err());
                let duplicate: anyhow::Result<()> = pg_write!(pool, |tx| {
                    sqlx::query("INSERT INTO batch_events VALUES (2), (1)")
                        .execute(&mut *tx)
                        .await?;
                    Ok(())
                });
                assert!(duplicate.is_err());
                pg_write!(pool, |tx| {
                    sqlx::query("INSERT INTO batch_events VALUES (3)")
                        .execute(&mut *tx)
                        .await?;
                    Ok(())
                })?;
                let ids: Vec<i32> = pg_read!(pool, |conn| {
                    sqlx::query_scalar("SELECT sequence FROM batch_events ORDER BY sequence")
                        .fetch_all(conn)
                        .await?
                });
                assert_eq!(ids, [1, 3]);
                Ok::<_, anyhow::Error>(xid)
            })
            .await;
        let xid = writes?;
        assert!(commit?);
        let state: String = sqlx::query_scalar("SELECT pg_xact_status($1::text::xid8)")
            .bind(&xid)
            .fetch_one(&pool)
            .await?;
        assert_eq!(state, "committed");

        // 故意在保存点里吞掉 SQL 错误，令 RELEASE 失败。驱动层的 COMMIT 可能返回
        // ROLLBACK 完成标签；批边界必须拒绝发布，而不是将它当作成功。
        let (writes, commit) = store
            .with_batch(false, async {
                let xid: String = pg_write!(pool, |tx| {
                    Ok(sqlx::query_scalar("SELECT pg_current_xact_id()::text")
                        .fetch_one(&mut *tx)
                        .await?)
                })?;
                let unresolved: anyhow::Result<()> = async {
                    pg_write!(pool, |tx| {
                        assert!(sqlx::query("SELECT 1/0").execute(&mut *tx).await.is_err());
                        Ok(())
                    })
                }
                .await;
                assert!(unresolved.is_err());
                Ok::<_, anyhow::Error>(xid)
            })
            .await;
        let xid = writes?;
        assert!(commit.is_err());
        let state: String = sqlx::query_scalar("SELECT pg_xact_status($1::text::xid8)")
            .bind(&xid)
            .fetch_one(&pool)
            .await?;
        assert_eq!(state, "aborted");
        pool.close().await;
        Ok(())
    }

    // 相同 Attempt ID 的补发不能吞掉新的 Turn，也不能挪动已登记的尝试归属。
    async fn paired_start_scenario(store: &ObservationStore) -> anyhow::Result<()> {
        let run = "paired-turns";
        admit_tool_run_at(store, run, None, "owner", 1).await?;
        let (writes, commit) = store
            .with_batch(true, async {
                for (id, at) in [("first-turn", 40), ("next-turn", 10)] {
                    let turn = RunEvent::ModelTurnStarted {
                        model_turn_id: id.into(),
                        retention_detached: false,
                        route_id: "route".into(),
                        route_purpose: None,
                        model_display_name: None,
                        estimated_input_tokens: Some(7),
                    };
                    let attempt = RunEvent::TargetAttemptStarted {
                        model_turn_id: id.into(),
                        attempt_id: "same-attempt".into(),
                        target_id: "target".into(),
                        backend_kind: crate::types::BackendKind::Provider,
                        provider_id: Some(id.into()),
                        provider_name: Some(id.into()),
                        worker_id: None,
                        worker_name: None,
                        engine_id: None,
                        route_purpose: None,
                        upstream_model: "model".into(),
                        protocol: "responses".into(),
                        upstream_url: "http://localhost".into(),
                        cost_basis: None,
                    };
                    let merged = attrs_without_kind(&attempt)?;
                    assert!(!merged.contains_key("upstream_url"));
                    assert_eq!(merged["attempt_id"], "same-attempt");
                    store
                        .persist_turn_start(
                            run,
                            run,
                            TurnStart {
                                turn: &turn,
                                at,
                                attempt: Some(&attempt),
                                attempt_at: at + 1,
                                leading: &[],
                                input: None,
                                input_at: at,
                                tool_results: &[],
                                tools_first: false,
                            },
                        )
                        .await?
                        .context("admitted run exists")?;
                }
                Ok::<_, anyhow::Error>(())
            })
            .await;
        writes?;
        assert!(commit?);
        let sql = "SELECT m.id,a.provider_id,a.started_at,r.background_active,i.last_active_at,
                       m.last_event_sequence=i.last_event_sequence
                   FROM model_turn_observations m
                   JOIN inference_run_observations r ON r.id=m.run_id
                   JOIN interaction_observations i ON i.id=m.interaction_id
                   LEFT JOIN target_attempt_observations a ON a.model_turn_id=m.id
                   WHERE r.id='paired-turns' ORDER BY m.last_event_sequence";
        type Snapshot = (String, Option<String>, Option<i64>, i64, i64, bool);
        let rows: Vec<Snapshot> = match store {
            ObservationStore::Sqlite(pool, _) => sqlx::query_as(sql).fetch_all(pool).await?,
            ObservationStore::Postgres(pool, _) => {
                type Time = chrono::DateTime<chrono::Utc>;
                sqlx::query_as::<_, (String, Option<String>, Option<Time>, i64, Time, bool)>(sql)
                    .fetch_all(pool)
                    .await?
                    .into_iter()
                    .map(|(id, provider, start, count, active, last)| {
                        (
                            id,
                            provider,
                            start.map(|t| t.timestamp_millis()),
                            count,
                            active.timestamp_millis(),
                            last,
                        )
                    })
                    .collect()
            }
        };
        assert_eq!(
            rows,
            [
                (
                    "first-turn".into(),
                    Some("first-turn".into()),
                    Some(41),
                    2,
                    40,
                    false
                ),
                ("next-turn".into(), None, None, 2, 40, true),
            ]
        );
        Ok(())
    }

    async fn run_watermark_scenario(store: &ObservationStore) -> anyhow::Result<()> {
        let content = RunEvent::ClientVisibleContent {
            text: "later activity".into(),
            parts: Vec::new(),
            block_id: "watermark:item:0".into(),
            item: Value::Null,
            complete: true,
        };
        let (writes, commit) = store
            .with_batch(true, async {
                for id in ["wm-active", "wm-delivered", "wm-finished"] {
                    admit_tool_run_at(store, id, None, "alice", 1).await?;
                    store.persist_run_event(id, id, &content, 42).await?;
                }
                let last = store
                    .persist_run_event("wm-active", "wm-active", &content, 9)
                    .await?
                    .unwrap();
                let delivery = store
                    .persist_client_completion("wm-delivered", "wm-delivered", 7, false, None)
                    .await?
                    .unwrap();
                assert_eq!(delivery.occurred_at, 42);
                finish_scenario_run(store, "wm-finished", "wm-finished", "completed").await?;
                Ok::<_, anyhow::Error>((last.sequence, delivery.sequence))
            })
            .await;
        let (active, delivered) = writes?;
        assert!(commit?);
        let sql = "SELECT r.id,r.last_active_at,i.last_active_at,r.last_event_sequence,i.last_event_sequence,
            r.finished_at, r.delivery_completed_at, e.occurred_at FROM inference_run_observations r
            JOIN interaction_observations i ON i.id=r.interaction_id
            JOIN observation_events e ON e.sequence=r.last_event_sequence
            WHERE r.id IN ('wm-active','wm-delivered','wm-finished') ORDER BY r.id";
        type Snapshot = (String, i64, i64, i64, i64, Option<i64>, Option<i64>, i64);
        let rows: Vec<Snapshot> = match store {
            ObservationStore::Sqlite(pool, _) => sqlx::query_as(sql).fetch_all(pool).await?,
            ObservationStore::Postgres(pool, _) => {
                type Time = chrono::DateTime<chrono::Utc>;
                sqlx::query_as::<
                    _,
                    (
                        String,
                        Time,
                        Time,
                        i64,
                        i64,
                        Option<Time>,
                        Option<Time>,
                        Time,
                    ),
                >(sql)
                .fetch_all(pool)
                .await?
                .into_iter()
                .map(|(id, run, interaction, rs, is, finish, delivery, event)| {
                    (
                        id,
                        run.timestamp_millis(),
                        interaction.timestamp_millis(),
                        rs,
                        is,
                        finish.map(|t| t.timestamp_millis()),
                        delivery.map(|t| t.timestamp_millis()),
                        event.timestamp_millis(),
                    )
                })
                .collect()
            }
        };
        let finished = store.max_sequence().await?;
        assert_eq!(
            rows,
            [
                ("wm-active".into(), 42, 42, active, active, None, None, 9),
                (
                    "wm-delivered".into(),
                    42,
                    42,
                    delivered,
                    delivered,
                    Some(7),
                    Some(7),
                    42
                ),
                (
                    "wm-finished".into(),
                    42,
                    42,
                    finished,
                    finished,
                    Some(3),
                    Some(3),
                    42
                ),
            ]
        );
        Ok(())
    }

    #[tokio::test]
    async fn sqlite_watermarks_preserve_out_of_order_activity() -> anyhow::Result<()> {
        let pool = crate::test_db::migrated_sqlite_pool().await?;
        let store = ObservationStore::Sqlite(pool.clone(), FlightRecorderEngine::degraded());
        paired_start_scenario(&store).await?;
        run_watermark_scenario(&store).await?;
        pool.close().await;
        Ok(())
    }

    #[tokio::test]
    async fn activity_batch_preserves_reactivation_until_a_newer_status() -> anyhow::Result<()> {
        let pool = crate::test_db::migrated_sqlite_pool().await?;
        let store = ObservationStore::Sqlite(pool.clone(), FlightRecorderEngine::degraded());
        for id in ["reactivated", "settled"] {
            admit_tool_run(&store, id, None, "alice").await?;
        }
        let mut seed = pool.begin_write().await?;
        sqlx::query("UPDATE inference_run_observations SET status='waiting_client'")
            .execute(&mut *seed)
            .await?;
        sqlx::query("UPDATE interaction_observations SET status='waiting_client'")
            .execute(&mut *seed)
            .await?;
        seed.commit().await?;
        let (writes, commit) = store
            .with_batch(true, async {
                for id in ["reactivated", "settled"] {
                    sqlite_write!(pool, |tx| {
                        EventWrites::new(id, id)
                            .flush_sqlite(
                                &mut tx,
                                Some(Progress::Refresh {
                                    sequence: 10,
                                    at: 30,
                                    background_delta: 1,
                                    input_sequence: Some(10),
                                    defer_projection: true,
                                }),
                            )
                            .await
                    })?;
                    // 更高序号、较早发生的时间及无状态更新都不能撤销前一命令。
                    sqlite_write!(pool, |tx| {
                        EventWrites::new(id, id)
                            .flush_sqlite(
                                &mut tx,
                                Some(Progress::Activity {
                                    sequence: 11,
                                    at: 25,
                                }),
                            )
                            .await?;
                        finish_ordered_sqlite(&mut tx, None, id, 25, 11, false).await
                    })?;
                }
                sqlite_write!(pool, |tx| {
                    EventWrites::new("settled", "settled")
                        .flush_sqlite(
                            &mut tx,
                            Some(Progress::Refresh {
                                sequence: 12,
                                at: 40,
                                background_delta: -1,
                                input_sequence: None,
                                defer_projection: true,
                            }),
                        )
                        .await
                })
            })
            .await;
        writes?;
        commit?;
        let rows: Vec<(String, i64, i64, i64)> = sqlx::query_as("SELECT status,last_active_at,last_event_sequence,input_sequence FROM interaction_observations ORDER BY id").fetch_all(&pool).await?;
        assert_eq!(
            rows,
            [
                ("running".into(), 30, 11, 10),
                ("waiting_client".into(), 40, 12, 10)
            ]
        );
        Ok(())
    }

    #[tokio::test]
    async fn cancelled_first_write_cannot_rewind_another_writers_cursor() -> anyhow::Result<()> {
        let pool = crate::test_db::migrated_sqlite_pool().await?;
        let store = ObservationStore::Sqlite(pool.clone(), FlightRecorderEngine::degraded());
        let (writes, commit) = store
            .with_batch(true, async {
                let (allocated, ready) = tokio::sync::oneshot::channel();
                let first = async {
                    sqlite_write!(pool, |tx| {
                        let _seq = next_sqlite(&mut tx).await?;
                        allocated.send(()).unwrap();
                        std::future::pending::<anyhow::Result<()>>().await
                    })
                };
                tokio::select! {
                    result = first => panic!("first write unexpectedly completed: {result:?}"),
                    signal = ready => signal?,
                }
                // 新任务不继承当前批上下文，模拟另一个 writer 在两次获取写锁之间提交。
                let other = store.clone();
                let sequence = tokio::spawn(async move {
                    admit_tool_run(&other, "other-one", None, "alice").await?;
                    admit_tool_run(&other, "other-two", None, "alice").await?;
                    other.max_sequence().await
                })
                .await??;
                assert!(store.mark_observation_gap("other-one").await?);
                Ok::<_, anyhow::Error>(sequence)
            })
            .await;
        let sequence = writes?;
        assert!(commit?);
        assert_eq!(store.max_sequence().await?, sequence);
        admit_tool_run(&store, "third", None, "alice").await?;
        assert!(store.max_sequence().await? > sequence);
        pool.close().await;
        Ok(())
    }

    #[tokio::test]
    async fn sqlite_batch_first_write_failure_rolls_back_and_later_savepoints_isolate()
    -> anyhow::Result<()> {
        let directory = tempfile::tempdir()?;
        let pool = crate::test_db::migrated_sqlite_file_pool(directory.path()).await?;
        let store = ObservationStore::Sqlite(pool.clone(), FlightRecorderEngine::degraded());
        let ((), commit_result) = store
            .with_batch(true, async {
                // 1) First write fails (missing interaction/run): outer tx must roll back cleanly.
                let first_err = store
                    .persist_ordered_run_events(
                        "missing-interaction",
                        "missing-run",
                        &[(
                            RunEvent::ClientVisibleContent {
                                text: "ghost".into(),
                                parts: Vec::new(),
                                block_id: "b:item:0".into(),
                                item: Value::Null,
                                complete: true,
                            },
                            None,
                            1,
                        )],
                        &[],
                    )
                    .await;
                assert!(first_err.is_err());
                assert!(
                    !store.batch_hold_exceeded(Duration::ZERO),
                    "rolled-back first write must clear opened_at_ns"
                );

                // 2) Next write succeeds (now opens outer tx cleanly) and is visible to in-batch reads.
                admit_tool_run(&store, "batch-iso", None, "alice")
                    .await
                    .expect("admit in batch");
                assert!(
                    store
                        .delivery_completed_at("batch-iso")
                        .await
                        .expect("in-batch read")
                        .is_none()
                );

                // 3) Third write fails inside savepoint: must not roll back step 2.
                let third_err = store
                    .persist_ordered_run_events(
                        "batch-iso",
                        "missing-run-2",
                        &[(
                            RunEvent::ClientVisibleContent {
                                text: "ghost-2".into(),
                                parts: Vec::new(),
                                block_id: "b:item:1".into(),
                                item: Value::Null,
                                complete: true,
                            },
                            None,
                            2,
                        )],
                        &[],
                    )
                    .await;
                assert!(third_err.is_err());
            })
            .await;
        assert!(commit_result?);
        let detail = store
            .get_interaction("batch-iso", ForestQuery::default())
            .await?;
        assert!(
            detail.is_some(),
            "step 2 must survive step 3 savepoint rollback"
        );
        let events: i64 = sqlx::query_scalar(
            "SELECT COUNT(*) FROM observation_events WHERE interaction_id='missing-interaction'",
        )
        .fetch_one(&pool)
        .await?;
        assert_eq!(events, 0);
        pool.close().await;
        Ok(())
    }

    #[tokio::test]
    async fn ordered_batch_interns_mixed_blocks_and_tools_and_skips_projection_signals()
    -> anyhow::Result<()> {
        let directory = tempfile::tempdir()?;
        let pool = crate::test_db::migrated_sqlite_file_pool(directory.path()).await?;
        let store = ObservationStore::Sqlite(pool.clone(), FlightRecorderEngine::degraded());
        admit_tool_run(&store, "mix-batch", None, "alice").await?;
        store
            .persist_run_events(
                "mix-batch",
                "mix-batch",
                &[
                    (
                        RunEvent::ModelTurnStarted {
                            retention_detached: false,
                            model_turn_id: "mix-turn".into(),
                            route_id: "route".into(),
                            route_purpose: None,
                            model_display_name: None,
                            estimated_input_tokens: None,
                        },
                        None,
                        2,
                    ),
                    (
                        RunEvent::TargetAttemptStarted {
                            model_turn_id: "mix-turn".into(),
                            attempt_id: "mix-att".into(),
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
                        None,
                        3,
                    ),
                ],
            )
            .await?;

        let emitted = store
            .persist_ordered_run_events(
                "mix-batch",
                "mix-batch",
                &[
                    (
                        RunEvent::GenerationAssociated {
                            root_id: "gen-root".into(),
                            parent_id: None,
                            has_new_user: true,
                        },
                        None,
                        4,
                    ),
                    (
                        RunEvent::ModelThinking {
                            model_turn_id: "mix-turn".into(),
                            attempt_id: "mix-att".into(),
                            text: "step-by-step".into(),
                            parts: Vec::new(),
                            block_id: "blk:item:0".into(),
                            item: Value::Null,
                            complete: true,
                        },
                        None,
                        5,
                    ),
                    (
                        RunEvent::ClientToolResult {
                            tool_id: "call-1".into(),
                            content: Value::String("tool-out".into()),
                            is_error: false,
                        },
                        None,
                        6,
                    ),
                    (RunEvent::ClientOutputCommitted, None, 7),
                    (
                        RunEvent::ClientVisibleContent {
                            text: "final-answer".into(),
                            parts: Vec::new(),
                            block_id: "blk:item:1".into(),
                            item: Value::Null,
                            complete: true,
                        },
                        None,
                        8,
                    ),
                    (
                        RunEvent::DeliveryFinished {
                            status: "completed".into(),
                            reason: None,
                        },
                        None,
                        9,
                    ),
                    (
                        RunEvent::UsageConfirmed {
                            model_turn_id: "mix-turn".into(),
                            attempt_id: "mix-att".into(),
                            usage: ConfirmedUsage {
                                input_tokens: Some(42),
                                output_tokens: Some(11),
                                ..Default::default()
                            },
                        },
                        None,
                        10,
                    ),
                ],
                &[],
            )
            .await?;
        let kinds: Vec<&str> = emitted.iter().map(|e| e.kind.as_str()).collect();
        assert_eq!(
            kinds,
            vec![
                "model_thinking",
                "client_tool_result",
                "client_visible_content"
            ]
        );
        let usage = store
            .attempt_usage("mix-att")
            .await?
            .expect("usage recorded");
        assert_eq!(usage.input_tokens, Some(42));
        assert_eq!(usage.output_tokens, Some(11));

        let detail = store
            .get_interaction("mix-batch", ForestQuery::default())
            .await?
            .expect("interaction detail");
        let run_events = &detail.runs[0].events;
        let thinking = run_events
            .iter()
            .find(|e| e.kind == "model_thinking")
            .expect("thinking event");
        assert_eq!(thinking.payload["text"], "step-by-step");
        let visible = run_events
            .iter()
            .find(|e| e.kind == "client_visible_content")
            .expect("visible event");
        assert_eq!(visible.payload["text"], "final-answer");
        let tool = run_events
            .iter()
            .find(|e| e.kind == "client_tool_result")
            .expect("tool result event");
        assert_eq!(tool.payload["results"][0]["tool_id"], "call-1");
        assert_eq!(tool.payload["results"][0]["content"], "tool-out");

        pool.close().await;
        Ok(())
    }
}
