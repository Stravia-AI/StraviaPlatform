//! Route Target selection assembly.
//!
//! `RouteSelector` is the single owner of the ADR-0034 input pipeline: it loads
//! every piece of selection evidence (Targets, Cache Affinity, Target
//! Continuation, usage/cost scheduling snapshot) and returns a
//! `RouteAttemptPolicy` that callers only drive. Callers never assemble
//! `RouteAttemptContext` themselves, so precedence cannot drift at call sites.

use std::collections::{HashMap, HashSet};
use std::sync::Arc;
use std::time::Duration;

use rust_decimal::prelude::ToPrimitive;
use stravia_runtime_contract::model_turn::ModelTurnError;
use stravia_runtime_contract::protocol::ir::request::MediaRoutingPlan;
use stravia_runtime_contract::protocol::ir::{AiRequest, CanonicalPrefixView};
use stravia_runtime_contract::{CancellationToken, Deadline, Principal};
use stravia_worker_contract::{
    ModelInstallState, ModelPurposeKind, NodePolicy, WorkerAdminState, WorkerCapability,
};
use tokio::time::Instant;

use crate::db::identity::TargetDestination;
use crate::db::models::{RouteConfig, RoutePurpose, TargetConfig};
use crate::interaction_observation::RunObserver;
use crate::plugin::manager::VendorPlugins;
use crate::rpm::runtime::WaitVersion;
use crate::rpm::{AdmissionError, RootRequest, TargetAdmission};
use crate::storage::DynStorage;
use crate::storage::pg18::routing_availability::RoutingAvailabilityIndex;
use stravia_worker::{
    WorkerEvent, WorkerModelRecord, WorkerModelSelectionPolicy, WorkerRuntimeConnectionState,
    WorkerRuntimeSnapshot, WorkerRuntimeView,
};

use super::cache_affinity::RouteAffinityStore;
use super::continuation::ContinuationLookup;
use super::selector::{
    ConversationIdentity, CooldownAttempts, PricingProbe, RouteAttemptContext, RouteAttemptPolicy,
    RoutePolicyState, RouteSchedulingSnapshot, TargetPricing, TargetSchedulingSnapshot,
    WorkerReservationSlot, WorkerTargetSchedulingState, conversation_identity,
    persisted_target_key, selected_target_key, target_key,
};

/// Why selection could not produce a policy.
#[derive(Debug)]
pub(crate) enum SelectionError {
    UnconfiguredRoute,
    /// Scheduling evidence (usage stats, provider-model cost join) failed to load.
    SchedulingEvidence(anyhow::Error),
    /// Eligibility filtering left the Route without any Target to attempt.
    NoEligibleTarget,
    ModelRoutingHold,
    /// No enabled image-output Target supports the requested number of references.
    ImageReferenceLimitExceeded {
        requested: usize,
        supported: usize,
    },
    /// No enabled image-output Target supports transparent image backgrounds.
    TransparentBackgroundUnsupported,
    /// Allowance suspension mixed with other eligibility exclusions.
    MixedAllowanceExclusions,
    AllowanceSuspended,
    /// ADR-0111: every eligible Target is excluded solely by provider account holds.
    AccountHeld,
    /// A fixed Media routing plan excluded every candidate Target.
    MediaPlanExhausted,
    /// Every eligible Target belongs to a provider vendor that already rejected
    /// this exact request as invalid.
    VendorRequestRejected,
    /// The exact request was previously blocked by an upstream content policy.
    ContentFiltered,
}

impl SelectionError {
    pub(crate) fn into_model_error(self) -> ModelTurnError {
        match self {
            Self::UnconfiguredRoute => ModelTurnError::new(
                "route_purpose_unconfigured",
                "Select and save a purpose to reconfigure this Route",
            ),
            Self::SchedulingEvidence(source) => ModelTurnError::new(
                "route_scheduling_unavailable",
                format!("Route scheduling snapshot is unavailable: {source}"),
            ),
            Self::ModelRoutingHold => {
                ModelTurnError::new("model_routing_hold", "Model routing is on hold")
            }
            Self::NoEligibleTarget => {
                ModelTurnError::new("model_unavailable", "Model has no eligible Target")
            }
            Self::ImageReferenceLimitExceeded {
                requested,
                supported,
            } => ModelTurnError::new(
                "reference_image_limit_exceeded",
                format!(
                    "No Target on this Route supports {requested} reference images (maximum: {supported})"
                ),
            ),
            Self::TransparentBackgroundUnsupported => ModelTurnError::new(
                "transparent_background_unsupported",
                "No Target on this Route supports transparent image background",
            ),
            Self::MixedAllowanceExclusions => crate::model_turn::mixed_allowance_exclusions_error(),
            Self::AllowanceSuspended => crate::model_turn::allowance_suspended_error(),
            Self::AccountHeld => crate::model_turn::account_held_error(),
            Self::MediaPlanExhausted => ModelTurnError::new(
                "input_modality_unsupported",
                "No eligible Target remains for the fixed Media routing plan",
            ),
            Self::ContentFiltered => ModelTurnError::new(
                "invalid_request",
                "This request was previously blocked by the upstream content policy.",
            ),
            Self::VendorRequestRejected => ModelTurnError::new(
                "invalid_request",
                "Request was rejected as invalid by all eligible provider vendors",
            ),
        }
    }
}

#[derive(Clone)]
struct ImageRouteRequirements {
    plugins: Arc<VendorPlugins>,
    reference_count: usize,
    requires_transparent_background: bool,
}

#[derive(Clone)]
pub(crate) struct RouteSelector {
    storage: DynStorage,
    cache_affinity: RouteAffinityStore,
    continuation: Arc<dyn ContinuationLookup>,
    policy_state: RoutePolicyState,
    /// Live currency snapshot shared with the Gateway; custom-currency price
    /// fields are converted into USD at this rate before deriving weights.
    custom_currency: Arc<arc_swap::ArcSwapOption<crate::pricing::CustomCurrency>>,
    worker_runtime_view: Option<Arc<dyn WorkerRuntimeView>>,
    image_requirements: Option<ImageRouteRequirements>,
}

#[derive(Default)]
struct TargetEligibility {
    pg18: Option<Arc<RoutingAvailabilityIndex>>,
    eligible: HashSet<String>,
    worker_targets: HashMap<String, WorkerTargetSchedulingState>,
    provider_model_aliases: HashMap<String, String>,
}

impl RouteSelector {
    pub(crate) fn new(
        storage: DynStorage,
        cache_affinity: RouteAffinityStore,
        continuation: Arc<dyn ContinuationLookup>,
        policy_state: RoutePolicyState,
        custom_currency: Arc<arc_swap::ArcSwapOption<crate::pricing::CustomCurrency>>,
    ) -> Self {
        Self {
            storage,
            cache_affinity,
            continuation,
            policy_state,
            custom_currency,
            worker_runtime_view: None,
            image_requirements: None,
        }
    }

    pub(crate) fn with_worker_runtime_view(
        mut self,
        worker_runtime_view: Arc<dyn WorkerRuntimeView>,
    ) -> Self {
        self.worker_runtime_view = Some(worker_runtime_view);
        self
    }

    pub(super) fn worker_runtime(&self, worker_id: &str) -> Option<WorkerRuntimeSnapshot> {
        self.worker_runtime_view
            .as_ref()?
            .worker_runtime_state(worker_id)
    }

    /// Apply live vendor image requirements (reference limit and transparent
    /// background capability) before priority, cooldown, and RPM selection.
    pub(crate) fn with_image_requirements(
        mut self,
        plugins: &Arc<VendorPlugins>,
        reference_count: usize,
        requires_transparent_background: bool,
    ) -> Self {
        self.image_requirements =
            (reference_count > 0 || requires_transparent_background).then(|| {
                ImageRouteRequirements {
                    plugins: Arc::clone(plugins),
                    reference_count,
                    requires_transparent_background,
                }
            });
        self
    }

    /// Check the same image eligibility used at dispatch before fetching or decoding images.
    pub(crate) async fn check_image_requirements(
        &self,
        route: &RouteConfig,
    ) -> Result<(), ModelTurnError> {
        if let Some(requirements) = &self.image_requirements {
            self.modality_eligible_targets(route, requirements.reference_count > 0)
                .await
                .map_err(SelectionError::into_model_error)?;
        }
        Ok(())
    }

