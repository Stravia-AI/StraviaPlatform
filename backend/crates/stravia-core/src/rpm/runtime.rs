use std::collections::{HashMap, VecDeque};
use std::sync::{Arc, OnceLock};
use std::time::Duration;

use parking_lot::Mutex;
use stravia_runtime_contract::{CancellationToken, Deadline};
use tokio::time::Instant;

use super::RpmConfig;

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
    total: Duration,
    preferred: Duration,
    waiters: usize,
    started: Option<Instant>,
    preferred_waiters: usize,
    preferred_started: Option<Instant>,
}

#[cfg(test)]
type ValidationGate = (Arc<tokio::sync::Notify>, Arc<tokio::sync::Notify>);

#[derive(Clone, Default)]
pub struct TargetAdmission {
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
impl TargetAdmission {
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

#[derive(Default)]
struct State {
    #[cfg(feature = "test-support")]
    text_gate: Option<TextGate>,
    config: RpmConfig,
    limits: HashMap<DestinationKey, i32>,
    windows: HashMap<DestinationKey, DestinationWindow>,
    waiting_roots: usize,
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
    Provider(u64),
    WithWorker(u64),
}

impl WaitVersion {
    pub(crate) fn for_route(version: u64, route: &crate::db::models::RouteConfig) -> Self {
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

#[derive(Default)]
struct DestinationWindow {
    sent: VecDeque<Instant>,
    // 选路看所有在途；提交前只和已确认资格及真实发送竞争，不能让多个旧预留互相否决。
    pending: usize,
    confirmed: usize,
}

impl DestinationWindow {
    fn blocked_until(&mut self, limit: i32, occupied: usize, now: Instant) -> Option<Instant> {
        let limit = (limit as usize).saturating_sub(occupied);
        if limit == 0 {
            // 预留尚无发送时刻。取消会提前通知，提交后按真实时刻重查。
            return Some(now + WINDOW);
        }
        while self
            .sent
            .front()
            .is_some_and(|at| now.duration_since(*at) >= WINDOW)
        {
            self.sent.pop_front();
        }
        // 降低上限时可能需多个记录离窗，而非仅等待最早一条。
        (self.sent.len() >= limit).then(|| self.sent[self.sent.len() - limit] + WINDOW)
    }
}

/// 预留一次 Worker 发送资格，不持锁等待实例准入。未提交即丢弃会释放资格并唤醒等待者。
#[must_use]
pub(crate) struct WorkerReservation<'a> {
    admission: &'a TargetAdmission,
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
        let limited = state.limits.contains_key(&key);
        let window = state.windows.get_mut(&key).expect("reserved destination");
        window.pending -= 1;
        if self.confirmed {
            window.confirmed -= 1;
        }
        if !limited {
            if window.pending == 0 {
                state.windows.remove(&key);
            }
        } else if sent {
            window.sent.push_back(Instant::now());
        } else {
            state.version += 1;
            drop(state);
            self.admission.changed.notify_waiters();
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
    Busy,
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
            Self::Busy => ModelTurnError::new(
                "target_rpm_busy",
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
    admission: TargetAdmission,
}

impl Drop for WorkerWaitSlotGuard {
    fn drop(&mut self) {
        let mut state = self.admission.inner.lock();
        state.waiting_roots = state.waiting_roots.saturating_sub(1);
    }
}

impl TargetAdmission {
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
            return Err(AdmissionError::Busy);
        }
        if let Some(window) = state.windows.get_mut(&key) {
            window.pending += 1;
        } else {
            state.windows.insert(
                key.clone(),
                DestinationWindow {
                    pending: 1,
                    ..Default::default()
                },
            );
        }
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
    pub fn configure(&self, config: RpmConfig) {
        let mut limits = HashMap::new();
        for destination in &config.destinations {
            if let Some(limit) = destination.rpm_limit {
                limits.insert(destination.destination_key(), limit);
            }
        }
        let publication = self.worker_publication.write();
        let mut state = self.inner.lock();
        // 不限期间不记录历史；只有始终受限的目的地保留窗口，数值调整不返还发送额度。
        state.windows.retain(|key, window| {
            if limits.contains_key(key) {
                return true;
            }
            // 在途资格随 guard 释放，不能在取消再启用限额时错扣另一请求的预留。
            window.sent.clear();
            window.pending != 0
        });
        state.limits = limits;
        state.config = config;
        state.publish();
        drop(state);
        drop(publication);
        self.notify_publication();
    }

    pub fn targets_changed(&self) {
        self.inner.lock().publish();
        self.notify_publication();
    }

    fn notify_publication(&self) {
        self.changed.notify_waiters();
        self.published.notify_waiters();
    }

    pub(crate) fn preferred_rpm_wait_remaining(&self, root: &RootRequest, now: Instant) -> bool {
        let state = self.inner.lock();
        let wait = root.shared.wait.lock();
        let used = wait.preferred
            + wait
                .preferred_started
                .map_or(Duration::ZERO, |started| now - started);
        !Duration::from_millis(state.config.preferred_wait_ms)
            .saturating_sub(used)
            .is_zero()
    }

    fn next_at(state: &mut State, key: &DestinationKey, now: Instant) -> Option<Instant> {
        let &limit = state.limits.get(key)?;
        let window = state.windows.get_mut(key)?;
        window.blocked_until(limit, window.pending, now)
    }

    pub(crate) fn version(&self) -> u64 {
        self.inner.lock().version
    }

    fn record_send(state: &mut State, key: &DestinationKey, now: Instant) -> Result<(), Instant> {
        if let Some(at) = Self::next_at(state, key, now) {
            return Err(at);
        }
        if state.limits.contains_key(key) {
            if let Some(window) = state.windows.get_mut(key) {
                window.sent.push_back(now);
            } else {
                state.windows.insert(
                    key.clone(),
                    DestinationWindow {
                        sent: VecDeque::from([now]),
                        ..Default::default()
                    },
                );
            }
        }
        Ok(())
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
    ) -> Result<(), AdmissionError> {
        let notified = match observed {
            WaitVersion::Provider(_) => self.published.notified(),
            WaitVersion::WithWorker(_) => self.changed.notified(),
        };
        tokio::pin!(notified);
        notified.as_mut().enable();
        let guard = {
            let mut state = self.inner.lock();
            let mut wait = root.shared.wait.lock();
            let now = Instant::now();
            let total_used =
                wait.total + wait.started.map_or(Duration::ZERO, |started| now - started);
            let total_left =
                Duration::from_millis(state.config.total_wait_ms).saturating_sub(total_used);
            if total_left.is_zero() {
                return Err(AdmissionError::Exhausted {
                    retry_after: Some(next.saturating_duration_since(now)),
                });
            }
            // 资格检查和注册通知之间可能发生发布或释放，不能错过唤醒。
            let changed = match observed {
                WaitVersion::Provider(version) => state.last_publication > version,
                WaitVersion::WithWorker(version) => state.version != version,
            };
            if changed {
                return Ok(());
            }
            let preferred_used = wait.preferred
                + wait
                    .preferred_started
                    .map_or(Duration::ZERO, |started| now - started);
            let preferred_left = Duration::from_millis(state.config.preferred_wait_ms)
                .saturating_sub(preferred_used);
            if preferred && preferred_left.is_zero() {
                return Ok(());
            }
            if wait.waiters == 0 {
                if state.waiting_roots >= state.config.queue_capacity {
                    return Err(AdmissionError::QueueFull);
                }
                state.waiting_roots += 1;
                wait.started = Some(now);
            }
            wait.waiters += 1;
            if preferred {
                if wait.preferred_waiters == 0 {
                    wait.preferred_started = Some(now);
                }
                wait.preferred_waiters += 1;
            }
            WaitGuard {
                admission: self.clone(),
                root: root.clone(),
                preferred,
                until: now
                    + if preferred {
                        total_left.min(preferred_left)
                    } else {
                        total_left
                    },
            }
        };
        #[cfg(test)]
        self.wait_started.notify_one();
        #[cfg(feature = "test-support")]
        self.pause_text_at(TextAdmissionPoint::Waiting).await;
        let until = next.min(guard.until);
        let result = tokio::select! {
            biased;
            _ = cancellation.cancelled() => Err(AdmissionError::Cancelled),
            () = deadline.wait() => Err(AdmissionError::Deadline),
            () = notified => Ok(()),
            () = tokio::time::sleep_until(until) => Ok(()),
        };
        drop(guard);
        result?;
        let state = self.inner.lock();
        let wait = root.shared.wait.lock();
        let used = wait.total
            + wait
                .started
                .map_or(Duration::ZERO, |started| started.elapsed());
        // 窗口释放与预算耗尽同时发生时，旧 root 不能获得一次迟到发送。
        if used >= Duration::from_millis(state.config.total_wait_ms) {
            return Err(AdmissionError::Exhausted {
                retry_after: Some(next.saturating_duration_since(Instant::now())),
            });
        }
        Ok(())
    }
}

struct WaitGuard {
    admission: TargetAdmission,
    root: RootRequest,
    preferred: bool,
    until: Instant,
}

impl Drop for WaitGuard {
    fn drop(&mut self) {
        let mut state = self.admission.inner.lock();
        let mut wait = self.root.shared.wait.lock();
        let now = Instant::now();
        if self.preferred {
            wait.preferred_waiters -= 1;
            if wait.preferred_waiters == 0
                && let Some(started) = wait.preferred_started.take()
            {
                wait.preferred += now - started;
            }
        }
        wait.waiters -= 1;
        if wait.waiters == 0 {
            if let Some(started) = wait.started.take() {
                wait.total += now - started;
            }
            state.waiting_roots -= 1;
        }
    }
}

enum SendDecision {
    Recheck,
    Admitted,
    Blocked(Instant),
}

/// 宿主 transport 在每次真实发送前调用；重试和复用连接不能绕过目的地额度。
#[derive(Clone)]
pub(crate) struct SendAdmission {
    pub(crate) admission: TargetAdmission,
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
        if self
            .storage
            .providers()
            .account_held_provider_ids()
            .await
            .map_err(|error| {
                AdmissionError::Rejected(ModelTurnError::new(
                    "provider_unavailable",
                    error.to_string(),
                ))
            })?
            .contains(provider.id.as_str())
        {
            return Err(rejected());
        }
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
            let suspensions = self
                .storage
                .providers()
                .model_allowance_suspensions()
                .await
                .map_err(|error| {
                    AdmissionError::Rejected(ModelTurnError::new(
                        "provider_unavailable",
                        error.to_string(),
                    ))
                })?;
            if crate::router::selector::model_allowance_is_suspended(
                &suspensions,
                &provider.id,
                &model.model_id,
                chrono::Utc::now().timestamp_millis(),
            ) {
                return Err(rejected());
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
            let admission = self.commit_send(version, observed_routes.as_ref(), current_key);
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
                SendDecision::Blocked(_)
                    if !self.sent.load(std::sync::atomic::Ordering::Acquire) =>
                {
                    return Err(AdmissionError::Busy);
                }
                SendDecision::Blocked(next) => {
                    self.admission
                        .wait(
                            &self.root,
                            next,
                            false,
                            &self.cancellation,
                            &self.deadline,
                            WaitVersion::Provider(version),
                        )
                        .await?
                }
            }
        }
    }

