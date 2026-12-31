//! Layered Route Target selection and failure policy.

use std::cmp::Reverse;
use std::collections::{BTreeMap, HashMap, HashSet, VecDeque};
use std::sync::Arc;
use std::time::Duration;
use tokio::time::Instant;

use parking_lot::Mutex;

use crate::db::identity::{
    ProviderId, TargetDestination, UpstreamModelId, WorkerEngineId, WorkerId, WorkerModelId,
};
use crate::db::models::{RoutePurpose, RouteSelectionStrategy, TargetConfig};
use crate::runtime_cache::RuntimeCache;
use crate::storage::pg18::routing_availability::{RoutingAvailability, RoutingAvailabilityIndex};
use stravia_runtime_contract::protocol::ir::{AiErrorKind, AiRequest, CanonicalPrefixView};
use stravia_worker_contract::{TaskError, TaskErrorCategory};

#[derive(Debug, Clone)]
pub struct SelectedTarget {
    pub destination: TargetDestination,

    pub priority: i32,
    pub first_token_timeout_ms: i64,
    pub target_retry_budget: i32,
    pub target_cooldown_ms: i64,
    pub max_queue_wait_ms: Option<u64>,
    pub thinking_level_map: Vec<crate::thinking::ThinkingLevelMapping>,
    /// Provider Model price snapshot for this attempt's cost and billing.
    pub pricing: Option<Arc<crate::provider_models::ModelCost>>,
}

impl SelectedTarget {
    pub fn provider_id(&self) -> Option<&ProviderId> {
        self.destination.provider_id()
    }

    pub fn worker_id(&self) -> Option<&WorkerId> {
        self.destination.worker_id()
    }

    pub fn worker_engine_id(&self) -> Option<&WorkerEngineId> {
        self.destination.worker_engine_id()
    }

    pub fn worker_model(&self) -> Option<&WorkerModelId> {
        self.destination.worker_model()
    }

    pub fn model(&self) -> Option<&UpstreamModelId> {
        self.destination.model()
    }

    pub fn model_str(&self) -> &str {
        self.destination.model_str()
    }

    pub fn is_worker(&self) -> bool {
        self.destination.is_worker()
    }
}

#[derive(Debug, Clone, PartialEq)]
pub enum FailureAction {
    RetrySame { delay: Duration },
    TryNextTarget,
    Stop,
}

#[derive(Debug, Clone)]
pub struct AttemptFailureSignal {
    pub kind: AiErrorKind,
    pub client_output_committed: bool,
    pub retry_after: Option<Duration>,
}

#[derive(Clone, Copy)]
enum RetryAfterPolicy {
    Wait(Duration),
    Cooldown(Duration),
}

#[derive(Debug, Clone, PartialEq, Eq, Hash, serde::Serialize)]
pub enum ConversationIdentity {
    GenerationParent(String),
    PromptCacheKey(String),
}

#[derive(Debug, Clone, Default, sqlx::FromRow)]
pub struct TargetSchedulingSnapshot {
    pub(super) target_key: String,
    pub(super) input_tokens_1h: Option<i64>,
    pub(super) uncached_input_tokens_1h: Option<i64>,
    pub(super) output_tokens_1h: Option<i64>,
    pub(super) cache_read_tokens_1h: Option<i64>,
    pub(super) cache_write_tokens_1h: Option<i64>,
    pub(super) attempts_1h: i64,
    pub(super) successes_1h: i64,
    pub(super) successful_upstream_ms_1h: Option<i64>,
    #[sqlx(default)]
    pub(super) duration_samples: Option<i64>,
    #[sqlx(default)]
    pub(super) first_token_samples: Option<i64>,
    pub(super) successful_first_token_ms_1h: Option<i64>,
    pub(super) successful_audio_duration_ms_1h: Option<i64>,
    pub(super) cost_input: Option<f64>,
    pub(super) cost_output: Option<f64>,
    pub(super) cost_cache_read: Option<f64>,
    pub(super) cost_cache_write: Option<f64>,
    /// Full Provider Model price snapshot for attempt cost/billing capture.
    /// Usage statistics never supply it.
    #[sqlx(skip)]
    pub(super) pricing: Option<Arc<crate::provider_models::ModelCost>>,
}

#[derive(Debug, Clone, Default)]
pub(crate) struct WorkerTargetSchedulingState {
    pub eligible: bool,
    pub available_slots: u32,
    pub warm_loaded: bool,
    pub capacity_version: u64,
}

#[derive(Default)]
pub(super) struct ProviderEligibility {
    pub enabled: bool,
    pub credential_invalid: bool,
    pub account_held: bool,
    pub suspended: bool,
}

#[derive(Debug, Clone, Default)]
pub struct RouteSchedulingSnapshot {
    pub(super) pg18: Option<Arc<RoutingAvailabilityIndex>>,
    pub(super) model_routing_holds: Arc<crate::gateway::ModelRoutingHolds>,
    pub(super) targets: Vec<TargetSchedulingSnapshot>,
    /// 已禁用的 Provider id 集合；与 `target.enabled` 同层在资格装配时排除，
    /// 直接落到下一优先级/可用 Target，不消耗尝试预算也不进入冷却。
    pub(super) disabled_providers: HashSet<String>,
    /// ADR-0073：凭据失效的 Provider id 集合。失效 Provider 的全部 Target
    /// 在资格装配时被排除，与 `is_enabled` 同一层，不进入熔断状态机。
    pub(super) credential_invalid_providers: HashSet<String>,
    pub(super) allowance_suspended_providers: HashSet<String>,
    pub(super) model_allowance_suspensions: Arc<HashMap<String, HashMap<String, i64>>>,
    pub(super) provider_model_aliases: HashMap<String, String>,
    /// ADR-0111：账号受限或需人工验证而挂起的 Provider id 集合。
    pub(super) account_held_providers: HashSet<String>,
    pub(super) worker_targets: HashMap<String, WorkerTargetSchedulingState>,
}

impl RouteSchedulingSnapshot {
    pub(crate) async fn availability_view(
        storage: &crate::storage::DynStorage,
        state: &RoutePolicyState,
        pg18: Option<Arc<RoutingAvailabilityIndex>>,
    ) -> anyhow::Result<Self> {
        let mut snapshot = Self {
            pg18,
            model_routing_holds: state.model_routing_holds.load_full(),
            ..Self::default()
        };
        if snapshot.pg18.is_none() {
            let providers = storage.providers();
            (
                snapshot.credential_invalid_providers,
                snapshot.allowance_suspended_providers,
                snapshot.account_held_providers,
                snapshot.model_allowance_suspensions,
            ) = tokio::try_join!(
                providers.credential_invalid_provider_ids(),
                providers.allowance_suspended_provider_ids(),
                providers.account_held_provider_ids(),
                providers.model_allowance_suspensions()
            )?;
        }
        Ok(snapshot)
    }

    pub(crate) fn permits_model(&self, key: &str, provider: &str, model: &str, now: i64) -> bool {
        let state = self.provider_eligibility(provider);
        state.enabled
            && !state.credential_invalid
            && !state.suspended
            && !state.account_held
            && !self.model_routing_hold(key, provider, model)
            && !self.model_allowance_suspended(key, provider, model, now)
            && self
                .pg18
                .as_ref()
                .is_none_or(|index| index.model(provider, model).is_some_and(|m| m.enabled))
    }
    pub(super) fn provider_eligibility(&self, id: &str) -> ProviderEligibility {
        if let Some(index) = &self.pg18 {
            // 投影完整，未命中代表已删除，不回源，也不为每个请求复制多组 ID。
            return index
                .eligibility(id)
                .map(|(state, suspended)| ProviderEligibility {
                    enabled: state.enabled,
                    credential_invalid: state.credential_invalid,
                    account_held: state.account_held,
                    suspended,
                })
                .unwrap_or_default();
        }
        ProviderEligibility {
            enabled: !self.disabled_providers.contains(id),
            credential_invalid: self.credential_invalid_providers.contains(id),
            account_held: self.account_held_providers.contains(id),
            suspended: self.allowance_suspended_providers.contains(id),
        }
    }
    pub(super) fn model_routing_hold(&self, key: &str, provider: &str, model: &str) -> bool {
        !self.model_routing_holds.is_empty()
            && self.model_routing_holds.contains_key(&(
                provider.to_owned(),
                self.provider_model_aliases
                    .get(key)
                    .map_or(model, String::as_str)
                    .to_owned(),
            ))
    }
    pub(super) fn model_allowance_suspended(
        &self,
        target_key: &str,
        provider_id: &str,
        model_id: &str,
        now_unix_ms: i64,
    ) -> bool {
        let canonical = self
            .provider_model_aliases
            .get(target_key)
            .map_or(model_id, String::as_str);
        if let Some(index) = &self.pg18 {
            return index.model_suspended(provider_id, canonical);
        }
        model_allowance_is_suspended(
            &self.model_allowance_suspensions,
            provider_id,
            canonical,
            now_unix_ms,
        )
    }
}

/// Evidence `router::selection` assembles for one selection. Fields stay
/// router-private so callers can only obtain it through `RouteSelector`.
#[derive(Debug, Clone)]
pub struct RouteAttemptContext {
    pub(super) cooldown: CooldownAttempts,
    pub(super) principal: String,
    pub(super) route_id: String,
    pub(super) purpose: RoutePurpose,
    pub(super) conversation: Option<ConversationIdentity>,
    pub(super) conversation_affinity_target: Option<String>,
    pub(super) conversation_affinity_from_continuation: bool,
    pub(super) cache_affinity_target: Option<String>,
    pub(super) cache_affinity_match: Option<super::cache_affinity::CacheAffinityMatch>,
    pub(super) estimated_uncached_input_tokens: u64,
    pub(super) now_ms: u64,
    pub(super) worker_reservation: WorkerReservationSlot,
}

impl RouteAttemptContext {
    pub(crate) fn allows_cache_affinity(&self) -> bool {
        self.purpose == RoutePurpose::Inference && self.conversation.is_none()
    }

    #[cfg(test)]
    pub(crate) fn for_test() -> Self {
        Self {
            cooldown: CooldownAttempts::default(),
            principal: "test-principal".into(),
            route_id: "test-route".into(),
            purpose: RoutePurpose::Inference,
            conversation: None,
            conversation_affinity_target: None,
            conversation_affinity_from_continuation: false,
            cache_affinity_target: None,
            cache_affinity_match: None,
            estimated_uncached_input_tokens: 0,
            now_ms: 0,
            worker_reservation: WorkerReservationSlot::default(),
        }
    }
}

#[derive(Debug, Clone, Default)]
pub(super) struct WorkerReservationSlot {
    inner: Arc<Mutex<Option<(String, u64)>>>,
}

impl WorkerReservationSlot {
    fn set(&self, key: String, id: u64) {
        *self.inner.lock() = Some((key, id));
    }

    fn take_if_matches(&self, key: &str) -> Option<u64> {
        let mut guard = self.inner.lock();
        match guard.as_ref() {
            Some((held_key, _)) if held_key == key => guard.take().map(|(_, id)| id),
            _ => None,
        }
    }
}

/// 同一个客户端根请求共享，隐藏续轮不能重新领取冷却例外。
#[derive(Debug, Clone, Default)]
pub(crate) struct CooldownAttempts {
    inner: Arc<Mutex<CooldownAttemptsInner>>,
}

#[derive(Debug, Default)]
struct CooldownAttemptsInner {
    selected: HashSet<String>,
    consumed: HashSet<String>,
    last_selected: Option<String>,
}

impl CooldownAttempts {
    fn claim(&self, key: &str) -> bool {
        self.inner.lock().consumed.insert(key.to_owned())
    }

    fn selected(&self, key: &str) {
        let mut inner = self.inner.lock();
        inner.selected.insert(key.to_owned());
        inner.last_selected = Some(key.to_owned());
    }

    fn available(&self, key: &str, preferred: Option<&str>) -> bool {
        let inner = self.inner.lock();
        (preferred == Some(key) || inner.selected.contains(key)) && !inner.consumed.contains(key)
    }
}

/// Observable runtime state of one Route Target, owned by `RoutePolicyState`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize)]
#[serde(rename_all = "snake_case")]
pub enum TargetRuntimeState {
    /// No cooldown record: the target takes part in scheduling. This is a
    /// scheduling default, not a measured-health verdict.
    Available,
    /// Inside the cooldown window; not eligible for selection.
    CoolingDown,
    /// Cooldown expired; the next selected request may probe the target.
    HalfOpen,
    /// A half-open probe is in flight; concurrent policies must fall back.
    Probing,
}

/// Point-in-time runtime status for one target key.
#[derive(Debug, Clone, PartialEq)]
pub struct TargetRuntimeStatus {
    pub state: TargetRuntimeState,
    pub cooldown_remaining_ms: Option<u64>,
}

#[derive(Clone)]
pub struct RoutePolicyState {
    pub(crate) counters: Arc<crate::rpm::metrics::Counters>,
    pg18: Arc<std::sync::OnceLock<Arc<RoutingAvailability>>>,
    pub(crate) model_routing_holds: Arc<arc_swap::ArcSwap<crate::gateway::ModelRoutingHolds>>,
    origin: Instant,
    inner: Arc<Mutex<RoutePolicyStateInner>>,
    worker_release_notify: Arc<tokio::sync::Notify>,
    worker_release_version: Arc<std::sync::atomic::AtomicU64>,
    pricing: Arc<arc_swap::ArcSwap<PricingTable>>,
    affinity: super::cache_affinity::RouteAffinityStore,
    vendor_rejections: super::vendor_rejection::VendorRejectionCache,
}

/// Failure and cooldown bookkeeping for one target. Entries are never removed, so the
/// globally monotonically increasing `epoch` survives recovery: a success or
/// failure recorded against an older epoch can never clear or rewrite a newer
/// cooldown generation (no ABA on delete/recreate).
#[derive(Debug, Clone, Default)]
struct TargetRuntime {
    consecutive_failures: u32,
    /// Cooldown expiry in `RoutePolicyState::now_ms` terms; `0` = not cooling.
    cooldown_until: u64,
    retry_after_until: u64,
    /// Generation of the latest cooldown write.
    epoch: u64,
    /// Epoch claimed by the in-flight half-open probe, if any. Only ever
    /// equals the entry's own `epoch`, so it doubles as probe identity.
    probe_epoch: Option<u64>,
    load: TargetLoad,
    latency: Option<PeakEwma>,
    recovered: Option<Instant>,
    paused: bool,
    /// `(reservation_id, capacity_version)` tuples at which concurrent Platform
    /// requests reserved a Worker slot before the next `CapacityUpdate` invalidated that snapshot.
    worker_reservations: VecDeque<(u64, u64)>,
}

#[derive(Debug, Clone, Copy, Default)]
struct TargetLoad {
    attempts: u64,
    input_tokens: u64,
    last_selected: u64,
}

pub struct AttemptLease {
    state: RoutePolicyState,
    context: RouteAttemptContext,
    target_key: String,
    epoch: u64,
    probe: bool,
    active: bool,
}

#[derive(Default)]
struct RoutePolicyStateInner {
    targets: HashMap<String, TargetRuntime>,
    next_epoch: u64,
    next_reservation_id: u64,
    selection_sequence: u64,
    /// `pricing_generation` bumps on every clear so a load that raced an
    /// invalidation can never reinsert stale data.
    pricing_generation: u64,
}

/// Full Provider Model price cached by `RoutePolicyState`. The scheduling
/// weights derive from the same snapshot at selection time, so no second
/// price cache exists.
#[derive(Debug, Clone, Default, serde::Serialize, serde::Deserialize)]
pub(super) struct TargetPricing {
    pub(super) cost: Option<Arc<crate::provider_models::ModelCost>>,
}

type PricingTable = HashMap<(String, String), Option<TargetPricing>>;

/// Result of a `RoutePolicyState::pricing` probe.
pub(super) enum PricingProbe {
    /// Nothing cached: the caller must load and hand the carried generation
    /// back to `RoutePolicyState::store_pricing`.
    Miss(u64),
    /// `Some` prices, or `None` for a known not-found/no-cost result.
    Hit(Option<TargetPricing>),
}

impl RoutePolicyStateInner {
    fn next_epoch(&mut self) -> u64 {
        self.next_epoch += 1;
        self.next_epoch
    }

    fn next_reservation_id(&mut self) -> u64 {
        self.next_reservation_id = self.next_reservation_id.wrapping_add(1).max(1);
        self.next_reservation_id
    }

    // 重试与跨请求失败只在这里累计；迟到结果不能改写新的冷却或探测世代。
    fn record_failure(
        &mut self,
        target_key: &str,
        epoch: u64,
        retry_budget: i32,
        cooldown_ms: i64,
        now_ms: u64,
        retry_after: Option<RetryAfterPolicy>,
    ) -> Option<u32> {
        let current = self.targets.get(target_key);
        if current.map_or(0, |runtime| runtime.epoch) != epoch {
            return None;
        }
        let consecutive_failures = current
            .map_or(0, |runtime| runtime.consecutive_failures)
            .saturating_add(1);
        let cooldown_ms = match retry_after {
            Some(RetryAfterPolicy::Cooldown(delay)) => delay.as_millis() as u64,
            _ => cooldown_ms.max(0) as u64,
        };
        let should_cool = cooldown_ms > 0
            && (matches!(retry_after, Some(RetryAfterPolicy::Cooldown(_)))
                || consecutive_failures > retry_budget.max(0) as u32
                || current.is_some_and(|runtime| runtime.probe_epoch == Some(epoch)));
        let load = current.map_or_else(TargetLoad::default, |runtime| runtime.load);
        let worker_reservations = current
            .map(|runtime| runtime.worker_reservations.clone())
            .unwrap_or_default();
        let next = TargetRuntime {
            latency: current.and_then(|r| r.latency),
            paused: current.is_some_and(|r| r.paused),
            recovered: current.and_then(|r| r.recovered),
            consecutive_failures,
            retry_after_until: match retry_after {
                Some(RetryAfterPolicy::Wait(delay)) => current
                    .map_or(0, |runtime| runtime.retry_after_until)
                    .max(now_ms.saturating_add(delay.as_millis().min(u64::MAX as u128) as u64)),
                Some(RetryAfterPolicy::Cooldown(_)) => now_ms.saturating_add(cooldown_ms),
                None => current.map_or(0, |runtime| runtime.retry_after_until),
            },
            cooldown_until: if should_cool {
                now_ms.saturating_add(cooldown_ms)
            } else {
                0
            },
            epoch: if should_cool {
                self.next_epoch()
            } else {
                epoch
            },
            probe_epoch: None,
            load,
            worker_reservations,
        };
        if let Some(runtime) = self.targets.get_mut(target_key) {
            *runtime = next;
        } else {
            self.targets.insert(target_key.to_owned(), next);
        }
        Some(consecutive_failures)
    }

    /// Releases a half-open probe slot so the target returns to `HalfOpen`
    /// instead of staying `Probing` forever. Only clears when the slot is
    /// still held by this exact probe generation.
    fn release_probe(&mut self, target_key: &str, epoch: u64) -> bool {
        if let Some(runtime) = self.targets.get_mut(target_key)
            && runtime.probe_epoch == Some(epoch)
        {
            runtime.probe_epoch = None;
            return true;
        }
        false
    }
}

#[cfg(test)]
impl Default for RoutePolicyState {
    fn default() -> Self {
        Self::new(RuntimeCache::local(1024 * 1024))
    }
}