    /// Assemble a ready-to-drive `RouteAttemptPolicy` for one request.
    ///
    /// ADR-0034 precedence is enforced by the produced policy: Target
    /// Continuation and Conversation/Cache Affinity enter as preferred targets,
    /// cooldown and health stay eligibility filters, and Target Priority + the
    /// route's scheduling strategy order the remainder.
    #[allow(clippy::too_many_arguments)]
    #[tracing::instrument(
        target = "stravia::perf",
        name = "router.select",
        skip_all,
        fields(status)
    )]
    pub(crate) async fn select(
        &self,
        principal: &Principal,
        route: &RouteConfig,
        prefix: &CanonicalPrefixView,
        media_plan: Option<&MediaRoutingPlan>,
        observer: Option<&RunObserver>,
        estimated_input_tokens: u64,
        cooldown: &CooldownAttempts,
        parent_target: &crate::router::GenerationParentTarget,
    ) -> Result<RouteAttemptPolicy, SelectionError> {
        if route.purpose == Some(RoutePurpose::WebSearch) {
            return Err(SelectionError::NoEligibleTarget);
        }
        let purpose = route.purpose.ok_or(SelectionError::UnconfiguredRoute)?;
        let request = prefix.request();
        let TargetEligibility {
            eligible,
            worker_targets,
            provider_model_aliases,
            pg18,
        } = self.modality_eligible_targets(route, false).await?;
        let conversation = (purpose == RoutePurpose::Inference)
            .then(|| conversation_identity(request))
            .flatten();
        let (conversation_affinity_target, conversation_affinity_from_continuation) =
            if let Some(identity) = &conversation {
                match self
                    .policy_state
                    .conversation_target(&principal.continuation_key(), &route.id, identity)
                    .await
                {
                    Some(target) => (Some(target), false),
                    None => match (identity, parent_target) {
                        (
                            ConversationIdentity::GenerationParent(_),
                            crate::router::GenerationParentTarget::Unresolved,
                        ) => (
                            self.continuation.preferred_target(principal, request).await,
                            true,
                        ),
                        (
                            ConversationIdentity::GenerationParent(id),
                            resolved @ crate::router::GenerationParentTarget::Resolved(_),
                        ) => (resolved.preferred_target(principal, id), true),
                        _ => (None, false),
                    },
                }
            } else {
                (None, false)
            };
        let cache_affinity_match = if purpose == RoutePurpose::Inference && conversation.is_none() {
            self.cache_affinity
                .preferred_target_match(principal, &route.id, prefix)
                .await
        } else {
            None
        };
        let cache_affinity_target = cache_affinity_match
            .as_ref()
            .map(|matched| matched.target_key.clone());
        let mut snapshot = self
            .scheduling_snapshot(&route.targets, observer, pg18)
            .await
            .map_err(SelectionError::SchedulingEvidence)?;
        snapshot.worker_targets = worker_targets;
        snapshot.provider_model_aliases = provider_model_aliases;
        let context = RouteAttemptContext {
            cooldown: cooldown.clone(),
            principal: principal.continuation_key(),
            route_id: route.id.clone().into(),
            purpose,
            conversation,
            conversation_affinity_target,
            conversation_affinity_from_continuation,
            cache_affinity_target,
            cache_affinity_match,
            estimated_uncached_input_tokens: if purpose == RoutePurpose::Inference {
                estimated_input_tokens
            } else {
                0
            },
            now_ms: self.policy_state.now_ms(),
            worker_reservation: WorkerReservationSlot::default(),
        };
        let mut policy = RouteAttemptPolicy::new(
            &route.balance,
            &route.targets,
            context,
            &snapshot,
            self.policy_state.clone(),
        );
        policy.retain(|target| eligible.contains(&selected_target_key(target)));
        // 计划耗尽只指计划与 Route 的可用 Target 无交集；冷却、凭据失效等健康过滤
        // 造成的空集是 Target 暂不可用，不能报成输入模态不被支持。
        let plan_overlaps_route = media_plan.is_none_or(|plan| {
            route.targets.iter().any(|target| {
                let key = persisted_target_key(target);
                target.enabled && eligible.contains(&key) && plan.target_keys.contains(&key)
            })
        });
        if let Some(plan) = media_plan {
            policy.retain(|target| plan.target_keys.contains(&selected_target_key(target)));
        }
        let rejected_vendors = match self
            .policy_state
            .request_rejection(principal, &route.id, prefix)
            .await
        {
            Some(super::vendor_rejection::RejectionScope::ContentFiltered) => {
                return Err(SelectionError::ContentFiltered);
            }
            Some(super::vendor_rejection::RejectionScope::Vendors(vendors)) => vendors,
            None => HashSet::new(),
        };
        let vendor_by_provider = if rejected_vendors.is_empty() {
            std::collections::HashMap::new()
        } else {
            self.provider_vendor_map(route, snapshot.pg18.as_deref())
                .await?
        };
        if !rejected_vendors.is_empty() {
            policy.retain(|target| {
                target
                    .provider_id()
                    .and_then(|provider_id| vendor_by_provider.get(provider_id.as_str()))
                    .and_then(Option::as_deref)
                    .is_none_or(|vendor| !rejected_vendors.contains(vendor))
            });
        }
        if policy.is_empty() {
            if !rejected_vendors.is_empty() {
                let mut any_vendor_rejected = false;
                let mut any_non_rejected = false;
                for target in route.targets.iter().filter(|target| {
                    let key = persisted_target_key(target);
                    target.enabled
                        && eligible.contains(&key)
                        && media_plan.is_none_or(|plan| plan.target_keys.contains(&key))
                }) {
                    let rejected = target
                        .provider_id()
                        .and_then(|provider_id| vendor_by_provider.get(provider_id.as_str()))
                        .and_then(Option::as_deref)
                        .is_some_and(|vendor| rejected_vendors.contains(vendor));
                    if rejected {
                        any_vendor_rejected = true;
                    } else {
                        any_non_rejected = true;
                    }
                }
                if any_vendor_rejected && !any_non_rejected {
                    return Err(SelectionError::VendorRequestRejected);
                }
            }
            let remaining_eligible = if rejected_vendors.is_empty() {
                eligible
            } else {
                route
                    .targets
                    .iter()
                    .filter(|target| {
                        let key = persisted_target_key(target);
                        target.enabled
                            && eligible.contains(&key)
                            && target
                                .provider_id()
                                .and_then(|provider_id| {
                                    vendor_by_provider.get(provider_id.as_str())
                                })
                                .and_then(Option::as_deref)
                                .is_none_or(|vendor| !rejected_vendors.contains(vendor))
                    })
                    .map(persisted_target_key)
                    .collect()
            };
            let error = self
                .empty_selection_error(route, &remaining_eligible, &snapshot)
                .await
                .map_err(SelectionError::SchedulingEvidence)?;
            return Err(match error {
                SelectionError::NoEligibleTarget if !plan_overlaps_route => {
                    SelectionError::MediaPlanExhausted
                }
                error => error,
            });
        }
        Ok(policy)
    }

    async fn provider_vendor_map(
        &self,
        route: &RouteConfig,
        pg18: Option<&RoutingAvailabilityIndex>,
    ) -> Result<std::collections::HashMap<String, Option<String>>, SelectionError> {
        let mut vendors = std::collections::HashMap::new();
        for target in route.targets.iter().filter(|target| target.enabled) {
            let Some(provider_id) = target.provider_id() else {
                continue;
            };
            let provider_id = provider_id.as_str();
            if vendors.contains_key(provider_id) {
                continue;
            }
            if let Some(index) = pg18 {
                vendors.insert(
                    provider_id.to_owned(),
                    super::vendor_rejection::normalize_vendor(index.vendor(provider_id)),
                );
                continue;
            }
            let vendor = self
                .storage
                .providers()
                .get(provider_id)
                .await
                .map_err(SelectionError::SchedulingEvidence)?
                .and_then(|provider| {
                    super::vendor_rejection::normalize_vendor(provider.vendor.as_deref())
                });
            vendors.insert(provider_id.to_owned(), vendor);
        }
        Ok(vendors)
    }

    async fn retain_non_excluded_vendors(
        &self,
        policy: &mut RouteAttemptPolicy,
        excluded_vendors: &HashSet<String>,
    ) {
        if excluded_vendors.is_empty() {
            return;
        }
        let mut vendor_by_provider = HashMap::new();
        let provider_ids: Vec<String> = policy
            .candidates()
            .filter_map(|candidate| candidate.provider_id().map(|id| id.to_string()))
            .collect();
        let pg18 = self.policy_state.availability_snapshot();
        for provider_id in provider_ids {
            if vendor_by_provider.contains_key(&provider_id) {
                continue;
            }
            if let Some(index) = &pg18 {
                let vendor = super::vendor_rejection::normalize_vendor(index.vendor(&provider_id));
                vendor_by_provider.insert(provider_id, vendor);
                continue;
            }
            let vendor = self
                .storage
                .providers()
                .get(&provider_id)
                .await
                .ok()
                .flatten()
                .and_then(|provider| {
                    super::vendor_rejection::normalize_vendor(provider.vendor.as_deref())
                });
            vendor_by_provider.insert(provider_id, vendor);
        }
        policy.retain(|candidate| {
            candidate
                .provider_id()
                .and_then(|provider_id| vendor_by_provider.get(provider_id.as_str()))
                .and_then(Option::as_deref)
                .is_none_or(|vendor| !excluded_vendors.contains(vendor))
        });
    }

    /// Assemble scheduling for an operation that has no generation history,
    /// continuation, or prompt-cache identity (for example full search, audio,
    /// or media generation). It uses the same Target eligibility, priority,
    /// cooldown, retry, and scheduling evidence as model turns.
    #[tracing::instrument(
        target = "stravia::perf",
        name = "router.select_independent",
        skip_all,
        fields(status)
    )]
    pub(crate) async fn select_independent(
        &self,
        principal: &Principal,
        route: &RouteConfig,
        estimated_input_tokens: u64,
        requires_image: bool,
        observer: Option<&RunObserver>,
        cooldown: &CooldownAttempts,
    ) -> Result<RouteAttemptPolicy, SelectionError> {
        let purpose = route.purpose.ok_or(SelectionError::UnconfiguredRoute)?;
        let TargetEligibility {
            eligible,
            worker_targets,
            provider_model_aliases,
            pg18,
        } = self
            .modality_eligible_targets(route, requires_image)
            .await?;
        let mut snapshot = self
            .scheduling_snapshot(&route.targets, observer, pg18)
            .await
            .map_err(SelectionError::SchedulingEvidence)?;
        snapshot.worker_targets = worker_targets;
        snapshot.provider_model_aliases = provider_model_aliases;
        let context = RouteAttemptContext {
            cooldown: cooldown.clone(),
            principal: principal.continuation_key(),
            route_id: route.id.clone().into(),
            purpose,
            conversation: None,
            conversation_affinity_target: None,
            conversation_affinity_from_continuation: false,
            cache_affinity_target: None,
            cache_affinity_match: None,
            estimated_uncached_input_tokens: if purpose == RoutePurpose::Inference {
                estimated_input_tokens
            } else {
                0
            },
            now_ms: self.policy_state.now_ms(),
            worker_reservation: WorkerReservationSlot::default(),
        };
        let mut policy = RouteAttemptPolicy::new(
            &route.balance,
            &route.targets,
            context,
            &snapshot,
            self.policy_state.clone(),
        );
        policy.retain(|target| eligible.contains(&selected_target_key(target)));
        if policy.is_empty() {
            return Err(self
                .empty_selection_error(route, &eligible, &snapshot)
                .await
                .map_err(SelectionError::SchedulingEvidence)?);
        }
        Ok(policy)
    }

    /// Unified Worker + RPM bounded wait-queue selector.
    ///
    /// - Fast failover (zero wait) when a busy Worker lacks `max_queue_wait_ms > 0`
    ///   and another idle eligible Target exists on the Route;
    /// - Enters instance-scoped bounded wait queue (default 30s or `max_queue_wait_ms`,
    ///   clamped by deadline + cancellation) when no idle Target exists or a higher-priority
    ///   Worker explicitly configures `max_queue_wait_ms > 0`;
    /// - Wakes all waiters on `WorkerRuntimeView` capacity/state notifications,
    ///   RPM config notifications, or cooldown recovery to avoid single-node deadlocks;
    /// - Returns `worker_slot_busy` on wait timeout and `worker_queue_full` when full.
    #[allow(clippy::too_many_arguments)]
    pub(crate) async fn select_with_worker_queue(
        &self,
        routes: &arc_swap::ArcSwap<crate::router::RouteCache>,
        rpm: &TargetAdmission,
        root: &RootRequest,
        principal: &Principal,
        route_id: &str,
        prefix: &CanonicalPrefixView,
        media_plan: Option<&MediaRoutingPlan>,
        observer: Option<&RunObserver>,
        estimated_input_tokens: u64,
        parent_target: &crate::router::GenerationParentTarget,
        excluded: &HashSet<String>,
        excluded_vendors: &HashSet<String>,
        cancellation: &CancellationToken,
        deadline: &Deadline,
    ) -> Result<RouteAttemptPolicy, ModelTurnError> {
        let mut queue_started: Option<Instant> = None;
        let mut preferred_started: Option<Instant> = None;
        let mut queue_guard: Option<crate::rpm::WorkerWaitSlotGuard> = None;
        loop {
            if cancellation.is_cancelled() {
                return Err(ModelTurnError::new("cancelled", "Request cancelled"));
            }
            if deadline.is_exceeded() {
                return Err(ModelTurnError::new(
                    "deadline_exceeded",
                    "Request deadline exceeded",
                ));
            }
            let rpm_version = rpm.version();
            let policy_version = self.policy_state.worker_release_version();
            let mut cap_rx = self
                .worker_runtime_view
                .as_ref()
                .map(|r| r.subscribe_capacity_changes());
            let mut ev_rx = self
                .worker_runtime_view
                .as_ref()
                .map(|r| r.subscribe_events());

            let route = {
                let guard = routes.load();
                guard
                    .get_by_id(route_id)
                    .filter(|route| route.is_enabled)
                    .cloned()
            }
            .ok_or_else(|| ModelTurnError::new("model_unavailable", "Route is unavailable"))?;

            let mut policy = self
                .select(
                    principal,
                    &route,
                    prefix,
                    media_plan,
                    observer,
                    estimated_input_tokens,
                    &root.cooldown,
                    parent_target,
                )
                .await
                .map_err(SelectionError::into_model_error)?;
            self.retain_non_excluded_vendors(&mut policy, excluded_vendors)
                .await;
            policy.retain_eligible(excluded);
            if policy.is_empty() {
                return Err(SelectionError::NoEligibleTarget.into_model_error());
            }

            let now = Instant::now();
            let preferred_rpm_remaining = rpm.preferred_rpm_wait_remaining(root, now);
            let dispatch = policy.inspect_worker_dispatch(
                |target| rpm.is_target_rpm_blocked(target, now),
                preferred_rpm_remaining,
                &route.targets,
                excluded,
                rpm.default_worker_wait_ms(),
            );

            if let Some(pref_rpm_at) = dispatch.preferred_rpm_wait_at {
                drop(queue_guard.take());
                if let Some(observer) = observer {
                    observer.commit_turn_start();
                }
                rpm.wait(
                    root,
                    pref_rpm_at,
                    true,
                    cancellation,
                    deadline,
                    WaitVersion::for_route(rpm_version, &route),
                )
                .await
                .map_err(|error| error.model_error())?;
                continue;
            }

            if dispatch.idle_count > 0 {
                if let Some(pref_wait_ms) = dispatch.preferred_busy_wait_ms {
                    let started = *preferred_started.get_or_insert(now);
                    let budget = Duration::from_millis(pref_wait_ms);
                    let elapsed = now.saturating_duration_since(started);
                    if elapsed < budget {
                        let until = started + budget;
                        self.wait_worker_queue_cycle(
                            rpm,
                            observer,
                            rpm_version,
                            policy_version,
                            &mut queue_guard,
                            &mut cap_rx,
                            &mut ev_rx,
                            until,
                            cancellation,
                            deadline,
                        )
                        .await?;
                        continue;
                    }
                }
                policy.retain_dispatchable_targets(|target| {
                    rpm.is_target_rpm_blocked(target, now).is_some()
                });
                if !policy.is_empty() {
                    return Ok(policy);
                }
            }

            if dispatch.any_busy_workers {
                let budget_ms = dispatch
                    .busy_wait_budget_ms
                    .unwrap_or_else(|| rpm.default_worker_wait_ms());
                let budget = Duration::from_millis(budget_ms);
                let started = *queue_started.get_or_insert(now);
                let elapsed = now.saturating_duration_since(started);
                if elapsed >= budget {
                    return Err(AdmissionError::WorkerSlotBusy.model_error());
                }
                let mut until = started + budget;
                if let Some(rpm_at) = dispatch.earliest_rpm_at {
                    until = until.min(rpm_at);
                }
                if let Some(cooldown_ms) = dispatch.earliest_cooldown_ms {
                    until = until.min(now + Duration::from_millis(cooldown_ms));
                }
                self.wait_worker_queue_cycle(
                    rpm,
                    observer,
                    rpm_version,
                    policy_version,
                    &mut queue_guard,
                    &mut cap_rx,
                    &mut ev_rx,
                    until,
                    cancellation,
                    deadline,
                )
                .await?;
                continue;
            }

            drop(queue_guard.take());
            if let Some(rpm_at) = dispatch.earliest_rpm_at {
                if let Some(observer) = observer {
                    observer.commit_turn_start();
                }
                rpm.wait(
                    root,
                    rpm_at,
                    false,
                    cancellation,
                    deadline,
                    WaitVersion::for_route(rpm_version, &route),
                )
                .await
                .map_err(|error| error.model_error())?;
                continue;
            }

            return Err(SelectionError::NoEligibleTarget.into_model_error());
        }
    }

    #[allow(clippy::too_many_arguments)]
    pub(crate) async fn select_independent_with_worker_queue(
        &self,
        routes: &arc_swap::ArcSwap<crate::router::RouteCache>,
        rpm: &TargetAdmission,
        root: &RootRequest,
        principal: &Principal,
        route_id: &str,
        estimated_input_tokens: u64,
        requires_image: bool,
        observer: Option<&RunObserver>,
        excluded: &HashSet<String>,
        excluded_vendors: &HashSet<String>,
        cancellation: &CancellationToken,
        deadline: &Deadline,
    ) -> Result<RouteAttemptPolicy, ModelTurnError> {
        let mut queue_started: Option<Instant> = None;
        let mut preferred_started: Option<Instant> = None;
        let mut queue_guard: Option<crate::rpm::WorkerWaitSlotGuard> = None;
        loop {
            if cancellation.is_cancelled() {
                return Err(ModelTurnError::new("cancelled", "Request cancelled"));
            }
            if deadline.is_exceeded() {
                return Err(ModelTurnError::new(
                    "deadline_exceeded",
                    "Request deadline exceeded",
                ));
            }
            let rpm_version = rpm.version();
            let policy_version = self.policy_state.worker_release_version();
            let mut cap_rx = self
                .worker_runtime_view
                .as_ref()
                .map(|r| r.subscribe_capacity_changes());
            let mut ev_rx = self
                .worker_runtime_view
                .as_ref()
                .map(|r| r.subscribe_events());

            let route = {
                let guard = routes.load();
                guard
                    .get_by_id(route_id)
                    .filter(|route| route.is_enabled)
                    .cloned()
            }
            .ok_or_else(|| ModelTurnError::new("model_unavailable", "Route is unavailable"))?;

            let mut policy = self
                .select_independent(
                    principal,
                    &route,
                    estimated_input_tokens,
                    requires_image,
                    observer,
                    &root.cooldown,
                )
                .await
                .map_err(SelectionError::into_model_error)?;
            self.retain_non_excluded_vendors(&mut policy, excluded_vendors)
                .await;
            policy.retain_eligible(excluded);
            if policy.is_empty() {
                return Err(SelectionError::NoEligibleTarget.into_model_error());
            }

            let now = Instant::now();
            let preferred_rpm_remaining = rpm.preferred_rpm_wait_remaining(root, now);
            let dispatch = policy.inspect_worker_dispatch(
                |target| rpm.is_target_rpm_blocked(target, now),
                preferred_rpm_remaining,
                &route.targets,
                excluded,
                rpm.default_worker_wait_ms(),
            );

            if let Some(pref_rpm_at) = dispatch.preferred_rpm_wait_at {
                drop(queue_guard.take());
                if let Some(observer) = observer {
                    observer.commit_turn_start();
                }
                rpm.wait(
                    root,
                    pref_rpm_at,
                    true,
                    cancellation,
                    deadline,
                    WaitVersion::for_route(rpm_version, &route),
                )
                .await
                .map_err(|error| error.model_error())?;
                continue;
            }

            if dispatch.idle_count > 0 {
                if let Some(pref_wait_ms) = dispatch.preferred_busy_wait_ms {
                    let started = *preferred_started.get_or_insert(now);
                    let budget = Duration::from_millis(pref_wait_ms);
                    let elapsed = now.saturating_duration_since(started);
                    if elapsed < budget {
                        let until = started + budget;
                        self.wait_worker_queue_cycle(
                            rpm,
                            observer,
                            rpm_version,
                            policy_version,
                            &mut queue_guard,
                            &mut cap_rx,
                            &mut ev_rx,
                            until,
                            cancellation,
                            deadline,
                        )
                        .await?;
                        continue;
                    }
                }
                #[cfg(feature = "test-support")]
                if route.purpose.is_some_and(RoutePurpose::is_text_retrieval) {
                    rpm.pause_text_at(crate::rpm::runtime::TextAdmissionPoint::Recheck)
                        .await;
                }
                policy.retain_dispatchable_targets(|target| {
                    rpm.is_target_rpm_blocked(target, now).is_some()
                });
                if !policy.is_empty() {
                    return Ok(policy);
                }
                // 文本目标从可派发变成全不可用：旧快照不含刚耗尽的 RPM 或槽位。
                // 用当前资格重新分类并走原等待预算，不能按旧快照推断无模型。
                if route.purpose.is_some_and(RoutePurpose::is_text_retrieval) {
                    continue;
                }
            }

            if dispatch.any_busy_workers {
                let budget_ms = dispatch
                    .busy_wait_budget_ms
                    .unwrap_or_else(|| rpm.default_worker_wait_ms());
                let budget = Duration::from_millis(budget_ms);
                let started = *queue_started.get_or_insert(now);
                let elapsed = now.saturating_duration_since(started);
                if elapsed >= budget {
                    return Err(AdmissionError::WorkerSlotBusy.model_error());
                }
                let mut until = started + budget;
                if let Some(rpm_at) = dispatch.earliest_rpm_at {
                    until = until.min(rpm_at);
                }
                if let Some(cooldown_ms) = dispatch.earliest_cooldown_ms {
                    until = until.min(now + Duration::from_millis(cooldown_ms));
                }
                self.wait_worker_queue_cycle(
                    rpm,
                    observer,
                    rpm_version,
                    policy_version,
                    &mut queue_guard,
                    &mut cap_rx,
                    &mut ev_rx,
                    until,
                    cancellation,
                    deadline,
                )
                .await?;
                continue;
            }

            drop(queue_guard.take());
            if let Some(rpm_at) = dispatch.earliest_rpm_at {
                if let Some(observer) = observer {
                    observer.commit_turn_start();
                }
                rpm.wait(
                    root,
                    rpm_at,
                    false,
                    cancellation,
                    deadline,
                    WaitVersion::for_route(rpm_version, &route),
                )
                .await
                .map_err(|error| error.model_error())?;
                continue;
            }

            return Err(SelectionError::NoEligibleTarget.into_model_error());
        }
    }

    #[allow(clippy::too_many_arguments)]
    async fn wait_worker_queue_cycle(
        &self,
        rpm: &TargetAdmission,
        observer: Option<&RunObserver>,
        rpm_version: u64,
        policy_version: u64,
        queue_guard: &mut Option<crate::rpm::WorkerWaitSlotGuard>,
        cap_rx: &mut Option<
            tokio::sync::broadcast::Receiver<stravia_worker::WorkerCapacityChanged>,
        >,
        ev_rx: &mut Option<tokio::sync::broadcast::Receiver<WorkerEvent>>,
        until: Instant,
        cancellation: &CancellationToken,
        deadline: &Deadline,
    ) -> Result<(), ModelTurnError> {
        let notified = rpm.changed_notify().notified();
        tokio::pin!(notified);
        notified.as_mut().enable();
        let policy_notified = self.policy_state.worker_release_notify().notified();
        tokio::pin!(policy_notified);
        policy_notified.as_mut().enable();
        if rpm.version() != rpm_version
            || self.policy_state.worker_release_version() != policy_version
        {
            return Ok(());
        }
        if queue_guard.is_none() {
            *queue_guard = Some(
                rpm.try_acquire_worker_wait_slot()
                    .map_err(|err| err.model_error())?,
            );
        }
        if let Some(observer) = observer {
            observer.commit_turn_start();
        }
        let wait_cap = async {
            match cap_rx.as_mut() {
                Some(rx) => loop {
                    match rx.recv().await {
                        Ok(_) | Err(tokio::sync::broadcast::error::RecvError::Lagged(_)) => {
                            return;
                        }
                        Err(tokio::sync::broadcast::error::RecvError::Closed) => {
                            std::future::pending::<()>().await
                        }
                    }
                },
                None => std::future::pending::<()>().await,
            }
        };
        let wait_ev = async {
            match ev_rx.as_mut() {
                Some(rx) => loop {
                    match rx.recv().await {
                        Ok(
                            WorkerEvent::WorkerState { .. }
                            | WorkerEvent::WorkerModelsChanged { .. },
                        )
                        | Err(tokio::sync::broadcast::error::RecvError::Lagged(_)) => return,
                        Ok(_) => continue,
                        Err(tokio::sync::broadcast::error::RecvError::Closed) => {
                            std::future::pending::<()>().await
                        }
                    }
                },
                None => std::future::pending::<()>().await,
            }
        };

        tokio::select! {
            biased;
            _ = cancellation.cancelled() => {
                return Err(ModelTurnError::new("cancelled", "Worker queue admission cancelled"));
            }
            () = deadline.wait() => {
                return Err(ModelTurnError::new("deadline_exceeded", "Worker queue admission deadline exceeded"));
            }
            () = notified => {}
            () = policy_notified => {}
            () = wait_cap => {}
            () = wait_ev => {}
            () = tokio::time::sleep_until(until) => {}
        }
        Ok(())
    }

    async fn modality_eligible_targets(
        &self,
        route: &RouteConfig,
        requires_image: bool,
    ) -> Result<TargetEligibility, SelectionError> {
        let purpose = route.purpose.ok_or(SelectionError::UnconfiguredRoute)?;
        // 资格、价格、暂停窗口与失败归因共用同一版，不跨 await 持有 ArcSwap Guard。
        let mut eligibility = TargetEligibility {
            pg18: self.policy_state.availability_snapshot(),
            ..Default::default()
        };
        let mut provider_state_by_id: HashMap<&str, (bool, Option<String>)> = HashMap::new();
        let space_id = if purpose.is_text_retrieval() {
            Some(
                self.storage
                    .routes()
                    .text_space_id(route.id.as_str())
                    .await
                    .map_err(SelectionError::SchedulingEvidence)?
                    .ok_or(SelectionError::NoEligibleTarget)?,
            )
        } else {
            None
        };
        let mut max_supported = 0;
        let mut any_transparent_supported = false;
        let mut worker_models_cache: HashMap<String, Vec<WorkerModelRecord>> = HashMap::new();
        let mut worker_records_cache: HashMap<String, Option<stravia_worker::WorkerRecord>> =
            HashMap::new();
        let mut worker_runtime_cache: HashMap<String, Option<WorkerRuntimeSnapshot>> =
            HashMap::new();

        for target in route.targets.iter().filter(|target| target.enabled) {
            let key = persisted_target_key(target);
            match &target.destination {
                TargetDestination::Model {
                    provider_id,
                    model_id,
                } => {
                    if purpose.is_text_retrieval() {
                        continue;
                    }
                    let loaded;
                    let model = if let Some(index) = &eligibility.pg18 {
                        index
                            .model(provider_id.as_str(), model_id.as_str())
                            .filter(|m| m.enabled)
                            .map(|m| (m.model_id.as_str(), &m.metadata))
                    } else {
                        loaded = self
                            .storage
                            .provider_models()
                            .find(provider_id.as_str(), model_id.as_str())
                            .await
                            .map_err(SelectionError::SchedulingEvidence)?;
                        loaded
                            .as_ref()
                            .filter(|m| m.effective_available())
                            .map(|m| (m.model_id.as_str(), &m.metadata))
                    };
                    if let Some((canonical, metadata)) = model.filter(|(_, metadata)| {
                        metadata.supports_route_purpose(purpose)
                            && (!requires_image
                                || metadata.modalities.as_ref().is_some_and(|modalities| {
                                    stravia_media::platform::supports_image(&modalities.input)
                                }))
                    }) {
                        if let Some(requirements) = &self.image_requirements {
                            let (is_enabled, vendor) =
                                match provider_state_by_id.entry(provider_id.as_str()) {
                                    std::collections::hash_map::Entry::Occupied(entry) => {
                                        entry.into_mut()
                                    }
                                    std::collections::hash_map::Entry::Vacant(entry) => {
                                        let id = provider_id.as_str();
                                        if let Some(index) = &eligibility.pg18 {
                                            entry.insert((
                                                index.enabled(id),
                                                index.vendor(id).map(str::to_owned),
                                            ))
                                        } else {
                                            let provider =
                                                self.storage
                                                    .providers()
                                                    .get(id)
                                                    .await
                                                    .map_err(SelectionError::SchedulingEvidence)?;
                                            entry.insert((
                                                provider.as_ref().is_none_or(|p| p.is_enabled),
                                                provider.and_then(|p| p.vendor),
                                            ))
                                        }
                                    }
                                };
                            if !*is_enabled {
                                continue;
                            }
                            let vendor = vendor
                                .as_deref()
                                .map(str::trim)
                                .filter(|id| !id.is_empty())
                                .ok_or_else(|| {
                                    SelectionError::SchedulingEvidence(anyhow::anyhow!(
                                        "Target Provider has no Vendor plugin"
                                    ))
                                })?;
                            if requirements.requires_transparent_background {
                                let supports_transparent = requirements
                                    .plugins
                                    .supports_transparent_image_background(vendor)
                                    .map_err(SelectionError::SchedulingEvidence)?;
                                if !supports_transparent {
                                    continue;
                                }
                                any_transparent_supported = true;
                            }
                            if requirements.reference_count > 0 {
                                let selector = metadata
                                    .extensions
                                    .get("selector")
                                    .and_then(serde_json::Value::as_str);
                                let max = requirements
                                    .plugins
                                    .max_image_references(vendor, model_id.as_str(), selector)
                                    .map_err(SelectionError::SchedulingEvidence)?;
                                max_supported = max_supported.max(max);
                                if requirements.reference_count > max {
                                    continue;
                                }
                            }
                        }
                        if canonical != model_id.as_str() {
                            eligibility
                                .provider_model_aliases
                                .insert(key.clone(), canonical.to_owned());
                        }
                        eligibility.eligible.insert(key);
                    }
                }
                TargetDestination::WorkerEngine {
                    worker_id,
                    engine_id,
                    model_id,
                } => {
                    if requires_image
                        || self
                            .image_requirements
                            .as_ref()
                            .is_some_and(|req| req.requires_transparent_background)
                    {
                        eligibility
                            .worker_targets
                            .insert(key, WorkerTargetSchedulingState::default());
                        continue;
                    }
                    let state = self
                        .evaluate_worker_target(
                            purpose,
                            space_id.as_deref(),
                            worker_id.as_str(),
                            engine_id.as_str(),
                            model_id.as_str(),
                            &mut worker_records_cache,
                            &mut worker_models_cache,
                            &mut worker_runtime_cache,
                        )
                        .await
                        .map_err(SelectionError::SchedulingEvidence)?;
                    if state.eligible {
                        eligibility.eligible.insert(key.clone());
                    }
                    eligibility.worker_targets.insert(key, state);
                }
            }
        }
        if let Some(requirements) = &self.image_requirements {
            if requirements.requires_transparent_background && !any_transparent_supported {
                return Err(SelectionError::TransparentBackgroundUnsupported);
            }
            if requirements.reference_count > 0 && requirements.reference_count > max_supported {
                return Err(SelectionError::ImageReferenceLimitExceeded {
                    requested: requirements.reference_count,
                    supported: max_supported,
                });
            }
        }
        Ok(eligibility)
    }

    #[allow(clippy::too_many_arguments)]
    async fn evaluate_worker_target(
        &self,
        purpose: RoutePurpose,
        space_id: Option<&str>,
        worker_id: &str,
        engine_id: &str,
        model_id: &str,
        worker_records_cache: &mut HashMap<String, Option<stravia_worker::WorkerRecord>>,
        worker_models_cache: &mut HashMap<String, Vec<WorkerModelRecord>>,
        worker_runtime_cache: &mut HashMap<String, Option<WorkerRuntimeSnapshot>>,
    ) -> anyhow::Result<WorkerTargetSchedulingState> {
        let Some((required_capability, _)) = worker_phase1_capability(purpose) else {
            return Ok(WorkerTargetSchedulingState::default());
        };
        let Some(registry) = &self.worker_runtime_view else {
            return Ok(WorkerTargetSchedulingState::default());
        };

        if !worker_records_cache.contains_key(worker_id) {
            let record = self.storage.workers().get_worker(worker_id).await?;
            worker_records_cache.insert(worker_id.to_owned(), record);
        }
        let Some(Some(worker_record)) = worker_records_cache.get(worker_id) else {
            return Ok(WorkerTargetSchedulingState::default());
        };
        if worker_record.admin_state != WorkerAdminState::Active {
            return Ok(WorkerTargetSchedulingState::default());
        }

        if !worker_runtime_cache.contains_key(worker_id) {
            let runtime = registry.worker_runtime_state(worker_id);
            worker_runtime_cache.insert(worker_id.to_owned(), runtime);
        }
        let Some(Some(runtime)) = worker_runtime_cache.get(worker_id) else {
            return Ok(WorkerTargetSchedulingState::default());
        };
        if runtime.connection_state != WorkerRuntimeConnectionState::Online {
            return Ok(WorkerTargetSchedulingState::default());
        }

        if !node_policy_allows_capability(&worker_record.node_policy, &required_capability) {
            return Ok(WorkerTargetSchedulingState::default());
        }
        if let Some(entitlement) = &runtime.entitlement
            && !node_policy_allows_capability(&entitlement.node_policy, &required_capability)
        {
            return Ok(WorkerTargetSchedulingState::default());
        }

        if !worker_models_cache.contains_key(worker_id) {
            let models = self
                .storage
                .workers()
                .list_worker_models(Some(worker_id), None)
                .await?;
            worker_models_cache.insert(worker_id.to_owned(), models);
        }
        let Some(db_models) = worker_models_cache.get(worker_id) else {
            return Ok(WorkerTargetSchedulingState::default());
        };
        let Some(db_model) = db_models
            .iter()
            .find(|m| m.engine_id == engine_id && m.model_id == model_id)
        else {
            return Ok(WorkerTargetSchedulingState::default());
        };
        if !worker_model_ready(Some(purpose), space_id, db_model, Some(runtime)) {
            return Ok(WorkerTargetSchedulingState::default());
        }

        let matching_slot = runtime
            .capability_slots
            .iter()
            .find(|slot| {
                slot.capability == required_capability
                    && slot
                        .engine_id
                        .as_ref()
                        .is_some_and(|id| id.as_str() == engine_id)
            })
            .or_else(|| {
                if purpose.is_text_retrieval() {
                    return None;
                }
                runtime
                    .capability_slots
                    .iter()
                    .find(|slot| slot.capability == required_capability && slot.engine_id.is_none())
            });
        let advertised = runtime
            .available_capabilities
            .contains(&required_capability);
        let capability_advertised = if purpose.is_text_retrieval() {
            advertised && matching_slot.is_some()
        } else {
            advertised || matching_slot.is_some()
        };
        if !capability_advertised {
            return Ok(WorkerTargetSchedulingState::default());
        }
        if let Some(slot) = matching_slot
            && slot.total_slots == 0
        {
            return Ok(WorkerTargetSchedulingState::default());
        }

        let (available_slots, warm_loaded) = matching_slot.map_or((0, false), |slot| {
            (
                slot.available_slots,
                slot.loaded_models
                    .iter()
                    .any(|loaded| loaded.as_str() == model_id),
            )
        });

        Ok(WorkerTargetSchedulingState {
            eligible: true,
            available_slots,
            warm_loaded,
            capacity_version: runtime.capacity_version,
        })
    }

    async fn empty_selection_error(
        &self,
        route: &RouteConfig,
        eligible: &HashSet<String>,
        snapshot: &RouteSchedulingSnapshot,
    ) -> anyhow::Result<SelectionError> {
        let mut any_routing_hold = false;
        let mut only_routing_holds = true;
        let mut any_paused = false;
        let mut any_unpaused = false;
        let mut any_held = false;
        let mut all_only_held = true;
        let now_unix_ms = chrono::Utc::now().timestamp_millis();
        for target in route
            .targets
            .iter()
            .filter(|target| target.enabled && eligible.contains(&persisted_target_key(target)))
        {
            let Some((provider_id, model)) = target.destination.as_provider() else {
                only_routing_holds = false;
                all_only_held = false;
                any_unpaused = true;
                if any_paused {
                    return Ok(SelectionError::MixedAllowanceExclusions);
                }
                continue;
            };
            let provider_id = provider_id.as_str();
            let key = target_key(provider_id, model.as_str());
            let state = snapshot.provider_eligibility(provider_id);
            let is_paused = state.suspended
                || snapshot.model_allowance_suspended(
                    &key,
                    provider_id,
                    model.as_str(),
                    now_unix_ms,
                );
            let is_held = state.account_held;
            let is_invalid = state.credential_invalid;
            let is_cooling = self
                .policy_state
                .target_status(&key)
                .cooldown_remaining_ms
                .is_some();
            let is_enabled = if snapshot.pg18.is_some() {
                state.enabled
            } else {
                self.storage
                    .providers()
                    .get(provider_id)
                    .await?
                    .is_some_and(|provider| provider.is_enabled)
            };

            let routing_hold = snapshot.model_routing_hold(&key, provider_id, model.as_str());
            any_routing_hold |= routing_hold;
            only_routing_holds &=
                routing_hold && is_enabled && !is_invalid && !is_held && !is_paused && !is_cooling;
            if is_held {
                any_held = true;
                if is_paused || is_invalid || is_cooling || !is_enabled {
                    all_only_held = false;
                }
            } else {
                all_only_held = false;
            }

            if !is_paused {
                if any_paused {
                    return Ok(SelectionError::MixedAllowanceExclusions);
                }
                any_unpaused = true;
                continue;
            }
            any_paused = true;
            if any_unpaused || is_held || is_invalid || is_cooling || !is_enabled {
                return Ok(SelectionError::MixedAllowanceExclusions);
            }
        }
        Ok(if only_routing_holds && any_routing_hold {
            SelectionError::ModelRoutingHold
        } else if any_paused {
            SelectionError::AllowanceSuspended
        } else if any_held && all_only_held {
            SelectionError::AccountHeld
        } else {
            SelectionError::NoEligibleTarget
        })
    }

    /// Usage statistics per target joined with provider-model prices, plus a
    /// default entry per configured Target so every candidate has a snapshot.
    async fn scheduling_snapshot(
        &self,
        targets: &[TargetConfig],
        observer: Option<&RunObserver>,
        pg18: Option<Arc<RoutingAvailabilityIndex>>,
    ) -> anyhow::Result<RouteSchedulingSnapshot> {
        let usage = self.storage.usage_stats().route_scheduling_snapshot().await;
        if usage.stale
            && let Some(observer) = observer
        {
            // 路由统计回退不是本次 Run 的观测丢失。刷新失败由快照缓存按次告警。
            tracing::debug!(
                run_id = observer.run_id(),
                "using stale route scheduling snapshot"
            );
        }
        let mut snapshot = RouteSchedulingSnapshot {
            pg18,
            model_routing_holds: self.policy_state.model_routing_holds.load_full(),
            targets: usage.targets,
            ..Default::default()
        };
        if snapshot.pg18.is_none() {
            let providers = self.storage.providers();
            (
                snapshot.credential_invalid_providers,
                snapshot.allowance_suspended_providers,
                snapshot.account_held_providers,
                snapshot.model_allowance_suspensions,
            ) = tokio::try_join!(
                providers.credential_invalid_provider_ids(),
                providers.allowance_suspended_provider_ids(),
                providers.account_held_provider_ids(),
                providers.model_allowance_suspensions(),
            )?;
        }
        let mut checked_providers = HashSet::new();
        for target in targets {
            let key = persisted_target_key(target);
            let index = snapshot
                .targets
                .iter()
                .position(|item| item.target_key == key)
                .unwrap_or_else(|| {
                    snapshot.targets.push(TargetSchedulingSnapshot {
                        target_key: key.clone(),
                        ..Default::default()
                    });
                    snapshot.targets.len() - 1
                });
            let Some((provider_id, model)) = target.destination.as_provider() else {
                continue;
            };
            let model = model.as_str();
            let provider_id = provider_id.as_str();
            if snapshot.pg18.is_none()
                && target.enabled
                && checked_providers.insert(provider_id)
                && self
                    .storage
                    .providers()
                    .get(provider_id)
                    .await?
                    .is_some_and(|provider| !provider.is_enabled)
            {
                snapshot.disabled_providers.insert(provider_id.to_owned());
            }
            let probe = if let Some(view) = &snapshot.pg18 {
                PricingProbe::Hit(view.model(provider_id, model).map(|m| TargetPricing {
                    cost: m.cost.clone(),
                }))
            } else {
                self.policy_state.pricing(provider_id, model)
            };
            let pricing = match probe {
                PricingProbe::Hit(pricing) => pricing,
                PricingProbe::Miss(generation) => {
                    let loaded = self
                        .storage
                        .provider_models()
                        .find(provider_id, model)
                        .await?
                        .and_then(|record| record.metadata.cost)
                        .map(|cost| TargetPricing {
                            cost: Some(Arc::new(cost)),
                        });
                    self.policy_state
                        .store_pricing(generation, provider_id, model, loaded.clone());
                    loaded
                }
            };
            let Some(pricing) = pricing else {
                continue;
            };
            let Some(cost) = pricing.cost else {
                continue;
            };
            // Custom-currency fields enter the USD ratio at the current rate;
            // the cached price itself stays as entered.
            let currency = self.custom_currency.load_full();
            let currency = currency.as_deref();
            let usd = |field| {
                cost.base_price_in_usd(field, currency)
                    .and_then(|value| value.to_f64())
            };
            let target_snapshot = &mut snapshot.targets[index];
            target_snapshot.cost_input = usd(crate::pricing::PriceField::Input);
            target_snapshot.cost_output = usd(crate::pricing::PriceField::Output);
            target_snapshot.cost_cache_read = usd(crate::pricing::PriceField::CacheRead);
            target_snapshot.cost_cache_write = usd(crate::pricing::PriceField::CacheWrite);
            target_snapshot.pricing = Some(cost);
        }
        Ok(snapshot)
    }
}

