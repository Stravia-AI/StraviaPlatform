use std::collections::HashMap;
use std::sync::{Arc, OnceLock};

/// 同一尝试按 `source_revision` 递增的已结算快照，不是增量。时间为事件发生的 Unix 毫秒，
/// 输入、输出均为未经管理报表折算的总量；未知字段保留 None。
#[derive(Clone)]
pub struct AttemptUsage<'a> {
    pub run_id: &'a str,
    pub attempt_id: &'a str,
    pub source_revision: i64,
    pub started_at_ms: i64,
    pub confirmed_at_ms: i64,
    pub input_tokens: Option<i64>,
    pub output_tokens: Option<i64>,
    /// 开始事件发生时捕获的不透明标记；没有捕获则为 None，不从当前状态补推。
    pub marker: Option<String>,
}

/// 当前观测命令写事务的连接借用；保存点、提交和回滚由观测写者负责。
pub enum AttemptUsageTx<'a, 'c> {
    Sqlite(&'a mut sqlx::SqliteConnection<'c>),
    Postgres(&'a mut sqlx::PgConnection<'c>),
}

/// 接收有开始投影的尝试终态和迟到修订。提前确认先并入终态，不单独交付。
#[async_trait::async_trait]
pub trait AttemptUsageSink: Send + Sync {
    /// 在尝试开始入队前同步调用，不得阻塞或执行 I/O。标记仅在本次 Run 内存中保留，
    /// 同一次尝试的终态与所有修订共用该值，不写入诊断事件或报表。
    fn capture_marker(
        &self,
        _run_id: &str,
        _attempt_id: &str,
        _started_at_ms: i64,
    ) -> Option<String> {
        None
    }

    /// 只在给定事务上幂等写入，不另取连接、不做外部 I/O。错误回滚当前观测命令；
    /// 即使返回成功，外围批事务仍可能回滚。
    async fn record_attempt_usage(
        &self,
        tx: AttemptUsageTx<'_, '_>,
        usage: AttemptUsage<'_>,
    ) -> anyhow::Result<()>;
}

pub(super) type SinkSlot = Arc<OnceLock<InstalledSink>>;
type AttemptMarkersByRun = HashMap<String, HashMap<String, (i64, Option<String>)>>;

pub(super) struct InstalledSink {
    sink: Arc<dyn AttemptUsageSink>,
    markers: parking_lot::Mutex<AttemptMarkersByRun>,
}

impl InstalledSink {
    pub(super) fn new(sink: Arc<dyn AttemptUsageSink>) -> Self {
        Self {
            sink,
            markers: Default::default(),
        }
    }

    pub(super) fn capture(&self, run_id: &str, attempt_id: &str, at: i64) {
        // 未捕获也是首次开始的结果；重发开始事件不能从新状态补推。
        // 同一 Run 的发送由 event_boundary 串行化。不能持有跨 Run 的锁调用扩展。
        if self
            .markers
            .lock()
            .get(run_id)
            .is_some_and(|run| run.contains_key(attempt_id))
        {
            return;
        }
        let marker = self.sink.capture_marker(run_id, attempt_id, at);
        self.markers
            .lock()
            .entry(run_id.to_owned())
            .or_default()
            .entry(attempt_id.to_owned())
            .or_insert((at, marker));
    }

    pub(super) fn forget(&self, run_id: &str) {
        self.markers.lock().remove(run_id);
    }
}

tokio::task_local! {
    // 每个实例的写者拥有独立槽位；不能把一个实例的快照投递到另一个实例。
    pub(super) static SINK: SinkSlot;
    // 合并到尚未刷盘的终态时，修订时间不能倒退到尝试结束时刻。
    pub(super) static CONFIRMED_AT: i64;
}

pub(super) fn sink() -> Option<Arc<dyn AttemptUsageSink>> {
    SINK.try_with(|slot| slot.get().map(|s| s.sink.clone()))
        .ok()
        .flatten()
}

impl AttemptUsageTx<'_, '_> {
    pub(super) async fn deliver(
        mut self,
        sink: &dyn AttemptUsageSink,
        attempt_id: &str,
        source_revision: i64,
        at: i64,
    ) -> anyhow::Result<()> {
        // 仅安装接收器时才读取同一事务内合并后的投影。缺失开始行的诊断事实不推算用量。
        const SQL: &str = "SELECT run_id,started_at,input_tokens,output_tokens FROM target_attempt_observations WHERE id=$1 AND usage_recorded AND finished_at IS NOT NULL";
        let (run_id, started_at_ms, input_tokens, output_tokens): (
            String,
            i64,
            Option<i64>,
            Option<i64>,
        ) = match &mut self {
            Self::Sqlite(tx) => {
                sqlx::query_as(SQL)
                    .bind(attempt_id)
                    .fetch_one(&mut **tx)
                    .await?
            }
            Self::Postgres(tx) => {
                sqlx::query_as("SELECT run_id,(extract(epoch from started_at)*1000)::bigint,input_tokens,output_tokens FROM target_attempt_observations WHERE id=$1 AND usage_recorded AND finished_at IS NOT NULL")
                    .bind(attempt_id)
                    .fetch_one(&mut **tx)
                    .await?
            }
        };
        let marker = SINK.with(|slot| {
            let markers = slot.get()?.markers.lock();
            let (at, marker) = markers.get(&run_id)?.get(attempt_id)?;
            marker.clone().filter(|_| *at == started_at_ms)
        });
        sink.record_attempt_usage(
            self,
            AttemptUsage {
                run_id: &run_id,
                attempt_id,
                source_revision,
                started_at_ms,
                confirmed_at_ms: CONFIRMED_AT.try_with(|t| *t).unwrap_or(at),
                input_tokens,
                output_tokens,
                marker,
            },
        )
        .await
    }
}
