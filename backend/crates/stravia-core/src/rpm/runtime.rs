use super::gcra::{Bucket as DestinationWindow, Rate};
use std::collections::HashMap;
use std::sync::atomic::Ordering::Relaxed;
use std::sync::{Arc, OnceLock};
use std::time::Duration;

use parking_lot::Mutex;
use stravia_runtime_contract::{CancellationToken, Deadline};
use tokio::time::Instant;

use super::RpmConfig;

#[cfg(test)]
const WINDOW: Duration = Duration::from_secs(60);

tokio::task_local! {
    static ROOT_REQUEST: RootRequest;
}

pub(crate) fn current_root_request() -> RootRequest {
    ROOT_REQUEST.try_with(Clone::clone).unwrap_or_default()
}

pub(crate) async fn scope_root_request<F: Future>(root: RootRequest, future: F) -> F::Output {
    ROOT_REQUEST.scope(root, future).await
}

#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub(crate) enum DestinationKey {
    Provider {
        provider_id: String,
        model: String,
    },
    Worker {
        worker_id: String,
        engine_id: String,
        model: String,
    },
}

impl DestinationKey {
    pub(crate) fn for_target(target: &crate::router::selector::SelectedTarget) -> Self {
        Self::for_destination(&target.destination)
    }

    pub(crate) fn for_destination(destination: &crate::db::identity::TargetDestination) -> Self {
        match destination {
            crate::db::identity::TargetDestination::Model {
                provider_id,
                model_id,
            } => Self::for_provider(provider_id.as_str(), model_id.as_str()),
            crate::db::identity::TargetDestination::WorkerEngine {
                worker_id,
                engine_id,
                model_id,
            } => Self::for_worker(worker_id.as_str(), engine_id.as_str(), model_id.as_str()),
        }
    }

    pub(crate) fn for_provider(provider_id: &str, model: &str) -> Self {
        Self::Provider {
            provider_id: provider_id.to_owned(),
            model: model.to_owned(),
        }
    }

    pub(crate) fn for_worker(worker_id: &str, engine_id: &str, model: &str) -> Self {
        Self::Worker {
            worker_id: worker_id.to_owned(),
            engine_id: engine_id.to_owned(),
            model: model.to_owned(),
        }
    }
}

#[derive(Clone, Default)]
pub(crate) struct RootRequest {
    shared: Arc<RootState>,
    // 同轮重选、发送共享租约；并行隐藏轮次只共享根预算。
    admission: Arc<Mutex<Option<AdmissionLease>>>,
    pub(crate) cooldown: crate::router::selector::CooldownAttempts,
    /// Fresh for each Inference Run; clones follow all internal execution tasks.
    pub(crate) confirmed_usage: crate::run_usage::ConfirmedUsageLedger,
}

// 与 RPM 限流是否开启无关。已认证入口写一次，流、Agent 和后台任务继承同一个根。
#[derive(Default)]
struct RootState {
    wait: Mutex<RootWait>,
    key_project: OnceLock<(String, String)>,
}

impl RootRequest {
    pub(crate) fn for_admission(&self) -> Self {
        Self {
            admission: Default::default(),
            ..self.clone()
        }
    }

    pub(crate) fn finish_admission(&self) {
        self.admission.lock().take();
    }

    pub(crate) fn bind_key_project(&self, key_id: &str, project_id: &str) {
        assert!(
            self.shared
                .key_project
                .set((key_id.into(), project_id.into()))
                .is_ok(),
            "a root request cannot be authenticated twice"
        );
    }

    pub(crate) fn key_project(&self, key_id: &str) -> Option<&str> {
        let (key, project) = self.shared.key_project.get()?;
        (key == key_id && !project.is_empty()).then_some(project)
    }
}

/// 独立调用公开工具时沿用入口项目；已有根（含换绑前的根）绝不能用后来的上下文覆盖。
pub(crate) async fn scope_if_absent<F: Future>(
    root: impl FnOnce() -> RootRequest,
    work: F,
) -> F::Output {
    if ROOT_REQUEST.try_with(|_| ()).is_ok() {
        return work.await;
    }
    scope_root_request(root(), work).await
}

#[derive(Default)]
struct RootWait {
    total: WaitClock,
    preferred: WaitClock,
    waiters: usize,
}

// 并发等待只计墙钟并集。结束最后一个活跃周期才暂停，不计生成和工具执行。
#[derive(Default)]
struct WaitClock {
    used: Duration,
    active_since: Option<Instant>,
    active: usize,
}

impl WaitClock {
    fn deadline(&self, now: Instant, budget_ms: u64) -> Instant {
        self.active_since.unwrap_or(now)
            + Duration::from_millis(budget_ms).saturating_sub(self.used)
    }

    fn start(&mut self, now: Instant) {
        self.active_since.get_or_insert(now);
        self.active += 1;
    }

    fn finish(&mut self, now: Instant) {
        self.active -= 1;
        if self.active == 0 {
            self.used += now - self.active_since.take().expect("active admission");
        }
    }
}

struct AdmissionLease {
    shared: Arc<RootState>,
    deadline: Instant,
    preferred: bool,
}

impl Drop for AdmissionLease {
    fn drop(&mut self) {
        let mut wait = self.shared.wait.lock();
        let now = Instant::now();
        wait.total.finish(now);
        if self.preferred {
            wait.preferred.finish(now);
        }
    }
}

#[cfg(test)]
type ValidationGate = (Arc<tokio::sync::Notify>, Arc<tokio::sync::Notify>);

#[derive(Clone)]
pub struct RouteScheduler {
    pub(crate) policy: crate::router::RoutePolicyState,
    // 发送之间共享读侧；发布只与注册表的单次同步投递互斥，不等待数据库或节点响应。
    worker_publication: Arc<parking_lot::RwLock<()>>,
    inner: Arc<Mutex<State>>,
    changed: Arc<tokio::sync::Notify>,
    published: Arc<tokio::sync::Notify>,
    #[cfg(test)]
    pub(crate) wait_started: Arc<tokio::sync::Notify>,
    #[cfg(test)]
    pub(crate) validation_gate: Arc<Mutex<Option<ValidationGate>>>,
    #[cfg(test)]
    pub(crate) capture_send: Arc<Mutex<Option<tokio::sync::oneshot::Sender<SendAdmission>>>>,
}

/// 仅供隔离 HTTP 测试安排并发顺序，不改变准入结果。
#[cfg(feature = "test-support")]
#[derive(Clone, Copy, PartialEq, Eq)]
pub enum TextAdmissionPoint {
    Recheck,
    Reserved,
    BeforeSend,
    Waiting,
}

#[cfg(feature = "test-support")]
struct TextGate {
    point: TextAdmissionPoint,
    entered: tokio::sync::oneshot::Sender<()>,
    release: tokio::sync::oneshot::Receiver<()>,
}

#[cfg(feature = "test-support")]
impl RouteScheduler {
    /// 暂停本实例下一笔经过指定阶段的请求，释放或丢弃发送端后继续。
    pub fn pause_next_text_at(
        &self,
        point: TextAdmissionPoint,
    ) -> (
        tokio::sync::oneshot::Receiver<()>,
        tokio::sync::oneshot::Sender<()>,
    ) {
        let (entered, inside) = tokio::sync::oneshot::channel();
        let (resume, release) = tokio::sync::oneshot::channel();
        let gate = TextGate {
            point,
            entered,
            release,
        };
        assert!(self.inner.lock().text_gate.replace(gate).is_none());
        (inside, resume)
    }

    pub(crate) async fn pause_text_at(&self, point: TextAdmissionPoint) {
        let gate = self
            .inner
            .lock()
            .text_gate
            .take_if(|gate| gate.point == point);
        if let Some(gate) = gate {
            let _ = gate.entered.send(());
            let _ = gate.release.await;
        }
    }
}

// FIFO 许可随选中的策略存活。发送推进桶时提前归还，不能让上游长流占住队首。
// 高 RPM 单目标在排队时只允许队首准备发送，吞吐可能受异步准备耗时限制。
pub(crate) type RecheckTurn = Arc<Mutex<Option<tokio::sync::OwnedSemaphorePermit>>>;

#[derive(Default)]
struct RecheckQueue {
    gate: std::sync::Weak<tokio::sync::Semaphore>,
    active: std::sync::Weak<Mutex<Option<tokio::sync::OwnedSemaphorePermit>>>,
}

#[derive(Default)]
struct State {
    counters: Arc<super::metrics::Counters>,
    #[cfg(feature = "test-support")]
    text_gate: Option<TextGate>,
    config: RpmConfig,
    limits: HashMap<DestinationKey, i32>,
    providers: HashMap<String, (i32, DestinationWindow)>,
    windows: HashMap<DestinationKey, DestinationWindow>,
    waiting_roots: usize,
    rechecks: HashMap<DestinationKey, RecheckQueue>,
    version: u64,
    // 只标记配置或绑定发布；Worker 退预留不能让无关 Provider 重做异步资格检查。
    last_publication: u64,
}