    fn commit_send(
        &self,
        version: u64,
        observed_routes: Option<&Arc<crate::router::RouteCache>>,
        current_key: Result<DestinationKey, AdmissionError>,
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
                    AdmissionError::Busy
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
        match TargetAdmission::record_send(&mut state, &current_key, Instant::now()) {
            Ok(()) => {
                self.sent.store(true, std::sync::atomic::Ordering::Release);
                Ok(SendDecision::Admitted)
            }
            Err(next) => Ok(SendDecision::Blocked(next)),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::rpm::DestinationRpmLimit;

    #[test]
    fn limit_reduction_retains_each_destination_window() {
        let admission = TargetAdmission::default();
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
        admission.configure(config(2));
        {
            let mut state = admission.inner.lock();
            TargetAdmission::record_send(&mut state, &a, now).unwrap();
            TargetAdmission::record_send(&mut state, &b, now).unwrap();
            TargetAdmission::record_send(&mut state, &a, now + Duration::from_secs(1)).unwrap();
        }
        admission.configure(config(1));
        {
            let mut state = admission.inner.lock();
            assert_eq!(
                TargetAdmission::next_at(&mut state, &a, now + Duration::from_secs(1)),
                Some(now + Duration::from_secs(1) + WINDOW)
            );
            assert_eq!(
                TargetAdmission::next_at(&mut state, &b, now),
                Some(now + WINDOW)
            );
            assert_eq!(
                TargetAdmission::record_send(&mut state, &a, now + WINDOW),
                Err(now + Duration::from_secs(1) + WINDOW)
            );
            TargetAdmission::record_send(&mut state, &b, now + WINDOW).unwrap();
        }
    }

    #[tokio::test]
    async fn worker_reservation_survives_limit_changes_and_wakes_waiters_on_drop() {
        let admission = TargetAdmission::default();
        let worker = crate::db::identity::TargetDestination::worker(
            "worker-1".into(),
            "llama.cpp".into(),
            "embed".into(),
        );
        let mut config = RpmConfig::from_setting(Some(
            r#"{"destinations":[{"worker_id":"worker-1","worker_engine_id":"llama.cpp","model":"embed","rpm_limit":2}]}"#,
        )).unwrap();
        admission.configure(config.clone());
        let first = admission.reserve_worker_send(&worker).unwrap();
        let second = admission.reserve_worker_send(&worker).unwrap();
        assert!(
            admission
                .try_record_worker_send_if_limited(&worker)
                .is_err()
        );
        admission.configure(RpmConfig::default());
        config.destinations[0].rpm_limit = Some(1);
        admission.configure(config);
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
        let admission = TargetAdmission::default();
        let worker = crate::db::identity::TargetDestination::worker(
            "worker-1".into(),
            "llama.cpp".into(),
            "embed".into(),
        );
        let mut config = RpmConfig::from_setting(Some(
            r#"{"destinations":[{"worker_id":"worker-1","worker_engine_id":"llama.cpp","model":"embed","rpm_limit":2}]}"#,
        )).unwrap();
        admission.configure(config.clone());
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
        admission.configure(config.clone());
        resume.send(()).unwrap();
        assert!(submitted.await.is_none());
        config.destinations[0].rpm_limit = Some(2);
        admission.configure(config);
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
        let admission = TargetAdmission::default();
        let worker = crate::db::identity::TargetDestination::worker(
            "worker-1".into(),
            "llama.cpp".into(),
            "embed".into(),
        );
        let mut winner = admission.reserve_worker_send(&worker).unwrap();
        let mut other = admission.reserve_worker_send(&worker).unwrap();
        admission.configure(RpmConfig::from_setting(Some(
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
        let admission = TargetAdmission::default();
        let worker = crate::db::identity::TargetDestination::worker(
            "worker-1".into(),
            "llama.cpp".into(),
            "embed".into(),
        );
        admission.configure(RpmConfig::from_setting(Some(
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
        let admission = TargetAdmission::default();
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
        admission.configure(parsed);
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