impl RoutePolicyState {
    pub(crate) fn new(runtime_cache: RuntimeCache) -> Self {
        let affinity = super::cache_affinity::RouteAffinityStore::new(runtime_cache.clone());
        let vendor_rejections = super::vendor_rejection::VendorRejectionCache::new(runtime_cache);
        Self {
            pg18: Default::default(),
            model_routing_holds: Default::default(),
            origin: Instant::now(),
            counters: Default::default(),
            inner: Arc::new(Mutex::new(RoutePolicyStateInner::default())),
            worker_release_notify: Arc::new(tokio::sync::Notify::new()),
            worker_release_version: Arc::new(std::sync::atomic::AtomicU64::new(0)),
            pricing: Arc::default(),
            affinity,
            vendor_rejections,
        }
    }

    pub(crate) fn attach_pg18_availability(
        &self,
        projection: Arc<RoutingAvailability>,
    ) -> anyhow::Result<()> {
        self.pg18
            .set(projection)
            .map_err(|_| anyhow::anyhow!("PG 18 availability already attached"))
    }

    pub(crate) fn availability_snapshot(&self) -> Option<Arc<RoutingAvailabilityIndex>> {
        self.pg18.get().map(|projection| projection.snapshot())
    }

    pub(crate) fn affinity(&self) -> &super::cache_affinity::RouteAffinityStore {
        &self.affinity
    }

    pub(super) fn worker_release_notify(&self) -> &Arc<tokio::sync::Notify> {
        &self.worker_release_notify
    }

    pub(super) fn worker_release_version(&self) -> u64 {
        self.worker_release_version
            .load(std::sync::atomic::Ordering::Acquire)
    }

    fn notify_worker_waiters(&self) {
        self.worker_release_version
            .fetch_add(1, std::sync::atomic::Ordering::Release);
        self.worker_release_notify.notify_waiters();
    }

    /// 查询精确请求的拒绝范围，未命中时不影响选路。
    pub(crate) async fn request_rejection(
        &self,
        principal: &stravia_runtime_contract::Principal,
        route_id: &str,
        prefix: &CanonicalPrefixView,
    ) -> Option<super::vendor_rejection::RejectionScope> {
        self.vendor_rejections
            .lookup(principal, route_id, prefix)
            .await
    }

    /// 对同一调用方和路由下的精确请求记忆终态策略拒绝，不影响其他请求的目标健康。
    pub(crate) async fn record_content_filter(
        &self,
        principal: &stravia_runtime_contract::Principal,
        route_id: &str,
        prefix: &CanonicalPrefixView,
    ) {
        self.vendor_rejections
            .record(
                principal,
                route_id,
                prefix,
                super::vendor_rejection::RejectionScope::ContentFiltered,
            )
            .await;
    }

    pub(crate) async fn record_vendor_rejection(
        &self,
        principal: &stravia_runtime_contract::Principal,
        route_id: &str,
        prefix: &CanonicalPrefixView,
        vendor: &str,
    ) {
        self.vendor_rejections
            .record_rejection(principal, route_id, prefix, vendor)
            .await;
    }

    pub fn now_ms(&self) -> u64 {
        self.origin.elapsed().as_millis().min(u64::MAX as u128) as u64
    }

    pub(crate) fn permits_send(&self, target_key: &str, epoch: u64, single_attempt: bool) -> bool {
        let inner = self.inner.lock();
        inner.targets.get(target_key).map_or(epoch == 0, |runtime| {
            runtime.epoch == epoch
                && runtime.retry_after_until <= self.now_ms()
                && (runtime.cooldown_until == 0 || single_attempt)
        })
    }

    /// Observable runtime status of one target key. A key with no runtime
    /// record reports `Available` — eligible for scheduling, not a measured
    /// health verdict.
    pub fn target_status(&self, target_key: &str) -> TargetRuntimeStatus {
        self.target_status_at(target_key, self.now_ms())
    }

    fn target_status_at(&self, target_key: &str, now_ms: u64) -> TargetRuntimeStatus {
        let inner = self.inner.lock();
        let Some(runtime) = inner.targets.get(target_key) else {
            return TargetRuntimeStatus {
                state: TargetRuntimeState::Available,
                cooldown_remaining_ms: None,
            };
        };
        if runtime.cooldown_until == 0 {
            return TargetRuntimeStatus {
                state: TargetRuntimeState::Available,
                cooldown_remaining_ms: None,
            };
        }
        if runtime.cooldown_until > now_ms {
            return TargetRuntimeStatus {
                state: TargetRuntimeState::CoolingDown,
                cooldown_remaining_ms: Some(runtime.cooldown_until - now_ms),
            };
        }
        TargetRuntimeStatus {
            state: if runtime.probe_epoch.is_some() {
                TargetRuntimeState::Probing
            } else {
                TargetRuntimeState::HalfOpen
            },
            cooldown_remaining_ms: None,
        }
    }

    /// 异步读取托管在共享 `RuntimeCache` 中的会话亲和目标。
    pub(super) async fn conversation_target(
        &self,
        principal: &str,
        route_id: &str,
        identity: &ConversationIdentity,
    ) -> Option<String> {
        self.affinity
            .conversation_target(principal, route_id, identity)
            .await
    }

    /// 同步读取本地内存层已有会话亲和目标，不阻塞 Tokio 线程。
    fn conversation_target_local(
        &self,
        principal: &str,
        route_id: &str,
        identity: &ConversationIdentity,
    ) -> Option<String> {
        self.affinity
            .conversation_target_local(principal, route_id, identity)
    }

    /// The single success path: clears the target's cooldown when the
    /// recorded generation still owns it, releases the in-flight input
    /// reservation, and stores conversation affinity. A success carrying a
    /// stale `epoch` can never clear a newer cooldown or an in-flight probe.
    pub async fn finish_success(
        &self,
        context: &RouteAttemptContext,
        target_key: &str,
        epoch: u64,
    ) {
        let (released_worker, cleared_gate) = {
            let mut inner = self.inner.lock();
            let mut cleared_gate = false;
            if let Some(runtime) = inner.targets.get_mut(target_key)
                && runtime.epoch == epoch
            {
                cleared_gate = runtime.cooldown_until > 0 || runtime.probe_epoch.is_some();
                if cleared_gate {
                    runtime.recovered = Some(Instant::now());
                }
                runtime.consecutive_failures = 0;
                runtime.cooldown_until = 0;
                runtime.probe_epoch = None;
            }
            let released_worker = release_reservation(
                &mut inner.targets,
                target_key,
                context.estimated_uncached_input_tokens,
                &context.worker_reservation,
            );
            (released_worker, cleared_gate)
        };
        if released_worker || cleared_gate {
            self.notify_worker_waiters();
        }
        if let Some(identity) = context.conversation.as_ref() {
            self.affinity
                .record_conversation_target(
                    &context.principal,
                    &context.route_id,
                    identity,
                    target_key,
                )
                .await;
        }
    }

    /// 累计当前世代的一次上游失败，返回连续失败数；迟到结果返回 None。
    /// 超过重试预算才冷却，半开探测失败立即重新冷却；0 冷却仅关闭调度门禁。
    pub fn record_failure(
        &self,
        target_key: &str,
        epoch: u64,
        retry_budget: i32,
        cooldown_ms: i64,
    ) -> Option<u32> {
        let now_ms = self.now_ms();
        let mut inner = self.inner.lock();
        inner.record_failure(target_key, epoch, retry_budget, cooldown_ms, now_ms, None)
    }

    pub(crate) fn record_failure_with_retry_after(
        &self,
        target: &SelectedTarget,
        epoch: u64,
        retry_after: Option<Duration>,
    ) {
        let target_key = selected_target_key(target);
        let now_ms = self.now_ms();
        let mut inner = self.inner.lock();
        inner.record_failure(
            &target_key,
            epoch,
            target.target_retry_budget,
            target.target_cooldown_ms,
            now_ms,
            retry_after_policy(target, retry_after),
        );
    }

    /// Provider 内部恢复会吞掉原失败，只有仍可继续时在这里计数。
    /// 达到阈值或失去资格时不计数，由执行器接收原错误并统一收口。
    pub(crate) fn try_record_recovery_failure(
        &self,
        target_key: &str,
        epoch: u64,
        retry_budget: i32,
        cooldown_ms: i64,
    ) -> bool {
        let mut inner = self.inner.lock();
        let current = inner.targets.get(target_key);
        if current.map_or(0, |runtime| runtime.epoch) != epoch
            || current.is_some_and(|runtime| runtime.cooldown_until != 0)
            || current.map_or(0, |runtime| runtime.consecutive_failures)
                >= retry_budget.max(0) as u32
        {
            return false;
        }
        inner.record_failure(
            target_key,
            epoch,
            retry_budget,
            cooldown_ms,
            self.now_ms(),
            None,
        );
        true
    }

    pub fn reservation(
        &self,
        context: RouteAttemptContext,
        target_key: String,
        epoch: u64,
        probe: bool,
    ) -> AttemptLease {
        AttemptLease {
            state: self.clone(),
            context,
            target_key,
            epoch,
            probe,
            active: true,
        }
    }

    fn release(&self, context: &RouteAttemptContext, target_key: &str, epoch: u64, probe: bool) {
        let mut inner = self.inner.lock();
        let released_worker = release_reservation(
            &mut inner.targets,
            target_key,
            context.estimated_uncached_input_tokens,
            &context.worker_reservation,
        );
        let released_probe = probe && inner.release_probe(target_key, epoch);
        drop(inner);
        if released_worker || released_probe {
            self.notify_worker_waiters();
        }
    }

    /// Probe the shared pricing cache for `(provider_id, requested model)`.
    /// On `Miss` the caller loads outside the lock and stores the result under
    /// the carried generation; `Hit` covers both priced and negative entries.
    pub(super) fn pricing(&self, provider_id: &str, model: &str) -> PricingProbe {
        let key = (provider_id.to_owned(), model.to_owned());
        match self.pricing.load().get(&key) {
            Some(pricing) => PricingProbe::Hit(pricing.clone()),
            None => PricingProbe::Miss(self.inner.lock().pricing_generation),
        }
    }

    /// Store a freshly loaded pricing result under the generation it was
    /// loaded against. A generation mismatch means an invalidation landed
    /// while the load was in flight, so the possibly-stale value is dropped.
    pub(super) fn store_pricing(
        &self,
        generation: u64,
        provider_id: &str,
        model: &str,
        pricing: Option<TargetPricing>,
    ) {
        // clear 替换整张表；若它抢先发布，rcu 重试时必须重新校验代次。
        self.pricing.rcu(|current| {
            if self.inner.lock().pricing_generation != generation {
                return Arc::clone(current);
            }
            let mut next = (**current).clone();
            next.insert((provider_id.to_owned(), model.to_owned()), pricing.clone());
            Arc::new(next)
        });
    }

    /// Drop every cached price: a local admin write committed or a config
    /// epoch change was observed. Bumping the generation keeps loads that started
    /// before this call from reinserting stale entries.
    /// 只更新已领取目标且 epoch 仍匹配的样本，过期尝试不得污染新一轮探测。
    pub(crate) fn record_first_token(&self, key: &str, epoch: u64, ms: i64) {
        let mut state = self.inner.lock();
        if let Some(runtime) = state.targets.get_mut(key)
            && runtime.epoch == epoch
        {
            runtime.latency = Some(PeakEwma::sample(
                runtime.latency,
                ms.max(1) as f64,
                Instant::now(),
            ));
        }
    }

    pub fn clear_pricing(&self) {
        let mut inner = self.inner.lock();
        inner.pricing_generation = inner.pricing_generation.wrapping_add(1);
        self.pricing.store(Arc::default());
    }
}

impl AttemptLease {
    pub fn complete(mut self) {
        self.active = false;
    }
}

impl Drop for AttemptLease {
    fn drop(&mut self) {
        if self.active {
            self.state
                .release(&self.context, &self.target_key, self.epoch, self.probe);
        }
    }
}

struct RouteCandidate {
    target: SelectedTarget,
    key: String,
    traffic: f64,
    latency: Option<f64>,
    amber: bool,
    hrw: Option<f64>,
    recovery: f64,
    worker_state: Option<WorkerTargetSchedulingState>,
}

#[derive(Debug, Clone)]
pub(crate) struct WorkerDispatchSnapshot {
    pub(crate) idle_count: usize,
    pub(crate) preferred_busy_wait_ms: Option<u64>,
    pub(crate) any_busy_workers: bool,
    pub(crate) busy_wait_budget_ms: Option<u64>,
    pub(crate) preferred_rpm_wait_at: Option<Instant>,
    pub(crate) earliest_rpm_at: Option<Instant>,
    pub(crate) earliest_cooldown_ms: Option<u64>,
}

fn effective_worker_available_slots(
    candidate: &RouteCandidate,
    inner: &RoutePolicyStateInner,
) -> Option<u32> {
    let ws = candidate.worker_state.as_ref()?;
    let reserved = inner.targets.get(&candidate.key).map_or(0, |runtime| {
        runtime
            .worker_reservations
            .iter()
            .filter(|&&(_, version)| version == ws.capacity_version)
            .count() as u32
    });
    Some(ws.available_slots.saturating_sub(reserved))
}

pub struct RouteAttemptPolicy {
    context: RouteAttemptContext,
    state: RoutePolicyState,
    ordered: Vec<RouteCandidate>,
    strategy: RouteSelectionStrategy,
    current_target_key: Option<String>,
    /// Runtime generation of the selected target; `0` when no record existed
    /// at selection time.
    current_epoch: u64,
    /// `true` while this policy holds the target's half-open probe slot.
    current_probe: bool,
    current_exception: bool,
    preferred: Option<String>,
    preferred_source: Option<&'static str>,
    pub(super) rpm_recheck: Option<crate::rpm::runtime::RecheckTurn>,
    preferred_prefix_source: Option<&'static str>,
}

impl RouteAttemptPolicy {
    /// Construction is router-private: callers receive a ready policy from
    /// `RouteSelector::select` and only drive it.
    pub(super) fn new(
        strategy: &str,
        targets: &[TargetConfig],
        context: RouteAttemptContext,
        snapshot: &RouteSchedulingSnapshot,
        state: RoutePolicyState,
    ) -> Self {
        // `context.now_ms` is the authoritative evidence clock — tests inject a
        // virtual clock through it — while `state.now_ms()` floors it so a
        // stale signal can never rewind the cooldown window in production.
        let now_ms = context.now_ms.max(state.now_ms());
        let (preferred, preferred_source, preferred_prefix_source) =
            if let Some(identity) = context.conversation.as_ref() {
                if let Some(target) =
                    state.conversation_target_local(&context.principal, &context.route_id, identity)
                {
                    (
                        Some(target),
                        Some("conversation_affinity"),
                        Some("conversation"),
                    )
                } else if let Some(target) = context.conversation_affinity_target.clone() {
                    let prefix_source = if context.conversation_affinity_from_continuation {
                        "continuation"
                    } else {
                        "conversation"
                    };
                    (
                        Some(target),
                        Some("conversation_affinity"),
                        Some(prefix_source),
                    )
                } else if let Some(target) = context.cooldown.inner.lock().last_selected.clone() {
                    (Some(target), Some("last_selected"), Some("last_selected"))
                } else {
                    (None, None, None)
                }
            } else if let Some(target) = context
                .allows_cache_affinity()
                .then(|| context.cache_affinity_target.clone())
                .flatten()
            {
                (Some(target), Some("cache_affinity"), Some("prefix_cache"))
            } else if let Some(target) = context.cooldown.inner.lock().last_selected.clone() {
                (Some(target), Some("last_selected"), Some("last_selected"))
            } else {
                (None, None, None)
            };
        let snapshots = snapshot
            .targets
            .iter()
            .map(|item| (item.target_key.as_str(), item))
            .collect::<HashMap<_, _>>();
        let mut priority_groups = BTreeMap::<Reverse<i32>, Vec<&TargetConfig>>::new();
        let now_unix_ms = chrono::Utc::now().timestamp_millis();
        let mut inner = state.inner.lock();
        for target in targets {
            if !target.enabled {
                continue;
            }
            let key = persisted_target_key(target);
            match &target.destination {
                TargetDestination::Model {
                    provider_id,
                    model_id,
                } => {
                    // 已禁用、凭据失效、额度守护暂停或账号挂起的 Provider 不参与调度——
                    // 均为持久化资格状态，不进入瞬态冷却探活。
                    if context.purpose.is_text_retrieval() {
                        continue;
                    }
                    if !snapshot.permits_model(
                        &key,
                        provider_id.as_str(),
                        model_id.as_str(),
                        now_unix_ms,
                    ) {
                        inner.targets.entry(key).or_default().paused = true;
                        continue;
                    }
                    if let Some(runtime) = inner.targets.get_mut(&key)
                        && std::mem::take(&mut runtime.paused)
                    {
                        runtime.recovered = Some(Instant::now());
                    }
                }
                TargetDestination::WorkerEngine { .. } => {
                    if !snapshot
                        .worker_targets
                        .get(&key)
                        .is_some_and(|state| state.eligible)
                    {
                        continue;
                    }
                }
            }
            // Actively-cooling targets are ineligible. Half-open and probing
            // targets stay candidates: `next_healthy` is the single authority
            // that claims the one probe slot while actually selecting.
            if inner
                .targets
                .get(&key)
                .is_some_and(|runtime| runtime.cooldown_until > now_ms)
                && !context.cooldown.available(&key, preferred.as_deref())
            {
                continue;
            }
            priority_groups
                .entry(Reverse(target.priority))
                .or_default()
                .push(target);
        }
        drop(inner);
        let strategy = strategy
            .parse::<RouteSelectionStrategy>()
            .unwrap_or_default();
        let purpose = context.purpose;
        let mut ordered = Vec::with_capacity(targets.len());
        for group in priority_groups.into_values() {
            let weights = traffic_weights(&group, &snapshots);
            ordered.extend(group.into_iter().map(|target| {
                let key = persisted_target_key(target);
                let target_snapshot = snapshots.get(key.as_str()).copied();
                let worker_state = target
                    .is_worker()
                    .then(|| snapshot.worker_targets.get(&key).cloned())
                    .flatten();
                RouteCandidate {
                    amber: false,
                    hrw: None,
                    recovery: 1.0,
                    target: to_selected(
                        target,
                        target_snapshot.and_then(|item| item.pricing.clone()),
                    ),
                    traffic: traffic_score(purpose, target_snapshot, weights),
                    latency: target_snapshot.and_then(|item| latency_score(purpose, item)),
                    worker_state,
                    key,
                }
            }));
        }
        Self {
            context,
            state,
            ordered,
            strategy,
            current_target_key: None,
            current_epoch: 0,
            current_probe: false,
            current_exception: false,
            preferred,
            preferred_source,
            rpm_recheck: None,
            preferred_prefix_source,
        }
    }