impl State {
    fn publish(&mut self) {
        self.version += 1;
        self.last_publication = self.version;
    }
}

/// 纯 Provider 等待只关心配置和绑定；含 Worker 的路由还须响应预留释放。
pub(crate) enum WaitVersion {
    SingleProvider(u64, DestinationKey),
    Provider(u64),
    WithWorker(u64),
}

impl WaitVersion {
    pub(crate) fn for_route(version: u64, route: &crate::db::models::RouteConfig) -> Self {
        let mut enabled = route.targets.iter().filter(|target| target.enabled);
        if let Some(target) = enabled.next()
            && target.destination.as_provider().is_some()
            && enabled.next().is_none()
        {
            return Self::SingleProvider(
                version,
                DestinationKey::for_destination(&target.destination),
            );
        }
        if route
            .targets
            .iter()
            .any(|target| target.enabled && target.destination.as_worker().is_some())
        {
            Self::WithWorker(version)
        } else {
            Self::Provider(version)
        }
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum BusyScope {
    Provider,
    Destination,
}

impl State {
    fn provider(&self, key: &DestinationKey) -> Option<&(i32, DestinationWindow)> {
        let DestinationKey::Provider { provider_id, .. } = key else {
            return None;
        };
        self.providers.get(provider_id)
    }

    fn destination_limit(&self, key: &DestinationKey) -> Option<i32> {
        self.limits.get(key).copied().or_else(|| {
            // 仅设账号上限时，恢复中的模型独立慢启动，不拉长其他兄弟模型的间隔。
            self.windows.get(key)?.recovered?;
            Some(self.provider(key)?.0)
        })
    }

    fn reconcile_windows(&mut self, now: Instant) {
        self.windows.retain(|key, window| {
            window.recovered = super::gcra::active_recovery(window.recovered, now);
            if self.limits.contains_key(key) || (window.recovered.is_some() && matches!(key, DestinationKey::Provider { provider_id, .. } if self.providers.contains_key(provider_id))) {
                return true;
            }
            // 不限期间不保留债务；在途资格仍由原 guard 释放。
            window.reset();
            window.recovered = None;
            window.pending != 0
        });
    }

    fn blocked(&mut self, key: &DestinationKey, now: Instant) -> Option<(Instant, BusyScope)> {
        if let Some(window) = self.windows.get_mut(key)
            && window.recovered.is_some()
            && super::gcra::active_recovery(window.recovered, now).is_none()
        {
            window.recovered = None;
            if window.pending == 0 && !self.limits.contains_key(key) {
                self.windows.remove(key);
            }
        }
        let provider = self
            .provider(key)
            .and_then(|(limit, b)| b.blocked_until(*limit, 0, now));
        let dest = self.destination_limit(key).and_then(|limit| {
            let b = self.windows.get(key)?;
            b.blocked_until(limit, b.pending, now)
        });
        provider.max(dest).map(|at| {
            (
                at,
                if provider.is_some() {
                    BusyScope::Provider
                } else {
                    BusyScope::Destination
                },
            )
        })
    }
}

/// 预留一次 Worker 发送资格，不持锁等待实例准入。未提交即丢弃会释放资格并唤醒等待者。
#[must_use]
pub(crate) struct WorkerReservation<'a> {
    admission: &'a RouteScheduler,
    key: Option<DestinationKey>,
    confirmed: bool,
}

impl WorkerReservation<'_> {
    /// 实例提交前确认；派发时仍须复核，不能沿用等待 COMMIT 回执前的限额。
    pub(crate) fn confirm(&mut self) -> bool {
        let key = self.key.as_ref().expect("live reservation");
        let mut state = self.admission.inner.lock();
        let limit = state.limits.get(key).copied();
        let window = state.windows.get_mut(key).expect("reserved destination");
        // 复核时扣除自身，若超额就在同一临界区让出已确认资格，避免所有竞争者互相否决。
        if self.confirmed {
            self.confirmed = false;
            window.confirmed -= 1;
        }
        if let Some(limit) = limit
            && window
                .blocked_until(limit, window.confirmed, Instant::now())
                .is_some()
        {
            return false;
        }
        window.confirmed += 1;
        self.confirmed = true;
        true
    }

    /// 仅包住注册表提交，不含实例事务和任务结果。Pending 必须表示尚未入队，
    /// 因为此时会释放发布读锁，下次 poll 重新竞争。注册表从 try_send 成功到返回
    /// 成功句柄必须在同一 poll 内完成，不能挂起。若改为异步回执，须在入队点完成
    /// 限额复核与发送记账，不能等到收到回执才记账。
    /// None 表示没有投递，调用方须丢弃选路预留并按原根预算重新选择。
    pub(crate) async fn submit<T, E>(
        mut self,
        submit: impl Future<Output = Result<T, E>>,
        cancellation: &CancellationToken,
        deadline: &Deadline,
    ) -> Option<Result<T, E>> {
        use std::task::Poll;
        let admission = self.admission;
        tokio::pin!(submit);
        std::future::poll_fn(|cx| {
            let _publication = admission.worker_publication.read();
            if cancellation.is_cancelled() || deadline.is_exceeded() || !self.confirm() {
                return Poll::Ready(None);
            }
            let result = std::task::ready!(submit.as_mut().poll(cx));
            if result.is_ok() {
                self.commit();
            }
            Poll::Ready(Some(result))
        })
        .await
    }

    fn commit(&mut self) {
        debug_assert!(self.confirmed);
        self.finish(true);
    }

    fn finish(&mut self, sent: bool) {
        let Some(key) = self.key.take() else { return };
        let mut state = self.admission.inner.lock();
        let limit = state.limits.get(&key).copied();
        let window = state.windows.get_mut(&key).expect("reserved destination");
        window.pending -= 1;
        if self.confirmed {
            window.confirmed -= 1;
        }
        if let Some(limit) = limit {
            if sent {
                window.commit(limit, Instant::now());
            } else {
                state.version += 1;
                drop(state);
                self.admission.changed.notify_waiters();
            }
        } else if window.pending == 0 {
            state.windows.remove(&key);
        }
    }
}

impl Drop for WorkerReservation<'_> {
    fn drop(&mut self) {
        self.finish(false);
    }
}

#[derive(Clone, Debug)]
pub(crate) enum AdmissionError {
    Busy(BusyScope),
    WorkerSlotBusy,
    WorkerQueueFull,
    Rejected(stravia_runtime_contract::model_turn::ModelTurnError),
    Exhausted { retry_after: Option<Duration> },
    QueueFull,
    Cancelled,
    Deadline,
}

impl AdmissionError {
    pub(crate) fn model_error(&self) -> stravia_runtime_contract::model_turn::ModelTurnError {
        use stravia_runtime_contract::model_turn::ModelTurnError;
        match self {
            Self::Rejected(error) => error.clone(),
            Self::Busy(scope) => ModelTurnError::new(
                if *scope == BusyScope::Provider {
                    "provider_rpm_busy"
                } else {
                    "target_rpm_busy"
                },
                "Target RPM allowance changed before sending",
            ),
            Self::WorkerSlotBusy => ModelTurnError::new(
                "worker_slot_busy",
                "Worker capacity slots are busy and wait budget exhausted",
            ),
            Self::WorkerQueueFull => {
                ModelTurnError::new("worker_queue_full", "Worker capacity waiting queue is full")
            }
            Self::Exhausted { retry_after } => {
                let mut error = ModelTurnError::new(
                    "target_rpm_exceeded",
                    "Target RPM admission wait budget exhausted",
                );
                error.retry_after_secs =
                    retry_after.map(|wait| wait.as_secs() + u64::from(wait.subsec_nanos() != 0));
                error
            }
            Self::QueueFull => {
                ModelTurnError::new("target_rpm_queue_full", "Target RPM waiting queue is full")
            }
            Self::Cancelled => ModelTurnError::new("cancelled", "Target RPM admission cancelled"),
            Self::Deadline => ModelTurnError::new(
                "deadline_exceeded",
                "Target RPM admission deadline exceeded",
            ),
        }
    }
}

pub(crate) struct WorkerWaitSlotGuard {
    admission: RouteScheduler,
}

impl Drop for WorkerWaitSlotGuard {
    fn drop(&mut self) {
        let mut state = self.admission.inner.lock();
        state.waiting_roots = state.waiting_roots.saturating_sub(1);
    }
}

#[cfg(test)]
impl Default for RouteScheduler {
    fn default() -> Self {
        Self::new(Default::default())
    }
}

