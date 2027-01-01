mod attempt_usage;
mod settlement;
use crate::pg18::billing::BillingSettler;
pub(crate) use writer::redacted_persist_cause as billing_error;
mod attribution;
mod blocks;
mod bundle;
mod codec;
pub mod content_refs;
mod event_writes;
mod grouping;
mod hydrate;
mod live;
pub(crate) mod partition;
mod query;
#[cfg(test)]
mod read_tests;
mod recall;
#[cfg(test)]
mod recall_tests;
mod redaction;
mod retention;
pub mod scope;
// 跨 crate 测试需要直接驱动存储与对账；运行时通过 InteractionObservation 访问。
#[cfg(feature = "test-support")]
pub mod search_index_task;
#[cfg(not(feature = "test-support"))]
pub(crate) mod search_index_task;
#[cfg(test)]
mod search_index_tests;
#[cfg(feature = "test-support")]
pub mod store;
#[cfg(not(feature = "test-support"))]
mod store;
pub mod tail;
pub mod types;
pub mod upgrade;
pub mod upgrade_normalize;
mod writer;

pub use crate::flight_recorder::optimize_trace_directory;
pub use attempt_usage::{AttemptUsage, AttemptUsageSink, AttemptUsageTx};
pub use attribution::AdmissionFacts;
pub use bundle::hex;
pub(crate) use hydrate::{index_events_sqlite, terminal_events_sqlite};
pub use recall::*;
pub(crate) use redaction::quoted_value_end;
pub use redaction::{ProtectedSecrets, is_credential_key, redact_text, redact_url, redact_value};
pub use search_index_task::index_progress_inconsistent;
pub use types::*;

use parking_lot::Mutex;
use sqlx::{PgPool, SqlitePool};
use std::{
    collections::HashMap,
    path::PathBuf,
    sync::{
        Arc,
        atomic::{AtomicBool, AtomicI64, Ordering},
    },
};
use stravia_protocol_codec::accumulator::CanonicalPartIndex;
use tokio::sync::{broadcast, mpsc, oneshot};
use tokio_stream::wrappers::ReceiverStream;

use crate::flight_recorder::{
    DecisionCheckpoint, ErrorCause, FlightRecorderEngine, FlightTraceHandle, LinkedPlatformOpRef,
    PlatformErrorDetail, PlatformErrorPage, PlatformErrorQuery, RawTraceEvent, RedactionMode,
    TraceOwner, WireHeaders,
};
use bundle::BundleExport;
use store::ObservationStore;
use writer::WriterCommand;

#[derive(Clone)]
pub struct InteractionObservation {
    inner: Arc<Inner>,
}

/// 观察库所在后端的连接池；历史检索按后端生成 SQL。
#[derive(Clone, Copy)]
pub enum SearchPool<'a> {
    Sqlite(&'a SqlitePool),
    Postgres(&'a PgPool),
}

#[derive(Clone)]
pub struct ClientConnectionObservation {
    observation: InteractionObservation,
    waiting: Arc<Mutex<Option<Vec<String>>>>,
}

impl ClientConnectionObservation {
    pub fn new(observation: InteractionObservation) -> Self {
        Self {
            observation,
            waiting: Arc::new(Mutex::new(Some(Vec::new()))),
        }
    }

    pub fn waiting(&self, observer: &RunObserver) {
        let mut waiting = self.waiting.lock();
        if let Some(runs) = waiting.as_mut() {
            runs.push(observer.inner.run_id.clone());
        } else {
            self.disconnect(vec![observer.inner.run_id.clone()]);
        }
    }

    pub fn close(&self) {
        if let Some(runs) = self.waiting.lock().take() {
            self.disconnect(runs);
        }
    }

    fn disconnect(&self, runs: Vec<String>) {
        if runs.is_empty() {
            return;
        }
        let writer = self.observation.inner.writer.clone();
        let command = WriterCommand::ClientDisconnected {
            runs,
            occurred_at: writer::now(),
        };
        let perf_context = crate::performance::current_context();
        if let Err(error) = writer.try_send(command) {
            // 断线不阻塞传输清理；队列繁忙时仍按写者顺序提交状态更新。
            tokio::spawn(async move {
                if writer
                    .send_with_context(*error.into_inner(), perf_context)
                    .await
                    .is_err()
                {
                    tracing::warn!("client disconnect observation unavailable");
                }
            });
        }
    }
}

/// HTTP 客户端没有连接关闭信号；等待工具回传的叶 Run 闲置超过该窗口按
/// client_wait_expired 转 disconnected。窗口必须覆盖合法的长时客户端工具执行。
const WAITING_CLIENT_IDLE_MS: i64 = 24 * 60 * 60 * 1000;

/// 单个凭据命中事件最多记录的映射数。
const MAX_EVENT_DISCOVERIES: usize = 50;
/// 单个映射最多记录的位置数。
const MAX_DISCOVERY_LOCATORS: usize = 50;

// 最后一份引用可能在调用方退出后才由 writer 释放，覆盖取消时仍在提交的批次。
struct PurgeReset {
    pending: AtomicBool,
    updates: broadcast::Sender<ObservationUpdate>,
    trace_sequence: Arc<AtomicI64>,
}

impl Drop for PurgeReset {
    fn drop(&mut self) {
        if self.pending.load(Ordering::Acquire) {
            let _ = self.updates.send(ObservationUpdate::ResetRequired {
                snapshot_sequence: self.trace_sequence.load(Ordering::Acquire),
            });
        }
    }
}

struct Inner {
    billing: Option<BillingSettler>,
    store: ObservationStore,
    attempt_usage_sink: attempt_usage::SinkSlot,
    writer: writer::WriterSender,
    days: partition::DayHints,
    text_slots: Arc<tokio::sync::Semaphore>,
    writer_task: Mutex<Option<tokio::task::JoinHandle<()>>>,
    // 同一实例的调试清理与历史清理共享文件标记。
    clearing: tokio::sync::Mutex<()>,
    updates: broadcast::Sender<ObservationUpdate>,
    live_content: Arc<live::LiveState>,
    trace_sequence: Arc<AtomicI64>,
    metrics_upkeep: Mutex<Option<tokio::task::JoinHandle<()>>>,
    rolling_sweeper: Mutex<Option<tokio::task::JoinHandle<()>>>,
    retention: crate::history_retention::HistoryRetention,
    flight_recorder: FlightRecorderEngine,
    bundles: BundleExport,
    active_traces: Arc<Mutex<HashMap<String, FlightTraceHandle>>>,
    ephemeral_root: Option<PathBuf>,
    read_ahead_plan: tokio::sync::OnceCell<retention::ReadAheadPlan>,
    shutdown: stravia_runtime_contract::CancellationToken,
    stopped: AtomicBool,
}

impl InteractionObservation {
    #[tracing::instrument(
        target = "stravia::perf",
        name = "observation.maintenance.startup",
        skip_all
    )]
    pub async fn new(
        sqlite: Option<SqlitePool>,
        postgres: Option<PgPool>,
        data_dir: PathBuf,
        retention: crate::history_retention::HistoryRetention,
        persistent: bool,
        generation_chains: impl crate::seam::AncestorHistorySource + 'static,
    ) -> Self {
        let generation_chains: Arc<dyn crate::seam::AncestorHistorySource> =
            Arc::new(generation_chains);
        let billing = postgres.as_ref().map(BillingSettler::start);
        let performance_sqlite_pool = sqlite.clone();
        let performance_postgres_pool = postgres.clone();
        let ephemeral_root = (!persistent).then(|| {
            data_dir.join(format!(
                ".ephemeral-{}",
                stravia_runtime_contract::identifier::new_id()
            ))
        });
        let trace_data_dir = ephemeral_root.clone().unwrap_or(data_dir);
        let retention_days = retention.days();
        let flight_recorder = match tokio::task::spawn_blocking(move || {
            FlightRecorderEngine::new(trace_data_dir, retention_days)
        })
        .await
        {
            Ok(Ok(engine)) => engine,
            Ok(Err(error)) => {
                tracing::warn!(%error, "flight recorder storage unavailable");
                FlightRecorderEngine::degraded()
            }
            Err(error) => {
                tracing::warn!(%error, "flight recorder startup join failed");
                FlightRecorderEngine::degraded()
            }
        };
        let store = ObservationStore::new(sqlite, postgres, flight_recorder.clone())
            .expect("Gateway provides exactly one observation SQL backend");
        if let Err(error) = store.recover_after_restart().await {
            tracing::warn!(cause=%writer::redacted_persist_cause(&error), "observation restart recovery unavailable");
        }
        let trace_sequence = Arc::new(AtomicI64::new(match store.max_sequence().await {
            Ok(sequence) => sequence,
            Err(error) => {
                tracing::warn!(cause=%writer::redacted_persist_cause(&error), "observation sequence recovery unavailable");
                0
            }
        }));
        let (updates, _) = broadcast::channel(2048);
        let live_content = Arc::new(live::LiveState::default());
        let active_traces = Arc::new(Mutex::new(HashMap::new()));
        let model_rollup = Arc::new(tokio::sync::Notify::new());
        let attempt_usage_sink = attempt_usage::SinkSlot::default();
        let days = partition::DayHints::default();
        let (writer, task) = writer::spawn(
            days.clone(),
            writer::WriterDeps {
                attempt_usage_sink: attempt_usage_sink.clone(),
                model_rollup: Arc::clone(&model_rollup),
                store: store.clone(),
                flight_recorder: flight_recorder.clone(),
                retention: retention.clone(),
                updates: updates.clone(),
                trace_sequence: Arc::clone(&trace_sequence),
                active_traces: Arc::clone(&active_traces),
                live: Arc::clone(&live_content),
                generation_chains,
            },
        );
        let bundles = BundleExport::new(
            store.clone(),
            writer.clone(),
            flight_recorder.clone(),
            Arc::clone(&active_traces),
        );
        let shutdown = stravia_runtime_contract::CancellationToken::new();
        let sweeper_engine = flight_recorder.clone();
        let sweeper_store = store.clone();
        let sweeper_cancel = shutdown.clone();
        let pressured = writer.pressure_probe();
        let rolling_sweeper = tokio::spawn(async move {
            let mut model_tick = tokio::time::interval(std::time::Duration::from_secs(2));
            model_tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
            model_tick.tick().await;
            let mut rolling_tick = tokio::time::interval(std::time::Duration::from_secs(120));
            rolling_tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
            let mut platform_tick = tokio::time::interval(std::time::Duration::from_secs(900));
            platform_tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
            // 跳过立即触发的首拍，避免启动后立刻重复扫盘。
            rolling_tick.tick().await;
            platform_tick.tick().await;
            loop {
                tokio::select! {
                    biased;
                    _ = sweeper_cancel.cancelled() => break,
                    _ = async {
                        // 队列排空时立即并桶；连续高负载、重启遗留与未拿到事务锁的批次靠定时推进。
                        tokio::select! {
                            _ = model_rollup.notified() => (),
                            _ = model_tick.tick() => (),
                        }
                    } => {
                        // 有积压仍推进一批，空闲时用独立短事务追赶。取消或中断不改变读侧总数。
                        for _ in 0..8 {
                            match sweeper_store.fold_model_facts().await {
                                Ok(false) => break,
                                Ok(true) if sweeper_cancel.is_cancelled() => break,
                                Ok(true) if pressured() => {
                                    // 持续积压时也要消化未合并事实。每次仍只占一个短事务，
                                    // 有进展才提前下一拍，不增加空闲轮询或锁冲突重试。
                                    model_tick.reset_after(std::time::Duration::from_secs(1));
                                    break;
                                }
                                Ok(true) => tokio::task::yield_now().await,
                                Err(error) => {
                                    tracing::warn!(%error, "model breakdown rollup failed");
                                    break;
                                }
                            }
                        }
                    }
                    _ = rolling_tick.tick() => {
                        let now = chrono::Utc::now().timestamp_millis();
                        if let Err(error) = sweeper_engine.sweep_rolling(now).await {
                            tracing::debug!(%error, "flight recorder rolling sweep failed");
                        }
                    }
                    _ = platform_tick.tick() => {
                        let now = chrono::Utc::now().timestamp_millis();
                        if let Err(error) = sweeper_engine.sweep_platform_ops(now).await {
                            tracing::debug!(%error, "flight recorder platform op sweep failed");
                        }
                        if let Err(error) = sweeper_store.remove_orphan_manifests().await {
                            tracing::debug!(%error, "flight recorder orphan sweep failed");
                        }
                    }
                }
            }
        });
        Self {
            inner: Arc::new(Inner {
                billing,
                store,
                attempt_usage_sink,
                writer,
                days,
                text_slots: Arc::new(tokio::sync::Semaphore::new(writer::TEXT_SLOTS)),
                writer_task: Mutex::new(Some(task)),
                clearing: tokio::sync::Mutex::new(()),
                updates,
                live_content,
                trace_sequence,
                metrics_upkeep: Mutex::new(crate::performance::spawn_upkeep(
                    performance_sqlite_pool,
                    performance_postgres_pool,
                )),
                rolling_sweeper: Mutex::new(Some(rolling_sweeper)),
                retention,
                flight_recorder,
                bundles,
                active_traces,
                ephemeral_root,
                read_ahead_plan: tokio::sync::OnceCell::new(),
                shutdown,
                stopped: AtomicBool::new(false),
            }),
        }
    }

    /// 装配期为当前实例的写者安装一次接收器；重复安装返回错误，不回放历史。
    pub fn install_attempt_usage_sink(
        &self,
        sink: Arc<dyn AttemptUsageSink>,
    ) -> anyhow::Result<()> {
        self.inner
            .attempt_usage_sink
            .set(attempt_usage::InstalledSink::new(sink))
            .map_err(|_| anyhow::anyhow!("attempt usage sink already installed"))
    }

    pub fn flight_recorder(&self) -> &FlightRecorderEngine {
        &self.inner.flight_recorder
    }
    pub fn observe_ingress(&self, start: IngressStart) -> IngressObserver {
        let received_at = writer::now();
        // 保留一个控制槽，最终状态与 Trace 关闭不能被普通事件挤出队列。
        let finalization = self.inner.writer.clone().try_reserve_owned().ok();
        let trace = finalization.is_some().then(|| {
            self.inner.flight_recorder.create_trace(
                TraceOwner::RejectedRequest {
                    rejection_id: start.id.clone(),
                },
                String::new(),
                RedactionMode::Standard,
                received_at,
            )
        });
        let websocket = start.method == "WEBSOCKET";
        IngressObserver {
            observation: self.clone(),
            received_at,
            metadata: RequestMetadata::default(),
            start: Some(start),
            trace,
            finalization,
            rejection_id: None,
            websocket,
            unknown_field_paths: Vec::new(),
        }
    }
    /// 历史检索直接查询观察库；按后端分派，调用方无需处理「两者皆无」。
    pub fn search_pool(&self) -> SearchPool<'_> {
        match &self.inner.store {
            store::ObservationStore::Sqlite(pool, _) => SearchPool::Sqlite(pool),
            store::ObservationStore::Postgres(pool, _) => SearchPool::Postgres(pool),
        }
    }

    pub async fn query_forest(&self, q: ForestQuery) -> anyhow::Result<ForestPage> {
        self.inner.store.query_forest(q).await
    }
    pub async fn query_root_changes(
        &self,
        query: RootChangesQuery,
    ) -> anyhow::Result<RootChangesPage> {
        self.inner.store.query_root_changes(query).await
    }

    pub async fn get_interaction(
        &self,
        id: &str,
        filters: ForestQuery,
    ) -> anyhow::Result<Option<InteractionDetail>> {
        self.inner.store.get_interaction(id, filters).await
    }
    pub async fn get_interaction_events(
        &self,
        id: &str,
        query: InteractionEventsQuery,
    ) -> anyhow::Result<Option<InteractionEventsPage>> {
        self.inner.store.get_interaction_events(id, query).await
    }
    /// 批量解析交互主体；只在管理端确认存在未过期映射后调用。
    pub async fn interaction_principals(
        &self,
        ids: &[String],
    ) -> anyhow::Result<std::collections::HashMap<String, String>> {
        self.inner.store.interaction_principals(ids).await
    }
    pub async fn query_rejections(&self, q: RejectionQuery) -> anyhow::Result<RejectionPage> {
        self.inner.store.query_rejections(q).await
    }
    pub async fn get_rejection(&self, id: &str) -> anyhow::Result<Option<RejectionDetail>> {
        self.inner.store.get_rejection(id).await
    }
    pub async fn list_worker_target_attempts(
        &self,
        worker_id: &str,
        after: Option<(bool, i64, &str)>,
        limit: i64,
    ) -> anyhow::Result<(usize, Vec<WorkerTargetAttemptRecord>)> {
        self.inner
            .store
            .list_worker_target_attempts(worker_id, after, limit)
            .await
    }

    pub fn writer_queue_depth(&self) -> usize {
        writer::QUEUE_CAPACITY.saturating_sub(self.inner.writer.capacity())
    }

    pub fn debug_state(&self) -> DebugState {
        let mut state = self
            .inner
            .flight_recorder
            .debug_state(self.inner.retention.days());
        let active_partial = self
            .inner
            .active_traces
            .lock()
            .values()
            .filter(|trace| trace.manifest().status == "partial")
            .count() as u64;
        state.partial_trace_count = state.partial_trace_count.saturating_add(active_partial);
        state
    }
    pub async fn clear_debug(&self) -> anyhow::Result<DebugState> {
        let _guard = self.inner.clearing.lock().await;
        // 本地调试清理只等待已提交的固化动作，不依赖历史统计是否完整。
        self.writer_barrier(WriterCommand::DrainTraces).await?;
        for trace in self.inner.active_traces.lock().values() {
            trace.mark_partial("debug_data_cleared", true);
        }
        self.inner.flight_recorder.clear_all().await?;
        Ok(self.debug_state())
    }
    pub fn query_platform_errors(&self, query: PlatformErrorQuery) -> PlatformErrorPage {
        self.inner.flight_recorder.query_platform_errors(&query)
    }
    pub fn get_platform_error(&self, op_id: &str) -> Option<PlatformErrorDetail> {
        self.inner.flight_recorder.get_platform_error(op_id)
    }
    /// 共享保留期（`HistoryRetention`）变更后调用：PlatformOp 固化到期水位按当前天数重算，
    /// 并丢弃按旧窗口缓存的尾部来源。保留天数本身只存在于共享句柄里。
    pub async fn apply_retention_change(&self) -> anyhow::Result<DebugState> {
        self.inner
            .store
            .update_retention(self.inner.retention.days())
            .await?;
        if let Err(error) = self.inner.writer.send(WriterCommand::ClearTail).await {
            tracing::debug!(%error, "observation writer unavailable during retention update");
        }
        Ok(self.debug_state())
    }
    pub async fn clear_history(&self) -> anyhow::Result<ClearHistoryResult> {
        let _guard = self.inner.clearing.lock().await;
        if let Err(error) = self.inner.writer.send(WriterCommand::ClearTail).await {
            tracing::debug!(%error, "observation writer unavailable during history clear");
        }
        self.flush().await?;
        self.inner.store.mark_clear_tombstones().await?;
        self.purge_history(None).await
    }
    /// 统一历史扫描入口：`now` 与 `retention` 都由调用方给定，与其他域同一轮扫描。
    /// 超过保留期且已结束的交互整体清理，过期滚动池/平台错误固化与空闲等待客户端叶也在这里收口。
    /// 返回本轮清理的交互与拒绝记录数。
    #[tracing::instrument(
        target = "stravia::perf",
        name = "observation.maintenance.sweep",
        skip_all
    )]
    pub async fn sweep_history(
        &self,
        now: i64,
        retention: std::time::Duration,
    ) -> anyhow::Result<u64> {
        if let Err(error) = self.inner.flight_recorder.sweep_rolling(now).await {
            tracing::warn!(%error, "flight recorder rolling sweep failed");
        }
        if let Err(error) = self.inner.flight_recorder.sweep_platform_ops(now).await {
            tracing::warn!(%error, "flight recorder platform op sweep failed");
        }
        self.flush().await?;
        let cutoff = now.saturating_sub(i64::try_from(retention.as_millis()).unwrap_or(i64::MAX));
        let removed = self.purge_history(Some(cutoff)).await?;
        for event in self
            .inner
            .store
            .expire_idle_waiting_client(now, WAITING_CLIENT_IDLE_MS)
            .await?
        {
            self.inner
                .trace_sequence
                .fetch_max(event.sequence, Ordering::AcqRel);
            let _ = self.inner.updates.send(ObservationUpdate::Event(event));
        }
        Ok(removed
            .deleted_interactions
            .saturating_add(removed.deleted_rejections))
    }

    /// 启动时仍存活的旧副本可能随后过期。仅 PG 使用副本租约。
    pub async fn recover_expired_replicas(&self) {
        if let Err(error) = self.inner.store.recover_expired_replicas().await {
            tracing::warn!(cause=%writer::redacted_persist_cause(&error), "expired replica recovery unavailable");
        }
    }

    /// 索引任务复用 Observation 的存储连接，通知不经过推理写入路径。
    pub fn search_index_task(
        &self,
        sweeps: mpsc::Receiver<()>,
        cancellation: stravia_runtime_contract::CancellationToken,
    ) -> impl Future<Output = ()> + Send + 'static {
        partition::HINTS.scope(
            self.inner.days.clone(),
            search_index_task::run_with_pressure(
                self.inner.store.clone(),
                self.inner.updates.subscribe(),
                sweeps,
                cancellation,
                self.inner.writer.pressure_probe(),
            ),
        )
    }

    pub fn close_subscriptions(&self) {
        self.inner.shutdown.cancel();
        self.inner.live_content.close();
    }

    pub fn subscribe(&self, after: i64) -> ObservationStream {
        self.subscribe_scoped(after, None)
    }

    pub fn subscribe_scoped(&self, after: i64, project: Option<String>) -> ObservationStream {
        if self.inner.shutdown.is_cancelled() {
            return Box::pin(futures::stream::empty());
        }
        let store = self.inner.store.clone();
        let mut live = self.inner.updates.subscribe();
        let shutdown = self.inner.shutdown.clone();
        let (tx, rx) = mpsc::channel(256);
        tokio::spawn(async move {
            let producer = async {
                let max = match store.max_sequence().await {
                    Ok(max) => max,
                    Err(error) => {
                        tracing::warn!(cause=%writer::redacted_persist_cause(&error), "observation subscription sequence unavailable");
                        let _ = tx
                            .send(ObservationUpdate::ResetRequired {
                                snapshot_sequence: 0,
                            })
                            .await;
                        return;
                    }
                };
                // PG 的可见最大序号只作回放上界，不能当成已经安全交付的游标。
                let reset = if matches!(store, ObservationStore::Postgres(..)) {
                    0
                } else {
                    max
                };
                let min = match store.min_sequence().await {
                    Ok(min) => min,
                    Err(error) => {
                        tracing::warn!(cause=%writer::redacted_persist_cause(&error), "observation subscription cursor unavailable");
                        let _ = tx
                            .send(ObservationUpdate::ResetRequired {
                                snapshot_sequence: reset,
                            })
                            .await;
                        return;
                    }
                };
                if after > max
                    || (after > 0 && min.map_or(after < max, |min| after < min.saturating_sub(1)))
                {
                    // 过期游标需要重建快照。不能直接确认可见的 max，较小序号可能还未提交。
                    let snapshot_sequence = match store.snapshot_sequence().await {
                        Ok(sequence) => sequence,
                        Err(error) => {
                            tracing::warn!(cause=%writer::redacted_persist_cause(&error), "observation reset snapshot unavailable");
                            reset
                        }
                    };
                    let _ = tx
                        .send(ObservationUpdate::ResetRequired { snapshot_sequence })
                        .await;
                    return;
                }
                let mut last = after;
                let mut roots = RootIdCache::new(ROOT_ID_CACHE_CAPACITY);
                roots.project = project;
                if let Err(error) = replay_to(&store, &tx, &mut last, max, &mut roots).await {
                    if tx.is_closed() {
                        return;
                    }
                    tracing::warn!(cause=%writer::redacted_persist_cause(&error), "observation subscription replay unavailable");
                    let _ = tx
                        .send(ObservationUpdate::ResetRequired {
                            snapshot_sequence: reset,
                        })
                        .await;
                    return;
                }
                loop {
                    match live.recv().await {
                        Ok(ObservationUpdate::Event(event)) => {
                            if event.sequence <= last {
                                continue;
                            }
                            if event.sequence > last.saturating_add(1) {
                                let replay =
                                    replay_to(&store, &tx, &mut last, event.sequence, &mut roots)
                                        .await;
                                if let Err(error) = &replay {
                                    if tx.is_closed() {
                                        return;
                                    }
                                    tracing::warn!(cause=%writer::redacted_persist_cause(error), "observation subscription recovery unavailable");
                                }
                                if replay.is_err() || last < event.sequence {
                                    let _ = tx
                                        .send(ObservationUpdate::ResetRequired {
                                            snapshot_sequence: subscription_sequence(&store, last)
                                                .await,
                                        })
                                        .await;
                                    return;
                                }
                                continue;
                            }
                            let sequence = event.sequence;
                            if let Err(error) = send_change(&store, &tx, event, &mut roots).await {
                                if tx.is_closed() {
                                    return;
                                }
                                tracing::warn!(cause=%writer::redacted_persist_cause(&error), "observation change lookup unavailable");
                                let _ = tx
                                    .send(ObservationUpdate::ResetRequired {
                                        snapshot_sequence: subscription_sequence(&store, last)
                                            .await,
                                    })
                                    .await;
                                return;
                            }
                            last = sequence;
                        }
                        Ok(ObservationUpdate::ResetRequired { snapshot_sequence }) => {
                            let snapshot_sequence =
                                if matches!(store, ObservationStore::Postgres(..)) {
                                    last
                                } else {
                                    snapshot_sequence
                                };
                            if tx
                                .send(ObservationUpdate::ResetRequired { snapshot_sequence })
                                .await
                                .is_err()
                            {
                                return;
                            }
                        }
                        Ok(
                            ObservationUpdate::Change(_)
                            | ObservationUpdate::LiveContent(_)
                            | ObservationUpdate::LiveSnapshot { .. }
                            | ObservationUpdate::LiveGap { .. }
                            | ObservationUpdate::LiveFinished { .. },
                        ) => {}
                        Err(broadcast::error::RecvError::Lagged(_)) => {
                            let snapshot = subscription_sequence(&store, last).await;
                            let _ = tx
                                .send(ObservationUpdate::ResetRequired {
                                    snapshot_sequence: snapshot,
                                })
                                .await;
                            return;
                        }
                        Err(_) => return,
                    }
                }
            };
            tokio::select! {
                biased;
                _ = shutdown.cancelled() => {}
                _ = tx.closed() => {}
                () = producer => {}
            }
        });
        Box::pin(ReceiverStream::new(rx))
    }
    /// Scope immutable request IDs before opening their events, live stream or debug bundle.
    pub async fn in_project(
        &self,
        kind: &BundleResourceKind,
        id: &str,
        project: Option<&str>,
    ) -> anyhow::Result<bool> {
        let Some(project) = project else {
            return Ok(true);
        };
        match kind {
            BundleResourceKind::Interaction => Ok(self
                .inner
                .store
                .observation_root_id(id, Some(project))
                .await?
                .is_some()),
            BundleResourceKind::RejectedRequest => {
                self.inner.store.rejection_in_project(id, project).await
            }
            BundleResourceKind::PlatformOp => Ok(false),
        }
    }

    pub fn subscribe_live(&self, interaction_id: String) -> ObservationStream {
        self.inner.live_content.subscribe(interaction_id)
    }
    pub async fn issue_bundle_ticket(
        &self,
        request: BundleRequest,
    ) -> anyhow::Result<DownloadTicket> {
        self.inner.bundles.issue(request).await
    }
    pub async fn consume_bundle_ticket(&self, ticket: &str) -> anyhow::Result<BundleStream> {
        self.inner
            .bundles
            .consume(ticket)
            .map_err(anyhow::Error::new)
    }
    fn purge_reset(&self) -> Arc<PurgeReset> {
        Arc::new(PurgeReset {
            pending: AtomicBool::new(false),
            updates: self.inner.updates.clone(),
            trace_sequence: Arc::clone(&self.inner.trace_sequence),
        })
    }

    /// 领导副本预建后，每个完整日单独通过 Writer 的用量屏障。
    /// 争锁失败、非完整日或仍有活跃交互均由随后的常规 sweep 行删兜底。
    pub async fn maintain_partitions(
        &self,
        pool: &stravia_db::DbPool,
        lease: &dyn stravia_runtime_contract::replica_lease::ReplicaLease,
        now: chrono::DateTime<chrono::Utc>,
        days: std::num::NonZeroU32,
    ) -> anyhow::Result<()> {
        use crate::pg18::retention::{DailyPhase, prepare};
        use stravia_db::LeaderRunOutcome::Executed;
        let (prepared, cutoff) = prepare(pool, lease, now, days, DailyPhase::Prebuild).await?;
        self.flush().await?;
        if !matches!(prepared, Executed(_))
            || !matches!(
                prepare(pool, lease, now, days, DailyPhase::RecoverPending)
                    .await?
                    .0,
                Executed(_)
            )
        {
            return Ok(());
        }
        let maintainer = pool.partition_maintainer();
        let reset = self.purge_reset();
        let mut first_error = None;
        for day in maintainer.expired_history_days(cutoff.date_naive()).await? {
            let (done, receiver) = oneshot::channel();
            self.inner
                .writer
                .send(WriterCommand::Purge {
                    expired_before: Some(cutoff.timestamp_millis()),
                    day: Some((maintainer.clone(), day)),
                    reset: Arc::clone(&reset),
                    done,
                })
                .await
                .map_err(|_| anyhow::anyhow!("observation writer unavailable"))?;
            if let Err(error) = receiver
                .await
                .map_err(|_| anyhow::anyhow!("observation writer unavailable"))?
            {
                // 仅隔离单日数据库故障；用量屏障失败必须立即停止整轮。
                if !error.is::<stravia_runtime_contract::db::DbError>() {
                    return Err(error);
                }
                tracing::warn!(%day, %error, "observation partition removal failed; continuing with next day");
                first_error.get_or_insert(error);
            }
        }
        if let Some(error) = first_error {
            return Err(error);
        }
        Ok(())
    }

    async fn purge_history(
        &self,
        expired_before: Option<i64>,
    ) -> anyhow::Result<ClearHistoryResult> {
        let mut removed = ClearHistoryResult {
            deleted_interactions: 0,
            deleted_rejections: 0,
            skipped_active: 0,
        };
        let reset = self.purge_reset();
        loop {
            // 预读在写者任务之外进行：写者与全库写租约都只等删除本身。
            if let Some(cutoff) = expired_before {
                self.inner
                    .store
                    .read_ahead_expired(cutoff, &self.inner.read_ahead_plan)
                    .await?;
            }
            let (done, receiver) = oneshot::channel();
            self.inner
                .writer
                .send(WriterCommand::Purge {
                    expired_before,
                    reset: Arc::clone(&reset),
                    day: None,
                    done,
                })
                .await
                .map_err(|_| anyhow::anyhow!("observation writer unavailable"))?;
            let progress = receiver
                .await
                .map_err(|_| anyhow::anyhow!("observation writer unavailable"))??;
            removed.deleted_interactions = removed
                .deleted_interactions
                .saturating_add(progress.counts.deleted_interactions);
            removed.deleted_rejections = removed
                .deleted_rejections
                .saturating_add(progress.counts.deleted_rejections);
            removed.skipped_active = progress.counts.skipped_active;
            if !progress.has_more {
                return Ok(removed);
            }
        }
    }

    pub async fn flush(&self) -> anyhow::Result<()> {
        self.writer_barrier(WriterCommand::Barrier).await
    }

    async fn writer_barrier(
        &self,
        command: fn(oneshot::Sender<anyhow::Result<()>>) -> WriterCommand,
    ) -> anyhow::Result<()> {
        let (sender, receiver) = oneshot::channel();
        self.inner
            .writer
            .send(command(sender))
            .await
            .map_err(|_| anyhow::anyhow!("observation writer unavailable"))?;
        receiver
            .await
            .map_err(|_| anyhow::anyhow!("observation writer unavailable"))?
    }
    pub fn stop_background(&self) {
        self.close_subscriptions();
        if let Some(task) = self.inner.metrics_upkeep.lock().take() {
            task.abort();
        }
        if let Some(task) = self.inner.rolling_sweeper.lock().take() {
            task.abort();
        }
        if !self.inner.stopped.swap(true, Ordering::AcqRel) {
            let (tx, _) = oneshot::channel();
            let _ = self.inner.writer.try_send(WriterCommand::Shutdown(tx));
        }
    }
    pub async fn shutdown(&self) {
        self.close_subscriptions();
        if let Some(task) = self.inner.metrics_upkeep.lock().take() {
            task.abort();
        }
        if let Some(task) = self.inner.rolling_sweeper.lock().take() {
            task.abort();
        }
        self.inner.stopped.store(true, Ordering::Release);
        let task = { self.inner.writer_task.lock().take() };
        if let Some(task) = task {
            let (tx, rx) = oneshot::channel();
            if self
                .inner
                .writer
                .send(WriterCommand::Shutdown(tx))
                .await
                .is_ok()
                && let Err(error) = rx.await
            {
                tracing::debug!(%error, "observation writer dropped shutdown acknowledgement");
            }
            if let Err(error) = task.await {
                tracing::debug!(%error, "observation writer task failed during shutdown");
            }
        }
        // 展示收口期间仍允许在途尝试结算，最后再关闭计费入口并等待线程退出。
        if let Some(billing) = &self.inner.billing
            && let Err(error) = billing.shutdown().await
        {
            tracing::error!(cause=%billing_error(&error), "billing drain failed; recovery required");
        }
        self.inner.flight_recorder.shutdown().await;
        if let Some(root) = &self.inner.ephemeral_root
            && let Err(error) = tokio::fs::remove_dir_all(root).await
        {
            tracing::debug!(%error, root = %root.display(), "failed to remove ephemeral observation root");
        }
    }
}

async fn subscription_sequence(store: &ObservationStore, fallback: i64) -> i64 {
    if matches!(store, ObservationStore::Postgres(..)) {
        return fallback;
    }
    match store.max_sequence().await {
        Ok(sequence) => sequence,
        Err(error) => {
            tracing::warn!(cause=%writer::redacted_persist_cause(&error), "observation reset sequence unavailable");
            fallback
        }
    }
}

const ROOT_ID_CACHE_CAPACITY: usize = 2048;

struct RootIdCache {
    project: Option<String>,
    capacity: usize,
    entries: HashMap<String, String>,
    order: std::collections::VecDeque<String>,
}

impl RootIdCache {
    fn new(capacity: usize) -> Self {
        Self {
            capacity,
            project: None,
            entries: HashMap::with_capacity(capacity.min(64)),
            order: std::collections::VecDeque::with_capacity(capacity.min(64)),
        }
    }

    fn get(&self, id: &str) -> Option<&str> {
        self.entries.get(id).map(String::as_str)
    }

    fn insert(&mut self, id: String, root: String) {
        if self.capacity == 0 {
            return;
        }
        if let Some(existing) = self.entries.get_mut(&id) {
            *existing = root;
            return;
        }
        while self.entries.len() >= self.capacity {
            if let Some(oldest) = self.order.pop_front() {
                self.entries.remove(&oldest);
            } else {
                break;
            }
        }
        self.order.push_back(id.clone());
        self.entries.insert(id, root);
    }
}

async fn replay_to(
    store: &ObservationStore,
    sender: &mpsc::Sender<ObservationUpdate>,
    last: &mut i64,
    through: i64,
    roots: &mut RootIdCache,
) -> anyhow::Result<()> {
    while *last < through {
        let before = *last;
        for event in store.replay(before).await? {
            if event.sequence > through {
                break;
            }
            let sequence = event.sequence;
            send_change(store, sender, event, roots).await?;
            *last = sequence;
        }
        if *last == before {
            break;
        }
    }
    Ok(())
}

async fn send_change(
    store: &ObservationStore,
    sender: &mpsc::Sender<ObservationUpdate>,
    event: ObservationEvent,
    roots: &mut RootIdCache,
) -> anyhow::Result<()> {
    let root_id = match event.interaction_id.as_deref() {
        Some(id) => {
            if let Some(root) = roots.get(id) {
                Some(root.to_owned())
            } else {
                let root = store
                    .observation_root_id(id, roots.project.as_deref())
                    .await?;
                if root.is_none() && roots.project.is_some() {
                    return Ok(());
                }
                if let Some(root) = &root {
                    roots.insert(id.to_owned(), root.clone());
                }
                root
            }
        }
        None => {
            if let Some(project) = &roots.project {
                let Some(id) = event.rejection_id.as_deref() else {
                    return Ok(());
                };
                if !store.rejection_in_project(id, project).await? {
                    return Ok(());
                }
            }
            None
        }
    };
    sender
        .send(ObservationUpdate::Change(ObservationChange::from_event(
            event, root_id,
        )))
        .await
        .map_err(|_| anyhow::anyhow!("observation subscriber closed"))
}

#[derive(Default)]
pub struct RequestMetadata {
    api_key_owner_user_id: Option<String>,
    cli_user_id: Option<String>,
    model: Option<String>,
    api_key_id: Option<String>,
    api_key_name: Option<String>,
    project_id: Option<String>,
    project_name: Option<String>,
}

pub struct IngressObserver {
    received_at: i64,
    metadata: RequestMetadata,
    observation: InteractionObservation,
    start: Option<IngressStart>,
    trace: Option<FlightTraceHandle>,
    finalization: Option<writer::WriterPermit>,
    rejection_id: Option<String>,
    websocket: bool,
    unknown_field_paths: Vec<String>,
}

#[derive(Clone)]
pub struct IngressCapture {
    trace: FlightTraceHandle,
}

pub fn wire_headers_pairs(headers: &axum::http::HeaderMap) -> WireHeaders {
    if headers.is_empty() {
        return WireHeaders::Empty;
    }
    let pairs = headers
        .iter()
        .map(|(name, value)| (name.as_str().to_owned(), value.as_bytes().to_vec()))
        .collect();
    WireHeaders::Pairs(pairs)
}

pub fn wire_headers_pairs_for_async(headers: &axum::http::HeaderMap) -> WireHeaders {
    let mut encoded = wire_headers_pairs(headers);
    encoded.redact_in_place();
    encoded
}

impl IngressCapture {
    // 单个请求体的 Wire 捕获总量上限；不是 Trace 落盘容量配额。
    pub const MAX_BODY_BYTES: usize = 64 * 1024 * 1024;

    pub fn record(&self, event: RunEvent) {
        record_trace(&self.trace, None, None, event);
    }

    pub fn mark_partial(&self, reason: &'static str) {
        self.trace.mark_partial(reason, false);
    }
}

impl IngressObserver {
    pub fn set_model(&mut self, model: &str) {
        self.metadata.model = Some(model.to_owned());
    }

    pub fn set_authenticated_source(&mut self, key_id: &str, key_name: &str) {
        self.metadata.api_key_id = Some(key_id.to_owned());
        self.metadata.api_key_name = Some(key_name.to_owned());
    }

    pub fn set_authenticated_key_owner(&mut self, user_id: Option<&str>) {
        self.metadata.api_key_owner_user_id = user_id.map(str::to_owned);
    }

    pub fn set_authenticated_cli(&mut self, user_id: &str) {
        self.metadata.cli_user_id = Some(user_id.to_owned());
    }

    pub fn set_authenticated_project(&mut self, project_id: &str, project_name: &str) {
        self.metadata.project_id = Some(project_id.to_owned());
        self.metadata.project_name = Some(project_name.to_owned());
    }

    pub fn set_unknown_field_paths(&mut self, paths: Vec<String>) {
        self.unknown_field_paths = paths;
    }

    pub fn is_websocket(&self) -> bool {
        self.websocket
    }
    pub fn capture(&self) -> Option<IngressCapture> {
        self.trace.clone().map(|trace| IngressCapture { trace })
    }
    pub fn reject_pending(&mut self, outcome: RejectedOutcome) {
        self.reject_inner(outcome);
    }
    pub fn record_debug(&self, event: impl FnOnce() -> RunEvent) {
        self.record(event());
    }
    pub fn record_debug_at(&self, recorded_at: i64, event: impl FnOnce() -> RunEvent) {
        if let Some(trace) = &self.trace {
            record_trace_observed_at(trace, None, None, event(), 0, recorded_at);
        }
    }
    pub fn record(&self, event: RunEvent) {
        if let Some(trace) = &self.trace {
            if matches!(event, RunEvent::ObservationGap { .. }) {
                trace.mark_partial("observation_gap", false);
                return;
            }
            record_trace(trace, None, None, event)
        }
    }
    /// One admission carries everything Run Attribution needs; there is no
    /// separate input-registration call to get out of order.
    pub fn admit(self, start: RunStart, facts: AdmissionFacts) -> RunObserver {
        self.admit_with_prefix(start, facts, None)
    }

    pub fn admit_with_prefix(
        mut self,
        start: RunStart,
        facts: AdmissionFacts,
        prefix: Option<&stravia_runtime_contract::protocol::ir::CanonicalPrefixView>,
    ) -> RunObserver {
        let occurred_at = writer::now();
        let ingress = self.start.take();
        if let Some(trace) = &self.trace {
            trace.update_owner(TraceOwner::InferenceRun {
                interaction_id: None,
                run_id: start.id.clone(),
            });
            self.observation
                .inner
                .active_traces
                .lock()
                .insert(start.id.clone(), trace.clone());
        }
        let protected = self.trace.as_ref().map_or_else(
            redaction::ProtectedSecrets::default,
            FlightTraceHandle::protected_secrets,
        );
        let (interaction_sender, interaction_id) = tokio::sync::watch::channel(None);
        let mut inner = RunObserverInner {
            billing: self
                .observation
                .inner
                .billing
                .as_ref()
                .map(|_| Mutex::new(settlement::Attribution::new(&start, &self.metadata))),
            interaction_id,
            observation: self.observation.clone(),
            run_id: start.id.clone(),
            principal: start.principal.clone(),
            received_at: self.received_at,
            trace: self.trace.take(),
            terminal: AtomicBool::new(false),
            client_output_committed: AtomicBool::new(false),
            rejected_before_target: AtomicBool::new(false),
            upstream_started: AtomicBool::new(false),
            admission_queued: false,
            event_boundary: Mutex::new(0),
            gap: AtomicBool::new(false),
            gap_reported: AtomicBool::new(false),
            finalization: Mutex::new(self.finalization.take()),
            completion: Mutex::new(
                self.observation
                    .inner
                    .writer
                    .clone()
                    .try_reserve_owned()
                    .ok(),
            ),
            finish: Mutex::new(
                self.observation
                    .inner
                    .writer
                    .clone()
                    .try_reserve_owned()
                    .ok(),
            ),
            queued_text: Mutex::new(None),
            failure: Mutex::new(None),
            generation_commit_fences: Mutex::new(Vec::new()),
            pending_user_input: Mutex::new(None),
            pending_tool_results: Mutex::new(Vec::new()),
            active_thinking: Mutex::new(std::collections::BTreeMap::new()),
            stream_reconciliation: Mutex::new(
                crate::flight_recorder::StreamEventReconciliation::default(),
            ),
            lossy_warnings: Mutex::new(Vec::new()),
            protected,
        };
        // 先保留准入、收据、终态与最终清理的容量，再遍历正文准备准入证据。
        let can_admit = inner.completion.lock().is_some()
            && inner.finalization.lock().is_some()
            && inner.finish.lock().is_some();
        let admission = if can_admit {
            self.observation
                .inner
                .writer
                .clone()
                .try_reserve_owned()
                .ok()
        } else {
            None
        };
        if let Some(trace) = &inner.trace {
            trace.record_runtime_snapshot(
                self.observation
                    .inner
                    .trace_sequence
                    .load(Ordering::Acquire),
            );
            trace.record_checkpoint(
                None,
                None,
                DecisionCheckpoint::IngressParse {
                    protocol: start.ingress_protocol.clone(),
                    unknown_field_paths: std::mem::take(&mut self.unknown_field_paths),
                    validation_error_path: None,
                    validation_error_code: None,
                },
            );
            trace.record_checkpoint(
                None,
                None,
                DecisionCheckpoint::TimingAndHeaders {
                    milestones: vec![crate::flight_recorder::StageMilestone {
                        stage: "admitted".into(),
                        occurred_at_ms: occurred_at,
                        elapsed_ms: occurred_at.saturating_sub(self.received_at),
                        attempt_id: None,
                    }],
                    troubleshooting_headers: Vec::new(),
                },
            );
        }
        let admitted = if let Some(admission) = admission {
            let facts = facts.prepare_with_prefix(&start.id, prefix);
            !admission
                .send(WriterCommand::Admit(Box::new(writer::AdmitPayload {
                    start,
                    facts,
                    received_at: self.received_at,
                    occurred_at,
                    metadata: std::mem::take(&mut self.metadata),
                    debug_enabled: true,
                    trace: inner.trace.clone(),
                    interaction_id: interaction_sender,
                })))
                .is_closed()
        } else {
            false
        };
        inner.admission_queued = admitted;
        if !admitted {
            inner.completion.lock().take();
            inner.finish.lock().take();
            if inner.trace.is_none() {
                inner.finalization.lock().take();
            }
            inner.gap.store(true, Ordering::Release);
        }
        drop(ingress);
        RunObserver {
            inner: Arc::new(inner),
            retention_detached: false,
            client_input: true,
        }
    }
    pub fn reject(mut self, outcome: RejectedOutcome) {
        self.reject_inner(outcome);
    }
    fn reject_inner(&mut self, outcome: RejectedOutcome) {
        let occurred_at = writer::now();
        if let Some(start) = self.start.take() {
            if let Some(trace) = &self.trace {
                trace.record_runtime_snapshot(
                    self.observation
                        .inner
                        .trace_sequence
                        .load(Ordering::Acquire),
                );
                trace.record_checkpoint(
                    None,
                    None,
                    DecisionCheckpoint::IngressParse {
                        protocol: start.protocol.clone(),
                        unknown_field_paths: std::mem::take(&mut self.unknown_field_paths),
                        validation_error_path: Some(outcome.stage.clone()),
                        validation_error_code: Some(outcome.code.clone()),
                    },
                );
                trace.record_error_chain(vec![ErrorCause {
                    layer: "ingress".into(),
                    component: outcome.stage.clone(),
                    plugin_id: None,
                    plugin_digest: None,
                    code: outcome.code.clone(),
                    kind: "rejected".into(),
                    retryable: false,
                    http_status: Some(outcome.status_code),
                    upstream_code: None,
                    message: outcome
                        .failure
                        .as_ref()
                        .and_then(|f| f.message.clone())
                        .unwrap_or_else(|| {
                            format!("rejected at {} ({})", outcome.stage, outcome.code)
                        }),
                }]);
            }
            if self
                .observation
                .inner
                .writer
                .try_send(WriterCommand::Reject {
                    ingress: start.clone(),
                    outcome,
                    metadata: std::mem::take(&mut self.metadata),
                    debug_enabled: true,
                    started_at: self.received_at,
                    duration_ms: occurred_at.saturating_sub(self.received_at),
                    occurred_at,
                })
                .is_err()
            {
                tracing::warn!(rejection_id=%start.id,"rejection observation queue full")
            };
            self.rejection_id = Some(start.id);
        }
    }
}
impl Drop for IngressObserver {
    fn drop(&mut self) {
        if self.start.is_some() {
            self.reject_inner(RejectedOutcome {
                stage: "ingress".into(),
                code: "request_aborted".into(),
                status_code: 499,
                failure: None,
            });
        }
        if let Some(permit) = self.finalization.take() {
            permit.send(WriterCommand::Finalize {
                run_id: None,
                rejection_id: self.rejection_id.take(),
                trace: self.trace.take(),
                pending_finish: None,
                credential_events: 0,
                gap: false,
                occurred_at: writer::now(),
            });
        }
    }
}

#[derive(Clone)]
pub struct RunObserver {
    inner: Arc<RunObserverInner>,
    retention_detached: bool,
    /// 句柄观察的 Model Turn 请求是否就是客户端的请求。内部 Agent 轮次共用客户端 Run，
    /// 但它的最后一条用户条目是平台构造的，不是客户端的本次输入。
    client_input: bool,
}

/// A committed asynchronous publication may outlive the request future that
/// started it. Holding the shared observer keeps finalization behind that publication.
pub struct RunPublicationGuard {
    inner: Arc<RunObserverInner>,
    client_input: bool,
}

struct RunObserverInner {
    billing: Option<Mutex<settlement::Attribution>>,
    interaction_id: tokio::sync::watch::Receiver<Option<String>>,
    observation: InteractionObservation,
    run_id: String,
    principal: String,
    received_at: i64,
    trace: Option<FlightTraceHandle>,
    terminal: AtomicBool,
    client_output_committed: AtomicBool,
    /// 请求阶段 Hook 拒绝发生在 Target 选择之前：这类 Run 是拒绝请求，不是失败请求。
    rejected_before_target: AtomicBool,
    /// 宿主已准许真实上游发送；创建 Target 尝试仍可能只是在本地准备。
    upstream_started: AtomicBool,
    admission_queued: bool,
    /// 在同一发送边界累计应发布的命中事件数，含复用和入队失败的事件。
    event_boundary: Mutex<i64>,
    gap: AtomicBool,
    gap_reported: AtomicBool,
    finalization: Mutex<Option<writer::WriterPermit>>,
    completion: Mutex<Option<writer::WriterPermit>>,
    finish: Mutex<Option<writer::WriterPermit>>,
    queued_text: Mutex<Option<Arc<Mutex<writer::QueuedText>>>>,
    failure: Mutex<Option<FailureDiagnostic>>,
    generation_commit_fences: Mutex<Vec<Box<dyn crate::seam::GenerationCommitFenceHandle>>>,
    // Canonical user input units retained until Model Turn protection
    // succeeds; the observer no longer owns the request tree.
    pending_user_input: Mutex<Option<Vec<String>>>,
    pending_tool_results: Mutex<Vec<RunEvent>>,
    active_thinking: Mutex<std::collections::BTreeMap<String, std::collections::BTreeSet<String>>>,
    stream_reconciliation: Mutex<crate::flight_recorder::StreamEventReconciliation>,
    lossy_warnings: Mutex<Vec<crate::flight_recorder::LossyWarning>>,
    protected: redaction::ProtectedSecrets,
}
impl RunObserver {
    pub fn interaction_id(&self) -> tokio::sync::watch::Receiver<Option<String>> {
        self.inner.interaction_id.clone()
    }

    /// 后台执行独立保留；其内部 Model Turn 不额外保护来源诊断记录。
    pub fn for_public_execution(&self) -> Self {
        Self {
            inner: self.inner.clone(),
            retention_detached: true,
            client_input: self.client_input,
        }
    }

    /// 内部 Agent 轮次使用：凭据命中不再把平台构造的用户条目当作客户端的本次输入。
    pub fn for_agent_turn(&self) -> Self {
        Self {
            inner: self.inner.clone(),
            retention_detached: self.retention_detached,
            client_input: false,
        }
    }

    pub fn hold_generation_commit_fence(
        &self,
        fence: impl crate::seam::GenerationCommitFenceHandle + 'static,
    ) {
        let mut fences = self.inner.generation_commit_fences.lock();
        if self.inner.terminal.load(Ordering::Acquire) {
            drop(fences);
            Box::new(fence).resolve();
            return;
        }
        fences.push(Box::new(fence));
    }

    /// Admission only: use the received canonical window, never effective model history.
    /// The observer does not retain the request after this call; waiting for
    /// protection keeps only the extracted user input units.
    pub fn capture_user_input(&self, input: &[stravia_runtime_contract::protocol::ir::AiItem]) {
        if !self.inner.admission_queued {
            return;
        }
        // The received canonical window is immutable; Model Turn protection
        // rewrites the effective request, so extracting here is equivalent to
        // extracting at publish time while avoiding an extra request owner.
        let units = redaction::user_input_units(input);
        *self.inner.pending_user_input.lock() = units;
        // 同时为当前请求窗口中所有 >= 512B 的历史文本/系统提示词/工具结果与 Artifact 引用登记摘要，
        // 供飞行记录器在无 DB 查询的前提下执行 `$stravia_content_ref` / `$stravia_artifact_ref` 零拷贝去重。
        self.register_items_content_digests(input);
    }

    /// 扫描规范 IR 条目中的大文本/JSON 内容块与 Artifact 引用，向当前 Trace 登记摘要。
    pub fn register_items_content_digests(
        &self,
        items: &[stravia_runtime_contract::protocol::ir::AiItem],
    ) {
        use stravia_runtime_contract::protocol::ir::content::ContentFormat;
        use stravia_runtime_contract::protocol::ir::{ContentBlock, MessageContent};

        let Some(trace) = &self.inner.trace else {
            return;
        };
        let min_bytes = crate::flight_recorder::frame::CONTENT_REF_MIN_BYTES;
        let mut digests = Vec::new();
        let mut max_json_bytes = 0;
        let mut artifacts = Vec::new();
        for item in items {
            match &item.content {
                MessageContent::Text(text) => {
                    if text.len() >= min_bytes {
                        digests.push(crate::content_store::content_digest(
                            ContentFormat::Text,
                            text.as_bytes(),
                        ));
                    }
                }
                MessageContent::Blocks(blocks) => {
                    for block in blocks {
                        match block {
                            ContentBlock::Text { text, .. } if text.len() >= min_bytes => {
                                digests.push(crate::content_store::content_digest(
                                    ContentFormat::Text,
                                    text.as_bytes(),
                                ));
                            }
                            ContentBlock::ToolResult { content, .. } => {
                                if let Some(s) = content.as_str()
                                    && s.len() >= min_bytes
                                {
                                    digests.push(crate::content_store::content_digest(
                                        ContentFormat::Text,
                                        s.as_bytes(),
                                    ));
                                } else if let Ok(compact) = serde_json::to_vec(content)
                                    && compact.len() >= min_bytes
                                {
                                    max_json_bytes = max_json_bytes.max(compact.len());
                                    digests.push(crate::content_store::content_digest(
                                        ContentFormat::Json,
                                        &compact,
                                    ));
                                }
                            }
                            ContentBlock::ToolUse { input, .. } => {
                                if let Ok(compact) = serde_json::to_vec(input)
                                    && compact.len() >= min_bytes
                                {
                                    max_json_bytes = max_json_bytes.max(compact.len());
                                    digests.push(crate::content_store::content_digest(
                                        ContentFormat::Json,
                                        &compact,
                                    ));
                                }
                            }
                            ContentBlock::Image {
                                source:
                                    stravia_runtime_contract::protocol::ir::MediaSource::Url(url),
                                ..
                            }
                            | ContentBlock::Document {
                                source:
                                    stravia_runtime_contract::protocol::ir::DocumentSource::Url(url),
                                ..
                            }
                            | ContentBlock::Audio {
                                source:
                                    stravia_runtime_contract::protocol::ir::MediaSource::Url(url),
                                ..
                            } if url.starts_with("stravia-artifact://") => {
                                artifacts.push((
                                    crate::content_store::content_digest(
                                        ContentFormat::Text,
                                        url.as_bytes(),
                                    ),
                                    url.clone(),
                                ));
                            }
                            _ => {}
                        }
                    }
                }
            }
        }
        if !digests.is_empty() {
            trace.register_content_digests(digests, max_json_bytes);
        }
        if !artifacts.is_empty() {
            trace.register_known_artifacts(artifacts);
        }
    }

    /// 客户端返回先留在内存，和用户输入共用凭据映射完成后的发布边界。
    pub fn capture_client_tool_results(
        &self,
        input: &[stravia_runtime_contract::protocol::ir::AiItem],
    ) {
        use stravia_runtime_contract::protocol::ir::{ContentBlock, MessageContent, Role};
        let mut pending = self.inner.pending_tool_results.lock();
        for item in input {
            let before = pending.len();
            if let MessageContent::Blocks(blocks) = &item.content {
                if item.role == Role::Tool
                    && let Some(tool_id) = &item.tool_call_id
                    && blocks.iter().any(|block| !block.is_tool_result())
                {
                    // 复合工具结果的附件与业务内容共用一次调用，不能只记录其中的 JSON。
                    pending.push(RunEvent::ClientToolResult {
                        tool_id: tool_id.to_string(),
                        content: serde_json::to_value(&item.content)
                            .expect("canonical tool content"),
                        is_error: blocks.iter().any(|block| {
                            matches!(
                                block,
                                ContentBlock::ToolResult {
                                    is_error: Some(true),
                                    ..
                                }
                            )
                        }),
                    });
                    continue;
                }
                for block in blocks {
                    if let ContentBlock::ToolResult {
                        tool_use_id,
                        content,
                        is_error,
                        ..
                    } = block
                    {
                        pending.push(RunEvent::ClientToolResult {
                            tool_id: tool_use_id.to_string(),
                            content: content.clone(),
                            is_error: is_error.unwrap_or(false),
                        });
                    }
                }
            }
            if pending.len() == before
                && item.role == Role::Tool
                && let Some(tool_id) = &item.tool_call_id
            {
                pending.push(RunEvent::ClientToolResult {
                    tool_id: tool_id.to_string(),
                    content: serde_json::to_value(&item.content).expect("canonical tool content"),
                    is_error: false,
                });
            }
        }
    }

    /// Publish once, only after all active and newly discovered mappings are registered.
    pub fn publish_user_input(&self) {
        if !self.inner.admission_queued {
            return;
        }
        let occurred_at = writer::now();
        let tool_results = std::mem::take(&mut *self.inner.pending_tool_results.lock());
        self.send_tool_results(tool_results, occurred_at);
        let Some(units) = self.inner.pending_user_input.lock().take() else {
            return;
        };
        if let Some(trace) = &self.inner.trace {
            let digests: Vec<_> = units
                .iter()
                .filter(|unit| unit.len() >= crate::flight_recorder::frame::CONTENT_REF_MIN_BYTES)
                .map(|unit| {
                    crate::content_store::content_digest(
                        stravia_runtime_contract::protocol::ir::content::ContentFormat::Text,
                        unit.as_bytes(),
                    )
                })
                .collect();
            if !digests.is_empty() {
                trace.register_content_digests(digests, 0);
            }
        }
        self.inner.queued_text.lock().take();
        if self
            .inner
            .observation
            .inner
            .writer
            .try_send(WriterCommand::UserInput {
                run_id: self.inner.run_id.clone(),
                units,
                occurred_at,
            })
            .is_err()
        {
            self.inner.gap.store(true, Ordering::Release);
        }
    }

    /// Turn 开始之后、进入可能长时间阻塞的等待（RPM 排队）之前调用：
    /// 缓冲中的 Turn 开始（连同输入与客户端工具结果）立即落盘，不再等待首个 attempt，
    /// 等待期间 Turn 已可读。没有等待时不调用，Turn 开始仍与首个 attempt 合并写入。
    pub fn commit_turn_start(&self) {
        if !self.inner.admission_queued {
            return;
        }
        if self
            .inner
            .observation
            .inner
            .writer
            .try_send(WriterCommand::CommitTurnStart {
                run_id: self.inner.run_id.clone(),
                occurred_at: writer::now(),
            })
            .is_err()
        {
            self.inner.gap.store(true, Ordering::Release);
        }
    }

    /// 仅在完整客户端交付成功后调用；归属证据不等待 Generation 提交。
    pub fn observe_client_completion(
        &self,
        input: &[stravia_runtime_contract::protocol::ir::AiItem],
        output: &[stravia_runtime_contract::protocol::ir::AiItem],
        delivered_at: i64,
        waiting_client: bool,
    ) {
        let _boundary = self.inner.event_boundary.lock();
        if self.inner.terminal.load(Ordering::Acquire) || self.inner.failure.lock().is_some() {
            return;
        }
        // 收据使用准入时的保留槽；不能让队列压力改变 Sent/Admit 的顺序。
        let Some(permit) = self.inner.completion.lock().take() else {
            return;
        };
        self.inner.queued_text.lock().take();
        let window = tail::Window::capture_delivered(input, output);
        let writer = permit.send(WriterCommand::ClientCompletion {
            run_id: self.inner.run_id.clone(),
            principal: self.inner.principal.clone(),
            window,
            delivered_at,
            waiting_client,
        });
        if writer.is_closed() {
            self.inner.gap.store(true, Ordering::Release);
        }
    }
    pub fn protect_secrets<'a>(&self, secrets: impl IntoIterator<Item = &'a str>) {
        self.inner.protected.register(secrets);
    }
    pub fn protected_secrets(&self) -> ProtectedSecrets {
        self.inner.protected.clone()
    }
    pub fn publication_guard(&self) -> Option<RunPublicationGuard> {
        let _boundary = self.inner.event_boundary.lock();
        (!self.inner.terminal.load(Ordering::Acquire)).then(|| RunPublicationGuard {
            inner: self.inner.clone(),
            client_input: self.client_input,
        })
    }
    pub fn record_failure(&self, error: FailureDiagnostic) {
        self.record(RunEvent::RequestFailed { error });
    }

    /// 请求阶段的 Hook 拒绝：拒绝码由 Hook 自定，不能按码推断，必须显式标记。
    pub fn mark_rejected_before_target(&self) {
        self.inner
            .rejected_before_target
            .store(true, Ordering::Release);
    }

    pub fn mark_upstream_started(&self) {
        if !self.inner.upstream_started.swap(true, Ordering::AcqRel)
            && let Some(trace) = &self.inner.trace
        {
            let now = writer::now();
            trace.record_checkpoint(
                None,
                None,
                DecisionCheckpoint::TimingAndHeaders {
                    milestones: vec![crate::flight_recorder::StageMilestone {
                        stage: "upstream_started".into(),
                        occurred_at_ms: now,
                        elapsed_ms: now.saturating_sub(self.inner.received_at),
                        attempt_id: None,
                    }],
                    troubleshooting_headers: Vec::new(),
                },
            );
        }
    }

    pub fn record_response_failure(&self, error: FailureDiagnostic) {
        // 最终 Target 或流处理边界比 HTTP 错误转换保留更准确的上游事实。
        if self.inner.failure.lock().is_none() {
            self.record_failure(error);
        }
    }
    pub fn record_debug(&self, event: impl FnOnce() -> RunEvent) {
        self.record(event());
    }
    /// 当前 Run 是否挂接了活跃的 `FlightRecorder` Trace。
    /// 热路径可据此跳过仅用于 `DecisionCheckpoint` 的诊断构造与分配。
    pub fn has_flight_recorder(&self) -> bool {
        self.inner.trace.is_some()
    }
    pub fn record_checkpoint(&self, checkpoint: DecisionCheckpoint) {
        self.record_scoped_checkpoint(None, None, checkpoint);
    }
    pub fn record_scoped_checkpoint(
        &self,
        model_turn_id: Option<String>,
        attempt_id: Option<String>,
        checkpoint: DecisionCheckpoint,
    ) {
        if let Some(trace) = &self.inner.trace {
            let sequence = self
                .inner
                .observation
                .inner
                .trace_sequence
                .load(Ordering::Acquire);
            trace.record_checkpoint_at(sequence, model_turn_id, attempt_id, checkpoint);
        }
    }
    fn record_wire_reconciliation(&self, direction: &str, message_type: &str) {
        if matches!(direction, "upstream_to_platform" | "upstream_response") {
            let mut rec = self.inner.stream_reconciliation.lock();
            *rec.upstream_counts
                .entry(message_type.to_owned())
                .or_insert(0) += 1;
        } else if direction == "platform_to_client" {
            let mut rec = self.inner.stream_reconciliation.lock();
            *rec.client_projected_counts
                .entry(message_type.to_owned())
                .or_insert(0) += 1;
        }
    }
    pub fn record_error_cause(&self, cause: ErrorCause) {
        if let Some(trace) = &self.inner.trace {
            trace.record_error_chain(vec![cause]);
        }
    }
    pub fn attach_linked_op(&self, linked: LinkedPlatformOpRef) {
        if let Some(trace) = &self.inner.trace {
            trace.link_platform_op(linked);
        }
    }
    pub fn register_known_content_digests(&self, digests: impl IntoIterator<Item = [u8; 32]>) {
        if let Some(trace) = &self.inner.trace {
            trace.register_known_content_digests(digests);
        }
    }
    pub fn run_id(&self) -> &str {
        &self.inner.run_id
    }
    pub fn record(&self, event: RunEvent) {
        self.record_at(event, writer::now());
    }

    pub fn record_at(&self, event: RunEvent, occurred_at: i64) {
        if let Some((billing, entry)) = self.capture(&event, occurred_at)
            && let Err(error) = billing.submit_sync(entry)
        {
            tracing::error!(cause=%billing_error(&error), "synchronous settlement failed");
        }
        self.record_display_only(event, occurred_at);
    }

    pub async fn record_settled(&self, mut event: RunEvent) -> anyhow::Result<()> {
        let at = writer::now();
        let result = self.settle_event(&event, at).await;
        // complete 已消耗唯一终态。失败时保留原始用量和耗时，但不展示未确认的金额，
        // 也不能经 record 再次结算。所有引擎共用这一条展示出口。
        if result.is_err()
            && let RunEvent::TargetAttemptFinished {
                status,
                status_code,
                error_code,
                error,
                amounts,
                ..
            } = &mut event
        {
            *status = "interrupted".into();
            *status_code = None;
            *error_code = Some("billing_failed".into());
            *error = Some(FailureDiagnostic::platform(
                "billing_failed",
                "Billing commit not confirmed",
                500,
            ));
            *amounts = None;
        }
        self.record_display_only(event, at);
        result
    }

    async fn settle_event(&self, event: &RunEvent, at: i64) -> anyhow::Result<()> {
        if let Some((billing, entry)) = self.capture(event, at) {
            billing
                .submit_async(entry)
                .await?
                .await?
                .map_err(|_| anyhow::anyhow!("billing commit not confirmed"))?;
        } else if self.inner.billing.is_some()
            && matches!(
                event,
                RunEvent::TargetAttemptFinished {
                    amounts: Some(_),
                    ..
                }
            )
        {
            anyhow::bail!("missing settlement snapshot");
        }
        Ok(())
    }

    fn capture(
        &self,
        event: &RunEvent,
        occurred_at: i64,
    ) -> Option<(&BillingSettler, crate::pg18::billing::Settlement)> {
        if matches!(
            event,
            RunEvent::ModelTurnStarted { .. }
                | RunEvent::ModelTurnFinished { .. }
                | RunEvent::TargetAttemptStarted { .. }
                | RunEvent::TargetAttemptFinished { .. }
        ) && let (Some(state), Some(billing)) =
            (&self.inner.billing, &self.inner.observation.inner.billing)
        {
            let entry =
                state
                    .lock()
                    .capture(event, occurred_at, &self.inner.interaction_id.borrow());
            return entry.map(|entry| (billing, entry));
        }
        None
    }

    fn record_display_only(&self, mut event: RunEvent, occurred_at: i64) {
        if !self.inner.admission_queued {
            return;
        }
        match &mut event {
            RunEvent::ModelTurnStarted {
                retention_detached, ..
            }
            | RunEvent::ModelTurnFinished {
                retention_detached, ..
            } => {
                *retention_detached = self.retention_detached;
            }
            _ => {}
        }
        if let RunEvent::ModelThinkingDelta {
            model_turn_id,
            attempt_id,
            ..
        } = &event
        {
            let mut active = self.inner.active_thinking.lock();
            if let Some(attempts) = active.get_mut(model_turn_id) {
                if !attempts.contains(attempt_id) {
                    attempts.insert(attempt_id.clone());
                }
            } else {
                active.insert(
                    model_turn_id.clone(),
                    std::collections::BTreeSet::from([attempt_id.clone()]),
                );
            }
        }
        if let RunEvent::ModelThinkingFinished {
            model_turn_id,
            attempt_id,
        } = &event
        {
            self.close_thinking(model_turn_id, attempt_id);
        }
        if let RunEvent::TargetAttemptFinished {
            model_turn_id,
            attempt_id,
            ..
        } = &event
            && self.close_thinking(model_turn_id, attempt_id)
        {
            self.send_event(RunEvent::ModelThinkingFinished {
                model_turn_id: model_turn_id.clone(),
                attempt_id: attempt_id.clone(),
            });
        }
        if let RunEvent::ModelThinking {
            model_turn_id,
            attempt_id,
            ..
        } = &event
        {
            self.close_thinking(model_turn_id, attempt_id);
        }
        self.send_event_at(event, occurred_at);
    }

    pub fn record_visible_delta(
        &self,
        item_ordinal: usize,
        part_index: CanonicalPartIndex,
        text: &str,
    ) {
        if !self.inner.admission_queued {
            return;
        }
        self.send_event(RunEvent::ClientVisibleContentDelta {
            text: text.to_owned(),
            item_ordinal,
            part_index,
        });
    }
    fn close_thinking(&self, model_turn_id: &str, attempt_id: &str) -> bool {
        let mut active = self.inner.active_thinking.lock();
        let Some(attempts) = active.get_mut(model_turn_id) else {
            return false;
        };
        let removed = attempts.remove(attempt_id);
        if attempts.is_empty() {
            active.remove(model_turn_id);
        }
        removed
    }
    fn finish_thinking(&self) {
        let pending = std::mem::take(&mut *self.inner.active_thinking.lock());
        for (model_turn_id, attempts) in pending {
            for attempt_id in attempts {
                self.send_event(RunEvent::ModelThinkingFinished {
                    model_turn_id: model_turn_id.clone(),
                    attempt_id,
                });
            }
        }
    }
    fn send_tool_results(&self, events: Vec<RunEvent>, occurred_at: i64) {
        if !self.inner.admission_queued {
            return;
        }
        if events.is_empty() {
            return;
        }
        self.inner.queued_text.lock().take();
        if self
            .inner
            .observation
            .inner
            .writer
            .try_send(WriterCommand::ClientToolResults {
                run_id: self.inner.run_id.clone(),
                events,
                occurred_at,
            })
            .is_err()
        {
            self.inner.gap.store(true, Ordering::Release);
        }
    }
    fn send_event(&self, event: RunEvent) {
        self.send_event_at(event, writer::now());
    }
    fn send_event_at(&self, mut event: RunEvent, occurred_at: i64) {
        if !self.inner.admission_queued || store::is_empty_credential_mapping(&event) {
            return;
        }
        // Keep concurrently produced activity ordered with Finish without rejecting
        // meaningful background events that arrive after client delivery.
        let _boundary = self.inner.event_boundary.lock();
        if let RunEvent::TargetAttemptStarted { attempt_id, .. } = &event
            && let Some(sink) = self.inner.observation.inner.attempt_usage_sink.get()
        {
            sink.capture(&self.inner.run_id, attempt_id, occurred_at);
        }
        if matches!(event, RunEvent::ClientOutputCommitted) {
            // 已确认的提交不能随普通事件队列溢出丢失；最终由保留的 Finish 槽合并落盘。
            // 同一 Run 重复发出的幂等提交信号在入口去重，避免额外入队与 DB 事务。
            if self
                .inner
                .client_output_committed
                .swap(true, Ordering::AcqRel)
            {
                return;
            }
        }
        if matches!(event, RunEvent::ClientToolResult { .. }) {
            self.send_tool_results(vec![event], occurred_at);
            return;
        }
        if let RunEvent::Wire {
            direction,
            message_type,
            ..
        } = &event
        {
            self.record_wire_reconciliation(direction, message_type);
            if let Some(trace) = &self.inner.trace {
                // Wire Debug applies its Authorization-only policy inside the Trace queue.
                // Ordinary Observation redaction must not rewrite raw wire content first.
                // Wire records carry the durable event frontier observed at capture
                // time, not a synthetic next sequence: a ticket whose
                // through-sequence equals that frontier includes the bytes, while
                // later captures stay excluded by the fixed snapshot watermark.
                let sequence = self
                    .inner
                    .observation
                    .inner
                    .trace_sequence
                    .load(Ordering::Acquire);
                record_trace_at(trace, Some(&self.inner.run_id), None, event, sequence);
            }
            return;
        }
        match &event {
            RunEvent::ClientVisibleContent { .. } => {
                let mut rec = self.inner.stream_reconciliation.lock();
                *rec.canonical_counts
                    .entry("visible_content".to_owned())
                    .or_insert(0) += 1;
            }
            RunEvent::ClientVisibleContentDelta { .. } => {
                let mut rec = self.inner.stream_reconciliation.lock();
                *rec.canonical_counts
                    .entry("visible_delta".to_owned())
                    .or_insert(0) += 1;
            }
            RunEvent::ModelThinkingDelta { .. } => {
                let mut rec = self.inner.stream_reconciliation.lock();
                *rec.canonical_counts
                    .entry("thinking_delta".to_owned())
                    .or_insert(0) += 1;
            }
            RunEvent::PlatformToolStarted { .. } => {
                let mut rec = self.inner.stream_reconciliation.lock();
                *rec.canonical_counts
                    .entry("platform_tool".to_owned())
                    .or_insert(0) += 1;
            }
            RunEvent::CredentialMappingsCreated { discoveries, .. } if !discoveries.is_empty() => {
                let mut counts: std::collections::BTreeMap<String, u64> =
                    std::collections::BTreeMap::new();
                for discovery in discoveries {
                    for rule_id in &discovery.rule_ids {
                        *counts.entry(rule_id.clone()).or_insert(0) += 1;
                    }
                }
                if !counts.is_empty() {
                    let redaction_rule_hits = counts
                        .into_iter()
                        .map(|(rule_id, replacement_count)| {
                            crate::flight_recorder::RedactionRuleHit {
                                rule_id,
                                replacement_count,
                            }
                        })
                        .collect();
                    self.record_checkpoint(DecisionCheckpoint::HookAndRedaction {
                        hooks: Vec::new(),
                        redaction_rule_hits,
                    });
                }
            }
            RunEvent::RequestFailed { error } => {
                if matches!(
                    error.code.as_deref(),
                    Some("protocol_lossy_rejected" | "STRAVIA_PROTOCOL_LOSSY_REJECTED")
                ) {
                    self.inner
                        .lossy_warnings
                        .lock()
                        .push(crate::flight_recorder::LossyWarning {
                            field_path: error
                                .upstream_code
                                .clone()
                                .unwrap_or_else(|| "/".to_owned()),
                            action: "rejected".to_owned(),
                            reason: error
                                .message
                                .clone()
                                .unwrap_or_else(|| "protocol_lossy_rejected".to_owned()),
                        });
                }
            }
            _ => {}
        }
        if let RunEvent::RequestFailed { error } = &event {
            *self.inner.failure.lock() = Some(error.clone());
        }
        if matches!(event, RunEvent::ObservationGap { .. })
            && let Some(trace) = &self.inner.trace
        {
            trace.mark_partial("observation_gap", false);
        }
        let report_overflow = self.inner.gap.load(Ordering::Acquire)
            && !self.inner.gap_reported.load(Ordering::Acquire);
        // 确认与待补报的缺口共享一个 FIFO 槽；两次独立 try_send 之间消费者可能释放容量。
        let carry_overflow = report_overflow && matches!(event, RunEvent::UsageConfirmed { .. });
        if report_overflow && !carry_overflow {
            self.inner.queued_text.lock().take();
            if self
                .inner
                .observation
                .inner
                .writer
                .try_send(WriterCommand::Event {
                    run_id: self.inner.run_id.clone(),
                    event: RunEvent::ObservationGap {
                        reason: "writer_overflow".into(),
                    },
                    occurred_at,
                })
                .is_ok()
            {
                self.inner.gap_reported.store(true, Ordering::Release);
            }
        }
        // 在入队前合并同一 Run 的相邻文本；入队后才合并会让细粒度 delta
        // 先占满命令队列。写者取走后不可再追加，非文本事件保留顺序边界。
        let mut queued = self.inner.queued_text.lock();
        let text_len = writer::text_mut(&mut event).map(|text| text.len());
        if let (Some(len), Some(pending)) = (text_len, queued.as_ref()) {
            let mut pending = pending.lock();
            if let Some(previous) = pending.event.as_mut()
                && writer::same_scope(previous, &event)
                && writer::text_mut(previous).is_some_and(|text| {
                    text.len().saturating_add(len) <= writer::LIVE_COALESCE_BYTES
                })
            {
                let text = writer::text_mut(&mut event).expect("text delta");
                writer::text_mut(previous)
                    .expect("same text scope")
                    .push_str(text);
                pending.resize_usage();
                return;
            }
        }
        let command = if text_len.is_some() {
            // 文本最多占队列一半；生命周期事件仍共用 FIFO，但不会被正文洪峰挤满。
            let Ok(slot) = self
                .inner
                .observation
                .inner
                .text_slots
                .clone()
                .try_acquire_owned()
            else {
                *queued = None;
                self.inner.gap.store(true, Ordering::Release);
                return;
            };
            let pending = Arc::new(Mutex::new(writer::QueuedText::new(event, occurred_at)));
            *queued = Some(Arc::clone(&pending));
            WriterCommand::Text {
                run_id: self.inner.run_id.clone(),
                event: pending,
                _slot: slot,
            }
        } else if carry_overflow {
            *queued = None;
            WriterCommand::AfterOverflow {
                run_id: self.inner.run_id.clone(),
                event,
                occurred_at,
            }
        } else {
            *queued = None;
            WriterCommand::Event {
                run_id: self.inner.run_id.clone(),
                event,
                occurred_at,
            }
        };
        if let Err(error) = self.inner.observation.inner.writer.try_send(command) {
            #[cfg(feature = "test-support")]
            if matches!(&error, mpsc::error::TrySendError::Full(_))
                && std::env::var_os("STRAVIA_TEST_OBSERVATION_QUEUE_HOLD_ADDR").is_some()
            {
                println!("STRAVIA_TEST_OBSERVATION_QUEUE_FULL");
            }
            #[cfg(not(feature = "test-support"))]
            let _ = error;
            *queued = None;
            self.inner.gap.store(true, Ordering::Release);
        } else if carry_overflow {
            self.inner.gap_reported.store(true, Ordering::Release);
        }
    }
    pub fn finish(&self, mut outcome: RunOutcome) {
        let finished_at = writer::now();
        let mut rejected_before_target = self.inner.rejected_before_target.load(Ordering::Acquire);
        if let Some(error) = self.inner.failure.lock().as_ref() {
            outcome.status = "failed".into();
            outcome.terminal_reason.clone_from(&error.code);
            // 本地参数拒绝不构成可用性失败；一旦发送过上游，后续本地拒绝仍是失败。
            // Model Turn 本地诊断不一定带 HTTP 状态，稳定错误码覆盖这些校验路径。
            rejected_before_target |= !self.inner.upstream_started.load(Ordering::Acquire)
                && error.source.as_deref() == Some("platform")
                && (matches!(error.status_code, Some(400 | 422))
                    || matches!(
                        error.code.as_deref(),
                        Some(
                            "model_not_found"
                                | "STRAVIA_FORBIDDEN"
                                | "input_modality_unsupported"
                                | "compaction_unsupported"
                                | "compaction_target_mismatch"
                                | "invalid_compaction_state"
                                | "vendor_request_invalid"
                                | "invalid_request"
                                | "compaction_conflict"
                                | "protocol_lossy_rejected"
                                | "STRAVIA_PROTOCOL_LOSSY_REJECTED"
                        )
                    ));
        }
        self.finish_thinking();
        self.inner.queued_text.lock().take();
        let _boundary = self.inner.event_boundary.lock();
        let mut generation_commit_fences = self.inner.generation_commit_fences.lock();
        if !self.inner.terminal.swap(true, Ordering::AcqRel) {
            if let Some(trace) = &self.inner.trace {
                let lossy_warnings = std::mem::take(&mut *self.inner.lossy_warnings.lock());
                let reconciliation = std::mem::take(&mut *self.inner.stream_reconciliation.lock());
                let has_reconciliation = !reconciliation.upstream_counts.is_empty()
                    || !reconciliation.canonical_counts.is_empty()
                    || !reconciliation.client_projected_counts.is_empty();
                trace.record_checkpoint(
                    None,
                    None,
                    DecisionCheckpoint::ProtocolAndProjection {
                        stage: outcome.status.clone(),
                        lossy_warnings,
                        stream_event_reconciliation: has_reconciliation.then_some(reconciliation),
                    },
                );
                trace.record_checkpoint(
                    None,
                    None,
                    DecisionCheckpoint::TimingAndHeaders {
                        milestones: vec![crate::flight_recorder::StageMilestone {
                            stage: "finished".into(),
                            occurred_at_ms: finished_at,
                            elapsed_ms: finished_at.saturating_sub(self.inner.received_at),
                            attempt_id: None,
                        }],
                        troubleshooting_headers: Vec::new(),
                    },
                );
                if let Some(error) = self.inner.failure.lock().as_ref() {
                    trace.record_error_chain(vec![ErrorCause {
                        layer: error
                            .source
                            .clone()
                            .unwrap_or_else(|| "inference".to_owned()),
                        component: "inference_run".into(),
                        plugin_id: None,
                        plugin_digest: None,
                        code: error
                            .code
                            .clone()
                            .unwrap_or_else(|| "inference_failed".to_owned()),
                        kind: outcome.status.clone(),
                        retryable: false,
                        http_status: error.status_code,
                        upstream_code: None,
                        message: error
                            .message
                            .clone()
                            .unwrap_or_else(|| "inference run failed".to_owned()),
                    }]);
                }
            }
            outcome.client_output_committed |=
                self.inner.client_output_committed.load(Ordering::Acquire);
            let command = WriterCommand::Finish {
                run_id: self.inner.run_id.clone(),
                outcome,
                finished_at,
                rejected_before_target,
            };
            // 收据与 Finish 分别保留槽位；不能等待最后一个后台发布句柄 Drop 才落终态。
            if self.inner.admission_queued {
                let sender = self
                    .inner
                    .finish
                    .lock()
                    .take()
                    .expect("admitted run reserves Finish")
                    .send(command);
                // 保留槽只保证容量；接收端退出时 send 不返回错误，仍须留下缺口。
                if sender.is_closed() {
                    self.inner.gap.store(true, Ordering::Release);
                }
            }
            // Preserve Finish/Admit FIFO ordering without waiting for observation
            // persistence. A full or closed writer only records a diagnostic gap.
            for fence in generation_commit_fences.drain(..) {
                fence.resolve();
            }
        }
    }
}

impl crate::flight_recorder::OperationSink for RunObserver {
    fn record_wire(&self, event: crate::flight_recorder::OperationWireEvent) {
        let _active =
            crate::flight_recorder::ActiveOpGuard::enter(Some(self.inner.run_id.clone()), None);
        self.record_wire_reconciliation(&event.direction, &event.message_type);
        if let Some(trace) = &self.inner.trace {
            let now = chrono::Utc::now().timestamp_millis();
            let sequence = self
                .inner
                .observation
                .inner
                .trace_sequence
                .load(Ordering::Acquire);
            let _ = trace.record_at(
                event.into_raw(sequence, now, Some(self.inner.run_id.clone()), None),
                now,
            );
        }
    }

    fn record_checkpoint(
        &self,
        model_turn_id: Option<String>,
        attempt_id: Option<String>,
        checkpoint: DecisionCheckpoint,
    ) {
        RunObserver::record_scoped_checkpoint(self, model_turn_id, attempt_id, checkpoint);
    }

    fn record_error_cause(&self, cause: ErrorCause) {
        RunObserver::record_error_cause(self, cause);
    }

    fn mark_upstream_started(&self) {
        RunObserver::mark_upstream_started(self);
    }

    fn protect_secrets(&self, secrets: &[&str]) {
        RunObserver::protect_secrets(self, secrets.iter().copied());
    }
}

impl RunPublicationGuard {
    pub fn protect_secrets<'a>(&self, secrets: impl IntoIterator<Item = &'a str>) {
        self.inner.protected.register(secrets);
    }

    pub fn credential_mappings_created(&self, discoveries: Vec<CredentialDiscovery>) {
        self.credential_hits(discoveries, |discoveries, omitted_discoveries| {
            RunEvent::CredentialMappingsCreated {
                discoveries,
                omitted_discoveries,
            }
        });
    }

    pub fn credential_mappings_reused(&self, discoveries: Vec<CredentialDiscovery>) {
        self.credential_hits(discoveries, |discoveries, omitted_discoveries| {
            RunEvent::CredentialMappingsReused {
                discoveries,
                omitted_discoveries,
            }
        });
    }

    /// 命中事件的载荷上限在这里统一执行：长会话重放会让每个 Model Turn 都命中大量历史秘密，
    /// 不能让它们占满观察写入队列。占位符对所有 Run 记录，用于关联后续复用。
    fn credential_hits(
        &self,
        mut discoveries: Vec<CredentialDiscovery>,
        event: impl FnOnce(Vec<CredentialDiscovery>, usize) -> RunEvent,
    ) {
        if !self.inner.admission_queued || discoveries.is_empty() {
            return;
        }
        let omitted_discoveries = discoveries.len().saturating_sub(MAX_EVENT_DISCOVERIES);
        discoveries.truncate(MAX_EVENT_DISCOVERIES);
        for discovery in &mut discoveries {
            bound_locators(discovery, self.client_input);
        }
        let occurred_at = writer::now();
        let mut credential_events = self.inner.event_boundary.lock();
        *credential_events += 1;
        let event = event(discoveries, omitted_discoveries);
        if self
            .inner
            .observation
            .inner
            .writer
            .try_send(WriterCommand::Event {
                run_id: self.inner.run_id.clone(),
                event,
                occurred_at,
            })
            .is_err()
        {
            self.inner.gap.store(true, Ordering::Release);
        }
    }
}

/// 按上限裁剪一个映射的位置。位置按规则、来源、工具 ID 排序，直接截断会先丢掉排在后面的
/// `tool_result` 与 `user_message`，所以每种（规则，来源，是否最新输入）先各留第一项，再按顺序补满。
fn bound_locators(discovery: &mut CredentialDiscovery, client_input: bool) {
    if !client_input {
        for locator in &mut discovery.locators {
            if locator.source_type == "user_message" {
                locator.latest_input = Some(false);
            }
        }
        discovery.locators.sort_by(|a, b| {
            (&a.rule_id, &a.source_type, &a.tool_id, a.latest_input).cmp(&(
                &b.rule_id,
                &b.source_type,
                &b.tool_id,
                b.latest_input,
            ))
        });
        discovery.locators.dedup_by(|a, b| {
            (&a.rule_id, &a.source_type, &a.tool_id, a.latest_input)
                == (&b.rule_id, &b.source_type, &b.tool_id, b.latest_input)
        });
    }
    if discovery.locators.len() <= MAX_DISCOVERY_LOCATORS {
        return;
    }
    let mut kinds = std::collections::BTreeSet::new();
    let (mut kept, rest): (Vec<_>, Vec<_>) = std::mem::take(&mut discovery.locators)
        .into_iter()
        .partition(|locator| {
            kinds.insert((
                locator.rule_id.clone(),
                locator.source_type.clone(),
                locator.latest_input,
            ))
        });
    kept.extend(rest);
    discovery.omitted_locators = kept.len().saturating_sub(MAX_DISCOVERY_LOCATORS);
    kept.truncate(MAX_DISCOVERY_LOCATORS);
    discovery.locators = kept;
}

impl Drop for RunObserverInner {
    fn drop(&mut self) {
        let occurred_at = writer::now();
        if !self.admission_queued {
            // 拒绝观测准入不是一个可持久化 Run；只清理已捕获的 Trace，绝不发送孤儿事件。
            self.observation
                .inner
                .active_traces
                .lock()
                .remove(&self.run_id);
            if let Some(permit) = self.finalization.get_mut().take() {
                permit.send(WriterCommand::Finalize {
                    run_id: None,
                    rejection_id: None,
                    trace: self.trace.take(),
                    pending_finish: None,
                    credential_events: 0,
                    gap: true,
                    occurred_at,
                });
            }
            return;
        }
        for (model_turn_id, attempts) in std::mem::take(self.active_thinking.get_mut()) {
            for attempt_id in attempts {
                if self
                    .observation
                    .inner
                    .writer
                    .try_send(WriterCommand::Event {
                        run_id: self.run_id.clone(),
                        event: RunEvent::ModelThinkingFinished {
                            model_turn_id: model_turn_id.clone(),
                            attempt_id,
                        },
                        occurred_at,
                    })
                    .is_err()
                {
                    *self.gap.get_mut() = true;
                }
            }
        }
        let mut pending_finish = None;
        if !*self.terminal.get_mut() {
            pending_finish = Some((
                RunOutcome {
                    client_output_committed: *self.client_output_committed.get_mut(),
                    delivery: None,
                    delivery_completed_at: None,
                    status: "interrupted".into(),
                    terminal_reason: Some("observer_dropped".into()),
                    generation_node_id: None,
                    generation_root_id: None,
                },
                writer::now(),
                false,
            ));
        }
        let command = WriterCommand::Finalize {
            run_id: Some(self.run_id.clone()),
            rejection_id: None,
            trace: self.trace.take(),
            pending_finish,
            credential_events: *self.event_boundary.get_mut(),
            gap: *self.gap.get_mut(),
            occurred_at,
        };
        if let Some(permit) = self.finalization.get_mut().take() {
            permit.send(command);
        } else if self.observation.inner.writer.try_send(command).is_err() {
            if let Some(sink) = self.observation.inner.attempt_usage_sink.get() {
                sink.forget(&self.run_id);
            }
            tracing::warn!(run_id=%self.run_id, "observation finalization unavailable");
        }
    }
}

fn record_trace(
    trace: &FlightTraceHandle,
    run: Option<&str>,
    rejection: Option<&str>,
    event: RunEvent,
) {
    record_trace_at(trace, run, rejection, event, 0)
}
pub(super) fn record_trace_at(
    trace: &FlightTraceHandle,
    run: Option<&str>,
    rejection: Option<&str>,
    event: RunEvent,
    sequence: i64,
) {
    record_trace_observed_at(
        trace,
        run,
        rejection,
        event,
        sequence,
        chrono::Utc::now().timestamp_millis(),
    );
}

fn record_trace_observed_at(
    trace: &FlightTraceHandle,
    run: Option<&str>,
    rejection: Option<&str>,
    event: RunEvent,
    sequence: i64,
    recorded_at: i64,
) {
    let RunEvent::Wire {
        direction,
        transport,
        protocol,
        message_type,
        status_code,
        url,
        headers,
        payload,
        model_turn_id,
        attempt_id,
    } = event
    else {
        return;
    };
    let (payload_encoding, payload): (&'static str, WirePayload) = match payload {
        WirePayload::Json(serde_json::Value::Object(mut object))
            if object.get("encoding").and_then(serde_json::Value::as_str) == Some("base64") =>
        {
            (
                "base64",
                object
                    .remove("data")
                    .unwrap_or(serde_json::Value::Null)
                    .into(),
            )
        }
        WirePayload::Bytes(bytes) if std::str::from_utf8(&bytes).is_err() => {
            ("base64", WirePayload::Base64(bytes))
        }
        WirePayload::Base64(bytes) => ("base64", WirePayload::Base64(bytes)),
        other => ("json", other),
    };
    let _ = trace.record_at(
        RawTraceEvent::Wire {
            sequence,
            recorded_at,
            run_id: run.map(str::to_owned),
            rejection_id: rejection.map(str::to_owned),
            model_turn_id,
            attempt_id,
            direction,
            transport,
            protocol,
            message_type,
            status_code,
            url,
            headers,
            payload_encoding,
            payload,
            redactions: Vec::new(),
        },
        recorded_at,
    );
}

#[cfg(test)]
mod snapshot_tests {
    use std::time::Duration;

    use serde_json::{Value, json};

    fn visible_item(id: &str, text: &str) -> RunEvent {
        RunEvent::ClientVisibleContent {
            text: text.into(),
            parts: vec![serde_json::json!({"type":"text","text":text})],
            block_id: types::canonical_item_block_id(id, 0),
            item: serde_json::json!({"id":id,"role":"assistant","content":text}),
            complete: true,
        }
    }

    /// 公共重放视图：事件正文已按内容引用还原，测试只经此观察持久结果。
    async fn replayed(
        observation: &InteractionObservation,
    ) -> anyhow::Result<Vec<types::ObservationEvent>> {
        observation.flush().await?;
        observation.inner.store.replay(0).await
    }

    fn events_of<'a>(
        events: &'a [types::ObservationEvent],
        run_id: Option<&str>,
        kind: &str,
    ) -> Vec<&'a types::ObservationEvent> {
        events
            .iter()
            .filter(|event| {
                event.kind == kind && run_id.is_none_or(|id| event.run_id.as_deref() == Some(id))
            })
            .collect()
    }

    fn only_event<'a>(
        events: &'a [types::ObservationEvent],
        run_id: Option<&str>,
        kind: &str,
    ) -> &'a types::ObservationEvent {
        let found = events_of(events, run_id, kind);
        assert_eq!(found.len(), 1, "{kind} of {run_id:?}");
        found[0]
    }

    /// 持久了对应 kind 的 Run，按事件顺序。
    fn runs_with(events: &[types::ObservationEvent], kind: &str) -> Vec<String> {
        events_of(events, None, kind)
            .into_iter()
            .filter_map(|event| event.run_id.clone())
            .collect()
    }

    async fn load_trace_values(
        snapshot: crate::flight_recorder::FlightTraceSnapshot,
    ) -> anyhow::Result<Vec<Value>> {
        tokio::task::spawn_blocking(move || {
            let mut values = Vec::new();
            crate::flight_recorder::materialize_snapshot_records(
                &snapshot,
                |_, _| Ok(None),
                |record| {
                    values.push(record);
                    Ok(())
                },
            )?;
            Ok::<_, std::io::Error>(values)
        })
        .await?
        .map_err(Into::into)
    }

    use super::*;

    #[test]
    fn async_wire_headers_mask_credential_headers() {
        let mut headers = axum::http::HeaderMap::new();
        headers.insert(
            axum::http::header::AUTHORIZATION,
            axum::http::HeaderValue::from_static("Bearer boundary-secret"),
        );
        headers.insert(
            "x-api-key",
            axum::http::HeaderValue::from_static("api-key-secret"),
        );
        headers.insert(
            "x-goog-api-key",
            axum::http::HeaderValue::from_static("google-key-secret"),
        );
        headers.insert(
            axum::http::header::COOKIE,
            axum::http::HeaderValue::from_static("session=boundary-secret"),
        );

        let encoded = wire_headers_pairs_for_async(&headers).to_export_value();
        let auth = encoded["authorization"].as_str().unwrap();
        let api_key = encoded["x-api-key"].as_str().unwrap();
        let goog_key = encoded["x-goog-api-key"].as_str().unwrap();
        assert!(auth.starts_with("<REDACTED:authorization:len="), "{auth}");
        assert!(api_key.starts_with("<REDACTED:x_api_key:len="), "{api_key}");
        assert!(
            goog_key.starts_with("<REDACTED:x_goog_api_key:len="),
            "{goog_key}"
        );
        assert!(!auth.contains("boundary-secret"));
        assert!(!api_key.contains("api-key-secret"));
        assert!(!goog_key.contains("google-key-secret"));
        assert_eq!(encoded["cookie"], "session=boundary-secret");
    }

    #[test]
    fn wire_headers_preserve_duplicate_and_non_utf8_values() {
        assert_eq!(
            serde_json::to_value(WirePayload::Bytes(bytes::Bytes::from_static(b"\xff\0"))).unwrap(),
            serde_json::json!({"encoding": "base64", "data": "/wA="}),
        );
        let mut headers = axum::http::HeaderMap::new();
        headers.append(
            "x-opaque",
            axum::http::HeaderValue::from_bytes(b"\xff").expect("opaque header"),
        );
        headers.append("x-opaque", axum::http::HeaderValue::from_static("plain"));
        headers.append(
            "x-opaque",
            axum::http::HeaderValue::from_bytes("雪".as_bytes()).expect("UTF-8 header"),
        );

        assert_eq!(
            wire_headers_pairs(&headers).to_export_value()["x-opaque"],
            serde_json::json!([
                {"encoding": "base64", "data": "/w=="},
                "plain",
                "雪",
            ])
        );
    }

    #[tokio::test]
    async fn shared_wire_capture_preserves_binary_payload_encoding() -> anyhow::Result<()> {
        let directory = tempfile::tempdir()?;
        let engine =
            crate::flight_recorder::FlightRecorderEngine::new(directory.path().to_path_buf(), 7)?;
        let handle = engine.create_trace(
            crate::flight_recorder::TraceOwner::InferenceRun {
                interaction_id: None,
                run_id: "run".into(),
            },
            "test".into(),
            crate::flight_recorder::RedactionMode::Standard,
            123,
        );
        for (index, body) in [b"\xff\0".as_slice(), "雪".as_bytes()]
            .into_iter()
            .enumerate()
        {
            record_trace_observed_at(
                &handle,
                Some("run"),
                None,
                RunEvent::Wire {
                    direction: "upstream_response".into(),
                    transport: "http".into(),
                    protocol: "responses".into(),
                    message_type: "body_chunk".into(),
                    model_turn_id: None,
                    attempt_id: None,
                    status_code: Some(200),
                    url: None,
                    headers: WireHeaders::Empty,
                    payload: WirePayload::Bytes(bytes::Bytes::copy_from_slice(body)),
                },
                index as i64 + 1,
                123,
            );
        }
        let records = load_trace_values(handle.snapshot(i64::MAX).await?).await?;
        assert_eq!(records[0]["payload_encoding"], "base64");
        assert_eq!(records[0]["payload"], "/wA=");
        assert_eq!(records[1]["payload_encoding"], "json");
        assert_eq!(records[1]["payload"], "雪");
        handle.finish().await;
        engine.shutdown().await;
        Ok(())
    }

    /// Every test admission crosses the same one-call boundary as production.
    fn facts(items: Vec<stravia_runtime_contract::protocol::ir::AiItem>) -> AdmissionFacts {
        AdmissionFacts {
            client_request: Arc::new(stravia_runtime_contract::protocol::ir::AiRequest::new(
                "model", items,
            )),
            has_new_user: true,
            has_matching_pending_tool_result: false,
            generation_root_id: None,
            generation_parent_id: None,
        }
    }

    async fn write_fixture(pool: &sqlx::SqlitePool, sql: &'static str) -> anyhow::Result<()> {
        let mut connection = pool.begin_write().await?;
        sqlx::raw_sql(sql).execute(&mut *connection).await?;
        connection.commit().await?;
        Ok(())
    }

    #[tokio::test]
    async fn retention_failure_preserves_committed_progress_and_can_resume() -> anyhow::Result<()> {
        let directory = tempfile::tempdir()?;
        let pool = crate::test_db::migrated_sqlite_pool().await?;
        let observation = test_observation(&pool, directory.path(), false).await;
        // 活动时间取 0..=1024，清理时间固定在保留窗口之后 10 秒，窗口两侧都由数据决定。
        let sweep_at = i64::from(observation.inner.retention.days()) * 86_400_000 + 10_000;
        let mut connection = pool.begin_write().await?;
        sqlx::query(
            "WITH RECURSIVE seeds(n) AS (
                 VALUES(0) UNION ALL SELECT n+1 FROM seeds WHERE n<1024
             )
             INSERT INTO interaction_observations
                 (id,principal,root_id,root_run_id,first_route_id,status,
                  started_at,last_active_at)
             SELECT printf('retention-%04d',n),'owner',printf('retention-%04d',n),
                    printf('run-%04d',n),'route','completed',0,n FROM seeds",
        )
        .execute(&mut *connection)
        .await?;
        sqlx::raw_sql(
            "INSERT INTO interaction_observations
                 (id,principal,root_id,root_run_id,first_route_id,status,
                  started_at,last_active_at)
             VALUES ('retention-running','owner','running','running','route','running',0,0),
                    ('retention-fresh','owner','fresh','fresh','route','completed',0,9223372036854775807);
             CREATE TRIGGER retention_delete_fault BEFORE DELETE ON interaction_observations
             WHEN OLD.id='retention-1024'
             BEGIN SELECT RAISE(ABORT,'retention fixture delete fault'); END;",
        )
        .execute(&mut *connection)
        .await?;
        connection.commit().await?;

        let mut resets = observation.inner.updates.subscribe();
        let error = observation
            .sweep_history(sweep_at, retention_window(&observation))
            .await
            .unwrap_err();
        assert!(format!("{error:#}").contains("retention fixture delete fault"));
        assert!(matches!(
            resets.try_recv(),
            Ok(ObservationUpdate::ResetRequired { .. })
        ));
        assert!(resets.is_empty());
        // 后续批次失败不能回滚已提交的清理，也不能删除未完成的当前批次。
        let retained: Vec<String> = sqlx::query_scalar(
            "SELECT id FROM interaction_observations
             WHERE id IN ('retention-0000','retention-1024','retention-running','retention-fresh')
             ORDER BY id",
        )
        .fetch_all(&pool)
        .await?;
        assert_eq!(
            retained,
            vec!["retention-1024", "retention-fresh", "retention-running"]
        );

        write_fixture(&pool, "DROP TRIGGER retention_delete_fault").await?;
        observation
            .sweep_history(sweep_at, retention_window(&observation))
            .await?;
        let retained: Vec<String> =
            sqlx::query_scalar("SELECT id FROM interaction_observations ORDER BY id")
                .fetch_all(&pool)
                .await?;
        assert_eq!(retained, vec!["retention-fresh", "retention-running"]);
        observation.shutdown().await;
        pool.close().await;
        Ok(())
    }

    #[tokio::test(flavor = "current_thread")]
    async fn asynchronous_usage_failure_blocks_public_clear_but_diagnostic_gap_does_not()
    -> anyhow::Result<()> {
        for stats_bearing in [true, false] {
            let directory = tempfile::tempdir()?;
            let pool = crate::test_db::migrated_sqlite_pool().await?;
            let observation = test_observation(&pool, directory.path(), false).await;
            let run = test_run(&observation, "async-summary", facts(Vec::new()));
            run.record(RunEvent::ModelTurnStarted {
                retention_detached: false,
                model_turn_id: "async-turn".into(),
                route_id: "route".into(),
                route_purpose: None,
                model_display_name: None,
                estimated_input_tokens: None,
            });
            run.record(RunEvent::TargetAttemptStarted {
                model_turn_id: "async-turn".into(),
                attempt_id: "async-attempt".into(),
                target_id: "target".into(),
                backend_kind: crate::types::BackendKind::Provider,
                provider_id: Some("provider".into()),
                provider_name: Some("Provider".into()),
                worker_id: None,
                worker_name: None,
                engine_id: None,
                route_purpose: None,
                upstream_model: "model".into(),
                protocol: "responses".into(),
                upstream_url: "http://localhost".into(),
                cost_basis: None,
            });
            run.record(RunEvent::TargetAttemptFinished {
                model_turn_id: "async-turn".into(),
                attempt_id: "async-attempt".into(),
                status: "completed".into(),
                status_code: None,
                error_code: None,
                error: None,
                duration_ms: 100,
                first_token_ms: None,
                usage: Some(ConfirmedUsage {
                    input_tokens: Some(10),
                    output_tokens: Some(7),
                    cache_read_tokens: Some(0),
                    cache_write_tokens: None,
                    reasoning_tokens: None,
                    ..Default::default()
                }),
                amounts: None,
            });
            observation.flush().await?;
            write_fixture(&pool, "UPDATE inference_run_observations SET status='completed',finished_at=started_at+100 WHERE id='async-summary'; UPDATE model_turn_observations SET status='completed',finished_at=started_at+100 WHERE id='async-turn'; UPDATE interaction_observations SET status='completed' WHERE root_run_id='async-summary';").await?;
            if stats_bearing {
                write_fixture(&pool, "CREATE TRIGGER async_summary_fault BEFORE UPDATE ON stats_usage_buckets BEGIN SELECT RAISE(ABORT,'summary unavailable'); END;").await?;
                run.record(RunEvent::UsageConfirmed {
                    model_turn_id: "async-turn".into(),
                    attempt_id: "async-attempt".into(),
                    usage: ConfirmedUsage {
                        input_tokens: None,
                        output_tokens: Some(99),
                        cache_read_tokens: None,
                        cache_write_tokens: None,
                        reasoning_tokens: None,
                        ..Default::default()
                    },
                });
                // Public cleanup's barrier must observe the failed asynchronous transaction.
                assert!(observation.clear_history().await.is_err());
                let retained: (i64, bool) = sqlx::query_as("SELECT (SELECT output_tokens FROM target_attempt_observations WHERE id='async-attempt'),observation_gap FROM interaction_observations WHERE root_run_id='async-summary'")
                    .fetch_one(&pool).await?;
                assert_eq!(retained, (7, true));
                write_fixture(&pool, "DROP TRIGGER async_summary_fault").await?;
                // Removing the storage fault cannot reconstruct the discarded confirmed revision.
                assert!(observation.clear_history().await.is_err());
                assert!(
                    observation
                        .sweep_history(
                            chrono::Utc::now().timestamp_millis(),
                            retention_window(&observation)
                        )
                        .await
                        .is_err()
                );
            } else {
                write_fixture(&pool, "CREATE TRIGGER async_diagnostic_fault BEFORE INSERT ON observation_events BEGIN SELECT RAISE(ABORT,'diagnostic unavailable'); END;").await?;
                run.record(visible_item("diagnostic-only", "text"));
                observation.flush().await?;
                write_fixture(&pool, "DROP TRIGGER async_diagnostic_fault").await?;
                observation.clear_history().await?;
                let retained: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM interaction_observations WHERE root_run_id='async-summary'")
                    .fetch_one(&pool).await?;
                assert_eq!(retained, 0);
            }
            observation.stop_background();
            drop(run);
            drop(observation);
            pool.close().await;
        }
        for (diagnostic_first, fail_watermark) in
            [(true, false), (false, false), (true, true), (false, true)]
        {
            let directory = tempfile::tempdir()?;
            let pool = crate::test_db::migrated_sqlite_pool().await?;
            let observation = test_observation(&pool, directory.path(), false).await;
            let run = test_run(&observation, "mixed-batch", facts(Vec::new()));
            run.record(RunEvent::ModelTurnStarted {
                retention_detached: false,
                model_turn_id: "mixed-turn".into(),
                route_id: "route".into(),
                route_purpose: None,
                model_display_name: None,
                estimated_input_tokens: None,
            });
            run.record(RunEvent::TargetAttemptStarted {
                model_turn_id: "mixed-turn".into(),
                attempt_id: "mixed-attempt".into(),
                target_id: "target".into(),
                backend_kind: crate::types::BackendKind::Provider,
                provider_id: Some("provider".into()),
                provider_name: Some("Provider".into()),
                worker_id: None,
                worker_name: None,
                engine_id: None,
                route_purpose: None,
                upstream_model: "model".into(),
                protocol: "responses".into(),
                upstream_url: "http://localhost".into(),
                cost_basis: None,
            });
            run.record(RunEvent::TargetAttemptFinished {
                model_turn_id: "mixed-turn".into(),
                attempt_id: "mixed-attempt".into(),
                status: "completed".into(),
                status_code: None,
                error_code: None,
                error: None,
                duration_ms: 100,
                first_token_ms: None,
                usage: Some(ConfirmedUsage {
                    input_tokens: Some(10),
                    output_tokens: Some(7),
                    cache_read_tokens: Some(0),
                    cache_write_tokens: None,
                    reasoning_tokens: None,
                    ..Default::default()
                }),
                amounts: None,
            });
            observation.flush().await?;
            let fault = if fail_watermark {
                "CREATE TRIGGER mixed_diagnostic_fault BEFORE UPDATE OF last_event_sequence ON inference_run_observations WHEN NEW.id='mixed-batch' BEGIN SELECT RAISE(ABORT,'watermark unavailable'); END;"
            } else {
                "CREATE TRIGGER mixed_diagnostic_fault BEFORE INSERT ON observation_events WHEN NEW.kind='credential_mappings_created' BEGIN SELECT RAISE(ABORT,'diagnostic unavailable'); END;"
            };
            write_fixture(&pool, fault).await?;
            let diagnostic = RunEvent::CredentialMappingsCreated {
                discoveries: vec![CredentialDiscovery {
                    rule_ids: vec!["rule".into()],
                    source_types: vec!["user_message".into()],
                    ..Default::default()
                }],
                omitted_discoveries: 0,
            };
            let usage = RunEvent::UsageConfirmed {
                model_turn_id: "mixed-turn".into(),
                attempt_id: "mixed-attempt".into(),
                usage: ConfirmedUsage {
                    input_tokens: None,
                    output_tokens: Some(99),
                    cache_read_tokens: None,
                    cache_write_tokens: None,
                    reasoning_tokens: None,
                    ..Default::default()
                },
            };
            // No await between these sends: on this current-thread runtime both
            // commands are queued before the real writer can collect either one.
            if diagnostic_first {
                run.record(diagnostic);
                run.record(usage);
            } else {
                run.record(usage);
                run.record(diagnostic);
            }
            let flushed = observation.flush().await;
            let retained: (i64, bool) = sqlx::query_as("SELECT (SELECT output_tokens FROM target_attempt_observations WHERE id='mixed-attempt'),observation_gap FROM interaction_observations WHERE root_run_id='mixed-batch'")
                .fetch_one(&pool).await?;
            write_fixture(&pool, "DROP TRIGGER mixed_diagnostic_fault").await?;
            let cleared = observation.clear_history().await;
            observation.stop_background();
            drop(run);
            drop(observation);
            pool.close().await;

            assert_eq!(
                retained,
                (99, true),
                "diagnostic_first={diagnostic_first}, fail_watermark={fail_watermark}"
            );
            assert!(
                flushed.is_ok(),
                "diagnostic loss must not poison usage durability"
            );
            assert!(
                cleared.is_ok(),
                "diagnostic loss must not block history cleanup"
            );
        }
        Ok(())
    }

    type RunRow = (String, String, Option<String>, String, Option<String>);

    /// 当前配置的保留窗口；扫描入口的保留期由调用方给定。
    fn retention_window(observation: &InteractionObservation) -> std::time::Duration {
        observation.inner.retention.window()
    }

    async fn test_observation(
        pool: &sqlx::SqlitePool,
        directory: &std::path::Path,
        persistent: bool,
    ) -> InteractionObservation {
        InteractionObservation::new(
            Some(pool.clone()),
            None,
            directory.to_path_buf(),
            crate::history_retention::HistoryRetention::new(1),
            persistent,
            crate::test_db::noop_generations(),
        )
        .await
    }

    fn test_run(
        observation: &InteractionObservation,
        id: &str,
        facts: AdmissionFacts,
    ) -> RunObserver {
        test_project_run(observation, id, None, facts)
    }

    fn test_project_run(
        observation: &InteractionObservation,
        id: &str,
        project: Option<&str>,
        facts: AdmissionFacts,
    ) -> RunObserver {
        let mut ingress = observation.observe_ingress(IngressStart {
            id: id.into(),
            method: "POST".into(),
            path: "/v1/responses".into(),
            protocol: "responses".into(),
        });
        if let Some(project) = project {
            ingress.set_authenticated_project(project, project);
        }
        ingress.admit(
            RunStart {
                id: id.into(),
                principal: "owner".into(),
                api_key_id: None,
                api_key_name: None,
                route_id: "route".into(),
                model_display_name: None,
                ingress_protocol: "responses".into(),
            },
            facts,
        )
    }

    #[tokio::test]
    async fn clear_debug_still_clears_pins_when_usage_is_incomplete() -> anyhow::Result<()> {
        let directory = tempfile::tempdir()?;
        let pool = crate::test_db::migrated_sqlite_pool().await?;
        let observation = test_observation(&pool, directory.path(), true).await;
        let run = test_run(&observation, "failed-finish", facts(Vec::new()));
        observation.flush().await?;
        write_fixture(&pool, "CREATE TRIGGER finish_fault BEFORE UPDATE OF finished_at ON inference_run_observations BEGIN SELECT RAISE(ABORT,'finish unavailable'); END;").await?;
        run.finish(RunOutcome {
            client_output_committed: true,
            delivery: None,
            delivery_completed_at: Some(writer::now()),
            status: "failed".into(),
            terminal_reason: None,
            generation_node_id: None,
            generation_root_id: None,
        });
        drop(run);
        assert!(observation.flush().await.is_err());
        assert!(observation.flight_recorder().pinned_bytes() > 0);
        observation.clear_debug().await?;
        assert_eq!(observation.flight_recorder().pinned_bytes(), 0);
        assert!(observation.clear_history().await.is_err());
        observation.shutdown().await;
        assert!(observation.clear_debug().await.is_err());
        Ok(())
    }

    #[tokio::test]
    async fn clear_debug_drains_pending_failure_pins_before_removing_traces() -> anyhow::Result<()>
    {
        use tokio::time::{Duration, timeout};
        let directory = tempfile::tempdir()?;
        let pool = crate::test_db::migrated_sqlite_pool().await?;
        let observation = test_observation(&pool, directory.path(), true).await;
        let (started, release) = observation.flight_recorder().hold_next_pin();
        for id in ["blocked-pin", "queued-pin"] {
            let run = test_run(&observation, id, facts(Vec::new()));
            run.finish(RunOutcome {
                client_output_committed: true,
                delivery: None,
                delivery_completed_at: Some(writer::now()),
                status: "failed".into(),
                terminal_reason: None,
                generation_node_id: None,
                generation_root_id: None,
            });
        }
        timeout(Duration::from_secs(5), started).await??;
        let mut clear = Box::pin(observation.clear_debug());
        assert!(futures::poll!(&mut clear).is_pending());
        release.send(()).unwrap();
        timeout(Duration::from_secs(5), clear).await??;
        observation.flush().await?;
        assert_eq!(observation.flight_recorder().pinned_bytes(), 0);
        assert!(
            observation
                .flight_recorder()
                .pinned_db_owner_ids()
                .0
                .is_empty()
        );
        observation.shutdown().await;
        Ok(())
    }

    #[tokio::test]
    async fn slow_pin_does_not_block_finish_but_shutdown_drains_it() -> anyhow::Result<()> {
        use tokio::time::{Duration, timeout};
        let directory = tempfile::tempdir()?;
        let pool = crate::test_db::migrated_sqlite_pool().await?;
        let observation = test_observation(&pool, directory.path(), true).await;
        let (started, release) = observation.flight_recorder().hold_next_pin();
        let delivered_at = writer::now();
        let finish = |id: &str, status: &str| {
            let run = test_run(&observation, id, facts(Vec::new()));
            run.finish(RunOutcome {
                client_output_committed: true,
                delivery: None,
                delivery_completed_at: Some(delivered_at),
                status: status.into(),
                terminal_reason: None,
                generation_node_id: None,
                generation_root_id: None,
            });
        };
        finish("failed-pin", "failed");
        timeout(Duration::from_secs(5), started).await??;
        let mut updates = observation.inner.updates.subscribe();
        for n in 1..100 {
            finish(&format!("failed-pin-{n}"), "failed");
        }
        finish("after-pin", "completed");
        timeout(Duration::from_secs(5), async {
            loop {
                if let ObservationUpdate::Event(event) = updates.recv().await?
                    && event.run_id.as_deref() == Some("after-pin")
                    && event.kind == "run_finished"
                {
                    return Ok::<_, anyhow::Error>(());
                }
            }
        })
        .await??;
        let committed: i64 = sqlx::query_scalar("SELECT delivery_completed_at FROM inference_run_observations WHERE id='after-pin' AND finished_at IS NOT NULL")
            .fetch_one(&pool).await?;
        assert_eq!(committed, delivered_at);
        let mut shutdown = Box::pin(observation.shutdown());
        assert!(futures::poll!(&mut shutdown).is_pending());
        release.send(()).unwrap();
        timeout(Duration::from_secs(60), shutdown).await?;
        assert_eq!(
            observation.flight_recorder().pinned_db_owner_ids().0.len(),
            100
        );
        Ok(())
    }

    #[tokio::test]
    async fn admitted_run_exposes_writer_attribution() -> anyhow::Result<()> {
        let directory = tempfile::tempdir()?;
        let pool = crate::test_db::migrated_sqlite_pool().await?;
        let observation = test_observation(&pool, directory.path(), false).await;
        let run = test_run(&observation, "attributed-run", facts(Vec::new()));
        let mut attribution = run.interaction_id();
        while attribution.borrow_and_update().is_none() {
            attribution.changed().await?;
        }
        let interaction_id = attribution.borrow().clone().unwrap();
        observation.flush().await?;
        let persisted: String = sqlx::query_scalar(
            "SELECT interaction_id FROM inference_run_observations WHERE id='attributed-run'",
        )
        .fetch_one(&pool)
        .await?;
        assert_eq!(interaction_id, persisted);
        Ok(())
    }

    #[tokio::test]
    async fn delivered_final_receipt_settles_before_finish_without_tail_window()
    -> anyhow::Result<()> {
        let directory = tempfile::tempdir()?;
        let pool = crate::test_db::migrated_sqlite_pool().await?;
        let observation = test_observation(&pool, directory.path(), false).await;
        let run = test_run(&observation, "receipt-no-window", facts(Vec::new()));
        let delivered_at = writer::now();
        run.observe_client_completion(&[], &[], delivered_at, false);
        run.observe_client_completion(&[], &[], delivered_at + 1, false);
        observation.flush().await?;
        let row: (String, Option<i64>, Option<i64>, bool) = sqlx::query_as(
            "SELECT status,delivery_completed_at,finished_at,user_interrupted FROM inference_run_observations WHERE id='receipt-no-window'",
        ).fetch_one(&pool).await?;
        assert_eq!(
            row,
            (
                "completed".into(),
                Some(delivered_at),
                Some(delivered_at),
                false
            )
        );
        run.finish(RunOutcome {
            client_output_committed: true,
            delivery: None,
            delivery_completed_at: Some(delivered_at),
            status: "completed".into(),
            terminal_reason: None,
            generation_node_id: None,
            generation_root_id: None,
        });
        observation.flush().await?;
        let count: i64 = sqlx::query_scalar(
            "SELECT COUNT(*) FROM observation_events WHERE run_id='receipt-no-window' AND kind='run_state_changed'",
        ).fetch_one(&pool).await?;
        assert_eq!(count, 1);
        Ok(())
    }

    #[tokio::test]
    async fn local_validation_rejection_requires_no_upstream_send() -> anyhow::Result<()> {
        let directory = tempfile::tempdir()?;
        let pool = crate::test_db::migrated_sqlite_pool().await?;
        let observation = test_observation(&pool, directory.path(), false).await;
        for (id, sent) in [("local-validation", false), ("after-upstream", true)] {
            let run = test_run(&observation, id, facts(Vec::new()));
            run.record(RunEvent::ModelTurnStarted {
                retention_detached: false,
                model_turn_id: id.into(),
                route_id: "route".into(),
                route_purpose: None,
                model_display_name: None,
                estimated_input_tokens: None,
            });
            run.record(RunEvent::TargetAttemptStarted {
                model_turn_id: id.into(),
                attempt_id: id.into(),
                target_id: "target".into(),
                backend_kind: crate::types::BackendKind::Provider,
                provider_id: Some("provider".into()),
                provider_name: Some("Provider".into()),
                worker_id: None,
                worker_name: None,
                engine_id: None,
                route_purpose: None,
                upstream_model: "model".into(),
                protocol: "messages".into(),
                upstream_url: "http://127.0.0.1".into(),
                cost_basis: None,
            });
            if sent {
                run.mark_upstream_started();
            }
            // 与 Model Turn 的本地校验诊断一致：没有 HTTP 状态，但有稳定错误码。
            run.record_failure(FailureDiagnostic {
                source: Some("platform".into()),
                code: Some("vendor_request_invalid".into()),
                ..Default::default()
            });
            run.finish(RunOutcome {
                client_output_committed: false,
                delivery: None,
                delivery_completed_at: None,
                status: "failed".into(),
                terminal_reason: None,
                generation_node_id: None,
                generation_root_id: None,
            });
        }
        observation.flush().await?;
        let rows: Vec<(String, bool)> = sqlx::query_as(
            "SELECT id,rejected_before_target FROM inference_run_observations ORDER BY id",
        )
        .fetch_all(&pool)
        .await?;
        assert_eq!(
            rows,
            [
                ("after-upstream".into(), false),
                ("local-validation".into(), true)
            ]
        );
        let counters: (i64, i64) = sqlx::query_as(
            "SELECT SUM(terminal_request_count),SUM(failed_request_count) FROM stats_usage_buckets WHERE scope='global'",
        )
        .fetch_one(&pool)
        .await?;
        assert_eq!(counters, (1, 1));
        observation.shutdown().await;
        pool.close().await;
        Ok(())
    }

    #[tokio::test]
    async fn final_failure_cannot_be_successfulized_by_receipt_or_finish() -> anyhow::Result<()> {
        let directory = tempfile::tempdir()?;
        let pool = crate::test_db::migrated_sqlite_pool().await?;
        let observation = test_observation(&pool, directory.path(), false).await;
        let run = test_run(&observation, "failed-receipt", facts(Vec::new()));
        run.record_failure(FailureDiagnostic::platform(
            "terminal_fault",
            "The stream failed.",
            502,
        ));
        run.observe_client_completion(&[], &[], writer::now(), false);
        run.finish(RunOutcome {
            client_output_committed: false,
            delivery: None,
            delivery_completed_at: None,
            status: "completed".into(),
            terminal_reason: None,
            generation_node_id: None,
            generation_root_id: None,
        });
        observation.flush().await?;
        let row: (String, Option<i64>, Option<String>) = sqlx::query_as(
            "SELECT status,delivery_completed_at,terminal_reason FROM inference_run_observations WHERE id='failed-receipt'",
        ).fetch_one(&pool).await?;
        assert_eq!(row, ("failed".into(), None, Some("terminal_fault".into())));
        Ok(())
    }

    #[tokio::test]
    async fn unrelated_admission_does_not_split_a_delivery_but_a_matching_tail_sees_it()
    -> anyhow::Result<()> {
        use stravia_runtime_contract::protocol::ir::{AiItem, MessageContent, Role};
        let directory = tempfile::tempdir()?;
        let pool = crate::test_db::migrated_sqlite_pool().await?;
        let observation = test_observation(&pool, directory.path(), false).await;
        let user = |text: &str| AiItem {
            role: Role::User,
            content: MessageContent::Text(Arc::new(text.into())),
            tool_calls: None,
            tool_call_id: None,
            meta: None,
        };
        let outcome = |at| RunOutcome {
            client_output_committed: true,
            delivery: None,
            delivery_completed_at: Some(at),
            status: "completed".into(),
            terminal_reason: None,
            generation_node_id: None,
            generation_root_id: None,
        };
        let answer = AiItem::output_text(
            "answer long enough to identify a retained assistant turn. ".repeat(8),
        );
        let question = user("first question");
        let first = test_run(&observation, "receipt-first", facts(vec![question.clone()]));
        let at = writer::now();
        first.observe_client_completion(
            std::slice::from_ref(&question),
            std::slice::from_ref(&answer),
            at,
            false,
        );
        let other = test_run(
            &observation,
            "receipt-other",
            facts(vec![user("unrelated")]),
        );
        let other_at = writer::now();
        other.observe_client_completion(
            &[],
            &[AiItem::output_text("unrelated result")],
            other_at,
            false,
        );
        let mut follows = facts(vec![question, answer]);
        follows.has_new_user = false;
        let child = test_run(&observation, "receipt-follow", follows);
        first.finish(outcome(at));
        other.finish(outcome(other_at));
        child.finish(outcome(writer::now()));
        observation.flush().await?;
        let events = replayed(&observation).await?;
        assert!(events_of(&events, Some("receipt-other"), "run_state_changed").is_empty());
        let receipt = only_event(&events, Some("receipt-first"), "run_state_changed");
        let admitted = only_event(&events, Some("receipt-follow"), "run_admitted");
        assert!(receipt.sequence < admitted.sequence);
        let parent: Option<String> = sqlx::query_scalar(
            "SELECT parent_run_id FROM inference_run_observations WHERE id='receipt-follow'",
        )
        .fetch_one(&pool)
        .await?;
        assert_eq!(parent.as_deref(), Some("receipt-first"));
        let stored: i64 = sqlx::query_scalar(
            "SELECT delivery_completed_at FROM inference_run_observations WHERE id='receipt-other'",
        )
        .fetch_one(&pool)
        .await?;
        assert_eq!(stored, other_at);
        observation.shutdown().await;
        pool.close().await;
        Ok(())
    }

    /// 客户端交付结算、尾源与 Generation 节点随 `run_finished` 同一收尾事务落盘：
    /// 不再为交付结算单独写 `run_state_changed` 行；在收尾前被屏障强制落盘时仍照常出现。
    #[tokio::test]
    async fn client_completion_rides_on_the_run_closeout() -> anyhow::Result<()> {
        use stravia_runtime_contract::protocol::ir::{AiItem, ToolCall};
        let directory = tempfile::tempdir()?;
        let pool = crate::test_db::migrated_sqlite_pool().await?;
        let observation = test_observation(&pool, directory.path(), false).await;
        let call = |id: &str| {
            AiItem::function_call(ToolCall {
                id: id.into(),
                name: "probe".into(),
                arguments: "{}".into(),
                format: Default::default(),
            })
        };
        let outcome = |node: Option<&str>, delivered_at: i64| RunOutcome {
            client_output_committed: true,
            delivery: None,
            delivery_completed_at: Some(delivered_at),
            status: "waiting_client".into(),
            terminal_reason: None,
            generation_node_id: node.map(str::to_owned),
            generation_root_id: None,
        };

        let merged = test_run(&observation, "closeout-merged", facts(Vec::new()));
        let delivered_at = writer::now();
        merged.observe_client_completion(&[], &[call("merged-call")], delivered_at, true);
        merged.finish(outcome(Some("node-merged"), delivered_at));
        observation.flush().await?;

        let barrier = test_run(&observation, "closeout-barrier", facts(Vec::new()));
        barrier.observe_client_completion(&[], &[call("barrier-call")], delivered_at, true);
        observation.flush().await?;
        barrier.finish(outcome(Some("node-barrier"), delivered_at));
        observation.flush().await?;

        let events = replayed(&observation).await?;
        assert!(
            events_of(&events, Some("closeout-merged"), "run_state_changed").is_empty(),
            "delivery settlement shares the closeout transaction"
        );
        assert_eq!(
            events_of(&events, Some("closeout-merged"), "run_finished").len(),
            1
        );
        assert_eq!(
            events_of(&events, Some("closeout-barrier"), "run_state_changed").len(),
            1,
            "a barrier before closeout commits the settlement on its own"
        );
        for (run, node) in [
            ("closeout-merged", "node-merged"),
            ("closeout-barrier", "node-barrier"),
        ] {
            let stored: (Option<i64>, Option<String>) = sqlx::query_as(
                "SELECT r.delivery_completed_at,t.generation_node_id FROM inference_run_observations r JOIN observation_tail_sources t ON t.run_id=r.id WHERE r.id=?",
            )
            .bind(run)
            .fetch_one(&pool)
            .await?;
            assert_eq!(stored, (Some(delivered_at), Some(node.to_owned())), "{run}");
        }
        observation.shutdown().await;
        pool.close().await;
        Ok(())
    }

    #[tokio::test]
    async fn retention_yields_to_admission_before_finishing_the_expired_window()
    -> anyhow::Result<()> {
        let directory = tempfile::tempdir()?;
        let pool = crate::test_db::migrated_sqlite_pool().await?;
        let observation = test_observation(&pool, directory.path(), false).await;
        let mut connection = pool.begin_write().await?;
        for index in 0..205 {
            let id = format!("expired-{index:04}");
            sqlx::query("INSERT INTO interaction_observations (id,principal,root_id,root_run_id,first_route_id,status,started_at,last_active_at) VALUES (?,'owner',?,?,'route','completed',0,0)")
                .bind(&id).bind(&id).bind(&id).execute(&mut *connection).await?;
        }
        // 用存储屏障检验实际写入先后，不依赖机器速度或调度延迟。
        sqlx::raw_sql("CREATE TRIGGER require_admission_progress BEFORE DELETE ON interaction_observations WHEN OLD.id='expired-0204' AND NOT EXISTS (SELECT 1 FROM inference_run_observations WHERE id='during-retention') BEGIN SELECT RAISE(ABORT,'retention starved admission'); END;")
            .execute(&mut *connection).await?;
        connection.commit().await?;
        let mut resets = observation.inner.updates.subscribe();
        // 通知合并到整轮结束，改用已提交的删除作为首批屏障。准入与后续清理并行，
        // 存储触发器仍要求准入先于最后一批提交。
        let admit = async {
            while sqlx::query_scalar::<_, bool>(
                "SELECT EXISTS(SELECT 1 FROM interaction_observations WHERE id='expired-0000')",
            )
            .fetch_one(&pool)
            .await?
            {
                tokio::task::yield_now().await;
            }
            let run = test_run(&observation, "during-retention", facts(Vec::new()));
            observation.flush().await?;
            Ok::<_, anyhow::Error>(run)
        };
        let (_, run) = tokio::try_join!(observation.purge_history(Some(1)), admit)?;
        let mut reset_count = 0;
        while !resets.is_empty() {
            if matches!(resets.try_recv()?, ObservationUpdate::ResetRequired { .. }) {
                reset_count += 1;
            }
        }
        assert_eq!(reset_count, 1);
        let retained: i64 = sqlx::query_scalar(
            "SELECT COUNT(*) FROM interaction_observations WHERE last_active_at<=1",
        )
        .fetch_one(&pool)
        .await?;
        assert_eq!(retained, 0);
        let status: String = sqlx::query_scalar(
            "SELECT status FROM inference_run_observations WHERE id='during-retention'",
        )
        .fetch_one(&pool)
        .await?;
        assert_eq!(status, "running");
        drop(run);
        observation.shutdown().await;
        pool.close().await;
        Ok(())
    }

    #[tokio::test]
    async fn rejected_admission_stays_inert_after_queue_recovers() -> anyhow::Result<()> {
        let directory = tempfile::tempdir()?;
        let pool = crate::test_db::migrated_sqlite_pool().await?;
        let observation = test_observation(&pool, directory.path(), true).await;
        // 不让写者运行，真实占满有界队列；随后释放压力也不能复活失败的准入。
        while observation.inner.writer.capacity() > 0 {
            let (done, _) = oneshot::channel();
            assert!(
                observation
                    .inner
                    .writer
                    .try_send(WriterCommand::Barrier(done))
                    .is_ok()
            );
        }
        let rejected: Vec<_> = (0..writer::QUEUE_CAPACITY)
            .map(|index| {
                test_run(
                    &observation,
                    &format!("rejected-inert-{index}"),
                    facts(Vec::new()),
                )
            })
            .collect();
        observation.flush().await?;
        for run in rejected {
            let mut attribution = run.interaction_id();
            assert!(attribution.changed().await.is_err());
            assert!(attribution.borrow().is_none());
            run.record(RunEvent::ModelTurnStarted {
                retention_detached: false,
                model_turn_id: "orphan-turn".into(),
                route_id: "route".into(),
                route_purpose: None,
                model_display_name: None,
                estimated_input_tokens: None,
            });
            run.observe_client_completion(&[], &[], writer::now(), false);
            run.finish(RunOutcome {
                client_output_committed: true,
                delivery: None,
                delivery_completed_at: None,
                status: "completed".into(),
                terminal_reason: None,
                generation_node_id: None,
                generation_root_id: None,
            });
        }
        // 已拒绝的 Run 不能在恢复后占掉下一条正常观测的准入容量。
        let next = test_run(&observation, "after-rejected", facts(Vec::new()));
        next.observe_client_completion(&[], &[], writer::now(), false);
        next.finish(RunOutcome {
            client_output_committed: true,
            delivery: None,
            delivery_completed_at: None,
            status: "completed".into(),
            terminal_reason: None,
            generation_node_id: None,
            generation_root_id: None,
        });
        drop(next);
        observation.flush().await?;
        let status: Option<String> = sqlx::query_scalar(
            "SELECT status FROM inference_run_observations WHERE id='after-rejected'",
        )
        .fetch_optional(&pool)
        .await?;
        assert_eq!(status.as_deref(), Some("completed"));
        let events: i64 = sqlx::query_scalar(
            "SELECT COUNT(*) FROM observation_events WHERE run_id LIKE 'rejected-inert-%'",
        )
        .fetch_one(&pool)
        .await?;
        assert_eq!(events, 0);
        assert!(observation.inner.active_traces.lock().is_empty());
        Ok(())
    }

    fn early_confirmation(id: &str) -> RunEvent {
        RunEvent::UsageConfirmed {
            model_turn_id: id.into(),
            attempt_id: id.into(),
            usage: ConfirmedUsage {
                input_tokens: Some(17),
                ..Default::default()
            },
        }
    }

    #[tokio::test]
    #[ignore = "pg18"]
    async fn pg18_orphan_commit_failure_restores_confirmed_usage() -> anyhow::Result<()> {
        let (_template, db) = crate::test_db::pg18().await?;
        let pool = sqlx::PgPool::from_native(db.pool().primary().clone());
        let dir = tempfile::tempdir()?;
        let observation = InteractionObservation::new(
            None,
            Some(pool.clone()),
            dir.path().into(),
            crate::history_retention::HistoryRetention::new(1),
            false,
            crate::test_db::noop_generations(),
        )
        .await;
        let id = "rollback";
        let run = test_run(&observation, id, facts(Vec::new()));
        run.record(RunEvent::ObservationGap {
            reason: "writer_overflow".into(),
        });
        run.record(early_confirmation(id));
        observation.flush().await?;
        let committed = observation.inner.store.max_sequence().await?;
        let leaf: String = sqlx::query_scalar("SELECT tableoid::regclass::text FROM observation_events WHERE run_id='rollback' LIMIT 1").fetch_one(&pool).await?;
        sqlx::raw_sql(sqlx::AssertSqlSafe(format!("CREATE FUNCTION reject_gap() RETURNS trigger LANGUAGE plpgsql AS $$ BEGIN RAISE EXCEPTION 'gap commit rejected'; END $$;
            CREATE CONSTRAINT TRIGGER reject_gap AFTER INSERT ON {leaf} DEFERRABLE INITIALLY DEFERRED FOR EACH ROW WHEN (NEW.kind='observation_gap') EXECUTE FUNCTION reject_gap()"))).execute(&pool).await?;
        run.record(RunEvent::UsageConfirmed {
            model_turn_id: id.into(),
            attempt_id: id.into(),
            usage: ConfirmedUsage {
                input_tokens: Some(91),
                output_tokens: Some(8),
                ..Default::default()
            },
        });
        assert!(observation.flush().await.is_err());
        assert_eq!(observation.inner.store.max_sequence().await?, committed);
        sqlx::raw_sql(sqlx::AssertSqlSafe(format!(
            "DROP TRIGGER reject_gap ON {leaf}"
        )))
        .execute(&pool)
        .await?;
        run.record(flow_attempt_finished(id, id, "completed"));
        drop(run);
        assert!(observation.flush().await.is_err());
        assert!(observation.clear_history().await.is_err());
        // 回滚消耗的序号会让 replay 在并行事务压住 xmin 时先返回缺口前缀。
        let events = observation.inner.store.replay(committed).await?;
        let terminal = events
            .iter()
            .find(|event| event.kind == "target_attempt_finished")
            .expect("terminal after failed commit");
        assert_eq!(terminal.payload["usage"]["input_tokens"], 17);
        assert!(terminal.payload["usage"]["output_tokens"].is_null());
        observation.shutdown().await;
        db.cleanup().await?;
        Ok(())
    }

    #[tokio::test]
    #[ignore = "pg18"]
    async fn pg18_single_slot_orders_overflow_and_confirmation() -> anyhow::Result<()> {
        let (_template, db) = crate::test_db::pg18().await?;
        let pool = sqlx::PgPool::from_native(db.pool().primary().clone());
        let dir = tempfile::tempdir()?;
        let observation = InteractionObservation::new(
            None,
            Some(pool),
            dir.path().into(),
            crate::history_retention::HistoryRetention::new(1),
            false,
            crate::test_db::noop_generations(),
        )
        .await;
        let id = "single-slot";
        let run = test_run(&observation, id, facts(Vec::new()));
        observation.flush().await?;
        let writer = &observation.inner.writer;
        let mut permits: Vec<_> =
            std::iter::from_fn(|| writer.clone().try_reserve_owned().ok()).collect();
        run.record(flow_attempt_started(id, id));
        assert!(run.inner.gap.load(Ordering::Acquire));
        // 当前线程 runtime，无 await 的发送区间只有一个可用槽，不能拆成两次投递。
        drop(permits.pop().unwrap());
        assert_eq!(writer.capacity(), 1);
        run.record(early_confirmation(id));
        assert_eq!(writer.capacity(), 0);
        drop(permits);
        run.record(flow_attempt_finished(id, id, "completed"));
        drop(run);
        observation.flush().await?;
        let events = observation.inner.store.replay(0).await?;
        let mut ordered = events.iter();
        assert!(ordered.any(|e| e.payload["reason"] == "writer_overflow"));
        assert!(ordered.any(|e| e.payload["reason"] == "attempt_start_unavailable"));
        let terminal = ordered
            .find(|e| e.kind == "target_attempt_finished")
            .unwrap();
        assert_eq!(terminal.payload["usage"]["input_tokens"], 17);
        observation.shutdown().await;
        db.cleanup().await?;
        Ok(())
    }

    #[tokio::test]
    #[ignore = "pg18"]
    async fn pg18_overflow_before_confirmation_preserves_display_and_cleanup() -> anyhow::Result<()>
    {
        let (_template, db) = crate::test_db::pg18().await?;
        let pool = sqlx::PgPool::from_native(db.pool().primary().clone());
        let dir = tempfile::tempdir()?;
        let observation = InteractionObservation::new(
            None,
            Some(pool.clone()),
            dir.path().into(),
            crate::history_retention::HistoryRetention::new(1),
            false,
            crate::test_db::noop_generations(),
        )
        .await;
        for id in [
            "lost-turn",
            "lost-attempt",
            "lost-both",
            "lost-terminal",
            "missing-parent",
        ] {
            let run = test_run(&observation, id, facts(Vec::new()));
            if id == "lost-attempt" {
                run.record(flow_turn_started(id));
            }
            let permits: Vec<_> =
                std::iter::from_fn(|| observation.inner.writer.clone().try_reserve_owned().ok())
                    .collect();
            if !matches!(id, "lost-attempt" | "missing-parent") {
                run.record(flow_turn_started(id));
            }
            let send_attempt = matches!(id, "lost-turn" | "missing-parent");
            if !send_attempt {
                run.record(flow_attempt_started(id, id));
            }
            drop(permits);
            if send_attempt {
                run.record(flow_attempt_started(id, id));
            }
            assert_eq!(
                run.inner.gap.load(Ordering::Acquire),
                id != "missing-parent"
            );
            run.record_settled(early_confirmation(id)).await?;
            if id == "lost-turn" {
                observation.flush().await?;
            }
            if id != "lost-terminal" {
                let mut terminal = flow_attempt_finished(id, id, "completed");
                if let RunEvent::TargetAttemptFinished { usage, amounts, .. } = &mut terminal {
                    use crate::billing::{Amount, AttemptAmounts, BillingOutcome, CostBasis};
                    *amounts = Some(AttemptAmounts {
                        cost_basis: CostBasis::Usage,
                        cost: None,
                        billing: Some(BillingOutcome::Charged(Amount {
                            usd_nanos: 5,
                            custom_nanos: None,
                        })),
                    });
                    *usage = Some(ConfirmedUsage {
                        output_tokens: Some(3),
                        ..Default::default()
                    });
                }
                run.record_settled(terminal).await?;
            }
            run.finish(RunOutcome {
                client_output_committed: true,
                delivery: None,
                delivery_completed_at: None,
                status: "completed".into(),
                terminal_reason: None,
                generation_node_id: None,
                generation_root_id: None,
            });
            drop(run);
            observation.flush().await?;
            observation
                .sweep_history(writer::now(), retention_window(&observation))
                .await?;
            let gap: bool = sqlx::query_scalar(
                "SELECT observation_gap FROM interaction_observations WHERE root_run_id=$1",
            )
            .bind(id)
            .fetch_one(&pool)
            .await?;
            assert!(gap);
            let charged: i64 =
                sqlx::query_scalar("SELECT count(*) FROM billing_entries WHERE run_id=$1")
                    .bind(id)
                    .fetch_one(&pool)
                    .await?;
            assert_eq!(charged, i64::from(id != "lost-terminal"));
            let events = observation.inner.store.replay(0).await?;
            let mut events = events.iter().filter(|e| e.run_id.as_deref() == Some(id));
            assert!(
                events
                    .clone()
                    .any(|e| e.payload["reason"] == "attempt_start_unavailable")
            );
            let terminal = events.find(|e| e.kind == "target_attempt_finished");
            if id == "lost-terminal" {
                assert!(terminal.is_none());
            } else {
                let usage = &terminal.unwrap().payload["usage"];
                assert_eq!(usage["input_tokens"], 17);
                assert_eq!(usage["output_tokens"], 3);
            }
        }
        observation.shutdown().await;
        db.cleanup().await?;
        Ok(())
    }

    // 中断并发卸载的第二阶段，留下真实的 inhdetachpending 叶表。
    async fn pending_event_leaf(
        pool: &stravia_db::DbPool,
        day: chrono::NaiveDate,
    ) -> anyhow::Result<i64> {
        let child = format!("observation_events_p{}", day.format("%Y%m%d"));
        let sequence = sqlx::query_scalar("INSERT INTO observation_events(partition_day,occurred_at,kind) VALUES ($1,$1::date,'observation_gap') RETURNING sequence").bind(day).fetch_one(pool.primary()).await?;
        let mut reader = pool.primary().begin().await?;
        sqlx::query("SELECT 1 FROM observation_events LIMIT 1")
            .execute(&mut *reader)
            .await?;
        let mut ddl = pool.primary().acquire().await?;
        let pid: i32 = sqlx::query_scalar("SELECT pg_backend_pid()")
            .fetch_one(&mut *ddl)
            .await?;
        let detach = async {
            let error = sqlx::raw_sql(sqlx::AssertSqlSafe(format!(
                "ALTER TABLE observation_events DETACH PARTITION {child} CONCURRENTLY"
            )))
            .execute(&mut *ddl)
            .await
            .unwrap_err();
            assert_eq!(
                error.as_database_error().and_then(|e| e.code()).as_deref(),
                Some("57014")
            );
            Ok::<_, anyhow::Error>(())
        };
        let cancel = async {
            let maintainer = pool.partition_maintainer();
            while !maintainer
                .list_pending_detach_partitions("observation_events")
                .await?
                .contains(&child)
            {
                tokio::task::yield_now().await;
            }
            assert!(
                sqlx::query_scalar::<_, bool>("SELECT pg_cancel_backend($1)")
                    .bind(pid)
                    .fetch_one(pool.primary())
                    .await?
            );
            Ok::<_, anyhow::Error>(())
        };
        tokio::time::timeout(std::time::Duration::from_secs(15), async {
            tokio::try_join!(detach, cancel)
        })
        .await??;
        reader.commit().await?;
        Ok(sequence)
    }

    #[tokio::test]
    #[ignore = "pg18"]
    async fn pg18_usage_latch_protects_history_but_not_preparation_or_local_files()
    -> anyhow::Result<()> {
        use stravia_runtime_contract::replica_lease::{
            ReplicaLease, ReplicaLeaseRegistration, ReplicaRole,
        };
        let (_template, db) = crate::test_db::pg18().await?;
        let pool = sqlx::PgPool::from_native(db.pool().primary().clone());
        let dir = tempfile::tempdir()?;
        let observation = InteractionObservation::new(
            None,
            Some(pool.clone()),
            dir.path().into(),
            crate::history_retention::HistoryRetention::new(1),
            true,
            crate::test_db::noop_generations(),
        )
        .await;
        let run = test_run(&observation, "invalid", facts(Vec::new()));
        observation.flush().await?;
        let iid: String = sqlx::query_scalar(
            "SELECT interaction_id FROM inference_run_observations WHERE id='invalid'",
        )
        .fetch_one(&pool)
        .await?;
        let error = observation
            .inner
            .store
            .persist_run_event(
                &iid,
                "invalid",
                &early_confirmation("invalid"),
                writer::now(),
            )
            .await
            .unwrap_err();
        run.record(early_confirmation("invalid"));
        drop(run);
        assert!(observation.flush().await.is_err());
        let lease = db.pool().replica_lease(ReplicaLeaseRegistration::new(
            "writer",
            ReplicaRole::Gateway,
        ));
        lease.acquire().await?;
        let now = chrono::Utc::now();
        let future = now + chrono::TimeDelta::days(10);
        let attached = |day: chrono::NaiveDate| {
            sqlx::query_scalar::<_,bool>("SELECT EXISTS(SELECT FROM pg_inherits WHERE inhrelid=to_regclass($1) AND inhparent='interaction_observations'::regclass)").bind(format!("interaction_observations_p{}", day.format("%Y%m%d"))).fetch_one(&pool)
        };
        let previous = now.date_naive().pred_opt().unwrap();
        let seq = pending_event_leaf(db.pool(), previous).await?;
        assert!(!attached(future.date_naive()).await?);
        assert!(
            observation
                .maintain_partitions(db.pool(), &lease, future, std::num::NonZeroU32::MIN)
                .await
                .is_err()
        );
        assert!(attached(future.date_naive()).await?);
        assert!(attached(now.date_naive()).await?);
        assert_eq!(
            db.pool()
                .partition_maintainer()
                .list_pending_detach_partitions("observation_events")
                .await?,
            [format!("observation_events_p{}", previous.format("%Y%m%d"))]
        );
        let intact: bool = sqlx::query_scalar("SELECT EXISTS(SELECT FROM observation_event_keys WHERE sequence=$1) AND NOT EXISTS(SELECT FROM history_retention_watermarks WHERE name='observation_events.sequence' AND position >= $1)").bind(seq).fetch_one(&pool).await?;
        assert!(intact);
        lease.release().await?;
        let engine = &observation.inner.flight_recorder;
        let bucket = dir.path().join("observation-debug/rolling/bucket-1.dat");
        std::fs::write(&bucket, [])?;
        crate::flight_recorder::PlatformOpHandle::start(
            engine.clone(),
            "oauth_refresh",
            None,
            None,
            1,
        )
        .finish_error("failed", "test", Some(400), false)
        .await;
        assert_eq!(engine.list_platform_errors(None, None, None, None).len(), 1);
        assert!(
            observation
                .sweep_history(future.timestamp_millis(), retention_window(&observation))
                .await
                .is_err()
        );
        assert!(!bucket.exists());
        let retained: bool =
            sqlx::query_scalar("SELECT EXISTS(SELECT FROM interaction_observations WHERE id=$1)")
                .bind(&iid)
                .fetch_one(&pool)
                .await?;
        assert!(retained);
        assert!(
            engine
                .list_platform_errors(None, None, None, None)
                .is_empty()
        );
        assert_eq!(
            writer::redacted_persist_cause(&error),
            "invariant:usage_confirmation_missing_attempt_and_terminal"
        );
        observation.shutdown().await;
        db.cleanup().await?;
        Ok(())
    }

    #[tokio::test]
    async fn lost_model_turn_start_becomes_gap_without_orphan_attempt() -> anyhow::Result<()> {
        let directory = tempfile::tempdir()?;
        let pool = crate::test_db::migrated_sqlite_pool().await?;
        let observation = test_observation(&pool, directory.path(), false).await;
        let run = test_run(&observation, "missing-turn", facts(Vec::new()));
        while observation.inner.writer.capacity() > 0 {
            let (done, _) = oneshot::channel();
            assert!(
                observation
                    .inner
                    .writer
                    .try_send(WriterCommand::Barrier(done))
                    .is_ok()
            );
        }
        run.record(RunEvent::ModelTurnStarted {
            retention_detached: false,
            model_turn_id: "lost-turn".into(),
            route_id: "route".into(),
            route_purpose: None,
            model_display_name: None,
            estimated_input_tokens: None,
        });
        observation.flush().await?;
        run.record(RunEvent::TargetAttemptStarted {
            model_turn_id: "lost-turn".into(),
            attempt_id: "orphan-attempt".into(),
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
            upstream_url: "http://upstream.invalid".into(),
            cost_basis: None,
        });
        run.record(RunEvent::TargetAttemptFinished {
            model_turn_id: "lost-turn".into(),
            attempt_id: "orphan-attempt".into(),
            status: "completed".into(),
            status_code: Some(200),
            error_code: None,
            error: None,
            duration_ms: 1,
            first_token_ms: None,
            usage: Some(ConfirmedUsage {
                input_tokens: Some(17),
                output_tokens: Some(3),
                ..Default::default()
            }),
            amounts: None,
        });
        let guard = run.publication_guard().expect("live publication");
        run.observe_client_completion(&[], &[], writer::now(), false);
        run.finish(RunOutcome {
            client_output_committed: true,
            delivery: None,
            delivery_completed_at: None,
            status: "completed".into(),
            terminal_reason: None,
            generation_node_id: Some("history-node".into()),
            generation_root_id: Some("history-root".into()),
        });
        observation.flush().await?;
        let state: (String, Option<String>) = sqlx::query_as(
            "SELECT status,generation_node_id FROM inference_run_observations WHERE id='missing-turn'",
        ).fetch_one(&pool).await?;
        assert_eq!(state, ("completed".into(), Some("history-node".into())));
        let attempts: i64 = sqlx::query_scalar(
            "SELECT COUNT(*) FROM target_attempt_observations WHERE run_id='missing-turn'",
        )
        .fetch_one(&pool)
        .await?;
        assert_eq!(attempts, 0);
        let gaps = observation.inner.store.replay(0).await?;
        assert!(gaps.iter().any(|event| {
            event.kind == "observation_gap"
                && event.payload["reason"] == "model_turn_start_unavailable"
        }));
        assert!(gaps.iter().any(|event| {
            event.kind == "target_attempt_finished"
                && event.payload["usage"]["input_tokens"] == 17
                && event.payload["usage"]["output_tokens"] == 3
        }));
        drop(run);
        drop(guard);
        observation.flush().await?;
        Ok(())
    }

    #[tokio::test]
    async fn backlogged_lifecycle_events_keep_capture_times_across_batches_and_deferred_commands()
    -> anyhow::Result<()> {
        let directory = tempfile::tempdir()?;
        let pool = crate::test_db::migrated_sqlite_pool().await?;
        let observation = test_observation(&pool, directory.path(), false).await;
        let blocker = test_run(&observation, "backlog-blocker", facts(Vec::new()));
        let run = test_run(&observation, "backlog-lifecycle", facts(Vec::new()));
        observation.flush().await?;

        // 单独持有唯一连接：写者会阻塞在 blocker 的持久化上，后续目标事件只能在
        // 释放后出队。若时间在出队时采样，必然晚于这里记录的交付时刻。
        let lock = pool.acquire().await?;
        blocker.record(RunEvent::ModelTurnStarted {
            retention_detached: false,
            model_turn_id: "blocker-turn".into(),
            route_id: "route".into(),
            route_purpose: None,
            model_display_name: None,
            estimated_input_tokens: None,
        });
        run.record(RunEvent::ModelTurnStarted {
            retention_detached: false,
            model_turn_id: "turn".into(),
            route_id: "route".into(),
            route_purpose: None,
            model_display_name: None,
            estimated_input_tokens: None,
        });
        tokio::time::sleep(Duration::from_millis(10)).await;
        // 非 Event 命令夹在批处理边界之间，强制走 deferred 路径。
        run.record(RunEvent::ClientToolResult {
            tool_id: "deferred-tool".into(),
            content: serde_json::json!("done"),
            is_error: false,
        });
        tokio::time::sleep(Duration::from_millis(10)).await;
        run.record(RunEvent::TargetAttemptStarted {
            model_turn_id: "turn".into(),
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
            upstream_url: "http://upstream.invalid".into(),
            cost_basis: None,
        });
        run.record(RunEvent::TargetAttemptFinished {
            model_turn_id: "turn".into(),
            attempt_id: "attempt".into(),
            status: "completed".into(),
            status_code: Some(200),
            error_code: None,
            error: None,
            duration_ms: 1,
            first_token_ms: None,
            usage: None,
            amounts: None,
        });
        run.record(RunEvent::DeliveryFinished {
            status: "delivered".into(),
            reason: None,
        });
        let delivered_at = writer::now();
        while writer::now() <= delivered_at {
            tokio::time::sleep(Duration::from_millis(1)).await;
        }
        drop(lock);

        run.observe_client_completion(&[], &[], delivered_at, false);
        run.finish(RunOutcome {
            client_output_committed: true,
            delivery: None,
            delivery_completed_at: Some(delivered_at),
            status: "completed".into(),
            terminal_reason: None,
            generation_node_id: None,
            generation_root_id: None,
        });
        observation.flush().await?;

        let events: Vec<(String, i64)> = sqlx::query_as(
            "SELECT kind,occurred_at FROM observation_events WHERE run_id='backlog-lifecycle' AND kind IN ('model_turn_started','client_tool_result','target_attempt_finished') ORDER BY sequence",
        ).fetch_all(&pool).await?;
        for (kind, occurred_at) in &events {
            assert!(
                *occurred_at <= delivered_at,
                "{kind} sampled {occurred_at} after client delivery {delivered_at}"
            );
        }
        let at = |kind: &str| -> i64 {
            events
                .iter()
                .find(|(event_kind, _)| event_kind.as_str() == kind)
                .map(|(_, occurred_at)| *occurred_at)
                .unwrap_or_else(|| panic!("missing {kind} event"))
        };
        let turn_at = at("model_turn_started");
        let tool_at = at("client_tool_result");
        // 首个 attempt 的开始并入 Turn 开始行，它自己的来源时刻随行携带。
        let replayed_events = replayed(&observation).await?;
        let attempt_at = only_event(
            &replayed_events,
            Some("backlog-lifecycle"),
            "model_turn_started",
        )
        .payload["attempt_at"]
            .as_i64()
            .expect("merged attempt start time");
        assert!(attempt_at <= delivered_at);
        assert!(
            tool_at - turn_at >= 5,
            "batched and deferred commands must keep their own source times: turn={turn_at} tool={tool_at}"
        );
        assert!(
            attempt_at - tool_at >= 5,
            "batched commands must keep their own source times: tool={tool_at} attempt={attempt_at}"
        );

        let started: (i64, i64) = sqlx::query_as(
            "SELECT m.started_at,a.started_at FROM model_turn_observations m JOIN target_attempt_observations a ON a.model_turn_id=m.id WHERE m.id='turn' AND a.id='attempt'",
        ).fetch_one(&pool).await?;
        assert_eq!(started, (turn_at, attempt_at));

        let events = replayed(&observation).await?;
        let finish_payload =
            &only_event(&events, Some("backlog-lifecycle"), "run_finished").payload;
        assert_eq!(
            finish_payload["delivery"]["status"].as_str(),
            Some("delivered")
        );
        let delivered_completed_at = finish_payload["delivery"]["completed_at"]
            .as_i64()
            .expect("delivery completion time");
        assert!(
            delivered_completed_at <= delivered_at,
            "DeliveryFinished was resampled at writer dequeue: {delivered_completed_at} > {delivered_at}"
        );
        drop(run);
        drop(blocker);
        observation.shutdown().await;
        pool.close().await;
        Ok(())
    }

    #[tokio::test]
    async fn backlogged_text_and_deferred_tool_result_keep_first_receive_times()
    -> anyhow::Result<()> {
        let directory = tempfile::tempdir()?;
        let pool = crate::test_db::migrated_sqlite_pool().await?;
        let observation = test_observation(&pool, directory.path(), false).await;
        let blocker = test_run(&observation, "backlog-text-blocker", facts(Vec::new()));
        let run = test_run(&observation, "backlog-text", facts(Vec::new()));
        observation.flush().await?;

        let lock = pool.acquire().await?;
        blocker.record(RunEvent::ModelTurnStarted {
            retention_detached: false,
            model_turn_id: "blocker-turn".into(),
            route_id: "route".into(),
            route_purpose: None,
            model_display_name: None,
            estimated_input_tokens: None,
        });
        run.record_visible_delta(0, (false, 0), "hello");
        tokio::time::sleep(Duration::from_millis(10)).await;
        run.record_visible_delta(0, (false, 0), " world");
        run.record(RunEvent::ClientToolResult {
            tool_id: "text-tool".into(),
            content: serde_json::json!("done"),
            is_error: false,
        });
        tokio::time::sleep(Duration::from_millis(10)).await;
        run.record(RunEvent::ClientVisibleContent {
            text: "hello world".into(),
            parts: vec![serde_json::json!({"type":"text","text":"hello world"})],
            block_id: canonical_item_block_id("backlog-text", 0),
            item: serde_json::json!({"id":"message","role":"assistant","content":"hello world"}),
            complete: true,
        });
        let delivered_at = writer::now();
        while writer::now() <= delivered_at {
            tokio::time::sleep(Duration::from_millis(1)).await;
        }
        drop(lock);
        observation.flush().await?;

        let events = replayed(&observation).await?;
        let first_received_at = events_of(&events, Some("backlog-text"), "client_visible_content")
            .last()
            .expect("visible text event")
            .payload["first_received_at"]
            .as_i64()
            .expect("first received time");
        assert!(
            first_received_at <= delivered_at,
            "first text receive was sampled at writer dequeue: {first_received_at} > {delivered_at}"
        );
        let tool_at: i64 = sqlx::query_scalar(
            "SELECT occurred_at FROM observation_events WHERE run_id='backlog-text' AND kind='client_tool_result'",
        ).fetch_one(&pool).await?;
        assert!(
            tool_at <= delivered_at,
            "deferred client tool result was sampled at writer dequeue: {tool_at} > {delivered_at}"
        );
        assert!(
            tool_at - first_received_at >= 5,
            "merged text must retain its first receive time: text={first_received_at} tool={tool_at}"
        );
        drop(run);
        drop(blocker);
        observation.shutdown().await;
        pool.close().await;
        Ok(())
    }

    #[tokio::test]
    async fn receipt_and_finish_survive_full_queue_before_publication_guard_drops()
    -> anyhow::Result<()> {
        let directory = tempfile::tempdir()?;
        let pool = crate::test_db::migrated_sqlite_pool().await?;
        let observation = test_observation(&pool, directory.path(), false).await;
        let run = test_run(&observation, "full-queue-receipt", facts(Vec::new()));
        // 当前线程在下一次 await 前不消费队列，固定 FIFO 饱和而不依赖时钟。
        for _ in 0..writer::QUEUE_CAPACITY {
            let (done, _receiver) = oneshot::channel();
            if observation
                .inner
                .writer
                .try_send(WriterCommand::Barrier(done))
                .is_err()
            {
                break;
            }
        }
        assert_eq!(observation.inner.writer.capacity(), 0);
        let guard = run
            .publication_guard()
            .expect("publication keeps observer alive");
        run.record(RunEvent::ClientOutputCommitted);
        run.observe_client_completion(&[], &[], writer::now(), false);
        run.finish(RunOutcome {
            client_output_committed: false,
            delivery: None,
            delivery_completed_at: None,
            status: "completed".into(),
            terminal_reason: None,
            generation_node_id: Some("queue-history-node".into()),
            generation_root_id: Some("queue-history-root".into()),
        });
        let rejected_projection = test_run(&observation, "no-receipt-slot", facts(Vec::new()));
        drop(rejected_projection);
        drop(run);
        observation.flush().await?;
        let row: (String, Option<i64>, Option<String>, bool) = sqlx::query_as(
            "SELECT status,finished_at,generation_node_id,client_output_committed FROM inference_run_observations WHERE id='full-queue-receipt'",
        ).fetch_one(&pool).await?;
        assert_eq!(row.0, "completed");
        assert!(row.1.is_some());
        assert_eq!(row.2.as_deref(), Some("queue-history-node"));
        assert!(row.3);
        drop(guard);
        observation.flush().await?;
        let finalized: (String, Option<i64>, Option<String>, bool) = sqlx::query_as(
            "SELECT status,finished_at,generation_node_id,client_output_committed FROM inference_run_observations WHERE id='full-queue-receipt'",
        ).fetch_one(&pool).await?;
        assert_eq!(finalized, row);
        let missing: i64 = sqlx::query_scalar(
            "SELECT COUNT(*) FROM inference_run_observations WHERE id='no-receipt-slot'",
        )
        .fetch_one(&pool)
        .await?;
        assert_eq!(missing, 0);
        Ok(())
    }

    #[tokio::test]
    async fn rebinding_splits_tool_and_generation_continuations() -> anyhow::Result<()> {
        use stravia_runtime_contract::protocol::ir::{AiItem, ToolCall};

        let directory = tempfile::tempdir()?;
        let pool = crate::test_db::migrated_sqlite_pool().await?;
        let observation = test_observation(&pool, directory.path(), false).await;
        for (index, (before, after)) in [
            (Some("a"), Some("b")),
            (None, Some("b")),
            (Some("a"), None),
            (Some("a"), Some("a")),
        ]
        .into_iter()
        .enumerate()
        {
            let source_id = format!("source-{index}");
            let child_id = format!("child-{index}");
            let node = format!("node-{index}");
            let tool = format!("call-{index}");
            let mut initial = facts(Vec::new());
            initial.generation_root_id = Some(node.clone());
            let source = test_project_run(&observation, &source_id, before, initial);
            source.record(RunEvent::ClientToolHandoff {
                tool_id: tool.clone(),
                name: "probe".into(),
                input: None,
            });
            let call = AiItem::function_call(ToolCall {
                id: tool.as_str().into(),
                name: "probe".into(),
                arguments: "{}".into(),
                format: Default::default(),
            });
            let delivered = writer::now();
            source.observe_client_completion(&[], std::slice::from_ref(&call), delivered, true);
            source.finish(RunOutcome {
                client_output_committed: true,
                delivery: None,
                delivery_completed_at: Some(delivered),
                status: "waiting_client".into(),
                terminal_reason: None,
                generation_node_id: Some(node.clone()),
                generation_root_id: Some(node.clone()),
            });
            observation.flush().await?;
            let items = vec![
                call,
                AiItem::function_call_output(tool, serde_json::json!("new result")),
            ];
            let mut continuation = facts(items.clone());
            continuation.has_new_user = false;
            continuation.has_matching_pending_tool_result = true;
            continuation.generation_parent_id = Some(node.clone());
            continuation.generation_root_id = Some(node.clone());
            let child = test_project_run(&observation, &child_id, after, continuation);
            child.capture_client_tool_results(&items);
            child.publish_user_input();
            child.finish(RunOutcome {
                client_output_committed: true,
                delivery: None,
                delivery_completed_at: None,
                status: "completed".into(),
                terminal_reason: None,
                generation_node_id: None,
                generation_root_id: Some(node.clone()),
            });
            observation.flush().await?;

            let row = sqlx::query(
                "SELECT i.project_id,i.parent_interaction_id,i.root_id,i.generation_root_id,
                        r.parent_run_id,r.generation_parent_id,
                        r.interaction_id=s.interaction_id AS reused,s.status AS source_status
                 FROM inference_run_observations r JOIN interaction_observations i ON i.id=r.interaction_id
                 JOIN inference_run_observations s ON s.id=? WHERE r.id=?
                 AND EXISTS (SELECT 1 FROM observation_events e WHERE e.run_id=r.id
                             AND e.interaction_id=i.id AND e.kind='client_tool_result')",
            )
            .bind(&source_id)
            .bind(&child_id)
            .fetch_one(&pool)
            .await?;
            use sqlx::Row;
            assert_eq!(row.get::<Option<&str>, _>("project_id"), after);
            assert_eq!(row.get::<&str, _>("generation_parent_id"), node);
            assert_eq!(row.get::<&str, _>("generation_root_id"), node);
            assert_eq!(row.get::<bool, _>("reused"), before == after);
            let events = replayed(&observation).await?;
            let admitted = only_event(&events, Some(&child_id), "run_admitted");
            let source = &admitted.payload["diagnostic_source_run_id"];
            if before != after {
                assert_ne!(row.get::<&str, _>("root_id"), node);
                assert_eq!(row.get::<&str, _>("source_status"), "waiting_client");
                assert!(source.is_null());
                for link in ["parent_interaction_id", "parent_run_id"] {
                    assert_eq!(row.get::<Option<&str>, _>(link), None);
                }
            } else {
                assert_eq!(row.get::<&str, _>("parent_run_id"), source_id);
                assert_eq!(source, &source_id);
            }
        }
        observation.shutdown().await;
        pool.close().await;
        Ok(())
    }

    #[tokio::test]
    async fn tool_result_flushes_only_the_matching_pending_handoff() -> anyhow::Result<()> {
        use stravia_runtime_contract::protocol::ir::{AiItem, ToolCall};
        let directory = tempfile::tempdir()?;
        let pool = crate::test_db::migrated_sqlite_pool().await?;
        let observation = test_observation(&pool, directory.path(), false).await;
        let at = writer::now();
        let handoff = |id: &str| {
            let run = test_run(&observation, id, facts(Vec::new()));
            let call = AiItem::function_call(ToolCall {
                id: id.into(),
                name: "probe".into(),
                arguments: "{}".into(),
                format: Default::default(),
            });
            run.observe_client_completion(&[], &[call], at, true);
            run
        };
        let a = handoff("handoff-a");
        let b = handoff("handoff-b");
        let child = test_run(
            &observation,
            "reply-a",
            facts(vec![AiItem::function_call_output(
                "handoff-a",
                serde_json::json!("result"),
            )]),
        );
        for source in [&a, &b] {
            source.finish(RunOutcome {
                client_output_committed: true,
                delivery: None,
                delivery_completed_at: Some(at),
                status: "waiting_client".into(),
                terminal_reason: None,
                generation_node_id: None,
                generation_root_id: None,
            });
        }
        let events = replayed(&observation).await?;
        let parent: Option<String> =
            sqlx::query_scalar("SELECT parent_run_id FROM inference_run_observations WHERE id=?")
                .bind(child.run_id())
                .fetch_one(&pool)
                .await?;
        assert_eq!(parent.as_deref(), Some(a.run_id()));
        assert!(events_of(&events, Some(b.run_id()), "run_state_changed").is_empty());
        let delivered: Option<i64> = sqlx::query_scalar(
            "SELECT delivery_completed_at FROM inference_run_observations WHERE id=?",
        )
        .bind(b.run_id())
        .fetch_one(&pool)
        .await?;
        assert_eq!(delivered, Some(at));
        drop(child);
        observation.shutdown().await;
        pool.close().await;
        Ok(())
    }

    #[tokio::test]
    async fn delivered_tool_result_resumes_before_source_generation_commit() -> anyhow::Result<()> {
        use stravia_runtime_contract::protocol::ir::{AiItem, ToolCall};

        let directory = tempfile::tempdir()?;
        let pool = crate::test_db::migrated_sqlite_pool().await?;
        let observation = test_observation(&pool, directory.path(), false).await;
        let source = test_run(&observation, "early-tool-source", facts(Vec::new()));
        source.record(RunEvent::ClientToolHandoff {
            tool_id: "early-call".into(),
            name: "probe".into(),
            input: None,
        });
        let call = AiItem::function_call(ToolCall {
            id: "early-call".into(),
            name: "probe".into(),
            arguments: "{}".into(),
            format: Default::default(),
        });
        let delivered_at = writer::now();
        source.observe_client_completion(&[], std::slice::from_ref(&call), delivered_at, true);
        observation.flush().await?;

        let items = vec![
            call,
            AiItem::function_call_output("early-call", serde_json::json!("result")),
        ];
        let child = test_run(&observation, "early-tool-child", facts(items.clone()));
        child.capture_client_tool_results(&items);
        child.publish_user_input();
        child.finish(RunOutcome {
            client_output_committed: true,
            delivery: None,
            delivery_completed_at: None,
            status: "completed".into(),
            terminal_reason: None,
            generation_node_id: None,
            generation_root_id: None,
        });
        // 客户端已经回传；源 Run 的 Generation 提交和终态可以稍后才完成。
        source.finish(RunOutcome {
            client_output_committed: true,
            delivery: None,
            delivery_completed_at: Some(delivered_at),
            status: "waiting_client".into(),
            terminal_reason: None,
            generation_node_id: None,
            generation_root_id: None,
        });
        observation.flush().await?;

        let forest = observation.query_forest(Default::default()).await?;
        let interactions: Vec<_> = forest
            .roots
            .iter()
            .flat_map(|root| &root.interactions)
            .collect();
        assert_eq!(interactions.len(), 1, "delivered handoff must not split");
        let detail = observation
            .get_interaction(&interactions[0].id, Default::default())
            .await?
            .expect("interaction");
        let source_run = detail
            .runs
            .iter()
            .find(|run| run.id == source.run_id())
            .unwrap();
        let child_run = detail
            .runs
            .iter()
            .find(|run| run.id == child.run_id())
            .unwrap();
        assert_eq!(child_run.parent_run_id.as_deref(), Some(source.run_id()));
        assert_eq!(source_run.status, "superseded");
        assert_eq!(detail.interaction.status, "completed");
        let events = replayed(&observation).await?;
        assert_eq!(
            only_event(&events, Some(source.run_id()), "run_finished").payload["status"],
            "superseded"
        );
        observation.shutdown().await;
        pool.close().await;
        Ok(())
    }

    #[tokio::test]
    async fn received_input_replay_deduplicates_results_without_erasing_forks() -> anyhow::Result<()>
    {
        use stravia_runtime_contract::protocol::ir::{AiItem, MessageContent, Role, ToolCall};

        let directory = tempfile::tempdir()?;
        let pool = crate::test_db::migrated_sqlite_pool().await?;
        let observation = test_observation(&pool, directory.path(), false).await;
        let user = |text: &str| AiItem {
            role: Role::User,
            content: MessageContent::Text(std::sync::Arc::new(text.into())),
            tool_calls: None,
            tool_call_id: None,
            meta: None,
        };
        let question = user("run the probe");
        let call = AiItem::function_call(ToolCall {
            id: "history-call".into(),
            name: "probe".into(),
            arguments: "{}".into(),
            format: Default::default(),
        });
        let delivered_at = writer::now();
        let finish = |run: &RunObserver, status: &str| {
            run.finish(RunOutcome {
                client_output_committed: true,
                delivery: None,
                delivery_completed_at: Some(writer::now()),
                status: status.into(),
                terminal_reason: None,
                generation_node_id: Some(format!("node-{}", run.run_id())),
                generation_root_id: Some("node-history-source".into()),
            });
        };
        let source = test_run(
            &observation,
            "history-source",
            facts(vec![question.clone()]),
        );
        source.record(RunEvent::ClientToolHandoff {
            tool_id: "history-call".into(),
            name: "probe".into(),
            input: None,
        });
        source.observe_client_completion(
            std::slice::from_ref(&question),
            std::slice::from_ref(&call),
            delivered_at,
            true,
        );
        finish(&source, "waiting_client");
        observation.flush().await?;

        let original = vec![
            question,
            call,
            AiItem::function_call_output("history-call", serde_json::json!("first result")),
        ];
        let continuation_facts = |items: Vec<AiItem>, new_user| {
            let mut admission = facts(items);
            admission.has_new_user = new_user;
            admission.has_matching_pending_tool_result = true;
            admission.generation_parent_id = Some("node-history-source".into());
            admission.generation_root_id = Some("node-history-source".into());
            admission
        };
        let first = test_run(
            &observation,
            "history-received",
            continuation_facts(original.clone(), false),
        );
        first.capture_client_tool_results(&original);
        first.publish_user_input();
        first.observe_client_completion(
            &original,
            &[AiItem::output_text(
                "the client does not replay this answer",
            )],
            writer::now(),
            false,
        );
        finish(&first, "completed");
        observation.flush().await?;

        let mut replay = original.clone();
        replay.push(user("continue the work"));
        let mut ingress = observation.observe_ingress(IngressStart {
            id: "history-replay".into(),
            method: "POST".into(),
            path: "/v1/responses".into(),
            protocol: "responses".into(),
        });
        // 固定跨过 rapid continuation 窗口，不靠 sleep 决定分组结果。
        ingress.received_at = delivered_at + 5_000;
        let replay_run = ingress.admit(
            RunStart {
                id: "history-replay".into(),
                principal: "owner".into(),
                api_key_id: None,
                api_key_name: None,
                route_id: "route".into(),
                model_display_name: None,
                ingress_protocol: "responses".into(),
            },
            continuation_facts(replay.clone(), true),
        );
        replay_run.capture_client_tool_results(&replay);
        replay_run.publish_user_input();
        finish(&replay_run, "completed");
        observation.flush().await?;

        let events = replayed(&observation).await?;
        assert_eq!(
            only_event(&events, Some(replay_run.run_id()), "run_admitted").payload["grouping_reason"],
            "new_user"
        );
        let replay_results: i64 = sqlx::query_scalar(
            "SELECT COUNT(*) FROM observation_events WHERE run_id=? AND kind='client_tool_result'",
        )
        .bind(replay_run.run_id())
        .fetch_one(&pool)
        .await?;
        assert_eq!(replay_results, 0, "history is not another tool receipt");

        let mut changed_result = original.clone();
        changed_result[2] =
            AiItem::function_call_output("history-call", serde_json::json!("branch result"));
        let mut changed_user = original.clone();
        changed_user[0] = user("a different branch");
        for (id, input, expected) in [
            ("history-sibling", original, "first result"),
            ("history-different-result", changed_result, "branch result"),
            ("history-different-user", changed_user, "first result"),
        ] {
            let branch = test_run(&observation, id, continuation_facts(input.clone(), false));
            branch.capture_client_tool_results(&input);
            branch.publish_user_input();
            finish(&branch, "completed");
            observation.flush().await?;
            let events = replayed(&observation).await?;
            let result = only_event(&events, Some(branch.run_id()), "client_tool_result");
            assert_eq!(result.payload["results"][0]["content"], expected);
        }
        let results: i64 = sqlx::query_scalar(
            "SELECT COUNT(*) FROM observation_event_contents tr JOIN observation_events e ON e.sequence=tr.sequence WHERE e.kind='client_tool_result' AND tr.tool_id='history-call'",
        )
        .fetch_one(&pool)
        .await?;
        assert_eq!(results, 4, "each independent branch keeps its own receipt");
        observation.shutdown().await;
        pool.close().await;
        Ok(())
    }

    #[tokio::test]
    async fn fixed_publish_deadline_coalesces_revisions_without_stale_scope_snapshot()
    -> anyhow::Result<()> {
        use futures::{FutureExt, StreamExt};

        let directory = tempfile::tempdir()?;
        let pool = crate::test_db::migrated_sqlite_pool().await?;
        let observation = test_observation(&pool, directory.path(), false).await;
        let run = test_run(&observation, "publish-budget", facts(Vec::new()));
        observation.flush().await?;
        let interaction: String = sqlx::query_scalar(
            "SELECT interaction_id FROM inference_run_observations WHERE id='publish-budget'",
        )
        .fetch_one(&pool)
        .await?;
        let mut selected = observation.subscribe_live(interaction.clone());
        assert!(matches!(
            selected.next().await,
            Some(ObservationUpdate::LiveSnapshot { blocks }) if blocks.is_empty()
        ));
        let delta = |text: &str| RunEvent::ClientVisibleContentDelta {
            item_ordinal: 0,
            part_index: (false, 0),
            text: text.into(),
        };
        run.record(delta("seed "));
        observation.flush().await?;
        assert!(matches!(
            selected.next().await,
            Some(ObservationUpdate::LiveContent(block)) if block.text == "seed "
        ));

        // Admission/database work finishes before controlling the publication clock.
        // 停掉无关后台定时器与 flight recorder 文件刷盘，避免暂停时钟下等待后台 OS 线程触发 Tokio auto-advance。
        if let Some(task) = observation.inner.metrics_upkeep.lock().take() {
            task.abort();
        }
        if let Some(task) = observation.inner.rolling_sweeper.lock().take() {
            task.abort();
        }
        observation.inner.active_traces.lock().clear();
        // Align to a fresh 100ms publication boundary: auto-advance jumps directly to
        // `next_live_publish`, where the writer emits "seed align " and arms `now + 100ms`.
        tokio::time::pause();
        run.record(delta("align "));
        observation.flush().await?;
        assert!(matches!(
            selected.next().await,
            Some(ObservationUpdate::LiveContent(block)) if block.text == "seed align "
        ));
        let started = tokio::time::Instant::now();
        run.record(delta("middle "));
        observation.flush().await?;
        assert!(selected.next().now_or_never().is_none());
        tokio::time::advance(Duration::from_millis(40)).await;
        run.record(delta("newest "));
        observation.flush().await?;
        let mut switched = observation.subscribe_live(interaction);
        assert!(matches!(
            switched.next().await,
            Some(ObservationUpdate::LiveSnapshot { blocks })
                if blocks[0].text == "seed align middle newest "
        ));
        assert!(selected.next().now_or_never().is_none());
        tokio::time::advance(Duration::from_millis(59)).await;
        observation.flush().await?;
        assert!(selected.next().now_or_never().is_none());
        tokio::time::advance(Duration::from_millis(1)).await;
        observation.flush().await?;
        assert!(matches!(
            selected.next().now_or_never(),
            Some(Some(ObservationUpdate::LiveContent(block)))
                if block.text == "seed align middle newest "
        ));
        let wait = started.elapsed();
        assert_eq!(wait, Duration::from_millis(100));
        println!("backend_publish_wait_ms={}", wait.as_millis());
        tokio::time::resume();
        drop(run);
        observation.shutdown().await;
        Ok(())
    }

    #[tokio::test]
    async fn final_observer_closes_missing_activity_without_stopping_live_background()
    -> anyhow::Result<()> {
        let directory = tempfile::tempdir()?;
        let pool = crate::test_db::migrated_sqlite_pool().await?;
        let observation = test_observation(&pool, directory.path(), true).await;
        let run = test_run(&observation, "missing-finish", facts(Vec::new()));
        run.record(RunEvent::ModelTurnStarted {
            retention_detached: false,
            model_turn_id: "turn".into(),
            route_id: "route".into(),
            route_purpose: None,
            model_display_name: None,
            estimated_input_tokens: None,
        });
        run.record(RunEvent::TargetAttemptStarted {
            model_turn_id: "turn".into(),
            attempt_id: "attempt".into(),
            target_id: "target".into(),
            backend_kind: crate::types::BackendKind::Provider,
            provider_id: Some("provider".into()),
            provider_name: Some("Provider".into()),
            worker_id: None,
            worker_name: None,
            engine_id: None,
            route_purpose: None,
            upstream_model: "model".into(),
            protocol: "responses".into(),
            upstream_url: "http://localhost".into(),
            cost_basis: None,
        });
        run.record(RunEvent::PlatformToolStarted {
            model_turn_id: "turn".into(),
            tool_id: "background".into(),
            name: "tool".into(),
            input: None,
        });
        run.record(RunEvent::UsageConfirmed {
            model_turn_id: "turn".into(),
            attempt_id: "attempt".into(),
            usage: ConfirmedUsage {
                input_tokens: Some(7),
                cache_read_tokens: Some(0),
                ..Default::default()
            },
        });
        observation.flush().await?;
        let early_usage: Option<i64> = sqlx::query_scalar(
            "SELECT input_tokens FROM target_attempt_observations WHERE id='attempt'",
        )
        .fetch_one(&pool)
        .await?;
        assert_eq!(early_usage, Some(7));
        let interaction_id: String = sqlx::query_scalar(
            "SELECT interaction_id FROM inference_run_observations WHERE id='missing-finish'",
        )
        .fetch_one(&pool)
        .await?;
        let early_detail = observation
            .get_interaction(&interaction_id, ForestQuery::default())
            .await?
            .expect("active interaction");
        let early_run = early_detail
            .runs
            .iter()
            .find(|run| run.id == "missing-finish")
            .expect("active run");
        assert_eq!(early_run.usage.input_tokens, Some(7));
        let early_usage_rows: i64 = sqlx::query_scalar(
            "SELECT COUNT(*) FROM observation_events WHERE kind='usage_confirmed'",
        )
        .fetch_one(&pool)
        .await?;
        assert_eq!(early_usage_rows, 0);
        let background = run.clone();
        run.finish(RunOutcome {
            client_output_committed: false,
            delivery: None,
            status: "completed".into(),
            terminal_reason: None,
            generation_node_id: None,
            generation_root_id: None,
            delivery_completed_at: Some(writer::now()),
        });
        drop(run);
        observation.flush().await?;
        let active: (String, i64) = sqlx::query_as("SELECT i.status,r.background_active FROM inference_run_observations r JOIN interaction_observations i ON i.id=r.interaction_id WHERE r.id='missing-finish'").fetch_one(&pool).await?;
        assert_eq!(
            active,
            ("running".into(), 2),
            "delivery cannot end live background work"
        );
        background.record(RunEvent::PlatformToolFinished {
            model_turn_id: "turn".into(),
            tool_id: "background".into(),
            status: "completed".into(),
            duration_ms: 1,
            content: None,
            diagnostics: None,
        });
        drop(background);
        observation.flush().await?;
        let final_state: (String, String, i64, bool, String, String, Option<i64>) = sqlx::query_as("SELECT i.status,r.status,r.background_active,i.observation_gap,m.status,a.status,a.input_tokens FROM inference_run_observations r JOIN interaction_observations i ON i.id=r.interaction_id JOIN model_turn_observations m ON m.run_id=r.id JOIN target_attempt_observations a ON a.run_id=r.id WHERE r.id='missing-finish'").fetch_one(&pool).await?;
        assert_eq!(
            final_state,
            (
                "completed".into(),
                "completed".into(),
                0,
                true,
                "interrupted".into(),
                "interrupted".into(),
                Some(7)
            )
        );
        let standalone_usage: i64 = sqlx::query_scalar(
            "SELECT COUNT(*) FROM observation_events WHERE kind='usage_confirmed'",
        )
        .fetch_one(&pool)
        .await?;
        assert_eq!(standalone_usage, 0);
        let events = replayed(&observation).await?;
        let finished = events_of(&events, Some("missing-finish"), "model_turn_finished")
            .into_iter()
            .chain(events_of(
                &events,
                Some("missing-finish"),
                "target_attempt_finished",
            ))
            .next()
            .expect("attempt finish fact");
        let usage = finished
            .payload
            .get("attempt")
            .map_or(&finished.payload, |attempt| attempt);
        assert_eq!(usage["usage"]["input_tokens"], 7);
        observation.shutdown().await;
        pool.close().await;
        Ok(())
    }

    #[test]
    fn billing_ignores_blank_identifiers_and_preserves_zero_charge() {
        use crate::billing::{Amount, AttemptAmounts, BillingOutcome, CostBasis};
        let mut state = settlement::Attribution::new(
            &RunStart {
                id: "run".into(),
                principal: "owner".into(),
                api_key_id: Some(" ".into()),
                api_key_name: None,
                route_id: "route".into(),
                model_display_name: None,
                ingress_protocol: "responses".into(),
            },
            &RequestMetadata {
                project_id: Some(String::new()),
                cli_user_id: Some("\t".into()),
                api_key_owner_user_id: Some("owner".into()),
                ..Default::default()
            },
        );
        let at = 1_799_999_999_999;
        state.capture(&flow_attempt_started("turn", "attempt"), at, &None);
        let mut finish = flow_attempt_finished("turn", "attempt", "completed");
        if let RunEvent::TargetAttemptFinished { amounts, .. } = &mut finish {
            *amounts = Some(AttemptAmounts {
                cost_basis: CostBasis::Usage,
                cost: None,
                billing: Some(BillingOutcome::Charged(Amount {
                    usd_nanos: 0,
                    custom_nanos: Some(0),
                })),
            });
        }
        let usage = state.capture(&finish, at + 1, &None).unwrap().usage;
        assert_eq!(usage.charged_at.timestamp_millis(), at);
        assert_eq!(usage.api_key_id, None);
        assert_eq!(usage.project_id, None);
        assert_eq!(usage.owner_user_id.as_deref(), Some("owner"));
        assert!(matches!(
            usage.amounts.billing,
            Some(BillingOutcome::Charged(Amount {
                custom_nanos: Some(0),
                ..
            }))
        ));
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    #[ignore = "pg18"]
    async fn pg18_billing_survives_full_observation_queue() -> anyhow::Result<()> {
        use crate::billing::{Amount, AttemptAmounts, BillingOutcome, CostBasis};
        let (_cluster, db) = crate::test_db::pg18().await?;
        let pool = sqlx::PgPool::from_native(db.pool().primary().clone());
        let dir = tempfile::tempdir()?;
        let observation = InteractionObservation::new(
            None,
            Some(pool.clone()),
            dir.path().into(),
            crate::history_retention::HistoryRetention::new(1),
            false,
            crate::test_db::noop_generations(),
        )
        .await;
        // 暂停自动折叠，分别验收原始 outbox 与手动折叠后的汇总。
        let sweeper = observation.inner.rolling_sweeper.lock().take().unwrap();
        sweeper.abort();
        assert!(sweeper.await.unwrap_err().is_cancelled());
        let mut ingress = observation.observe_ingress(IngressStart {
            id: "full".into(),
            method: "POST".into(),
            path: "/v1/responses".into(),
            protocol: "responses".into(),
        });
        ingress.set_authenticated_project("project", "project");
        ingress.set_authenticated_cli("operator");
        let run = ingress.admit(
            RunStart {
                id: "full".into(),
                principal: "owner".into(),
                api_key_id: Some("key".into()),
                api_key_name: None,
                route_id: "route".into(),
                model_display_name: None,
                ingress_protocol: "responses".into(),
            },
            facts(Vec::new()),
        );
        run.record(flow_turn_started("turn"));
        observation.flush().await?;
        let permits: Vec<_> =
            std::iter::from_fn(|| observation.inner.writer.clone().try_reserve_owned().ok())
                .collect();
        assert_eq!(observation.inner.writer.capacity(), 0);
        let mut tasks = tokio::task::JoinSet::new();
        for i in 0..500 {
            let run = run.clone();
            tasks.spawn(async move {
                let id = format!("attempt-{i}");
                run.record(flow_attempt_started("turn", &id));
                let mut finish = flow_attempt_finished("turn", &id, "completed");
                if let RunEvent::TargetAttemptFinished {
                    amounts,
                    duration_ms,
                    ..
                } = &mut finish
                {
                    *duration_ms = i + 3;
                    *amounts = Some(AttemptAmounts {
                        cost_basis: CostBasis::Usage,
                        cost: None,
                        billing: Some(BillingOutcome::Charged(Amount {
                            usd_nanos: 5,
                            custom_nanos: Some(7),
                        })),
                    });
                }
                run.record_settled(finish).await.unwrap();
            });
        }
        tasks.join_all().await;
        assert!(run.inner.gap.load(Ordering::Acquire));
        drop(permits);
        observation.flush().await?;
        let totals:(i64,i64,i64,i64,i64)=sqlx::query_as("SELECT count(*),coalesce(sum(billing_custom_nanos),0)::bigint,(SELECT count(*) FROM spend_ledgers WHERE spent_custom_nanos=3500),(SELECT count(*) FROM stats_rollup_outbox WHERE source_kind=3),(SELECT coalesce(sum((payload->>'billing_custom_nanos')::bigint),0)::bigint FROM stats_rollup_outbox WHERE source_kind=3) FROM billing_entries").fetch_one(&pool).await?;
        eprintln!("gap=true entries/nanos/ledgers/outbox/nanos={totals:?}");
        assert_eq!(totals, (500, 3500, 3, 500, 3500));
        let matched:i64 = sqlx::query_scalar("SELECT count(*) FROM stats_rollup_outbox WHERE source_kind=3 AND (payload->>'duration_ms')::bigint = 3 + split_part(source_id,'-',2)::bigint").fetch_one(&pool).await?;
        assert_eq!(matched, 500);
        let worker = crate::pg18::rollup_worker::StatsRollupWorker::from_pool(pool.clone());
        while worker.fold_once().await? != 0 {}
        let total: i64 = sqlx::query_scalar(
            "SELECT SUM(billing_custom_nanos)::bigint FROM usage_rollups_15m WHERE scope='global'",
        )
        .fetch_one(&pool)
        .await?;
        assert_eq!(total, 3500);
        drop(run);
        observation.shutdown().await;
        Ok(())
    }

    fn flow_turn_started(turn: &str) -> RunEvent {
        RunEvent::ModelTurnStarted {
            retention_detached: false,
            model_turn_id: turn.into(),
            route_id: "route".into(),
            route_purpose: None,
            model_display_name: None,
            estimated_input_tokens: None,
        }
    }

    fn flow_attempt_started(turn: &str, attempt: &str) -> RunEvent {
        RunEvent::TargetAttemptStarted {
            model_turn_id: turn.into(),
            attempt_id: attempt.into(),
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
            upstream_url: "http://upstream.invalid".into(),
            cost_basis: None,
        }
    }

    fn flow_attempt_finished(turn: &str, attempt: &str, status: &str) -> RunEvent {
        RunEvent::TargetAttemptFinished {
            model_turn_id: turn.into(),
            attempt_id: attempt.into(),
            status: status.into(),
            status_code: Some(if status == "completed" { 200 } else { 502 }),
            error_code: None,
            error: None,
            duration_ms: 3,
            first_token_ms: None,
            usage: None,
            amounts: None,
        }
    }

    fn flow_turn_finished(turn: &str, status: &str) -> RunEvent {
        RunEvent::ModelTurnFinished {
            retention_detached: false,
            model_turn_id: turn.into(),
            status: status.into(),
        }
    }

    /// 常见流程里 attempt 结束与 Turn 结束之间到达的事件（客户端输出提交、可见正文增量、
    /// 交付结果、请求失败；其中客户端输出提交与交付结果只更新内存终态、不产生事件行）不能拆散合并布局：每个 Turn 最后一个 attempt 的结束都并入
    /// `model_turn_finished`，只有被故障转移取代的 attempt 单独成行。
    #[tokio::test]
    async fn normal_flows_merge_the_last_attempt_finish_into_the_turn_finish() -> anyhow::Result<()>
    {
        let delta = RunEvent::ClientVisibleContentDelta {
            text: "hello".into(),
            item_ordinal: 0,
            part_index: (false, 0),
        };
        let handoff = RunEvent::ClientToolHandoff {
            tool_id: "tool-1".into(),
            name: "lookup".into(),
            input: Some(serde_json::json!({"q": 1})),
        };
        let failure = RunEvent::RequestFailed {
            error: FailureDiagnostic {
                source: Some("upstream".into()),
                code: Some("upstream_error".into()),
                message: Some("boom".into()),
                status_code: Some(502),
                upstream_code: None,
            },
        };
        // (名称, 事件序列, 合并的 (turn, attempt, status), 单独成行的 attempt 数)
        type Case = (
            &'static str,
            Vec<RunEvent>,
            Vec<(&'static str, &'static str, &'static str)>,
            usize,
        );
        let cases: Vec<Case> = vec![
            (
                "streamed-success",
                vec![
                    flow_turn_started("t1"),
                    flow_attempt_started("t1", "a1"),
                    delta.clone(),
                    RunEvent::ClientOutputCommitted,
                    flow_attempt_finished("t1", "a1", "completed"),
                    delta.clone(),
                    RunEvent::ClientOutputCommitted,
                    flow_turn_finished("t1", "completed"),
                    RunEvent::DeliveryFinished {
                        status: "delivered".into(),
                        reason: None,
                    },
                ],
                vec![("t1", "a1", "completed")],
                0,
            ),
            (
                "non-streamed-success",
                vec![
                    flow_turn_started("t1"),
                    flow_attempt_started("t1", "a1"),
                    flow_attempt_finished("t1", "a1", "completed"),
                    RunEvent::ClientOutputCommitted,
                    flow_turn_finished("t1", "completed"),
                    RunEvent::DeliveryFinished {
                        status: "delivered".into(),
                        reason: None,
                    },
                ],
                vec![("t1", "a1", "completed")],
                0,
            ),
            (
                "client-tool-call-turn",
                vec![
                    flow_turn_started("t1"),
                    flow_attempt_started("t1", "a1"),
                    flow_attempt_finished("t1", "a1", "completed"),
                    flow_turn_finished("t1", "completed"),
                    handoff.clone(),
                    RunEvent::ClientOutputCommitted,
                ],
                vec![("t1", "a1", "completed")],
                0,
            ),
            (
                "platform-tool-turns",
                vec![
                    flow_turn_started("t1"),
                    flow_attempt_started("t1", "a1"),
                    flow_attempt_finished("t1", "a1", "completed"),
                    flow_turn_finished("t1", "completed"),
                    flow_turn_started("t2"),
                    flow_attempt_started("t2", "a2"),
                    delta.clone(),
                    flow_attempt_finished("t2", "a2", "completed"),
                    RunEvent::ClientOutputCommitted,
                    flow_turn_finished("t2", "completed"),
                ],
                vec![("t1", "a1", "completed"), ("t2", "a2", "completed")],
                0,
            ),
            (
                "failover-success",
                vec![
                    flow_turn_started("t1"),
                    flow_attempt_started("t1", "a1"),
                    flow_attempt_finished("t1", "a1", "failed"),
                    flow_attempt_started("t1", "a2"),
                    flow_attempt_finished("t1", "a2", "completed"),
                    RunEvent::ClientOutputCommitted,
                    flow_turn_finished("t1", "completed"),
                ],
                vec![("t1", "a2", "completed")],
                1,
            ),
            (
                "terminal-upstream-failure",
                vec![
                    flow_turn_started("t1"),
                    flow_attempt_started("t1", "a1"),
                    flow_attempt_finished("t1", "a1", "failed"),
                    failure,
                    flow_turn_finished("t1", "upstream_error"),
                ],
                vec![("t1", "a1", "failed")],
                0,
            ),
            (
                "client-disconnect",
                vec![
                    flow_turn_started("t1"),
                    flow_attempt_started("t1", "a1"),
                    flow_attempt_finished("t1", "a1", "completed"),
                    RunEvent::DeliveryFinished {
                        status: "client_disconnected".into(),
                        reason: Some("client_disconnected".into()),
                    },
                    flow_turn_finished("t1", "cancelled"),
                ],
                vec![("t1", "a1", "completed")],
                0,
            ),
        ];
        for (name, flow, merged, separate) in cases {
            let directory = tempfile::tempdir()?;
            let pool = crate::test_db::migrated_sqlite_pool().await?;
            let observation = test_observation(&pool, directory.path(), false).await;
            let run_id = format!("flow-{name}");
            let run = test_run(&observation, &run_id, facts(Vec::new()));
            for event in flow {
                run.record(event);
            }
            run.finish(RunOutcome {
                client_output_committed: true,
                delivery: None,
                delivery_completed_at: None,
                status: "completed".into(),
                terminal_reason: None,
                generation_node_id: None,
                generation_root_id: None,
            });
            observation.flush().await?;
            let events = replayed(&observation).await?;
            let finished = events_of(&events, Some(&run_id), "model_turn_finished");
            let actual: Vec<(String, String, String)> = finished
                .iter()
                .map(|event| {
                    let attempt = &event.payload["attempt"];
                    (
                        event.payload["model_turn_id"]
                            .as_str()
                            .unwrap_or_default()
                            .to_owned(),
                        attempt["attempt_id"]
                            .as_str()
                            .unwrap_or_default()
                            .to_owned(),
                        attempt["status"].as_str().unwrap_or_default().to_owned(),
                    )
                })
                .collect();
            let expected: Vec<(String, String, String)> = merged
                .iter()
                .map(|(turn, attempt, status)| {
                    ((*turn).into(), (*attempt).into(), (*status).into())
                })
                .collect();
            assert_eq!(
                actual, expected,
                "{name}: the last attempt finish rides on the turn finish row"
            );
            assert_eq!(
                events_of(&events, Some(&run_id), "target_attempt_finished").len(),
                separate,
                "{name}: only attempts superseded by failover keep their own finish row"
            );
            observation.shutdown().await;
            pool.close().await;
        }
        Ok(())
    }

    /// 两个 Run 的阶段事件在写入队列里交错到达：每个 Run 各自缓冲自己的开始与结算阶段，
    /// 互不占用对方的缓冲，两者都得到合并后的 Turn 开始行与 Turn 结束行。
    #[tokio::test]
    async fn interleaved_runs_each_merge_turn_start_and_finish() -> anyhow::Result<()> {
        let directory = tempfile::tempdir()?;
        let pool = crate::test_db::migrated_sqlite_pool().await?;
        let observation = test_observation(&pool, directory.path(), false).await;
        let first = test_run(&observation, "interleave-1", facts(Vec::new()));
        let second = test_run(&observation, "interleave-2", facts(Vec::new()));
        first.record(flow_turn_started("t1"));
        second.record(flow_turn_started("t2"));
        first.record(flow_attempt_started("t1", "a1"));
        second.record(flow_attempt_started("t2", "a2"));
        first.record(flow_attempt_finished("t1", "a1", "completed"));
        second.record(flow_attempt_finished("t2", "a2", "completed"));
        first.record(flow_turn_finished("t1", "completed"));
        second.record(flow_turn_finished("t2", "completed"));
        for run in [&first, &second] {
            run.finish(RunOutcome {
                client_output_committed: true,
                delivery: None,
                delivery_completed_at: None,
                status: "completed".into(),
                terminal_reason: None,
                generation_node_id: None,
                generation_root_id: None,
            });
        }
        observation.flush().await?;
        let events = replayed(&observation).await?;
        for (run_id, turn, attempt) in [("interleave-1", "t1", "a1"), ("interleave-2", "t2", "a2")]
        {
            let started = events_of(&events, Some(run_id), "model_turn_started");
            assert_eq!(started.len(), 1, "{run_id}: one turn start row");
            assert_eq!(
                started[0].payload["attempt"]["attempt_id"], attempt,
                "{run_id}: the first attempt start rides on the turn start row"
            );
            assert!(
                events_of(&events, Some(run_id), "target_attempt_started").is_empty(),
                "{run_id}: no standalone attempt start row"
            );
            let finished = events_of(&events, Some(run_id), "model_turn_finished");
            assert_eq!(finished.len(), 1, "{run_id}: one turn finish row");
            assert_eq!(finished[0].payload["model_turn_id"], turn);
            assert_eq!(finished[0].payload["attempt"]["attempt_id"], attempt);
            assert!(
                events_of(&events, Some(run_id), "target_attempt_finished").is_empty(),
                "{run_id}: no standalone attempt finish row"
            );
        }
        drop((first, second));
        observation.shutdown().await;
        pool.close().await;
        Ok(())
    }

    /// 等待（RPM 排队）之前生产方发出边界：Turn 开始单独落盘，不再与之后才开始的 attempt 合并。
    #[tokio::test]
    async fn turn_start_before_a_wait_is_written_without_the_delayed_attempt() -> anyhow::Result<()>
    {
        let directory = tempfile::tempdir()?;
        let pool = crate::test_db::migrated_sqlite_pool().await?;
        let observation = test_observation(&pool, directory.path(), false).await;
        let waited = test_run(&observation, "waited", facts(Vec::new()));
        let direct = test_run(&observation, "direct", facts(Vec::new()));
        waited.record(flow_turn_started("t1"));
        waited.commit_turn_start();
        direct.record(flow_turn_started("t2"));
        waited.record(flow_attempt_started("t1", "a1"));
        direct.record(flow_attempt_started("t2", "a2"));
        observation.flush().await?;
        let events = replayed(&observation).await?;
        let started = events_of(&events, Some("waited"), "model_turn_started");
        assert_eq!(started.len(), 1);
        assert!(
            started[0].payload.get("attempt").is_none(),
            "the turn start was committed at the boundary, before the attempt existed"
        );
        assert_eq!(
            events_of(&events, Some("waited"), "target_attempt_started").len(),
            1,
            "the delayed attempt keeps its own row"
        );
        let merged = events_of(&events, Some("direct"), "model_turn_started");
        assert_eq!(merged[0].payload["attempt"]["attempt_id"], "a2");
        drop((waited, direct));
        observation.shutdown().await;
        pool.close().await;
        Ok(())
    }

    /// Turn 开始与 attempt 开始之间到达的正文块仍作为一个完整的可见块事件回放，
    /// 不会因为合并进开始事务而丢失或拆碎全文。
    #[tokio::test]
    async fn visible_content_between_turn_start_and_attempt_replays_whole_text()
    -> anyhow::Result<()> {
        let directory = tempfile::tempdir()?;
        let pool = crate::test_db::migrated_sqlite_pool().await?;
        let observation = test_observation(&pool, directory.path(), false).await;
        let run = test_run(&observation, "leading-block", facts(Vec::new()));
        let body = "b".repeat(6000);
        run.record(flow_turn_started("t1"));
        run.record(visible_item("leading-visible", &body));
        run.record(flow_turn_finished("t1", "failed"));
        run.finish(RunOutcome {
            client_output_committed: false,
            delivery: None,
            delivery_completed_at: None,
            status: "failed".into(),
            terminal_reason: None,
            generation_node_id: None,
            generation_root_id: None,
        });
        observation.flush().await?;
        let events = replayed(&observation).await?;
        let visible = events_of(&events, Some("leading-block"), "client_visible_content");
        assert_eq!(visible.len(), 1);
        assert_eq!(visible[0].payload["text"], body.as_str());
        observation.shutdown().await;
        pool.close().await;
        Ok(())
    }

    #[tokio::test]
    async fn early_usage_updates_queries_without_advancing_event_sequence() -> anyhow::Result<()> {
        let directory = tempfile::tempdir()?;
        let pool = crate::test_db::migrated_sqlite_pool().await?;
        let observation = test_observation(&pool, directory.path(), true).await;
        let run = test_run(&observation, "early-usage", facts(Vec::new()));
        run.record(RunEvent::ModelTurnStarted {
            retention_detached: false,
            model_turn_id: "early-turn".into(),
            route_id: "route".into(),
            route_purpose: None,
            model_display_name: None,
            estimated_input_tokens: None,
        });
        run.record(RunEvent::TargetAttemptStarted {
            model_turn_id: "early-turn".into(),
            attempt_id: "early-attempt".into(),
            target_id: "target".into(),
            backend_kind: crate::types::BackendKind::Provider,
            provider_id: Some("provider".into()),
            provider_name: Some("Provider".into()),
            worker_id: None,
            worker_name: None,
            engine_id: None,
            route_purpose: None,
            upstream_model: "model".into(),
            protocol: "responses".into(),
            upstream_url: "http://localhost".into(),
            cost_basis: None,
        });
        observation.flush().await?;
        let before_usage = observation.inner.store.max_sequence().await?;
        run.record(RunEvent::UsageConfirmed {
            model_turn_id: "early-turn".into(),
            attempt_id: "early-attempt".into(),
            usage: ConfirmedUsage {
                input_tokens: Some(7),
                cache_read_tokens: Some(0),
                ..Default::default()
            },
        });
        observation.flush().await?;
        assert_eq!(observation.inner.store.max_sequence().await?, before_usage);
        let usage: (Option<i64>, bool) = sqlx::query_as(
            "SELECT input_tokens,usage_recorded FROM target_attempt_observations WHERE id='early-attempt'",
        ).fetch_one(&pool).await?;
        assert_eq!(usage, (Some(7), true));
        let interaction_id: String = sqlx::query_scalar(
            "SELECT interaction_id FROM inference_run_observations WHERE id='early-usage'",
        )
        .fetch_one(&pool)
        .await?;
        let detail = observation
            .get_interaction(&interaction_id, ForestQuery::default())
            .await?
            .expect("active interaction");
        let queried_run = detail
            .runs
            .iter()
            .find(|run| run.id == "early-usage")
            .expect("active run");
        assert_eq!(queried_run.usage.input_tokens, Some(7));
        let obsolete_rows: i64 = sqlx::query_scalar(
            "SELECT COUNT(*) FROM observation_events WHERE kind='usage_confirmed'",
        )
        .fetch_one(&pool)
        .await?;
        assert_eq!(obsolete_rows, 0);
        drop(run);
        observation.shutdown().await;
        pool.close().await;
        Ok(())
    }

    #[tokio::test]
    async fn unmergeable_text_overflow_preserves_lifecycle_and_parent_mapping() -> anyhow::Result<()>
    {
        let directory = tempfile::tempdir()?;
        let pool = crate::test_db::migrated_sqlite_pool().await?;
        let observation = test_observation(&pool, directory.path(), true).await;
        let parent = test_run(&observation, "protected-parent", facts(Vec::new()));
        parent.record(RunEvent::ModelTurnStarted {
            retention_detached: false,
            model_turn_id: "turn".into(),
            route_id: "route".into(),
            route_purpose: None,
            model_display_name: None,
            estimated_input_tokens: None,
        });
        for index in 0..4096 {
            parent.send_event(RunEvent::ModelThinkingDelta {
                model_turn_id: "turn".into(),
                attempt_id: (index % 2).to_string(),
                item_ordinal: 0,
                part_index: (false, 0),
                text: "x".into(),
            });
        }
        parent.record(RunEvent::ModelTurnFinished {
            retention_detached: false,
            model_turn_id: "turn".into(),
            status: "completed".into(),
        });
        parent.finish(RunOutcome {
            client_output_committed: false,
            delivery: None,
            status: "completed".into(),
            terminal_reason: None,
            generation_node_id: Some("generation".into()),
            generation_root_id: Some("generation".into()),
            delivery_completed_at: Some(writer::now()),
        });
        let mut continuation = facts(Vec::new());
        continuation.has_new_user = false;
        continuation.generation_parent_id = Some("generation".into());
        continuation.generation_root_id = Some("generation".into());
        let child = test_run(&observation, "protected-child", continuation);
        child.finish(RunOutcome {
            client_output_committed: false,
            delivery: None,
            status: "completed".into(),
            terminal_reason: None,
            generation_node_id: None,
            generation_root_id: Some("generation".into()),
            delivery_completed_at: Some(writer::now()),
        });
        drop(parent);
        drop(child);
        observation.flush().await?;
        let child_parent: Option<String> = sqlx::query_scalar(
            "SELECT parent_run_id FROM inference_run_observations WHERE id='protected-child'",
        )
        .fetch_one(&pool)
        .await?;
        assert_eq!(child_parent.as_deref(), Some("protected-parent"));
        let model_status: String =
            sqlx::query_scalar("SELECT status FROM model_turn_observations WHERE id='turn'")
                .fetch_one(&pool)
                .await?;
        assert_eq!(
            model_status, "completed",
            "finish facts must survive text overflow"
        );
        let gap: bool =
            sqlx::query_scalar("SELECT observation_gap FROM interaction_observations LIMIT 1")
                .fetch_one(&pool)
                .await?;
        assert!(gap, "discarded text must remain explicit");
        observation.shutdown().await;
        pool.close().await;
        Ok(())
    }

    #[tokio::test]
    async fn unavailable_generation_parent_is_an_explicit_observation_gap() -> anyhow::Result<()> {
        let directory = tempfile::tempdir()?;
        let pool = crate::test_db::migrated_sqlite_pool().await?;
        let observation = test_observation(&pool, directory.path(), true).await;
        let mut continuation = facts(Vec::new());
        continuation.has_new_user = false;
        continuation.generation_parent_id = Some("unobserved-generation".into());
        let run = test_run(&observation, "orphan-continuation", continuation);
        observation.flush().await?;
        let state: (Option<String>, bool) = sqlx::query_as("SELECT r.parent_run_id,i.observation_gap FROM inference_run_observations r JOIN interaction_observations i ON i.id=r.interaction_id WHERE r.id='orphan-continuation'").fetch_one(&pool).await?;
        assert_eq!(
            state,
            (None, true),
            "missing evidence must not fabricate a parent or appear complete"
        );
        drop(run);
        observation.shutdown().await;
        pool.close().await;
        Ok(())
    }

    #[tokio::test]
    async fn text_burst_preserves_admission_finish_and_continuation() -> anyhow::Result<()> {
        let directory = tempfile::tempdir()?;
        let pool = crate::test_db::migrated_sqlite_pool().await?;
        let observation = test_observation(&pool, directory.path(), true).await;
        let admit = |id: &str, facts| {
            observation
                .observe_ingress(IngressStart {
                    id: id.into(),
                    method: "POST".into(),
                    path: "/v1/responses".into(),
                    protocol: "responses".into(),
                })
                .admit(
                    RunStart {
                        id: id.into(),
                        principal: "owner".into(),
                        api_key_id: None,
                        api_key_name: None,
                        route_id: "route".into(),
                        model_display_name: None,
                        ingress_protocol: "responses".into(),
                    },
                    facts,
                )
        };
        let parent = admit("burst-parent", facts(Vec::new()));
        // 同一调度片内的细粒度流输出不能耗尽生命周期消息的队列容量。
        for index in 0..16384 {
            if index == 8192 {
                parent.send_event(RunEvent::ClientOutputCommitted);
                parent.record(RunEvent::PlatformToolStarted {
                    model_turn_id: "burst-turn".into(),
                    tool_id: "burst-search".into(),
                    name: "Search".into(),
                    input: None,
                });
            }
            parent.send_event(RunEvent::ClientVisibleContentDelta {
                text: "文".into(),
                item_ordinal: 0,
                part_index: (false, 0),
            });
        }
        let block_id = canonical_item_block_id("burst-parent", 0);
        parent.record(RunEvent::PlatformToolFinished {
            model_turn_id: "burst-turn".into(),
            tool_id: "burst-search".into(),
            status: "completed".into(),
            duration_ms: 1,
            content: None,
            diagnostics: None,
        });
        parent.record(visible_item("burst-parent", &"文".repeat(16384)));
        parent.finish(RunOutcome {
            client_output_committed: false,
            delivery: None,
            status: "completed".into(),
            terminal_reason: None,
            generation_node_id: Some("burst-generation".into()),
            generation_root_id: Some("burst-generation".into()),
            delivery_completed_at: Some(writer::now()),
        });
        let mut continuation = facts(Vec::new());
        continuation.has_new_user = false;
        continuation.generation_parent_id = Some("burst-generation".into());
        continuation.generation_root_id = Some("burst-generation".into());
        let child = admit("burst-child", continuation);
        child.finish(RunOutcome {
            client_output_committed: false,
            delivery: None,
            status: "completed".into(),
            terminal_reason: None,
            generation_node_id: Some("child-generation".into()),
            generation_root_id: Some("burst-generation".into()),
            delivery_completed_at: Some(writer::now()),
        });
        drop(parent);
        drop(child);
        observation.flush().await?;
        let rows: Vec<RunRow> = sqlx::query_as("SELECT id,interaction_id,parent_run_id,status,generation_node_id FROM inference_run_observations ORDER BY id")
                .fetch_all(&pool).await?;
        assert_eq!(rows.len(), 2, "text deltas must not displace admission");
        assert_eq!(
            rows[0].1, rows[1].1,
            "continuation must retain its interaction"
        );
        assert_eq!(rows[0].2.as_deref(), Some("burst-parent"));
        assert_eq!(rows[1].3, "completed");
        assert_eq!(rows[1].4.as_deref(), Some("burst-generation"));
        let events = replayed(&observation).await?;
        let text = only_event(&events, Some("burst-parent"), "client_visible_content");
        assert_eq!(text.payload["text"], "文".repeat(16384));
        assert_eq!(text.payload["block_id"], block_id);
        assert_eq!(text.payload["complete"], true);
        assert!(text.payload["first_received_at"].is_i64());
        assert!(text.payload["receive_order"].is_u64());
        let tool = only_event(&events, Some("burst-parent"), "platform_tool_started");
        assert!(
            text.payload["receive_order"].as_u64() < tool.payload["receive_order"].as_u64(),
            "late canonical close must retain the text block's first reception order"
        );
        let volatile_rows: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM observation_events WHERE run_id='burst-parent' AND kind IN ('client_visible_content_delta','client_output_committed')")
            .fetch_one(&pool).await?;
        assert_eq!(volatile_rows, 0);
        observation.shutdown().await;
        Ok(())
    }

    #[tokio::test]
    async fn connection_close_and_tool_handoff_commute() -> anyhow::Result<()> {
        let directory = tempfile::tempdir()?;
        let pool = crate::test_db::migrated_sqlite_pool().await?;
        let observation = test_observation(&pool, directory.path(), true).await;
        for close_first in [false, true] {
            let connection = ClientConnectionObservation::new(observation.clone());
            let mut observers = Vec::new();
            for status in ["waiting_client", "completed"] {
                let id = format!("{close_first}-{status}");
                let observer = observation
                    .observe_ingress(IngressStart {
                        id: id.clone(),
                        method: "WEBSOCKET".into(),
                        path: "/v1/responses".into(),
                        protocol: "responses".into(),
                    })
                    .admit(
                        RunStart {
                            id: id.clone(),
                            principal: "owner".into(),
                            api_key_id: None,
                            api_key_name: None,
                            route_id: "route".into(),
                            model_display_name: None,
                            ingress_protocol: "responses".into(),
                        },
                        facts(Vec::new()),
                    );
                if close_first {
                    connection.close();
                }
                observer.finish(RunOutcome {
                    client_output_committed: false,
                    delivery: None,
                    status: status.into(),
                    terminal_reason: None,
                    generation_node_id: Some(format!("node-{id}")),
                    generation_root_id: Some(format!("node-{id}")),
                    delivery_completed_at: Some(writer::now()),
                });
                // 持久层仍须保护已完成响应，不能把连接关闭当成交付失败。
                connection.waiting(&observer);
                observers.push(observer);
            }
            connection.close();
            connection.close();
            observation.flush().await?;
            let rows: Vec<(String, Option<String>, Option<String>)> = sqlx::query_as(
                "SELECT status,terminal_reason,generation_node_id FROM inference_run_observations WHERE id LIKE ? ORDER BY id",
            ).bind(format!("{close_first}-%")).fetch_all(&pool).await?;
            assert_eq!(
                rows,
                vec![
                    (
                        "completed".into(),
                        None,
                        Some(format!("node-{close_first}-completed"))
                    ),
                    (
                        "disconnected".into(),
                        Some("client_disconnected".into()),
                        Some(format!("node-{close_first}-waiting_client"))
                    ),
                ]
            );
            let count: i64 = sqlx::query_scalar(
                "SELECT COUNT(*) FROM observation_events WHERE run_id=? AND kind='run_state_changed'",
            ).bind(format!("{close_first}-waiting_client")).fetch_one(&pool).await?;
            assert_eq!(count, 1);
            drop(observers);
        }
        observation.shutdown().await;
        Ok(())
    }

    #[tokio::test]
    async fn committed_details_remain_readable_without_a_writer() -> anyhow::Result<()> {
        let directory = tempfile::tempdir()?;
        let pool = crate::test_db::migrated_sqlite_pool().await?;
        let observation = test_observation(&pool, directory.path(), true).await;
        let observer = observation
            .observe_ingress(IngressStart {
                id: "read-only-ingress".into(),
                method: "POST".into(),
                path: "/responses".into(),
                protocol: "responses".into(),
            })
            .admit(
                RunStart {
                    id: "read-only-run".into(),
                    principal: "test".into(),
                    api_key_id: None,
                    api_key_name: None,
                    route_id: "route".into(),
                    model_display_name: None,
                    ingress_protocol: "responses".into(),
                },
                facts(Vec::new()),
            );
        observer.record(visible_item("saved-answer", "saved answer"));
        drop(observer);
        observation.shutdown().await;
        sqlx::query("PRAGMA query_only=ON").execute(&pool).await?;
        let id: String = sqlx::query_scalar(
            "SELECT interaction_id FROM inference_run_observations WHERE id='read-only-run'",
        )
        .fetch_one(&pool)
        .await?;
        let before = observation.inner.store.max_sequence().await?;
        let detail = observation
            .get_interaction(&id, ForestQuery::default())
            .await?
            .expect("committed interaction");
        assert_eq!(detail.output_text, "saved answer");
        let page = observation
            .get_interaction_events(
                &id,
                InteractionEventsQuery {
                    after_sequence: Some(0),
                    ..Default::default()
                },
            )
            .await?
            .expect("committed events");
        assert!(
            page.runs
                .iter()
                .flat_map(|run| &run.events)
                .any(|event| event.kind == "client_visible_content"
                    && event.payload["text"] == "saved answer")
        );
        assert_eq!(observation.inner.store.max_sequence().await?, before);
        pool.close().await;
        Ok(())
    }

    #[tokio::test]
    async fn wire_capture_is_eligible_at_the_durable_sequence_it_was_observed_at()
    -> anyhow::Result<()> {
        let directory = tempfile::tempdir()?;
        let pool = crate::test_db::migrated_sqlite_file_pool(directory.path()).await?;
        let observation = test_observation(&pool, directory.path(), true).await;
        let observer = test_run(&observation, "wire-frontier", facts(Vec::new()));
        observation.flush().await?;
        let trace = observer.inner.trace.clone().expect("debug trace");
        // No ordinary event lands after the capture: a ticket at the durable
        // frontier must still include wire bytes observed while the log stood
        // at that sequence.
        let frontier = observation.inner.store.max_sequence().await?;
        assert!(frontier >= 1);
        observer.record(RunEvent::Wire {
            direction: "upstream_response".into(),
            transport: "http".into(),
            protocol: "responses".into(),
            message_type: "body_chunk".into(),
            model_turn_id: None,
            attempt_id: None,
            status_code: Some(200),
            url: None,
            headers: crate::flight_recorder::WireHeaders::Empty,
            payload: serde_json::json!({"marker": "incomplete-prefix"}).into(),
        });
        observation.flush().await?;
        let at_frontier = load_trace_values(trace.snapshot(frontier).await?).await?;
        assert_eq!(
            at_frontier
                .iter()
                .filter_map(|record| record["payload"]["marker"].as_str())
                .collect::<Vec<_>>(),
            ["incomplete-prefix"]
        );
        // The same wire record stays outside snapshots bounded before the frontier.
        let before_frontier = load_trace_values(trace.snapshot(frontier - 1).await?).await?;
        assert!(
            before_frontier
                .iter()
                .all(|record| record["layer"] != "wire"),
            "unexpected wire record before frontier: {before_frontier:?}"
        );
        drop(observer);
        observation.shutdown().await;
        pool.close().await;
        Ok(())
    }

    #[tokio::test]
    async fn trace_keeps_nested_tool_json_after_publishing_text() -> anyhow::Result<()> {
        use stravia_runtime_contract::protocol::ir::{AiItem, content::ContentFormat};

        let directory = tempfile::tempdir()?;
        let pool = crate::test_db::migrated_sqlite_pool().await?;
        let observation = test_observation(&pool, directory.path(), false).await;
        let text = "用户输入".repeat(128);
        let tool = serde_json::json!({"output": "结果\n\"".repeat(128)});
        let items: Vec<AiItem> = serde_json::from_value(serde_json::json!([
            {"role":"tool", "content":[{"type":"tool_result", "tool_use_id":"t", "content":tool}]},
            {"role":"user", "content":text}
        ]))?;
        let run = test_run(&observation, "nested-tool-json", facts(items.clone()));
        run.capture_user_input(&items);
        run.publish_user_input();
        let trace = run.inner.trace.as_ref().expect("always-on trace");
        let body = serde_json::json!({"history": ["x".repeat(8192), tool, text]});
        record_trace(
            trace,
            Some(run.run_id()),
            None,
            RunEvent::Wire {
                direction: "platform_to_upstream".into(),
                transport: "http".into(),
                protocol: "responses".into(),
                message_type: "body".into(),
                model_turn_id: None,
                attempt_id: None,
                status_code: None,
                url: None,
                headers: WireHeaders::Empty,
                payload: body.clone().into(),
            },
        );
        let snapshot = trace.snapshot(i64::MAX).await?;
        let mut restored = Vec::new();
        let mut formats = Vec::new();
        let json = serde_json::to_vec(&tool)?;
        crate::flight_recorder::materialize_snapshot_records(
            &snapshot,
            |digest, format| {
                let bytes = match format {
                    ContentFormat::Json => json.as_slice(),
                    ContentFormat::Text => text.as_bytes(),
                };
                assert_eq!(
                    digest,
                    hex(&crate::content_store::content_digest(format, bytes))
                );
                formats.push(format);
                Ok(Some(bytes.to_vec()))
            },
            |record| {
                if record["layer"] == "wire" {
                    restored.push(record);
                }
                Ok(())
            },
        )?;
        assert_eq!(formats, [ContentFormat::Json, ContentFormat::Text]);
        assert_eq!(restored.len(), 1);
        assert_eq!(restored[0]["payload"], body);
        drop(run);
        observation.shutdown().await;
        pool.close().await;
        Ok(())
    }

    #[tokio::test]
    async fn trace_capture_flushes_to_files_without_database_debug_events() -> anyhow::Result<()> {
        let directory = tempfile::tempdir()?;
        let pool = crate::test_db::migrated_sqlite_file_pool(directory.path()).await?;
        let observation = test_observation(&pool, directory.path(), true).await;
        let observer = test_run(&observation, "trace-always-on", facts(Vec::new()));
        observation.flush().await?;
        let trace = observer.inner.trace.clone().expect("always-on trace");
        for marker in ["before-flush", "after-flush"] {
            observer.record(RunEvent::Wire {
                direction: "platform_to_client".into(),
                transport: "http".into(),
                protocol: "responses".into(),
                message_type: "body_chunk".into(),
                model_turn_id: None,
                attempt_id: None,
                status_code: Some(200),
                url: None,
                headers: crate::flight_recorder::WireHeaders::Empty,
                payload: serde_json::json!({"marker":marker}).into(),
            });
            observation.flush().await?;
        }
        observer.finish(RunOutcome {
            client_output_committed: false,
            delivery: None,
            status: "completed".into(),
            terminal_reason: None,
            generation_node_id: None,
            generation_root_id: None,
            delivery_completed_at: Some(writer::now()),
        });
        drop(observer);
        observation.flush().await?;
        let records = load_trace_values(trace.snapshot(i64::MAX).await?).await?;
        let markers: Vec<_> = records
            .iter()
            .filter_map(|record| record["payload"]["marker"].as_str())
            .collect();
        assert_eq!(markers, ["before-flush", "after-flush"]);
        let manifest = observation
            .inner
            .flight_recorder
            .for_run("trace-always-on")
            .expect("rolling trace manifest");
        assert_eq!(manifest.status, "complete");
        let debug_rows: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM observation_events WHERE kind IN ('wire','content','target_selected','trace_manifest_updated')").fetch_one(&pool).await?;
        assert_eq!(debug_rows, 0);
        observation.shutdown().await;
        pool.close().await;
        Ok(())
    }

    #[tokio::test]
    async fn historical_user_input_requires_received_prefix_evidence() -> anyhow::Result<()> {
        use stravia_runtime_contract::protocol::ir::{AiItem, MessageContent, Role, ToolCall};

        let directory = tempfile::tempdir()?;
        // 重启必须读到同一份历史。后台任务退出可释放内存库的最后一个连接。
        let pool = crate::test_db::migrated_sqlite_file_pool(directory.path()).await?;
        let observation = test_observation(&pool, directory.path(), false).await;
        let user = AiItem {
            role: Role::User,
            content: MessageContent::Text(std::sync::Arc::new("repeat preview-secret".into())),
            tool_calls: None,
            tool_call_id: None,
            meta: None,
        };
        let publish = |id: &str, input: &[AiItem]| {
            let run = test_run(&observation, id, facts(input.to_vec()));
            run.capture_user_input(input);
            run.capture_client_tool_results(input);
            run.protect_secrets(["preview-secret"]);
            run.publish_user_input();
            run.publish_user_input();
            run
        };
        let deliver = |run: &RunObserver, input: &[AiItem], id: &str| {
            let call = AiItem::function_call(ToolCall {
                id: id.into(),
                name: "probe".into(),
                arguments: "{}".into(),
                format: Default::default(),
            });
            run.record(RunEvent::ClientToolHandoff {
                tool_id: id.into(),
                name: "probe".into(),
                input: None,
            });
            run.observe_client_completion(input, std::slice::from_ref(&call), writer::now(), true);
            run.finish(RunOutcome {
                client_output_committed: true,
                delivery: None,
                delivery_completed_at: Some(writer::now()),
                status: "waiting_client".into(),
                terminal_reason: None,
                generation_node_id: None,
                generation_root_id: None,
            });
            call
        };
        let mut input = vec![user.clone()];
        let initial = publish("preview-initial", &input);
        let call = deliver(&initial, &input, "preview-call-1");
        observation.flush().await?;
        input.extend([
            call,
            AiItem::function_call_output("preview-call-1", serde_json::json!("ok")),
        ]);

        // This is a separate fork, despite returning the exact pending tool ID.
        let mut fork = input.clone();
        fork[0].content =
            MessageContent::Text(std::sync::Arc::new("changed prefix preview-secret".into()));
        let branch = publish("preview-fork", &fork);
        branch.finish(RunOutcome {
            client_output_committed: false,
            delivery: None,
            delivery_completed_at: None,
            status: "completed".into(),
            terminal_reason: None,
            generation_node_id: None,
            generation_root_id: None,
        });
        let continuation = publish("preview-continuation", &input);
        let call = deliver(&continuation, &input, "preview-call-2");
        observation.flush().await?;
        input.extend([
            call,
            AiItem::function_call_output("preview-call-2", serde_json::json!("ok")),
        ]);
        // Identical text is a new input when its canonical item follows history.
        input.push(user);
        for id in ["preview-failed", "preview-retry", "preview-second-retry"] {
            let failed = publish(id, &input);
            failed.finish(RunOutcome {
                client_output_committed: false,
                delivery: None,
                delivery_completed_at: None,
                status: "failed".into(),
                terminal_reason: Some("upstream_stream_error".into()),
                generation_node_id: None,
                generation_root_id: None,
            });
            observation.flush().await?;
        }
        let followup = publish("preview-followup", &input);
        let call = deliver(&followup, &input, "preview-call-3");
        observation.flush().await?;
        input.extend([
            call,
            AiItem::function_call_output("preview-call-3", serde_json::json!("ok")),
        ]);
        let continuation = publish("preview-followup-continuation", &input);
        deliver(&continuation, &input, "preview-call-4");
        observation.flush().await?;

        // Restart loses process-local input proofs. No Generation node exists
        // to rematerialize them, so the same input must conservatively survive.
        observation.shutdown().await;
        let observation = test_observation(&pool, directory.path(), false).await;
        let unknown = test_run(&observation, "preview-unavailable", facts(input.clone()));
        unknown.capture_user_input(&input);
        unknown.protect_secrets(["preview-secret"]);
        unknown.publish_user_input();
        observation.flush().await?;
        let events = replayed(&observation).await?;
        assert_eq!(
            runs_with(&events, "user_input_recorded"),
            [
                "preview-initial",
                "preview-fork",
                "preview-failed",
                "preview-unavailable"
            ]
        );
        for event in events_of(&events, None, "user_input_recorded") {
            assert!(
                event.payload["text"]
                    .as_str()
                    .unwrap()
                    .contains("preview-secret")
            );
        }
        let forest = observation.query_forest(Default::default()).await?;
        let mut queried_previews = Vec::new();
        for interaction in forest.roots.iter().flat_map(|root| &root.interactions) {
            let detail = observation
                .get_interaction(&interaction.id, Default::default())
                .await?
                .expect("persisted interaction");
            assert!(
                detail
                    .runs
                    .iter()
                    .all(|run| run.generation_parent_id.is_none())
            );
            for run in &detail.runs {
                for event in &run.events {
                    if event.kind == "user_input_recorded" {
                        queried_previews.push(run.id.clone());
                        assert!(event.payload.to_string().contains("preview-secret"));
                    }
                }
            }
        }
        queried_previews.sort();
        assert_eq!(
            queried_previews,
            [
                "preview-failed",
                "preview-fork",
                "preview-initial",
                "preview-unavailable"
            ]
        );
        observation.shutdown().await;
        pool.close().await;
        Ok(())
    }

    #[tokio::test]
    async fn user_input_keeps_every_large_text_block_whole() -> anyhow::Result<()> {
        use stravia_runtime_contract::protocol::ir::{AiItem, ContentBlock, MessageContent, Role};

        let directory = tempfile::tempdir()?;
        let pool = crate::test_db::migrated_sqlite_pool().await?;
        let observation = test_observation(&pool, directory.path(), false).await;
        let first = "密".repeat(3000);
        let second = "文".repeat(3000);
        let user = AiItem {
            role: Role::User,
            content: MessageContent::Blocks(vec![
                ContentBlock::Text {
                    text: std::sync::Arc::new(first.clone()),
                    cache_control: None,
                },
                ContentBlock::Text {
                    text: std::sync::Arc::new(second.clone()),
                    cache_control: None,
                },
            ]),
            tool_calls: None,
            tool_call_id: None,
            meta: None,
        };
        let run = test_run(
            &observation,
            "user-input-large-blocks",
            facts(vec![user.clone()]),
        );
        run.capture_user_input(std::slice::from_ref(&user));
        run.publish_user_input();
        run.finish(RunOutcome {
            client_output_committed: false,
            delivery: None,
            delivery_completed_at: None,
            status: "completed".into(),
            terminal_reason: None,
            generation_node_id: None,
            generation_root_id: None,
        });
        observation.flush().await?;
        let events = observation.inner.store.replay(0).await?;
        let input = events
            .iter()
            .find(|event| {
                event.run_id.as_deref() == Some("user-input-large-blocks")
                    && event.kind == "user_input_recorded"
            })
            .expect("完整输入事件");
        assert_eq!(input.payload["text"], format!("{first}\n{second}"));
        drop(run);
        observation.shutdown().await;
        pool.close().await;
        Ok(())
    }

    #[tokio::test]
    async fn credential_hit_coverage_requires_complete_publication() -> anyhow::Result<()> {
        let directory = tempfile::tempdir()?;
        let pool = crate::test_db::migrated_sqlite_pool().await?;
        let observation = test_observation(&pool, directory.path(), false).await;
        for id in ["restart", "lost", "complete"] {
            let run = test_run(&observation, id, facts(Vec::new()));
            let guard = run.publication_guard().unwrap();
            let discovery = |marker| {
                reuse_discovery(
                    Some(marker),
                    vec![locator("user_message", None, Some(true))],
                )
            };
            guard.credential_mappings_created(vec![discovery("a")]);
            observation.flush().await?;
            let seq = sqlx::query_scalar("SELECT sequence FROM observation_events WHERE run_id=? AND kind='credential_mappings_created'").bind(id).fetch_one(&pool).await?;
            let record = observation
                .credential_discovery_record(seq, 0)
                .await?
                .unwrap();
            let coverage = || observation.credential_field_coverage(&record, &record.hits[0]);
            if id == "restart" {
                observation.inner.store.recover_after_restart().await?;
                let state: (String,bool) = sqlx::query_as("SELECT r.status,i.observation_gap FROM inference_run_observations r JOIN interaction_observations i ON i.id=r.interaction_id WHERE r.id=?").bind(id).fetch_one(&pool).await?;
                assert_eq!(state, ("interrupted".into(), false));
                assert!(coverage().await?.is_none());
                continue;
            }
            run.finish(RunOutcome {
                client_output_committed: false,
                delivery: None,
                delivery_completed_at: None,
                status: "completed".into(),
                terminal_reason: None,
                generation_node_id: None,
                generation_root_id: None,
            });
            drop(run);
            observation.flush().await?;
            let finished: bool = sqlx::query_scalar("SELECT EXISTS(SELECT 1 FROM observation_events WHERE run_id=? AND kind='run_finished')").bind(id).fetch_one(&pool).await?;
            assert!(finished);
            assert!(coverage().await?.is_none(), "publication guard still live");
            guard.credential_mappings_reused(vec![discovery("b")]);
            observation.flush().await?;
            let remove_reuse = || async {
                let mut tx = pool.begin_write().await?;
                let result = sqlx::query("DELETE FROM observation_events WHERE run_id=? AND kind='credential_mappings_reused'").bind(id).execute(&mut *tx).await?;
                tx.commit().await?;
                assert_eq!(result.rows_affected(), 1);
                Ok::<_, anyhow::Error>(())
            };
            if id == "lost" {
                remove_reuse().await?;
            }
            drop(guard);
            observation.flush().await?;
            if id == "complete" {
                assert_eq!(coverage().await?.unwrap().len(), 2);
                let detail = observation
                    .get_interaction(&record.interaction_id, Default::default())
                    .await?
                    .unwrap();
                let events = &detail.runs[0].events;
                assert!(
                    events
                        .iter()
                        .any(|event| event.kind == "credential_mappings_created")
                );
                assert!(
                    events
                        .iter()
                        .all(|event| event.kind != "credential_publication_finished")
                );
                let page = observation
                    .get_interaction_events(
                        &record.interaction_id,
                        InteractionEventsQuery {
                            limit: Some(1),
                            ..Default::default()
                        },
                    )
                    .await?
                    .unwrap();
                let latest = &page.runs[0].events[0];
                assert_eq!(latest.kind, "credential_mappings_reused");
                assert_eq!(page.next_cursor, Some(latest.sequence));
                remove_reuse().await?;
            }
            assert!(coverage().await?.is_none(), "reuse missing");
        }
        observation.shutdown().await;
        pool.close().await;
        Ok(())
    }

    #[tokio::test]
    async fn credential_hit_events_bound_locators_without_losing_a_rule_source_pair()
    -> anyhow::Result<()> {
        let directory = tempfile::tempdir()?;
        let pool = crate::test_db::migrated_sqlite_pool().await?;
        let observation = test_observation(&pool, directory.path(), false).await;
        let run = test_run(&observation, "credential-hit-bounds", facts(Vec::new()));
        let locator =
            |source: &str, tool: Option<String>, latest: Option<bool>| CredentialLocator {
                rule_id: "github-pat".into(),
                source_type: source.into(),
                tool_id: tool,
                latest_input: latest,
            };
        let hit = |locators| CredentialDiscovery {
            rule_ids: vec!["github-pat".into()],
            source_types: vec![
                "tool_arguments".into(),
                "tool_result".into(),
                "user_message".into(),
            ],
            locators,
            omitted_locators: 0,
            marker: Some("<!--sr:abcdefghijklmnopqrstuvwxyzab-->".into()),
        };
        // 引擎按规则、来源、工具 ID 排序；上限截断不能先丢掉排在最后的来源。
        let mut replay: Vec<_> = (0..120)
            .map(|n| locator("tool_arguments", Some(format!("call-{n:03}")), None))
            .collect();
        replay.push(locator("tool_result", Some("call-000".into()), None));
        replay.push(locator("user_message", None, Some(true)));
        run.publication_guard()
            .expect("live run")
            .credential_mappings_reused(vec![hit(replay)]);
        // 内部 Agent 轮次的最后一条用户条目是平台构造的，不能被当作客户端的本次输入。
        run.for_agent_turn()
            .publication_guard()
            .expect("live run")
            .credential_mappings_created(vec![hit(vec![
                locator("user_message", None, Some(false)),
                locator("user_message", None, Some(true)),
            ])]);
        run.finish(RunOutcome {
            client_output_committed: false,
            delivery: None,
            delivery_completed_at: None,
            status: "completed".into(),
            terminal_reason: None,
            generation_node_id: None,
            generation_root_id: None,
        });
        observation.flush().await?;

        let events = replayed(&observation).await?;
        let payload = |kind: &str| {
            Ok::<_, anyhow::Error>(
                only_event(&events, Some("credential-hit-bounds"), kind)
                    .payload
                    .clone(),
            )
        };
        let reused = payload("credential_mappings_reused")?;
        let discovery = &reused["discoveries"][0];
        let locators = discovery["locators"].as_array().unwrap();
        assert_eq!(locators.len(), MAX_DISCOVERY_LOCATORS);
        assert_eq!(discovery["omitted_locators"], 122 - MAX_DISCOVERY_LOCATORS);
        assert!(
            locators
                .iter()
                .any(|item| item["source_type"] == "tool_result")
        );
        assert!(
            locators
                .iter()
                .any(|item| item["source_type"] == "user_message" && item["latest_input"] == true)
        );
        assert_eq!(
            discovery["marker"], "<!--sr:abcdefghijklmnopqrstuvwxyzab-->",
            "占位符对所有 Run 记录"
        );

        let created = payload("credential_mappings_created")?;
        let locators = created["discoveries"][0]["locators"].as_array().unwrap();
        assert_eq!(locators.len(), 1);
        assert_eq!(locators[0]["latest_input"], false);
        observation.shutdown().await;
        pool.close().await;
        Ok(())
    }

    #[tokio::test]
    async fn verified_parent_historical_user_preview_is_not_republished() -> anyhow::Result<()> {
        use stravia_runtime_contract::protocol::ir::{AiItem, MessageContent, Role, ToolCall};

        let directory = tempfile::tempdir()?;
        let pool = crate::test_db::migrated_sqlite_pool().await?;
        let observation = test_observation(&pool, directory.path(), false).await;
        let question = AiItem {
            role: Role::User,
            content: MessageContent::Text(std::sync::Arc::new("question".into())),
            tool_calls: None,
            tool_call_id: None,
            meta: None,
        };
        let parent = test_run(
            &observation,
            "preview-verified-parent",
            facts(vec![question.clone()]),
        );
        parent.capture_user_input(std::slice::from_ref(&question));
        parent.publish_user_input();
        parent.finish(RunOutcome {
            client_output_committed: true,
            delivery: None,
            delivery_completed_at: Some(writer::now()),
            status: "waiting_client".into(),
            terminal_reason: None,
            generation_node_id: Some("preview-verified-node".into()),
            generation_root_id: Some("preview-verified-node".into()),
        });
        observation.flush().await?;
        let mut input = vec![
            question.clone(),
            AiItem::function_call(ToolCall {
                id: "verified-call".into(),
                name: "probe".into(),
                arguments: "{}".into(),
                format: Default::default(),
            }),
            AiItem::function_call_output("verified-call", serde_json::json!("ok")),
        ];
        for (id, new_user) in [
            ("preview-verified-history", false),
            ("preview-verified-new-user", true),
        ] {
            if new_user {
                input.push(question.clone());
            }
            let mut admission = facts(input.clone());
            admission.generation_parent_id = Some("preview-verified-node".into());
            let child = test_run(&observation, id, admission);
            child.capture_user_input(&input);
            child.publish_user_input();
        }
        observation.flush().await?;
        let events = replayed(&observation).await?;
        assert_eq!(
            runs_with(&events, "user_input_recorded"),
            ["preview-verified-parent", "preview-verified-new-user"]
        );
        assert_eq!(
            only_event(&events, Some("preview-verified-history"), "run_admitted").payload["has_new_user"],
            false
        );
        observation.shutdown().await;
        pool.close().await;
        Ok(())
    }

    /// 客户端超过图片预算后会把较早工具结果里的截图删掉再回放整段历史；Generation 父项
    /// 因此退回更早祖先，增量里重新带上已展示过的提醒。该提醒不是新的用户输入。
    #[tokio::test]
    async fn client_image_budget_rewrite_does_not_republish_historical_user_preview()
    -> anyhow::Result<()> {
        use stravia_runtime_contract::protocol::ir::{AiItem, MessageContent, Role, ToolCall};

        let directory = tempfile::tempdir()?;
        let pool = crate::test_db::migrated_sqlite_pool().await?;
        let observation = test_observation(&pool, directory.path(), false).await;
        let user = |text: &str| AiItem {
            role: Role::User,
            content: MessageContent::Text(std::sync::Arc::new(text.into())),
            tool_calls: None,
            tool_call_id: None,
            meta: None,
        };
        let call = |id: &str| {
            AiItem::function_call(ToolCall {
                id: id.into(),
                name: "probe".into(),
                arguments: "{}".into(),
                format: Default::default(),
            })
        };
        let screenshot = |id: &str| {
            AiItem::function_call_output(
                id,
                serde_json::json!([
                    {"type": "input_text", "text": "screenshot"},
                    {"type": "input_image", "image_url": "data:image/png;base64,AAAA"},
                ]),
            )
        };
        let publish = |id: &str, input: &[AiItem], parent: &str| {
            let mut admission = facts(input.to_vec());
            admission.generation_parent_id = Some(parent.into());
            let run = test_run(&observation, id, admission);
            run.capture_user_input(input);
            run.capture_client_tool_results(input);
            run.publish_user_input();
            run
        };
        let deliver = |run: &RunObserver, input: &[AiItem], call: &AiItem, node: Option<&str>| {
            run.record(RunEvent::ClientToolHandoff {
                tool_id: call.tool_calls.as_ref().unwrap()[0].id.to_string(),
                name: "probe".into(),
                input: None,
            });
            run.observe_client_completion(input, std::slice::from_ref(call), writer::now(), true);
            run.finish(RunOutcome {
                client_output_committed: true,
                delivery: None,
                delivery_completed_at: Some(writer::now()),
                status: "waiting_client".into(),
                terminal_reason: None,
                generation_node_id: node.map(str::to_owned),
                generation_root_id: node.map(str::to_owned),
            });
        };

        let root_input = vec![user("task")];
        let root = test_run(&observation, "image-root", facts(root_input.clone()));
        root.capture_user_input(&root_input);
        root.publish_user_input();
        deliver(&root, &root_input, &call("call-1"), Some("image-root-node"));
        observation.flush().await?;

        // 提醒位于第一轮工具结果之后，是真实的新用户输入。
        let mut input = vec![
            user("task"),
            call("call-1"),
            screenshot("call-1"),
            user("reminder"),
        ];
        let reminded = publish("image-reminded", &input, "image-root-node");
        deliver(&reminded, &input, &call("call-2"), None);
        observation.flush().await?;

        // 客户端删掉 call-1 的截图，Generation 父项仍落在更早的 root。
        input[2] = AiItem::function_call_output("call-1", serde_json::json!("screenshot"));
        input.extend([call("call-2"), screenshot("call-2")]);
        let rewritten = publish("image-rewritten", &input, "image-root-node");
        rewritten.finish(RunOutcome {
            client_output_committed: false,
            delivery: None,
            delivery_completed_at: None,
            status: "completed".into(),
            terminal_reason: None,
            generation_node_id: None,
            generation_root_id: None,
        });
        observation.flush().await?;

        let events = replayed(&observation).await?;
        assert_eq!(
            runs_with(&events, "user_input_recorded"),
            ["image-root", "image-reminded"]
        );
        assert_eq!(
            only_event(&events, Some("image-rewritten"), "run_admitted").payload["has_new_user"],
            false
        );
        observation.shutdown().await;
        pool.close().await;
        Ok(())
    }

    #[tokio::test]
    async fn only_root_run_input_becomes_the_recovery_input() -> anyhow::Result<()> {
        let directory = tempfile::tempdir()?;
        let pool = crate::test_db::migrated_sqlite_pool().await?;
        let at = writer::now();
        let store = store::ObservationStore::Sqlite(
            pool.clone(),
            crate::flight_recorder::FlightRecorderEngine::new(directory.path().to_path_buf(), 7)?,
        );
        for (id, parent, offset) in [("initial", None, 0), ("child", Some("initial"), 1)] {
            store
                .admit(store::Admission {
                    metadata: None,
                    start: &RunStart {
                        id: id.into(),
                        principal: "test".into(),
                        api_key_id: None,
                        api_key_name: None,
                        route_id: "route".into(),
                        model_display_name: None,
                        ingress_protocol: "openai".into(),
                    },
                    interaction_id: "historical",
                    generation_root_id: Some("historical"),
                    generation_parent_id: parent,
                    has_new_user: false,
                    ingress_received_at: at + offset,
                    parent_run_id: parent,
                    parent_interaction_id: None,
                    debug_enabled: false,
                    inferred_retry: false,
                    grouping_reason: "exact_parent",
                    diagnostic_source_run_id: None,
                    interrupt_parent: false,
                    follow_ups: &[],
                    now: at + offset,
                })
                .await?;
        }
        let initial = store
            .persist_user_input("historical", "initial", &["first input".to_owned()], at)
            .await?
            .expect("初始 Run 输入事件");
        let child = store
            .persist_user_input(
                "historical",
                "child",
                &["follow-up".to_owned(), "input".to_owned()],
                at + 1,
            )
            .await?
            .expect("子 Run 输入事件");
        assert!(initial.sequence < child.sequence);
        let input_sequence: Option<i64> = sqlx::query_scalar(
            "SELECT input_sequence FROM interaction_observations WHERE id='historical'",
        )
        .fetch_one(&pool)
        .await?;
        assert_eq!(input_sequence, Some(initial.sequence));
        let inputs: Vec<(String, String)> = store
            .replay(0)
            .await?
            .into_iter()
            .filter(|event| event.kind == "user_input_recorded")
            .map(|event| {
                (
                    event.run_id.unwrap_or_default(),
                    event.payload["text"]
                        .as_str()
                        .unwrap_or_default()
                        .to_owned(),
                )
            })
            .collect();
        assert_eq!(
            inputs,
            [
                ("initial".to_owned(), "first input".to_owned()),
                ("child".to_owned(), "follow-up\ninput".to_owned()),
            ]
        );
        pool.close().await;
        Ok(())
    }

    fn stored_json(value: Value) -> anyhow::Result<Vec<u8>> {
        crate::storage_codec::encode(serde_json::to_string(&value)?.as_bytes().into())
    }

    fn credential_payload(
        kind: &str,
        discoveries: Value,
        omitted: usize,
    ) -> anyhow::Result<Vec<u8>> {
        let mut payload = json!({"kind": kind, "discoveries": discoveries});
        if omitted > 0 {
            payload["omitted_discoveries"] = omitted.into();
        }
        stored_json(payload)
    }

    fn rule_locator(
        rule_id: &str,
        source_type: &str,
        tool_id: Option<&str>,
        latest_input: Option<bool>,
    ) -> CredentialLocator {
        CredentialLocator {
            rule_id: rule_id.into(),
            source_type: source_type.into(),
            tool_id: tool_id.map(str::to_owned),
            latest_input,
        }
    }

    fn locator(
        source_type: &str,
        tool_id: Option<&str>,
        latest_input: Option<bool>,
    ) -> CredentialLocator {
        rule_locator("rule-a", source_type, tool_id, latest_input)
    }

    async fn reuse_row_count(store: &store::ObservationStore, marker: &str) -> anyhow::Result<i64> {
        Ok(match store {
            store::ObservationStore::Sqlite(pool, _) => {
                sqlx::query_scalar("SELECT COUNT(*) FROM credential_mapping_reuses WHERE marker=?")
                    .bind(marker)
                    .fetch_one(pool)
                    .await?
            }
            store::ObservationStore::Postgres(pool, _) => {
                sqlx::query_scalar("SELECT COUNT(*) FROM credential_mapping_reuses WHERE marker=$1")
                    .bind(marker)
                    .fetch_one(pool)
                    .await?
            }
        })
    }

    /// 走与写入路径相同的登记辅助函数，避免测试复制生产 SQL。
    async fn register_reuses(
        observations: &store::ObservationStore,
        interaction_id: &str,
        run_id: Option<&str>,
        occurred_at: i64,
        discoveries: &[CredentialDiscovery],
    ) -> anyhow::Result<()> {
        match observations {
            store::ObservationStore::Sqlite(pool, _) => {
                let mut tx = pool.begin_write().await?;
                store::upsert_credential_mapping_reuses_sqlite(
                    &mut tx,
                    interaction_id,
                    run_id,
                    occurred_at,
                    discoveries,
                )
                .await?;
                tx.commit().await?;
            }
            store::ObservationStore::Postgres(pool, _) => {
                let mut tx = pool.begin().await?;
                store::upsert_credential_mapping_reuses_postgres(
                    &mut tx,
                    interaction_id,
                    run_id,
                    occurred_at,
                    discoveries,
                )
                .await?;
                tx.commit().await?;
            }
        }
        Ok(())
    }

    // PG18 的 run 和事件随交互归属日分区；测试保留固定的事件序号以验证游标与定位。
    const PG_CREDENTIAL_INTERACTION:&str = "INSERT INTO interaction_observations
        (partition_day,id,principal,api_key_name,root_id,root_run_id,first_route_id,status,started_at,last_active_at,observation_gap)
        VALUES ((to_timestamp($8::bigint/1000.0) AT TIME ZONE 'UTC')::date,$1,$2,$3,$4,$5,$6,$7,to_timestamp($8::bigint/1000.0),to_timestamp($9::bigint/1000.0),$10)";
    const PG_CREDENTIAL_RUN:&str = "INSERT INTO inference_run_observations
        (partition_day,id,interaction_id,ingress_protocol,route_id,status,debug_enabled,started_at,last_active_at)
        VALUES ((SELECT partition_day FROM interaction_observations WHERE id=$2),$1,$2,$3,$4,$5,$6,to_timestamp($7::bigint/1000.0),to_timestamp($8::bigint/1000.0))";
    const PG_CREDENTIAL_EVENT:&str = "INSERT INTO observation_events
        (partition_day,sequence,occurred_at,interaction_id,run_id,kind,attrs,tool_id) OVERRIDING SYSTEM VALUE
        VALUES (CASE WHEN $3::text IS NULL THEN (to_timestamp($2::bigint/1000.0) AT TIME ZONE 'UTC')::date
                     ELSE (SELECT partition_day FROM interaction_observations WHERE id=$3) END,
                $1,to_timestamp($2::bigint/1000.0),$3,$4,$5,$6,$7)";

    async fn seed_credential_discoveries(
        store: &store::ObservationStore,
        now: i64,
    ) -> anyhow::Result<()> {
        let interactions = ["first", "second", "tied", "expired-newer"];
        let events = vec![
            (
                1,
                Some("first"),
                Some("run-1"),
                "credential_mappings_created",
                now - 30,
                credential_payload(
                    "credential_mappings_created",
                    json!([
                        {
                            "rule_ids": ["rule-a"],
                            "source_types": ["user_message"],
                            "locators": [
                                {"rule_id": "rule-a", "source_type": "user_message", "latest_input": false}
                            ],
                            "marker": "m-first"
                        },
                        {
                            "rule_ids": ["rule-c", "rule-b"],
                            "source_types": ["tool_result"],
                            "locators": [
                                {"rule_id": "rule-b", "source_type": "tool_result", "tool_id": "call-1"}
                            ],
                            "omitted_locators": 2,
                            "marker": "m-first-2"
                        }
                    ]),
                    0,
                )?,
            ),
            (
                2,
                Some("second"),
                None,
                "credential_mappings_created",
                now - 20,
                credential_payload(
                    "credential_mappings_created",
                    json!([{"rule_ids": ["rule-d"], "source_types": ["tool_result"]}]),
                    0,
                )?,
            ),
            (
                3,
                Some("first"),
                None,
                "credential_mappings_created",
                now - 10,
                credential_payload(
                    "credential_mappings_created",
                    json!([{"rule_ids": ["rule-e"], "source_types": ["system"], "marker": ""}]),
                    0,
                )?,
            ),
            // 未归属交互的发现不进入列表。
            (
                4,
                None,
                None,
                "credential_mappings_created",
                now,
                credential_payload(
                    "credential_mappings_created",
                    json!([{"rule_ids": ["internal-rule"], "source_types": ["system_history"]}]),
                    0,
                )?,
            ),
            // 同一事件内的位置去重后按规则、来源、工具排序。
            (
                5,
                Some("tied"),
                None,
                "credential_mappings_created",
                now - 10,
                credential_payload(
                    "credential_mappings_created",
                    json!([{
                        "rule_ids": ["custom.rule-f", "custom.rule-f"],
                        "source_types": ["tool_result"],
                        "locators": [
                            {"rule_id": "custom.rule-f", "source_type": "tool_result", "tool_id": "b"},
                            {"rule_id": "custom.rule-f", "source_type": "tool_result", "tool_id": "a"},
                            {"rule_id": "custom.rule-f", "source_type": "tool_result", "tool_id": "b"}
                        ],
                        "marker": "m-tied"
                    }]),
                    0,
                )?,
            ),
            (
                6,
                Some("expired-newer"),
                None,
                "credential_mappings_created",
                now - 40,
                credential_payload(
                    "credential_mappings_created",
                    json!([{"rule_ids": ["rule-live"], "source_types": ["user_message"]}]),
                    0,
                )?,
            ),
            (
                8,
                Some("first"),
                Some("run-1"),
                "credential_mappings_reused",
                now - 5,
                credential_payload(
                    "credential_mappings_reused",
                    json!([{
                        "rule_ids": ["rule-a", "rule-b"],
                        "source_types": ["user_message", "tool_result"],
                        "locators": [
                            {"rule_id": "rule-a", "source_type": "user_message", "latest_input": false},
                            {"rule_id": "rule-b", "source_type": "tool_result", "tool_id": "call-1"}
                        ],
                        "marker": "m-first"
                    }]),
                    0,
                )?,
            ),
            (
                9,
                Some("second"),
                None,
                "credential_mappings_reused",
                now - 2,
                credential_payload(
                    "credential_mappings_reused",
                    json!([{
                        "rule_ids": ["rule-a"],
                        "source_types": ["user_message"],
                        "locators": [
                            {"rule_id": "rule-a", "source_type": "user_message", "latest_input": false}
                        ],
                        "marker": "m-first"
                    }]),
                    0,
                )?,
            ),
            (
                10,
                Some("first"),
                Some("run-1"),
                "credential_mappings_reused",
                now - 1,
                credential_payload(
                    "credential_mappings_reused",
                    json!([{
                        "rule_ids": ["rule-a", "rule-b", "rule-c"],
                        "source_types": ["user_message", "tool_result"],
                        "locators": [
                            {"rule_id": "rule-a", "source_type": "user_message", "latest_input": false},
                            {"rule_id": "rule-b", "source_type": "tool_result", "tool_id": "call-1"},
                            {"rule_id": "rule-c", "source_type": "tool_result", "tool_id": "call-2"}
                        ],
                        "marker": "m-first"
                    }]),
                    0,
                )?,
            ),
            (
                11,
                Some("tied"),
                None,
                "credential_mappings_reused",
                now - 3,
                credential_payload(
                    "credential_mappings_reused",
                    json!([{
                        "rule_ids": ["custom.rule-f"],
                        "source_types": ["tool_result"],
                        "locators": [
                            {"rule_id": "custom.rule-f", "source_type": "tool_result", "tool_id": "a"}
                        ],
                        "marker": "m-tied"
                    }]),
                    0,
                )?,
            ),
            // 其他占位符不是该映射的复用。
            (
                12,
                Some("first"),
                Some("run-1"),
                "credential_mappings_reused",
                now,
                credential_payload(
                    "credential_mappings_reused",
                    json!([{
                        "rule_ids": ["rule-a"],
                        "source_types": ["user_message"],
                        "locators": [
                            {"rule_id": "rule-a", "source_type": "user_message", "latest_input": false}
                        ],
                        "marker": "other"
                    }]),
                    0,
                )?,
            ),
            // 非发现事件既不产生行，也不参与复用。
            (
                13,
                Some("first"),
                None,
                "run_admitted",
                now - 5,
                stored_json(json!({"status": "running"}))?,
            ),
            // 超出每事件上限的 discovery 不产生行，也不再统计。
            (
                16,
                Some("first"),
                None,
                "credential_mappings_created",
                now - 15,
                credential_payload(
                    "credential_mappings_created",
                    json!([{
                        "rule_ids": ["rule-g"],
                        "source_types": ["tool_result"],
                        "locators": [
                            {"rule_id": "rule-g", "source_type": "tool_result", "tool_id": "call-9"}
                        ],
                        "marker": "m-omitted"
                    }]),
                    5,
                )?,
            ),
        ];
        // 复用事件在写入时登记；这里用同一生产辅助函数补齐登记行，读取侧只查登记表。
        let mut registrations = Vec::new();
        for (_, interaction, run_id, kind, occurred_at, payload) in &events {
            if *kind == "credential_mappings_reused" {
                let payload: Value =
                    serde_json::from_slice(&crate::storage_codec::decode(payload)?)?;
                registrations.push((
                    interaction.expect("seeded reuse belongs to an interaction"),
                    *run_id,
                    *occurred_at,
                    serde_json::from_value::<Vec<CredentialDiscovery>>(
                        payload["discoveries"].clone(),
                    )?,
                ));
            }
        }
        match store {
            store::ObservationStore::Sqlite(pool, _) => {
                let mut connection = pool.begin_write().await?;
                for id in interactions {
                    sqlx::query("INSERT INTO interaction_observations(id,principal,api_key_name,root_id,root_run_id,first_route_id,status,started_at,last_active_at,observation_gap) VALUES (?,?,?,?,?,?,?,?,?,?)")
                        .bind(id).bind("api-key:test").bind("测试 API Key").bind(id).bind(id)
                        .bind("test-route").bind("completed").bind(now - 100).bind(now - 50)
                        .bind(false).execute(&mut *connection).await?;
                }
                for run in ["run-1", "run-2"] {
                    sqlx::query("INSERT INTO inference_run_observations(id,interaction_id,ingress_protocol,route_id,status,debug_enabled,started_at,last_active_at) VALUES (?,?,?,?,?,?,?,?)")
                        .bind(run).bind("first").bind("test").bind("test-route")
                        .bind("completed").bind(false).bind(now - 100).bind(now - 50)
                        .execute(&mut *connection).await?;
                }
                for (sequence, interaction, run_id, kind, occurred_at, payload) in events {
                    sqlx::query("INSERT INTO observation_events(sequence,occurred_at,interaction_id,run_id,kind,attrs) VALUES (?,?,?,?,?,?)")
                        .bind(sequence).bind(occurred_at).bind(interaction).bind(run_id)
                        .bind(kind).bind(payload).execute(&mut *connection).await?;
                }
                connection.commit().await?;
            }
            store::ObservationStore::Postgres(pool, _) => {
                for id in interactions {
                    sqlx::query(PG_CREDENTIAL_INTERACTION)
                        .bind(id)
                        .bind("api-key:test")
                        .bind("测试 API Key")
                        .bind(id)
                        .bind(id)
                        .bind("test-route")
                        .bind("completed")
                        .bind(now - 100)
                        .bind(now - 50)
                        .bind(false)
                        .execute(pool)
                        .await?;
                }
                for run in ["run-1", "run-2"] {
                    sqlx::query(PG_CREDENTIAL_RUN)
                        .bind(run)
                        .bind("first")
                        .bind("test")
                        .bind("test-route")
                        .bind("completed")
                        .bind(false)
                        .bind(now - 100)
                        .bind(now - 50)
                        .execute(pool)
                        .await?;
                }
                for (sequence, interaction, run_id, kind, occurred_at, payload) in events {
                    sqlx::query(PG_CREDENTIAL_EVENT)
                        .bind(sequence)
                        .bind(occurred_at)
                        .bind(interaction)
                        .bind(run_id)
                        .bind(kind)
                        .bind(payload)
                        .bind(None::<&str>)
                        .execute(pool)
                        .await?;
                }
            }
        }
        for (interaction, run_id, occurred_at, discoveries) in &registrations {
            register_reuses(store, interaction, *run_id, *occurred_at, discoveries).await?;
        }
        Ok(())
    }

    /// 引用正文的事件播种项：正文经共享内容存储登记，事件行只带内容引用。
    struct ContentEventSeed<'a> {
        sequence: i64,
        interaction: &'a str,
        run_id: Option<&'a str>,
        kind: &'a str,
        occurred_at: i64,
        tool_id: Option<&'a str>,
        text: &'a str,
    }

    async fn seed_content_events(
        store: &store::ObservationStore,
        seeds: &[ContentEventSeed<'_>],
    ) -> anyhow::Result<()> {
        match store {
            store::ObservationStore::Sqlite(pool, _) => {
                for seed in seeds {
                    let mut tx = pool.begin_write().await?;
                    let principal: String = sqlx::query_scalar(
                        "SELECT principal FROM interaction_observations WHERE id=?",
                    )
                    .bind(seed.interaction)
                    .fetch_one(&mut *tx)
                    .await?;
                    let mut contents = [content_refs::text_content(seed.text)];
                    let ids =
                        content_refs::intern_sqlite(&mut tx, &principal, &mut contents).await?;
                    sqlx::query("INSERT INTO observation_events(sequence,occurred_at,interaction_id,run_id,kind,tool_id) VALUES (?,?,?,?,?,?)")
                        .bind(seed.sequence).bind(seed.occurred_at).bind(seed.interaction)
                        .bind(seed.run_id).bind(seed.kind).bind(seed.tool_id)
                        .execute(&mut *tx).await?;
                    if let Some(tool_id) = seed.tool_id {
                        sqlx::query("INSERT INTO observation_event_contents(sequence,ordinal,tool_id,is_error,content_id) VALUES (?,0,?,0,?)")
                            .bind(seed.sequence).bind(tool_id).bind(ids[0])
                            .execute(&mut *tx).await?;
                    } else {
                        sqlx::query("INSERT INTO observation_event_contents(sequence,ordinal,content_id) VALUES (?,0,?)")
                            .bind(seed.sequence).bind(ids[0])
                            .execute(&mut *tx).await?;
                    }
                    tx.commit().await?;
                }
            }
            store::ObservationStore::Postgres(pool, _) => {
                for seed in seeds {
                    let mut tx = pool.begin().await?;
                    let principal: String = sqlx::query_scalar(
                        "SELECT principal FROM interaction_observations WHERE id=$1",
                    )
                    .bind(seed.interaction)
                    .fetch_one(&mut *tx)
                    .await?;
                    let mut contents = [content_refs::text_content(seed.text)];
                    let ids =
                        content_refs::intern_postgres(&mut tx, &principal, &mut contents).await?;
                    sqlx::query("INSERT INTO observation_events(partition_day,sequence,occurred_at,interaction_id,run_id,kind,tool_id,content_ids,tool_ids,tool_is_errors)
                        OVERRIDING SYSTEM VALUE VALUES ((SELECT partition_day FROM interaction_observations WHERE id=$3),$1,to_timestamp($2::bigint/1000.0),$3,$4,$5,$6,$7,
                            CASE WHEN $6::text IS NOT NULL THEN ARRAY[$6] END, CASE WHEN $6 IS NOT NULL THEN ARRAY[false] END)")
                        .bind(seed.sequence).bind(seed.occurred_at).bind(seed.interaction)
                        .bind(seed.run_id).bind(seed.kind).bind(seed.tool_id).bind(ids)
                        .execute(&mut *tx).await?;
                    tx.commit().await?;
                }
            }
        }
        Ok(())
    }

    async fn seed_credential_details(
        store: &store::ObservationStore,
        now: i64,
    ) -> anyhow::Result<()> {
        let events = vec![
            (
                17,
                Some("first"),
                None,
                "platform_tool_finished",
                now - 60,
                stored_json(json!({"content": null}))?,
            ),
            (
                18,
                Some("first"),
                None,
                "client_tool_handoff",
                now - 59,
                stored_json(json!({"name": "client_tool", "input": "handoff input"}))?,
            ),
            (
                19,
                Some("first"),
                None,
                "platform_tool_finished",
                now - 58,
                stored_json(json!({"content": "finished content"}))?,
            ),
            (
                20,
                Some("first"),
                None,
                "platform_tool_started",
                now - 57,
                stored_json(json!({"name": "read_file", "input": {"path": "/tmp/x"}}))?,
            ),
            (
                23,
                Some("first"),
                Some("run-1"),
                "credential_mappings_created",
                now - 1,
                credential_payload(
                    "credential_mappings_created",
                    json!([{
                        "rule_ids": ["rule-a"],
                        "source_types": ["user_message"],
                        "locators": [
                            {"rule_id": "rule-a", "source_type": "user_message", "latest_input": true}
                        ],
                        "marker": "m-input"
                    }]),
                    0,
                )?,
            ),
            (
                24,
                Some("first"),
                Some("run-2"),
                "credential_mappings_created",
                now - 1,
                credential_payload(
                    "credential_mappings_created",
                    json!([{
                        "rule_ids": ["rule-a"],
                        "source_types": ["user_message"],
                        "locators": [
                            {"rule_id": "rule-a", "source_type": "user_message", "latest_input": true}
                        ],
                        "marker": "m-input-2"
                    }]),
                    0,
                )?,
            ),
            (
                25,
                Some("first"),
                None,
                "credential_mappings_created",
                now - 1,
                credential_payload(
                    "credential_mappings_created",
                    json!([{
                        "rule_ids": ["rule-a"],
                        "source_types": ["tool_arguments"],
                        "locators": [
                            {"rule_id": "rule-a", "source_type": "tool_arguments", "tool_id": "call-1"}
                        ]
                    }]),
                    0,
                )?,
            ),
            (
                26,
                Some("first"),
                None,
                "credential_mappings_created",
                now - 1,
                credential_payload(
                    "credential_mappings_created",
                    json!([{
                        "rule_ids": ["rule-a"],
                        "source_types": ["tool_result"],
                        "locators": [
                            {"rule_id": "rule-a", "source_type": "tool_result", "tool_id": "call-1"}
                        ]
                    }]),
                    0,
                )?,
            ),
            (
                27,
                Some("first"),
                None,
                "credential_mappings_created",
                now - 1,
                credential_payload(
                    "credential_mappings_created",
                    json!([{
                        "rule_ids": ["rule-a"],
                        "source_types": ["tool_result"],
                        "locators": [
                            {"rule_id": "rule-a", "source_type": "tool_result", "tool_id": "call-2"}
                        ]
                    }]),
                    0,
                )?,
            ),
            (
                28,
                Some("first"),
                None,
                "credential_mappings_created",
                now - 1,
                credential_payload(
                    "credential_mappings_created",
                    json!([{
                        "rule_ids": ["rule-a"],
                        "source_types": ["user_message"],
                        "locators": [
                            {"rule_id": "rule-a", "source_type": "user_message", "latest_input": false}
                        ]
                    }]),
                    0,
                )?,
            ),
            // 工具事件在更早的 Interaction，同 principal 且 sequence 不晚于创建事件时仍可取到。
            (
                29,
                Some("second"),
                None,
                "credential_mappings_created",
                now - 1,
                credential_payload(
                    "credential_mappings_created",
                    json!([{
                        "rule_ids": ["rule-a"],
                        "source_types": ["tool_result"],
                        "locators": [
                            {"rule_id": "rule-a", "source_type": "tool_result", "tool_id": "call-1"}
                        ]
                    }]),
                    0,
                )?,
            ),
            (
                30,
                Some("first"),
                None,
                "credential_mappings_created",
                now - 1,
                credential_payload(
                    "credential_mappings_created",
                    json!([{
                        "rule_ids": ["rule-a"],
                        "source_types": ["tool_result"],
                        "locators": [
                            {"rule_id": "rule-a", "source_type": "tool_result", "tool_id": "call-3"}
                        ]
                    }]),
                    0,
                )?,
            ),
            (
                31,
                Some("first"),
                None,
                "credential_mappings_created",
                now - 1,
                credential_payload(
                    "credential_mappings_created",
                    json!([{
                        "rule_ids": ["rule-a"],
                        "source_types": ["tool_arguments"],
                        "locators": [
                            {"rule_id": "rule-a", "source_type": "tool_arguments", "tool_id": "call-4"}
                        ]
                    }]),
                    0,
                )?,
            ),
            (
                32,
                Some("first"),
                None,
                "credential_mappings_created",
                now - 1,
                credential_payload(
                    "credential_mappings_created",
                    json!([{
                        "rule_ids": ["rule-a"],
                        "source_types": ["tool_result"],
                        "locators": [
                            {"rule_id": "rule-a", "source_type": "tool_result", "tool_id": "call-5"}
                        ]
                    }]),
                    0,
                )?,
            ),
            // 本 Run 没有用户输入，且同 Interaction 此前也没有。
            (
                35,
                Some("tied"),
                None,
                "credential_mappings_created",
                now - 1,
                credential_payload(
                    "credential_mappings_created",
                    json!([{
                        "rule_ids": ["rule-a"],
                        "source_types": ["user_message"],
                        "locators": [
                            {"rule_id": "rule-a", "source_type": "user_message", "latest_input": true}
                        ]
                    }]),
                    0,
                )?,
            ),
        ];
        // 正文落在共享内容存储，事件行只带引用；用生产的内容登记函数播种。
        let content_events = [
            ContentEventSeed {
                sequence: 21,
                interaction: "first",
                run_id: None,
                kind: "client_tool_result",
                occurred_at: now - 56,
                tool_id: Some("call-1"),
                text: "secret in result",
            },
            ContentEventSeed {
                sequence: 22,
                interaction: "first",
                run_id: Some("run-1"),
                kind: "user_input_recorded",
                occurred_at: now - 55,
                tool_id: None,
                text: "latest user input",
            },
            // 创建事件之后的输入不能被当成此前输入。
            ContentEventSeed {
                sequence: 38,
                interaction: "tied",
                run_id: None,
                kind: "user_input_recorded",
                occurred_at: now,
                tool_id: None,
                text: "later preview",
            },
        ];
        let handoff_tool = |sequence: i64| match sequence {
            17 => Some("call-5"),
            18 => Some("call-4"),
            19 => Some("call-3"),
            20 => Some("call-1"),
            _ => None,
        };
        match store {
            store::ObservationStore::Sqlite(pool, _) => {
                let mut connection = pool.begin_write().await?;
                for (sequence, interaction, run_id, kind, occurred_at, payload) in events {
                    sqlx::query("INSERT INTO observation_events(sequence,occurred_at,interaction_id,run_id,kind,attrs,tool_id) VALUES (?,?,?,?,?,?,?)")
                        .bind(sequence).bind(occurred_at).bind(interaction).bind(run_id)
                        .bind(kind).bind(payload).bind(handoff_tool(sequence)).execute(&mut *connection).await?;
                }
                connection.commit().await?;
            }
            store::ObservationStore::Postgres(pool, _) => {
                for (sequence, interaction, run_id, kind, occurred_at, payload) in events {
                    sqlx::query(PG_CREDENTIAL_EVENT)
                        .bind(sequence)
                        .bind(occurred_at)
                        .bind(interaction)
                        .bind(run_id)
                        .bind(kind)
                        .bind(payload)
                        .bind(handoff_tool(sequence))
                        .execute(pool)
                        .await?;
                }
            }
        }
        seed_content_events(store, &content_events).await?;
        Ok(())
    }

    async fn hit_context(
        store: &store::ObservationStore,
        sequence: i64,
        index: usize,
    ) -> anyhow::Result<super::CredentialDiscoveryHitContext> {
        let record = store
            .credential_discovery_record(sequence, index)
            .await?
            .expect("discovery record exists");
        assert_eq!(record.hits.len(), 1);
        store
            .credential_discovery_hit_context(&record, &record.hits[0])
            .await
    }

    async fn assert_credential_discovery_contract(
        store: &store::ObservationStore,
        now: i64,
    ) -> anyhow::Result<()> {
        let all = store
            .credential_discoveries(CredentialDiscoveryQuery {
                limit: Some(20),
                ..Default::default()
            })
            .await?;
        assert!(all.next_cursor.is_none());
        let ids: Vec<_> = all.items.iter().map(|item| item.id.as_str()).collect();
        assert_eq!(ids, ["16.0", "6.0", "5.0", "3.0", "2.0", "1.1", "1.0"]);

        let omitted = &all.items[0];
        assert_eq!(omitted.interaction_id, "first");
        assert_eq!(omitted.created_at, now - 15);
        assert_eq!(omitted.run_id, None);
        assert_eq!(omitted.api_key_name.as_deref(), Some("测试 API Key"));
        assert_eq!(omitted.rule_ids, ["rule-g"]);
        assert_eq!(omitted.rule_sets, ["builtin"]);
        assert_eq!(omitted.hits.len(), 1);
        assert_eq!(omitted.omitted_hits, 0);
        assert!(omitted.linkable);
        let serialized = serde_json::to_value(omitted)?;
        assert!(serialized.get("omitted_discoveries").is_none());
        assert!(serialized.get("status").is_none());
        assert!(serialized.get("new_credential_count").is_none());

        let expired_newer = &all.items[1];
        assert_eq!(expired_newer.interaction_id, "expired-newer");
        assert_eq!(expired_newer.created_at, now - 40);
        assert_eq!(expired_newer.rule_ids, ["rule-live"]);
        assert_eq!(
            expired_newer.hits,
            [CredentialDiscoveryHit {
                rule_id: "rule-live".into(),
                source_type: "user_message".into(),
                tool_id: None,
                latest_input: None,
            }]
        );
        assert!(!expired_newer.linkable);

        let tied = &all.items[2];
        assert_eq!(tied.interaction_id, "tied");
        assert_eq!(tied.rule_ids, ["custom.rule-f"]);
        assert_eq!(tied.rule_sets, ["custom"]);
        assert_eq!(
            tied.hits,
            [
                CredentialDiscoveryHit {
                    rule_id: "custom.rule-f".into(),
                    source_type: "tool_result".into(),
                    tool_id: Some("a".into()),
                    latest_input: None,
                },
                CredentialDiscoveryHit {
                    rule_id: "custom.rule-f".into(),
                    source_type: "tool_result".into(),
                    tool_id: Some("b".into()),
                    latest_input: None,
                },
            ]
        );
        assert!(tied.linkable);

        let unlinkable = &all.items[3];
        assert_eq!(unlinkable.interaction_id, "first");
        assert_eq!(unlinkable.created_at, now - 10);
        assert_eq!(unlinkable.rule_ids, ["rule-e"]);
        assert!(!unlinkable.linkable);

        let synthesized = &all.items[4];
        assert_eq!(synthesized.interaction_id, "second");
        assert_eq!(synthesized.created_at, now - 20);
        assert_eq!(synthesized.rule_sets, ["builtin"]);
        assert_eq!(
            synthesized.hits,
            [CredentialDiscoveryHit {
                rule_id: "rule-d".into(),
                source_type: "tool_result".into(),
                tool_id: None,
                latest_input: None,
            }]
        );
        assert!(!synthesized.linkable);

        let second = &all.items[5];
        assert_eq!(second.interaction_id, "first");
        assert_eq!(second.created_at, now - 30);
        assert_eq!(second.run_id.as_deref(), Some("run-1"));
        assert_eq!(second.rule_ids, ["rule-b", "rule-c"]);
        assert_eq!(second.omitted_hits, 2);
        assert_eq!(
            second.hits,
            [CredentialDiscoveryHit {
                rule_id: "rule-b".into(),
                source_type: "tool_result".into(),
                tool_id: Some("call-1".into()),
                latest_input: None,
            }]
        );
        assert!(second.linkable);

        let first = &all.items[6];
        assert_eq!(first.interaction_id, "first");
        assert_eq!(first.created_at, now - 30);
        assert_eq!(first.rule_ids, ["rule-a"]);
        assert_eq!(
            first.hits,
            [CredentialDiscoveryHit {
                rule_id: "rule-a".into(),
                source_type: "user_message".into(),
                tool_id: None,
                latest_input: Some(false),
            }]
        );
        assert!(first.linkable);

        // 游标切在同一事件的两条发现之间，仍不能重复或遗漏。
        let expected = ["16.0", "6.0", "5.0", "3.0", "2.0", "1.1", "1.0"];
        let mut cursor: Option<String> = None;
        for id in expected {
            let page = store
                .credential_discoveries(CredentialDiscoveryQuery {
                    cursor: cursor.take(),
                    limit: Some(1),
                    ..Default::default()
                })
                .await?;
            assert_eq!(page.items.len(), 1);
            assert_eq!(page.items[0].id, id);
            cursor = page.next_cursor;
        }
        assert!(cursor.is_none());

        let page = store
            .credential_discoveries(CredentialDiscoveryQuery {
                cursor: Some(serde_json::to_string(&(1, 1))?),
                limit: Some(10),
                ..Default::default()
            })
            .await?;
        assert_eq!(
            page.items
                .iter()
                .map(|item| item.id.as_str())
                .collect::<Vec<_>>(),
            ["1.0"]
        );

        // 时间窗按创建事件的 occurred_at 过滤：左闭右开，两端各自可选。
        let window_ids = |page: &super::CredentialDiscoveryPage| {
            page.items
                .iter()
                .map(|item| item.id.clone())
                .collect::<Vec<_>>()
        };
        let start_only = store
            .credential_discoveries(CredentialDiscoveryQuery {
                start_at: Some(now - 19),
                ..Default::default()
            })
            .await?;
        assert_eq!(window_ids(&start_only), ["16.0", "5.0", "3.0"]);
        assert!(start_only.next_cursor.is_none());

        // 上界不含：`now - 10` 的两行必须被排除。
        let end_only = store
            .credential_discoveries(CredentialDiscoveryQuery {
                end_at: Some(now - 10),
                ..Default::default()
            })
            .await?;
        assert_eq!(window_ids(&end_only), ["16.0", "6.0", "2.0", "1.1", "1.0"]);
        assert!(end_only.next_cursor.is_none());

        let window = (now - 31, now - 9);
        let both = store
            .credential_discoveries(CredentialDiscoveryQuery {
                start_at: Some(window.0),
                end_at: Some(window.1),
                ..Default::default()
            })
            .await?;
        assert_eq!(
            window_ids(&both),
            ["16.0", "5.0", "3.0", "2.0", "1.1", "1.0"]
        );

        // 空窗（`end_at <= start_at`）不报错，直接返回空页。
        for (start_at, end_at) in [(now - 10, now - 10), (now - 10, now - 20)] {
            let empty = store
                .credential_discoveries(CredentialDiscoveryQuery {
                    start_at: Some(start_at),
                    end_at: Some(end_at),
                    ..Default::default()
                })
                .await?;
            assert!(empty.items.is_empty());
            assert!(empty.next_cursor.is_none());
        }

        // 游标在窗口内翻页时，只返回窗口内的行。
        let mut cursor: Option<String> = None;
        let mut paged = Vec::new();
        loop {
            let page = store
                .credential_discoveries(CredentialDiscoveryQuery {
                    start_at: Some(window.0),
                    end_at: Some(window.1),
                    cursor: cursor.take(),
                    limit: Some(1),
                })
                .await?;
            assert!(page.items.len() <= 1);
            for item in &page.items {
                assert!(item.created_at >= window.0 && item.created_at < window.1);
                paged.push(item.id.clone());
            }
            match page.next_cursor {
                Some(next) => cursor = Some(next),
                None => break,
            }
        }
        assert_eq!(paged, ["16.0", "5.0", "3.0", "2.0", "1.1", "1.0"]);

        let error = store
            .credential_discoveries(CredentialDiscoveryQuery {
                cursor: Some("invalid".into()),
                ..Default::default()
            })
            .await
            .unwrap_err();
        assert_eq!(
            error.downcast_ref::<CredentialDiscoveryError>().copied(),
            Some(CredentialDiscoveryError::InvalidCursor)
        );

        assert!(store.credential_discovery_record(999, 0).await?.is_none());
        assert!(store.credential_discovery_record(1, 9).await?.is_none());

        seed_credential_details(store, now).await?;

        let context = hit_context(store, 1, 0).await?;
        assert_eq!(context.tool_name, None);
        assert!(matches!(context.body, CredentialDiscoveryBody::NotRetained));

        let context = hit_context(store, 1, 1).await?;
        assert_eq!(context.tool_name.as_deref(), Some("read_file"));
        match context.body {
            CredentialDiscoveryBody::Retained(value) => {
                assert_eq!(value, json!("secret in result"));
            }
            _ => panic!("tool result should be retained"),
        }

        let context = hit_context(store, 23, 0).await?;
        assert_eq!(context.tool_name, None);
        match context.body {
            CredentialDiscoveryBody::Retained(value) => {
                assert_eq!(value, json!("latest user input"));
            }
            _ => panic!("input preview should be retained"),
        }

        // 没有该 Run 的用户输入时取同 Interaction 此前最近一条。
        let context = hit_context(store, 24, 0).await?;
        match context.body {
            CredentialDiscoveryBody::Retained(value) => {
                assert_eq!(value, json!("latest user input"));
            }
            _ => panic!("fallback preview should be retained"),
        }

        let context = hit_context(store, 25, 0).await?;
        assert_eq!(context.tool_name.as_deref(), Some("read_file"));
        match context.body {
            CredentialDiscoveryBody::Retained(value) => {
                assert_eq!(value, json!({"path": "/tmp/x"}));
            }
            _ => panic!("tool arguments should be retained"),
        }

        let context = hit_context(store, 26, 0).await?;
        assert_eq!(context.tool_name.as_deref(), Some("read_file"));
        match context.body {
            CredentialDiscoveryBody::Retained(value) => {
                assert_eq!(value, json!("secret in result"));
            }
            _ => panic!("tool result should be retained"),
        }

        let context = hit_context(store, 27, 0).await?;
        assert_eq!(context.tool_name, None);
        assert!(matches!(context.body, CredentialDiscoveryBody::Missing));

        let context = hit_context(store, 28, 0).await?;
        assert!(matches!(context.body, CredentialDiscoveryBody::NotRetained));

        // 工具事件在更早的 Interaction，按同 principal 与 sequence 回溯。
        let context = hit_context(store, 29, 0).await?;
        assert_eq!(context.tool_name.as_deref(), Some("read_file"));
        match context.body {
            CredentialDiscoveryBody::Retained(value) => {
                assert_eq!(value, json!("secret in result"));
            }
            _ => panic!("cross-interaction tool result should be retained"),
        }

        let context = hit_context(store, 30, 0).await?;
        assert_eq!(context.tool_name, None);
        match context.body {
            CredentialDiscoveryBody::Retained(value) => {
                assert_eq!(value, json!("finished content"));
            }
            _ => panic!("finished content should be retained"),
        }

        let context = hit_context(store, 31, 0).await?;
        assert_eq!(context.tool_name.as_deref(), Some("client_tool"));
        match context.body {
            CredentialDiscoveryBody::Retained(value) => {
                assert_eq!(value, json!("handoff input"));
            }
            _ => panic!("handoff input should be retained"),
        }

        let context = hit_context(store, 32, 0).await?;
        assert_eq!(context.tool_name, None);
        assert!(matches!(context.body, CredentialDiscoveryBody::NotRetained));

        let context = hit_context(store, 35, 0).await?;
        assert!(matches!(context.body, CredentialDiscoveryBody::Missing));

        let record = store.credential_discovery_record(1, 0).await?.unwrap();
        let reuses = store
            .credential_discovery_reuses(
                &record,
                "m-first",
                CredentialDiscoveryReuseQuery::default(),
            )
            .await?;
        assert!(reuses.linkable);
        assert_eq!(reuses.total, 4);
        assert_eq!(reuses.next_cursor, None);
        assert_eq!(
            reuses
                .items
                .iter()
                .map(|item| (
                    item.interaction_id.as_str(),
                    item.source_type.as_str(),
                    item.tool_id.as_deref(),
                    item.latest_input,
                    item.last_reused_at,
                ))
                .collect::<Vec<_>>(),
            [
                ("first", "tool_result", Some("call-1"), None, now - 1),
                ("first", "tool_result", Some("call-2"), None, now - 1),
                ("first", "user_message", None, Some(false), now - 1),
                ("second", "user_message", None, Some(false), now - 2),
            ]
        );
        assert_eq!(reuses.items[0].run_id.as_deref(), Some("run-1"));
        assert_eq!(
            reuses.items[0].api_key_name.as_deref(),
            Some("测试 API Key")
        );
        assert_eq!(reuses.items[3].run_id, None);

        let record = store.credential_discovery_record(1, 1).await?.unwrap();
        let reuses = store
            .credential_discovery_reuses(
                &record,
                "m-first-2",
                CredentialDiscoveryReuseQuery::default(),
            )
            .await?;
        assert!(reuses.linkable);
        assert!(reuses.items.is_empty());
        assert_eq!(reuses.total, 0);
        assert_eq!(reuses.next_cursor, None);

        let record = store.credential_discovery_record(3, 0).await?.unwrap();
        let reuses = store
            .credential_discovery_reuses(&record, "", CredentialDiscoveryReuseQuery::default())
            .await?;
        assert!(!reuses.linkable);
        assert!(reuses.items.is_empty());
        assert_eq!(reuses.total, 0);
        assert_eq!(reuses.next_cursor, None);

        // 分页取代原来的 200 项上限：默认页只展示 20 项，总数与游标独立。
        let many: Vec<_> = (0..201)
            .map(|index| {
                json!({
                    "rule_id": "rule-a",
                    "source_type": "tool_result",
                    "tool_id": format!("t{index}")
                })
            })
            .collect();
        let many_discovery = json!({
            "rule_ids": ["rule-a"],
            "source_types": ["tool_result"],
            "locators": many,
            "marker": "m-many"
        });
        let events = [
            (
                40_i64,
                "credential_mappings_created",
                credential_payload(
                    "credential_mappings_created",
                    json!([{
                        "rule_ids": ["rule-a"],
                        "source_types": ["tool_result"],
                        "locators": [
                            {"rule_id": "rule-a", "source_type": "tool_result", "tool_id": "t0"}
                        ],
                        "marker": "m-many"
                    }]),
                    0,
                )?,
            ),
            (
                41,
                "credential_mappings_reused",
                credential_payload(
                    "credential_mappings_reused",
                    json!([many_discovery.clone()]),
                    0,
                )?,
            ),
        ];
        match store {
            store::ObservationStore::Sqlite(pool, _) => {
                let mut connection = pool.begin_write().await?;
                for (sequence, kind, payload) in events {
                    sqlx::query("INSERT INTO observation_events(sequence,occurred_at,interaction_id,kind,attrs) VALUES (?,?,?,?,?)")
                        .bind(sequence).bind(now).bind("first").bind(kind).bind(payload)
                        .execute(&mut *connection).await?;
                }
                connection.commit().await?;
            }
            store::ObservationStore::Postgres(pool, _) => {
                for (sequence, kind, payload) in events {
                    sqlx::query(PG_CREDENTIAL_EVENT)
                        .bind(sequence)
                        .bind(now)
                        .bind("first")
                        .bind(None::<&str>)
                        .bind(kind)
                        .bind(payload)
                        .bind(None::<&str>)
                        .execute(pool)
                        .await?;
                }
            }
        }
        let record = store.credential_discovery_record(40, 0).await?.unwrap();
        let reused_many: Vec<CredentialDiscovery> =
            serde_json::from_value(json!([many_discovery]))?;
        register_reuses(store, "first", None, now, &reused_many).await?;
        let reuses = store
            .credential_discovery_reuses(
                &record,
                "m-many",
                CredentialDiscoveryReuseQuery::default(),
            )
            .await?;
        assert!(reuses.linkable);
        assert_eq!(reuses.total, 201);
        assert_eq!(reuses.items.len(), 20);
        assert!(reuses.next_cursor.is_some());
        let capped = store
            .credential_discovery_reuses(
                &record,
                "m-many",
                CredentialDiscoveryReuseQuery {
                    cursor: None,
                    limit: Some(1_000),
                },
            )
            .await?;
        assert_eq!(capped.total, 201);
        assert_eq!(capped.items.len(), 100);
        assert!(capped.next_cursor.is_some());

        Ok(())
    }

    fn reuse_discovery(
        marker: Option<&str>,
        locators: Vec<CredentialLocator>,
    ) -> CredentialDiscovery {
        let mut source_types: Vec<String> = locators
            .iter()
            .map(|locator| locator.source_type.clone())
            .collect();
        source_types.sort();
        source_types.dedup();
        CredentialDiscovery {
            rule_ids: vec!["rule-a".into()],
            source_types,
            locators,
            omitted_locators: 0,
            marker: marker.map(str::to_owned),
        }
    }

    async fn persist_reuse_event(
        store: &store::ObservationStore,
        interaction_id: &str,
        run_id: &str,
        at: i64,
        event: RunEvent,
    ) -> anyhow::Result<i64> {
        let mut persisted = store
            .persist_run_events(interaction_id, run_id, &[(event, None, at)])
            .await?;
        anyhow::ensure!(persisted.len() == 1, "one event yields one row");
        Ok(persisted.remove(0).sequence)
    }

    /// 复用写入时登记的契约：SQLite 与 PostgreSQL 共用同一组断言。
    async fn assert_credential_reuse_registration_contract(
        store: &store::ObservationStore,
        now: i64,
    ) -> anyhow::Result<()> {
        let live_at = now - 50;
        let stale_at = now - 5_000;
        let interactions = [
            ("reuse-owner", "api-key:owner", "Owner Key", live_at),
            ("reuse-other", "api-key:other", "Other Key", live_at),
            ("reuse-expired", "api-key:owner", "Owner Key", stale_at),
        ];
        let runs = [
            ("reuse-run-1", "reuse-owner", live_at),
            ("reuse-run-2", "reuse-owner", live_at),
            ("reuse-run-other", "reuse-other", live_at),
            ("reuse-run-expired", "reuse-expired", stale_at),
        ];
        match store {
            store::ObservationStore::Sqlite(pool, _) => {
                let mut connection = pool.begin_write().await?;
                for (id, principal, key, active_at) in interactions {
                    sqlx::query("INSERT INTO interaction_observations(id,principal,api_key_name,root_id,root_run_id,first_route_id,status,started_at,last_active_at,observation_gap) VALUES (?,?,?,?,?,?,?,?,?,?)")
                        .bind(id).bind(principal).bind(key).bind(id).bind(id)
                        .bind("test-route").bind("completed").bind(now - 100).bind(active_at)
                        .bind(false).execute(&mut *connection).await?;
                }
                for (id, interaction, active_at) in runs {
                    sqlx::query("INSERT INTO inference_run_observations(id,interaction_id,ingress_protocol,route_id,status,debug_enabled,started_at,last_active_at) VALUES (?,?,?,?,?,?,?,?)")
                        .bind(id).bind(interaction).bind("test").bind("test-route")
                        .bind("completed").bind(false).bind(now - 100).bind(active_at)
                        .execute(&mut *connection).await?;
                }
                connection.commit().await?;
            }
            store::ObservationStore::Postgres(pool, _) => {
                for (id, principal, key, active_at) in interactions {
                    sqlx::query(PG_CREDENTIAL_INTERACTION)
                        .bind(id)
                        .bind(principal)
                        .bind(key)
                        .bind(id)
                        .bind(id)
                        .bind("test-route")
                        .bind("completed")
                        .bind(now - 100)
                        .bind(active_at)
                        .bind(false)
                        .execute(pool)
                        .await?;
                }
                for (id, interaction, active_at) in runs {
                    sqlx::query(PG_CREDENTIAL_RUN)
                        .bind(id)
                        .bind(interaction)
                        .bind("test")
                        .bind("test-route")
                        .bind("completed")
                        .bind(false)
                        .bind(now - 100)
                        .bind(active_at)
                        .execute(pool)
                        .await?;
                }
            }
        }

        let created = |marker: Option<&str>| RunEvent::CredentialMappingsCreated {
            discoveries: vec![reuse_discovery(
                marker,
                vec![locator("user_message", None, Some(true))],
            )],
            omitted_discoveries: 0,
        };
        let reused = |marker: Option<&str>, locators: Vec<CredentialLocator>| {
            RunEvent::CredentialMappingsReused {
                discoveries: vec![reuse_discovery(marker, locators)],
                omitted_discoveries: 0,
            }
        };
        let user_input = || vec![locator("user_message", None, Some(true))];

        // (a) 同一位置重复复用只留一行，时间与 Run 跟随最新一次。
        let sequence = persist_reuse_event(
            store,
            "reuse-owner",
            "reuse-run-1",
            now - 1_000,
            created(Some("m-repeat")),
        )
        .await?;
        persist_reuse_event(
            store,
            "reuse-owner",
            "reuse-run-1",
            now - 900,
            reused(Some("m-repeat"), user_input()),
        )
        .await?;
        persist_reuse_event(
            store,
            "reuse-owner",
            "reuse-run-2",
            now - 800,
            reused(Some("m-repeat"), user_input()),
        )
        .await?;
        let record = store
            .credential_discovery_record(sequence, 0)
            .await?
            .expect("created discovery");
        let reuses = store
            .credential_discovery_reuses(
                &record,
                "m-repeat",
                CredentialDiscoveryReuseQuery::default(),
            )
            .await?;
        assert!(reuses.linkable);
        assert_eq!(reuses.items.len(), 1);
        assert_eq!(reuses.total, 1);
        assert_eq!(reuses.next_cursor, None);
        let item = &reuses.items[0];
        assert_eq!(item.interaction_id, "reuse-owner");
        assert_eq!(item.run_id.as_deref(), Some("reuse-run-2"));
        assert_eq!(item.api_key_name.as_deref(), Some("Owner Key"));
        assert_eq!(item.source_type, "user_message");
        assert_eq!(item.tool_id, None);
        assert_eq!(item.latest_input, Some(true));
        assert_eq!(item.last_reused_at, now - 800);
        assert_eq!(reuse_row_count(store, "m-repeat").await?, 1);

        // (b) 更新的复用先写入，乱序到达的旧事件不得覆盖时间与 Run。
        let sequence = persist_reuse_event(
            store,
            "reuse-owner",
            "reuse-run-2",
            now - 400,
            created(Some("m-order")),
        )
        .await?;
        let tool_ids = || vec![locator("tool_result", Some("call-a"), None)];
        persist_reuse_event(
            store,
            "reuse-owner",
            "reuse-run-2",
            now - 400,
            reused(Some("m-order"), tool_ids()),
        )
        .await?;
        persist_reuse_event(
            store,
            "reuse-owner",
            "reuse-run-1",
            now - 500,
            reused(Some("m-order"), tool_ids()),
        )
        .await?;
        let record = store
            .credential_discovery_record(sequence, 0)
            .await?
            .expect("created discovery");
        let reuses = store
            .credential_discovery_reuses(
                &record,
                "m-order",
                CredentialDiscoveryReuseQuery::default(),
            )
            .await?;
        assert_eq!(reuses.items.len(), 1);
        assert_eq!(reuses.items[0].last_reused_at, now - 400);
        assert_eq!(reuses.items[0].run_id.as_deref(), Some("reuse-run-2"));

        // (c) 不同工具调用与最新输入是不同位置，不互相合并。
        let sequence = persist_reuse_event(
            store,
            "reuse-owner",
            "reuse-run-1",
            now - 600,
            created(Some("m-distinct")),
        )
        .await?;
        persist_reuse_event(
            store,
            "reuse-owner",
            "reuse-run-1",
            now - 300,
            reused(
                Some("m-distinct"),
                vec![
                    locator("tool_result", Some("call-a"), None),
                    locator("tool_result", Some("call-b"), None),
                    locator("user_message", None, Some(true)),
                ],
            ),
        )
        .await?;
        let record = store
            .credential_discovery_record(sequence, 0)
            .await?
            .expect("created discovery");
        let reuses = store
            .credential_discovery_reuses(
                &record,
                "m-distinct",
                CredentialDiscoveryReuseQuery::default(),
            )
            .await?;
        assert_eq!(
            reuses
                .items
                .iter()
                .map(|item| (
                    item.source_type.as_str(),
                    item.tool_id.as_deref(),
                    item.latest_input,
                ))
                .collect::<Vec<_>>(),
            [
                ("tool_result", Some("call-a"), None),
                ("tool_result", Some("call-b"), None),
                ("user_message", None, Some(true)),
            ]
        );

        // (e) 同一占位符属于另一个主体时，读取不返回别的主体的登记行。
        let sequence = persist_reuse_event(
            store,
            "reuse-other",
            "reuse-run-other",
            now - 1_500,
            created(Some("m-repeat")),
        )
        .await?;
        let other = store
            .credential_discovery_record(sequence, 0)
            .await?
            .expect("created discovery");
        let reuses = store
            .credential_discovery_reuses(
                &other,
                "m-repeat",
                CredentialDiscoveryReuseQuery::default(),
            )
            .await?;
        assert!(reuses.linkable);
        assert!(reuses.items.is_empty());
        assert_eq!(reuses.total, 0);
        assert_eq!(reuses.next_cursor, None);

        // (f) 超过一页的位置按页返回；登记行本身不丢，总数覆盖全部可见位置。
        let sequence = persist_reuse_event(
            store,
            "reuse-owner",
            "reuse-run-1",
            now - 600,
            created(Some("m-wide")),
        )
        .await?;
        let wide: Vec<_> = (0..201)
            .map(|index| {
                let tool_id = format!("wide-{index:03}");
                locator("tool_result", Some(&tool_id), None)
            })
            .collect();
        persist_reuse_event(
            store,
            "reuse-owner",
            "reuse-run-1",
            now - 200,
            reused(Some("m-wide"), wide),
        )
        .await?;
        let record = store
            .credential_discovery_record(sequence, 0)
            .await?
            .expect("created discovery");
        let reuses = store
            .credential_discovery_reuses(
                &record,
                "m-wide",
                CredentialDiscoveryReuseQuery::default(),
            )
            .await?;
        assert_eq!(reuses.items.len(), 20);
        assert_eq!(reuses.total, 201);
        assert!(reuses.next_cursor.is_some());
        assert_eq!(reuses.items[0].tool_id.as_deref(), Some("wide-000"));
        assert_eq!(reuses.items[19].tool_id.as_deref(), Some("wide-019"));
        assert_eq!(reuse_row_count(store, "m-wide").await?, 201);

        // (g) 没有占位符的复用事件不登记，创建行也无法关联复用。
        let sequence = persist_reuse_event(
            store,
            "reuse-owner",
            "reuse-run-1",
            now - 600,
            created(None),
        )
        .await?;
        persist_reuse_event(
            store,
            "reuse-owner",
            "reuse-run-1",
            now - 500,
            reused(None, user_input()),
        )
        .await?;
        let record = store
            .credential_discovery_record(sequence, 0)
            .await?
            .expect("created discovery");
        assert!(record.discovery.marker.is_none());
        let reuses = store
            .credential_discovery_reuses(&record, "", CredentialDiscoveryReuseQuery::default())
            .await?;
        assert!(!reuses.linkable);
        assert!(reuses.items.is_empty());
        assert_eq!(reuses.total, 0);
        assert_eq!(reuses.next_cursor, None);
        assert_eq!(reuse_row_count(store, "").await?, 0);

        // (h) 同一事件内归一化后同键的位置只登记一行：规则不同但来源、工具调用与
        // 最新输入标记相同；跨写入块的同键位置与同一占位符的第二个映射同样只算一次。
        let sequence = persist_reuse_event(
            store,
            "reuse-owner",
            "reuse-run-1",
            now - 600,
            created(Some("m-collide")),
        )
        .await?;
        let mut colliding = vec![
            rule_locator("rule-a", "tool_result", Some("call-shared"), None),
            rule_locator("rule-b", "tool_result", Some("call-shared"), None),
            rule_locator("rule-a", "tool_arguments", Some("call-shared"), None),
            rule_locator("rule-a", "system", None, None),
            rule_locator("rule-b", "system", None, None),
            rule_locator("rule-a", "user_message", None, Some(true)),
            rule_locator("rule-b", "user_message", None, Some(true)),
        ];
        colliding.extend((0..150).map(|index| {
            let tool_id = format!("fill-{index:03}");
            locator("tool_result", Some(&tool_id), None)
        }));
        // 与首个位置同键，但排在第二个写入块。
        colliding.push(rule_locator(
            "rule-c",
            "tool_result",
            Some("call-shared"),
            None,
        ));
        persist_reuse_event(
            store,
            "reuse-owner",
            "reuse-run-1",
            now - 500,
            RunEvent::CredentialMappingsReused {
                discoveries: vec![
                    reuse_discovery(Some("m-collide"), colliding),
                    reuse_discovery(
                        Some("m-collide"),
                        vec![locator("tool_result", Some("call-shared"), None)],
                    ),
                ],
                omitted_discoveries: 0,
            },
        )
        .await?;
        let record = store
            .credential_discovery_record(sequence, 0)
            .await?
            .expect("created discovery");
        let first_page = store
            .credential_discovery_reuses(
                &record,
                "m-collide",
                CredentialDiscoveryReuseQuery {
                    cursor: None,
                    limit: Some(100),
                },
            )
            .await?;
        assert_eq!(first_page.total, 154);
        assert_eq!(first_page.items.len(), 100);
        let next_cursor = first_page.next_cursor.expect("second page");
        let second_page = store
            .credential_discovery_reuses(
                &record,
                "m-collide",
                CredentialDiscoveryReuseQuery {
                    cursor: Some(next_cursor),
                    limit: Some(100),
                },
            )
            .await?;
        assert_eq!(second_page.total, 154);
        assert_eq!(second_page.items.len(), 54);
        assert_eq!(second_page.next_cursor, None);
        assert_eq!(reuse_row_count(store, "m-collide").await?, 154);

        // (d) 保留期清理与交互一起删除登记行。
        persist_reuse_event(
            store,
            "reuse-expired",
            "reuse-run-expired",
            now - 2_000,
            created(Some("m-purge")),
        )
        .await?;
        persist_reuse_event(
            store,
            "reuse-expired",
            "reuse-run-expired",
            now - 1_000,
            reused(
                Some("m-purge"),
                vec![locator("user_message", None, Some(false))],
            ),
        )
        .await?;
        assert_eq!(reuse_row_count(store, "m-purge").await?, 1);
        store.purge_expired_batch(now - 500).await?;
        assert_eq!(reuse_row_count(store, "m-purge").await?, 0);
        match store {
            store::ObservationStore::Sqlite(pool, _) => {
                let remaining: i64 = sqlx::query_scalar(
                    "SELECT COUNT(*) FROM interaction_observations WHERE id='reuse-expired'",
                )
                .fetch_one(pool)
                .await?;
                assert_eq!(remaining, 0);
            }
            store::ObservationStore::Postgres(pool, _) => {
                let remaining: i64 = sqlx::query_scalar(
                    "SELECT COUNT(*) FROM interaction_observations WHERE id='reuse-expired'",
                )
                .fetch_one(pool)
                .await?;
                assert_eq!(remaining, 0);
            }
        }

        // 创建事件与无占位符事件都不写登记行。
        let total: i64 = match store {
            store::ObservationStore::Sqlite(pool, _) => {
                sqlx::query_scalar("SELECT COUNT(*) FROM credential_mapping_reuses")
                    .fetch_one(pool)
                    .await?
            }
            store::ObservationStore::Postgres(pool, _) => {
                sqlx::query_scalar("SELECT COUNT(*) FROM credential_mapping_reuses")
                    .fetch_one(pool)
                    .await?
            }
        };
        assert_eq!(total, 1 + 1 + 3 + 201 + 154);
        Ok(())
    }

    #[tokio::test]
    async fn credential_reuse_registration_contract_on_sqlite() -> anyhow::Result<()> {
        let _directory = tempfile::tempdir()?;
        let pool = crate::test_db::migrated_sqlite_pool().await?;
        let store = store::ObservationStore::Sqlite(
            pool.clone(),
            crate::flight_recorder::FlightRecorderEngine::degraded(),
        );
        let now = chrono::Utc::now().timestamp_millis();
        assert_credential_reuse_registration_contract(&store, now).await?;

        pool.close().await;
        Ok(())
    }

    async fn seed_reuse_interaction(
        store: &store::ObservationStore,
        id: &str,
        principal: &str,
        now: i64,
    ) -> anyhow::Result<()> {
        match store {
            store::ObservationStore::Sqlite(pool, _) => {
                let mut connection = pool.begin_write().await?;
                sqlx::query("INSERT INTO interaction_observations(id,principal,api_key_name,root_id,root_run_id,first_route_id,status,started_at,last_active_at,observation_gap) VALUES (?,?,?,?,?,?,?,?,?,?)")
                    .bind(id).bind(principal).bind("Page Key").bind(id).bind(id)
                    .bind("test-route").bind("completed").bind(now - 100).bind(now - 50)
                    .bind(false).execute(&mut *connection).await?;
                connection.commit().await?;
            }
            store::ObservationStore::Postgres(pool, _) => {
                sqlx::query(PG_CREDENTIAL_INTERACTION)
                    .bind(id)
                    .bind(principal)
                    .bind("Page Key")
                    .bind(id)
                    .bind(id)
                    .bind("test-route")
                    .bind("completed")
                    .bind(now - 100)
                    .bind(now - 50)
                    .bind(false)
                    .execute(pool)
                    .await?;
            }
        }
        Ok(())
    }

    fn reuse_record(principal: &str, marker: &str) -> CredentialDiscoveryRecord {
        CredentialDiscoveryRecord {
            sequence: 0,
            interaction_id: "page-a".into(),
            run_id: None,
            principal: principal.into(),
            discovery: reuse_discovery(
                Some(marker),
                vec![locator("tool_result", Some("seed"), None)],
            ),
            hits: Vec::new(),
        }
    }

    async fn register_reuse_rows(
        store: &store::ObservationStore,
        interaction_id: &str,
        occurred_at: i64,
        marker: &str,
        locators: Vec<CredentialLocator>,
    ) -> anyhow::Result<()> {
        register_reuses(
            store,
            interaction_id,
            None,
            occurred_at,
            &[reuse_discovery(Some(marker), locators)],
        )
        .await
    }

    /// 两个时间组、三个 Interaction，同一时间组内多个位置共享 `last_reused_at`。
    async fn seed_reuse_page_fixture(
        store: &store::ObservationStore,
        now: i64,
    ) -> anyhow::Result<CredentialDiscoveryRecord> {
        for id in ["page-a", "page-b", "page-c"] {
            seed_reuse_interaction(store, id, "api-key:page-owner", now).await?;
        }
        let groups = [
            (
                "page-a",
                now - 100,
                vec![
                    locator("tool_result", Some("a"), None),
                    locator("tool_result", Some("b"), None),
                ],
            ),
            (
                "page-b",
                now - 100,
                vec![locator("tool_result", Some("a"), None)],
            ),
            (
                "page-c",
                now - 100,
                vec![locator("tool_result", Some("c"), None)],
            ),
            (
                "page-a",
                now - 200,
                vec![locator("tool_result", Some("m"), None)],
            ),
            (
                "page-b",
                now - 200,
                vec![locator("tool_result", Some("n"), None)],
            ),
            (
                "page-c",
                now - 200,
                vec![
                    locator("user_message", None, Some(false)),
                    locator("user_message", None, Some(true)),
                ],
            ),
        ];
        for (interaction_id, occurred_at, locators) in groups {
            register_reuse_rows(store, interaction_id, occurred_at, "m-pages", locators).await?;
        }
        Ok(reuse_record("api-key:page-owner", "m-pages"))
    }

    #[tokio::test]
    async fn credential_reuse_paging_walks_tied_keys_without_skip_or_duplicate()
    -> anyhow::Result<()> {
        let _directory = tempfile::tempdir()?;
        let pool = crate::test_db::migrated_sqlite_pool().await?;
        let store = store::ObservationStore::Sqlite(
            pool.clone(),
            crate::flight_recorder::FlightRecorderEngine::degraded(),
        );
        let now = chrono::Utc::now().timestamp_millis();
        let record = seed_reuse_page_fixture(&store, now).await?;

        let mut cursor = None;
        let mut collected = Vec::new();
        let mut pages = 0;
        loop {
            let page = store
                .credential_discovery_reuses(
                    &record,
                    "m-pages",
                    CredentialDiscoveryReuseQuery {
                        cursor: cursor.take(),
                        limit: Some(2),
                    },
                )
                .await?;
            assert!(page.linkable);
            assert_eq!(page.total, 8);
            collected.extend(page.items.iter().map(|item| {
                (
                    item.interaction_id.clone(),
                    item.source_type.clone(),
                    item.tool_id.clone(),
                    item.latest_input,
                    item.last_reused_at,
                )
            }));
            pages += 1;
            match page.next_cursor {
                Some(next) => cursor = Some(next),
                None => break,
            }
        }
        assert_eq!(pages, 4, "8 rows with a page size of 2 is four full pages");
        assert_eq!(
            collected,
            [
                (
                    "page-a".to_owned(),
                    "tool_result".to_owned(),
                    Some("a".to_owned()),
                    None,
                    now - 100
                ),
                (
                    "page-a".to_owned(),
                    "tool_result".to_owned(),
                    Some("b".to_owned()),
                    None,
                    now - 100
                ),
                (
                    "page-b".to_owned(),
                    "tool_result".to_owned(),
                    Some("a".to_owned()),
                    None,
                    now - 100
                ),
                (
                    "page-c".to_owned(),
                    "tool_result".to_owned(),
                    Some("c".to_owned()),
                    None,
                    now - 100
                ),
                (
                    "page-a".to_owned(),
                    "tool_result".to_owned(),
                    Some("m".to_owned()),
                    None,
                    now - 200
                ),
                (
                    "page-b".to_owned(),
                    "tool_result".to_owned(),
                    Some("n".to_owned()),
                    None,
                    now - 200
                ),
                (
                    "page-c".to_owned(),
                    "user_message".to_owned(),
                    None,
                    Some(false),
                    now - 200
                ),
                (
                    "page-c".to_owned(),
                    "user_message".to_owned(),
                    None,
                    Some(true),
                    now - 200
                ),
            ]
        );

        // 0 与超限都按与命中记录列表相同的方式收敛到 1..=100。
        let single = store
            .credential_discovery_reuses(
                &record,
                "m-pages",
                CredentialDiscoveryReuseQuery {
                    cursor: None,
                    limit: Some(0),
                },
            )
            .await?;
        assert_eq!(single.items.len(), 1);
        assert_eq!(single.total, 8);
        assert!(single.next_cursor.is_some());
        let oversize = store
            .credential_discovery_reuses(
                &record,
                "m-pages",
                CredentialDiscoveryReuseQuery {
                    cursor: None,
                    limit: Some(1_000),
                },
            )
            .await?;
        assert_eq!(oversize.items.len(), 8);
        assert_eq!(oversize.next_cursor, None);
        let defaulted = store
            .credential_discovery_reuses(
                &record,
                "m-pages",
                CredentialDiscoveryReuseQuery::default(),
            )
            .await?;
        assert_eq!(defaulted.items.len(), 8);
        assert_eq!(defaulted.next_cursor, None);

        for cursor in ["not-a-cursor".to_owned(), "x".repeat(8_192)] {
            let error = store
                .credential_discovery_reuses(
                    &record,
                    "m-pages",
                    CredentialDiscoveryReuseQuery {
                        cursor: Some(cursor),
                        limit: None,
                    },
                )
                .await
                .unwrap_err();
            assert_eq!(
                error.downcast_ref::<CredentialDiscoveryError>().copied(),
                Some(CredentialDiscoveryError::InvalidCursor)
            );
        }
        pool.close().await;
        Ok(())
    }

    #[tokio::test]
    async fn credential_reuse_exact_page_boundary_clears_cursor() -> anyhow::Result<()> {
        let _directory = tempfile::tempdir()?;
        let pool = crate::test_db::migrated_sqlite_pool().await?;
        let store = store::ObservationStore::Sqlite(
            pool.clone(),
            crate::flight_recorder::FlightRecorderEngine::degraded(),
        );
        let now = chrono::Utc::now().timestamp_millis();
        seed_reuse_interaction(&store, "page-boundary", "api-key:page-owner", now).await?;
        let locators = (0..6)
            .map(|index| {
                let tool_id = format!("t{index}");
                locator("tool_result", Some(&tool_id), None)
            })
            .collect();
        register_reuse_rows(&store, "page-boundary", now - 10, "m-boundary", locators).await?;
        let record = reuse_record("api-key:page-owner", "m-boundary");

        let first = store
            .credential_discovery_reuses(
                &record,
                "m-boundary",
                CredentialDiscoveryReuseQuery {
                    cursor: None,
                    limit: Some(3),
                },
            )
            .await?;
        assert_eq!(first.total, 6);
        assert_eq!(first.items.len(), 3);
        let cursor = first.next_cursor.expect("second page");
        let second = store
            .credential_discovery_reuses(
                &record,
                "m-boundary",
                CredentialDiscoveryReuseQuery {
                    cursor: Some(cursor),
                    limit: Some(3),
                },
            )
            .await?;
        assert_eq!(second.total, 6);
        assert_eq!(second.items.len(), 3);
        assert_eq!(second.next_cursor, None);
        let walked: Vec<_> = first
            .items
            .iter()
            .chain(&second.items)
            .map(|item| item.tool_id.as_deref())
            .collect();
        assert_eq!(
            walked,
            [
                Some("t0"),
                Some("t1"),
                Some("t2"),
                Some("t3"),
                Some("t4"),
                Some("t5")
            ]
        );
        pool.close().await;
        Ok(())
    }

    #[tokio::test]
    async fn credential_reuse_total_excludes_other_principal() -> anyhow::Result<()> {
        let _directory = tempfile::tempdir()?;
        let pool = crate::test_db::migrated_sqlite_pool().await?;
        let store = store::ObservationStore::Sqlite(
            pool.clone(),
            crate::flight_recorder::FlightRecorderEngine::degraded(),
        );
        let now = chrono::Utc::now().timestamp_millis();
        seed_reuse_interaction(&store, "visible", "api-key:page-owner", now).await?;
        seed_reuse_interaction(&store, "hidden", "api-key:other", now).await?;
        for interaction_id in ["visible", "hidden"] {
            for occurred_at in [now - 50, now - 100] {
                let tool_id = format!("call-{occurred_at}");
                register_reuse_rows(
                    &store,
                    interaction_id,
                    occurred_at,
                    "m-visible",
                    vec![locator("tool_result", Some(&tool_id), None)],
                )
                .await?;
            }
        }
        let record = reuse_record("api-key:page-owner", "m-visible");

        let mut cursor = None;
        let mut collected = Vec::new();
        loop {
            let page = store
                .credential_discovery_reuses(
                    &record,
                    "m-visible",
                    CredentialDiscoveryReuseQuery {
                        cursor: cursor.take(),
                        limit: Some(1),
                    },
                )
                .await?;
            assert_eq!(page.total, 2);
            collected.extend(page.items.iter().map(|item| item.interaction_id.clone()));
            match page.next_cursor {
                Some(next) => cursor = Some(next),
                None => break,
            }
        }
        assert_eq!(collected, ["visible", "visible"]);

        let unlinkable = reuse_record("api-key:page-owner", "");
        let page = store
            .credential_discovery_reuses(&unlinkable, "", CredentialDiscoveryReuseQuery::default())
            .await?;
        assert!(!page.linkable);
        assert!(page.items.is_empty());
        assert_eq!(page.total, 0);
        assert_eq!(page.next_cursor, None);
        pool.close().await;
        Ok(())
    }

    #[tokio::test]
    #[ignore = "requires STRAVIA_TEST_POSTGRES_URL pointing to an isolated test PostgreSQL"]
    async fn postgres_credential_reuse_registration_matches_sqlite_contract() -> anyhow::Result<()>
    {
        let url = std::env::var("STRAVIA_TEST_POSTGRES_URL")
            .expect("set STRAVIA_TEST_POSTGRES_URL to run PostgreSQL reuse contracts");
        let now = chrono::Utc::now().timestamp_millis();
        let (isolated, scenario_pool) = crate::test_db::pg18_fixture(&url, now, 2).await?;
        let scenario_url = isolated.database_url().to_owned();
        let scenario = tokio::spawn(async move {
            let store = store::ObservationStore::Postgres(
                scenario_pool.clone(),
                crate::flight_recorder::FlightRecorderEngine::degraded(),
            );
            assert_credential_reuse_registration_contract(&store, now)
                .await
                .expect("credential reuse registration contract");
            drop(store);
            scenario_pool.close().await;
            // 重连后仍读到已提交的登记行，证明没有依赖写入进程的内存状态。
            let pool = sqlx::postgres::PgPoolOptions::new()
                .max_connections(2)
                .connect(&scenario_url)
                .await
                .expect("reconnect isolated PostgreSQL pool");
            let store = store::ObservationStore::Postgres(
                pool.clone(),
                crate::flight_recorder::FlightRecorderEngine::degraded(),
            );
            assert_eq!(
                reuse_row_count(&store, "m-wide")
                    .await
                    .expect("registered rows"),
                201
            );
            pool.close().await;
        })
        .await;

        // 在任务外回收隔离库，断言 panic 也不遗留数据库。
        isolated.cleanup().await?;
        if let Err(error) = scenario {
            if error.is_panic() {
                std::panic::resume_unwind(error.into_panic());
            }
            panic!("PostgreSQL reuse contract task failed: {error}");
        }
        Ok(())
    }

    #[tokio::test]
    async fn credential_discovery_rows_survive_restart() -> anyhow::Result<()> {
        let directory = tempfile::tempdir()?;
        let db_path = directory.path().join("observations.sqlite");
        crate::test_db::seed_sqlite_file_latest(&db_path).await?;
        let options = sqlx::sqlite::SqliteConnectOptions::new()
            .filename(&db_path)
            .create_if_missing(true)
            .foreign_keys(true);
        let pool = sqlx::sqlite::SqlitePoolOptions::new()
            .max_connections(1)
            .connect_with(options.clone())
            .await?;
        let now = chrono::Utc::now().timestamp_millis();
        let seed_store = store::ObservationStore::Sqlite(
            pool.clone(),
            crate::flight_recorder::FlightRecorderEngine::degraded(),
        );
        seed_credential_discoveries(&seed_store, now).await?;
        drop(seed_store);
        pool.close().await;
        let pool = sqlx::sqlite::SqlitePoolOptions::new()
            .max_connections(1)
            .connect_with(options)
            .await?;
        let store = store::ObservationStore::Sqlite(
            pool.clone(),
            crate::flight_recorder::FlightRecorderEngine::new(directory.path().to_path_buf(), 7)?,
        );
        assert_credential_discovery_contract(&store, now).await?;
        pool.close().await;
        assert!(
            store
                .credential_discoveries(CredentialDiscoveryQuery::default())
                .await
                .is_err()
        );
        Ok(())
    }

    #[tokio::test]
    #[ignore = "requires STRAVIA_TEST_POSTGRES_URL pointing to an isolated test PostgreSQL"]
    async fn postgres_credential_discoveries_match_persisted_contract() -> anyhow::Result<()> {
        let url = std::env::var("STRAVIA_TEST_POSTGRES_URL")
            .expect("set STRAVIA_TEST_POSTGRES_URL to run PostgreSQL discovery contracts");
        let now = chrono::Utc::now().timestamp_millis();
        let (isolated, scenario_pool) = crate::test_db::pg18_fixture(&url, now, 2).await?;
        let scenario_url = isolated.database_url().to_owned();
        let scenario = tokio::spawn(async move {
            let seed_store = store::ObservationStore::Postgres(
                scenario_pool.clone(),
                crate::flight_recorder::FlightRecorderEngine::degraded(),
            );
            seed_credential_discoveries(&seed_store, now)
                .await
                .expect("seed credential discoveries");
            drop(seed_store);
            scenario_pool.close().await;
            // 重连同一隔离库，验证读取的不是写入进程的内存状态。
            let pool = sqlx::postgres::PgPoolOptions::new()
                .max_connections(2)
                .connect(&scenario_url)
                .await
                .expect("reconnect isolated PostgreSQL pool");
            let store = store::ObservationStore::Postgres(
                pool.clone(),
                crate::flight_recorder::FlightRecorderEngine::degraded(),
            );
            assert_credential_discovery_contract(&store, now)
                .await
                .expect("credential discovery contract");
            pool.close().await;
        })
        .await;

        // 在任务外回收隔离库，断言 panic 也不遗留数据库。
        isolated.cleanup().await?;
        if let Err(error) = scenario {
            if error.is_panic() {
                std::panic::resume_unwind(error.into_panic());
            }
            panic!("PostgreSQL discovery contract task failed: {error}");
        }
        Ok(())
    }

    #[tokio::test]
    async fn exact_parent_grouping_uses_delivery_and_ingress_across_restart() -> anyhow::Result<()>
    {
        let directory = tempfile::tempdir()?;
        // 关闭时取消后台查询可能让 SQLx 丢弃唯一的内存连接。用文件库验证跨连接重启后的归组。
        let mut pool = crate::test_db::migrated_sqlite_file_pool(directory.path()).await?;
        let mut observation = test_observation(&pool, directory.path(), false).await;
        let delivered_at = writer::now() - 100_000;
        for restarted in [false, true] {
            for (case, delay, tools, parent, principal, new_user, merged, reason) in [
                (
                    "boundary",
                    2000,
                    false,
                    true,
                    "owner",
                    true,
                    true,
                    "rapid_exact_continuation",
                ),
                ("late", 2001, false, true, "owner", true, false, "new_user"),
                (
                    "tool",
                    86_400_000,
                    true,
                    true,
                    "owner",
                    true,
                    true,
                    "pending_tool_result",
                ),
                (
                    "human",
                    1,
                    false,
                    true,
                    "owner",
                    true,
                    true,
                    "rapid_exact_continuation",
                ),
                (
                    "unmatched",
                    1,
                    true,
                    false,
                    "owner",
                    true,
                    false,
                    "unmatched_parent",
                ),
                (
                    "other-principal",
                    1,
                    true,
                    true,
                    "other",
                    true,
                    false,
                    "unmatched_parent",
                ),
                ("before", -1, false, true, "owner", true, false, "new_user"),
                (
                    "ordinary",
                    86_400_000,
                    false,
                    true,
                    "owner",
                    false,
                    true,
                    "exact_continuation",
                ),
            ] {
                let id = format!("{restarted}-{case}");
                let make_run = |observation: &InteractionObservation,
                                id: String,
                                received_at,
                                parent,
                                principal: &str,
                                tools,
                                new_user| {
                    let mut ingress = observation.observe_ingress(IngressStart {
                        id: id.clone(),
                        method: "POST".into(),
                        path: "/responses".into(),
                        protocol: "responses".into(),
                    });
                    ingress.received_at = received_at;
                    ingress.admit(
                        RunStart {
                            id: id.clone(),
                            principal: principal.into(),
                            api_key_id: None,
                            api_key_name: None,
                            route_id: "route".into(),
                            model_display_name: None,
                            ingress_protocol: "responses".into(),
                        },
                        AdmissionFacts {
                            has_new_user: new_user,
                            has_matching_pending_tool_result: tools,
                            generation_parent_id: parent,
                            ..facts(Vec::new())
                        },
                    )
                };
                let parent_id = format!("parent-{id}");
                let node_id = format!("node-{id}");
                let first = make_run(
                    &observation,
                    parent_id.clone(),
                    delivered_at - 1,
                    None,
                    "owner",
                    false,
                    true,
                );
                first.finish(RunOutcome {
                    client_output_committed: false,
                    delivery: None,
                    status: if tools { "waiting_client" } else { "completed" }.into(),
                    terminal_reason: None,
                    generation_node_id: Some(node_id.clone()),
                    generation_root_id: Some(node_id.clone()),
                    delivery_completed_at: Some(delivered_at),
                });
                observation.flush().await?;
                // Later observation work must not move the delivery timestamp.
                first.record(RunEvent::ObservationGap {
                    reason: "late observation".into(),
                });
                observation.flush().await?;
                if restarted {
                    drop(first);
                    observation.shutdown().await;
                    pool.close().await;
                    pool = crate::test_db::migrated_sqlite_file_pool(directory.path()).await?;
                    observation = test_observation(&pool, directory.path(), false).await;
                }
                let child = make_run(
                    &observation,
                    id.clone(),
                    delivered_at + delay,
                    Some(if parent {
                        node_id
                    } else {
                        "different-node".into()
                    }),
                    principal,
                    tools,
                    new_user,
                );
                observation.flush().await?;
                let parent_row: (String, bool) = sqlx::query_as("SELECT interaction_id,user_interrupted FROM inference_run_observations WHERE id=?")
                    .bind(&parent_id).fetch_one(&pool).await?;
                let child_interaction: String = sqlx::query_scalar(
                    "SELECT interaction_id FROM inference_run_observations WHERE id=?",
                )
                .bind(&id)
                .fetch_one(&pool)
                .await?;
                assert_eq!(child_interaction == parent_row.0, merged, "{id}");
                assert!(
                    !parent_row.1,
                    "grouping must not interrupt its exact parent: {id}"
                );
                let status: String =
                    sqlx::query_scalar("SELECT status FROM interaction_observations WHERE id=?")
                        .bind(&child_interaction)
                        .fetch_one(&pool)
                        .await?;
                assert_eq!(status, "running");
                let events = replayed(&observation).await?;
                assert_eq!(
                    only_event(&events, Some(&id), "run_admitted").payload["grouping_reason"],
                    reason,
                    "{id}"
                );
                drop(child);
                observation.flush().await?;
            }
        }
        observation.shutdown().await;
        pool.close().await;
        Ok(())
    }

    #[tokio::test]
    async fn clearing_history_preserves_active_interaction_discoveries() -> anyhow::Result<()> {
        let directory = tempfile::tempdir()?;
        let pool = crate::test_db::migrated_sqlite_pool().await?;
        let observation = test_observation(&pool, directory.path(), true).await;
        let make_run = |id: &str| {
            observation
                .observe_ingress(IngressStart {
                    id: format!("ingress-{id}"),
                    method: "POST".into(),
                    path: "/responses".into(),
                    protocol: "responses".into(),
                })
                .admit(
                    RunStart {
                        id: id.into(),
                        principal: "api-key:test".into(),
                        api_key_id: None,
                        api_key_name: Some("test".into()),
                        route_id: "test-route".into(),
                        model_display_name: None,
                        ingress_protocol: "responses".into(),
                    },
                    facts(Vec::new()),
                )
        };
        let active = make_run("active");
        let completed = make_run("completed");
        let discovery = |rule: &str| CredentialDiscovery {
            rule_ids: vec![rule.into()],
            source_types: vec!["user_message".into()],
            ..Default::default()
        };
        active.record(RunEvent::CredentialMappingsCreated {
            discoveries: vec![discovery("created")],
            omitted_discoveries: 0,
        });
        active.record(RunEvent::CredentialMappingsReused {
            discoveries: vec![discovery("reused")],
            omitted_discoveries: 0,
        });
        completed.record(RunEvent::CredentialMappingsCreated {
            discoveries: vec![discovery("completed")],
            omitted_discoveries: 0,
        });
        completed.finish(RunOutcome {
            client_output_committed: false,
            delivery: None,
            delivery_completed_at: None,
            status: "completed".into(),
            terminal_reason: None,
            generation_node_id: None,
            generation_root_id: None,
        });
        observation.flush().await?;
        observation.clear_history().await?;
        let page = observation
            .credential_discoveries(CredentialDiscoveryQuery::default())
            .await?;
        assert_eq!(page.items.len(), 1);
        assert_eq!(page.items[0].rule_ids, ["created"]);
        assert_eq!(page.items[0].hits.len(), 1);
        assert_eq!(page.items[0].hits[0].source_type, "user_message");

        active.finish(RunOutcome {
            client_output_committed: false,
            delivery: None,
            delivery_completed_at: None,
            status: "completed".into(),
            terminal_reason: None,
            generation_node_id: None,
            generation_root_id: None,
        });
        observation.clear_history().await?;
        assert!(
            observation
                .credential_discoveries(CredentialDiscoveryQuery::default())
                .await?
                .items
                .is_empty()
        );
        drop(active);
        drop(completed);
        observation.shutdown().await;
        pool.close().await;
        Ok(())
    }

    #[tokio::test]
    async fn ordinary_rejection_preserves_ingress_and_diagnostic_credentials() -> anyhow::Result<()>
    {
        let directory = tempfile::tempdir()?;
        let pool = crate::test_db::migrated_sqlite_pool().await?;
        let observation = test_observation(&pool, directory.path(), true).await;
        let path = "/responses?api_key=ingress-key";
        let diagnostic = "Authorization: Bearer rejected-secret Cookie: session=raw-cookie";
        observation
            .observe_ingress(IngressStart {
                id: "raw-rejection".into(),
                method: "POST".into(),
                path: path.into(),
                protocol: "responses".into(),
            })
            .reject(RejectedOutcome {
                stage: "api_key=stage-key".into(),
                code: "api_key=code-key".into(),
                status_code: 400,
                failure: Some(FailureDiagnostic {
                    message: Some(diagnostic.into()),
                    ..Default::default()
                }),
            });
        observation.flush().await?;
        let page = observation.query_rejections(Default::default()).await?;
        let rejected = page.items.first().expect("persisted rejection");
        assert_eq!(rejected.path, path);
        assert_eq!(rejected.stage, "api_key=stage-key");
        assert_eq!(rejected.code, "api_key=code-key");
        let detail = observation
            .get_rejection(&rejected.id)
            .await?
            .expect("queried rejection");
        assert!(serde_json::to_string(&detail.events)?.contains(diagnostic));
        observation.shutdown().await;
        pool.close().await;
        Ok(())
    }

    #[tokio::test]
    async fn ordinary_credentials_survive_queue_live_and_historical_query() -> anyhow::Result<()> {
        use futures::StreamExt;
        use stravia_runtime_contract::protocol::ir::AiItem;

        let directory = tempfile::tempdir()?;
        let pool = crate::test_db::migrated_sqlite_pool().await?;
        let observation = test_observation(&pool, directory.path(), false).await;
        let text = "https://user:password@example.test/v1/artifacts/downloads/artifact-token?downloadToken=query-token&api_key=query-key Cookie: session=cookie-secret Authorization: body-value known-mapping";
        let input = vec![AiItem {
            role: stravia_runtime_contract::protocol::ir::Role::User,
            content: stravia_runtime_contract::protocol::ir::MessageContent::Text(Arc::new(
                text.into(),
            )),
            tool_calls: None,
            tool_call_id: None,
            meta: None,
        }];
        let run = test_run(&observation, "raw-observation", facts(input.clone()));
        run.protect_secrets(["known-mapping"]);
        run.capture_user_input(&input);
        run.publish_user_input();
        for chunk in [
            "https://user:pass",
            "word@example.test/v1/artifacts/downloads/artifact-",
            "token?downloadToken=query-token&api_key=query-key Cookie: session=cookie-secret Authorization: body-value known-",
            "mapping",
        ] {
            run.record_visible_delta(0, (false, 0), chunk);
        }
        run.record(RunEvent::PlatformToolFinished {
            model_turn_id: "turn".into(),
            tool_id: "tool".into(),
            status: "completed".into(),
            duration_ms: 1,
            content: Some(serde_json::json!({
                "Authorization": "body-value",
                "Cookie": "session=cookie-secret",
                "api_key": "query-key",
                "downloadURL": text,
                "literal": "known-mapping"
            })),
            diagnostics: None,
        });
        run.record(RunEvent::RequestFailed {
            error: FailureDiagnostic {
                message: Some(text.into()),
                ..Default::default()
            },
        });
        observation.flush().await?;
        let id: String = sqlx::query_scalar(
            "SELECT interaction_id FROM inference_run_observations WHERE id='raw-observation'",
        )
        .fetch_one(&pool)
        .await?;
        let mut live = observation.subscribe_live(id.clone());
        assert!(matches!(
            live.next().await,
            Some(ObservationUpdate::LiveSnapshot { blocks })
                if blocks.iter().map(|block| block.text.as_str()).collect::<String>() == text
        ));
        // Streaming deltas are volatile; only the canonical item closes durable output.
        run.record(visible_item("raw-answer", text));
        run.finish(RunOutcome {
            client_output_committed: true,
            delivery: None,
            delivery_completed_at: Some(writer::now()),
            status: "failed".into(),
            terminal_reason: None,
            generation_node_id: None,
            generation_root_id: None,
        });
        drop(run);
        observation.shutdown().await;
        let detail = observation
            .get_interaction(&id, ForestQuery::default())
            .await?
            .expect("persisted interaction");
        assert_eq!(detail.output_text, text);
        let page = observation
            .get_interaction_events(
                &id,
                InteractionEventsQuery {
                    after_sequence: Some(0),
                    ..Default::default()
                },
            )
            .await?
            .expect("persisted events");
        let events: Vec<_> = page.runs.iter().flat_map(|run| &run.events).collect();
        assert!(
            events
                .iter()
                .any(|event| event.kind == "user_input_recorded" && event.payload["text"] == text)
        );
        assert!(
            events
                .iter()
                .any(|event| event.kind == "platform_tool_finished"
                    && event.payload["content"]["Authorization"] == "body-value"
                    && event.payload["content"]["downloadURL"] == text
                    && event.payload["content"]["literal"] == "known-mapping"
                    && event.payload["content"]["api_key"] == "query-key"
                    && event.payload["content"]["Cookie"] == "session=cookie-secret")
        );
        assert!(events.iter().any(
            |event| event.kind == "request_failed" && event.payload["error"]["message"] == text
        ));
        pool.close().await;
        Ok(())
    }

    #[tokio::test]
    async fn compound_tool_result_records_business_payload_and_attachment() -> anyhow::Result<()> {
        let directory = tempfile::tempdir()?;
        let pool = crate::test_db::migrated_sqlite_pool().await?;
        let observation = test_observation(&pool, directory.path(), true).await;
        let item: stravia_runtime_contract::protocol::ir::AiItem = serde_json::from_value(
            serde_json::json!({
                "role":"tool", "tool_call_id":"read-pdf", "content":[
                    {"type":"tool_result","tool_use_id":"read-pdf","content":{"receipt":"42"},"content_kind":"json","is_error":true},
                    {"type":"file","source":{"type":"base64","media_type":"application/pdf","data":"JVBERg=="},"media_type":"application/pdf"}
                ]
            }),
        )?;
        let expected = serde_json::to_value(&item.content)?;
        let run = test_run(
            &observation,
            "compound-tool-result",
            facts(vec![item.clone()]),
        );
        run.capture_client_tool_results(&[item]);
        run.publish_user_input();
        drop(run);
        observation.flush().await?;
        let events = replayed(&observation).await?;
        let results: Vec<_> = events
            .iter()
            .filter(|event| event.kind == "client_tool_result")
            .flat_map(|event| event.payload["results"].as_array().into_iter().flatten())
            .collect();
        assert_eq!(results.len(), 1);
        assert_eq!(results[0]["tool_id"], "read-pdf");
        assert_eq!(results[0]["content"], expected);
        assert_eq!(results[0]["is_error"], true);
        pool.close().await;
        Ok(())
    }

    #[tokio::test]
    async fn ordinary_tool_payloads_preserve_credentials_and_stay_out_of_visible_output()
    -> anyhow::Result<()> {
        use stravia_runtime_contract::protocol::ir::AiItem;
        let directory = tempfile::tempdir()?;
        let pool = crate::test_db::migrated_sqlite_pool().await?;
        let observation = test_observation(&pool, directory.path(), true).await;
        let observer = observation
            .observe_ingress(IngressStart {
                id: "ingress".into(),
                method: "POST".into(),
                path: "/responses".into(),
                protocol: "responses".into(),
            })
            .admit(
                RunStart {
                    id: "run".into(),
                    principal: "api-key:test".into(),
                    api_key_id: None,
                    api_key_name: None,
                    route_id: "route".into(),
                    model_display_name: None,
                    ingress_protocol: "responses".into(),
                },
                AdmissionFacts {
                    has_new_user: false,
                    ..facts(Vec::new())
                },
            );
        observer.capture_client_tool_results(&[
            AiItem::output_text("not a received tool result"),
            AiItem::function_call_output("plain", serde_json::json!("restored-tool-secret")),
            AiItem::function_call_output(
                "structured",
                serde_json::json!({
                    "api_key": "CLIENT_TOOL_SECRET", "result": "business result",
                }),
            ),
        ]);
        observation.flush().await?;
        let unpublished: i64 = sqlx::query_scalar(
            "SELECT count(*) FROM observation_events WHERE kind='client_tool_result'",
        )
        .fetch_one(&pool)
        .await?;
        assert_eq!(unpublished, 0);
        observer.protect_secrets(["restored-tool-secret"]);
        // 工具续跑没有用户输入也必须发布，重复保护边界不得重复记录。
        observer.publish_user_input();
        observer.publish_user_input();
        observer.record(RunEvent::ClientToolHandoff {
            tool_id: "client".into(),
            name: "local_probe".into(),
            input: Some(Value::Null),
        });
        observer.record(RunEvent::PlatformToolStarted {
            model_turn_id: "turn".into(),
            tool_id: "platform".into(),
            name: "probe".into(),
            input: Some(serde_json::json!({"api_key": "PLATFORM_INPUT_SECRET", "query": "retain"})),
        });
        observer.record(RunEvent::PlatformToolFinished {
            model_turn_id: "turn".into(),
            tool_id: "platform".into(),
            status: "failed".into(),
            duration_ms: 1,
            content: Some(serde_json::json!({
                "error": "restored-tool-secret", "access_token": "PLATFORM_RESULT_SECRET",
            })),
            diagnostics: None,
        });
        observer.record(RunEvent::ModelThinking {
            model_turn_id: "turn".into(),
            attempt_id: "attempt".into(),
            text: "private reasoning".into(),
            parts: vec![serde_json::json!({"type":"thinking","text":"private reasoning"})],
            block_id: types::canonical_item_block_id("private-reasoning", 0),
            item: serde_json::json!({"id":"private-reasoning","content":"private reasoning"}),
            complete: true,
        });
        observer.record(visible_item("public-answer", "public answer"));
        drop(observer);
        observation.flush().await?;
        let events: Vec<(String, Value)> = replayed(&observation)
            .await?
            .into_iter()
            .map(|event| (event.kind, event.payload))
            .collect();
        let results: Vec<_> = events
            .iter()
            .filter(|event| event.0 == "client_tool_result")
            .flat_map(|event| event.1["results"].as_array().into_iter().flatten())
            .collect();
        assert_eq!(results.len(), 2);
        assert_eq!(results[0]["content"], "restored-tool-secret");
        assert_eq!(
            results[1]["content"],
            serde_json::json!({"api_key":"CLIENT_TOOL_SECRET","result":"business result"})
        );
        let handoff = &events
            .iter()
            .find(|event| event.0 == "client_tool_handoff")
            .unwrap()
            .1;
        assert_eq!(handoff.get("input"), Some(&Value::Null));
        let started = &events
            .iter()
            .find(|event| event.0 == "platform_tool_started")
            .unwrap()
            .1;
        assert_eq!(
            started["input"],
            serde_json::json!({"api_key":"PLATFORM_INPUT_SECRET","query":"retain"})
        );
        let finished = &events
            .iter()
            .find(|event| event.0 == "platform_tool_finished")
            .unwrap()
            .1;
        assert_eq!(finished["status"], "failed");
        assert_eq!(
            finished["content"],
            serde_json::json!({"error":"restored-tool-secret","access_token":"PLATFORM_RESULT_SECRET"})
        );
        let thinking: String = events
            .iter()
            .filter(|event| event.0 == "model_thinking")
            .filter_map(|event| event.1["text"].as_str())
            .collect();
        assert_eq!(thinking, "private reasoning");
        assert!(events.iter().all(|event| !matches!(
            event.0.as_str(),
            "model_thinking_delta" | "model_thinking_finished" | "client_visible_content_delta"
        )));
        let visible: String = events
            .iter()
            .filter(|event| event.0 == "client_visible_content")
            .filter_map(|event| event.1["text"].as_str())
            .collect();
        assert_eq!(visible, "public answer");
        let stored = serde_json::to_string(&events)?;
        for retained in [
            "restored-tool-secret",
            "CLIENT_TOOL_SECRET",
            "PLATFORM_INPUT_SECRET",
            "PLATFORM_RESULT_SECRET",
        ] {
            assert!(stored.contains(retained));
        }
        assert!(!stored.contains("not a received tool result"));
        observation.shutdown().await;
        pool.close().await;
        Ok(())
    }

    #[test]
    fn root_id_cache_evicts_oldest_entry_without_clearing_hot_entries() {
        let mut cache = RootIdCache::new(3);
        cache.insert("a".into(), "root-a".into());
        cache.insert("b".into(), "root-b".into());
        cache.insert("c".into(), "root-c".into());
        cache.insert("d".into(), "root-d".into());

        assert_eq!(cache.get("a"), None);
        assert_eq!(cache.get("b"), Some("root-b"));
        assert_eq!(cache.get("c"), Some("root-c"));
        assert_eq!(cache.get("d"), Some("root-d"));

        // Updating an existing entry must not evict another key.
        cache.insert("b".into(), "root-b2".into());
        assert_eq!(cache.get("b"), Some("root-b2"));
        assert_eq!(cache.get("c"), Some("root-c"));
        assert_eq!(cache.get("d"), Some("root-d"));
    }

    #[tokio::test]
    async fn platform_tool_finished_persists_diagnostics_and_preserves_legacy_events_and_recall_isolation()
    -> anyhow::Result<()> {
        let legacy: RunEvent = serde_json::from_value(serde_json::json!({
            "kind": "platform_tool_finished",
            "model_turn_id": "turn-legacy",
            "tool_id": "tool-legacy",
            "status": "completed",
            "duration_ms": 12,
            "content": { "content": "ok" }
        }))?;
        assert!(matches!(
            legacy,
            RunEvent::PlatformToolFinished {
                diagnostics: None,
                ..
            }
        ));

        let directory = tempfile::tempdir()?;
        let pool = crate::test_db::migrated_sqlite_pool().await?;
        let observation = test_observation(&pool, directory.path(), true).await;
        let input = vec![stravia_runtime_contract::protocol::ir::AiItem {
            role: stravia_runtime_contract::protocol::ir::Role::User,
            content: stravia_runtime_contract::protocol::ir::MessageContent::Text(Arc::new(
                "fetch page".into(),
            )),
            tool_calls: None,
            tool_call_id: None,
            meta: None,
        }];
        let run = test_project_run(
            &observation,
            "diag-run",
            Some("project-diag"),
            facts(input.clone()),
        );
        run.capture_user_input(&input);
        run.publish_user_input();
        run.record(RunEvent::PlatformToolStarted {
            model_turn_id: "turn-1".into(),
            tool_id: "tool-1".into(),
            name: "StraviaRead".into(),
            input: Some(serde_json::json!({"path": "https://8.8.8.8/page"})),
        });
        run.record(RunEvent::PlatformToolFinished {
            model_turn_id: "turn-1".into(),
            tool_id: "tool-1".into(),
            status: "completed".into(),
            duration_ms: 45,
            content: Some(serde_json::json!({"content": "clean webpage markdown"})),
            diagnostics: Some(PlatformToolDiagnostics {
                execution_location: Some("worker_offloaded".into()),
                worker_id: Some("worker-99".into()),
                web_provider_id: Some("prov-7".into()),
                fetch_stage: Some("stage2_web_provider".into()),
                fallback_reason: Some("http_403_upgraded".into()),
                attempts: Some(2),
                transferred_bytes: Some(4096),
                extension_metadata: None,
            }),
        });
        run.record(visible_item("diag-answer", "clean webpage answer"));
        run.finish(RunOutcome {
            client_output_committed: true,
            delivery: None,
            delivery_completed_at: Some(writer::now()),
            status: "completed".into(),
            terminal_reason: None,
            generation_node_id: None,
            generation_root_id: None,
        });
        observation.flush().await?;

        let interaction_id: String = sqlx::query_scalar(
            "SELECT interaction_id FROM inference_run_observations WHERE id='diag-run'",
        )
        .fetch_one(&pool)
        .await?;
        let page = observation
            .get_interaction_events(
                &interaction_id,
                InteractionEventsQuery {
                    after_sequence: Some(0),
                    ..Default::default()
                },
            )
            .await?
            .expect("detail events");
        let finished = page
            .runs
            .iter()
            .flat_map(|run| &run.events)
            .find(|event| event.kind == "platform_tool_finished")
            .expect("platform_tool_finished");
        assert_eq!(
            finished.payload["diagnostics"],
            serde_json::json!({
                "execution_location": "worker_offloaded",
                "worker_id": "worker-99",
                "web_provider_id": "prov-7",
                "fetch_stage": "stage2_web_provider",
                "fallback_reason": "http_403_upgraded",
                "attempts": 2,
                "transferred_bytes": 4096
            })
        );

        let recall_tool = observation
            .recall("project-diag", 0)
            .interaction(&interaction_id, &interaction_id)
            .await?
            .expect("recall interaction")
            .tool(1)
            .await?
            .expect("recall tool");
        assert_eq!(recall_tool.results.len(), 1);
        assert_eq!(
            recall_tool.results[0].payload["content"],
            serde_json::json!({"content": "clean webpage markdown"})
        );

        observation.shutdown().await;
        pool.close().await;
        Ok(())
    }

    async fn interrupted_usage(observation: InteractionObservation) -> anyhow::Result<()> {
        type UsageReceiptRow = (String, Option<String>, Option<i64>, Option<i64>);
        #[derive(Default)]
        struct Sink {
            current: AtomicI64,
            receipts: Mutex<Vec<UsageReceiptRow>>,
        }
        #[async_trait::async_trait]
        impl AttemptUsageSink for Sink {
            fn capture_marker(&self, _: &str, _: &str, _: i64) -> Option<String> {
                let value = self.current.load(Ordering::Relaxed);
                (value != 0).then(|| value.to_string())
            }
            async fn record_attempt_usage(
                &self,
                tx: AttemptUsageTx<'_, '_>,
                fact: AttemptUsage<'_>,
            ) -> anyhow::Result<()> {
                const TERMINAL: &str = "SELECT EXISTS(SELECT 1 FROM observation_events WHERE run_id=$1 AND sequence=$2 AND kind='target_attempt_finished')";
                let exists: bool = match tx {
                    AttemptUsageTx::Sqlite(tx) => {
                        sqlx::query_scalar(TERMINAL)
                            .bind(fact.run_id)
                            .bind(fact.source_revision)
                            .fetch_one(tx)
                            .await?
                    }
                    AttemptUsageTx::Postgres(tx) => {
                        sqlx::query_scalar(TERMINAL)
                            .bind(fact.run_id)
                            .bind(fact.source_revision)
                            .fetch_one(tx)
                            .await?
                    }
                };
                anyhow::ensure!(exists && fact.confirmed_at_ms >= fact.started_at_ms);
                self.receipts.lock().push((
                    fact.attempt_id.to_owned(),
                    fact.marker,
                    fact.input_tokens,
                    fact.output_tokens,
                ));
                Ok(())
            }
        }
        let sink = Arc::new(Sink::default());
        observation.install_attempt_usage_sink(sink.clone())?;
        let run = test_run(&observation, "gap", facts(Vec::new()));
        run.record(flow_turn_started("turn"));
        for (id, marker) in [("first", 10), ("second", 0)] {
            sink.current.store(marker, Ordering::Relaxed);
            run.record(flow_attempt_started("turn", id));
            sink.current.store(42, Ordering::Relaxed);
            run.record(RunEvent::UsageConfirmed {
                model_turn_id: "turn".into(),
                attempt_id: id.into(),
                usage: ConfirmedUsage {
                    input_tokens: Some(7),
                    output_tokens: Some(0),
                    ..Default::default()
                },
            });
        }
        observation.flush().await?;
        assert!(sink.receipts.lock().is_empty());
        let terminal = |event: &ObservationEvent| event.kind == "target_attempt_finished";
        assert!(
            !observation
                .inner
                .store
                .replay(0)
                .await?
                .iter()
                .any(terminal)
        );
        drop(run);
        observation.flush().await?;
        let events = observation.inner.store.replay(0).await?;
        assert_eq!(
            *sink.receipts.lock(),
            [
                ("first".into(), Some("10".into()), Some(7), Some(0)),
                ("second".into(), None, Some(7), Some(0)),
            ]
        );
        let attempts: Vec<_> = events.into_iter().filter(terminal).collect();
        assert_eq!(attempts.len(), 2);
        for (event, id) in attempts.iter().zip(["first", "second"]) {
            assert_eq!(event.payload["attempt_id"], id);
            assert_eq!(event.payload["status"], "interrupted");
            assert_eq!(event.payload["usage"]["input_tokens"], 7);
            assert_eq!(event.payload["usage"]["output_tokens"], 0);
        }
        observation.shutdown().await;
        Ok(())
    }

    #[tokio::test]
    async fn sqlite_finalize_activity_preserves_early_usage() -> anyhow::Result<()> {
        let dir = tempfile::tempdir()?;
        let pool = crate::test_db::migrated_sqlite_pool().await?;
        interrupted_usage(test_observation(&pool, dir.path(), false).await).await?;
        pool.close().await;
        Ok(())
    }

    #[tokio::test]
    #[ignore = "requires private PostgreSQL 18 cluster"]
    async fn pg18_reset_and_forest_share_a_safe_cursor_after_clear() -> anyhow::Result<()> {
        use futures::StreamExt;
        use types::{KnownInteraction, RootChangesBaseline};

        let dir = tempfile::tempdir()?;
        let (_cluster, db) = crate::test_db::pg18().await?;
        let pool = sqlx::PgPool::from_native(db.pool().primary().clone());
        let observation = InteractionObservation::new(
            None,
            Some(pool.clone()),
            dir.path().to_path_buf(),
            crate::history_retention::HistoryRetention::new(1),
            false,
            crate::test_db::noop_generations(),
        )
        .await;
        let store = &observation.inner.store;
        let interaction = "INSERT INTO interaction_observations(partition_day,id,principal,root_id,root_run_id,first_route_id,status,started_at,last_active_at)
            VALUES (CURRENT_DATE,'i','p','i','r','route','completed',now(),now())";
        let event = "INSERT INTO observation_events(partition_day, occurred_at, kind, interaction_id) VALUES (CURRENT_DATE,now(),'run_state_changed','i') RETURNING sequence";
        sqlx::query(interaction).execute(&pool).await?;
        sqlx::query(event).execute(&pool).await?;
        let old: i64 = sqlx::query_scalar(event).fetch_one(&pool).await?;
        assert!(old > 1);
        assert_eq!(store.purge_clear_rows().await?.0, ["i"]);
        assert_eq!(store.snapshot_sequence().await?, old);
        for after in [old - 1, old + 1] {
            let mut stream = observation.subscribe(after);
            let reset = tokio::time::timeout(Duration::from_secs(5), stream.next()).await?;
            assert!(
                matches!(reset, Some(ObservationUpdate::ResetRequired { snapshot_sequence }) if snapshot_sequence == old)
            );
        }

        // 取上界后、打开列表读事务前，新的交互和事件一起提交。
        let mut tx = pool.begin().await?;
        sqlx::query(interaction).execute(&mut *tx).await?;
        sqlx::query("INSERT INTO inference_run_observations(partition_day,id,interaction_id,ingress_protocol,route_id,status,debug_enabled,started_at,last_active_at)
            VALUES (CURRENT_DATE,'r','i','http','route','completed',false,now(),now())")
            .execute(&mut *tx).await?;
        let next: i64 = sqlx::query_scalar(event).fetch_one(&mut *tx).await?;
        sqlx::query("UPDATE interaction_observations SET last_event_sequence=$1 WHERE id='i'")
            .bind(next)
            .execute(&mut *tx)
            .await?;
        let forest = store.query_forest(ForestQuery::default());
        tokio::pin!(forest);
        assert!(
            tokio::time::timeout(Duration::from_millis(200), &mut forest)
                .await
                .is_err()
        );
        tx.commit().await?;
        let forest = tokio::time::timeout(Duration::from_secs(5), forest).await??;
        let item = &forest.roots[0].interactions[0];
        assert_eq!(item.last_event_sequence, next);
        let changes = store
            .query_root_changes(RootChangesQuery {
                filters: ForestQuery::default(),
                roots: vec![RootChangesBaseline {
                    root_id: forest.roots[0].id.clone(),
                    after_sequence: forest.snapshot_sequence,
                    known_interactions: vec![KnownInteraction {
                        id: item.id.clone(),
                        last_event_sequence: item.last_event_sequence,
                        matched: item.matched,
                        debug_status: item.debug_status.clone(),
                    }],
                }],
            })
            .await?;
        assert!(!changes.reset_required);
        assert!(changes.changes[0].interactions.is_empty());
        assert_eq!(forest.snapshot_sequence, next);
        let removed = store
            .purge_expired_batch(chrono::Utc::now().timestamp_millis() + 1000)
            .await?;
        assert_eq!(removed.removed_interactions, ["i"]);
        assert_eq!(store.snapshot_sequence().await?, next);

        // 第一批写者结束前又出现新的乱序提交，不能把新快照中的缺口当作回滚。
        let insert = "INSERT INTO observation_events(partition_day, occurred_at, kind) VALUES (CURRENT_DATE, now(), 'run_state_changed') RETURNING sequence";
        for commit in [false, true] {
            let mut writer = pool.begin().await?;
            sqlx::query(insert).execute(&mut *writer).await?;
            let snapshot = store.query_forest(ForestQuery::default());
            tokio::pin!(snapshot);
            assert!(
                tokio::time::timeout(Duration::from_millis(200), &mut snapshot)
                    .await
                    .is_err()
            );
            let mut pending = pool.begin().await?;
            sqlx::query(insert).execute(&mut *pending).await?;
            let latest: i64 = sqlx::query_scalar(insert).fetch_one(&pool).await?;
            writer.commit().await?;
            assert!(
                tokio::time::timeout(Duration::from_millis(200), &mut snapshot)
                    .await
                    .is_err()
            );
            if commit {
                pending.commit().await?;
            } else {
                pending.rollback().await?;
            }
            assert_eq!(
                tokio::time::timeout(Duration::from_secs(5), snapshot)
                    .await??
                    .snapshot_sequence,
                latest
            );
        }
        observation.shutdown().await;
        db.cleanup().await?;
        Ok(())
    }

    #[tokio::test]
    #[ignore = "requires private PostgreSQL 18 cluster"]
    async fn pg18_snapshot_rejects_recurring_gaps_and_stalled_writer() -> anyhow::Result<()> {
        let (_cluster, db) = crate::test_db::pg18().await?;
        let pool = sqlx::PgPool::from_native(db.pool().primary().clone());
        let store = ObservationStore::Postgres(
            pool.clone(),
            crate::flight_recorder::FlightRecorderEngine::degraded(),
        );
        let insert = "INSERT INTO observation_events(partition_day, occurred_at, kind) VALUES (CURRENT_DATE, now(), 'run_state_changed')";
        sqlx::query(insert).execute(&pool).await?;
        let mut writer = pool.begin().await?;
        sqlx::query(insert).execute(&mut *writer).await?;
        let snapshot = store.query_forest(ForestQuery::default());
        tokio::pin!(snapshot);
        // 每轮在屏障采样后制造新缺口，上一轮的写者退出时仍有新的小序号在途。
        for _ in 0..3 {
            assert!(
                tokio::time::timeout(Duration::from_millis(300), &mut snapshot)
                    .await
                    .is_err()
            );
            let mut pending = pool.begin().await?;
            sqlx::query(insert).execute(&mut *pending).await?;
            sqlx::query(insert).execute(&pool).await?;
            writer.commit().await?;
            writer = pending;
        }
        let error = tokio::time::timeout(Duration::from_secs(2), snapshot)
            .await?
            .expect_err("recurring gaps must fail");
        assert!(
            error.to_string().contains("observation snapshot gaps"),
            "{error}"
        );
        let error = tokio::time::timeout(Duration::from_secs(8), store.snapshot_sequence())
            .await?
            .unwrap_err();
        assert!(
            error
                .to_string()
                .contains("observation event insert barrier"),
            "{error}"
        );
        writer.rollback().await?;
        assert_eq!(
            store.snapshot_sequence().await?,
            store.max_sequence().await?
        );
        db.cleanup().await?;
        Ok(())
    }

    #[tokio::test]
    #[ignore = "requires private PostgreSQL 18 cluster"]
    async fn pg18_replay_waits_for_earlier_uncommitted_sequence() -> anyhow::Result<()> {
        use futures::StreamExt;
        let dir = tempfile::tempdir()?;
        let (_cluster, db) = crate::test_db::pg18().await?;
        let pool = sqlx::PgPool::from_native(db.pool().primary().clone());
        let observation = InteractionObservation::new(
            None,
            Some(pool.clone()),
            dir.path().to_path_buf(),
            crate::history_retention::HistoryRetention::new(1),
            false,
            crate::test_db::noop_generations(),
        )
        .await;
        let insert = "INSERT INTO observation_events(partition_day, occurred_at, kind) VALUES (CURRENT_DATE, now(), 'run_state_changed') RETURNING sequence";
        let after: i64 = sqlx::query_scalar(insert).fetch_one(&pool).await?;
        let mut live = observation.subscribe(0);
        let initial = tokio::time::timeout(Duration::from_secs(5), live.next()).await?;
        assert!(matches!(initial, Some(ObservationUpdate::Change(c)) if c.sequence == after));
        let mut a = pool.begin().await?;
        let first: i64 = sqlx::query_scalar(insert).fetch_one(&mut *a).await?;
        let second: i64 = sqlx::query_scalar(insert).fetch_one(&pool).await?;
        let publish = |sequence| -> anyhow::Result<usize> {
            Ok(observation
                .inner
                .updates
                .send(ObservationUpdate::Event(ObservationEvent {
                    sequence,
                    occurred_at: 0,
                    interaction_id: None,
                    run_id: None,
                    rejection_id: None,
                    kind: "run_state_changed".into(),
                    payload: serde_json::Value::Null,
                }))?)
        };
        publish(second)?;
        let mut resumed = observation.subscribe(after);
        let mut expired = observation.subscribe(second + 1);
        assert_eq!(observation.inner.store.max_sequence().await?, second);
        // 列表快照也会被客户端直接拿作 after，不能在事务 A 尚未完成时确认 B。
        let snapshot = observation.inner.store.query_forest(ForestQuery::default());
        tokio::pin!(snapshot);
        assert!(
            tokio::time::timeout(Duration::from_millis(200), &mut snapshot)
                .await
                .is_err()
        );
        for stream in [&mut live, &mut resumed, &mut expired] {
            assert!(
                tokio::time::timeout(Duration::from_millis(200), stream.next())
                    .await
                    .is_err()
            );
        }
        a.commit().await?;
        publish(first)?;
        let snapshot = tokio::time::timeout(Duration::from_secs(5), snapshot).await??;
        assert_eq!(snapshot.snapshot_sequence, second);
        let reset = tokio::time::timeout(Duration::from_secs(5), expired.next()).await?;
        assert!(
            matches!(reset, Some(ObservationUpdate::ResetRequired { snapshot_sequence }) if snapshot_sequence == second)
        );
        let mut aborted = pool.begin().await?;
        sqlx::query(insert).execute(&mut *aborted).await?;
        aborted.rollback().await?;
        let third: i64 = sqlx::query_scalar(insert).fetch_one(&pool).await?;
        publish(third)?;
        for stream in [&mut live, &mut resumed] {
            for expected in [first, second, third] {
                let change = tokio::time::timeout(Duration::from_secs(5), stream.next()).await?;
                assert!(
                    matches!(change, Some(ObservationUpdate::Change(c)) if c.sequence == expected)
                );
            }
        }
        observation.close_subscriptions();
        db.cleanup().await?;
        Ok(())
    }

    #[tokio::test]
    #[ignore = "requires private PostgreSQL 18 cluster"]
    async fn pg18_finalize_activity_preserves_early_usage() -> anyhow::Result<()> {
        let dir = tempfile::tempdir()?;
        let (_cluster, db) = crate::test_db::pg18().await?;
        let observation = InteractionObservation::new(
            None,
            Some(sqlx::PgPool::from_native(db.pool().primary().clone())),
            dir.path().to_path_buf(),
            crate::history_retention::HistoryRetention::new(1),
            false,
            crate::test_db::noop_generations(),
        )
        .await;
        let result = interrupted_usage(observation).await;
        db.cleanup().await?;
        result
    }

    #[tokio::test]
    async fn attempt_usage_sink_settles_once_and_revises_raw_totals_atomically()
    -> anyhow::Result<()> {
        struct Sink(AtomicI64);
        #[async_trait::async_trait]
        impl AttemptUsageSink for Sink {
            fn capture_marker(&self, _: &str, _: &str, _: i64) -> Option<String> {
                Some(self.0.load(Ordering::Relaxed).to_string())
            }
            async fn record_attempt_usage(
                &self,
                tx: AttemptUsageTx<'_, '_>,
                fact: AttemptUsage<'_>,
            ) -> anyhow::Result<()> {
                let AttemptUsageTx::Sqlite(tx) = tx else {
                    unreachable!()
                };
                anyhow::ensure!(fact.marker.as_deref() == Some("21"));
                sqlx::query("INSERT INTO usage_receipts VALUES (?,?,?,?,?,?,?)")
                    .bind(fact.run_id)
                    .bind(fact.attempt_id)
                    .bind(fact.source_revision)
                    .bind(fact.started_at_ms)
                    .bind(fact.confirmed_at_ms)
                    .bind(fact.input_tokens)
                    .bind(fact.output_tokens)
                    .execute(tx)
                    .await?;
                anyhow::ensure!(fact.output_tokens != Some(98), "sink rejected revision");
                Ok(())
            }
        }
        for merged in [false, true] {
            let directory = tempfile::tempdir()?;
            let pool = crate::test_db::migrated_sqlite_pool().await?;
            write_fixture(&pool, "CREATE TABLE usage_receipts(run_id,attempt_id,rev INTEGER PRIMARY KEY,started_at,confirmed_at,i,o)").await?;
            let observation = test_observation(&pool, directory.path(), false).await;
            let sink = Arc::new(Sink(AtomicI64::new(21)));
            observation.install_attempt_usage_sink(sink.clone())?;
            let run = test_run(&observation, "source", facts(Vec::new()));
            run.record(flow_turn_started("turn"));
            run.record(flow_attempt_started("turn", "attempt"));
            sink.0.store(22, Ordering::Relaxed);
            let confirm = |input_tokens, output_tokens| RunEvent::UsageConfirmed {
                model_turn_id: "turn".into(),
                attempt_id: "attempt".into(),
                usage: ConfirmedUsage {
                    input_tokens,
                    output_tokens,
                    cache_read_tokens: Some(40),
                    ..Default::default()
                },
            };
            run.record(confirm(Some(100), None));
            observation.flush().await?;
            assert_eq!(
                sqlx::query_scalar::<_, i64>(
                    "SELECT count(*) FROM observation_events WHERE kind='target_attempt_finished'"
                )
                .fetch_one(&pool)
                .await?,
                0
            );
            assert_eq!(
                sqlx::query_scalar::<_, i64>("SELECT count(*) FROM usage_receipts")
                    .fetch_one(&pool)
                    .await?,
                0
            );
            let terminal = flow_attempt_finished("turn", "attempt", "failed");
            if merged {
                // 同批多次补报，最后入队的时间更早，不能把确认时间倒退到较早的修订。
                let at = writer::now();
                for (event, occurred_at) in [
                    (terminal, at),
                    (confirm(Some(99), None), at + 2),
                    (confirm(Some(100), None), at + 1),
                ] {
                    assert!(
                        observation
                            .inner
                            .writer
                            .try_send(WriterCommand::Event {
                                run_id: run.run_id().into(),
                                event,
                                occurred_at,
                            })
                            .is_ok()
                    );
                }
                run.record(flow_turn_finished("turn", "failed"));
                observation.flush().await?;
                assert_eq!(
                    sqlx::query_scalar::<_, i64>("SELECT confirmed_at FROM usage_receipts")
                        .fetch_one(&pool)
                        .await?,
                    at + 2
                );
            } else {
                run.record(terminal);
                observation.flush().await?;
            }
            run.record(confirm(None, Some(30)));
            observation.flush().await?;
            run.record(confirm(None, Some(30)));
            run.record(confirm(None, Some(0)));
            observation.flush().await?;
            let totals: (i64,i64) = sqlx::query_as("SELECT input_tokens,output_tokens FROM target_attempt_observations WHERE id='attempt'").fetch_one(&pool).await?;
            assert_eq!(totals, (100, 0));
            let receipts: Vec<(i64, Option<i64>)> = sqlx::query_as(
                "SELECT i,o FROM usage_receipts u JOIN target_attempt_observations a ON a.id=u.attempt_id AND a.run_id=u.run_id AND a.started_at=u.started_at WHERE u.confirmed_at>=u.started_at ORDER BY rev",
            ).fetch_all(&pool).await?;
            assert_eq!(receipts, [(100, None), (100, Some(30)), (100, Some(0))]);
            if merged {
                run.record(confirm(None, Some(98)));
            } else {
                write_fixture(&pool, "CREATE TRIGGER fail_revision BEFORE INSERT ON observation_events BEGIN SELECT RAISE(ABORT,'rollback'); END;").await?;
                run.record(confirm(None, Some(99)));
            }
            assert!(observation.flush().await.is_err());
            let persisted: (i64, i64, i64) = sqlx::query_as("SELECT input_tokens,output_tokens, (SELECT count(*) FROM usage_receipts) FROM target_attempt_observations WHERE id='attempt'").fetch_one(&pool).await?;
            assert_eq!(persisted, (100, 0, 3));
            observation.stop_background();
            drop(run);
            drop(observation);
            pool.close().await;
        }
        Ok(())
    }

    #[tokio::test]
    #[ignore = "requires private PostgreSQL 18 cluster"]
    async fn pg18_attempt_usage_sink_rolls_back_rejected_revision() -> anyhow::Result<()> {
        struct Sink;
        #[async_trait::async_trait]
        impl AttemptUsageSink for Sink {
            async fn record_attempt_usage(
                &self,
                tx: AttemptUsageTx<'_, '_>,
                fact: AttemptUsage<'_>,
            ) -> anyhow::Result<()> {
                let AttemptUsageTx::Postgres(tx) = tx else {
                    unreachable!()
                };
                sqlx::query("INSERT INTO usage_receipts VALUES ($1,$2)")
                    .bind(fact.source_revision)
                    .bind(fact.output_tokens)
                    .execute(tx)
                    .await?;
                anyhow::ensure!(fact.output_tokens != Some(99), "sink rejected revision");
                Ok(())
            }
        }
        let (_cluster, db) = crate::test_db::pg18().await?;
        let pool = sqlx::postgres::PgPoolOptions::new()
            .max_connections(1)
            .connect(db.database_url())
            .await?;
        sqlx::query("CREATE TABLE usage_receipts(rev bigint PRIMARY KEY, output bigint)")
            .execute(&pool)
            .await?;
        let dir = tempfile::tempdir()?;
        let observation = InteractionObservation::new(
            None,
            Some(pool.clone()),
            dir.path().to_path_buf(),
            crate::history_retention::HistoryRetention::new(1),
            false,
            crate::test_db::noop_generations(),
        )
        .await;
        observation.install_attempt_usage_sink(Arc::new(Sink))?;
        let run = test_run(&observation, "source", facts(Vec::new()));
        run.record(flow_turn_started("turn"));
        run.record(flow_attempt_started("turn", "attempt"));
        let confirm = |output| RunEvent::UsageConfirmed {
            model_turn_id: "turn".into(),
            attempt_id: "attempt".into(),
            usage: ConfirmedUsage {
                output_tokens: Some(output),
                ..Default::default()
            },
        };
        run.record(confirm(10));
        run.record(flow_attempt_finished("turn", "attempt", "failed"));
        observation.flush().await?;
        run.record(confirm(20));
        observation.flush().await?;
        run.record(confirm(99));
        assert!(observation.flush().await.is_err());
        let receipts: Vec<i64> =
            sqlx::query_scalar("SELECT output FROM usage_receipts ORDER BY rev")
                .fetch_all(&pool)
                .await?;
        assert_eq!(receipts, [10, 20]);
        let persisted: i64 = sqlx::query_scalar(
            "SELECT output_tokens FROM target_attempt_observations WHERE id='attempt'",
        )
        .fetch_one(&pool)
        .await?;
        assert_eq!(persisted, 20);
        observation.stop_background();
        drop(run);
        drop(observation);
        pool.close().await;
        db.cleanup().await?;
        Ok(())
    }

    #[tokio::test]
    async fn buffered_finish_preserves_confirmation_across_barrier_or_rollback()
    -> anyhow::Result<()> {
        for rollback in [false, true] {
            let directory = tempfile::tempdir()?;
            let pool = crate::test_db::migrated_sqlite_pool().await?;
            let observation = test_observation(&pool, directory.path(), false).await;
            let run = test_run(&observation, "buffered", facts(Vec::new()));
            run.record(flow_turn_started("turn"));
            run.record(flow_attempt_started("turn", "attempt"));
            run.record(RunEvent::UsageConfirmed {
                model_turn_id: "turn".into(),
                attempt_id: "attempt".into(),
                usage: ConfirmedUsage {
                    input_tokens: Some(13),
                    ..Default::default()
                },
            });
            observation.flush().await?;
            let usage = ConfirmedUsage {
                output_tokens: Some(7),
                ..Default::default()
            };
            let revision = RunEvent::UsageConfirmed {
                model_turn_id: "turn".into(),
                attempt_id: "attempt".into(),
                usage: usage.clone(),
            };
            let mut finish = flow_attempt_finished("turn", "attempt", "completed");
            if rollback {
                write_fixture(&pool, "CREATE TRIGGER fail_turn BEFORE INSERT ON observation_events WHEN NEW.kind='model_turn_finished' BEGIN SELECT RAISE(ABORT,'missing turn event'); END;").await?;
                if let RunEvent::TargetAttemptFinished { usage: own, .. } = &mut finish {
                    *own = Some(usage);
                }
                run.record(revision);
                run.record(finish);
                run.record(flow_turn_finished("turn", "completed"));
                assert!(observation.flush().await.is_err());
            } else {
                run.record(finish);
                // 明确跨提交边界：修订必须给后续订阅读者新序号，不能覆盖旧快照。
                observation.flush().await?;
                run.record(RunEvent::ModelThinking {
                    model_turn_id: "turn".into(),
                    attempt_id: "attempt".into(),
                    text: "reason".into(),
                    parts: Vec::new(),
                    block_id: types::canonical_item_block_id("attempt", 0),
                    item: serde_json::json!({"id":"attempt","content":"reason"}),
                    complete: true,
                });
                run.record(revision);
                observation.flush().await?;
                let events = replayed(&observation).await?;
                let finishes = events_of(&events, Some("buffered"), "target_attempt_finished");
                let [first, revision] = finishes.as_slice() else {
                    anyhow::bail!("missing committed usage revision");
                };
                assert!(first.sequence < revision.sequence);
                assert_eq!(first.payload["usage"]["input_tokens"], 13);
                assert!(first.payload["usage"]["output_tokens"].is_null());
                assert_eq!(revision.payload["usage"]["input_tokens"], 13);
                assert_eq!(revision.payload["usage"]["output_tokens"], 7);
            }
            let saved: (Option<i64>,Option<i64>) = sqlx::query_as("SELECT input_tokens,output_tokens FROM target_attempt_observations WHERE id='attempt'").fetch_one(&pool).await?;
            assert_eq!(saved, (Some(13), Some(7)), "rollback={rollback}");
            observation.stop_background();
            drop(run);
            drop(observation);
            pool.close().await;
        }
        Ok(())
    }

    #[tokio::test]
    async fn thinking_is_live_until_run_finish_and_persists_once_across_turns() -> anyhow::Result<()>
    {
        use futures::StreamExt;
        let directory = tempfile::tempdir()?;
        let pool = crate::test_db::migrated_sqlite_pool().await?;
        let observation = test_observation(&pool, directory.path(), false).await;
        let run = test_run(&observation, "deferred-thinking", facts(Vec::new()));
        for (turn, attempt, text) in [("t1", "a1", "reason one"), ("t2", "a2", "reason two")] {
            run.record(flow_turn_started(turn));
            run.record(flow_attempt_started(turn, attempt));
            run.record(RunEvent::ModelThinkingDelta {
                item_ordinal: 0,
                part_index: (false, 0),
                model_turn_id: turn.into(),
                attempt_id: attempt.into(),
                text: "reason".into(),
            });
            for _ in 0..2 {
                run.record(RunEvent::ModelThinking {
                    model_turn_id: turn.into(),
                    attempt_id: attempt.into(),
                    text: text.into(),
                    parts: Vec::new(),
                    block_id: types::canonical_item_block_id(attempt, 0),
                    item: serde_json::json!({"id":attempt,"content":text}),
                    complete: true,
                });
            }
            run.record(flow_attempt_finished(turn, attempt, "completed"));
            run.record(flow_turn_finished(turn, "completed"));
            observation.flush().await?;
        }
        run.record(visible_item(run.run_id(), "visible answer"));
        let before = replayed(&observation).await?;
        let visible = only_event(&before, Some(run.run_id()), "client_visible_content");
        assert_eq!(visible.payload["text"], "visible answer");
        let interaction = visible.interaction_id.clone().unwrap();
        let mut selected = observation.subscribe_live(interaction);
        assert!(matches!(selected.next().await,
            Some(ObservationUpdate::LiveSnapshot { blocks }) if blocks.iter().map(|b| b.text.as_str()).collect::<Vec<_>>() == ["reason one", "reason two"]));
        assert!(events_of(&before, Some(run.run_id()), "model_thinking").is_empty());
        let count: i64 =
            sqlx::query_scalar("SELECT COUNT(*) FROM observation_events WHERE kind='model_thinking' AND item_ordinal IS NOT NULL")
                .fetch_one(&pool)
                .await?;
        assert_eq!(count, 0);
        run.finish(RunOutcome {
            client_output_committed: true,
            delivery: None,
            delivery_completed_at: None,
            status: "completed".into(),
            terminal_reason: None,
            generation_node_id: None,
            generation_root_id: None,
        });
        let after = replayed(&observation).await?;
        let items = events_of(&after, Some(run.run_id()), "model_thinking");
        assert_eq!(items.len(), 2);
        for (item, (turn, attempt, text)) in items
            .iter()
            .zip([("t1", "a1", "reason one"), ("t2", "a2", "reason two")])
        {
            assert_eq!(item.payload["model_turn_id"], turn);
            assert_eq!(item.payload["attempt_id"], attempt);
            assert_eq!(item.payload["text"], text);
            assert!(
                item.payload["receive_order"].as_u64().unwrap()
                    < visible.payload["receive_order"].as_u64().unwrap()
            );
            assert!(item.sequence > visible.sequence);
        }
        drop(run);
        observation.shutdown().await;
        pool.close().await;
        Ok(())
    }
}