    /// 当实际选中的目标匹配本轮路由亲和偏好时，返回命中的亲和来源标签。
    pub(crate) fn affinity_hit_for(&self, selected_target_key: &str) -> Option<&'static str> {
        (self.preferred.as_deref() == Some(selected_target_key))
            .then_some(self.preferred_source)
            .flatten()
    }

    /// 返回 `PrefixDiagnostics` 使用的标准化亲和来源标签：
    /// `"conversation" | "prefix_cache" | "continuation" | "last_selected"`。
    pub(crate) fn prefix_affinity_source_for(
        &self,
        selected_target_key: &str,
    ) -> Option<&'static str> {
        (self.preferred.as_deref() == Some(selected_target_key))
            .then_some(self.preferred_prefix_source)
            .flatten()
    }

    /// 返回本轮路由前缀缓存亲和匹配基线（仅在 `RouteAffinityStore` 实际命中时为 `Some`）。
    pub(crate) fn cache_affinity_match(
        &self,
    ) -> Option<&super::cache_affinity::CacheAffinityMatch> {
        self.context.cache_affinity_match.as_ref()
    }

    pub fn candidates(&self) -> impl Iterator<Item = &SelectedTarget> {
        self.ordered.iter().map(|candidate| &candidate.target)
    }

    /// 仅观察当前健康资格；RPM 等待不能提前占用半开槽或冷却例外。
    pub(crate) fn retain_eligible(&mut self, excluded: &HashSet<String>) {
        let inner = self.state.inner.lock();
        let now_ms = self.context.now_ms.max(self.state.now_ms());
        let cooldown = &self.context.cooldown;
        let preferred = self.preferred.as_deref();
        self.ordered.retain(|candidate| {
            let key = &candidate.key;
            if excluded.contains(key) {
                return false;
            }
            let Some(runtime) = inner.targets.get(key) else {
                return true;
            };
            if runtime.retry_after_until > now_ms {
                return false;
            }
            if runtime.cooldown_until == 0 {
                return true;
            }
            if runtime.cooldown_until > now_ms {
                return cooldown.available(key, preferred);
            }
            runtime.probe_epoch.is_none()
        });
    }

    /// 尚未发送时归还本策略领取的机会；调用者必须以发送状态作证。
    pub fn release_unsent_exception(&mut self) {
        if self.current_exception
            && let Some(key) = self.current_target_key.as_ref()
        {
            self.context.cooldown.inner.lock().consumed.remove(key);
            self.current_exception = false;
        }
    }

    /// The evidence context this policy was assembled with.
    pub fn context(&self) -> &RouteAttemptContext {
        &self.context
    }

    /// The shared cooldown/reservation/affinity state behind this policy.
    pub fn state(&self) -> &RoutePolicyState {
        &self.state
    }

    pub fn retain(&mut self, mut predicate: impl FnMut(&SelectedTarget) -> bool) {
        self.ordered
            .retain(|candidate| predicate(&candidate.target));
    }

    pub fn is_empty(&self) -> bool {
        self.ordered.is_empty()
    }

    pub(super) fn prepare_capacity(
        &mut self,
        rpm: &crate::rpm::RouteScheduler,
        now: Instant,
        prefix: Option<&CanonicalPrefixView>,
        root_id: Option<&str>,
    ) {
        // 只复制恢复时间；绝不在健康锁内进入 RPM 锁（发包顺序为 RPM → 健康）。
        let (recovered, seq) = {
            let mut inner = self.state.inner.lock();
            (
                self.ordered
                    .iter()
                    .map(|c| {
                        inner.targets.get_mut(&c.key).and_then(|r| {
                            r.recovered = crate::rpm::gcra::active_recovery(r.recovered, now);
                            r.recovered
                        })
                    })
                    .collect::<Vec<_>>(),
                inner.selection_sequence,
            )
        };
        let mut anchor = None;
        for (item, since) in self.ordered.iter_mut().zip(recovered) {
            let (amber, weight) = rpm.capacity(&item.target, now, since);
            item.amber = amber;
            item.recovery = since.map_or(1.0, |t| {
                crate::rpm::gcra::ramp(now.saturating_duration_since(t))
            });
            item.hrw = weight.map(|weight| {
                let seed = anchor.get_or_insert_with(|| {
                    use sha2::{Digest, Sha256};
                    let mut h = Sha256::new();
                    h.update(self.context.principal.as_bytes());
                    h.update([0]);
                    match self.context.conversation.as_ref() {
                        Some(ConversationIdentity::PromptCacheKey(k)) => h.update(k.as_bytes()),
                        Some(ConversationIdentity::GenerationParent(_)) if root_id.is_some() => {
                            h.update(root_id.unwrap_or_default().as_bytes())
                        }
                        _ => {
                            if let Some(first) =
                                prefix.and_then(|p| p.item_hashes().get(p.leading_control_items()))
                            {
                                h.update(first)
                            } else {
                                h.update(seq.to_be_bytes())
                            }
                        }
                    }
                    <[u8; 32]>::from(h.finalize())
                });
                rendezvous(seed, &item.key, weight)
            });
        }
    }

    pub(super) fn preferred_wait(
        &self,
        dispatch: &WorkerDispatchSnapshot,
        now: Instant,
        remaining: Duration,
    ) -> Option<Instant> {
        let at = dispatch.preferred_rpm_wait_at?;
        let wait = at.saturating_duration_since(now);
        let alternative = if dispatch.idle_count > 0 {
            Duration::ZERO
        } else {
            dispatch.earliest_rpm_at?.saturating_duration_since(now)
        };
        (wait <= remaining
            && (alternative >= wait
                || self.worth_waiting(wait.saturating_sub(alternative), remaining)))
        .then_some(at)
    }

    fn worth_waiting(&self, wait: Duration, preferred_left: Duration) -> bool {
        // 根请求内的上次选择不是跨请求缓存命中，不能为它额外阻塞更早就绪的候选。
        if self.preferred_source == Some("last_selected") {
            return false;
        }
        let units = self
            .context
            .cache_affinity_match
            .as_ref()
            .map_or(0, |m| m.matched_prefix_units as u64);
        // 无实测 prefill 时按 2k tokens/s、每匹配单元 4 tokens 估算，加 1.2 倍余量即 tokens × 3/5 ms。
        let tokens = self
            .context
            .estimated_uncached_input_tokens
            .saturating_add(units.saturating_mul(4));
        wait <= Duration::from_millis((tokens.saturating_mul(3) / 5).max(250)).min(preferred_left)
    }

    pub(crate) fn inspect_worker_dispatch(
        &self,
        is_rpm_blocked: impl Fn(&SelectedTarget) -> Option<Instant>,
        preferred_rpm_remaining: bool,
        all_targets: &[TargetConfig],
        excluded: &HashSet<String>,
        default_worker_wait_ms: u64,
    ) -> WorkerDispatchSnapshot {
        let preferred = self.preferred.as_deref();
        let mut idle_count = 0usize;
        let mut max_idle_priority: Option<i32> = None;
        let mut note_idle = |candidate: &RouteCandidate| {
            idle_count += 1;
            let priority = candidate.target.priority;
            max_idle_priority = Some(max_idle_priority.map_or(priority, |p| p.max(priority)));
        };
        let mut workers = Vec::new();
        let mut preferred_rpm_wait_at: Option<Instant> = None;
        let mut earliest_rpm_at: Option<Instant> = None;

        // 发送提交会持有 RPM 锁检查路由健康。两处选路都必须先完成 RPM 查询，
        // 再锁定路由状态读取同一时刻的 Worker 预留量，不能反向嵌套这两把锁。
        for candidate in &self.ordered {
            if let Some(rpm_at) = is_rpm_blocked(&candidate.target) {
                if preferred_rpm_remaining && preferred == Some(candidate.key.as_str()) {
                    preferred_rpm_wait_at =
                        Some(preferred_rpm_wait_at.map_or(rpm_at, |prev| prev.min(rpm_at)));
                }
                earliest_rpm_at = Some(earliest_rpm_at.map_or(rpm_at, |prev| prev.min(rpm_at)));
                continue;
            }
            if candidate.worker_state.is_some() {
                workers.push(candidate);
            } else {
                note_idle(candidate);
            }
        }

        let inner = self.state.inner.lock();
        let now_ms = self.context.now_ms.max(self.state.now_ms());
        workers.retain(|candidate| {
            if effective_worker_available_slots(candidate, &inner) == Some(0) {
                return true;
            }
            note_idle(candidate);
            false
        });
        let busy_workers = workers;
        let preferred_busy_wait_ms = if idle_count > 0 {
            busy_workers
                .iter()
                .filter_map(|candidate| {
                    let wait_ms = candidate.target.max_queue_wait_ms.filter(|&w| w > 0)?;
                    let beats_idle = max_idle_priority.is_none_or(|idle_p| {
                        candidate.target.priority > idle_p
                            || (preferred == Some(candidate.key.as_str())
                                && candidate.target.priority >= idle_p)
                    });
                    beats_idle.then_some(wait_ms)
                })
                .max()
        } else {
            None
        };

        let any_busy_workers = !busy_workers.is_empty();
        let busy_wait_budget_ms = busy_workers
            .iter()
            .map(|candidate| {
                candidate
                    .target
                    .max_queue_wait_ms
                    .unwrap_or(default_worker_wait_ms)
            })
            .max();

        let mut earliest_cooldown_ms: Option<u64> = None;
        for target in all_targets {
            if !target.enabled {
                continue;
            }
            let key = persisted_target_key(target);
            if excluded.contains(&key) {
                continue;
            }
            if let Some(runtime) = inner.targets.get(&key) {
                let wait_until = runtime.cooldown_until.max(runtime.retry_after_until);
                if wait_until > now_ms {
                    let delta = wait_until - now_ms;
                    earliest_cooldown_ms =
                        Some(earliest_cooldown_ms.map_or(delta, |prev| prev.min(delta)));
                }
            }
        }

        WorkerDispatchSnapshot {
            idle_count,
            preferred_busy_wait_ms,
            any_busy_workers,
            busy_wait_budget_ms,
            preferred_rpm_wait_at,
            earliest_rpm_at,
            earliest_cooldown_ms,
        }
    }

    pub(crate) fn retain_dispatchable_targets(
        &mut self,
        is_rpm_blocked: impl Fn(&SelectedTarget) -> bool,
    ) {
        let mut has_workers = false;
        self.ordered.retain(|candidate| {
            if is_rpm_blocked(&candidate.target) {
                return false;
            }
            has_workers |= candidate.worker_state.is_some();
            true
        });
        if has_workers {
            let inner = self.state.inner.lock();
            self.ordered
                .retain(|candidate| effective_worker_available_slots(candidate, &inner) != Some(0));
        }
    }

    pub fn next_healthy(&mut self) -> Option<SelectedTarget> {
        self.skip_current();
        let now_ms = self.context.now_ms.max(self.state.now_ms());
        let mut inner = self.state.inner.lock();
        let cooldown = &self.context.cooldown;
        let preferred = self.preferred.as_deref();
        self.ordered.retain(|candidate| {
            let Some(runtime) = inner.targets.get(&candidate.key) else {
                return true;
            };
            runtime.retry_after_until <= now_ms
                && (runtime.cooldown_until == 0
                    || if runtime.cooldown_until > now_ms {
                        cooldown.available(&candidate.key, preferred)
                    } else {
                        runtime.probe_epoch.is_none()
                    })
        });
        // 先固定可投递泳道，再为整个泳道选一种比较规则，避免混合限额下的非传递比较。
        let lane = |item: &RouteCandidate| {
            (effective_worker_available_slots(item, &inner) != Some(0)).then_some((
                preferred != Some(item.key.as_str()),
                item.amber,
                std::cmp::Reverse(item.target.priority),
            ))
        };
        let best = self.ordered.iter().filter_map(lane).min()?;
        let candidates = self.ordered.iter().filter(|item| lane(item) == Some(best));
        let hrw = candidates.clone().all(|item| item.hrw.is_some());
        let explore = inner.selection_sequence % 64 == 63;
        let latency_of = |item: &RouteCandidate| {
            inner
                .targets
                .get(&item.key)
                .and_then(|r| r.latency)
                .map(|l| l.ms)
                .or(item.latency)
        };
        let latency = self.strategy == RouteSelectionStrategy::LatencyPreference
            && candidates
                .clone()
                .filter(|item| latency_of(item).is_some())
                .take(2)
                .count()
                == 2;
        // 排序和占位共用同一临界区；提前准备的 policy 不能沿用旧的在途快照。
        let index = self
            .ordered
            .iter()
            .enumerate()
            .filter(|(_, item)| lane(item) == Some(best))
            .min_by(|(_, left), (_, right)| {
                let left_load = inner
                    .targets
                    .get(&left.key)
                    .map_or_else(TargetLoad::default, |item| item.load);
                let right_load = inner
                    .targets
                    .get(&right.key)
                    .map_or_else(TargetLoad::default, |item| item.load);
                let left_warm = left.worker_state.as_ref().is_some_and(|w| w.warm_loaded);
                let right_warm = right.worker_state.as_ref().is_some_and(|w| w.warm_loaded);
                let order = if latency && explore {
                    left_load.last_selected.cmp(&right_load.last_selected)
                } else if latency || hrw {
                    let cost = |item: &RouteCandidate, load: TargetLoad| {
                        let base = if latency {
                            latency_of(item).unwrap_or(f64::INFINITY)
                        } else {
                            item.hrw.expect("finite lane")
                        };
                        base * (1.0 + load.attempts as f64)
                    };
                    cost(left, left_load).total_cmp(&cost(right, right_load))
                } else {
                    left_load.attempts.cmp(&right_load.attempts).then_with(|| {
                        let pressure = |item: &RouteCandidate, load: TargetLoad| {
                            let tokens = if self.context.purpose == RoutePurpose::Inference {
                                load.input_tokens as f64
                            } else {
                                0.0
                            };
                            (1.0 + item.traffic + tokens) / item.recovery
                        };
                        pressure(left, left_load).total_cmp(&pressure(right, right_load))
                    })
                };
                order
                    .then_with(|| right_warm.cmp(&left_warm))
                    .then_with(|| left_load.last_selected.cmp(&right_load.last_selected))
            })
            .map(|(index, _)| index)?;
        let chosen = &self.ordered[index];
        let counters = &self.state.counters;
        use std::sync::atomic::Ordering::Relaxed;
        if latency && explore {
            counters.probe.fetch_add(1, Relaxed);
        } else if latency
            && candidates
                .filter_map(latency_of)
                .any(|ms| ms < latency_of(chosen).unwrap_or(f64::INFINITY))
        {
            // 在途惩罚使本轮避开未加权的最低延迟目标。
            counters.switched.fetch_add(1, Relaxed);
        }
        let reason = if preferred == Some(chosen.key.as_str()) {
            counters.hit.fetch_add(1, Relaxed);
            "affiliated_hit"
        } else if preferred.is_some() {
            counters.migrate.fetch_add(1, Relaxed);
            "affiliated_migrate"
        } else if !chosen.amber
            && self
                .ordered
                .iter()
                .any(|c| c.amber && c.target.priority >= chosen.target.priority)
        {
            counters.spill.fetch_add(1, Relaxed);
            "fresh_overflow"
        } else if latency && explore {
            "latency_explore"
        } else if latency {
            "latency_preference"
        } else {
            "traffic"
        };
        tracing::trace!(reason, "route scheduler choice");
        let RouteCandidate {
            target,
            key,
            worker_state,
            ..
        } = self.ordered.remove(index);
        let mut probe = false;
        let mut exception = false;
        if let Some(runtime) = inner.targets.get(&key)
            && runtime.cooldown_until > 0
        {
            if runtime.cooldown_until > now_ms {
                // 各 policy 可能共享同一 RootRequest，领取前仍须原子确认一次性名额。
                if !cooldown.claim(&key) {
                    drop(inner);
                    return self.next_healthy();
                }
                exception = true;
            } else {
                let epoch = inner.next_epoch();
                let runtime = inner.targets.get_mut(&key).expect("target entry");
                runtime.epoch = epoch;
                runtime.probe_epoch = Some(epoch);
                probe = true;
            }
        }
        inner.selection_sequence = inner.selection_sequence.saturating_add(1);
        let sequence = inner.selection_sequence;
        let res_id = worker_state.as_ref().map(|_| inner.next_reservation_id());
        let runtime = inner.targets.entry(key.clone()).or_default();
        runtime.load.attempts = runtime.load.attempts.saturating_add(1);
        runtime.load.input_tokens = runtime
            .load
            .input_tokens
            .saturating_add(self.context.estimated_uncached_input_tokens);
        runtime.load.last_selected = sequence;
        if let (Some(ws), Some(res_id)) = (worker_state, res_id) {
            runtime
                .worker_reservations
                .push_back((res_id, ws.capacity_version));
            self.context.worker_reservation.set(key.clone(), res_id);
        }
        self.current_epoch = runtime.epoch;
        self.current_probe = probe;
        self.current_exception = exception;
        cooldown.selected(&key);
        self.current_target_key = Some(key);
        Some(target)
    }

    /// Rechecks the selected attempt after asynchronous preparation/backoff.
    /// Another request may have cooled the target since it was selected.
    pub fn retry_current(&mut self) -> bool {
        let Some(key) = self.current_target_key.as_deref() else {
            return false;
        };
        let allowed = {
            let inner = self.state.inner.lock();
            match inner.targets.get(key) {
                None => self.current_epoch == 0 && !self.current_probe,
                Some(runtime) => {
                    runtime.retry_after_until <= self.context.now_ms.max(self.state.now_ms())
                        && runtime.epoch == self.current_epoch
                        && (runtime.cooldown_until == 0
                            || self.current_exception
                            || (self.current_probe
                                && runtime.probe_epoch == Some(self.current_epoch)))
                }
            }
        };
        let allowed = if !allowed && !self.current_exception {
            let inner = self.state.inner.lock();
            if let Some(runtime) = inner.targets.get(key)
                && runtime.cooldown_until > self.context.now_ms.max(self.state.now_ms())
                && runtime.retry_after_until <= self.context.now_ms.max(self.state.now_ms())
                && self.context.cooldown.claim(key)
            {
                self.current_epoch = runtime.epoch;
                self.current_exception = true;
                true
            } else {
                false
            }
        } else {
            allowed
        };
        if !allowed {
            self.skip_current();
        }
        allowed
    }

    pub fn skip_current(&mut self) {
        if let Some(key) = self.current_target_key.take() {
            self.release_current(&key);
        }
        self.current_probe = false;
        self.current_exception = false;
    }

    pub fn accept_current(&mut self) {
        self.current_target_key = None;
        self.current_probe = false;
        self.current_exception = false;
    }

    /// Epoch of the target generation currently selected by this policy.
    /// Callers pass it to `RoutePolicyState::record_success` and
    /// `AttemptLease` so stale in-flight attempts cannot rewrite
    /// newer state.
    pub fn current_epoch(&self) -> u64 {
        self.current_epoch
    }

    /// 半开探测与本请求的冷却例外都只允许一次实际尝试，禁用 transport 内部恢复。
    pub fn current_is_probe(&self) -> bool {
        self.current_probe || self.current_exception
    }

    pub fn finish_failure(
        &mut self,
        target: &SelectedTarget,
        failure: AttemptFailureSignal,
    ) -> FailureAction {
        self.record_failure_at(target, failure, self.state.now_ms(), rand::random())
    }

    fn record_failure_at(
        &mut self,
        target: &SelectedTarget,
        failure: AttemptFailureSignal,
        now_ms: u64,
        jitter_sample: f64,
    ) -> FailureAction {
        let AttemptFailureSignal {
            kind,
            client_output_committed,
            retry_after,
        } = failure;
        if matches!(
            kind,
            AiErrorKind::ContextLengthExceeded | AiErrorKind::ContentFiltered
        ) {
            self.skip_current();
            return FailureAction::Stop;
        }
        let retry_after = retry_after_policy(target, retry_after);
        let retry_after_wait = match retry_after {
            Some(RetryAfterPolicy::Wait(delay)) => Some(delay),
            _ => None,
        };
        let key = selected_target_key(target);
        // Never trust a stale signal timestamp over the evidence clock or the
        // state's own clock — the floor keeps cooldown writes monotonic.
        let now_ms = now_ms.max(self.context.now_ms).max(self.state.now_ms());
        let failures = self.state.inner.lock().record_failure(
            &key,
            self.current_epoch,
            target.target_retry_budget,
            target.target_cooldown_ms,
            now_ms,
            retry_after,
        );
        // 调用方只传入上游失败；除已提交输出和请求级错误外，任何上游错误都换 Target。
        if client_output_committed {
            self.skip_current();
            return FailureAction::Stop;
        }
        if !self.current_probe
            && !self.current_exception
            && !matches!(retry_after, Some(RetryAfterPolicy::Cooldown(_)))
            && (transient_failure(&kind)
                || kind == AiErrorKind::QuotaExceeded && retry_after_wait.is_some())
            && let Some(failures) = failures
            && failures <= target.target_retry_budget.max(0) as u32
            && (retry_after_wait.is_some() || self.retry_current())
        {
            let base_ms = 3_000_u64
                .saturating_mul(1_u64 << (failures - 1).min(5))
                .min(60_000);
            let delay = retry_after_wait.unwrap_or_else(|| jitter(base_ms, jitter_sample));
            return FailureAction::RetrySame { delay };
        }
        self.skip_current();
        FailureAction::TryNextTarget
    }

    /// 4-category Worker execution error classification per ADR-0070:
    /// - `CapacityOrState`: fast failover without consuming retry budget or triggering cooldown;
    /// - `ExecutionFailure`: enters standard retry-budget + cooldown + half-open probe;
    /// - `CallerInvalidInput`: deterministic 4xx client error, no retry or cooldown;
    /// - `AuthorizationOrCancelled`: stop immediately, never count toward hardware cooldown.
    pub fn record_worker_failure(
        &mut self,
        target: &SelectedTarget,
        error: &TaskError,
        client_output_committed: bool,
    ) -> FailureAction {
        match error.effective_category() {
            TaskErrorCategory::CapacityOrState => {
                self.skip_current();
                FailureAction::TryNextTarget
            }
            TaskErrorCategory::CallerInvalidInput | TaskErrorCategory::AuthorizationOrCancelled => {
                self.skip_current();
                FailureAction::Stop
            }
            TaskErrorCategory::ExecutionFailure => self.finish_failure(
                target,
                AttemptFailureSignal {
                    kind: AiErrorKind::ServerError,
                    client_output_committed,
                    retry_after: error.retry_after_ms.map(Duration::from_millis),
                },
            ),
        }
    }

    /// Releases the input reservation and returns a held probe slot to
    /// `HalfOpen`, so cancellation or a semantic `Stop` never leaves the
    /// target stuck in `Probing` nor marks it `Available`.
    fn release_current(&self, key: &str) {
        self.state
            .release(&self.context, key, self.current_epoch, self.current_probe);
    }
}