impl RouteScheduler {
    pub(crate) fn new(policy: crate::router::RoutePolicyState) -> Self {
        Self {
            inner: Arc::new(Mutex::new(State {
                counters: policy.counters.clone(),
                ..Default::default()
            })),
            policy,
            worker_publication: Default::default(),
            changed: Default::default(),
            published: Default::default(),
            #[cfg(test)]
            wait_started: Default::default(),
            #[cfg(test)]
            validation_gate: Default::default(),
            #[cfg(test)]
            capture_send: Default::default(),
        }
    }
    pub fn target_status(&self, key: &str) -> crate::router::TargetRuntimeStatus {
        self.policy.target_status(key)
    }
    pub fn clear_pricing(&self) {
        self.policy.clear_pricing();
    }

    pub(crate) fn changed_notify(&self) -> &Arc<tokio::sync::Notify> {
        &self.changed
    }

    pub(crate) fn default_worker_wait_ms(&self) -> u64 {
        self.inner.lock().config.total_wait_ms
    }

    pub(crate) fn is_target_rpm_blocked(
        &self,
        target: &crate::router::selector::SelectedTarget,
        now: Instant,
    ) -> Option<Instant> {
        let mut state = self.inner.lock();
        Self::next_at(&mut state, &DestinationKey::for_target(target), now)
    }

    pub(crate) fn try_acquire_worker_wait_slot(
        &self,
    ) -> Result<WorkerWaitSlotGuard, AdmissionError> {
        let mut state = self.inner.lock();
        if state.waiting_roots >= state.config.queue_capacity {
            return Err(AdmissionError::WorkerQueueFull);
        }
        state.waiting_roots += 1;
        Ok(WorkerWaitSlotGuard {
            admission: self.clone(),
        })
    }

    /// 在实例计次前原子占位。无限额时也保留在途数，以便准入期间启限立即生效；
    /// 提交时仍不限则不留发送历史。竞争失败由选路决定是否换目标。
    pub(crate) fn reserve_worker_send(
        &self,
        destination: &crate::db::identity::TargetDestination,
    ) -> Result<WorkerReservation<'_>, AdmissionError> {
        let key = DestinationKey::for_destination(destination);
        let mut state = self.inner.lock();
        if Self::next_at(&mut state, &key, Instant::now()).is_some() {
            return Err(AdmissionError::Busy(BusyScope::Destination));
        }
        state.windows.entry(key.clone()).or_default().pending += 1;
        Ok(WorkerReservation {
            admission: self,
            key: Some(key),
            confirmed: false,
        })
    }

    #[cfg(test)]
    pub(crate) fn try_record_worker_send_if_limited(
        &self,
        destination: &crate::db::identity::TargetDestination,
    ) -> Result<(), Instant> {
        let mut state = self.inner.lock();
        Self::record_send(
            &mut state,
            &DestinationKey::for_destination(destination),
            Instant::now(),
        )
    }

    /// 发布新配置，与 Worker 实际投递排序；单纯修改上限保留既有发送窗口。
    pub fn apply_capacity_config(&self, config: RpmConfig) {
        let mut limits = HashMap::new();
        for destination in &config.destinations {
            if let Some(limit) = destination.rpm_limit {
                limits.insert(destination.destination_key(), limit);
            }
        }
        let publication = self.worker_publication.write();
        let mut state = self.inner.lock();
        state.limits = limits;
        state.reconcile_windows(Instant::now());
        state.config = config;
        state.publish();
        drop(state);
        drop(publication);
        self.notify_publication();
    }

    pub(crate) fn apply_provider_limits(&self, providers: Vec<crate::db::models::Provider>) {
        let mut state = self.inner.lock();
        state.providers = providers
            .into_iter()
            .filter_map(|p| {
                let rpm = p.rpm_limit.filter(|n| *n > 0)?;
                let bucket = state.providers.remove(&p.id).unwrap_or_default().1;
                Some((p.id, (rpm, bucket)))
            })
            .collect();
        state.reconcile_windows(Instant::now());
        state.publish();
        drop(state);
        self.notify_publication();
    }

    pub fn apply_provider_limit(&self, id: &str, limit: Option<i32>) {
        let mut state = self.inner.lock();
        if let Some(limit) = limit.filter(|n| *n > 0) {
            state.providers.entry(id.into()).or_default().0 = limit;
        } else if state.providers.remove(id).is_some() {
            state.reconcile_windows(Instant::now());
        }
        state.publish();
        drop(state);
        self.notify_publication();
    }

    pub(crate) fn capacity(
        &self,
        target: &crate::router::selector::SelectedTarget,
        now: Instant,
        recovered: Option<Instant>,
    ) -> (bool, Option<f64>) {
        let key = DestinationKey::for_target(target);
        let mut state = self.inner.lock();
        let mut pressure: f64 = 0.0;
        let mut weight: Option<f64> = None;
        let mut sample = |rate: Rate, p: f64| {
            pressure = pressure.max(p);
            let w = rate.rpm * (1.0 - p).max(0.01);
            weight = Some(weight.map_or(w, |prev| prev.min(w)));
        };
        if let Some((limit, b)) = state.provider(&key) {
            let rate = b.rate(*limit, now);
            sample(rate, b.pressure(rate, now));
        }
        if let Some(limit) = state
            .limits
            .get(&key)
            .copied()
            .or_else(|| recovered.and_then(|_| state.provider(&key).map(|p| p.0)))
        {
            let b = state.windows.entry(key).or_default();
            b.recovered = super::gcra::active_recovery(b.recovered.max(recovered), now);
            let rate = b.rate(limit, now);
            sample(rate, b.pressure(rate, now));
        }
        (pressure >= 0.8, weight)
    }

    pub fn targets_changed(&self) {
        self.inner.lock().publish();
        self.notify_publication();
    }

    fn notify_publication(&self) {
        self.changed.notify_waiters();
        self.published.notify_waiters();
    }

    pub(crate) fn preferred_rpm_wait_remaining(
        &self,
        root: &RootRequest,
        now: Instant,
    ) -> Duration {
        let state = self.inner.lock();
        let wait = root.shared.wait.lock();
        wait.preferred
            .deadline(now, state.config.preferred_wait_ms)
            .saturating_duration_since(now)
    }

    pub(crate) fn rpm_deadline(&self, root: &RootRequest) -> Option<Instant> {
        root.admission.lock().as_ref().map(|lease| lease.deadline)
    }

    pub(crate) fn wait_exhausted(&self, retry_after: Option<Duration>) -> AdmissionError {
        self.policy.counters.exhausted.fetch_add(1, Relaxed);
        AdmissionError::Exhausted { retry_after }
    }

    fn next_at(state: &mut State, key: &DestinationKey, now: Instant) -> Option<Instant> {
        state.blocked(key, now).map(|(at, _)| at)
    }

    pub(crate) fn version(&self) -> u64 {
        self.inner.lock().version
    }

    #[cfg(feature = "test-support")]
    pub fn try_record_provider_send(&self, id: &str, model: &str) -> Result<(), Instant> {
        Self::record_send(
            &mut self.inner.lock(),
            &DestinationKey::for_provider(id, model),
            Instant::now(),
        )
    }

    #[cfg(any(test, feature = "test-support"))]
    fn record_send(state: &mut State, key: &DestinationKey, now: Instant) -> Result<(), Instant> {
        match Self::admit_send(state, key, now, SendPhase::FollowUp).unwrap() {
            SendDecision::WaitUntil(at) => Err(at),
            SendDecision::Admitted => Ok(()),
            SendDecision::Recheck => unreachable!(),
        }
    }

    fn admit_send(
        state: &mut State,
        key: &DestinationKey,
        now: Instant,
        phase: SendPhase,
    ) -> Result<SendDecision, AdmissionError> {
        if let Some((at, scope)) = state.blocked(key, now) {
            match scope {
                BusyScope::Provider => &state.counters.provider_busy,
                BusyScope::Destination => &state.counters.destination_busy,
            }
            .fetch_add(1, Relaxed);
            tracing::trace!(?scope, ?phase, "route scheduler busy");
            return match phase {
                SendPhase::Initial => Err(AdmissionError::Busy(scope)),
                SendPhase::FollowUp => Ok(SendDecision::WaitUntil(at)),
            };
        }
        if let DestinationKey::Provider { provider_id, .. } = key
            && let Some((limit, b)) = state.providers.get_mut(provider_id)
        {
            b.commit(*limit, now);
        }
        if let Some(limit) = state.destination_limit(key) {
            state
                .windows
                .entry(key.clone())
                .or_default()
                .commit(limit, now);
        }
        if let Some(active) = state.rechecks.get(key).and_then(|q| q.active.upgrade()) {
            active.lock().take();
        }
        Ok(SendDecision::Admitted)
    }

    /// 等待一次真正可能改变资格的事件或时间点；每次醒来重新竞争，不预扣额度。
    pub(crate) async fn wait(
        &self,
        root: &RootRequest,
        next: Instant,
        preferred: bool,
        cancellation: &CancellationToken,
        deadline: &Deadline,
        observed: WaitVersion,
    ) -> Result<Option<RecheckTurn>, AdmissionError> {
        let notified = match observed {
            WaitVersion::Provider(_) | WaitVersion::SingleProvider(..) => self.published.notified(),
            WaitVersion::WithWorker(_) => self.changed.notified(),
        };
        tokio::pin!(notified);
        notified.as_mut().enable();
        let mut queue = None;
        let retry_after = |state: &mut State, now| {
            let at = match &observed {
                WaitVersion::SingleProvider(_, key) => Self::next_at(state, key, now),
                _ => Some(next),
            };
            at.and_then(|at| at.checked_duration_since(now))
                .filter(|d| !d.is_zero())
        };
        let guard = {
            // 锁顺序：调度器 → 本轮租约 → 根累计时钟。释放租约时不持有根锁。
            let mut state = self.inner.lock();
            let mut admission = root.admission.lock();
            let mut wait = root.shared.wait.lock();
            let now = Instant::now();
            let total = admission.as_ref().map_or_else(
                || wait.total.deadline(now, state.config.total_wait_ms),
                |lease| lease.deadline,
            );
            if now >= total {
                return Err(self.wait_exhausted(retry_after(&mut state, now)));
            }
            // 资格检查和注册通知之间可能发生发布或释放，不能错过唤醒。
            let changed = match observed {
                WaitVersion::Provider(version) | WaitVersion::SingleProvider(version, _) => {
                    state.last_publication > version
                }
                WaitVersion::WithWorker(version) => state.version != version,
            };
            if changed {
                return Ok(None);
            }
            // 单目标没有可迁移的备选；偏好到期不能使其退出 FIFO 后重排。
            let until = if preferred && !matches!(observed, WaitVersion::SingleProvider(..)) {
                let at = wait.preferred.deadline(now, state.config.preferred_wait_ms);
                if now >= at {
                    return Ok(None);
                }
                total.min(at)
            } else {
                total
            };
            if wait.waiters == 0 {
                if state.waiting_roots >= state.config.queue_capacity {
                    state.counters.queue_full.fetch_add(1, Relaxed);
                    return Err(AdmissionError::QueueFull);
                }
                state.waiting_roots += 1;
            }
            wait.waiters += 1;
            let lease = admission.get_or_insert_with(|| {
                wait.total.start(now);
                AdmissionLease {
                    shared: root.shared.clone(),
                    deadline: total,
                    preferred: false,
                }
            });
            if preferred {
                if !lease.preferred {
                    wait.preferred.start(now);
                    lease.preferred = true;
                }
                state.counters.wait.fetch_add(1, Relaxed);
            }
            if let WaitVersion::SingleProvider(_, ref key) = observed {
                let gate = state
                    .rechecks
                    .get(key)
                    .and_then(|q| q.gate.upgrade())
                    .unwrap_or_else(|| {
                        state.rechecks.retain(|_, q| q.gate.strong_count() != 0);
                        let gate = Arc::new(tokio::sync::Semaphore::new(1));
                        state.rechecks.entry(key.clone()).or_default().gate = Arc::downgrade(&gate);
                        gate
                    });
                queue = Some((key.clone(), gate));
            }
            WaitGuard {
                admission: self.clone(),
                root: root.clone(),
                until,
            }
        };
        #[cfg(test)]
        self.wait_started.notify_one();
        #[cfg(feature = "test-support")]
        self.pause_text_at(TextAdmissionPoint::Waiting).await;
        // 单目标只有 FIFO 队首运行桶计时器；轮到自己时前一笔可能已推进任一桶。
        // 许可只串行化重查，不预扣 RPM。多目标保留原有择早唤醒，避免阻塞可用备选。
        let ready = async {
            let Some((key, gate)) = queue else {
                tokio::time::sleep_until(next).await;
                return None;
            };
            let permit = gate
                .acquire_owned()
                .await
                .expect("recheck semaphore is never closed");
            loop {
                let at = {
                    let mut state = self.inner.lock();
                    match Self::next_at(&mut state, &key, Instant::now()) {
                        Some(at) => at,
                        None => {
                            let turn = Arc::new(Mutex::new(Some(permit)));
                            state.rechecks.entry(key).or_default().active = Arc::downgrade(&turn);
                            return Some(turn);
                        }
                    }
                };
                tokio::time::sleep_until(at).await;
            }
        };
        let result = tokio::select! {
            biased;
            _ = cancellation.cancelled() => Err(AdmissionError::Cancelled),
            () = deadline.wait() => Err(AdmissionError::Deadline),
            () = notified => Ok(None),
            () = tokio::time::sleep_until(guard.until) => Ok(None),
            permit = ready => Ok(permit),
        };
        drop(guard);
        let permit = result.inspect_err(|_| {
            self.policy.counters.interrupted.fetch_add(1, Relaxed);
        })?;
        let now = Instant::now();
        if self.rpm_deadline(root).is_some_and(|at| now >= at) {
            return Err(self.wait_exhausted(retry_after(&mut self.inner.lock(), now)));
        }
        self.policy.counters.woke.fetch_add(1, Relaxed);
        Ok(permit)
    }
}