pub(crate) fn estimate_uncached_input_tokens(request: &AiRequest) -> u64 {
    struct CountBytes(u64);
    impl std::io::Write for CountBytes {
        fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
            self.0 = self.0.saturating_add(bytes.len() as u64);
            Ok(bytes.len())
        }

        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }

    // 独立 instructions 和工具定义同样占用模型上下文；不能只按短用户消息过滤。
    // 只累计序列化字节，避免为长系统提示词和工具 schema 再分配完整 JSON 缓冲。
    let mut count = CountBytes(0);
    serde_json::to_writer(
        &mut count,
        &(&request.items, &request.instructions, &request.tools),
    )
    .expect("canonical prompt fields serialize to an infallible byte counter");
    count.0.div_ceil(4)
}

/// 管理状态与调度共用的模型就绪判定，不包含槽位占用、冷却或排队。
/// 文本模型必须同时有冻结空间、协商成功的在线连接和与库存一致的实时快照。
pub fn worker_model_ready(
    purpose: Option<RoutePurpose>,
    space_id: Option<&str>,
    model: &WorkerModelRecord,
    runtime: Option<&WorkerRuntimeSnapshot>,
) -> bool {
    if model.install_state != ModelInstallState::Ready
        || model.selection_policy == WorkerModelSelectionPolicy::ForceDisabled
    {
        return false;
    }
    let online = runtime.filter(|snapshot| snapshot.connection_state.is_online());
    let live = online.and_then(|snapshot| {
        snapshot.models.iter().find(|m| {
            m.engine_id.as_str() == model.engine_id && m.model_id.as_str() == model.model_id
        })
    });
    if purpose.is_some_and(RoutePurpose::is_text_retrieval) {
        let Some(runtime) = online else {
            return false;
        };
        let Some(live) = live else {
            return false;
        };
        if !runtime
            .negotiated_protocol
            .as_ref()
            .is_some_and(|protocol| {
                protocol
                    .enabled_features
                    .iter()
                    .any(|feature| feature == stravia_worker_contract::FEATURE_TEXT_RETRIEVAL)
            })
            || live.install_state != ModelInstallState::Ready
        {
            return false;
        }
        let Some((actual, metadata)) =
            crate::db::models::worker_text_model(&model.engine_id, &model.capabilities)
        else {
            return false;
        };
        return Some(actual) == purpose
            && space_id == Some(metadata.space_id.as_str())
            && live.capabilities.text().as_ref() == Some(&metadata);
    }
    let required = purpose
        .and_then(worker_phase1_capability)
        .map(|(_, kind)| kind);
    let supports = |caps: &stravia_worker_contract::ModelCapabilityMetadata| {
        required
            .as_ref()
            .is_none_or(|kind| caps.supported_purposes.contains(kind))
    };
    supports(&model.capabilities)
        && (online.is_none_or(|snapshot| snapshot.models.is_empty())
            || live.is_some_and(|m| {
                m.install_state == ModelInstallState::Ready && supports(&m.capabilities)
            }))
}

fn worker_phase1_capability(purpose: RoutePurpose) -> Option<(WorkerCapability, ModelPurposeKind)> {
    match purpose {
        RoutePurpose::AudioSpeech => Some((WorkerCapability::Tts, ModelPurposeKind::AudioSpeech)),
        RoutePurpose::AudioTranscription => {
            Some((WorkerCapability::Stt, ModelPurposeKind::AudioTranscription))
        }
        RoutePurpose::Embedding => Some((WorkerCapability::Embedding, ModelPurposeKind::Embedding)),
        RoutePurpose::Rerank => Some((WorkerCapability::Rerank, ModelPurposeKind::Rerank)),
        RoutePurpose::Inference | RoutePurpose::ImageGeneration | RoutePurpose::WebSearch => None,
    }
}

fn node_policy_allows_capability(policy: &NodePolicy, capability: &WorkerCapability) -> bool {
    if policy.disabled_capabilities.contains(capability) {
        return false;
    }
    if let Some(allowed) = &policy.allowed_capabilities {
        return allowed.contains(capability);
    }
    true
}

#[cfg(test)]
mod tests {
    use async_trait::async_trait;
    use rust_decimal::Decimal;

    use super::*;
    use crate::db::models::{
        DEFAULT_FIRST_TOKEN_TIMEOUT_MS, DEFAULT_TARGET_COOLDOWN_MS, DEFAULT_TARGET_RETRY_BUDGET,
        TargetConfig,
    };
    use crate::provider_models::{
        ModelCost, ModelOperation, NewProviderModelRecord, PriceComponents, ProviderModelMetadata,
        ProviderModelMutation, ProviderModelPresence, ProviderModelReconciliation,
        ProviderModelRecord, ProviderModelSelectionPolicy, ProviderModelSourceKind, SnapshotState,
    };
    use crate::router::continuation::ContinuationTarget;
    use crate::router::selector::{
        AttemptFailureDisposition, AttemptFailureSignal, ConversationIdentity, RouteAttemptContext,
        TargetSchedulingSnapshot,
    };
    use crate::storage::MemoryStorage;
    use crate::storage::traits::{
        AdminIdentityStore, ApiKeyStore, AuthAccessStore, OAuthCredentialStore, ProviderModelStore,
        ProviderStore, RouteSchedulingUsage, RouteStore, SettingsStore, Storage, StorageBootstrap,
        UsageStatsStore,
    };
    use stravia_runtime_contract::protocol::ir::request::MediaRoutingMode;
    use stravia_runtime_contract::protocol::ir::{AiErrorKind, AiItem, MessageContent, Role};