impl Drop for RouteAttemptPolicy {
    fn drop(&mut self) {
        if let Some(key) = self.current_target_key.take() {
            self.release_current(&key);
        }
    }
}

#[derive(Clone, Copy)]
struct TrafficWeights {
    cache_read: f64,
    output: f64,
    cache_write: f64,
}

fn traffic_weights(
    group: &[&TargetConfig],
    snapshots: &HashMap<&str, &TargetSchedulingSnapshot>,
) -> TrafficWeights {
    let priced = group
        .iter()
        .filter_map(|target| {
            snapshots
                .get(persisted_target_key(target).as_str())
                .copied()
        })
        .filter(|snapshot| {
            snapshot.cost_input.is_some_and(|value| value > 0.0) && snapshot.cost_output.is_some()
        })
        .collect::<Vec<_>>();
    if priced.is_empty() {
        return TrafficWeights {
            cache_read: 0.1,
            output: 5.0,
            cache_write: 6.0,
        };
    }
    TrafficWeights {
        cache_read: average_price_ratio(&priced, |snapshot| snapshot.cost_cache_read)
            .unwrap_or(0.1),
        output: average_price_ratio(&priced, |snapshot| snapshot.cost_output).unwrap_or(5.0),
        cache_write: average_price_ratio(&priced, |snapshot| snapshot.cost_cache_write)
            .unwrap_or(6.0),
    }
}

fn average_price_ratio(
    priced: &[&TargetSchedulingSnapshot],
    select: impl Fn(&TargetSchedulingSnapshot) -> Option<f64>,
) -> Option<f64> {
    let mut sum = 0.0;
    let mut count = 0_u64;
    for snapshot in priced {
        if let (Some(input), Some(value)) = (snapshot.cost_input, select(snapshot)) {
            sum += value / input;
            count += 1;
        }
    }
    (count > 0).then_some(sum / count as f64)
}

fn traffic_score(
    purpose: RoutePurpose,
    snapshot: Option<&TargetSchedulingSnapshot>,
    weights: TrafficWeights,
) -> f64 {
    match purpose {
        RoutePurpose::Inference => {
            let (uncached_input, output, cache_read, cache_write) = snapshot
                .map(|snapshot| {
                    (
                        // 缓存读取完全未知时不给缓存折扣，但不改写确认用量的未知语义。
                        snapshot
                            .uncached_input_tokens_1h
                            .or(snapshot.input_tokens_1h)
                            .unwrap_or_default(),
                        snapshot.output_tokens_1h.unwrap_or_default(),
                        snapshot.cache_read_tokens_1h.unwrap_or_default(),
                        snapshot.cache_write_tokens_1h.unwrap_or_default(),
                    )
                })
                .unwrap_or_default();
            weights.cache_read * cache_read.max(0) as f64
                + uncached_input.max(0) as f64
                + weights.output * output.max(0) as f64
                + weights.cache_write * cache_write.max(0) as f64
        }
        RoutePurpose::AudioSpeech | RoutePurpose::AudioTranscription => {
            let successes = snapshot.map_or(0.0, |s| s.successes_1h.max(0) as f64);
            let audio_secs = snapshot
                .and_then(|s| s.successful_audio_duration_ms_1h)
                .map_or(0.0, |ms| ms.max(0) as f64 / 10_000.0);
            successes + audio_secs
        }
        RoutePurpose::ImageGeneration
        | RoutePurpose::Embedding
        | RoutePurpose::Rerank
        | RoutePurpose::WebSearch => snapshot.map_or(0.0, |s| s.successes_1h.max(0) as f64),
    }
}

#[derive(Debug, Clone, Copy)]
struct PeakEwma {
    ms: f64,
    at: Instant,
}
impl PeakEwma {
    fn sample(prev: Option<Self>, sample: f64, at: Instant) -> Self {
        let ms = prev.map_or(sample, |old| {
            let decay = (-at.saturating_duration_since(old.at).as_secs_f64() / 10.0).exp();
            sample + (old.ms - sample).max(0.0) * decay
        });
        Self { ms, at }
    }
}

fn rendezvous(anchor: &[u8; 32], key: &str, weight: f64) -> f64 {
    use sha2::{Digest, Sha256};
    let digest = Sha256::new()
        .chain_update(anchor)
        .chain_update(key.as_bytes())
        .finalize();
    let u = u64::from_be_bytes(digest[..8].try_into().expect("digest prefix"));
    -(((u >> 11) as f64 + 0.5) / ((1u64 << 53) as f64)).ln() / weight
}

fn latency_score(purpose: RoutePurpose, snapshot: &TargetSchedulingSnapshot) -> Option<f64> {
    if snapshot.successes_1h < 20 || snapshot.attempts_1h == 0 {
        return None;
    }
    let (total, n) = if matches!(purpose, RoutePurpose::Inference | RoutePurpose::AudioSpeech)
        && snapshot.successful_first_token_ms_1h.is_some()
    {
        (
            snapshot.successful_first_token_ms_1h?,
            snapshot.first_token_samples,
        )
    } else {
        (
            snapshot.successful_upstream_ms_1h?,
            snapshot.duration_samples,
        )
    };
    let n = n.unwrap_or(snapshot.successes_1h);
    (total > 0 && n > 0).then_some(total as f64 / n as f64)
}

fn transient_failure(kind: &AiErrorKind) -> bool {
    matches!(
        kind,
        AiErrorKind::Timeout
            | AiErrorKind::ServerError
            | AiErrorKind::ServiceUnavailable
            | AiErrorKind::RateLimitError
            | AiErrorKind::ModelNotAvailable
            | AiErrorKind::StreamMidError
            | AiErrorKind::UnexpectedEof
    )
}

fn jitter(base_ms: u64, sample: f64) -> Duration {
    Duration::from_secs_f64((base_ms as f64 / 1_000.0) * (1.0 + 0.05 * sample.clamp(0.0, 1.0)))
        .min(Duration::from_secs(60))
}

fn retry_after_policy(
    target: &SelectedTarget,
    retry_after: Option<Duration>,
) -> Option<RetryAfterPolicy> {
    retry_after.map(|delay| {
        if retry_after_exceeds_first_token(target, delay) {
            RetryAfterPolicy::Cooldown(delay.min(Duration::from_millis(
                target.target_cooldown_ms.max(0) as u64,
            )))
        } else {
            RetryAfterPolicy::Wait(delay)
        }
    })
}

/// 比较配置的基准值，不使用本次尝试的随机抖动或剩余请求时间。0 表示关闭此阈值。
pub(crate) fn retry_after_exceeds_first_token(target: &SelectedTarget, delay: Duration) -> bool {
    target.first_token_timeout_ms > 0
        && delay > Duration::from_millis(target.first_token_timeout_ms as u64)
}

/// 缓存可保留已到期的证据；资格在到期毫秒即恢复，不等待缓存失效或半开探测。
pub fn model_allowance_is_suspended(
    suspensions: &HashMap<String, HashMap<String, i64>>,
    provider_id: &str,
    model_id: &str,
    now_unix_ms: i64,
) -> bool {
    suspensions
        .get(provider_id)
        .and_then(|models| models.get(model_id))
        .is_some_and(|until| *until > now_unix_ms)
}

fn release_reservation(
    targets: &mut HashMap<String, TargetRuntime>,
    key: &str,
    amount: u64,
    worker_reservation: &WorkerReservationSlot,
) -> bool {
    let res_id = worker_reservation.take_if_matches(key);
    let Some(runtime) = targets.get_mut(key) else {
        return false;
    };
    runtime.load.attempts = runtime.load.attempts.saturating_sub(1);
    runtime.load.input_tokens = runtime.load.input_tokens.saturating_sub(amount);
    if let Some(res_id) = res_id
        && let Some(pos) = runtime
            .worker_reservations
            .iter()
            .position(|&(id, _)| id == res_id)
    {
        runtime.worker_reservations.remove(pos);
        return true;
    }
    false
}

pub fn conversation_identity(request: &AiRequest) -> Option<ConversationIdentity> {
    super::continuation::parent_id_from_request(request)
        .map(ConversationIdentity::GenerationParent)
        .or_else(|| {
            request
                .parameters
                .cache
                .key
                .as_ref()
                .map(|value| ConversationIdentity::PromptCacheKey(value.clone()))
        })
}

pub fn target_key(provider_id: &str, model: &str) -> String {
    format!("{provider_id}:{model}")
}

pub(crate) fn worker_target_key(worker_id: &str, engine_id: &str, model_id: &str) -> String {
    format!(
        "worker://{}/{worker_id}/{}/{engine_id}/{model_id}",
        worker_id.chars().count(),
        engine_id.chars().count()
    )
}

pub(crate) fn destination_target_key(destination: &TargetDestination) -> String {
    match destination {
        TargetDestination::Model {
            provider_id,
            model_id,
        } => target_key(provider_id.as_str(), model_id.as_str()),
        TargetDestination::WorkerEngine {
            worker_id,
            engine_id,
            model_id,
        } => worker_target_key(worker_id.as_str(), engine_id.as_str(), model_id.as_str()),
    }
}

pub fn selected_target_key(target: &SelectedTarget) -> String {
    destination_target_key(&target.destination)
}

pub fn persisted_target_key(target: &TargetConfig) -> String {
    destination_target_key(&target.destination)
}