struct WaitGuard {
    admission: RouteScheduler,
    root: RootRequest,
    until: Instant,
}

impl Drop for WaitGuard {
    fn drop(&mut self) {
        let mut state = self.admission.inner.lock();
        let mut wait = self.root.shared.wait.lock();
        wait.waiters -= 1;
        if wait.waiters == 0 {
            state.waiting_roots -= 1;
        }
    }
}

#[derive(Debug, PartialEq, Eq)]
enum SendPhase {
    Initial,
    FollowUp,
}

#[derive(Debug, PartialEq, Eq)]
enum SendDecision {
    Recheck,
    Admitted,
    WaitUntil(Instant),
}

/// 宿主 transport 在每次真实发送前调用；重试和复用连接不能绕过目的地额度。
#[derive(Clone)]
pub(crate) struct SendAdmission {
    pub(crate) admission: RouteScheduler,
    pub(crate) root: RootRequest,
    pub(crate) key: DestinationKey,
    pub(crate) cancellation: CancellationToken,
    pub(crate) deadline: Deadline,
    pub(crate) failure: Arc<Mutex<Option<AdmissionError>>>,
    pub(crate) sent: Arc<std::sync::atomic::AtomicBool>,
    pub(crate) upstream_state: Option<Arc<std::sync::atomic::AtomicU8>>,
    pub(crate) eligibility: Option<SendEligibility>,
}

#[derive(Clone)]
pub(crate) struct SendEligibility {
    pub(crate) storage: crate::storage::DynStorage,
    pub(crate) routes: Arc<arc_swap::ArcSwap<crate::router::RouteCache>>,
    pub(crate) admitted_component: stravia_vendor_runtime::LoadedPlugin,
    pub(crate) admitted_provider_id: String,
    pub(crate) route_id: String,
    pub(crate) target: crate::db::identity::TargetDestination,
    pub(crate) principal: stravia_runtime_contract::Principal,
    pub(crate) authorization: crate::model_turn::ModelTurnAuthorization,
    pub(crate) health: crate::router::RoutePolicyState,
    pub(crate) target_key: String,
    pub(crate) epoch: u64,
    pub(crate) single_attempt: bool,
    pub(crate) capability: stravia_vendor_sdk::Capability,
    pub(crate) requires_video: bool,
    pub(crate) requires_image: bool,
    pub(crate) image_reference_count: usize,
    pub(crate) requires_transparent_image_background: bool,
}