    fn target(provider: &str, priority: i32) -> TargetConfig {
        TargetConfig {
            purpose_mismatch: false,
            route_purposes: Vec::new(),
            id: format!("target-{provider}").into(),
            model_id: "route".into(),
            destination: crate::db::identity::TargetDestination::Model {
                provider_id: provider.into(),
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

    fn route(targets: Vec<TargetConfig>) -> RouteConfig {
        RouteConfig {
            purpose: Some(crate::db::models::RoutePurpose::Inference),
            web_search_bound: false,
            id: "route-id".into(),
            model_id: "route".into(),
            display_name: None,
            balance: "traffic_equalization".into(),

            is_enabled: true,
            created_at: String::new(),
            supported_thinking_levels: Vec::new(),
            max_output_tokens: None,
            context_window: None,
            supports_image_input: false,
            supports_remote_compaction: false,
            targets,
            default_thinking_level: None,
            billing: None,
        }
    }

    fn user_item(text: &str) -> AiItem {
        AiItem {
            role: Role::User,
            content: MessageContent::Text(std::sync::Arc::new(text.into())),
            tool_calls: None,
            tool_call_id: None,
            meta: None,
        }
    }

    fn request() -> AiRequest {
        AiRequest::new("route", vec![user_item("hello")])
    }

    fn principal() -> Principal {
        Principal::new("test")
    }

    /// Continuation lookup returning a fixed preferred target.
    struct StaticContinuation(Option<String>);

    #[async_trait]
    impl ContinuationLookup for StaticContinuation {
        async fn preferred_target(
            &self,
            _principal: &Principal,
            _request: &AiRequest,
        ) -> Option<String> {
            self.0.clone()
        }

        async fn prepare(
            &self,
            _principal: &Principal,
            _target: ContinuationTarget<'_>,
            _parent: &crate::router::GenerationParentTarget,
            _request: &mut Arc<AiRequest>,
            _full_fallback: &mut Option<Arc<AiRequest>>,
        ) -> Option<String> {
            None
        }
    }

    fn prefix(request: &AiRequest) -> CanonicalPrefixView {
        CanonicalPrefixView::from_request(request.clone())
    }

    struct Fixture {
        storage: DynStorage,
        selector: RouteSelector,
        policy_state: RoutePolicyState,
        cache_affinity: RouteAffinityStore,
    }

    fn fixture(storage: DynStorage, continuation: Arc<dyn ContinuationLookup>) -> Fixture {
        let runtime_cache = crate::runtime_cache::RuntimeCache::local(1024 * 1024);
        let policy_state = RoutePolicyState::new(runtime_cache);
        let cache_affinity = policy_state.affinity().clone();
        Fixture {
            storage: storage.clone(),
            selector: RouteSelector::new(
                storage,
                cache_affinity.clone(),
                continuation,
                policy_state.clone(),
                Default::default(),
            ),
            policy_state,
            cache_affinity,
        }
    }

    fn memory() -> DynStorage {
        Arc::new(MemoryStorage::new(Vec::new(), Vec::new(), Vec::new()))
    }

    async fn register_targets(storage: &DynStorage, route: &RouteConfig) {
        let models = storage.provider_models();
        for target in &route.targets {
            let Some((provider_id, model_id)) = target.destination.as_provider() else {
                continue;
            };
            if models
                .get(provider_id.as_str(), model_id.as_str())
                .await
                .expect("fixture model lookup")
                .is_some()
            {
                continue;
            }
            let mutation = models
                .create(
                    NewProviderModelRecord {
                        provider_id: provider_id.clone().into(),
                        model_id: model_id.clone().into(),
                        source_kind: ProviderModelSourceKind::Manual,
                        snapshot_state: SnapshotState::Local,
                        source_metadata: None,
                        metadata_source_provider_id: None,
                        presence: ProviderModelPresence::Present,
                        selection_policy: ProviderModelSelectionPolicy::Auto,
                        metadata: ProviderModelMetadata {
                            operations: vec![ModelOperation::Infer, ModelOperation::WebSearch],
                            modalities: Some(crate::provider_models::ModelModalities::text_only()),
                            ..Default::default()
                        },
                    },
                    None,
                )
                .await
                .expect("register route target");
            assert!(matches!(mutation, ProviderModelMutation::Applied(_)));
        }
    }

    fn no_continuation() -> Arc<dyn ContinuationLookup> {
        Arc::new(StaticContinuation(None))
    }

    fn next_provider(policy: &mut RouteAttemptPolicy) -> Option<String> {
        policy
            .next_healthy()
            .and_then(|target| target.destination.into_parts())
            .map(|(provider, _)| provider.into())
    }

    /// Storage backed by `MemoryStorage` whose usage snapshot and provider-model
    /// lookup can be shaped per test.
    struct FixtureStorage {
        deny_routing_reads: bool,
        delegate: MemoryStorage,
        usage: FixtureUsageStats,
        models: FixtureProviderModels,
    }

    impl FixtureStorage {
        fn new() -> Self {
            let delegate = MemoryStorage::new(Vec::new(), Vec::new(), Vec::new());
            Self {
                deny_routing_reads: false,
                usage: FixtureUsageStats {
                    delegate: delegate.clone(),
                    snapshot: RouteSchedulingUsage::default(),
                },
                models: FixtureProviderModels {
                    delegate: delegate.clone(),
                    fail_find: false,
                },
                delegate,
            }
        }

        fn with_usage(mut self, snapshot: RouteSchedulingUsage) -> Self {
            self.usage.snapshot = snapshot;
            self
        }

        fn failing_provider_models(mut self) -> Self {
            self.models.fail_find = true;
            self
        }
    }

    struct FixtureUsageStats {
        delegate: MemoryStorage,
        snapshot: RouteSchedulingUsage,
    }

    #[async_trait]
    impl UsageStatsStore for FixtureUsageStats {
        async fn route_scheduling_snapshot(&self) -> RouteSchedulingUsage {
            self.snapshot.clone()
        }

        async fn stats_overview(
            &self,
            window: crate::db::models::StatsWindow,
            filter: crate::db::models::StatsFilter,
        ) -> anyhow::Result<crate::db::models::StatsOverview> {
            self.delegate.stats_overview(window, filter).await
        }

        async fn stats_series(
            &self,
            window: crate::db::models::StatsWindow,
            filter: crate::db::models::StatsFilter,
            bucket_ms: i64,
        ) -> anyhow::Result<Vec<crate::db::models::StatsSeries>> {
            self.delegate.stats_series(window, filter, bucket_ms).await
        }

        async fn stats_by_model(
            &self,
            window: crate::db::models::StatsWindow,
            filter: crate::db::models::StatsFilter,
        ) -> anyhow::Result<Vec<crate::db::models::ModelStats>> {
            self.delegate.stats_by_model(window, filter).await
        }

        async fn stats_upstream_models(
            &self,
            window: crate::db::models::StatsWindow,
            filter: crate::db::models::StatsFilter,
        ) -> anyhow::Result<Vec<crate::db::models::UpstreamModelBreakdownRow>> {
            self.delegate.stats_upstream_models(window, filter).await
        }

        async fn stats_by_provider(
            &self,
            window: crate::db::models::StatsWindow,
        ) -> anyhow::Result<Vec<crate::db::models::ProviderStats>> {
            self.delegate.stats_by_provider(window).await
        }

        async fn stats_by_worker(
            &self,
            window: crate::db::models::StatsWindow,
        ) -> anyhow::Result<Vec<crate::db::models::WorkerStats>> {
            self.delegate.stats_by_worker(window).await
        }

        async fn stats_by_api_key(
            &self,
            window: crate::db::models::StatsWindow,
            project_id: Option<&str>,
        ) -> anyhow::Result<Vec<crate::db::models::ApiKeyStats>> {
            self.delegate.stats_by_api_key(window, project_id).await
        }

        async fn stats_by_source(
            &self,
            window: crate::db::models::StatsWindow,
            project_id: Option<&str>,
        ) -> anyhow::Result<Vec<crate::db::models::UsageSourceStats>> {
            self.delegate.stats_by_source(window, project_id).await
        }

        async fn stats_by_project(
            &self,
            window: crate::db::models::StatsWindow,
        ) -> anyhow::Result<Vec<crate::db::models::ProjectStats>> {
            self.delegate.stats_by_project(window).await
        }
    }

    struct FixtureProviderModels {
        delegate: MemoryStorage,
        fail_find: bool,
    }

    #[async_trait]
    impl ProviderModelStore for FixtureProviderModels {
        async fn list_for_provider(
            &self,
            provider_id: &str,
        ) -> anyhow::Result<Vec<ProviderModelRecord>> {
            self.delegate.list_for_provider(provider_id).await
        }

        async fn get(
            &self,
            provider_id: &str,
            model_id: &str,
        ) -> anyhow::Result<Option<ProviderModelRecord>> {
            ProviderModelStore::get(&self.delegate, provider_id, model_id).await
        }

        async fn count_by_provider(
            &self,
        ) -> anyhow::Result<
            std::collections::HashMap<String, crate::provider_models::ProviderModelCounts>,
        > {
            ProviderModelStore::count_by_provider(&self.delegate).await
        }

        async fn available_model_ids_by_provider(
            &self,
        ) -> anyhow::Result<HashMap<String, HashSet<String>>> {
            self.delegate.available_model_ids_by_provider().await
        }

        async fn find(
            &self,
            provider_id: &str,
            model_id: &str,
        ) -> anyhow::Result<Option<ProviderModelRecord>> {
            if self.fail_find {
                anyhow::bail!("provider model lookup unavailable");
            }
            ProviderModelStore::find(&self.delegate, provider_id, model_id).await
        }

        async fn apply_reconciliation(
            &self,
            provider_id: &str,
            reconciliation: ProviderModelReconciliation,
            validate_map: &crate::provider_models::ProviderModelThinkingMapValidator<'_>,
        ) -> anyhow::Result<()> {
            self.delegate
                .apply_reconciliation(provider_id, reconciliation, validate_map)
                .await
        }

        async fn create(
            &self,
            input: NewProviderModelRecord,
            change_record: Option<crate::provider_models::ModelChangeRecord>,
        ) -> anyhow::Result<ProviderModelMutation> {
            ProviderModelStore::create(&self.delegate, input, change_record).await
        }

        async fn update_metadata(
            &self,
            provider_id: &str,
            model_id: &str,
            metadata: ProviderModelMetadata,
            snapshot_state: SnapshotState,
            expected_revision: i64,
        ) -> anyhow::Result<ProviderModelMutation> {
            ProviderModelStore::update_metadata(
                &self.delegate,
                provider_id,
                model_id,
                metadata,
                snapshot_state,
                expected_revision,
            )
            .await
        }

        async fn restore(
            &self,
            provider_id: &str,
            model_id: &str,
            input: crate::provider_models::RestoreProviderModel,
            validate_map: &crate::provider_models::ProviderModelThinkingMapValidator<'_>,
            before_commit: &(dyn Fn() -> anyhow::Result<()> + Send + Sync),
        ) -> anyhow::Result<crate::provider_models::ProviderModelRestore> {
            ProviderModelStore::restore(
                &self.delegate,
                provider_id,
                model_id,
                input,
                validate_map,
                before_commit,
            )
            .await
        }

        async fn update_selection_policy(
            &self,
            provider_id: &str,
            model_id: &str,
            policy: ProviderModelSelectionPolicy,
            expected_revision: i64,
            change_record: Option<crate::provider_models::ModelChangeRecord>,
        ) -> anyhow::Result<ProviderModelMutation> {
            ProviderModelStore::update_selection_policy(
                &self.delegate,
                provider_id,
                model_id,
                policy,
                expected_revision,
                change_record,
            )
            .await
        }

        async fn delete_manual(&self, provider_id: &str, model_id: &str) -> anyhow::Result<bool> {
            ProviderModelStore::delete_manual(&self.delegate, provider_id, model_id).await
        }

        async fn sync_state(
            &self,
            provider_id: &str,
        ) -> anyhow::Result<crate::provider_models::ProviderModelSyncState> {
            self.delegate.sync_state(provider_id).await
        }

        async fn set_automatic_sync(
            &self,
            provider_id: &str,
            enabled: bool,
        ) -> anyhow::Result<crate::provider_models::ProviderModelSyncState> {
            self.delegate.set_automatic_sync(provider_id, enabled).await
        }

        async fn save_sync_failure(
            &self,
            provider_id: &str,
            summary: crate::provider_models::ProviderModelSyncSummary,
            record: crate::provider_models::ModelChangeRecord,
        ) -> anyhow::Result<()> {
            self.delegate
                .save_sync_failure(provider_id, summary, record)
                .await
        }

        async fn list_changes(
            &self,
            query: crate::provider_models::ModelChangeQuery,
        ) -> anyhow::Result<crate::provider_models::ModelChangePage> {
            self.delegate.list_changes(query).await
        }

        async fn get_change(
            &self,
            id: &str,
        ) -> anyhow::Result<Option<crate::provider_models::ModelChangeRecord>> {
            self.delegate.get_change(id).await
        }

        async fn prune_changes(&self, before: &str) -> anyhow::Result<()> {
            self.delegate.prune_changes(before).await
        }
    }

    impl stravia_worker::WorkerStorage for FixtureStorage {
        fn settings(&self) -> &dyn SettingsStore {
            self.delegate.settings()
        }

        fn workers(&self) -> &dyn crate::storage::WorkerStore {
            self.delegate.workers()
        }
    }

    impl Storage for FixtureStorage {
        fn prompt_admissions(&self) -> std::sync::Arc<dyn crate::storage::PromptAdmissionStore> {
            self.delegate.prompt_admissions()
        }
        fn vendor_plugins(&self) -> &crate::plugin::PluginStore {
            self.delegate.vendor_plugins()
        }

        fn providers(&self) -> &dyn ProviderStore {
            assert!(!self.deny_routing_reads, "unexpected Provider query");
            self.delegate.providers()
        }

        fn web_providers(&self) -> Option<&dyn crate::storage::traits::WebProviderStore> {
            self.delegate.web_providers()
        }

        fn routes(&self) -> &dyn RouteStore {
            self.delegate.routes()
        }

        fn fingerprints(&self) -> &dyn crate::storage::FingerprintStore {
            self.delegate.fingerprints()
        }
        fn provider_models(&self) -> &dyn ProviderModelStore {
            assert!(!self.deny_routing_reads, "unexpected Provider Model query");
            &self.models
        }

        fn audio_transcript_derivatives(
            &self,
        ) -> &dyn crate::storage::AudioTranscriptDerivativeStore {
            self.delegate.audio_transcript_derivatives()
        }

        fn money(&self) -> &dyn crate::storage::traits::MoneyStore {
            self.delegate.money()
        }

        fn api_keys(&self) -> Option<&dyn ApiKeyStore> {
            self.delegate.api_keys()
        }

        fn auth(&self) -> Option<&dyn AuthAccessStore> {
            self.delegate.auth()
        }

        fn admin_identity(&self) -> Option<&dyn AdminIdentityStore> {
            self.delegate.admin_identity()
        }

        fn usage_stats(&self) -> &dyn UsageStatsStore {
            &self.usage
        }

        fn oauth_credentials(&self) -> &dyn OAuthCredentialStore {
            self.delegate.oauth_credentials()
        }

        fn bootstrap(&self) -> &dyn StorageBootstrap {
            self.delegate.bootstrap()
        }
    }

    #[tokio::test]
    async fn select_orders_targets_by_signed_priority() {
        let fixture = fixture(memory(), no_continuation());
        let route = route(vec![target("low", 0), target("high", 10)]);
        let mut policy = {
            register_targets(&fixture.storage, &route).await;
            fixture
                .selector
                .select(
                    &principal(),
                    &route,
                    &prefix(&request()),
                    None,
                    None,
                    estimate_uncached_input_tokens(&request()),
                    &CooldownAttempts::default(),
                    &crate::router::GenerationParentTarget::Unresolved,
                )
                .await
        }
        .expect("select");

        assert_eq!(next_provider(&mut policy).as_deref(), Some("high"));
        assert_eq!(next_provider(&mut policy).as_deref(), Some("low"));
    }

    #[tokio::test]
    async fn fingerprint_routing_hold_does_not_mask_cooldown() -> anyhow::Result<()> {
        let f = fixture(memory(), no_continuation());
        let p = f
            .storage
            .providers()
            .create(crate::db::models::CreateProviderRecord {
                name: "held".into(),
                vendor: Some("custom".into()),
                protocol: "openai-compatible".into(),
                base_url: "http://127.0.0.1:9".into(),
                preset_key: None,
                channel: Some("default".into()),
                models_source: None,
                static_models: None,
                api_key: String::new(),
                adapter_credentials: "{}".into(),
                vendor_options: "{}".into(),
                auth_mode: "apikey".into(),
                proxy_mode: "none".into(),
            })
            .await?;
        let route = route(vec![target(&p.id, 0)]);
        let key = persisted_target_key(&route.targets[0]);
        let eligible = HashSet::from([key.clone()]);
        let snapshot = RouteSchedulingSnapshot {
            model_routing_holds: Arc::new(crate::gateway::ModelRoutingHolds::from([(
                (p.id, "model".into()),
                crate::gateway::ModelRoutingHoldInfo {
                    kind: crate::gateway::ModelRoutingHoldKind::Temporary,
                    reason: "review".into(),
                    retry_at_unix_ms: None,
                },
            )])),
            ..Default::default()
        };
        let select = || {
            f.selector
                .empty_selection_error(&route, &eligible, &snapshot)
        };
        assert!(matches!(select().await?, SelectionError::ModelRoutingHold));
        f.policy_state
            .record_failure(&key, 0, 0, 60_000)
            .expect("cooldown recorded");
        assert!(matches!(select().await?, SelectionError::NoEligibleTarget));
        Ok(())
    }

    #[tokio::test]
    async fn disabled_and_cooling_targets_are_not_eligible() {
        let fixture = fixture(memory(), no_continuation());
        let mut cooling = target("cooling", 10);
        cooling.target_retry_budget = 0;
        let route = route(vec![cooling, target("healthy", 0)]);

        let mut first = {
            register_targets(&fixture.storage, &route).await;
            fixture
                .selector
                .select(
                    &principal(),
                    &route,
                    &prefix(&request()),
                    None,
                    None,
                    estimate_uncached_input_tokens(&request()),
                    &CooldownAttempts::default(),
                    &crate::router::GenerationParentTarget::Unresolved,
                )
                .await
        }
        .expect("first select");
        let failed = first.next_healthy().expect("cooling target selected first");
        assert_eq!(failed.provider_id().unwrap().as_str(), "cooling");
        assert_eq!(
            first.record_failure(
                &failed,
                AttemptFailureSignal {
                    kind: AiErrorKind::ServiceUnavailable,
                    client_output_committed: false,
                    retry_after: None,
                },
            ),
            AttemptFailureDisposition::TryNextTarget
        );
        drop(first);

        let mut second = {
            register_targets(&fixture.storage, &route).await;
            fixture
                .selector
                .select(
                    &principal(),
                    &route,
                    &prefix(&request()),
                    None,
                    None,
                    estimate_uncached_input_tokens(&request()),
                    &CooldownAttempts::default(),
                    &crate::router::GenerationParentTarget::Unresolved,
                )
                .await
        }
        .expect("second select");
        assert_eq!(next_provider(&mut second).as_deref(), Some("healthy"));
        assert_eq!(next_provider(&mut second), None);
    }

    #[tokio::test]
    async fn stored_conversation_affinity_is_preferred_over_priority() {
        let fixture = fixture(memory(), no_continuation());
        let mut request = request();
        request.parameters.cache.key = Some("chat-a".into());
        fixture
            .policy_state
            .record_success(
                &RouteAttemptContext {
                    cooldown: CooldownAttempts::default(),
                    principal: principal().continuation_key(),
                    route_id: "route-id".into(),
                    purpose: RoutePurpose::Inference,
                    conversation: Some(ConversationIdentity::PromptCacheKey("chat-a".into())),
                    conversation_affinity_target: None,
                    conversation_affinity_from_continuation: false,
                    cache_affinity_target: None,
                    cache_affinity_match: None,
                    estimated_uncached_input_tokens: 0,
                    now_ms: 0,
                    worker_reservation: WorkerReservationSlot::default(),
                },
                "affinity:model",
                0,
            )
            .await;
        let route = route(vec![target("primary", 10), target("affinity", 0)]);

        let mut policy = {
            register_targets(&fixture.storage, &route).await;
            fixture
                .selector
                .select(
                    &principal(),
                    &route,
                    &prefix(&request),
                    None,
                    None,
                    estimate_uncached_input_tokens(&request),
                    &CooldownAttempts::default(),
                    &crate::router::GenerationParentTarget::Unresolved,
                )
                .await
        }
        .expect("select");
        assert_eq!(next_provider(&mut policy).as_deref(), Some("affinity"));
    }

    #[tokio::test]
    async fn cache_affinity_applies_only_without_conversation_identity() {
        let fixture = fixture(memory(), no_continuation());
        let mut seeded = request();
        seeded
            .items
            .extend([AiItem::output_text("reply"), user_item("more")]);
        let seeded_prefix = prefix(&seeded);
        fixture
            .cache_affinity
            .record_success(&principal(), "route-id", &seeded_prefix, "affinity:model")
            .await;
        let route = route(vec![target("primary", 10), target("affinity", 0)]);

        let mut policy = {
            register_targets(&fixture.storage, &route).await;
            fixture
                .selector
                .select(
                    &principal(),
                    &route,
                    &seeded_prefix,
                    None,
                    None,
                    estimate_uncached_input_tokens(&seeded),
                    &CooldownAttempts::default(),
                    &crate::router::GenerationParentTarget::Unresolved,
                )
                .await
        }
        .expect("select");
        assert_eq!(next_provider(&mut policy).as_deref(), Some("affinity"));
        drop(policy);

        // A generation parent suppresses the hint even with identical cache controls.
        let mut identified = seeded;
        crate::router::stamp_previous_response_id(&mut identified, "parent");
        let identified_prefix = prefix(&identified);
        assert!(
            fixture
                .cache_affinity
                .preferred_target(&principal(), "route-id", &identified_prefix)
                .await
                .is_some()
        );
        let mut identified_policy = {
            register_targets(&fixture.storage, &route).await;
            fixture
                .selector
                .select(
                    &principal(),
                    &route,
                    &identified_prefix,
                    None,
                    None,
                    estimate_uncached_input_tokens(&identified),
                    &CooldownAttempts::default(),
                    &crate::router::GenerationParentTarget::Unresolved,
                )
                .await
        }
        .expect("select with conversation");
        assert_eq!(
            next_provider(&mut identified_policy).as_deref(),
            Some("primary")
        );
    }

    #[tokio::test]
    async fn parent_target_preference_does_not_apply_to_prompt_cache_identity() {
        let fixture = fixture(
            memory(),
            Arc::new(StaticContinuation(Some("continued:model".into()))),
        );
        let route = route(vec![target("primary", 10), target("continued", 0)]);
        let mut request = request();
        request.parameters.cache.key = Some("chat-c".into());
        let mut policy = {
            register_targets(&fixture.storage, &route).await;
            fixture
                .selector
                .select(
                    &principal(),
                    &route,
                    &prefix(&request),
                    None,
                    None,
                    estimate_uncached_input_tokens(&request),
                    &CooldownAttempts::default(),
                    &crate::router::GenerationParentTarget::Unresolved,
                )
                .await
        }
        .expect("select prompt-cache conversation");
        assert_eq!(next_provider(&mut policy).as_deref(), Some("primary"));
    }

    #[tokio::test]
    #[ignore = "requires PG 18"]
    async fn pg18_selection_uses_projection_without_provider_queries() -> anyhow::Result<()> {
        use crate::storage::pg18::{Pg18DomainStore, routing_availability::RoutingAvailability};
        let db = stravia_core_test_support::Pg18V2TestDb::open_from_env_or_local(&[]).await?;
        let pool = db.pool();
        sqlx::query("INSERT INTO providers(id,name,protocol,base_url,api_key) VALUES ('p','p','openai','https://example.invalid','')").execute(pool.primary()).await?;
        sqlx::query(r#"INSERT INTO provider_models(provider_id,model_id,source_kind,presence,metadata_json) VALUES ('p','v/Model','manual','present','{"modalities":{"input":["text"],"output":["text"]},"cost":{"input":2}}')"#).execute(pool.primary()).await?;
        let hub = Arc::new(pool.connect_notify_hub().await?);
        let projection = Arc::new(RoutingAvailability::attach(pool.clone(), &hub).await?);
        let mut storage = FixtureStorage::new();
        storage.deny_routing_reads = true;
        let fixture = fixture(Arc::new(storage), no_continuation());
        fixture
            .policy_state
            .attach_pg18_availability(projection.clone())?;
        let route = route(vec![target("p", 0)]);
        let choose = || async {
            fixture
                .selector
                .select_independent(
                    &principal(),
                    &route,
                    0,
                    false,
                    None,
                    &CooldownAttempts::default(),
                )
                .await
        };
        let store = Pg18DomainStore::new(pool.clone());
        let snapshot = fixture
            .selector
            .scheduling_snapshot(&route.targets, None, Some(projection.snapshot()))
            .await?;
        assert_eq!(snapshot.targets[0].cost_input, Some(2.0));
        assert_eq!(
            next_provider(&mut choose().await.expect("available")).as_deref(),
            Some("p")
        );
        // 模拟发出暂停证据的副本壁钟快于 DB；不能等到应用时间才开始排除。
        let now: chrono::DateTime<chrono::Utc> =
            sqlx::query_scalar("SELECT clock_timestamp() + interval '5 seconds'")
                .fetch_one(pool.primary())
                .await?;
        store
            .providers()
            .record_model_allowance_suspension(
                "p",
                "v/Model",
                now.timestamp_micros(),
                now.timestamp_millis() + 60_000,
            )
            .await?;
        tokio::time::timeout(std::time::Duration::from_millis(500), async {
            while !projection.snapshot().model_suspended("p", "v/Model") {
                tokio::task::yield_now().await;
            }
        })
        .await?;
        assert!(matches!(
            choose().await,
            Err(SelectionError::AllowanceSuspended)
        ));
        projection.shutdown().await?;
        projection.shutdown().await?;
        drop(fixture);
        Arc::into_inner(hub)
            .expect("listener released")
            .shutdown()
            .await;
        Ok(())
    }

    #[tokio::test]
    async fn independent_selection_carries_model_target_without_generation_hints() {
        let fixture = fixture(
            memory(),
            Arc::new(StaticContinuation(Some("continued:model".into()))),
        );
        let route = route(vec![target("research", 10), target("continued", 0)]);

        let mut policy = {
            register_targets(&fixture.storage, &route).await;
            fixture
                .selector
                .select_independent(
                    &principal(),
                    &route,
                    12_345,
                    false,
                    None,
                    &CooldownAttempts::default(),
                )
                .await
        }
        .expect("independent selection");
        let selected = policy.next_healthy().expect("Model Target");

        assert_eq!(selected.provider_id().unwrap().as_str(), "research");
        assert_eq!(selected.model().unwrap().as_str(), "model");
    }

    fn responses_request(items: Vec<AiItem>) -> AiRequest {
        let mut request = AiRequest::new("route", items);
        request.meta.source_protocol =
            Some(stravia_runtime_contract::protocol::ids::OPEN_RESPONSES_2026_04_24);
        request
    }

    fn source(provider: &str) -> crate::generation_chain::GenerationSource {
        crate::generation_chain::GenerationSource::Target(
            stravia_runtime_contract::thinking_provenance::ThinkingSource {
                namespace: format!("{provider}:model"),
                protocol: Some(
                    stravia_runtime_contract::protocol::ids::OPEN_RESPONSES_2026_04_24.into(),
                ),
                actual_model: "model".into(),
                target_id: format!("{provider}:model"),
                authority: None,
                issued: Vec::new(),
            },
        )
    }

    #[tokio::test]
    async fn resolved_explicit_discovered_and_native_parents_prefer_the_actual_final_target() {
        let chain = crate::generation_chain::test_chain().await;
        let owner = principal();
        let mut root = chain
            .begin(
                owner.clone(),
                responses_request(vec![user_item("question")]),
            )
            .await
            .expect("root");
        let mut intermediate =
            stravia_runtime_contract::protocol::ir::AiResponse::new("hidden", "model");
        intermediate.push_output_text("hidden answer");
        assert!(root.stage(&mut intermediate, &source("earlier"), None));
        let mut response =
            stravia_runtime_contract::protocol::ir::AiResponse::new("final", "model");
        response.push_output_text("answer");
        assert!(root.stage(&mut response, &source("continued"), None));
        root.persist().await.expect("delivered root");

        for mode in ["explicit", "discovered", "native"] {
            let mut request = if mode == "explicit" {
                responses_request(vec![user_item("follow-up")])
            } else {
                let mut items = vec![user_item("question")];
                items.extend(response.items.clone());
                if mode == "discovered" {
                    items.push(user_item("follow-up"));
                }
                responses_request(items)
            };
            if mode == "explicit" {
                crate::router::stamp_previous_response_id(&mut request, root.id());
            }
            let child = if mode == "native" {
                chain.begin_native_compaction(owner.clone(), request).await
            } else {
                chain.begin(owner.clone(), request).await
            }
            .expect("resolved parent");
            assert_eq!(child.parent_id(), Some(root.id()), "{mode}");
            let fixture = fixture(memory(), chain.continuation_lookup());
            let route = route(vec![
                target("primary", 10),
                target("earlier", 5),
                target("continued", 0),
            ]);
            let mut policy = {
                register_targets(&fixture.storage, &route).await;
                fixture
                    .selector
                    .select(
                        &owner,
                        &route,
                        &prefix(child.request()),
                        None,
                        None,
                        estimate_uncached_input_tokens(child.request()),
                        &CooldownAttempts::default(),
                        &child.parent_target(),
                    )
                    .await
            }
            .expect("select resolved parent");
            assert_eq!(
                next_provider(&mut policy).as_deref(),
                Some("continued"),
                "{mode}"
            );
        }

        let mut foreign = responses_request(vec![user_item("follow-up")]);
        crate::router::stamp_previous_response_id(&mut foreign, root.id());
        assert!(matches!(
            chain.begin(Principal::new("another-owner"), foreign).await,
            Err(crate::generation_chain::BeginError::PreviousResponseNotFound),
        ));
        let mut full_history = vec![user_item("question")];
        full_history.extend(response.items);
        full_history.push(user_item("follow-up"));
        let foreign = chain
            .begin(
                Principal::new("another-owner"),
                responses_request(full_history),
            )
            .await
            .expect("foreign history becomes a new root");
        assert_eq!(foreign.parent_id(), None);
        let fixture = fixture(memory(), chain.continuation_lookup());
        let route = route(vec![target("primary", 10), target("continued", 0)]);
        let mut policy = {
            register_targets(&fixture.storage, &route).await;
            fixture
                .selector
                .select(
                    &Principal::new("another-owner"),
                    &route,
                    &prefix(foreign.request()),
                    None,
                    None,
                    estimate_uncached_input_tokens(foreign.request()),
                    &CooldownAttempts::default(),
                    &foreign.parent_target(),
                )
                .await
        }
        .expect("select isolated principal");
        assert_eq!(next_provider(&mut policy).as_deref(), Some("primary"));
    }

    #[tokio::test]
    async fn parent_from_unknown_expiry_adapter_still_prefers_its_actual_target() {
        use stravia_runtime_contract::turn_chain::{
            TurnChainStore, TurnCommit, TurnCommitError, TurnNode, TurnNodeId, TurnNodeKind,
            TurnUnavailable,
        };

        // A supported custom store may use the trait's default unknown expiry
        // while its durable materialization still enforces real node validity.
        struct UnknownExpiryStore(crate::turn_chain::SqlTurnChainStore);

        #[async_trait]
        impl TurnChainStore for UnknownExpiryStore {
            async fn redaction_references(
                &self,
                principal: &Principal,
                id: &TurnNodeId,
            ) -> Result<Vec<String>, TurnUnavailable> {
                self.0.redaction_references(principal, id).await
            }

            async fn materialize(
                &self,
                principal: &Principal,
                kind: TurnNodeKind,
                id: &TurnNodeId,
            ) -> Result<Vec<TurnNode>, TurnUnavailable> {
                self.0.materialize(principal, kind, id).await
            }

            async fn commit(&self, commit: TurnCommit) -> Result<TurnNodeId, TurnCommitError> {
                self.0.commit(commit).await
            }

            async fn sweep_history(&self, now: i64) -> Result<u64, TurnUnavailable> {
                self.0.sweep_history(now).await
            }
        }

        let chain = crate::generation_chain::GenerationChain::from_turn_chain(
            Arc::new(UnknownExpiryStore(crate::turn_chain::test_store().await)),
            None,
            crate::runtime_cache::RuntimeCache::local(16 * 1024 * 1024),
            crate::history_retention::HistoryRetention::for_tests(),
        );
        let owner = principal();
        let mut root = chain
            .begin(
                owner.clone(),
                responses_request(vec![user_item("question")]),
            )
            .await
            .expect("root on custom store");
        let mut response =
            stravia_runtime_contract::protocol::ir::AiResponse::new("answer", "model");
        response.push_output_text("answer");
        assert!(root.stage(&mut response, &source("continued"), None));
        root.persist().await.expect("persist custom-store root");
        let mut request = responses_request(vec![user_item("follow-up")]);
        crate::router::stamp_previous_response_id(&mut request, root.id());
        let child = chain
            .begin(owner.clone(), request)
            .await
            .expect("custom-store parent");
        let fixture = fixture(memory(), chain.continuation_lookup());
        let route = route(vec![target("primary", 10), target("continued", 0)]);
        let mut policy = {
            register_targets(&fixture.storage, &route).await;
            fixture
                .selector
                .select(
                    &owner,
                    &route,
                    &prefix(child.request()),
                    None,
                    None,
                    estimate_uncached_input_tokens(child.request()),
                    &CooldownAttempts::default(),
                    &child.parent_target(),
                )
                .await
        }
        .expect("select custom-store continuation");
        assert_eq!(next_provider(&mut policy).as_deref(), Some("continued"));
    }

    #[tokio::test]
    async fn resolved_hook_parent_without_target_uses_normal_route_priority() {
        let chain = crate::generation_chain::test_chain().await;
        let owner = principal();
        let mut root = chain
            .begin(
                owner.clone(),
                responses_request(vec![user_item("question")]),
            )
            .await
            .expect("root");
        let mut response = stravia_runtime_contract::protocol::ir::AiResponse::new("hook", "model");
        response.push_output_text("Hook answer");
        assert!(root.stage(
            &mut response,
            &crate::generation_chain::GenerationSource::Hook {
                protocol: stravia_runtime_contract::protocol::ids::OPEN_RESPONSES_2026_04_24,
            },
            None
        ));
        root.persist().await.expect("Hook root");
        let mut request = responses_request(vec![user_item("follow-up")]);
        crate::router::stamp_previous_response_id(&mut request, root.id());
        let child = chain
            .begin(owner.clone(), request)
            .await
            .expect("Hook parent");
        // The resolved absence is authoritative even if an independent resolver
        // would provide a Target.
        let fixture = fixture(
            memory(),
            Arc::new(StaticContinuation(Some("continued:model".into()))),
        );
        let route = route(vec![target("primary", 10), target("continued", 0)]);
        let mut policy = {
            register_targets(&fixture.storage, &route).await;
            fixture
                .selector
                .select(
                    &owner,
                    &route,
                    &prefix(child.request()),
                    None,
                    None,
                    estimate_uncached_input_tokens(child.request()),
                    &CooldownAttempts::default(),
                    &child.parent_target(),
                )
                .await
        }
        .expect("select Hook continuation");
        assert_eq!(next_provider(&mut policy).as_deref(), Some("primary"));
    }

    #[tokio::test]
    async fn resolved_parent_evidence_cannot_revive_expired_mismatched_or_disabled_targets() {
        let mut request = request();
        crate::router::stamp_previous_response_id(&mut request, "actual-parent");
        for (parent_id, expires_at, enabled, present) in [
            ("actual-parent", std::time::Instant::now(), true, true),
            (
                "other-parent",
                std::time::Instant::now() + std::time::Duration::from_secs(60),
                true,
                true,
            ),
            (
                "actual-parent",
                std::time::Instant::now() + std::time::Duration::from_secs(60),
                false,
                true,
            ),
            (
                "actual-parent",
                std::time::Instant::now() + std::time::Duration::from_secs(60),
                true,
                false,
            ),
        ] {
            let fixture = fixture(
                memory(),
                Arc::new(StaticContinuation(Some("continued:model".into()))),
            );
            let mut targets = vec![target("primary", 10)];
            if present {
                let mut continued = target("continued", 0);
                continued.enabled = enabled;
                targets.push(continued);
            }
            let route = route(targets);
            let evidence = crate::router::GenerationParentTarget::route_evidence(
                &principal(),
                parent_id,
                "continued:model",
                expires_at,
            );
            let mut policy = {
                register_targets(&fixture.storage, &route).await;
                fixture
                    .selector
                    .select(
                        &principal(),
                        &route,
                        &prefix(&request),
                        None,
                        None,
                        estimate_uncached_input_tokens(&request),
                        &CooldownAttempts::default(),
                        &evidence,
                    )
                    .await
            }
            .expect("select without invalid preference");
            assert_eq!(next_provider(&mut policy).as_deref(), Some("primary"));
        }
    }

    #[tokio::test]
    async fn continuation_preferred_target_leads_the_attempt_order() {
        let fixture = fixture(
            memory(),
            Arc::new(StaticContinuation(Some("continued:model".into()))),
        );
        let mut request = request();
        crate::router::stamp_previous_response_id(&mut request, "parent-2");
        let route = route(vec![target("primary", 10), target("continued", 0)]);

        let mut policy = {
            register_targets(&fixture.storage, &route).await;
            fixture
                .selector
                .select(
                    &principal(),
                    &route,
                    &prefix(&request),
                    None,
                    None,
                    estimate_uncached_input_tokens(&request),
                    &CooldownAttempts::default(),
                    &crate::router::GenerationParentTarget::Unresolved,
                )
                .await
        }
        .expect("select");
        assert_eq!(next_provider(&mut policy).as_deref(), Some("continued"));
    }

    #[tokio::test]
    async fn media_plan_restricts_candidates_and_exhaustion_is_typed() {
        let fixture = fixture(memory(), no_continuation());
        let route = route(vec![target("native", 0), target("other", 0)]);
        let plan = MediaRoutingPlan {
            mode: MediaRoutingMode::Native,
            target_keys: vec!["native:model".into()],
            source_artifact_ids: Vec::new(),
        };

        let mut policy = {
            register_targets(&fixture.storage, &route).await;
            fixture
                .selector
                .select(
                    &principal(),
                    &route,
                    &prefix(&request()),
                    Some(&plan),
                    None,
                    estimate_uncached_input_tokens(&request()),
                    &CooldownAttempts::default(),
                    &crate::router::GenerationParentTarget::Unresolved,
                )
                .await
        }
        .expect("select");
        assert_eq!(next_provider(&mut policy).as_deref(), Some("native"));
        assert_eq!(next_provider(&mut policy), None);

        let empty_plan = MediaRoutingPlan {
            mode: MediaRoutingMode::Native,
            target_keys: vec!["missing:model".into()],
            source_artifact_ids: Vec::new(),
        };
        let error = {
            register_targets(&fixture.storage, &route).await;
            fixture
                .selector
                .select(
                    &principal(),
                    &route,
                    &prefix(&request()),
                    Some(&empty_plan),
                    None,
                    estimate_uncached_input_tokens(&request()),
                    &CooldownAttempts::default(),
                    &crate::router::GenerationParentTarget::Unresolved,
                )
                .await
        }
        .err()
        .expect("plan without candidates");
        assert!(matches!(error, SelectionError::MediaPlanExhausted));
    }

    #[tokio::test]
    async fn cooling_plan_targets_are_not_reported_as_media_plan_exhaustion() {
        let fixture = fixture(memory(), no_continuation());
        let mut first_target = target("first", 10);
        first_target.target_retry_budget = 0;
        let mut second_target = target("second", 0);
        second_target.target_retry_budget = 0;
        let route = route(vec![first_target, second_target]);
        let plan = MediaRoutingPlan {
            mode: MediaRoutingMode::Native,
            target_keys: vec!["first:model".into(), "second:model".into()],
            source_artifact_ids: Vec::new(),
        };
        register_targets(&fixture.storage, &route).await;
        let principal = principal();
        let request = request();
        let request_prefix = prefix(&request);
        let estimate = estimate_uncached_input_tokens(&request);
        let parent = crate::router::GenerationParentTarget::Unresolved;

        let mut policy = fixture
            .selector
            .select(
                &principal,
                &route,
                &request_prefix,
                Some(&plan),
                None,
                estimate,
                &CooldownAttempts::default(),
                &parent,
            )
            .await
            .expect("both plan targets are healthy");
        for _ in 0..2 {
            let failed = policy.next_healthy().expect("plan target");
            assert_eq!(
                policy.record_failure(
                    &failed,
                    AttemptFailureSignal {
                        kind: AiErrorKind::Timeout,
                        client_output_committed: false,
                        retry_after: None,
                    },
                ),
                AttemptFailureDisposition::TryNextTarget
            );
        }
        drop(policy);

        // 计划内 Target 全部冷却是健康问题，不是输入模态不被支持；新请求不继承冷却例外。
        let error = fixture
            .selector
            .select(
                &principal,
                &route,
                &request_prefix,
                Some(&plan),
                None,
                estimate,
                &CooldownAttempts::default(),
                &parent,
            )
            .await
            .err()
            .expect("every plan target is cooling");
        assert!(matches!(error, SelectionError::NoEligibleTarget));
    }

    #[tokio::test]
    async fn route_without_enabled_targets_is_a_typed_no_target_error() {
        let fixture = fixture(memory(), no_continuation());
        let mut disabled = target("disabled", 0);
        disabled.enabled = false;
        let route = route(vec![disabled]);

        let error = {
            register_targets(&fixture.storage, &route).await;
            fixture
                .selector
                .select(
                    &principal(),
                    &route,
                    &prefix(&request()),
                    None,
                    None,
                    estimate_uncached_input_tokens(&request()),
                    &CooldownAttempts::default(),
                    &crate::router::GenerationParentTarget::Unresolved,
                )
                .await
        }
        .err()
        .expect("no eligible target");
        assert!(matches!(error, SelectionError::NoEligibleTarget));
    }

    #[tokio::test]
    async fn provider_model_lookup_failure_is_a_typed_evidence_error() {
        let storage = Arc::new(FixtureStorage::new().failing_provider_models());
        let fixture = fixture(storage, no_continuation());
        let route = route(vec![target("a", 0)]);

        let error = {
            register_targets(&fixture.storage, &route).await;
            fixture
                .selector
                .select(
                    &principal(),
                    &route,
                    &prefix(&request()),
                    None,
                    None,
                    estimate_uncached_input_tokens(&request()),
                    &CooldownAttempts::default(),
                    &crate::router::GenerationParentTarget::Unresolved,
                )
                .await
        }
        .err()
        .expect("evidence failure");
        assert!(matches!(error, SelectionError::SchedulingEvidence(_)));
    }

    #[tokio::test]
    async fn usage_snapshot_drives_traffic_equalization_and_stays_usable_when_stale() {
        let storage = Arc::new(FixtureStorage::new().with_usage(RouteSchedulingUsage {
            stale: true,
            targets: vec![TargetSchedulingSnapshot {
                target_key: "busy:model".into(),
                input_tokens_1h: Some(1_000_000),
                ..Default::default()
            }],
        }));
        let fixture = fixture(storage, no_continuation());
        let route = route(vec![target("busy", 0), target("idle", 0)]);

        let mut policy = {
            register_targets(&fixture.storage, &route).await;
            fixture
                .selector
                .select(
                    &principal(),
                    &route,
                    &prefix(&request()),
                    None,
                    None,
                    estimate_uncached_input_tokens(&request()),
                    &CooldownAttempts::default(),
                    &crate::router::GenerationParentTarget::Unresolved,
                )
                .await
        }
        .expect("stale snapshot still selects");
        assert_eq!(next_provider(&mut policy).as_deref(), Some("idle"));
    }

    #[tokio::test]
    async fn provider_model_costs_feed_traffic_weights() {
        let storage = Arc::new(FixtureStorage::new().with_usage(RouteSchedulingUsage {
            stale: false,
            targets: vec![
                TargetSchedulingSnapshot {
                    target_key: "cache_read_heavy:model".into(),
                    input_tokens_1h: Some(1_000_000),
                    uncached_input_tokens_1h: Some(0),
                    cache_read_tokens_1h: Some(1_000_000),
                    ..Default::default()
                },
                TargetSchedulingSnapshot {
                    target_key: "output_heavy:model".into(),
                    output_tokens_1h: Some(100_000),
                    ..Default::default()
                },
            ],
        }));
        // Cache-read-heavy usage only outweighs output usage once the joined
        // cost ratio (cache_read/input = 50) replaces the default 0.1 weight.
        let cost = ModelCost {
            prices: PriceComponents {
                input: Some(Decimal::from(1)),
                output: Some(Decimal::from(1)),
                cache_read: Some(Decimal::from(50)),
                ..Default::default()
            },
            ..Default::default()
        };
        for provider in ["cache_read_heavy", "output_heavy"] {
            let applied = storage
                .provider_models()
                .create(
                    NewProviderModelRecord {
                        provider_id: provider.into(),
                        model_id: "model".into(),
                        source_kind: ProviderModelSourceKind::Discovered,
                        snapshot_state: SnapshotState::Imported {
                            source: crate::provider_models::SourceStamp::Discovery,
                            pinned: std::collections::BTreeSet::new(),
                        },
                        source_metadata: None,
                        metadata_source_provider_id: None,
                        presence: ProviderModelPresence::Present,
                        selection_policy: ProviderModelSelectionPolicy::Auto,
                        metadata: ProviderModelMetadata {
                            cost: Some(cost.clone()),
                            operations: vec![ModelOperation::Infer],
                            modalities: Some(crate::provider_models::ModelModalities::text_only()),
                            ..Default::default()
                        },
                    },
                    None,
                )
                .await
                .expect("provider model created");
            assert!(matches!(applied, ProviderModelMutation::Applied(_)));
        }
        let fixture = fixture(storage, no_continuation());
        let route = route(vec![
            target("cache_read_heavy", 0),
            target("output_heavy", 0),
        ]);

        let mut policy = {
            register_targets(&fixture.storage, &route).await;
            fixture
                .selector
                .select(
                    &principal(),
                    &route,
                    &prefix(&request()),
                    None,
                    None,
                    estimate_uncached_input_tokens(&request()),
                    &CooldownAttempts::default(),
                    &crate::router::GenerationParentTarget::Unresolved,
                )
                .await
        }
        .expect("select");
        assert_eq!(next_provider(&mut policy).as_deref(), Some("output_heavy"));
    }

    fn priced_model(provider_id: &str, input: u64, output: u64) -> NewProviderModelRecord {
        NewProviderModelRecord {
            provider_id: provider_id.into(),
            model_id: "model".into(),
            source_kind: ProviderModelSourceKind::Manual,
            snapshot_state: SnapshotState::Local,
            source_metadata: None,
            metadata_source_provider_id: None,
            presence: ProviderModelPresence::Present,
            selection_policy: ProviderModelSelectionPolicy::Auto,
            metadata: ProviderModelMetadata {
                cost: Some(ModelCost {
                    prices: PriceComponents {
                        input: Some(Decimal::from(input)),
                        output: Some(Decimal::from(output)),
                        ..Default::default()
                    },
                    ..Default::default()
                }),
                ..Default::default()
            },
        }
    }

    async fn snapshot_costs(
        fixture: &Fixture,
        route: &RouteConfig,
    ) -> Vec<(String, Option<f64>, Option<f64>)> {
        fixture
            .selector
            .scheduling_snapshot(&route.targets, None, None)
            .await
            .expect("snapshot")
            .targets
            .iter()
            .map(|target| {
                (
                    target.target_key.clone(),
                    target.cost_input,
                    target.cost_output,
                )
            })
            .collect()
    }

    #[tokio::test]
    async fn pricing_cache_serves_until_invalidation_boundary() {
        let storage = Arc::new(FixtureStorage::new());
        let fixture = fixture(storage.clone(), no_continuation());
        let route = route(vec![target("p", 0)]);
        let models = storage.provider_models();

        // Negative result is cached: no write has happened yet.
        let costs = snapshot_costs(&fixture, &route).await;
        assert_eq!(costs, vec![("p:model".to_string(), None, None)]);
        let applied = models
            .create(priced_model("p", 1, 2), None)
            .await
            .expect("create");
        assert!(matches!(applied, ProviderModelMutation::Applied(_)));

        // The write's invalidation has not landed, so the cached negative
        // answer still serves.
        let costs = snapshot_costs(&fixture, &route).await;
        assert_eq!(costs, vec![("p:model".to_string(), None, None)]);

        fixture.policy_state.clear_pricing();
        let costs = snapshot_costs(&fixture, &route).await;
        assert_eq!(costs, vec![("p:model".to_string(), Some(1.0), Some(2.0))]);

        // A price update writes through storage but stays invisible until the
        // invalidation boundary clears the shared cache.
        let record = models.get("p", "model").await.unwrap().unwrap();
        let mut updated = priced_model("p", 7, 9);
        updated.metadata.provider = record.metadata.provider.clone();
        models
            .update_metadata(
                "p",
                "model",
                updated.metadata,
                record.snapshot_state.clone(),
                record.revision,
            )
            .await
            .expect("update_metadata");
        let costs = snapshot_costs(&fixture, &route).await;
        assert_eq!(costs, vec![("p:model".to_string(), Some(1.0), Some(2.0))]);
        fixture.policy_state.clear_pricing();
        let costs = snapshot_costs(&fixture, &route).await;
        assert_eq!(costs, vec![("p:model".to_string(), Some(7.0), Some(9.0))]);

        // Deleting the manual record takes effect at the same boundary.
        assert!(models.delete_manual("p", "model").await.unwrap());
        fixture.policy_state.clear_pricing();
        let costs = snapshot_costs(&fixture, &route).await;
        assert_eq!(costs, vec![("p:model".to_string(), None, None)]);
    }

    /// Real `AdminService` writes must drop this Gateway's pricing cache before
    /// returning, so the next selection observes the new price state without
    /// waiting for the config epoch poll.
    #[tokio::test]
    async fn admin_provider_model_writes_invalidate_pricing_immediately() {
        use crate::config::GatewayConfig;
        use crate::db::models::{CreateProvider, ProviderCredentialInput, ProviderSourceInput};
        use crate::provider_models::{CreateManualProviderModel, UpdateProviderModel};

        let data_dir = tempfile::tempdir().expect("data dir");
        let gateway = crate::Gateway::from_storage(
            GatewayConfig {
                data_dir: data_dir.path().to_path_buf(),
                ..GatewayConfig::default()
            },
            Arc::new(MemoryStorage::new(Vec::new(), Vec::new(), Vec::new())),
        )
        .await
        .expect("gateway");
        let provider = gateway
            .admin()
            .create_provider(CreateProvider {
                name: Some("Pricing Provider".into()),
                source: ProviderSourceInput::Custom {
                    vendor: "custom".into(),
                    channel: "default".into(),
                    protocol: Some("openai-compatible".into()),
                    base_url: "http://127.0.0.1:9".into(),
                    models_source: None,
                    static_models: None,
                },
                credential: ProviderCredentialInput::None,
                vendor_options: Default::default(),
                proxy_mode: "none".into(),
            })
            .await
            .expect("provider");
        let selector = RouteSelector::new(
            gateway.storage.clone(),
            RouteAffinityStore::default(),
            no_continuation(),
            gateway.route_policy_state.clone(),
            gateway.custom_currency.clone(),
        );
        let route = route(vec![target(&provider.id, 0)]);
        let key = format!("{}:model", provider.id);
        let costs = |snapshot: RouteSchedulingSnapshot| {
            snapshot
                .targets
                .iter()
                .find(|target| target.target_key == key)
                .map(|target| (target.cost_input, target.cost_output))
        };

        // The unknown model is probed once and cached as a negative entry.
        let snapshot = selector
            .scheduling_snapshot(&route.targets, None, None)
            .await
            .expect("snapshot");
        assert_eq!(costs(snapshot), Some((None, None)));

        gateway
            .admin()
            .create_manual_provider_model(
                &provider.id,
                "model",
                CreateManualProviderModel {
                    template_id: None,
                    metadata: serde_json::json!({
                        "id": "model",
                        "cost": { "input": 1.5, "output": 3.0 }
                    }),
                },
            )
            .await
            .expect("create manual model");
        let snapshot = selector
            .scheduling_snapshot(&route.targets, None, None)
            .await
            .expect("snapshot after create");
        assert_eq!(costs(snapshot), Some((Some(1.5), Some(3.0))));

        let detail = gateway
            .admin()
            .get_provider_model(&provider.id, "model")
            .await
            .expect("detail");
        gateway
            .admin()
            .update_provider_model(
                &provider.id,
                "model",
                UpdateProviderModel {
                    changes: std::collections::BTreeMap::from([
                        (
                            "cost.input".to_string(),
                            serde_json::json!({"amount": "4.0", "currency": "usd"}),
                        ),
                        (
                            "cost.output".to_string(),
                            serde_json::json!({"amount": "8.0", "currency": "usd"}),
                        ),
                    ]),
                    revision: detail.revision,
                },
            )
            .await
            .expect("update model");
        let snapshot = selector
            .scheduling_snapshot(&route.targets, None, None)
            .await
            .expect("snapshot after update");
        assert_eq!(costs(snapshot), Some((Some(4.0), Some(8.0))));

        gateway
            .admin()
            .delete_manual_provider_model(&provider.id, "model")
            .await
            .expect("delete model");
        let snapshot = selector
            .scheduling_snapshot(&route.targets, None, None)
            .await
            .expect("snapshot after delete");
        assert_eq!(costs(snapshot), Some((None, None)));

        gateway.shutdown().await;
    }

    struct StubWorkerRuntimeView {
        snapshots: parking_lot::RwLock<HashMap<String, WorkerRuntimeSnapshot>>,
        events_tx: tokio::sync::broadcast::Sender<WorkerEvent>,
        capacity_tx: tokio::sync::broadcast::Sender<stravia_worker::WorkerCapacityChanged>,
    }

    impl StubWorkerRuntimeView {
        fn new() -> Self {
            let (events_tx, _) = tokio::sync::broadcast::channel(64);
            let (capacity_tx, _) = tokio::sync::broadcast::channel(64);
            Self {
                snapshots: parking_lot::RwLock::new(HashMap::new()),
                events_tx,
                capacity_tx,
            }
        }

        fn upsert_snapshot(&self, snapshot: WorkerRuntimeSnapshot) {
            self.snapshots
                .write()
                .insert(snapshot.worker_id.clone(), snapshot);
        }

        fn update_slots(
            &self,
            worker_id: &str,
            available_slots: u32,
            total_slots: u32,
            capability: WorkerCapability,
            engine_id: &str,
        ) {
            let (slots, avail) = {
                let mut guard = self.snapshots.write();
                let snap = guard.get_mut(worker_id).expect("worker snapshot");
                snap.capability_slots = vec![stravia_worker_contract::CapabilitySlot {
                    capability,
                    engine_id: Some(stravia_worker_contract::WorkerEngineId::new(engine_id)),
                    total_slots,
                    used_slots: total_slots.saturating_sub(available_slots),
                    available_slots,
                    loaded_models: Vec::new(),
                }];
                snap.capacity_version = snap.capacity_version.wrapping_add(1);
                (
                    snap.capability_slots.clone(),
                    snap.available_capabilities.clone(),
                )
            };
            let _ = self
                .capacity_tx
                .send(stravia_worker::WorkerCapacityChanged {
                    worker_id: worker_id.to_owned(),
                    connection_state: WorkerRuntimeConnectionState::Online,
                    capability_slots: slots,
                    available_capabilities: avail,
                    timestamp_ms: 1_000,
                });
        }
    }

    impl WorkerRuntimeView for StubWorkerRuntimeView {
        fn worker_runtime_state(&self, worker_id: &str) -> Option<WorkerRuntimeSnapshot> {
            self.snapshots.read().get(worker_id).cloned()
        }

        fn list_runtime_states(&self) -> Vec<WorkerRuntimeSnapshot> {
            self.snapshots.read().values().cloned().collect()
        }

        fn subscribe_events(&self) -> tokio::sync::broadcast::Receiver<WorkerEvent> {
            self.events_tx.subscribe()
        }

        fn subscribe_capacity_changes(
            &self,
        ) -> tokio::sync::broadcast::Receiver<stravia_worker::WorkerCapacityChanged> {
            self.capacity_tx.subscribe()
        }
    }

    fn worker_target(
        worker_id: &str,
        engine_id: &str,
        model_id: &str,
        priority: i32,
        max_queue_wait_ms: Option<u64>,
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
            max_queue_wait_ms,
            created_at: String::new(),
            config_mode: crate::db::models::TargetConfigMode::Shared,
            thinking_level_map: Vec::new(),
            model_name: None,
        }
    }

    fn audio_route(purpose: RoutePurpose, targets: Vec<TargetConfig>) -> RouteConfig {
        let mut r = route(targets);
        r.purpose = Some(purpose);
        r
    }

    fn online_snapshot(
        worker_id: &str,
        capability: WorkerCapability,
        engine_id: &str,
        model_id: &str,
        purpose: ModelPurposeKind,
        available_slots: u32,
        total_slots: u32,
    ) -> WorkerRuntimeSnapshot {
        WorkerRuntimeSnapshot {
            worker_id: worker_id.to_owned(),
            connection_state: WorkerRuntimeConnectionState::Online,
            connection_epoch: None,
            runtime_id: None,
            worker_software_version: Some("1.0.0".to_owned()),
            negotiated_protocol: None,
            entitlement: Some(stravia_worker_contract::EffectiveEntitlementBundle {
                generation: 1,
                node_policy: NodePolicy::default(),
                official_grant: None,
            }),
            hardware_snapshot: None,
            runtime_snapshot: None,
            models: vec![stravia_worker_contract::WorkerModelSnapshot {
                engine_id: stravia_worker_contract::WorkerEngineId::new(engine_id),
                model_id: stravia_worker_contract::WorkerModelId::new(model_id),
                install_state: ModelInstallState::Ready,
                capabilities: stravia_worker_contract::ModelCapabilityMetadata {
                    supported_purposes: vec![purpose],
                    ..Default::default()
                },
                disk_bytes: 1024,
                shared_blob_bytes: None,
                source: None,
            }],
            capability_slots: vec![stravia_worker_contract::CapabilitySlot {
                capability: capability.clone(),
                engine_id: Some(stravia_worker_contract::WorkerEngineId::new(engine_id)),
                total_slots,
                used_slots: total_slots.saturating_sub(available_slots),
                available_slots,
                loaded_models: Vec::new(),
            }],
            capacity_version: 1,
            available_capabilities: vec![capability],
            telemetry: None,
            active_task_ids: Vec::new(),
            active_engine_tasks: Vec::new(),
            active_component_job_ids: Vec::new(),
            active_component_jobs: Vec::new(),
            active_download_job_ids: Vec::new(),
            connected_at_ms: Some(1_000),
            disconnected_at_ms: None,
            grace_expires_at_ms: None,
            last_seen_at_ms: Some(1_000),
        }
    }

    #[allow(clippy::too_many_arguments)]
    async fn setup_worker(
        storage: &DynStorage,
        registry: &StubWorkerRuntimeView,
        name: &str,
        admin_state: WorkerAdminState,
        capability: WorkerCapability,
        engine_id: &str,
        model_id: &str,
        purpose: ModelPurposeKind,
        available_slots: u32,
    ) -> String {
        let record = storage
            .workers()
            .create_worker(stravia_worker::CreateWorker {
                deployment_mode: stravia_worker_contract::DeploymentMode::Remote,
                name: name.to_owned(),
                notes: String::new(),
                tags: Vec::new(),
                admin_state,
                node_policy: NodePolicy::default(),
                cost_config_json: None,
            })
            .await
            .expect("create worker");
        storage
            .workers()
            .sync_worker_models(
                &record.id,
                &[stravia_worker::ReportedWorkerModel {
                    engine_id: engine_id.to_owned(),
                    model_id: model_id.to_owned(),
                    install_state: ModelInstallState::Ready,
                    capabilities: stravia_worker_contract::ModelCapabilityMetadata {
                        supported_purposes: vec![purpose.clone()],
                        ..Default::default()
                    },
                    source: None,
                    disk_bytes: 1024,
                    last_reported_at: 1_000,
                }],
                1_000,
            )
            .await
            .expect("sync worker models");
        registry.upsert_snapshot(online_snapshot(
            &record.id,
            capability,
            engine_id,
            model_id,
            purpose,
            available_slots,
            available_slots.max(1),
        ));
        record.id
    }

    fn worker_fixture(storage: DynStorage, registry: Arc<StubWorkerRuntimeView>) -> Fixture {
        let mut f = fixture(storage, no_continuation());
        f.selector = f.selector.with_worker_runtime_view(registry);
        f
    }

    #[tokio::test]
    async fn worker_layered_eligibility_filtering() {
        let storage = memory();
        let registry = Arc::new(StubWorkerRuntimeView::new());
        let f = worker_fixture(storage.clone(), registry.clone());

        // Helper worker that stays completely eligible (backup).
        let w_ok = setup_worker(
            &storage,
            &registry,
            "ok",
            WorkerAdminState::Active,
            WorkerCapability::Tts,
            "kokoro",
            "v1",
            ModelPurposeKind::AudioSpeech,
            1,
        )
        .await;

        // 1. AdminState != Active (Pending, Draining, Disabled, Revoked) must be filtered.
        let mut non_active_ids = Vec::new();
        for state in [
            WorkerAdminState::Pending,
            WorkerAdminState::Draining,
            WorkerAdminState::Disabled,
            WorkerAdminState::Revoked,
        ] {
            let wid = setup_worker(
                &storage,
                &registry,
                &format!("admin-{state:?}"),
                state,
                WorkerCapability::Tts,
                "kokoro",
                "v1",
                ModelPurposeKind::AudioSpeech,
                1,
            )
            .await;
            non_active_ids.push(wid);
        }

        // 2. ConnectionState != Online (Offline + ReconnectingGrace) must be filtered.
        let w_offline = setup_worker(
            &storage,
            &registry,
            "offline",
            WorkerAdminState::Active,
            WorkerCapability::Tts,
            "kokoro",
            "v1",
            ModelPurposeKind::AudioSpeech,
            1,
        )
        .await;
        registry
            .snapshots
            .write()
            .get_mut(&w_offline)
            .unwrap()
            .connection_state = WorkerRuntimeConnectionState::Offline;

        let w_grace = setup_worker(
            &storage,
            &registry,
            "grace",
            WorkerAdminState::Active,
            WorkerCapability::Tts,
            "kokoro",
            "v1",
            ModelPurposeKind::AudioSpeech,
            1,
        )
        .await;
        registry
            .snapshots
            .write()
            .get_mut(&w_grace)
            .unwrap()
            .connection_state = WorkerRuntimeConnectionState::ReconnectingGrace;

        // 3. Entitlement / NodePolicy disallowing capability.
        let w_denied = setup_worker(
            &storage,
            &registry,
            "entitlement-denied",
            WorkerAdminState::Active,
            WorkerCapability::Tts,
            "kokoro",
            "v1",
            ModelPurposeKind::AudioSpeech,
            1,
        )
        .await;
        registry
            .snapshots
            .write()
            .get_mut(&w_denied)
            .unwrap()
            .entitlement = Some(stravia_worker_contract::EffectiveEntitlementBundle {
            generation: 2,
            node_policy: NodePolicy {
                allowed_capabilities: Some(vec![WorkerCapability::Stt]),
                ..Default::default()
            },
            official_grant: None,
        });

        // 4. WorkerModel install_state != Ready (Unavailable).
        let w_unready = setup_worker(
            &storage,
            &registry,
            "unready",
            WorkerAdminState::Active,
            WorkerCapability::Tts,
            "kokoro",
            "v1",
            ModelPurposeKind::AudioSpeech,
            1,
        )
        .await;
        storage
            .workers()
            .sync_worker_models(&w_unready, &[], 2_000)
            .await
            .unwrap();

        // 5. selection_policy == ForceDisabled.
        let w_forced_off = setup_worker(
            &storage,
            &registry,
            "force-disabled",
            WorkerAdminState::Active,
            WorkerCapability::Tts,
            "kokoro",
            "v1",
            ModelPurposeKind::AudioSpeech,
            1,
        )
        .await;
        storage
            .workers()
            .update_worker_model_operations(
                &w_forced_off,
                "kokoro",
                "v1",
                stravia_worker::UpdateWorkerModelOperations {
                    selection_policy: Some(WorkerModelSelectionPolicy::ForceDisabled),
                    ..Default::default()
                },
                1_000,
            )
            .await
            .unwrap();

        // 6. Wrong purpose model (STT model mounted on AudioSpeech route, or Inference route).
        let w_stt = setup_worker(
            &storage,
            &registry,
            "stt-only",
            WorkerAdminState::Active,
            WorkerCapability::Stt,
            "whisper",
            "large-v3",
            ModelPurposeKind::AudioTranscription,
            1,
        )
        .await;

        let mut targets: Vec<TargetConfig> = non_active_ids
            .iter()
            .map(|id| worker_target(id, "kokoro", "v1", 100, None))
            .collect();
        targets.push(worker_target(&w_offline, "kokoro", "v1", 100, None));
        targets.push(worker_target(&w_grace, "kokoro", "v1", 100, None));
        targets.push(worker_target(&w_denied, "kokoro", "v1", 100, None));
        targets.push(worker_target(&w_unready, "kokoro", "v1", 100, None));
        targets.push(worker_target(&w_forced_off, "kokoro", "v1", 100, None));
        targets.push(worker_target(&w_stt, "whisper", "large-v3", 100, None));
        targets.push(worker_target(&w_ok, "kokoro", "v1", 0, None));

        // 7. Also add an eligible Worker that is currently in cooldown!
        let w_cooling = setup_worker(
            &storage,
            &registry,
            "cooling",
            WorkerAdminState::Active,
            WorkerCapability::Tts,
            "kokoro",
            "v1",
            ModelPurposeKind::AudioSpeech,
            1,
        )
        .await;
        let cooling_target = worker_target(&w_cooling, "kokoro", "v1", 50, None);
        let cooling_key = persisted_target_key(&cooling_target);
        f.policy_state
            .record_failure(&cooling_key, 0, 0, 60_000)
            .expect("cooldown recorded");
        targets.push(cooling_target);

        let route_tts = audio_route(RoutePurpose::AudioSpeech, targets);
        let mut policy = f
            .selector
            .select_independent(
                &principal(),
                &route_tts,
                0,
                false,
                None,
                &CooldownAttempts::default(),
            )
            .await
            .expect("only w_ok remains eligible");
        let picked = policy.next_healthy().expect("w_ok");
        assert_eq!(picked.worker_id().unwrap().as_str(), w_ok);
        assert!(policy.next_healthy().is_none());

        // Reject STT-as-Inference even when Worker is Online + Ready.
        let route_inf = route(vec![worker_target(&w_stt, "whisper", "large-v3", 10, None)]);
        let err = f
            .selector
            .select(
                &principal(),
                &route_inf,
                &prefix(&request()),
                None,
                None,
                0,
                &CooldownAttempts::default(),
                &crate::router::GenerationParentTarget::Unresolved,
            )
            .await
            .err()
            .expect("STT worker must be rejected on Inference route");
        assert!(matches!(err, SelectionError::NoEligibleTarget));
    }

    #[tokio::test]
    async fn worker_dispatch_retries_then_fast_switches_and_stops_on_invalid_input() {
        use crate::router::worker::WorkerDispatch;
        use stravia_worker_contract::{TaskError, TaskErrorCode};
        let storage = memory();
        let dir = tempfile::tempdir().unwrap();
        let gw = Box::pin(crate::Gateway::from_storage(
            crate::config::GatewayConfig {
                data_dir: dir.path().to_owned(),
                ..Default::default()
            },
            storage.clone(),
        ))
        .await
        .unwrap();
        let registry = Arc::new(StubWorkerRuntimeView::new());
        let mut targets = Vec::new();
        for (name, priority) in [("primary", 10), ("backup", 0)] {
            let id = setup_worker(
                &storage,
                &registry,
                name,
                WorkerAdminState::Active,
                WorkerCapability::Tts,
                "kokoro",
                "v1",
                ModelPurposeKind::AudioSpeech,
                1,
            )
            .await;
            targets.push(worker_target(&id, "kokoro", "v1", priority, None));
        }
        let route = audio_route(RoutePurpose::AudioSpeech, targets);
        gw.model_cache
            .store(Arc::new(crate::router::RouteCache::from_models(vec![
                route.clone(),
            ])));
        let root = RootRequest::default();
        let caller = principal();
        tokio::time::pause();
        let mut dispatch = WorkerDispatch::new(
            &gw,
            &route,
            &caller,
            &root,
            None,
            "turn".into(),
            CancellationToken::new(),
            Deadline::fixed_after(Duration::from_secs(60)),
            |e| e.code,
        )
        .with_runtime(registry);
        let mut ids = Vec::new();
        for code in [
            TaskErrorCode::EngineCrashed,
            TaskErrorCode::SlotBusy,
            TaskErrorCode::InvalidInput,
        ] {
            let ready = dispatch.next(None, |_| Ok(Some(()))).await.unwrap();
            ids.push(ready.model.worker_id);
            drop(ready.send);
            let started = tokio::time::Instant::now();
            let result = dispatch
                .failed(
                    ready.attempt,
                    &TaskError::new(code, "failure"),
                    code.as_str().to_owned(),
                )
                .await;
            if code == TaskErrorCode::InvalidInput {
                assert_eq!(result.unwrap_err(), code.as_str());
            } else {
                result.unwrap();
            }
            assert_eq!(
                started.elapsed() > Duration::ZERO,
                code == TaskErrorCode::EngineCrashed
            );
        }
        assert_eq!(ids[0], ids[1]);
        assert_ne!(ids[1], ids[2]);
    }

    #[tokio::test]
    async fn busy_worker_fast_failovers_with_zero_wait_when_idle_backup_exists() {
        tokio::time::pause();
        let storage = memory();
        let registry = Arc::new(StubWorkerRuntimeView::new());
        let f = worker_fixture(storage.clone(), registry.clone());

        let w_busy = setup_worker(
            &storage,
            &registry,
            "busy",
            WorkerAdminState::Active,
            WorkerCapability::Tts,
            "kokoro",
            "v1",
            ModelPurposeKind::AudioSpeech,
            0, // busy: 0 available slots, no max_queue_wait_ms
        )
        .await;
        let w_idle = setup_worker(
            &storage,
            &registry,
            "idle-backup",
            WorkerAdminState::Active,
            WorkerCapability::Tts,
            "kokoro",
            "v1",
            ModelPurposeKind::AudioSpeech,
            1,
        )
        .await;

        let route_tts = audio_route(
            RoutePurpose::AudioSpeech,
            vec![
                worker_target(&w_busy, "kokoro", "v1", 10, None),
                worker_target(&w_idle, "kokoro", "v1", 0, None),
            ],
        );
        let cache = arc_swap::ArcSwap::from_pointee(crate::router::RouteCache::from_models(vec![
            route_tts,
        ]));
        let rpm = TargetAdmission::default();
        let started = Instant::now();
        let mut policy = f
            .selector
            .select_independent_with_worker_queue(
                &cache,
                &rpm,
                &RootRequest::default(),
                &principal(),
                "route-id",
                0,
                false,
                None,
                &HashSet::new(),
                &HashSet::new(),
                &CancellationToken::new(),
                &Deadline::from_now(Duration::from_secs(30)),
            )
            .await
            .expect("immediate fast failover");
        assert_eq!(started.elapsed(), Duration::ZERO);
        assert_eq!(
            policy.next_healthy().unwrap().worker_id().unwrap().as_str(),
            w_idle
        );
    }

    #[tokio::test]
    async fn solo_busy_worker_queues_and_wakes_on_capacity_update_and_local_release() {
        let storage = memory();
        let registry = Arc::new(StubWorkerRuntimeView::new());
        let f = worker_fixture(storage.clone(), registry.clone());

        let w_solo = setup_worker(
            &storage,
            &registry,
            "solo",
            WorkerAdminState::Active,
            WorkerCapability::Tts,
            "kokoro",
            "v1",
            ModelPurposeKind::AudioSpeech,
            0,
        )
        .await;
        let route_tts = audio_route(
            RoutePurpose::AudioSpeech,
            vec![worker_target(&w_solo, "kokoro", "v1", 10, Some(5_000))],
        );
        let cache = Arc::new(arc_swap::ArcSwap::from_pointee(
            crate::router::RouteCache::from_models(vec![route_tts]),
        ));
        let rpm = TargetAdmission::default();

        rpm.configure(crate::rpm::RpmConfig {
            queue_capacity: 1,
            ..Default::default()
        });
        let queued_waiter = || {
            let selector = f.selector.clone();
            let cache = cache.clone();
            let admission = rpm.clone();
            let (ready, pending) = tokio::sync::oneshot::channel();
            let waiter = tokio::spawn(async move {
                let mut selection = std::pin::pin!(async {
                    selector
                        .select_independent_with_worker_queue(
                            &cache,
                            &admission,
                            &RootRequest::default(),
                            &principal(),
                            "route-id",
                            0,
                            false,
                            None,
                            &HashSet::new(),
                            &HashSet::new(),
                            &CancellationToken::new(),
                            &Deadline::from_now(Duration::from_secs(10)),
                        )
                        .await
                });
                assert!(futures::poll!(selection.as_mut()).is_pending());
                ready.send(()).unwrap();
                selection.await
            });
            let queued = async {
                pending.await.expect("selection pending");
                assert!(
                    rpm.try_acquire_worker_wait_slot().is_err(),
                    "waiter must occupy the queue slot"
                );
            };
            (queued, waiter)
        };

        // 1. CapacityUpdate wakes queued waiter immediately.
        let (queued, waiter) = queued_waiter();
        queued.await;
        registry.update_slots(&w_solo, 1, 1, WorkerCapability::Tts, "kokoro");

        let mut policy = tokio::time::timeout(Duration::from_secs(2), waiter)
            .await
            .expect("capacity wakeup")
            .unwrap()
            .expect("woken by CapacityUpdate");
        assert_eq!(
            policy.next_healthy().unwrap().worker_id().unwrap().as_str(),
            w_solo
        );

        // 2. While `policy` holds the 1 effective slot in RoutePolicyState (no CapacityUpdate yet),
        //    a second waiter blocks, then wakes immediately when `policy` drops locally!
        let (queued, waiter2) = queued_waiter();
        queued.await;
        drop(policy);
        let mut policy2 = tokio::time::timeout(Duration::from_secs(2), waiter2)
            .await
            .expect("local release wakeup")
            .unwrap()
            .expect("woken by local reservation drop");
        assert_eq!(
            policy2
                .next_healthy()
                .unwrap()
                .worker_id()
                .unwrap()
                .as_str(),
            w_solo
        );
    }

    #[tokio::test]
    async fn preferred_busy_worker_with_max_queue_wait_ms_waits_then_falls_back_or_wins() {
        tokio::time::pause();
        let storage = memory();
        let registry = Arc::new(StubWorkerRuntimeView::new());
        let f = worker_fixture(storage.clone(), registry.clone());

        let w_pref = setup_worker(
            &storage,
            &registry,
            "preferred",
            WorkerAdminState::Active,
            WorkerCapability::Tts,
            "kokoro",
            "v1",
            ModelPurposeKind::AudioSpeech,
            0,
        )
        .await;
        let w_backup = setup_worker(
            &storage,
            &registry,
            "backup",
            WorkerAdminState::Active,
            WorkerCapability::Tts,
            "kokoro",
            "v1",
            ModelPurposeKind::AudioSpeech,
            1,
        )
        .await;
        let route_tts = audio_route(
            RoutePurpose::AudioSpeech,
            vec![
                worker_target(&w_pref, "kokoro", "v1", 10, Some(100)),
                worker_target(&w_backup, "kokoro", "v1", 0, None),
            ],
        );
        let cache = Arc::new(arc_swap::ArcSwap::from_pointee(
            crate::router::RouteCache::from_models(vec![route_tts]),
        ));
        let rpm = TargetAdmission::default();

        // Case A: preferred remains busy past 100ms -> falls back to backup after 100ms.
        let started = Instant::now();
        let mut policy = f
            .selector
            .select_independent_with_worker_queue(
                &cache,
                &rpm,
                &RootRequest::default(),
                &principal(),
                "route-id",
                0,
                false,
                None,
                &HashSet::new(),
                &HashSet::new(),
                &CancellationToken::new(),
                &Deadline::from_now(Duration::from_secs(10)),
            )
            .await
            .expect("falls back after preferred wait");
        assert!(started.elapsed() >= Duration::from_millis(100));
        assert_eq!(
            policy.next_healthy().unwrap().worker_id().unwrap().as_str(),
            w_backup
        );
        drop(policy);

        // Case B: preferred gets CapacityUpdate before 100ms -> wins immediately!
        let registry_clone = registry.clone();
        let w_pref_clone = w_pref.clone();
        tokio::spawn(async move {
            tokio::time::sleep(Duration::from_millis(30)).await;
            registry_clone.update_slots(&w_pref_clone, 1, 1, WorkerCapability::Tts, "kokoro");
        });
        let started = Instant::now();
        let mut policy = f
            .selector
            .select_independent_with_worker_queue(
                &cache,
                &rpm,
                &RootRequest::default(),
                &principal(),
                "route-id",
                0,
                false,
                None,
                &HashSet::new(),
                &HashSet::new(),
                &CancellationToken::new(),
                &Deadline::from_now(Duration::from_secs(10)),
            )
            .await
            .expect("preferred worker wins on early CapacityUpdate");
        assert!(started.elapsed() < Duration::from_millis(100));
        assert_eq!(
            policy.next_healthy().unwrap().worker_id().unwrap().as_str(),
            w_pref
        );
    }

    #[tokio::test]
    async fn worker_queue_cancel_timeout_cooldown_wakeup_and_queue_full_errors() {
        let storage = memory();
        let registry = Arc::new(StubWorkerRuntimeView::new());
        let f = worker_fixture(storage.clone(), registry.clone());

        let w_busy = setup_worker(
            &storage,
            &registry,
            "busy",
            WorkerAdminState::Active,
            WorkerCapability::Stt,
            "whisper",
            "large-v3",
            ModelPurposeKind::AudioTranscription,
            0,
        )
        .await;
        let route_stt = audio_route(
            RoutePurpose::AudioTranscription,
            vec![worker_target(&w_busy, "whisper", "large-v3", 10, Some(80))],
        );
        let cache = Arc::new(arc_swap::ArcSwap::from_pointee(
            crate::router::RouteCache::from_models(vec![route_stt]),
        ));

        let rpm = TargetAdmission::default();
        rpm.configure(crate::rpm::RpmConfig {
            queue_capacity: 1,
            total_wait_ms: 500,
            preferred_wait_ms: 100,
            destinations: Vec::new(),
        });

        // 1. Waiter 1 occupies the single queue slot; Waiter 2 immediately gets `worker_queue_full`.
        let cancel1 = CancellationToken::new();
        let mut waiter1 = std::pin::pin!(async {
            f.selector
                .select_independent_with_worker_queue(
                    &cache,
                    &rpm,
                    &RootRequest::default(),
                    &principal(),
                    "route-id",
                    0,
                    false,
                    None,
                    &HashSet::new(),
                    &HashSet::new(),
                    &cancel1,
                    &Deadline::from_now(Duration::from_secs(10)),
                )
                .await
        });
        assert!(futures::poll!(waiter1.as_mut()).is_pending());
        assert!(rpm.try_acquire_worker_wait_slot().is_err());

        let err2 = f
            .selector
            .select_independent_with_worker_queue(
                &cache,
                &rpm,
                &RootRequest::default(),
                &principal(),
                "route-id",
                0,
                false,
                None,
                &HashSet::new(),
                &HashSet::new(),
                &CancellationToken::new(),
                &Deadline::from_now(Duration::from_secs(10)),
            )
            .await
            .err()
            .expect("queue capacity=1 must reject 2nd waiter");
        assert_eq!(err2.code, "worker_queue_full");

        // 2. Cancelling waiter 1 returns `cancelled` and releases its queue slot.
        cancel1.cancel();
        let err1 = waiter1.await.err().expect("waiter 1 cancelled");
        assert_eq!(err1.code, "cancelled");

        // 3. Waiter 3 enters the freed slot and hits max_queue_wait_ms = 80ms -> `worker_slot_busy`.
        let err3 = f
            .selector
            .select_independent_with_worker_queue(
                &cache,
                &rpm,
                &RootRequest::default(),
                &principal(),
                "route-id",
                0,
                false,
                None,
                &HashSet::new(),
                &HashSet::new(),
                &CancellationToken::new(),
                &Deadline::from_now(Duration::from_secs(10)),
            )
            .await
            .err()
            .expect("wait timeout must return worker_slot_busy");
        assert_eq!(err3.code, "worker_slot_busy");

        // 4. Tight request deadline returns `deadline_exceeded`.
        let err4 = f
            .selector
            .select_independent_with_worker_queue(
                &cache,
                &rpm,
                &RootRequest::default(),
                &principal(),
                "route-id",
                0,
                false,
                None,
                &HashSet::new(),
                &HashSet::new(),
                &CancellationToken::new(),
                &Deadline::from_now(Duration::from_millis(15)),
            )
            .await
            .err()
            .expect("short deadline must return deadline_exceeded");
        assert_eq!(err4.code, "deadline_exceeded");

        // 5. Cooldown wakeup: when backup target cooldown expires BEFORE busy worker's budget,
        //    queued request wakes up at cooldown expiry and dispatches backup instead of prematurely
        //    returning `worker_slot_busy`!
        let w_cooling = setup_worker(
            &storage,
            &registry,
            "cooling-backup",
            WorkerAdminState::Active,
            WorkerCapability::Stt,
            "whisper",
            "large-v3",
            ModelPurposeKind::AudioTranscription,
            1,
        )
        .await;
        let t_cooling = worker_target(&w_cooling, "whisper", "large-v3", 0, None);
        let cooling_key = persisted_target_key(&t_cooling);
        f.policy_state
            .record_failure(&cooling_key, 0, 0, 40)
            .expect("40ms cooldown");
        let route_with_cooling = audio_route(
            RoutePurpose::AudioTranscription,
            vec![
                worker_target(&w_busy, "whisper", "large-v3", 10, Some(5_000)),
                t_cooling,
            ],
        );
        cache.store(Arc::new(crate::router::RouteCache::from_models(vec![
            route_with_cooling,
        ])));

        let mut recovered = f
            .selector
            .select_independent_with_worker_queue(
                &cache,
                &rpm,
                &RootRequest::default(),
                &principal(),
                "route-id",
                0,
                false,
                None,
                &HashSet::new(),
                &HashSet::new(),
                &CancellationToken::new(),
                &Deadline::from_now(Duration::from_secs(10)),
            )
            .await
            .expect("wakes on earliest_cooldown_ms and dispatches recovered target");
        assert_eq!(
            recovered
                .next_healthy()
                .unwrap()
                .worker_id()
                .unwrap()
                .as_str(),
            w_cooling
        );
        drop(recovered);

        // 6. Explicit max_queue_wait_ms = Some(0) on solo busy worker fails immediately without waiting.
        cache.store(Arc::new(crate::router::RouteCache::from_models(vec![
            audio_route(
                RoutePurpose::AudioTranscription,
                vec![worker_target(&w_busy, "whisper", "large-v3", 10, Some(0))],
            ),
        ])));
        tokio::time::pause();
        let started = Instant::now();
        let err5 = f
            .selector
            .select_independent_with_worker_queue(
                &cache,
                &rpm,
                &RootRequest::default(),
                &principal(),
                "route-id",
                0,
                false,
                None,
                &HashSet::new(),
                &HashSet::new(),
                &CancellationToken::new(),
                &Deadline::from_now(Duration::from_secs(10)),
            )
            .await
            .err()
            .expect("explicit max_queue_wait_ms=0 must fail immediately");
        assert_eq!(err5.code, "worker_slot_busy");
        assert_eq!(started.elapsed(), Duration::ZERO);
    }

    #[tokio::test]
    async fn selector_excludes_rejected_vendor_family_for_exact_request_only() {
        use crate::config::GatewayConfig;
        use crate::db::models::{CreateProvider, ProviderCredentialInput, ProviderSourceInput};
        use crate::provider_models::CreateManualProviderModel;

        let data_dir = tempfile::tempdir().expect("data dir");
        let gateway = crate::Gateway::from_storage(
            GatewayConfig {
                data_dir: data_dir.path().to_path_buf(),
                ..GatewayConfig::default()
            },
            Arc::new(MemoryStorage::new(Vec::new(), Vec::new(), Vec::new())),
        )
        .await
        .expect("gateway");

        let mut provider_ids = Vec::new();
        for (name, vendor, protocol) in [
            ("openai-1", "openai", "openai-compatible"),
            ("openai-2", "openai", "openai-compatible"),
            ("fallback-1", "custom", "openai-compatible"),
        ] {
            let provider = gateway
                .admin()
                .create_provider(CreateProvider {
                    name: Some(name.into()),
                    source: ProviderSourceInput::Custom {
                        vendor: vendor.into(),
                        channel: "default".into(),
                        protocol: Some(protocol.into()),
                        base_url: "http://127.0.0.1:9".into(),
                        models_source: None,
                        static_models: None,
                    },
                    credential: ProviderCredentialInput::None,
                    vendor_options: Default::default(),
                    proxy_mode: "none".into(),
                })
                .await
                .expect("provider");
            gateway
                .admin()
                .create_manual_provider_model(
                    &provider.id,
                    "model",
                    CreateManualProviderModel {
                        template_id: None,
                        metadata: serde_json::json!({
                            "id": "model",
                            "modalities": {"input": ["text"], "output": ["text"]}
                        }),
                    },
                )
                .await
                .expect("manual model");
            provider_ids.push(provider.id);
        }

        let selector = RouteSelector::new(
            gateway.storage.clone(),
            RouteAffinityStore::default(),
            no_continuation(),
            gateway.route_policy_state.clone(),
            gateway.custom_currency.clone(),
        );
        let owner = principal();
        let bad_req = prefix(&AiRequest::new(
            "route",
            vec![user_item("rejected payload")],
        ));
        let other_req = prefix(&AiRequest::new(
            "route",
            vec![user_item("different payload")],
        ));

        let mixed_route = route(vec![
            target(&provider_ids[0], 10),
            target(&provider_ids[1], 10),
            target(&provider_ids[2], 1),
        ]);
        let ag_only_route = route(vec![
            target(&provider_ids[0], 10),
            target(&provider_ids[1], 10),
        ]);

        gateway
            .route_policy_state
            .record_vendor_rejection(&owner, &mixed_route.id, &bad_req, "openai")
            .await;

        // 相同精确请求跳过全部 antigravity provider，直接路由到非同类 fallback。
        let mut policy = selector
            .select(
                &owner,
                &mixed_route,
                &bad_req,
                None,
                None,
                100,
                &CooldownAttempts::default(),
                &crate::router::GenerationParentTarget::Unresolved,
            )
            .await
            .expect("mixed route should fall back to non-rejected vendor");
        let candidates: Vec<String> = policy
            .candidates()
            .filter_map(|candidate| candidate.provider_id().map(|id| id.to_string()))
            .collect();
        assert_eq!(candidates, vec![provider_ids[2].clone()]);
        assert_eq!(
            policy
                .next_healthy()
                .and_then(|t| t.provider_id().map(|id| id.to_string())),
            Some(provider_ids[2].clone())
        );

        // 仅含 antigravity 的路由对相同精确请求直接返回 VendorRequestRejected。
        let err = selector
            .select(
                &owner,
                &ag_only_route,
                &bad_req,
                None,
                None,
                100,
                &CooldownAttempts::default(),
                &crate::router::GenerationParentTarget::Unresolved,
            )
            .await
            .err()
            .expect("all-antigravity route should reject repeat");
        assert!(matches!(err, SelectionError::VendorRequestRejected));

        // 不同请求内容不受影响，仍可选中 antigravity。
        let mut other_policy = selector
            .select(
                &owner,
                &ag_only_route,
                &other_req,
                None,
                None,
                100,
                &CooldownAttempts::default(),
                &crate::router::GenerationParentTarget::Unresolved,
            )
            .await
            .expect("different request should still route to antigravity");
        assert!(other_policy.next_healthy().is_some());

        gateway.shutdown().await;
    }

    #[tokio::test]
    async fn disabled_provider_targets_fall_through_to_next_priority_tier() {
        let storage = memory();
        let high = storage
            .providers()
            .create(crate::db::models::CreateProviderRecord {
                name: "Disabled High".into(),
                vendor: Some("openai".into()),
                protocol: "openai-compatible".into(),
                base_url: "http://127.0.0.1:9".into(),
                preset_key: None,
                channel: Some("default".into()),
                models_source: None,
                static_models: None,
                api_key: String::new(),
                adapter_credentials: "{}".into(),
                vendor_options: "{}".into(),
                auth_mode: "apikey".into(),
                proxy_mode: "none".into(),
            })
            .await
            .expect("create high provider");
        let low = storage
            .providers()
            .create(crate::db::models::CreateProviderRecord {
                name: "Enabled Low".into(),
                vendor: Some("custom".into()),
                protocol: "openai-compatible".into(),
                base_url: "http://127.0.0.1:9".into(),
                preset_key: None,
                channel: Some("default".into()),
                models_source: None,
                static_models: None,
                api_key: String::new(),
                adapter_credentials: "{}".into(),
                vendor_options: "{}".into(),
                auth_mode: "apikey".into(),
                proxy_mode: "none".into(),
            })
            .await
            .expect("create low provider");
        storage
            .providers()
            .update(
                &high.id,
                crate::db::models::UpdateProvider {
                    is_enabled: Some(false),
                    ..Default::default()
                },
            )
            .await
            .expect("disable high provider");

        let fixture = fixture(storage.clone(), no_continuation());
        let mut search_route = route(vec![target(&high.id, 20), target(&low.id, 10)]);
        register_targets(&storage, &search_route).await;

        let mut inference_policy = fixture
            .selector
            .select(
                &principal(),
                &search_route,
                &prefix(&request()),
                None,
                None,
                100,
                &CooldownAttempts::default(),
                &crate::router::GenerationParentTarget::Unresolved,
            )
            .await
            .expect("inference route should fall through to enabled lower-priority target");
        assert_eq!(
            next_provider(&mut inference_policy).as_deref(),
            Some(low.id.as_str())
        );
        assert_eq!(next_provider(&mut inference_policy), None);

        search_route.purpose = Some(RoutePurpose::WebSearch);
        let mut independent_policy = fixture
            .selector
            .select_independent(
                &principal(),
                &search_route,
                100,
                false,
                None,
                &CooldownAttempts::default(),
            )
            .await
            .expect("independent route should fall through to enabled lower-priority target");
        assert_eq!(
            next_provider(&mut independent_policy).as_deref(),
            Some(low.id.as_str())
        );
        assert_eq!(next_provider(&mut independent_policy), None);

        // One allowance-suspended provider + one disabled provider remains mixed exclusion.
        storage
            .providers()
            .replace_guarded_allowance_keys(&low.id, &["bucket:weekly".into()])
            .await
            .expect("guard key");
        let low_loaded = storage
            .providers()
            .get(&low.id)
            .await
            .expect("get low")
            .expect("low exists");
        let low_version = crate::db::models::ProviderCredentialVersion {
            provider_revision: low_loaded.revision,
            oauth_status_version: None,
        };
        assert!(
            storage
                .providers()
                .write_allowance_suspension(
                    &low.id,
                    low_version,
                    &crate::db::models::AllowanceSuspensionState {
                        suspended: true,
                        suspended_at: Some("2026-12-13T00:00:00Z".into()),
                        triggered_keys: vec!["bucket:weekly".into()],
                        earliest_reset_at: None,
                        evidence_completed_at: 1,
                    },
                    &["bucket:weekly".into()],
                )
                .await
                .expect("suspend low")
        );
        let mixed_err = fixture
            .selector
            .select_independent(
                &principal(),
                &search_route,
                100,
                false,
                None,
                &CooldownAttempts::default(),
            )
            .await
            .err()
            .expect("suspended + disabled must return error");
        assert!(matches!(
            mixed_err,
            SelectionError::MixedAllowanceExclusions
        ));

        // Clear suspension, then disable low provider: all targets disabled -> NoEligibleTarget.
        assert!(
            storage
                .providers()
                .write_allowance_suspension(
                    &low.id,
                    low_version,
                    &crate::db::models::AllowanceSuspensionState {
                        suspended: false,
                        suspended_at: None,
                        triggered_keys: Vec::new(),
                        earliest_reset_at: None,
                        evidence_completed_at: 2,
                    },
                    &["bucket:weekly".into()],
                )
                .await
                .expect("unsuspend low")
        );
        storage
            .providers()
            .update(
                &low.id,
                crate::db::models::UpdateProvider {
                    is_enabled: Some(false),
                    ..Default::default()
                },
            )
            .await
            .expect("disable low provider");
        let all_disabled_err = fixture
            .selector
            .select_independent(
                &principal(),
                &search_route,
                100,
                false,
                None,
                &CooldownAttempts::default(),
            )
            .await
            .err()
            .expect("all disabled must return error");
        assert!(matches!(all_disabled_err, SelectionError::NoEligibleTarget));
    }
}