fn to_selected(
    target: &TargetConfig,
    pricing: Option<Arc<crate::provider_models::ModelCost>>,
) -> SelectedTarget {
    SelectedTarget {
        destination: target.destination.clone(),
        priority: target.priority,
        first_token_timeout_ms: target.first_token_timeout_ms,
        target_retry_budget: target.target_retry_budget,
        target_cooldown_ms: target.target_cooldown_ms,
        max_queue_wait_ms: target.max_queue_wait_ms,
        thinking_level_map: target.thinking_level_map.clone(),
        pricing,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::db::models::{
        DEFAULT_FIRST_TOKEN_TIMEOUT_MS, DEFAULT_TARGET_COOLDOWN_MS, DEFAULT_TARGET_RETRY_BUDGET,
    };

    fn target(provider_id: &str, priority: i32) -> TargetConfig {
        TargetConfig {
            purpose_mismatch: false,
            route_purposes: Vec::new(),
            id: format!("target-{provider_id}").into(),
            model_id: "route".into(),
            destination: crate::db::identity::TargetDestination::Model {
                provider_id: provider_id.into(),
                model_id: "model".into(),
            },
            enabled: true,
            priority,
            first_token_timeout_ms: DEFAULT_FIRST_TOKEN_TIMEOUT_MS,
            target_retry_budget: DEFAULT_TARGET_RETRY_BUDGET,
            target_cooldown_ms: DEFAULT_TARGET_COOLDOWN_MS,
            max_queue_wait_ms: None,
            created_at: String::new(),
            config_mode: crate::db::models::TargetConfigMode::Shared,
            thinking_level_map: Vec::new(),
            model_name: None,
        }
    }

    #[test]
    fn target_keys_preserve_provider_and_model_identity() {
        assert_eq!(target_key("provider", "model"), "provider:model");
        assert_ne!(
            target_key("provider", "model"),
            target_key("provider", "other-model")
        );
        assert_ne!(
            target_key("provider", "model"),
            target_key("other-provider", "model")
        );
    }

    fn context(now_ms: u64) -> RouteAttemptContext {
        RouteAttemptContext {
            cooldown: CooldownAttempts::default(),
            principal: "principal".into(),
            route_id: "route".into(),
            purpose: RoutePurpose::Inference,
            conversation: None,
            conversation_affinity_target: None,
            conversation_affinity_from_continuation: false,
            cache_affinity_target: None,
            cache_affinity_match: None,
            estimated_uncached_input_tokens: 0,
            now_ms,
            worker_reservation: WorkerReservationSlot::default(),
        }
    }

    fn next_provider(policy: &mut RouteAttemptPolicy) -> Option<String> {
        policy
            .next_healthy()
            .and_then(|target| target.destination.into_parts())
            .map(|(provider, _)| provider.into())
    }

    #[tokio::test(start_paused = true)]
    async fn mixed_capacity_overflows_to_green_but_preserves_affinity() {
        let rpm = crate::rpm::RouteScheduler::default();
        rpm.apply_provider_limit("small", Some(20));
        rpm.apply_provider_limit("large", Some(1000));
        let targets = [target("small", 10), target("large", 0)];
        let make = |ctx| {
            let mut p = RouteAttemptPolicy::new(
                "traffic_equalization",
                &targets,
                ctx,
                &Default::default(),
                Default::default(),
            );
            p.prepare_capacity(&rpm, Instant::now(), None, None);
            p
        };
        assert_eq!(
            next_provider(&mut make(context(0))).as_deref(),
            Some("small")
        );
        rpm.try_record_worker_send_if_limited(&targets[0].destination)
            .unwrap();
        assert_eq!(
            next_provider(&mut make(context(0))).as_deref(),
            Some("large")
        );
        let mut ctx = context(0);
        ctx.cache_affinity_target = Some("small:model".into());
        let mut hot = make(ctx);
        assert_eq!(next_provider(&mut hot).as_deref(), Some("small"));
        assert!(!hot.worth_waiting(Duration::from_secs(3), Duration::from_secs(5)));
        assert!(hot.worth_waiting(Duration::from_millis(60), Duration::from_secs(5)));
        rpm.try_record_worker_send_if_limited(&targets[0].destination)
            .unwrap();
        assert_eq!(
            rpm.is_target_rpm_blocked(&to_selected(&targets[0], None), Instant::now()),
            Some(Instant::now() + Duration::from_secs(3))
        );
    }

    #[test]
    fn affinity_wait_compares_extra_delay_and_absolute_budget() {
        let now = Instant::now();
        let targets = [target("small", 0), target("large", 0)];
        let mut ctx = context(0);
        ctx.cache_affinity_target = Some("small:model".into());
        let mut policy = RouteAttemptPolicy::new(
            "traffic_equalization",
            &targets,
            ctx,
            &Default::default(),
            Default::default(),
        );
        let mut dispatch = policy.inspect_worker_dispatch(
            |t| {
                Some(
                    now + Duration::from_millis(if selected_target_key(t) == "small:model" {
                        3000
                    } else {
                        60
                    }),
                )
            },
            true,
            &targets,
            &HashSet::new(),
            0,
        );
        let budget = Duration::from_secs(5);
        assert_eq!(dispatch.idle_count, 0);
        assert_eq!(
            dispatch.earliest_rpm_at,
            Some(now + Duration::from_millis(60))
        );
        assert_eq!(policy.preferred_wait(&dispatch, now, budget), None);
        dispatch.earliest_rpm_at = Some(now + Duration::from_millis(2900));
        assert_eq!(
            policy.preferred_wait(&dispatch, now, budget),
            Some(now + Duration::from_secs(3))
        );
        assert_eq!(
            policy.preferred_wait(&dispatch, now, Duration::from_secs(2)),
            None
        );
        policy.preferred_source = Some("last_selected");
        assert_eq!(policy.preferred_wait(&dispatch, now, budget), None);
    }

    #[test]
    fn mixed_lane_is_order_independent_and_finite_lane_charges_inflight() {
        let state = RoutePolicyState::default();
        let make = |names: &[&str]| {
            let targets = names.iter().map(|id| target(id, 0)).collect::<Vec<_>>();
            let mut p = RouteAttemptPolicy::new(
                "traffic_equalization",
                &targets,
                context(0),
                &Default::default(),
                state.clone(),
            );
            for item in &mut p.ordered {
                (item.hrw, item.traffic) = match item.key.as_str() {
                    "a:model" => (Some(1.0), 3.0),
                    "b:model" => (Some(1.5), 1.0),
                    _ => (None, 2.0),
                };
            }
            p
        };
        for order in [
            ["a", "b", "c"],
            ["b", "c", "a"],
            ["c", "a", "b"],
            ["a", "c", "b"],
            ["b", "a", "c"],
            ["c", "b", "a"],
        ] {
            assert_eq!(next_provider(&mut make(&order)).as_deref(), Some("b"));
        }
        let mut first = make(&["a", "b"]);
        let mut second = make(&["a", "b"]);
        assert_eq!(next_provider(&mut first).as_deref(), Some("a"));
        assert_eq!(next_provider(&mut second).as_deref(), Some("b"));
    }

    #[test]
    fn overflow_uses_latency_of_green_lane() {
        let targets = [target("small", 10), target("slow", 0), target("fast", 0)];
        let mut p = RouteAttemptPolicy::new(
            "latency_preference",
            &targets,
            context(0),
            &Default::default(),
            Default::default(),
        );
        for item in &mut p.ordered {
            item.amber = item.key == "small:model";
            item.latency = Some(if item.key == "fast:model" {
                10.0
            } else {
                100.0
            });
            item.traffic = if item.key == "fast:model" { 50.0 } else { 0.0 };
        }
        assert_eq!(next_provider(&mut p).as_deref(), Some("fast"));
    }

    #[test]
    fn hrw_tracks_mixed_capacity_and_peak_ewma_decays() {
        let small = (0u64..10000)
            .filter(|i| {
                let mut seed = [0; 32];
                seed[..8].copy_from_slice(&i.to_be_bytes());
                rendezvous(&seed, "small", 20.0) < rendezvous(&seed, "large", 1000.0)
            })
            .count();
        assert!((140..260).contains(&small), "{small}");
        let now = Instant::now();
        let normal = PeakEwma::sample(None, 100., now);
        let peak = PeakEwma::sample(Some(normal), 2000., now);
        assert_eq!(peak.ms, 2000.);
        assert!(PeakEwma::sample(Some(peak), 100., now + Duration::from_secs(60)).ms < 110.);
    }

    #[test]
    fn latency_spreads_concurrency_and_explores_after_slow_peak() {
        let state = RoutePolicyState::default();
        let targets = [target("a", 0), target("b", 0)];
        let make = || {
            RouteAttemptPolicy::new(
                "latency_preference",
                &targets,
                context(0),
                &Default::default(),
                state.clone(),
            )
        };
        {
            let mut policy = make();
            assert_eq!(next_provider(&mut policy).as_deref(), Some("a"));
            assert_eq!(next_provider(&mut policy).as_deref(), Some("b"));
        }
        state.record_first_token("a:model", 0, 100);
        state.record_first_token("b:model", 0, 150);
        let mut first = make();
        assert_eq!(next_provider(&mut first).as_deref(), Some("a"));
        assert_eq!(next_provider(&mut make()).as_deref(), Some("b"));
        drop(first);
        state.record_first_token("a:model", 0, 2000);
        assert_eq!(next_provider(&mut make()).as_deref(), Some("b"));
        assert!((0..64).any(|_| next_provider(&mut make()).as_deref() == Some("a")));
    }

    #[test]
    fn route_scheduling_prepared_uncached_requests_spread_despite_history() {
        let state = RoutePolicyState::default();
        let targets = vec![target("a", 0), target("b", 0), target("c", 0)];
        let snapshot = RouteSchedulingSnapshot {
            targets: vec![
                TargetSchedulingSnapshot {
                    target_key: "b:model".into(),
                    input_tokens_1h: Some(1_000_000),
                    ..Default::default()
                },
                TargetSchedulingSnapshot {
                    target_key: "c:model".into(),
                    input_tokens_1h: Some(1_000_000),
                    ..Default::default()
                },
            ],
            ..Default::default()
        };
        let mut policies = (0..12)
            .map(|_| {
                RouteAttemptPolicy::new(
                    "traffic_equalization",
                    &targets,
                    context(0),
                    &snapshot,
                    state.clone(),
                )
            })
            .collect::<Vec<_>>();
        let mut allocations = BTreeMap::new();
        for policy in &mut policies {
            *allocations
                .entry(next_provider(policy).unwrap())
                .or_insert(0) += 1;
        }
        assert_eq!(
            allocations,
            BTreeMap::from([("a".into(), 4), ("b".into(), 4), ("c".into(), 4)])
        );
    }

    #[test]
    fn cache_affinity_precedes_priority_and_concurrent_hourly_load() {
        for cached_priority in [0, 1] {
            let targets = vec![target("fresh", 1), target("cached", cached_priority)];
            let snapshot = RouteSchedulingSnapshot {
                targets: vec![TargetSchedulingSnapshot {
                    target_key: "cached:model".into(),
                    input_tokens_1h: Some(100),
                    ..Default::default()
                }],
                ..Default::default()
            };
            let mut request = context(0);
            request.cache_affinity_target = Some("cached:model".into());
            let state = RoutePolicyState::default();
            let mut policies = (0..12)
                .map(|_| {
                    RouteAttemptPolicy::new(
                        "traffic_equalization",
                        &targets,
                        request.clone(),
                        &snapshot,
                        state.clone(),
                    )
                })
                .collect::<Vec<_>>();
            for policy in &mut policies {
                assert_eq!(next_provider(policy).as_deref(), Some("cached"));
            }
        }
    }

    #[tokio::test]
    async fn idle_ties_rotate_after_success_and_cancellation_without_leaking_reservations() {
        let state = RoutePolicyState::default();
        let targets = vec![target("a", 0), target("b", 0)];
        let mut selected = Vec::new();
        for completed in [true, false, true, false] {
            let request = context(0);
            let mut policy = RouteAttemptPolicy::new(
                "traffic_equalization",
                &targets,
                request.clone(),
                &RouteSchedulingSnapshot::default(),
                state.clone(),
            );
            let target = policy.next_healthy().unwrap();
            selected.push(target.provider_id().unwrap().to_string());
            if completed {
                let epoch = policy.current_epoch();
                policy.accept_current();
                state
                    .finish_success(&request, &selected_target_key(&target), epoch)
                    .await;
            }
        }
        assert_eq!(selected, ["a", "b", "a", "b"]);
    }

    #[test]
    fn simultaneous_policies_reserve_targets_atomically() {
        let state = RoutePolicyState::default();
        let targets = vec![target("a", 0), target("b", 0), target("c", 0)];
        let barrier = std::sync::Barrier::new(12);
        let policies = std::thread::scope(|scope| {
            let workers = (0..12)
                .map(|_| {
                    let state = state.clone();
                    let targets = &targets;
                    let barrier = &barrier;
                    scope.spawn(move || {
                        let mut policy = RouteAttemptPolicy::new(
                            "traffic_equalization",
                            targets,
                            context(0),
                            &RouteSchedulingSnapshot::default(),
                            state,
                        );
                        barrier.wait();
                        let selected = next_provider(&mut policy).unwrap();
                        (policy, selected)
                    })
                })
                .collect::<Vec<_>>();
            workers
                .into_iter()
                .map(|worker| worker.join().unwrap())
                .collect::<Vec<_>>()
        });
        let mut allocations = BTreeMap::new();
        for (_, selected) in &policies {
            *allocations.entry(selected.as_str()).or_insert(0) += 1;
        }
        assert_eq!(allocations, BTreeMap::from([("a", 4), ("b", 4), ("c", 4)]));
    }

    #[test]
    fn higher_priority_groups_are_exhausted_before_lower_groups() {
        let state = RoutePolicyState::default();
        let targets = vec![
            target("low", 0),
            target("high-a", 100_000),
            target("high-b", 100_000),
        ];
        let mut policy = RouteAttemptPolicy::new(
            "traffic_equalization",
            &targets,
            context(0),
            &RouteSchedulingSnapshot::default(),
            state,
        );

        assert_eq!(next_provider(&mut policy).as_deref(), Some("high-a"));
        assert_eq!(next_provider(&mut policy).as_deref(), Some("high-b"));
        assert_eq!(next_provider(&mut policy).as_deref(), Some("low"));
    }

    #[test]
    fn disabled_targets_never_enter_attempt_or_affinity_order() {
        let state = RoutePolicyState::default();
        let mut disabled = target("disabled", i32::MAX);
        disabled.enabled = false;
        let targets = vec![target("enabled", -1), disabled];
        let mut attempt_context = context(0);
        attempt_context.conversation_affinity_target = Some("disabled:model".into());
        attempt_context.cache_affinity_target = Some("disabled:model".into());
        let mut policy = RouteAttemptPolicy::new(
            "traffic_equalization",
            &targets,
            attempt_context,
            &RouteSchedulingSnapshot::default(),
            state,
        );

        assert_eq!(next_provider(&mut policy).as_deref(), Some("enabled"));
        assert_eq!(next_provider(&mut policy), None);
    }

    // ADR-0073：凭据失效 Provider 的 Target 在资格装配时被排除，
    // 与 enabled=false 同一层，不受优先级影响。
    #[test]
    fn credential_invalid_provider_targets_never_enter_attempt_order() {
        let state = RoutePolicyState::default();
        let targets = vec![target("dead", i32::MAX), target("alive", -1)];
        let snapshot = RouteSchedulingSnapshot {
            targets: Vec::new(),
            credential_invalid_providers: ["dead".to_string()].into_iter().collect(),
            ..Default::default()
        };
        let mut policy = RouteAttemptPolicy::new(
            "traffic_equalization",
            &targets,
            context(0),
            &snapshot,
            state,
        );

        assert_eq!(next_provider(&mut policy).as_deref(), Some("alive"));
        assert_eq!(next_provider(&mut policy), None);
    }

    #[test]
    fn fingerprint_routing_hold_excludes_alias_without_cooldown() {
        use crate::gateway::{ModelRoutingHoldInfo, ModelRoutingHoldKind};
        let snapshot = RouteSchedulingSnapshot {
            provider_model_aliases: HashMap::from([(
                target_key("provider", "model"),
                "actual".into(),
            )]),
            model_routing_holds: Arc::new(HashMap::from([(
                ("provider".into(), "actual".into()),
                ModelRoutingHoldInfo {
                    kind: ModelRoutingHoldKind::Permanent,
                    reason: "hold".into(),
                    retry_at_unix_ms: None,
                },
            )])),
            ..Default::default()
        };
        let mut policy = RouteAttemptPolicy::new(
            "traffic_equalization",
            &[target("provider", 0)],
            context(0),
            &snapshot,
            RoutePolicyState::default(),
        );
        assert!(next_provider(&mut policy).is_none());
        assert!(!policy.current_is_probe());
    }

    #[test]
    fn expired_model_allowance_reenters_selection_without_probe() {
        let until = chrono::Utc::now().timestamp_millis();
        let snapshot = RouteSchedulingSnapshot {
            model_allowance_suspensions: Arc::new(HashMap::from([(
                "provider".into(),
                HashMap::from([("model".into(), until)]),
            )])),
            ..Default::default()
        };
        assert!(model_allowance_is_suspended(
            &snapshot.model_allowance_suspensions,
            "provider",
            "model",
            until - 1
        ));
        let mut policy = RouteAttemptPolicy::new(
            "traffic_equalization",
            &[target("provider", 0)],
            context(0),
            &snapshot,
            RoutePolicyState::default(),
        );
        assert_eq!(next_provider(&mut policy).as_deref(), Some("provider"));
        assert!(!policy.current_is_probe());
    }

    #[test]
    fn signed_priority_groups_remain_descending() {
        let state = RoutePolicyState::default();
        let targets = vec![
            target("minimum", i32::MIN),
            target("negative", -1),
            target("maximum", i32::MAX),
        ];
        let mut policy = RouteAttemptPolicy::new(
            "traffic_equalization",
            &targets,
            context(0),
            &RouteSchedulingSnapshot::default(),
            state,
        );

        assert_eq!(
            [
                next_provider(&mut policy),
                next_provider(&mut policy),
                next_provider(&mut policy),
            ],
            [
                Some("maximum".into()),
                Some("negative".into()),
                Some("minimum".into()),
            ]
        );
    }

    #[tokio::test]
    async fn conversation_affinity_precedes_priority_and_suppresses_cache_affinity() {
        let state = RoutePolicyState::default();
        let targets = vec![
            target("primary", 10),
            target("conversation", 0),
            target("cache", 0),
        ];
        let identity = ConversationIdentity::PromptCacheKey("chat-a".into());
        let mut first_context = context(0);
        first_context.conversation = Some(identity.clone());
        state
            .finish_success(&first_context, "conversation:model", 0)
            .await;

        let mut next_context = context(1);
        next_context.conversation = Some(identity);
        next_context.conversation_affinity_target = Some("primary:model".into());
        next_context.cache_affinity_target = Some("cache:model".into());
        let mut next = RouteAttemptPolicy::new(
            "traffic_equalization",
            &targets,
            next_context,
            &RouteSchedulingSnapshot::default(),
            state,
        );
        assert_eq!(next_provider(&mut next).as_deref(), Some("conversation"));
    }

    #[test]
    fn generation_parent_identity_uses_the_canonical_cross_protocol_marker() {
        let mut request = AiRequest::new("route", Vec::new());
        super::super::continuation::stamp_previous_response_id(&mut request, "parent-a");
        request.parameters.cache.key = Some("cache-key".into());

        assert_eq!(
            conversation_identity(&request),
            Some(ConversationIdentity::GenerationParent("parent-a".into()))
        );
    }

    #[tokio::test]
    async fn conversation_affinity_isolated_by_identity_principal_and_route() {
        let state = RoutePolicyState::default();
        let targets = vec![target("primary", 10), target("affinity", 0)];
        let mut recorded_context = context(0);
        recorded_context.conversation =
            Some(ConversationIdentity::GenerationParent("parent-a".into()));
        state
            .finish_success(&recorded_context, "affinity:model", 0)
            .await;

        for (principal, route_id, identity) in [
            (
                "principal",
                "route",
                ConversationIdentity::GenerationParent("parent-b".into()),
            ),
            (
                "principal",
                "route",
                ConversationIdentity::PromptCacheKey("parent-a".into()),
            ),
            (
                "other-principal",
                "route",
                ConversationIdentity::GenerationParent("parent-a".into()),
            ),
            (
                "principal",
                "other-route",
                ConversationIdentity::GenerationParent("parent-a".into()),
            ),
        ] {
            let mut isolated = context(1);
            isolated.principal = principal.into();
            isolated.route_id = route_id.into();
            isolated.conversation = Some(identity);
            let mut policy = RouteAttemptPolicy::new(
                "traffic_equalization",
                &targets,
                isolated,
                &RouteSchedulingSnapshot::default(),
                state.clone(),
            );
            assert_eq!(next_provider(&mut policy).as_deref(), Some("primary"));
        }
    }

    #[tokio::test(start_paused = true)]
    async fn conversation_affinity_expires_after_thirty_minutes_and_is_bounded_by_runtime_cache() {
        let state = RoutePolicyState::new(RuntimeCache::local(64 * 1024));
        let identity = ConversationIdentity::GenerationParent("parent-ttl".into());
        let mut ctx = context(0);
        ctx.conversation = Some(identity.clone());
        state.finish_success(&ctx, "affinity:model", 0).await;

        assert_eq!(
            state
                .conversation_target(&ctx.principal, &ctx.route_id, &identity)
                .await
                .as_deref(),
            Some("affinity:model")
        );
        tokio::time::advance(crate::router::cache_affinity::AFFINITY_TTL - Duration::from_secs(1))
            .await;
        assert_eq!(
            state
                .conversation_target(&ctx.principal, &ctx.route_id, &identity)
                .await
                .as_deref(),
            Some("affinity:model")
        );
        tokio::time::advance(Duration::from_secs(1)).await;
        assert_eq!(
            state
                .conversation_target(&ctx.principal, &ctx.route_id, &identity)
                .await,
            None
        );

        // 写入大量唯一 GenerationParent 时由 RuntimeCache 有界淘汰，旧条目必然被逐出而非无界增长。
        let first_id = ConversationIdentity::GenerationParent("parent-0".into());
        for i in 0..512usize {
            let mut entry_ctx = context(0);
            entry_ctx.conversation = Some(ConversationIdentity::GenerationParent(format!(
                "parent-{i}"
            )));
            state
                .finish_success(&entry_ctx, &format!("target-{i}:model"), 0)
                .await;
        }
        assert_eq!(
            state
                .conversation_target(&ctx.principal, &ctx.route_id, &first_id)
                .await,
            None
        );
    }

    #[tokio::test]
    async fn separate_route_policy_states_share_conversation_affinity_across_runtime_cache() {
        let shared_cache = RuntimeCache::local(1024 * 1024);
        let writer = RoutePolicyState::new(shared_cache.clone());
        let reader = RoutePolicyState::new(shared_cache);
        let identity = ConversationIdentity::PromptCacheKey("shared-chat".into());
        let mut ctx = context(0);
        ctx.conversation = Some(identity.clone());

        writer.finish_success(&ctx, "affinity:model", 0).await;

        assert_eq!(
            reader
                .conversation_target(&ctx.principal, &ctx.route_id, &identity)
                .await
                .as_deref(),
            Some("affinity:model")
        );
        assert_eq!(
            reader
                .conversation_target("other-principal", &ctx.route_id, &identity)
                .await,
            None
        );
        assert_eq!(
            reader
                .conversation_target(&ctx.principal, "other-route", &identity)
                .await,
            None
        );
    }

    #[test]
    fn traffic_equalization_counts_uncached_input_once_and_in_flight_reservations() {
        let state = RoutePolicyState::default();
        let targets = vec![target("busy", 0), target("idle", 0)];
        let snapshot = RouteSchedulingSnapshot {
            targets: vec![TargetSchedulingSnapshot {
                target_key: "busy:model".into(),
                input_tokens_1h: Some(1_000),
                uncached_input_tokens_1h: Some(100),
                cache_read_tokens_1h: Some(900),
                ..Default::default()
            }],
            ..Default::default()
        };
        let mut first_context = context(0);
        first_context.estimated_uncached_input_tokens = 200;
        let mut first = RouteAttemptPolicy::new(
            "traffic_equalization",
            &targets,
            first_context,
            &snapshot,
            state.clone(),
        );
        assert_eq!(next_provider(&mut first).as_deref(), Some("idle"));

        let mut second = RouteAttemptPolicy::new(
            "traffic_equalization",
            &targets,
            context(0),
            &snapshot,
            state,
        );
        assert_eq!(next_provider(&mut second).as_deref(), Some("busy"));
    }

    #[test]
    fn detached_stream_reservation_is_released_when_completion_is_dropped() {
        let state = RoutePolicyState::default();
        let targets = vec![target("busy", 0), target("idle", 0)];
        let snapshot = RouteSchedulingSnapshot {
            targets: vec![TargetSchedulingSnapshot {
                target_key: "busy:model".into(),
                input_tokens_1h: Some(100),
                ..Default::default()
            }],
            ..Default::default()
        };
        let mut attempt_context = context(0);
        attempt_context.estimated_uncached_input_tokens = 200;
        let mut first = RouteAttemptPolicy::new(
            "traffic_equalization",
            &targets,
            attempt_context.clone(),
            &snapshot,
            state.clone(),
        );
        assert_eq!(next_provider(&mut first).as_deref(), Some("idle"));
        first.accept_current();

        let reservation = state.reservation(attempt_context, "idle:model".into(), 0, false);
        drop(reservation);

        let mut next = RouteAttemptPolicy::new(
            "traffic_equalization",
            &targets,
            context(0),
            &snapshot,
            state,
        );
        assert_eq!(next_provider(&mut next).as_deref(), Some("idle"));
    }

    #[test]
    fn traffic_equalization_averages_available_price_ratios_and_falls_back_per_dimension() {
        let state = RoutePolicyState::default();
        let targets = vec![target("cached", 0), target("output", 0)];
        let snapshot = RouteSchedulingSnapshot {
            targets: vec![
                TargetSchedulingSnapshot {
                    target_key: "cached:model".into(),
                    cache_read_tokens_1h: Some(100),
                    cost_input: Some(2.0),
                    cost_output: Some(10.0),
                    cost_cache_read: None,
                    cost_cache_write: Some(12.0),
                    ..Default::default()
                },
                TargetSchedulingSnapshot {
                    target_key: "output:model".into(),
                    output_tokens_1h: Some(3),
                    cost_input: Some(4.0),
                    cost_output: Some(20.0),
                    cost_cache_read: Some(0.8),
                    cost_cache_write: None,
                    ..Default::default()
                },
            ],
            ..Default::default()
        };
        let mut policy = RouteAttemptPolicy::new(
            "traffic_equalization",
            &targets,
            context(0),
            &snapshot,
            state,
        );
        assert_eq!(next_provider(&mut policy).as_deref(), Some("output"));

        let fallback_snapshot = RouteSchedulingSnapshot {
            targets: vec![
                TargetSchedulingSnapshot {
                    target_key: "cached:model".into(),
                    cache_write_tokens_1h: Some(1),
                    cost_input: Some(2.0),
                    cost_output: Some(10.0),
                    ..Default::default()
                },
                TargetSchedulingSnapshot {
                    target_key: "output:model".into(),
                    output_tokens_1h: Some(1),
                    cost_input: Some(4.0),
                    cost_output: Some(20.0),
                    ..Default::default()
                },
            ],
            ..Default::default()
        };
        let mut fallback = RouteAttemptPolicy::new(
            "traffic_equalization",
            &targets,
            context(0),
            &fallback_snapshot,
            RoutePolicyState::default(),
        );
        assert_eq!(next_provider(&mut fallback).as_deref(), Some("output"));
    }

    #[test]
    fn latency_preference_requires_two_targets_with_twenty_successes() {
        let state = RoutePolicyState::default();
        let targets = vec![target("slow", 0), target("fast", 0)];
        let snapshot = RouteSchedulingSnapshot {
            targets: vec![
                TargetSchedulingSnapshot {
                    target_key: "slow:model".into(),
                    attempts_1h: 20,
                    successes_1h: 20,
                    successful_first_token_ms_1h: Some(20_000),
                    successful_upstream_ms_1h: Some(10_000),
                    ..Default::default()
                },
                TargetSchedulingSnapshot {
                    target_key: "fast:model".into(),
                    attempts_1h: 25,
                    successes_1h: 20,
                    successful_first_token_ms_1h: Some(10_000),
                    successful_upstream_ms_1h: Some(20_000),
                    ..Default::default()
                },
            ],
            ..Default::default()
        };
        let mut policy =
            RouteAttemptPolicy::new("latency_preference", &targets, context(0), &snapshot, state);
        assert_eq!(next_provider(&mut policy).as_deref(), Some("fast"));
    }

    #[test]
    fn latency_preference_falls_back_to_traffic_when_fewer_than_two_targets_have_data() {
        let state = RoutePolicyState::default();
        let targets = vec![target("sampled", 0), target("cold", 0)];
        let snapshot = RouteSchedulingSnapshot {
            targets: vec![
                TargetSchedulingSnapshot {
                    target_key: "sampled:model".into(),
                    input_tokens_1h: Some(100),
                    attempts_1h: 20,
                    successes_1h: 20,
                    successful_first_token_ms_1h: Some(500),
                    successful_upstream_ms_1h: Some(1_000),
                    ..Default::default()
                },
                TargetSchedulingSnapshot {
                    target_key: "cold:model".into(),
                    attempts_1h: 19,
                    successes_1h: 19,
                    successful_first_token_ms_1h: Some(900),
                    successful_upstream_ms_1h: Some(1_000),
                    ..Default::default()
                },
            ],
            ..Default::default()
        };
        let mut policy =
            RouteAttemptPolicy::new("latency_preference", &targets, context(0), &snapshot, state);
        assert_eq!(next_provider(&mut policy).as_deref(), Some("cold"));
    }

    #[test]
    fn transient_failures_retry_same_target_then_cool_it_down() {
        let state = RoutePolicyState::default();
        let mut configured = target("flaky", 0);
        configured.target_retry_budget = 1;
        configured.target_cooldown_ms = 120_000;
        let targets = vec![configured, target("fallback", 0)];
        let mut policy = RouteAttemptPolicy::new(
            "traffic_equalization",
            &targets,
            context(10),
            &RouteSchedulingSnapshot::default(),
            state.clone(),
        );
        let flaky = policy.next_healthy().expect("first Target");
        assert_eq!(flaky.provider_id().unwrap().as_str(), "flaky");
        assert_eq!(
            policy.record_failure_at(
                &flaky,
                AttemptFailureSignal {
                    kind: AiErrorKind::Timeout,
                    client_output_committed: false,
                    retry_after: None,
                },
                10,
                1.0,
            ),
            FailureAction::RetrySame {
                delay: Duration::from_millis(3_150)
            }
        );
        assert_eq!(
            policy.record_failure_at(
                &flaky,
                AttemptFailureSignal {
                    kind: AiErrorKind::Timeout,
                    client_output_committed: false,
                    retry_after: None,
                },
                1_000,
                1.0,
            ),
            FailureAction::TryNextTarget
        );
        assert_eq!(next_provider(&mut policy).as_deref(), Some("fallback"));

        let mut new_request = RouteAttemptPolicy::new(
            "traffic_equalization",
            &targets,
            context(120_999),
            &RouteSchedulingSnapshot::default(),
            state.clone(),
        );
        assert_eq!(next_provider(&mut new_request).as_deref(), Some("fallback"));

        let mut after_cooldown = RouteAttemptPolicy::new(
            "traffic_equalization",
            &targets,
            context(121_001),
            &RouteSchedulingSnapshot::default(),
            state,
        );
        assert_eq!(next_provider(&mut after_cooldown).as_deref(), Some("flaky"));
    }

    #[test]
    fn non_retryable_unknown_skips_same_target_retry_and_preserves_target_within_budget() {
        let state = RoutePolicyState::default();
        let mut primary = target("primary", 10);
        primary.target_retry_budget = 2;
        primary.target_cooldown_ms = 60_000;
        let targets = vec![primary, target("backup", 1)];
        let mut policy = RouteAttemptPolicy::new(
            "priority_failover",
            &targets,
            context(10),
            &RouteSchedulingSnapshot::default(),
            state.clone(),
        );
        let first = policy.next_healthy().expect("primary Target");
        assert_eq!(first.provider_id().unwrap().as_str(), "primary");
        assert_eq!(
            policy.record_failure_at(
                &first,
                AttemptFailureSignal {
                    kind: AiErrorKind::Unknown,
                    client_output_committed: false,
                    retry_after: None,
                },
                10,
                0.5,
            ),
            FailureAction::TryNextTarget
        );
        assert_eq!(next_provider(&mut policy).as_deref(), Some("backup"));

        // 单次失败未超出 retry_budget，不误冷却健康目标。
        let mut next_req = RouteAttemptPolicy::new(
            "priority_failover",
            &targets,
            context(20),
            &RouteSchedulingSnapshot::default(),
            state,
        );
        assert_eq!(next_provider(&mut next_req).as_deref(), Some("primary"));
    }

    #[test]
    fn default_retry_budget_uses_capped_exponential_backoff() {
        let state = RoutePolicyState::default();
        let targets = vec![target("flaky", 0), target("fallback", 0)];
        let mut policy = RouteAttemptPolicy::new(
            "traffic_equalization",
            &targets,
            context(0),
            &RouteSchedulingSnapshot::default(),
            state,
        );
        let flaky = policy.next_healthy().expect("first Target");
        for delay_ms in [3_150, 6_300, 12_600, 25_200, 50_400] {
            assert_eq!(
                policy.record_failure_at(
                    &flaky,
                    AttemptFailureSignal {
                        kind: AiErrorKind::ServerError,
                        client_output_committed: false,
                        retry_after: None,
                    },
                    0,
                    1.0,
                ),
                FailureAction::RetrySame {
                    delay: Duration::from_millis(delay_ms),
                }
            );
        }
        assert_eq!(
            policy.record_failure_at(
                &flaky,
                AttemptFailureSignal {
                    kind: AiErrorKind::ServerError,
                    client_output_committed: false,
                    retry_after: None,
                },
                0,
                1.0,
            ),
            FailureAction::TryNextTarget
        );
    }

    #[test]
    fn retry_backoff_jitter_stays_within_bounds_and_caps_at_sixty_seconds() {
        for (sample, expected_ms) in [
            (-1.0, [3_000, 6_000, 12_000, 24_000, 48_000, 60_000, 60_000]),
            (0.0, [3_000, 6_000, 12_000, 24_000, 48_000, 60_000, 60_000]),
            (0.5, [3_075, 6_150, 12_300, 24_600, 49_200, 60_000, 60_000]),
            (1.0, [3_150, 6_300, 12_600, 25_200, 50_400, 60_000, 60_000]),
            (2.0, [3_150, 6_300, 12_600, 25_200, 50_400, 60_000, 60_000]),
        ] {
            let mut configured = target("flaky", 0);
            configured.target_retry_budget = 7;
            let targets = [configured];
            let state = RoutePolicyState::default();
            let mut policy = policy_at(&state, &targets, 0);
            let flaky = policy.next_healthy().expect("first Target");
            for delay_ms in expected_ms {
                assert_eq!(
                    policy.record_failure_at(&flaky, failure(AiErrorKind::ServerError), 0, sample,),
                    FailureAction::RetrySame {
                        delay: Duration::from_millis(delay_ms),
                    },
                    "jitter sample {sample}",
                );
            }
        }
    }

    #[test]
    fn retry_after_overrides_jitter_and_quota_moves_without_retry() {
        let state = RoutePolicyState::default();
        let targets = vec![target("first", 0), target("second", 0)];
        let mut policy = RouteAttemptPolicy::new(
            "traffic_equalization",
            &targets,
            context(0),
            &RouteSchedulingSnapshot::default(),
            state,
        );
        let first = policy.next_healthy().expect("first Target");
        assert_eq!(
            policy.record_failure_at(
                &first,
                AttemptFailureSignal {
                    kind: AiErrorKind::RateLimitError,
                    client_output_committed: false,
                    retry_after: Some(Duration::from_secs(9)),
                },
                0,
                0.0,
            ),
            FailureAction::RetrySame {
                delay: Duration::from_secs(9)
            }
        );
        assert_eq!(
            policy.record_failure_at(
                &first,
                AttemptFailureSignal {
                    kind: AiErrorKind::QuotaExceeded,
                    client_output_committed: false,
                    retry_after: None,
                },
                0,
                0.0,
            ),
            FailureAction::TryNextTarget
        );
    }

    #[tokio::test(start_paused = true)]
    async fn retry_after_waits_within_first_token_window_and_otherwise_cools() {
        for streamed in [false, true] {
            for (first_token_ms, cooldown_ms, retry_after, wait_ms, cooling, kind) in [
                (
                    60_000,
                    1_000,
                    Duration::from_secs(3),
                    3_000,
                    false,
                    AiErrorKind::RateLimitError,
                ),
                (
                    60_000,
                    1_000,
                    Duration::from_secs(3),
                    3_000,
                    false,
                    AiErrorKind::ServiceUnavailable,
                ),
                (
                    60_000,
                    120_000,
                    Duration::from_secs(60),
                    60_000,
                    false,
                    AiErrorKind::QuotaExceeded,
                ),
                (
                    60_000,
                    120_000,
                    Duration::from_secs(61),
                    61_000,
                    true,
                    AiErrorKind::QuotaExceeded,
                ),
                (
                    60_000,
                    120_000,
                    Duration::from_secs(7095),
                    120_000,
                    true,
                    AiErrorKind::RateLimitError,
                ),
                (
                    60_000,
                    0,
                    Duration::from_secs(7095),
                    0,
                    true,
                    AiErrorKind::RateLimitError,
                ),
                (
                    0,
                    1_000,
                    Duration::from_secs(70),
                    70_000,
                    false,
                    AiErrorKind::RateLimitError,
                ),
                (
                    60_000,
                    120_000,
                    Duration::MAX,
                    120_000,
                    true,
                    AiErrorKind::RateLimitError,
                ),
            ] {
                let state = RoutePolicyState::default();
                let mut configured = target("limited", 0);
                configured.first_token_timeout_ms = first_token_ms;
                configured.target_cooldown_ms = cooldown_ms;
                let targets = [configured];
                let mut policy = policy_at(&state, &targets, 0);
                let limited = policy.next_healthy().expect("initial Target");
                if streamed {
                    state.record_failure_with_retry_after(
                        &limited,
                        policy.current_epoch(),
                        Some(retry_after),
                    );
                } else {
                    assert_eq!(
                        policy.record_failure_at(
                            &limited,
                            AttemptFailureSignal {
                                retry_after: Some(retry_after),
                                ..failure(kind)
                            },
                            0,
                            0.0,
                        ),
                        if cooling {
                            FailureAction::TryNextTarget
                        } else {
                            FailureAction::RetrySame {
                                delay: Duration::from_millis(wait_ms),
                            }
                        },
                    );
                }
                drop(policy);
                if cooling && wait_ms > 0 {
                    let status = state.target_status("limited:model");
                    assert_eq!(status.state, TargetRuntimeState::CoolingDown);
                    assert_eq!(status.cooldown_remaining_ms, Some(wait_ms));
                }

                if wait_ms > 0 {
                    tokio::time::advance(Duration::from_millis(wait_ms - 1)).await;
                    let mut waiting = policy_at(&state, &targets, wait_ms - 1);
                    waiting.retain_eligible(&HashSet::new());
                    assert!(waiting.is_empty(), "must respect the effective wait");
                    assert!(
                        policy_at(&state, &targets, wait_ms - 1)
                            .next_healthy()
                            .is_none()
                    );
                    tokio::time::advance(Duration::from_millis(1)).await;
                }
                let mut recovered = policy_at(&state, &targets, wait_ms);
                recovered.retain_eligible(&HashSet::new());
                assert_eq!(
                    next_provider(&mut recovered).as_deref(),
                    Some("limited"),
                    "streamed={streamed}, cooldown_ms={cooldown_ms}, retry_after={retry_after:?}",
                );
            }
        }
    }

    #[test]
    fn committed_output_and_request_level_failures_stop_the_request() {
        let state = RoutePolicyState::default();
        let targets = vec![target("first", 0), target("second", 0)];
        let mut policy = RouteAttemptPolicy::new(
            "traffic_equalization",
            &targets,
            context(0),
            &RouteSchedulingSnapshot::default(),
            state,
        );
        let first = policy.next_healthy().expect("first Target");
        assert_eq!(
            policy.record_failure_at(
                &first,
                AttemptFailureSignal {
                    kind: AiErrorKind::ServerError,
                    client_output_committed: true,
                    retry_after: None,
                },
                0,
                0.0,
            ),
            FailureAction::Stop
        );
        for kind in [
            AiErrorKind::ContextLengthExceeded,
            AiErrorKind::ContentFiltered,
        ] {
            assert_eq!(
                policy.record_failure_at(
                    &first,
                    AttemptFailureSignal {
                        kind,
                        client_output_committed: false,
                        retry_after: None,
                    },
                    0,
                    0.0,
                ),
                FailureAction::Stop
            );
        }
    }

    #[test]
    fn non_transient_upstream_failures_try_the_next_target() {
        for kind in [
            AiErrorKind::AuthenticationError,
            AiErrorKind::AuthorizationError,
            AiErrorKind::InvalidRequest,
            AiErrorKind::NotFoundError,
            AiErrorKind::Unknown,
        ] {
            let state = RoutePolicyState::default();
            let targets = vec![target("first", 0), target("second", 0)];
            let mut policy = policy_at(&state, &targets, 0);
            let first = policy.next_healthy().expect("first Target");
            assert_eq!(
                policy.record_failure_at(
                    &first,
                    AttemptFailureSignal {
                        kind: kind.clone(),
                        client_output_committed: false,
                        retry_after: None,
                    },
                    0,
                    0.0,
                ),
                FailureAction::TryNextTarget,
                "{kind}"
            );
            assert_eq!(
                state.target_status(&selected_target_key(&first)).state,
                TargetRuntimeState::Available,
                "{kind} 只计入共享失败数，未超过重试预算不得冷却"
            );
        }
    }

    #[test]
    fn auth_failures_cool_only_after_the_shared_threshold() {
        for kind in [
            AiErrorKind::AuthenticationError,
            AiErrorKind::AuthorizationError,
        ] {
            let state = RoutePolicyState::default();
            let mut configured = target("denied", 0);
            configured.target_retry_budget = 1;
            configured.target_cooldown_ms = 120_000;
            let targets = vec![configured, target("fallback", 0)];
            for (attempt, expected) in [
                (0, TargetRuntimeState::Available),
                (1, TargetRuntimeState::CoolingDown),
            ] {
                let mut policy = policy_at(&state, &targets, attempt * 1_000);
                let denied = policy.next_healthy().expect("first Target");
                assert_eq!(
                    denied.provider_id().unwrap().as_str(),
                    "denied",
                    "{kind} #{attempt}"
                );
                assert_eq!(
                    policy.record_failure_at(
                        &denied,
                        AttemptFailureSignal {
                            kind: kind.clone(),
                            client_output_committed: false,
                            retry_after: None,
                        },
                        attempt * 1_000,
                        0.0,
                    ),
                    FailureAction::TryNextTarget,
                    "{kind} #{attempt}"
                );
                assert_eq!(next_provider(&mut policy).as_deref(), Some("fallback"));
                assert_eq!(
                    state.target_status(&selected_target_key(&denied)).state,
                    expected,
                    "{kind} #{attempt}"
                );
            }
            let mut next_request = policy_at(&state, &targets, 2_000);
            assert_eq!(
                next_provider(&mut next_request).as_deref(),
                Some("fallback"),
                "{kind}"
            );
        }
    }

    fn policy_at(
        state: &RoutePolicyState,
        targets: &[TargetConfig],
        now_ms: u64,
    ) -> RouteAttemptPolicy {
        RouteAttemptPolicy::new(
            "traffic_equalization",
            targets,
            context(now_ms),
            &RouteSchedulingSnapshot::default(),
            state.clone(),
        )
    }

    fn failure(kind: AiErrorKind) -> AttemptFailureSignal {
        AttemptFailureSignal {
            kind,
            client_output_committed: false,
            retry_after: None,
        }
    }

    #[test]
    fn repeated_server_errors_and_timeouts_still_cool_the_target() {
        for kind in [AiErrorKind::ServerError, AiErrorKind::Timeout] {
            let state = RoutePolicyState::default();
            let targets = [target("flaky", 1), target("fallback", 0)];
            let mut policy = policy_at(&state, &targets, 0);
            let selected = policy.next_healthy().unwrap();
            for _ in 0..DEFAULT_TARGET_RETRY_BUDGET {
                assert!(matches!(
                    policy.record_failure_at(&selected, failure(kind.clone()), 0, 0.0),
                    FailureAction::RetrySame { .. }
                ));
            }
            assert_eq!(
                policy.record_failure_at(&selected, failure(kind), 0, 0.0),
                FailureAction::TryNextTarget
            );
            assert_eq!(
                state.target_status("flaky:model").state,
                TargetRuntimeState::CoolingDown
            );
            assert_eq!(
                next_provider(&mut policy_at(&state, &targets, 0)).as_deref(),
                Some("fallback")
            );
        }
    }

    #[test]
    fn stream_and_internal_failures_share_the_target_threshold() {
        let state = RoutePolicyState::default();
        let targets = vec![target("recovering", 1), target("fallback", 0)];
        for _ in 0..3 {
            let mut request = policy_at(&state, &targets, 0);
            let selected = request.next_healthy().expect("target");
            assert_eq!(selected.provider_id().unwrap().as_str(), "recovering");
            state.record_failure("recovering:model", request.current_epoch(), 5, 120_000);
            assert_eq!(
                state.target_status("recovering:model").state,
                TargetRuntimeState::Available
            );
        }
        let mut request = policy_at(&state, &targets, 0);
        let selected = request.next_healthy().expect("target");
        assert_eq!(selected.provider_id().unwrap().as_str(), "recovering");
        for _ in 0..2 {
            assert!(matches!(
                request.record_failure_at(&selected, failure(AiErrorKind::Timeout), 0, 0.0),
                FailureAction::RetrySame { .. }
            ));
        }
        assert_eq!(
            request.record_failure_at(&selected, failure(AiErrorKind::Timeout), 0, 0.0),
            FailureAction::TryNextTarget
        );
        assert_eq!(
            next_provider(&mut policy_at(&state, &targets, 0)).as_deref(),
            Some("fallback")
        );
    }

    #[tokio::test]
    async fn completed_request_resets_shared_failures_but_cancellation_does_not() {
        let state = RoutePolicyState::default();
        let mut configured = target("recovering", 1);
        configured.target_retry_budget = 1;
        let targets = vec![configured, target("fallback", 0)];
        let mut first = policy_at(&state, &targets, 0);
        let selected = first.next_healthy().expect("target");
        assert!(matches!(
            first.record_failure_at(&selected, failure(AiErrorKind::Timeout), 0, 0.0),
            FailureAction::RetrySame { .. }
        ));
        drop(first);

        let mut successful = policy_at(&state, &targets, 0);
        assert_eq!(
            next_provider(&mut successful).as_deref(),
            Some("recovering")
        );
        state
            .finish_success(
                successful.context(),
                "recovering:model",
                successful.current_epoch(),
            )
            .await;
        successful.accept_current();

        let mut request = policy_at(&state, &targets, 0);
        let selected = request.next_healthy().expect("target after success");
        assert_eq!(selected.provider_id().unwrap().as_str(), "recovering");
        assert!(matches!(
            request.record_failure_at(&selected, failure(AiErrorKind::Timeout), 0, 0.0),
            FailureAction::RetrySame { .. }
        ));
        drop(request);
        // 取消另一个已选中但尚未完成的请求，不应抹去上一次失败。
        let mut cancelled = policy_at(&state, &targets, 0);
        assert_eq!(next_provider(&mut cancelled).as_deref(), Some("recovering"));
        drop(cancelled);
        let mut last = policy_at(&state, &targets, 0);
        let selected = last.next_healthy().expect("last available attempt");
        assert_eq!(
            last.record_failure_at(&selected, failure(AiErrorKind::Timeout), 0, 0.0),
            FailureAction::TryNextTarget
        );
        assert_eq!(
            next_provider(&mut policy_at(&state, &targets, 0)).as_deref(),
            Some("fallback")
        );
    }

    #[test]
    fn concurrent_request_failures_reach_one_shared_threshold() {
        let state = RoutePolicyState::default();
        let targets = vec![target("recovering", 1), target("fallback", 0)];
        let barrier = std::sync::Barrier::new(6);
        std::thread::scope(|scope| {
            for _ in 0..6 {
                let state = &state;
                let targets = &targets;
                let barrier = &barrier;
                scope.spawn(move || {
                    let mut request = policy_at(state, targets, 0);
                    assert_eq!(next_provider(&mut request).as_deref(), Some("recovering"));
                    barrier.wait();
                    state.record_failure("recovering:model", request.current_epoch(), 5, 120_000);
                });
            }
        });
        assert_eq!(
            next_provider(&mut policy_at(&state, &targets, 0)).as_deref(),
            Some("fallback")
        );
    }

    #[test]
    fn provider_recovery_and_outer_failures_do_not_double_count_the_threshold() {
        let state = RoutePolicyState::default();
        let mut configured = target("recovering", 1);
        configured.target_retry_budget = 2;
        let targets = vec![configured, target("fallback", 0)];
        let mut request = policy_at(&state, &targets, 0);
        let selected = request.next_healthy().expect("target");
        assert!(state.try_record_recovery_failure("recovering:model", 0, 2, 120_000));
        drop(request);
        let mut request = policy_at(&state, &targets, 0);
        assert_eq!(next_provider(&mut request).as_deref(), Some("recovering"));
        assert!(matches!(
            request.record_failure_at(&selected, failure(AiErrorKind::Timeout), 0, 0.0),
            FailureAction::RetrySame { .. }
        ));
        assert!(!state.try_record_recovery_failure("recovering:model", 0, 2, 120_000));
        assert_eq!(
            state.target_status("recovering:model").state,
            TargetRuntimeState::Available
        );
        assert_eq!(
            request.record_failure_at(&selected, failure(AiErrorKind::Timeout), 0, 0.0),
            FailureAction::TryNextTarget
        );
        assert_eq!(
            next_provider(&mut policy_at(&state, &targets, 0)).as_deref(),
            Some("fallback")
        );
    }

    fn cooled_targets() -> (RoutePolicyState, Vec<TargetConfig>) {
        let state = RoutePolicyState::default();
        let mut recovering = target("recovering", 1);
        recovering.target_retry_budget = 0;
        recovering.target_cooldown_ms = 1_000;
        let targets = vec![recovering, target("fallback", 0)];
        let mut opener = policy_at(&state, &targets, 10_000);
        let selected = opener.next_healthy().expect("initial target");
        assert_eq!(
            opener.record_failure_at(&selected, failure(AiErrorKind::QuotaExceeded), 10_000, 0.0),
            FailureAction::TryNextTarget
        );
        (state, targets)
    }

    #[test]
    fn half_open_probe_failure_restarts_full_cooldown_without_retries() {
        let (state, targets) = cooled_targets();
        assert_eq!(
            state.target_status_at("recovering:model", 11_000).state,
            TargetRuntimeState::HalfOpen
        );
        let mut probe = policy_at(&state, &targets, 11_000);
        let selected = probe.next_healthy().expect("probe");
        assert_eq!(selected.provider_id().unwrap().as_str(), "recovering");
        assert_eq!(
            probe.record_failure_at(&selected, failure(AiErrorKind::Timeout), 11_000, 0.0),
            FailureAction::TryNextTarget
        );
        assert_eq!(
            state.target_status_at("recovering:model", 11_000),
            TargetRuntimeStatus {
                state: TargetRuntimeState::CoolingDown,
                cooldown_remaining_ms: Some(1_000)
            }
        );
        assert_eq!(
            next_provider(&mut policy_at(&state, &targets, 11_999)).as_deref(),
            Some("fallback")
        );
        let mut second_probe = policy_at(&state, &targets, 12_000);
        let selected = second_probe.next_healthy().expect("next probe");
        assert_eq!(selected.provider_id().unwrap().as_str(), "recovering");
        assert_eq!(
            second_probe.record_failure_at(
                &selected,
                failure(AiErrorKind::InvalidRequest),
                12_000,
                0.0
            ),
            FailureAction::TryNextTarget
        );
        assert_eq!(
            next_provider(&mut policy_at(&state, &targets, 12_999)).as_deref(),
            Some("fallback")
        );
    }

    #[test]
    fn simultaneous_requests_share_one_half_open_probe() {
        let (state, targets) = cooled_targets();
        let barrier = std::sync::Barrier::new(8);
        let selected = std::thread::scope(|scope| {
            let handles = (0..8)
                .map(|_| {
                    scope.spawn(|| {
                        let mut policy = policy_at(&state, &targets, 11_000);
                        barrier.wait();
                        let selected = next_provider(&mut policy);
                        // Keep every selection alive until all requests have competed.
                        barrier.wait();
                        selected
                    })
                })
                .collect::<Vec<_>>();
            handles
                .into_iter()
                .map(|handle| handle.join().expect("selection worker"))
                .collect::<Vec<_>>()
        });
        assert_eq!(
            selected
                .iter()
                .filter(|provider| provider.as_deref() == Some("recovering"))
                .count(),
            1
        );
        assert_eq!(
            selected
                .iter()
                .filter(|provider| provider.as_deref() == Some("fallback"))
                .count(),
            7
        );
    }

    #[tokio::test]
    async fn half_open_success_restores_normal_concurrent_scheduling() {
        let (state, targets) = cooled_targets();
        let mut probe = policy_at(&state, &targets, 11_000);
        assert_eq!(next_provider(&mut probe).as_deref(), Some("recovering"));
        state
            .finish_success(probe.context(), "recovering:model", probe.current_epoch())
            .await;
        probe.accept_current();
        assert_eq!(
            state.target_status("recovering:model").state,
            TargetRuntimeState::Available
        );
        let mut first = policy_at(&state, &targets, 11_001);
        let mut second = policy_at(&state, &targets, 11_001);
        assert_eq!(next_provider(&mut first).as_deref(), Some("recovering"));
        assert_eq!(next_provider(&mut second).as_deref(), Some("recovering"));
    }

    #[tokio::test]
    async fn cancelled_probes_release_the_slot_and_late_outcomes_cannot_replace_the_next_probe() {
        let (state, targets) = cooled_targets();
        let mut first = policy_at(&state, &targets, 11_000);
        assert_eq!(next_provider(&mut first).as_deref(), Some("recovering"));
        let old_context = first.context().clone();
        let old_epoch = first.current_epoch();
        let reservation = state.reservation(
            old_context.clone(),
            "recovering:model".into(),
            old_epoch,
            true,
        );
        first.accept_current();
        drop(reservation);
        assert_eq!(
            state.target_status_at("recovering:model", 11_000).state,
            TargetRuntimeState::HalfOpen
        );
        let mut replacement = policy_at(&state, &targets, 11_000);
        assert_eq!(
            next_provider(&mut replacement).as_deref(),
            Some("recovering")
        );
        state
            .finish_success(&old_context, "recovering:model", old_epoch)
            .await;
        state.record_failure("recovering:model", old_epoch, 0, 1_000);
        assert_eq!(
            state.target_status_at("recovering:model", 11_000).state,
            TargetRuntimeState::Probing
        );
        assert_eq!(
            next_provider(&mut policy_at(&state, &targets, 11_000)).as_deref(),
            Some("fallback")
        );
        drop(replacement);
        assert_eq!(
            state.target_status_at("recovering:model", 11_000).state,
            TargetRuntimeState::HalfOpen
        );
        assert_eq!(
            next_provider(&mut policy_at(&state, &targets, 11_000)).as_deref(),
            Some("recovering")
        );
    }

    #[tokio::test]
    async fn newer_cooldown_preserves_selected_exception_and_rejects_stale_success() {
        let state = RoutePolicyState::default();
        let mut recovering = target("recovering", 1);
        recovering.target_retry_budget = 1;
        let targets = vec![recovering, target("fallback", 0)];
        let mut old = policy_at(&state, &targets, 10_000);
        let mut opener = policy_at(&state, &targets, 10_000);
        let old_target = old.next_healthy().expect("old request");
        let original_epoch = old.current_epoch();
        let selected = opener.next_healthy().expect("concurrent request");
        assert!(matches!(
            old.record_failure_at(&old_target, failure(AiErrorKind::Timeout), 10_000, 0.0),
            FailureAction::RetrySame { .. }
        ));
        assert_eq!(
            opener.record_failure_at(&selected, failure(AiErrorKind::QuotaExceeded), 10_000, 0.0),
            FailureAction::TryNextTarget
        );
        assert!(old.retry_current());
        state
            .finish_success(old.context(), "recovering:model", original_epoch)
            .await;
        assert_eq!(
            state.target_status_at("recovering:model", 10_001).state,
            TargetRuntimeState::CoolingDown
        );
        let exception_epoch = old.current_epoch();
        assert_eq!(
            old.record_failure_at(&old_target, failure(AiErrorKind::Timeout), 10_001, 0.0),
            FailureAction::TryNextTarget
        );
        state
            .finish_success(old.context(), "recovering:model", exception_epoch)
            .await;
        assert_eq!(
            state.target_status_at("recovering:model", 10_002).state,
            TargetRuntimeState::CoolingDown
        );
        assert_eq!(next_provider(&mut old).as_deref(), Some("fallback"));
    }

    #[test]
    fn disabled_cooldown_never_creates_a_probe_gate() {
        let state = RoutePolicyState::default();
        let mut configured = target("recovering", 1);
        configured.target_cooldown_ms = 0;
        configured.target_retry_budget = 0;
        let targets = vec![configured];
        let mut opener = policy_at(&state, &targets, 10_000);
        let selected = opener.next_healthy().expect("target");
        assert_eq!(
            opener.record_failure_at(&selected, failure(AiErrorKind::Timeout), 10_000, 0.0),
            FailureAction::TryNextTarget
        );
        assert_eq!(
            state.target_status("recovering:model").state,
            TargetRuntimeState::Available
        );
        let mut first = policy_at(&state, &targets, 10_001);
        let mut second = policy_at(&state, &targets, 10_001);
        assert_eq!(next_provider(&mut first).as_deref(), Some("recovering"));
        assert_eq!(next_provider(&mut second).as_deref(), Some("recovering"));
    }

    #[test]
    fn half_open_targets_only_probe_when_eligible_and_actually_selected() {
        let (state, mut targets) = cooled_targets();
        targets[0].enabled = false;
        assert_eq!(
            next_provider(&mut policy_at(&state, &targets, 11_000)).as_deref(),
            Some("fallback")
        );
        assert_eq!(
            state.target_status_at("recovering:model", 11_000).state,
            TargetRuntimeState::HalfOpen
        );
        targets[0].enabled = true;
        let mut filtered = policy_at(&state, &targets, 11_000);
        filtered.retain(|target| {
            target
                .provider_id()
                .is_some_and(|id| id.as_str() != "recovering")
        });
        assert_eq!(next_provider(&mut filtered).as_deref(), Some("fallback"));
        assert_eq!(
            state.target_status_at("recovering:model", 11_000).state,
            TargetRuntimeState::HalfOpen
        );
        assert_eq!(
            next_provider(&mut policy_at(&state, &targets, 11_000)).as_deref(),
            Some("recovering")
        );
    }

    #[test]
    fn expired_cooldown_remains_exclusive_when_load_balancing_changes_probe_order() {
        let state = RoutePolicyState::default();
        let mut cooling = target("recovering", 0);
        cooling.target_retry_budget = 0;
        cooling.target_cooldown_ms = 120_000;
        let targets = vec![cooling, target("fallback", 0)];

        let mut opener = RouteAttemptPolicy::new(
            "traffic_equalization",
            &targets,
            context(0),
            &RouteSchedulingSnapshot::default(),
            state.clone(),
        );
        let recovering = opener.next_healthy().expect("first Target");
        assert_eq!(recovering.provider_id().unwrap().as_str(), "recovering");
        assert_eq!(
            opener.record_failure_at(
                &recovering,
                AttemptFailureSignal {
                    kind: AiErrorKind::ServiceUnavailable,
                    client_output_committed: false,
                    retry_after: None,
                },
                0,
                0.0,
            ),
            FailureAction::TryNextTarget
        );
        drop(opener);

        let mut policies = (0..3)
            .map(|_| {
                RouteAttemptPolicy::new(
                    "traffic_equalization",
                    &targets,
                    context(121_000),
                    &RouteSchedulingSnapshot::default(),
                    state.clone(),
                )
            })
            .collect::<Vec<_>>();
        let mut allocations = BTreeMap::new();
        for policy in &mut policies {
            *allocations
                .entry(next_provider(policy).unwrap())
                .or_insert(0) += 1;
        }
        assert_eq!(
            allocations,
            BTreeMap::from([("recovering".into(), 1), ("fallback".into(), 2)])
        );
    }

    #[test]
    fn stale_pricing_load_cannot_repopulate_after_invalidation() {
        let state = RoutePolicyState::default();
        let priced = |input: u64| TargetPricing {
            cost: Some(Arc::new(crate::provider_models::ModelCost {
                prices: crate::provider_models::PriceComponents {
                    input: Some(rust_decimal::Decimal::from(input)),
                    ..Default::default()
                },
                ..Default::default()
            })),
        };
        let stale = priced(1);
        let fresh = priced(9);

        // A load that probed before invalidation must not reinsert afterwards.
        let PricingProbe::Miss(stale_generation) = state.pricing("p", "m") else {
            panic!("empty cache must miss")
        };
        let gate = std::sync::Barrier::new(2);
        std::thread::scope(|workers| {
            workers.spawn(|| {
                gate.wait();
                state.store_pricing(stale_generation, "p", "m", Some(stale));
            });
            gate.wait();
            state.clear_pricing();
        });
        state.store_pricing(stale_generation, "p", "m", None);
        assert!(
            matches!(state.pricing("p", "m"), PricingProbe::Miss(_)),
            "pre-invalidation load must not repopulate the cache"
        );

        // Negative results cache identically to priced ones until the next
        // invalidation.
        let PricingProbe::Miss(generation) = state.pricing("p", "missing") else {
            panic!("missing model must miss")
        };
        state.store_pricing(generation, "p", "missing", None);
        assert!(matches!(
            state.pricing("p", "missing"),
            PricingProbe::Hit(None)
        ));

        let PricingProbe::Miss(generation) = state.pricing("p", "m") else {
            panic!("post-clear cache must miss")
        };
        state.store_pricing(generation, "p", "m", Some(fresh));
        match state.pricing("p", "m") {
            PricingProbe::Hit(Some(pricing)) => assert_eq!(
                pricing.cost.as_ref().and_then(|cost| cost.prices.input),
                Some(rust_decimal::Decimal::from(9))
            ),
            _ => panic!("stored price must hit"),
        }
        state.clear_pricing();
        assert!(
            matches!(state.pricing("p", "m"), PricingProbe::Miss(_))
                && matches!(state.pricing("p", "missing"), PricingProbe::Miss(_)),
            "clear must drop positive and negative entries"
        );
    }

    fn worker_target(
        worker_id: &str,
        engine_id: &str,
        model_id: &str,
        priority: i32,
    ) -> TargetConfig {
        TargetConfig {
            purpose_mismatch: false,
            route_purposes: Vec::new(),
            id: format!("target-{worker_id}-{engine_id}-{model_id}").into(),
            model_id: "route".into(),
            destination: TargetDestination::worker(
                worker_id.into(),
                engine_id.into(),
                model_id.into(),
            ),
            enabled: true,
            priority,
            first_token_timeout_ms: DEFAULT_FIRST_TOKEN_TIMEOUT_MS,
            target_retry_budget: DEFAULT_TARGET_RETRY_BUDGET,
            target_cooldown_ms: DEFAULT_TARGET_COOLDOWN_MS,
            max_queue_wait_ms: None,
            created_at: String::new(),
            config_mode: crate::db::models::TargetConfigMode::Shared,
            thinking_level_map: Vec::new(),
            model_name: None,
        }
    }

    fn worker_sched_state(
        eligible: bool,
        available_slots: u32,
        warm_loaded: bool,
        capacity_version: u64,
    ) -> WorkerTargetSchedulingState {
        WorkerTargetSchedulingState {
            eligible,
            available_slots,
            warm_loaded,
            capacity_version,
        }
    }

    fn context_for_purpose(purpose: RoutePurpose, now_ms: u64) -> RouteAttemptContext {
        let mut ctx = context(now_ms);
        ctx.purpose = purpose;
        ctx
    }

    #[test]
    fn rpm_checks_leave_route_health_available_for_concurrent_send() {
        let worker = worker_target("busy", "engine", "model", 20);
        let snapshot = RouteSchedulingSnapshot {
            worker_targets: HashMap::from([(
                persisted_target_key(&worker),
                worker_sched_state(true, 0, false, 1),
            )]),
            ..Default::default()
        };
        let targets = [worker, target("limited", 10), target("available", 0)];
        let state = RoutePolicyState::default();
        let mut policy = RouteAttemptPolicy::new(
            "traffic_equalization",
            &targets,
            context_for_purpose(RoutePurpose::AudioSpeech, 0),
            &snapshot,
            state.clone(),
        );
        let until = Instant::now();
        let rpm = |target: &SelectedTarget| {
            // 模拟另一个持有 RPM 锁的发送在此刻检查健康；反向加锁时直接失败而不挂死。
            let _health = state
                .inner
                .try_lock()
                .expect("route health must be available");
            (selected_target_key(target) == "limited:model").then_some(until)
        };
        let dispatch = policy.inspect_worker_dispatch(rpm, false, &targets, &HashSet::new(), 100);
        assert_eq!(dispatch.idle_count, 1);
        assert!(dispatch.any_busy_workers);
        assert_eq!(dispatch.earliest_rpm_at, Some(until));
        policy.retain_dispatchable_targets(|target| rpm(target).is_some());
        assert_eq!(next_provider(&mut policy).as_deref(), Some("available"));
        assert!(policy.is_empty());
    }

    #[test]
    fn mixed_provider_and_worker_priority_warm_tie_break_and_busy_skip() {
        let w_high = worker_target("w-high", "kokoro", "v1", 20);
        let p_mid = target("cloud-mid", 10);
        let w_cold = worker_target("w-cold", "kokoro", "v1", 0);
        let w_warm = worker_target("w-warm", "kokoro", "v1", 0);
        let w_low_warm = worker_target("w-low-warm", "kokoro", "v1", -5);

        let k_high = persisted_target_key(&w_high);
        let k_cold = persisted_target_key(&w_cold);
        let k_warm = persisted_target_key(&w_warm);
        let k_low_warm = persisted_target_key(&w_low_warm);

        // 1. Warm tie-break wins within priority 0 lane, NEVER overrides higher priority (20 or 10),
        //    and lower-priority warm (-5) stays behind cold priority 0.
        let targets = vec![
            w_low_warm.clone(),
            w_cold.clone(),
            p_mid.clone(),
            w_warm.clone(),
            w_high.clone(),
        ];
        let snapshot = RouteSchedulingSnapshot {
            worker_targets: HashMap::from([
                (k_high.clone(), worker_sched_state(true, 1, false, 1)),
                (k_cold.clone(), worker_sched_state(true, 1, false, 1)),
                (k_warm.clone(), worker_sched_state(true, 1, true, 1)),
                (k_low_warm.clone(), worker_sched_state(true, 1, true, 1)),
            ]),
            ..Default::default()
        };
        let state = RoutePolicyState::default();
        let mut policy = RouteAttemptPolicy::new(
            "traffic_equalization",
            &targets,
            context_for_purpose(RoutePurpose::AudioSpeech, 0),
            &snapshot,
            state.clone(),
        );
        let picked = std::iter::from_fn(|| policy.next_healthy())
            .map(|t| selected_target_key(&t))
            .collect::<Vec<_>>();
        assert_eq!(
            picked,
            vec![
                k_high.clone(),
                target_key("cloud-mid", "model"),
                k_warm.clone(),
                k_cold.clone(),
                k_low_warm.clone(),
            ]
        );

        // 2. When w_high (warm) has 0 available slots, next_healthy skips it immediately (fast failover)
        //    even though w_high is warm and higher priority.
        let busy_snapshot = RouteSchedulingSnapshot {
            worker_targets: HashMap::from([
                (k_high.clone(), worker_sched_state(true, 0, true, 2)),
                (k_cold.clone(), worker_sched_state(true, 1, false, 2)),
                (k_warm, worker_sched_state(true, 0, true, 2)),
                (k_low_warm, worker_sched_state(true, 1, true, 2)),
            ]),
            ..Default::default()
        };
        let mut policy = RouteAttemptPolicy::new(
            "traffic_equalization",
            &targets,
            context_for_purpose(RoutePurpose::AudioSpeech, 0),
            &busy_snapshot,
            state,
        );
        let first = policy.next_healthy().expect("cloud backup");
        assert_eq!(
            selected_target_key(&first),
            target_key("cloud-mid", "model")
        );
        let second = policy.next_healthy().expect("cold idle worker");
        assert_eq!(selected_target_key(&second), k_cold);
    }

    #[test]
    fn non_inference_traffic_equalization_uses_success_and_audio_duration_not_tokens() {
        let w_busy = worker_target("w-busy", "kokoro", "v1", 0);
        let w_idle = worker_target("w-idle", "kokoro", "v1", 0);
        let p_mid = target("cloud-tts", 0);
        let k_busy = persisted_target_key(&w_busy);
        let k_idle = persisted_target_key(&w_idle);
        let k_cloud = target_key("cloud-tts", "model");
        let targets = vec![w_busy, p_mid, w_idle];

        // Zero tokens across all targets, but w-busy has more audio duration and cloud-tts has more successes.
        let snapshot = RouteSchedulingSnapshot {
            targets: vec![
                TargetSchedulingSnapshot {
                    target_key: k_busy.clone(),
                    successes_1h: 5,
                    successful_audio_duration_ms_1h: Some(120_000), // +12.0 => score 17.0
                    ..Default::default()
                },
                TargetSchedulingSnapshot {
                    target_key: k_cloud.clone(),
                    successes_1h: 20, // score 20.0
                    ..Default::default()
                },
                TargetSchedulingSnapshot {
                    target_key: k_idle.clone(),
                    successes_1h: 5,
                    successful_audio_duration_ms_1h: Some(10_000), // +1.0 => score 6.0
                    ..Default::default()
                },
            ],
            worker_targets: HashMap::from([
                (k_busy.clone(), worker_sched_state(true, 4, false, 1)),
                (k_idle.clone(), worker_sched_state(true, 4, false, 1)),
            ]),
            ..Default::default()
        };

        let state = RoutePolicyState::default();
        let mut ctx = context_for_purpose(RoutePurpose::AudioSpeech, 0);
        ctx.estimated_uncached_input_tokens = 50_000;
        let mut p1 = RouteAttemptPolicy::new(
            "traffic_equalization",
            &targets,
            ctx,
            &snapshot,
            state.clone(),
        );
        // Lowest traffic score first: k_idle (6.0), then k_busy (17.0), then k_cloud (20.0).
        let first = p1.next_healthy().expect("first");
        assert_eq!(selected_target_key(&first), k_idle);

        // Even with estimated_uncached_input_tokens = 50_000 on p1, second concurrent policy
        // only compares attempts (0 vs 1) then traffic scores (k_busy 17.0 < k_cloud 20.0).
        let mut p2 = RouteAttemptPolicy::new(
            "traffic_equalization",
            &targets,
            context_for_purpose(RoutePurpose::AudioSpeech, 0),
            &snapshot,
            state,
        );
        let second = p2.next_healthy().expect("second");
        assert_eq!(selected_target_key(&second), k_busy);
    }

    #[test]
    fn non_inference_latency_preference_fallback_and_ttfb_vs_e2e() {
        let w_fast_ttfb = worker_target("w-ttfb", "kokoro", "v1", 0);
        let w_slow_ttfb = worker_target("w-slow", "kokoro", "v1", 0);
        let k_fast = persisted_target_key(&w_fast_ttfb);
        let k_slow = persisted_target_key(&w_slow_ttfb);
        let targets = vec![w_slow_ttfb, w_fast_ttfb];

        // 1. < 20 samples falls back to TrafficEqualization: w_fast has higher successes_1h (19 > 10),
        //    so even though w_fast is faster, w_slow (less traffic) is selected first!
        let under_threshold = RouteSchedulingSnapshot {
            targets: vec![
                TargetSchedulingSnapshot {
                    target_key: k_fast.clone(),
                    attempts_1h: 19,
                    successes_1h: 19,
                    successful_first_token_ms_1h: Some(1_900),
                    successful_upstream_ms_1h: Some(5_000),
                    ..Default::default()
                },
                TargetSchedulingSnapshot {
                    target_key: k_slow.clone(),
                    attempts_1h: 10,
                    successes_1h: 10,
                    successful_first_token_ms_1h: Some(8_000),
                    successful_upstream_ms_1h: Some(20_000),
                    ..Default::default()
                },
            ],
            worker_targets: HashMap::from([
                (k_fast.clone(), worker_sched_state(true, 2, false, 1)),
                (k_slow.clone(), worker_sched_state(true, 2, false, 1)),
            ]),
            ..Default::default()
        };
        let mut policy = RouteAttemptPolicy::new(
            "latency_preference",
            &targets,
            context_for_purpose(RoutePurpose::AudioSpeech, 0),
            &under_threshold,
            RoutePolicyState::default(),
        );
        assert_eq!(
            selected_target_key(&policy.next_healthy().expect("fallback target")),
            k_slow
        );

        // AudioSpeech 优先比较首个音频块耗时，缺少样本时回退到完整请求耗时。
        let tts_snapshot = RouteSchedulingSnapshot {
            targets: vec![
                TargetSchedulingSnapshot {
                    target_key: k_fast.clone(),
                    attempts_1h: 20,
                    successes_1h: 20,
                    successful_first_token_ms_1h: Some(2_000), // avg 100ms TTFB
                    successful_upstream_ms_1h: Some(40_000),   // avg 2000ms E2E
                    ..Default::default()
                },
                TargetSchedulingSnapshot {
                    target_key: k_slow.clone(),
                    attempts_1h: 20,
                    successes_1h: 20,
                    successful_first_token_ms_1h: Some(10_000), // avg 500ms TTFB
                    successful_upstream_ms_1h: Some(12_000),    // avg 600ms E2E
                    ..Default::default()
                },
            ],
            worker_targets: HashMap::from([
                (k_fast.clone(), worker_sched_state(true, 2, false, 1)),
                (k_slow.clone(), worker_sched_state(true, 2, false, 1)),
            ]),
            ..Default::default()
        };
        let mut tts_policy = RouteAttemptPolicy::new(
            "latency_preference",
            &targets,
            context_for_purpose(RoutePurpose::AudioSpeech, 0),
            &tts_snapshot,
            RoutePolicyState::default(),
        );
        assert_eq!(
            selected_target_key(&tts_policy.next_healthy().expect("fast TTFB target")),
            k_fast
        );

        // 3. >= 20 samples on AudioTranscription ranks by success_rate / avg_e2e_secs (E2E):
        //    w_slow has avg 600ms E2E (< 2000ms on w_fast), so w_slow wins for STT!
        let mut stt_policy = RouteAttemptPolicy::new(
            "latency_preference",
            &targets,
            context_for_purpose(RoutePurpose::AudioTranscription, 0),
            &tts_snapshot,
            RoutePolicyState::default(),
        );
        assert_eq!(
            selected_target_key(&stt_policy.next_healthy().expect("fast E2E target")),
            k_slow
        );
    }

    #[test]
    fn audio_worker_cooldown_expires_after_configured_seconds() {
        use stravia_worker_contract::{TaskError, TaskErrorCode};
        for purpose in [RoutePurpose::AudioSpeech, RoutePurpose::AudioTranscription] {
            let mut target = worker_target("audio", "engine", "model", 1);
            target.target_retry_budget = 0;
            target.target_cooldown_ms = 30_000;
            let key = persisted_target_key(&target);
            let snapshot = RouteSchedulingSnapshot {
                worker_targets: HashMap::from([(
                    key.clone(),
                    worker_sched_state(true, 1, false, 1),
                )]),
                ..Default::default()
            };
            let state = RoutePolicyState::default();
            let mut policy = RouteAttemptPolicy::new(
                "traffic_equalization",
                &[target],
                context_for_purpose(purpose, 10_000),
                &snapshot,
                state.clone(),
            );
            let selected = policy.next_healthy().expect("audio");
            assert_eq!(
                policy.record_worker_failure(
                    &selected,
                    &TaskError::new(TaskErrorCode::ExecutionFailed, "failed"),
                    false
                ),
                FailureAction::TryNextTarget
            );
            assert_eq!(
                state.target_status_at(&key, 39_999).cooldown_remaining_ms,
                Some(1)
            );
            assert_eq!(
                state.target_status_at(&key, 40_000).state,
                TargetRuntimeState::HalfOpen
            );
        }
    }

    #[test]
    fn record_worker_failure_four_category_isolation() {
        use stravia_worker_contract::{TaskError, TaskErrorCode};

        let mut primary = worker_target("w-primary", "whisper", "large-v3", 10);
        primary.target_retry_budget = 1;
        primary.target_cooldown_ms = 30_000;
        let backup = worker_target("w-backup", "whisper", "large-v3", 0);
        let k_primary = persisted_target_key(&primary);
        let k_backup = persisted_target_key(&backup);
        let targets = vec![primary, backup];
        let snapshot = RouteSchedulingSnapshot {
            worker_targets: HashMap::from([
                (k_primary.clone(), worker_sched_state(true, 1, false, 1)),
                (k_backup.clone(), worker_sched_state(true, 1, false, 1)),
            ]),
            ..Default::default()
        };

        // Category 1: CapacityOrState -> TryNextTarget, zero cooldown, zero retry-budget consumption, slot freed.
        let state = RoutePolicyState::default();
        for code in [
            TaskErrorCode::SlotBusy,
            TaskErrorCode::QueueTimeout,
            TaskErrorCode::WorkerDraining,
            TaskErrorCode::ModelUnavailable,
        ] {
            let mut policy = RouteAttemptPolicy::new(
                "traffic_equalization",
                &targets,
                context_for_purpose(RoutePurpose::AudioTranscription, 1_000),
                &snapshot,
                state.clone(),
            );
            let selected = policy.next_healthy().expect("primary");
            assert_eq!(selected_target_key(&selected), k_primary);
            assert_eq!(
                policy.record_worker_failure(
                    &selected,
                    &TaskError::new(code, "busy/draining"),
                    false,
                ),
                FailureAction::TryNextTarget
            );
            assert_eq!(
                state.target_status(&k_primary).state,
                TargetRuntimeState::Available
            );
            let next = policy.next_healthy().expect("backup");
            assert_eq!(selected_target_key(&next), k_backup);
        }

        // Category 3 & 4: CallerInvalidInput & AuthorizationOrCancelled -> Stop, no cooldown or retry budget hit.
        for code in [
            TaskErrorCode::InvalidInput,
            TaskErrorCode::UnsupportedParameter,
            TaskErrorCode::PayloadTooLarge,
            TaskErrorCode::ContentRejected,
            TaskErrorCode::EntitlementDenied,
            TaskErrorCode::CapabilityDisabled,
            TaskErrorCode::Cancelled,
        ] {
            let mut policy = RouteAttemptPolicy::new(
                "traffic_equalization",
                &targets,
                context_for_purpose(RoutePurpose::AudioTranscription, 2_000),
                &snapshot,
                state.clone(),
            );
            let selected = policy.next_healthy().expect("primary");
            assert_eq!(
                policy.record_worker_failure(
                    &selected,
                    &TaskError::new(code, "non-hardware stop"),
                    false,
                ),
                FailureAction::Stop
            );
            assert_eq!(
                state.target_status(&k_primary).state,
                TargetRuntimeState::Available
            );
        }

        // Category 2: ExecutionFailure -> consumes retry budget (1 retry), then cools down + half-open probe.
        let mut policy = RouteAttemptPolicy::new(
            "traffic_equalization",
            &targets,
            context_for_purpose(RoutePurpose::AudioTranscription, 3_000),
            &snapshot,
            state.clone(),
        );
        let selected = policy.next_healthy().expect("primary");
        assert!(matches!(
            policy.record_worker_failure(
                &selected,
                &TaskError::new(TaskErrorCode::EngineCrashed, "segfault"),
                false,
            ),
            FailureAction::RetrySame { .. }
        ));
        assert_eq!(
            state.target_status(&k_primary).state,
            TargetRuntimeState::Available
        );
        assert_eq!(
            policy.record_worker_failure(
                &selected,
                &TaskError::new(TaskErrorCode::Oom, "cuda oom"),
                false,
            ),
            FailureAction::TryNextTarget
        );
        assert_eq!(
            state.target_status_at(&k_primary, 3_000),
            TargetRuntimeStatus {
                state: TargetRuntimeState::CoolingDown,
                cooldown_remaining_ms: Some(30_000),
            }
        );

        // Once client output committed on streaming TTS/STT, ExecutionFailure stops instead of switching target.
        let state_stream = RoutePolicyState::default();
        let mut stream_policy = RouteAttemptPolicy::new(
            "traffic_equalization",
            &targets,
            context_for_purpose(RoutePurpose::AudioSpeech, 4_000),
            &snapshot,
            state_stream,
        );
        let selected = stream_policy.next_healthy().expect("primary");
        assert_eq!(
            stream_policy.record_worker_failure(
                &selected,
                &TaskError::new(TaskErrorCode::ExecutionFailed, "stream abort"),
                true,
            ),
            FailureAction::Stop
        );
    }

    #[test]
    fn out_of_order_worker_reservation_release_only_frees_own_capacity_version() {
        let w = worker_target("w1", "kokoro", "v1", 0);
        let key = persisted_target_key(&w);
        let targets = vec![w];
        let state = RoutePolicyState::default();

        // Request 1 reserves at capacity_version = 1 (available_slots = 1).
        let snap_v1 = RouteSchedulingSnapshot {
            worker_targets: HashMap::from([(key.clone(), worker_sched_state(true, 1, false, 1))]),
            ..Default::default()
        };
        let mut req1 = RouteAttemptPolicy::new(
            "traffic_equalization",
            &targets,
            context_for_purpose(RoutePurpose::AudioSpeech, 0),
            &snap_v1,
            state.clone(),
        );
        assert_eq!(selected_target_key(&req1.next_healthy().unwrap()), key);

        // Worker reports CapacityUpdate with capacity_version = 2, available_slots = 1.
        let snap_v2 = RouteSchedulingSnapshot {
            worker_targets: HashMap::from([(key.clone(), worker_sched_state(true, 1, false, 2))]),
            ..Default::default()
        };
        let mut req2 = RouteAttemptPolicy::new(
            "traffic_equalization",
            &targets,
            context_for_purpose(RoutePurpose::AudioSpeech, 0),
            &snap_v2,
            state.clone(),
        );
        assert_eq!(selected_target_key(&req2.next_healthy().unwrap()), key);

        // While req2 is active, v2 has 0 effective slots remaining.
        let mut blocked = RouteAttemptPolicy::new(
            "traffic_equalization",
            &targets,
            context_for_purpose(RoutePurpose::AudioSpeech, 0),
            &snap_v2,
            state.clone(),
        );
        assert!(blocked.next_healthy().is_none());

        // Req 2 finishes/drops BEFORE Req 1: only v2's reservation must be removed!
        drop(req2);
        let mut req3 = RouteAttemptPolicy::new(
            "traffic_equalization",
            &targets,
            context_for_purpose(RoutePurpose::AudioSpeech, 0),
            &snap_v2,
            state.clone(),
        );
        assert_eq!(selected_target_key(&req3.next_healthy().unwrap()), key);

        // Req 1 still holds its v1 reservation cleanly without leaking.
        drop(req3);
        drop(req1);
        assert!(
            state.inner.lock().targets[&key]
                .worker_reservations
                .is_empty()
        );
    }

    #[test]
    fn affinity_hit_reports_only_matching_selected_target_and_source() {
        let targets = vec![target("p1", 0), target("p2", 0)];
        let state = RoutePolicyState::default();

        // 无亲和偏好时，选中任一目标都不报 affinity_hit。
        let no_affinity = RouteAttemptPolicy::new(
            "traffic_equalization",
            &targets,
            context(0),
            &RouteSchedulingSnapshot::default(),
            state.clone(),
        );
        assert_eq!(no_affinity.affinity_hit_for("p1:model"), None);
        assert_eq!(no_affinity.affinity_hit_for("p2:model"), None);

        // 会话亲和指向 p1:model：命中 p1 报 conversation_affinity，failover 到 p2 报 None。
        let mut conv_ctx = context(0);
        conv_ctx.conversation = Some(ConversationIdentity::PromptCacheKey("conv-1".into()));
        conv_ctx.conversation_affinity_target = Some("p1:model".into());
        let conv_policy = RouteAttemptPolicy::new(
            "traffic_equalization",
            &targets,
            conv_ctx,
            &RouteSchedulingSnapshot::default(),
            state.clone(),
        );
        assert_eq!(
            conv_policy.affinity_hit_for("p1:model"),
            Some("conversation_affinity")
        );
        assert_eq!(conv_policy.affinity_hit_for("p2:model"), None);

        // 缓存亲和指向 p2:model：命中 p2 报 cache_affinity，未命中 p1 报 None。
        let mut cache_ctx = context(0);
        cache_ctx.cache_affinity_target = Some("p2:model".into());
        let cache_policy = RouteAttemptPolicy::new(
            "traffic_equalization",
            &targets,
            cache_ctx,
            &RouteSchedulingSnapshot::default(),
            state,
        );
        assert_eq!(cache_policy.affinity_hit_for("p1:model"), None);
        assert_eq!(
            cache_policy.affinity_hit_for("p2:model"),
            Some("cache_affinity")
        );
    }
}