impl SendEligibility {
    async fn current_destination(
        &self,
        routes: &crate::router::RouteCache,
    ) -> Result<DestinationKey, AdmissionError> {
        use stravia_runtime_contract::model_turn::ModelTurnError;
        let rejected = || {
            AdmissionError::Rejected(ModelTurnError::new(
                "target_ineligible",
                "Target is no longer eligible for sending",
            ))
        };
        let route = routes
            .get_by_id(&self.route_id)
            .filter(|route| route.is_enabled)
            .ok_or_else(rejected)?;
        let purpose = route.purpose.ok_or_else(|| {
            AdmissionError::Rejected(ModelTurnError::new(
                "route_purpose_unconfigured",
                "Select and save a purpose to reconfigure this Route",
            ))
        })?;
        if !crate::model_turn::route_purpose_supports_capability(purpose, self.capability) {
            let code = if self.capability == stravia_vendor_sdk::Capability::MediaImage {
                "media_generation_route_purpose_mismatch"
            } else {
                "route_purpose_mismatch"
            };
            return Err(AdmissionError::Rejected(ModelTurnError::new(
                code,
                "Route purpose does not support this operation",
            )));
        }
        let target = route
            .targets
            .iter()
            .find(|target| target.enabled && target.destination == self.target)
            .ok_or_else(rejected)?;
        let security = crate::proxy::security::Security::new(self.storage.auth());
        let access = match self.authorization {
            crate::model_turn::ModelTurnAuthorization::RouteBinding => {
                security
                    .authorize_principal_model(&self.principal, route)
                    .await
            }
            crate::model_turn::ModelTurnAuthorization::CapabilityGrant => {
                security
                    .authorize_principal_capability(&self.principal)
                    .await
            }
            crate::model_turn::ModelTurnAuthorization::AdminInternal => {
                Ok(crate::proxy::security::ModelAccessGrant {
                    api_key_id: None,
                    api_key_name: None,
                })
            }
        };
        access.map_err(|error| {
            AdmissionError::Rejected(ModelTurnError::new(error.stable_code(), error.message()))
        })?;
        let destination = DestinationKey::for_destination(&target.destination);
        let provider = self
            .storage
            .providers()
            .get(self.target.provider_id().ok_or_else(rejected)?.as_str())
            .await
            .map_err(|error| {
                AdmissionError::Rejected(ModelTurnError::new(
                    "provider_unavailable",
                    error.to_string(),
                ))
            })?
            .ok_or_else(rejected)?;
        if !provider.is_enabled || provider.credential_status == "invalid" {
            return Err(rejected());
        }
        let availability = crate::router::selector::RouteSchedulingSnapshot::availability_view(
            &self.storage,
            &self.health,
            self.health.availability_snapshot(),
        )
        .await
        .map_err(|error| {
            AdmissionError::Rejected(ModelTurnError::new(
                "provider_unavailable",
                error.to_string(),
            ))
        })?;
        let model_id = self.target.model().ok_or_else(rejected)?.as_str();
        if provider.vendor.as_deref().map(str::trim) != Some(self.admitted_provider_id.as_str()) {
            return Err(rejected());
        }
        let descriptor = self
            .admitted_component
            .descriptor()
            .provider(&self.admitted_provider_id)
            .ok_or_else(rejected)?;
        let channel = descriptor
            .channels
            .iter()
            .find(|channel| channel.id == provider.channel.as_deref().unwrap_or("default"))
            .ok_or_else(rejected)?;
        let model = self
            .storage
            .provider_models()
            .find(&provider.id, model_id)
            .await
            .map_err(|error| {
                AdmissionError::Rejected(ModelTurnError::new(
                    "model_unavailable",
                    error.to_string(),
                ))
            })?;
        if !availability.permits_model(
            &self.target_key,
            &provider.id,
            model
                .as_ref()
                .map_or(model_id, |model| model.model_id.as_str()),
            chrono::Utc::now().timestamp_millis(),
        ) {
            return Err(rejected());
        }
        if let Some(model) = &model {
            if !model.effective_available() {
                return Err(rejected());
            }
            if self.requires_transparent_image_background
                && !descriptor.supports_transparent_image_background
            {
                return Err(rejected());
            }
            if self.image_reference_count > 0 {
                let selector = model
                    .metadata
                    .extensions
                    .get("selector")
                    .and_then(serde_json::Value::as_str);
                if self.image_reference_count
                    > descriptor.max_image_references_for(model_id, selector)
                {
                    return Err(rejected());
                }
            }
        }
        if !model
            .as_ref()
            .is_some_and(|model| model.metadata.supports_route_purpose(purpose))
        {
            return Err(AdmissionError::Rejected(ModelTurnError::new(
                "target_purpose_mismatch",
                "Target no longer supports the Route purpose",
            )));
        }
        crate::model_turn::validate_target_capability(
            channel,
            self.target.model_str(),
            model.as_ref(),
            self.capability,
        )
        .map_err(|_| rejected())?;
        {
            let metadata = model.as_ref().map(|model| &model.metadata);
            let capabilities = metadata
                .and_then(|metadata| metadata.extensions.get("capabilities"))
                .and_then(serde_json::Value::as_array);
            let supports = |capability: &str| {
                capabilities.is_some_and(|values| {
                    values
                        .iter()
                        .any(|value| value.as_str() == Some(capability))
                })
            };
            let modalities = metadata.map(|metadata| metadata.effective_modalities());
            if self.requires_video
                && !modalities.is_some_and(|modalities| {
                    modalities
                        .input
                        .iter()
                        .any(|input| input.eq_ignore_ascii_case("video"))
                })
            {
                return Err(rejected());
            }
            if self.requires_image {
                let supports_image =
                    if self.capability == stravia_vendor_sdk::Capability::MediaImage {
                        metadata
                            .and_then(|metadata| metadata.modalities.as_ref())
                            .is_some_and(|modalities| {
                                stravia_media::platform::supports_image(&modalities.input)
                            })
                    } else {
                        supports("image_input")
                            || modalities.is_some_and(|modalities| {
                                stravia_media::platform::supports_image(&modalities.input)
                            })
                    };
                if !supports_image {
                    return Err(rejected());
                }
            }
        }
        Ok(destination)
    }
}

impl SendAdmission {
    /// 已确认模型未执行的续接拒绝不占用唯一的恢复探测；重发仍重新扣目的地 RPM。
    /// 仅由宿主 Model Turn 在一次性、无输出的完整历史恢复前调用。
    pub(crate) fn reset_unexecuted_send(&self) -> Result<(), stravia_vendor_runtime::HostFailure> {
        let _state = self.admission.inner.lock();
        if self.cancellation.is_cancelled() || self.deadline.is_exceeded() {
            return Err(stravia_vendor_runtime::HostFailure::new(
                if self.cancellation.is_cancelled() {
                    stravia_vendor_sdk::ErrorKind::Cancelled
                } else {
                    stravia_vendor_sdk::ErrorKind::DeadlineExceeded
                },
                "continuation replay operation is no longer active",
            ));
        }
        self.sent.store(false, std::sync::atomic::Ordering::Release);
        if let Some(state) = &self.upstream_state {
            state.store(0, std::sync::atomic::Ordering::Release);
        }
        Ok(())
    }

    pub(crate) async fn acquire(&self) -> Result<(), stravia_vendor_runtime::HostFailure> {
        let result = self.acquire_inner().await;
        result.map_err(|error| {
            let message = error.model_error().message;
            *self.failure.lock() = Some(error);
            stravia_vendor_runtime::HostFailure::new(
                stravia_vendor_sdk::ErrorKind::Invalid,
                message,
            )
        })
    }

    async fn acquire_inner(&self) -> Result<(), AdmissionError> {
        #[cfg(test)]
        if let Some(capture) = self.admission.capture_send.lock().take() {
            let _ = capture.send(self.clone());
        }
        // 同一上游的后续发送也独立结算，避免并行 FollowUp 互相结束计时。
        let mut follow_up = None;
        loop {
            if self.cancellation.is_cancelled() {
                return Err(AdmissionError::Cancelled);
            }
            if self.deadline.is_exceeded() {
                return Err(AdmissionError::Deadline);
            }
            // Capture before any asynchronous eligibility read. A publication
            // during those reads invalidates both successful and rejected results.
            let version = self.admission.version();
            let (observed_routes, current_key) = match &self.eligibility {
                Some(eligibility) => {
                    // 跨 `.await` 持有 `Arc<RouteCache>`，不跨挂起点持有 `arc_swap::Guard`。
                    let observed = eligibility.routes.load_full();
                    let key = eligibility.current_destination(&observed).await;
                    (Some(observed), key)
                }
                None => (None, Ok(self.key.clone())),
            };
            #[cfg(test)]
            {
                let gate = self.admission.validation_gate.lock().take();
                if let Some((entered, release)) = gate {
                    entered.notify_one();
                    release.notified().await;
                }
            }
            let admission = self.commit_send(
                version,
                observed_routes.as_ref(),
                current_key,
                follow_up.as_ref().unwrap_or(&self.root),
            );
            drop(observed_routes);
            match admission? {
                SendDecision::Recheck => continue,
                SendDecision::Admitted => {
                    *self.failure.lock() = None;
                    if let Some(state) = &self.upstream_state {
                        state.fetch_or(1, std::sync::atomic::Ordering::AcqRel);
                    }
                    return Ok(());
                }
                SendDecision::WaitUntil(next) => {
                    self.admission
                        .wait(
                            follow_up.get_or_insert_with(|| self.root.for_admission()),
                            next,
                            false,
                            &self.cancellation,
                            &self.deadline,
                            WaitVersion::Provider(version),
                        )
                        .await?;
                }
            }
        }
    }

    fn commit_send(
        &self,
        version: u64,
        observed_routes: Option<&Arc<crate::router::RouteCache>>,
        current_key: Result<DestinationKey, AdmissionError>,
        cycle: &RootRequest,
    ) -> Result<SendDecision, AdmissionError> {
        let mut state = self.admission.inner.lock();
        if state.last_publication > version {
            return Ok(SendDecision::Recheck);
        }
        // 写者发布新路由快照后再递增 `last_publication`；在提交互斥锁内通过轻量无锁 `load()`
        // 复核快照指针（本函数为同步临界区、无 `.await`），避免 `load_full()` 的额外原子计数开销，
        // 同时确保并发 `store_model_cache` 尚未递增版本时也不会放行基于旧快照的判定。
        if let (Some(eligibility), Some(observed)) = (&self.eligibility, observed_routes)
            && !Arc::ptr_eq(observed, &eligibility.routes.load())
        {
            return Ok(SendDecision::Recheck);
        }
        let current_key = current_key?;
        if self.cancellation.is_cancelled() {
            return Err(AdmissionError::Cancelled);
        }
        if self.deadline.is_exceeded() {
            return Err(AdmissionError::Deadline);
        }
        if let Some(eligibility) = &self.eligibility {
            if !eligibility.health.permits_send(
                &eligibility.target_key,
                eligibility.epoch,
                eligibility.single_attempt,
            ) {
                return Err(if self.sent.load(std::sync::atomic::Ordering::Acquire) {
                    AdmissionError::Rejected(
                        stravia_runtime_contract::model_turn::ModelTurnError::new(
                            "target_ineligible",
                            "Target health changed before another upstream attempt",
                        ),
                    )
                } else {
                    AdmissionError::Busy(BusyScope::Destination)
                });
            }
            if eligibility.single_attempt && self.sent.load(std::sync::atomic::Ordering::Acquire) {
                return Err(AdmissionError::Rejected(
                    stravia_runtime_contract::model_turn::ModelTurnError::new(
                        "target_ineligible",
                        "Cooling Target permits only one extra upstream attempt",
                    ),
                ));
            }
        }
        // 并发发送共用此临界区；上方已通过 `last_publication` 与 `Arc::ptr_eq` 复核路由快照，
        // 一次机会的占用与扣额原子完成。
        let phase = if self.sent.load(std::sync::atomic::Ordering::Acquire) {
            SendPhase::FollowUp
        } else {
            SendPhase::Initial
        };
        let now = Instant::now();
        if self
            .admission
            .rpm_deadline(cycle)
            .is_some_and(|at| now >= at)
        {
            return Err(self.admission.wait_exhausted(None));
        }
        let decision = RouteScheduler::admit_send(&mut state, &current_key, now, phase)?;
        if decision == SendDecision::Admitted {
            cycle.finish_admission();
            self.sent.store(true, std::sync::atomic::Ordering::Release);
        }
        Ok(decision)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::rpm::DestinationRpmLimit;

    #[tokio::test(start_paused = true)]
    async fn reselect_time_counts_toward_both_root_deadlines() {
        let scheduler = RouteScheduler::default();
        let root = RootRequest::default();
        let cancel = CancellationToken::new();
        let deadline = Deadline::from_now(Duration::from_secs(120));
        let start = Instant::now();
        scheduler
            .wait(
                &root,
                start + Duration::from_secs(1),
                true,
                &cancel,
                &deadline,
                WaitVersion::Provider(0),
            )
            .await
            .unwrap();
        // 模拟唤醒后重查资格；这段时间没有 WaitGuard，但仍属于同一根请求。
        tokio::time::advance(Duration::from_secs(30)).await;
        assert!(
            scheduler
                .preferred_rpm_wait_remaining(&root, Instant::now())
                .is_zero()
        );
        let before = Instant::now();
        assert!(matches!(
            scheduler
                .wait(
                    &root,
                    before + WINDOW,
                    false,
                    &cancel,
                    &deadline,
                    WaitVersion::Provider(0)
                )
                .await,
            Err(AdmissionError::Exhausted { .. })
        ));
        assert_eq!(Instant::now(), before);
    }

    fn lowered_provider() -> (RouteScheduler, DestinationKey) {
        let scheduler = RouteScheduler::default();
        let key = DestinationKey::for_provider("p", "a");
        scheduler.apply_provider_limit("p", Some(600));
        for _ in 0..60 {
            RouteScheduler::record_send(&mut scheduler.inner.lock(), &key, Instant::now()).unwrap();
        }
        scheduler.apply_provider_limit("p", Some(60));
        (scheduler, key)
    }

    #[tokio::test(start_paused = true)]
    async fn hot_drop_only_rechecks_ready_heads_until_the_root_deadline() {
        let (scheduler, key) = lowered_provider();
        let start = Instant::now();
        let mut tasks = tokio::task::JoinSet::new();
        for _ in 0..64 {
            let scheduler = scheduler.clone();
            let key = key.clone();
            tasks.spawn(async move {
                let result = scheduler
                    .wait(
                        &RootRequest::default(),
                        start + Duration::from_secs(1),
                        false,
                        &CancellationToken::new(),
                        &Deadline::never(),
                        WaitVersion::SingleProvider(scheduler.version(), key.clone()),
                    )
                    .await;
                match result {
                    Ok(Some(_turn)) => {
                        assert!(Instant::now() < start + Duration::from_secs(30));
                        RouteScheduler::record_send(
                            &mut scheduler.inner.lock(),
                            &key,
                            Instant::now(),
                        )
                        .unwrap();
                        true
                    }
                    Err(AdmissionError::Exhausted { .. }) => false,
                    _ => panic!("unexpected admission result"),
                }
            });
        }
        let mut sent = 0;
        while let Some(result) = tasks.join_next().await {
            sent += usize::from(result.unwrap());
        }
        assert_eq!(sent, 29);
        assert_eq!(
            scheduler.metrics_snapshot()["rpm_queue_outcome_total"]["woke"],
            sent
        );
        assert_eq!(scheduler.inner.lock().waiting_roots, 0);
        assert!(start.elapsed() < Duration::from_secs(31));
    }

    #[tokio::test(start_paused = true)]
    async fn cancelled_preferred_head_and_abandoned_recheck_pass_the_turn() {
        let (scheduler, key) = lowered_provider();
        let cancel = CancellationToken::new();
        let ordinary = CancellationToken::new();
        let deadline = Deadline::never();
        let at = Instant::now() + Duration::from_secs(1);
        let wait = |preferred, token| {
            let root = RootRequest::default();
            let key = key.clone();
            let scheduler = scheduler.clone();
            let deadline = deadline.clone();
            async move {
                scheduler
                    .wait(
                        &root,
                        at,
                        preferred,
                        token,
                        &deadline,
                        WaitVersion::SingleProvider(scheduler.version(), key),
                    )
                    .await
            }
        };
        let first = wait(true, &cancel);
        let second = wait(false, &ordinary);
        let third = wait(true, &ordinary);
        tokio::pin!(first, second, third);
        assert!(futures::poll!(&mut first).is_pending());
        assert!(futures::poll!(&mut second).is_pending());
        assert!(futures::poll!(&mut third).is_pending());
        cancel.cancel();
        assert!(matches!(first.await, Err(AdmissionError::Cancelled)));
        let turn = second.await.unwrap().unwrap();
        assert!(futures::poll!(&mut third).is_pending());
        drop(turn);
        assert!(third.await.unwrap().is_some());
        assert_eq!(scheduler.inner.lock().waiting_roots, 0);
    }

    #[tokio::test(start_paused = true)]
    async fn committed_turn_releases_next_waiter_before_stream_ends() {
        let (scheduler, key) = lowered_provider();
        let start = Instant::now();
        let wait = || {
            let key = key.clone();
            let scheduler = scheduler.clone();
            async move {
                scheduler
                    .wait(
                        &RootRequest::default(),
                        start + Duration::from_secs(1),
                        false,
                        &CancellationToken::new(),
                        &Deadline::never(),
                        WaitVersion::SingleProvider(scheduler.version(), key),
                    )
                    .await
                    .unwrap()
                    .unwrap()
            }
        };
        let first = wait().await;
        let next = wait();
        tokio::pin!(next);
        assert!(futures::poll!(&mut next).is_pending());
        RouteScheduler::record_send(&mut scheduler.inner.lock(), &key, Instant::now()).unwrap();
        let second = next.await;
        assert!(first.lock().is_none());
        assert!(second.lock().is_some());
        assert!(start.elapsed() < Duration::from_secs(3));
    }

    fn test_send(admission: &RouteScheduler, root: &RootRequest, model: &str) -> SendAdmission {
        SendAdmission {
            admission: admission.clone(),
            root: root.clone(),
            key: DestinationKey::for_provider("p", model),
            cancellation: CancellationToken::new(),
            deadline: Deadline::never(),
            failure: Default::default(),
            sent: Default::default(),
            upstream_state: None,
            eligibility: None,
        }
    }

    #[tokio::test(start_paused = true)]
    async fn admitted_turn_pauses_budget_across_long_generation_and_followup() {
        let scheduler = RouteScheduler::default();
        let root = RootRequest::default();
        scheduler.apply_provider_limit("p", Some(600));
        let first = test_send(&scheduler, &root, "a");
        for _ in 0..60 {
            RouteScheduler::record_send(&mut scheduler.inner.lock(), &first.key, Instant::now())
                .unwrap();
        }
        let next = Instant::now() + Duration::from_millis(100);
        scheduler
            .wait(
                &root,
                next,
                true,
                &first.cancellation,
                &first.deadline,
                WaitVersion::Provider(scheduler.version()),
            )
            .await
            .unwrap();
        first.acquire_inner().await.unwrap();
        tokio::time::advance(Duration::from_secs(35)).await;
        assert_eq!(
            scheduler.preferred_rpm_wait_remaining(&root, Instant::now()),
            Duration::from_millis(4900)
        );
        assert_eq!(
            root.shared.wait.lock().total.used,
            Duration::from_millis(100)
        );
        scheduler.apply_provider_limit("p", None);
        test_send(&scheduler, &root.for_admission(), "b")
            .acquire_inner()
            .await
            .unwrap();
        scheduler.apply_provider_limit("p", Some(60));
        for _ in 0..6 {
            RouteScheduler::record_send(&mut scheduler.inner.lock(), &first.key, Instant::now())
                .unwrap();
        }
        let start = Instant::now();
        let second = test_send(&scheduler, &root.for_admission(), "limited");
        let turn = scheduler
            .wait(
                &second.root,
                start + Duration::from_secs(1),
                false,
                &second.cancellation,
                &second.deadline,
                WaitVersion::SingleProvider(scheduler.version(), second.key.clone()),
            )
            .await
            .unwrap();
        assert_eq!(
            scheduler.rpm_deadline(&second.root),
            Some(start + Duration::from_millis(29900))
        );
        second.acquire_inner().await.unwrap();
        drop(turn);
        assert_eq!(start.elapsed(), Duration::from_secs(1));
        first.acquire_inner().await.unwrap();
        assert_eq!(start.elapsed(), Duration::from_secs(2));
        assert_eq!(
            root.shared.wait.lock().total.used,
            Duration::from_millis(2100)
        );
    }

    #[tokio::test(start_paused = true)]
    async fn overlapping_cycles_charge_the_union_until_last_drop() {
        let scheduler = RouteScheduler::default();
        let root = RootRequest::default();
        let one = root.for_admission();
        let two = root.for_admission();
        for cycle in [&one, &two] {
            scheduler
                .wait(
                    cycle,
                    Instant::now() + Duration::from_secs(1),
                    true,
                    &CancellationToken::new(),
                    &Deadline::never(),
                    WaitVersion::Provider(0),
                )
                .await
                .unwrap();
        }
        test_send(&scheduler, &one, "a")
            .acquire_inner()
            .await
            .unwrap();
        assert_eq!(root.shared.wait.lock().total.active, 1);
        tokio::time::advance(Duration::from_secs(1)).await;
        drop(two);
        tokio::time::advance(Duration::from_secs(35)).await;
        let wait = root.shared.wait.lock();
        assert_eq!(wait.total.active, 0);
        assert_eq!(wait.preferred.active, 0);
        assert_eq!(wait.total.used, Duration::from_secs(3));
        assert_eq!(wait.preferred.used, Duration::from_secs(3));
    }

    #[tokio::test(start_paused = true)]
    async fn upstream_timeout_does_not_block_idle_failover() {
        let scheduler = RouteScheduler::default();
        let root = RootRequest::default();
        let first = test_send(&scheduler, &root, "primary");
        scheduler
            .wait(
                &root,
                Instant::now() + Duration::from_millis(100),
                false,
                &first.cancellation,
                &first.deadline,
                WaitVersion::Provider(0),
            )
            .await
            .unwrap();
        first.acquire_inner().await.unwrap();
        tokio::time::advance(Duration::from_secs(35)).await;
        test_send(&scheduler, &root, "backup")
            .acquire_inner()
            .await
            .unwrap();
    }

    #[tokio::test(start_paused = true)]
    async fn single_provider_preferred_keeps_fifo_turn_past_five_seconds() {
        let scheduler = RouteScheduler::default();
        scheduler.apply_provider_limit("p", Some(10));
        let key = DestinationKey::for_provider("p", "a");
        for _ in 0..2 {
            RouteScheduler::record_send(&mut scheduler.inner.lock(), &key, Instant::now()).unwrap();
        }
        let at = Instant::now() + Duration::from_secs(6);
        let one = RootRequest::default();
        let two = RootRequest::default();
        let token = CancellationToken::new();
        let deadline = Deadline::never();
        let observed = || WaitVersion::SingleProvider(scheduler.version(), key.clone());
        let first = scheduler.wait(&one, at, true, &token, &deadline, observed());
        let second = scheduler.wait(&two, at, false, &token, &deadline, observed());
        tokio::pin!(first, second);
        assert!(futures::poll!(&mut first).is_pending());
        assert!(futures::poll!(&mut second).is_pending());
        tokio::time::advance(Duration::from_millis(5100)).await;
        assert!(futures::poll!(&mut first).is_pending());
        let turn = first.await.unwrap().unwrap();
        assert!(futures::poll!(&mut second).is_pending());
        drop(turn);
        assert!(second.await.unwrap().is_some());
    }

    #[tokio::test(start_paused = true)]
    async fn fifo_timeout_never_reports_expired_retry_after() {
        let scheduler = RouteScheduler::default();
        scheduler.apply_provider_limit("p", Some(1));
        let key = DestinationKey::for_provider("p", "a");
        RouteScheduler::record_send(&mut scheduler.inner.lock(), &key, Instant::now()).unwrap();
        let result = scheduler
            .wait(
                &RootRequest::default(),
                Instant::now() + Duration::from_secs(1),
                false,
                &CancellationToken::new(),
                &Deadline::never(),
                WaitVersion::SingleProvider(scheduler.version(), key),
            )
            .await;
        let error = result.unwrap_err().model_error();
        assert_eq!(error.code, "target_rpm_exceeded");
        assert_eq!(error.retry_after_secs, Some(30));
    }

    #[test]
    fn atomic_provider_and_destination_gcra_uses_later_deadline() {
        let scheduler = RouteScheduler::default();
        scheduler.apply_provider_limit("p", Some(20));
        scheduler.apply_capacity_config(RpmConfig::from_setting(Some(r#"{"destinations":[{"provider_id":"p","model":"a","rpm_limit":1},{"provider_id":"p","model":"b","rpm_limit":1}]}"#)).unwrap());
        let a = DestinationKey::for_provider("p", "a");
        let b = DestinationKey::for_provider("p", "b");
        let c = DestinationKey::for_provider("p", "c");
        let now = Instant::now();
        let mut state = scheduler.inner.lock();
        RouteScheduler::record_send(&mut state, &a, now).unwrap();
        assert_eq!(
            RouteScheduler::record_send(&mut state, &a, now),
            Err(now + WINDOW)
        );
        RouteScheduler::record_send(&mut state, &c, now).unwrap();
        assert!(matches!(
            RouteScheduler::admit_send(&mut state, &b, now, SendPhase::Initial),
            Err(AdmissionError::Busy(BusyScope::Provider))
        ));
        assert_eq!(
            RouteScheduler::admit_send(&mut state, &b, now, SendPhase::FollowUp).unwrap(),
            SendDecision::WaitUntil(now + Duration::from_secs(3))
        );
        assert_eq!(
            state.blocked(&a, now),
            Some((now + WINDOW, BusyScope::Provider))
        );
        assert_eq!(
            RouteScheduler::record_send(&mut state, &b, now),
            Err(now + Duration::from_secs(3))
        );
        RouteScheduler::record_send(&mut state, &b, now + Duration::from_secs(3)).unwrap();
    }

    #[test]
    fn recovery_only_bucket_survives_reload_and_expires() {
        let scheduler = RouteScheduler::default();
        let key = DestinationKey::for_provider("p", "m");
        let now = Instant::now();
        scheduler.apply_provider_limit("p", Some(1000));
        scheduler
            .inner
            .lock()
            .windows
            .entry(key.clone())
            .or_default()
            .recovered = Some(now);
        scheduler.apply_capacity_config(RpmConfig::default());
        assert_eq!(scheduler.inner.lock().destination_limit(&key), Some(1000));
        scheduler
            .inner
            .lock()
            .blocked(&key, now + super::super::gcra::SLOW_START_WINDOW);
        assert!(!scheduler.inner.lock().windows.contains_key(&key));
        scheduler
            .inner
            .lock()
            .windows
            .entry(key.clone())
            .or_default()
            .recovered = Some(now);
        scheduler.apply_provider_limit("p", None);
        assert!(!scheduler.inner.lock().windows.contains_key(&key));
    }

    #[test]
    fn reduction_600_to_60_preserves_tat() {
        let scheduler = RouteScheduler::default();
        let key = DestinationKey::for_provider("p", "m");
        let now = Instant::now();
        scheduler.apply_provider_limit("p", Some(600));
        for _ in 0..60 {
            RouteScheduler::record_send(&mut scheduler.inner.lock(), &key, now).unwrap();
        }
        scheduler.apply_provider_limit("p", Some(60));
        assert_eq!(
            scheduler.inner.lock().blocked(&key, now),
            Some((now + Duration::from_secs(1), BusyScope::Provider))
        );
    }

    #[test]
    fn limit_reduction_retains_each_destination_window() {
        let admission = RouteScheduler::default();
        let config = |limit| RpmConfig {
            destinations: ["a", "b"]
                .into_iter()
                .map(|provider| DestinationRpmLimit {
                    provider_id: provider.into(),
                    worker_id: None,
                    worker_engine_id: None,
                    model: "model".into(),
                    rpm_limit: Some(limit),
                })
                .collect(),
            ..Default::default()
        };
        let a = DestinationKey::for_provider("a", "model");
        let b = DestinationKey::for_provider("b", "model");
        let now = Instant::now();
        admission.apply_capacity_config(config(2));
        {
            let mut state = admission.inner.lock();
            RouteScheduler::record_send(&mut state, &a, now).unwrap();
            RouteScheduler::record_send(&mut state, &b, now).unwrap();
            RouteScheduler::record_send(&mut state, &a, now + Duration::from_secs(1)).unwrap();
        }
        admission.apply_capacity_config(config(1));
        {
            let mut state = admission.inner.lock();
            assert_eq!(
                RouteScheduler::next_at(&mut state, &a, now + Duration::from_secs(1)),
                Some(now + WINDOW)
            );
            assert_eq!(
                RouteScheduler::next_at(&mut state, &b, now),
                Some(now + WINDOW / 2)
            );
            assert_eq!(
                RouteScheduler::record_send(&mut state, &a, now + WINDOW / 2),
                Err(now + WINDOW)
            );
            RouteScheduler::record_send(&mut state, &b, now + WINDOW / 2).unwrap();
        }
    }

    #[tokio::test]
    async fn worker_reservation_survives_limit_changes_and_wakes_waiters_on_drop() {
        let admission = RouteScheduler::default();
        let worker = crate::db::identity::TargetDestination::worker(
            "worker-1".into(),
            "llama.cpp".into(),
            "embed".into(),
        );
        let mut config = RpmConfig::from_setting(Some(
            r#"{"destinations":[{"worker_id":"worker-1","worker_engine_id":"llama.cpp","model":"embed","rpm_limit":2}]}"#,
        )).unwrap();
        admission.apply_capacity_config(config.clone());
        let first = admission.reserve_worker_send(&worker).unwrap();
        let second = admission.reserve_worker_send(&worker).unwrap();
        assert!(
            admission
                .try_record_worker_send_if_limited(&worker)
                .is_err()
        );
        admission.apply_capacity_config(RpmConfig::default());
        config.destinations[0].rpm_limit = Some(1);
        admission.apply_capacity_config(config);
        drop(first);
        let next = admission
            .try_record_worker_send_if_limited(&worker)
            .unwrap_err();
        let version = admission.version();
        let root = RootRequest::default();
        let cancel = CancellationToken::new();
        let deadline = Deadline::from_now(Duration::from_secs(2));
        let wait = admission.wait(
            &root,
            next,
            false,
            &cancel,
            &deadline,
            WaitVersion::WithWorker(version),
        );
        tokio::join!(async { wait.await.unwrap() }, async {
            admission.wait_started.notified().await;
            drop(second);
        });
        let mut reservation = admission.reserve_worker_send(&worker).unwrap();
        assert!(reservation.confirm());
        reservation.commit();
        assert!(
            admission
                .try_record_worker_send_if_limited(&worker)
                .is_err()
        );
    }

    #[tokio::test]
    async fn pending_worker_submission_rechecks_before_the_next_poll() {
        let admission = RouteScheduler::default();
        let worker = crate::db::identity::TargetDestination::worker(
            "worker-1".into(),
            "llama.cpp".into(),
            "embed".into(),
        );
        let mut config = RpmConfig::from_setting(Some(
            r#"{"destinations":[{"worker_id":"worker-1","worker_engine_id":"llama.cpp","model":"embed","rpm_limit":2}]}"#,
        )).unwrap();
        admission.apply_capacity_config(config.clone());
        admission
            .try_record_worker_send_if_limited(&worker)
            .unwrap();
        let mut reservation = admission.reserve_worker_send(&worker).unwrap();
        assert!(reservation.confirm());
        let cancel = CancellationToken::new();
        let deadline = Deadline::from_now(Duration::from_secs(2));
        let (resume, pending) = tokio::sync::oneshot::channel();
        let submitted = reservation.submit(pending, &cancel, &deadline);
        tokio::pin!(submitted);
        assert!(futures::poll!(&mut submitted).is_pending());
        config.destinations[0].rpm_limit = Some(1);
        admission.apply_capacity_config(config.clone());
        resume.send(()).unwrap();
        assert!(submitted.await.is_none());
        config.destinations[0].rpm_limit = Some(2);
        admission.apply_capacity_config(config);
        admission
            .try_record_worker_send_if_limited(&worker)
            .unwrap();
        assert!(
            admission
                .try_record_worker_send_if_limited(&worker)
                .is_err()
        );
    }

    #[test]
    fn cancelled_confirmed_worker_releases_the_last_send() {
        let admission = RouteScheduler::default();
        let worker = crate::db::identity::TargetDestination::worker(
            "worker-1".into(),
            "llama.cpp".into(),
            "embed".into(),
        );
        let mut winner = admission.reserve_worker_send(&worker).unwrap();
        let mut other = admission.reserve_worker_send(&worker).unwrap();
        admission.apply_capacity_config(RpmConfig::from_setting(Some(
            r#"{"destinations":[{"worker_id":"worker-1","worker_engine_id":"llama.cpp","model":"embed","rpm_limit":1}]}"#,
        )).unwrap());
        assert!(winner.confirm());
        assert!(!other.confirm());
        drop(winner);
        assert!(other.confirm());
        other.commit();
        assert!(
            admission
                .try_record_worker_send_if_limited(&worker)
                .is_err()
        );
    }

    #[tokio::test]
    async fn worker_cancellation_does_not_interrupt_provider_wait() {
        let admission = RouteScheduler::default();
        let worker = crate::db::identity::TargetDestination::worker(
            "worker-1".into(),
            "llama.cpp".into(),
            "embed".into(),
        );
        admission.apply_capacity_config(RpmConfig::from_setting(Some(
            r#"{"destinations":[{"worker_id":"worker-1","worker_engine_id":"llama.cpp","model":"embed","rpm_limit":1}]}"#,
        )).unwrap());
        let root = RootRequest::default();
        let cancel = CancellationToken::new();
        let deadline = Deadline::from_now(Duration::from_secs(2));
        let wait = admission.wait(
            &root,
            Instant::now() + WINDOW,
            false,
            &cancel,
            &deadline,
            WaitVersion::Provider(admission.version()),
        );
        tokio::pin!(wait);
        // 分别覆盖开始监听前后释放；配置或绑定发布仍必须及时唤醒。
        for _ in 0..2 {
            drop(admission.reserve_worker_send(&worker).unwrap());
            assert!(futures::poll!(&mut wait).is_pending());
        }
        admission.targets_changed();
        wait.await.unwrap();
    }

    #[test]
    fn worker_destination_defaults_unlimited_and_supports_explicit_soft_limit() {
        let admission = RouteScheduler::default();
        let worker_dest = crate::db::identity::TargetDestination::worker(
            "worker-1".into(),
            "kokoro".into(),
            "kokoro-82m".into(),
        );
        let worker_selected = crate::router::selector::SelectedTarget {
            destination: worker_dest.clone(),
            priority: 0,
            first_token_timeout_ms: 30_000,
            target_retry_budget: 0,
            target_cooldown_ms: 0,
            max_queue_wait_ms: None,
            thinking_level_map: Vec::new(),
            pricing: None,
        };
        let now = Instant::now();
        // Default: no RPM limit on Worker destination.
        for _ in 0..5 {
            assert_eq!(admission.is_target_rpm_blocked(&worker_selected, now), None);
            assert!(
                admission
                    .try_record_worker_send_if_limited(&worker_dest)
                    .is_ok()
            );
        }

        // Explicit soft limit via RpmConfig JSON setting.
        let parsed = RpmConfig::from_setting(Some(
            r#"{"destinations":[{"worker_id":"worker-1","worker_engine_id":"kokoro","model":"kokoro-82m","rpm_limit":1}]}"#,
        ))
        .expect("worker RPM config");
        assert_eq!(
            parsed.destinations[0].destination_key(),
            DestinationKey::for_worker("worker-1", "kokoro", "kokoro-82m")
        );
        admission.apply_capacity_config(parsed);
        assert!(
            admission
                .try_record_worker_send_if_limited(&worker_dest)
                .is_ok()
        );
        assert!(
            admission
                .is_target_rpm_blocked(&worker_selected, Instant::now())
                .is_some()
        );
        assert!(
            admission
                .try_record_worker_send_if_limited(&worker_dest)
                .is_err()
        );
    }
}
