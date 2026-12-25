use std::collections::BTreeMap;
use std::time::Duration;

use futures::stream::{FuturesUnordered, StreamExt};
use stravia_runtime_contract::Principal;
use stravia_runtime_contract::protocol::ir::{AiError, AiErrorKind};
use stravia_vendor_runtime::{RuntimeError, RuntimeEvent};
use stravia_vendor_sdk::{Capability, Operation, OperationOutput};

use crate::Gateway;
use crate::db::models::RouteConfig;
use crate::plugin::execution::PreparedVendorExecution;
use crate::plugin::{VendorCallContext, VendorEvent, VendorPublicationFence, VendorRequest};
use crate::router::selector::AttemptFailureSignal;
use crate::router::{AttemptFailureDisposition, RouteSelector, selected_target_key};

use super::provider::{AttemptCostContext, AttemptObservation};

pub struct VendorRouteExecution {
    pub output: OperationOutput,
    pub(crate) publication: VendorPublicationFence,
    pub(crate) provider_id: String,
    pub(crate) upstream_model: String,
    pub(crate) target_id: String,
}

/// Accounts one independent capability invocation as a request while keeping
/// its upstream attempts under the same durable observation identity.
///
/// Capability routes do not construct a live `ModelTurn`, so they must own the
/// equivalent start/finish boundary themselves. The drop fallback covers every
/// early error and cancellation path without manufacturing token usage.
struct CapabilityObservation {
    observer: Option<crate::interaction_observation::RunObserver>,
    id: String,
    finished: bool,
}

impl CapabilityObservation {
    fn new(
        observer: Option<crate::interaction_observation::RunObserver>,
        route: &RouteConfig,
        estimated_input_tokens: u64,
    ) -> Self {
        let id = observer
            .as_ref()
            .map(|_| {
                stravia_runtime_contract::identifier::new_type_id(
                    stravia_runtime_contract::identifier::prefix::ATT,
                )
            })
            .unwrap_or_default();
        if let Some(observer) = &observer {
            observer.record(crate::interaction_observation::RunEvent::ModelTurnStarted {
                retention_detached: false,
                model_turn_id: id.clone(),
                route_id: route.id.clone().into(),
                model_display_name: route.display_name.clone(),
                route_purpose: route.purpose,
                estimated_input_tokens: i64::try_from(estimated_input_tokens).ok(),
            });
        }
        Self {
            observer,
            id,
            finished: false,
        }
    }

    fn finish(&mut self, status: &str) {
        if self.finished {
            return;
        }
        self.finished = true;
        if let Some(observer) = &self.observer {
            observer.record(
                crate::interaction_observation::RunEvent::ModelTurnFinished {
                    retention_detached: false,
                    model_turn_id: self.id.clone(),
                    status: status.to_owned(),
                },
            );
        }
    }
}

impl Drop for CapabilityObservation {
    fn drop(&mut self) {
        self.finish("failed");
    }
}

#[derive(Debug, thiserror::Error)]
#[error("Failed to load the route's provider or model")]
struct RouteLookupFailed;

impl Gateway {
    /// 配置不匹配表示不可选；读取存储失败时，不能向接入页返回空候选。
    pub(crate) async fn vendor_route_eligible(
        &self,
        route: &RouteConfig,
        capability: Capability,
        specs: Option<&crate::admin_seam::RouteModelSpecs>,
    ) -> anyhow::Result<bool> {
        match self.validate_vendor_targets(route, capability, specs).await {
            Ok(()) => Ok(true),
            Err(error) if error.is::<RouteLookupFailed>() => Err(error),
            Err(_) => Ok(false),
        }
    }

    /// Re-read both the Route and raw model declaration at the send boundary.
    /// Prepared executions and cached selection hints never grant eligibility.
    pub(crate) async fn route_target_output_matches(
        &self,
        route_id: &str,
        provider_id: &str,
        model_id: &str,
        capability: Capability,
    ) -> anyhow::Result<bool> {
        let route = self
            .storage
            .routes()
            .get(route_id)
            .await?
            .ok_or_else(|| anyhow::anyhow!("Route is unavailable"))?;
        let purpose = route.purpose.ok_or_else(|| {
            anyhow::anyhow!("Route purpose is unconfigured; select and save a purpose")
        })?;
        if !super::route_purpose_supports_capability(purpose, capability)
            || !route.is_enabled
            || !route.targets.iter().any(|target| {
                target.enabled
                    && target
                        .provider_id()
                        .is_some_and(|id| id.as_str() == provider_id)
                    && target.model().is_some_and(|m| m.as_str() == model_id)
            })
        {
            return Ok(false);
        }
        Ok(self
            .storage
            .provider_models()
            .find(provider_id, model_id)
            .await?
            .is_some_and(|model| model.metadata.supports_route_purpose(purpose)))
    }

    /// Output mismatches and disabled Providers leave scheduling eligibility
    /// first. Every remaining enabled destination with an enabled Provider must
    /// still pass the existing adapter checks, and at least one such
    /// destination must remain so multi-target routes fail over cleanly when a
    /// higher-priority Provider is disabled.
    pub(crate) async fn validate_vendor_route_capability(
        &self,
        route: &RouteConfig,
        capability: Capability,
    ) -> anyhow::Result<()> {
        self.validate_vendor_targets(route, capability, None).await
    }

    async fn validate_vendor_targets(
        &self,
        route: &RouteConfig,
        capability: Capability,
        specs: Option<&crate::admin_seam::RouteModelSpecs>,
    ) -> anyhow::Result<()> {
        anyhow::ensure!(route.is_enabled, "Route is disabled");
        let purpose = route.purpose.ok_or_else(|| {
            anyhow::anyhow!("Route purpose is unconfigured; select and save a purpose")
        })?;
        anyhow::ensure!(
            super::route_purpose_supports_capability(purpose, capability),
            "Route purpose does not support {}",
            capability.as_str()
        );
        anyhow::ensure!(
            route.targets.iter().any(|target| target.enabled),
            "Route has no enabled Target"
        );

        let mut matching_targets = 0;
        let mut active_matching_targets = 0;
        for target in route.targets.iter().filter(|target| target.enabled) {
            let Some((provider_id, model_id)) = target.destination.as_provider() else {
                continue;
            };
            let stored;
            let model = if let Some(specs) = specs {
                specs.get(&(provider_id.to_string(), model_id.trim().to_owned()))
            } else {
                stored = self
                    .storage
                    .provider_models()
                    .find(provider_id.as_str(), model_id.as_str())
                    .await
                    .map_err(|error| error.context(RouteLookupFailed))?;
                stored.as_ref()
            };
            if !model.is_some_and(|model| model.metadata.supports_route_purpose(purpose)) {
                continue;
            }
            matching_targets += 1;
            let provider = self
                .storage
                .providers()
                .get(provider_id.as_str())
                .await
                .map_err(|error| error.context(RouteLookupFailed))?
                .ok_or_else(|| anyhow::anyhow!("Target Provider is unavailable"))?;
            if !provider.is_enabled {
                continue;
            }
            let vendor_id = provider
                .vendor
                .as_deref()
                .map(str::trim)
                .filter(|value| !value.is_empty())
                .ok_or_else(|| anyhow::anyhow!("Target Provider has no Vendor plugin"))?;
            let descriptor = self.vendor_plugins.descriptor(vendor_id)?;
            let channel_id = provider.channel.as_deref().unwrap_or("default");
            let channel = descriptor
                .channels
                .iter()
                .find(|channel| channel.id == channel_id)
                .ok_or_else(|| anyhow::anyhow!("Target Provider channel is unavailable"))?;
            super::validate_target_capability(channel, model_id.as_str(), model, capability)?;
            active_matching_targets += 1;
        }
        anyhow::ensure!(matching_targets > 0, "Route has no purpose-matching Target");
        anyhow::ensure!(active_matching_targets > 0, "Target Provider is disabled");
        Ok(())
    }

    fn independent_vendor_selector(
        &self,
        image_reference_count: usize,
        requires_transparent_background: bool,
    ) -> RouteSelector {
        RouteSelector::new(
            self.storage.clone(),
            self.cache_affinity.clone(),
            self.generation_chains.continuation_lookup(),
            self.route_policy_state.clone(),
            self.custom_currency.clone(),
        )
        .with_worker_registry(self.worker_connection_registry.clone())
        .with_image_requirements(
            &self.vendor_plugins,
            image_reference_count,
            requires_transparent_background,
        )
    }

    /// Reject unsupported image reference counts or transparent background requests
    /// before acquiring the reference bytes.
    pub(crate) async fn validate_vendor_image_request(
        &self,
        route: &RouteConfig,
        count: usize,
        requires_transparent_background: bool,
    ) -> Result<(), super::ModelTurnError> {
        if count == 0 && !requires_transparent_background {
            return Ok(());
        }
        self.independent_vendor_selector(count, requires_transparent_background)
            .check_image_requirements(route)
            .await
    }

    /// Executes one independent full-search or image operation through the
    /// same Route policy as model turns. Only a typed upstream failure after a
    /// real `UpstreamStarted` event is eligible for retry or failover.
    pub async fn execute_vendor_route(
        &self,
        principal: &Principal,
        route: &RouteConfig,
        request: VendorRequest,
        mut context: VendorCallContext,
    ) -> anyhow::Result<VendorRouteExecution> {
        let cancellation = context.cancellation.clone();
        tokio::select! {
            biased;
            _ = cancellation.cancelled() => Err(RuntimeError::Cancelled.into()),
            result = async {
        let (capability, operation) = match &request {
            VendorRequest::Search(_) => (Capability::Search, Operation::Search),
            VendorRequest::MediaImage(_) => (Capability::MediaImage, Operation::MediaImage),
            _ => anyhow::bail!("independent Vendor Routes support only search and image media"),
        };
        let _atomic_guard = crate::generation_chain::TurnLineage::bind_capability_context(
            self.storage.prompt_admissions().as_ref(),
            &self.vendor_plugins.store,
            principal,
            &mut context,
        )
        .await?;
        self.validate_vendor_route_capability(route, capability).await?;

        let (image_reference_count, requires_transparent_image_background) = match &request {
            VendorRequest::MediaImage(request) => (
                request.references.len(),
                request.background == Some(stravia_vendor_sdk::MediaImageBackground::Transparent),
            ),
            _ => (0, false),
        };
        let requires_image = image_reference_count > 0;
        let estimated_input_tokens = estimated_input_tokens(&request);
        let mut capability_observation =
            CapabilityObservation::new(context.observer.clone(), route, estimated_input_tokens);

        let selector = self.independent_vendor_selector(
            image_reference_count,
            requires_transparent_image_background,
        );
        let mut last_error: Option<RouteFailure> = None;
        let mut vendor_leases: BTreeMap<String, PreparedVendorExecution> = BTreeMap::new();
        let mut excluded = std::collections::HashSet::new();
        let mut excluded_vendors = std::collections::HashSet::<String>::new();
        'targets: loop {
            let mut policy = match selector
                .select_independent_with_worker_queue(
                    &self.model_cache,
                    &self.rpm_admission,
                    &context.root_request,
                    principal,
                    &route.id,
                    estimated_input_tokens,
                    requires_image,
                    context.observer.as_ref(),
                    &excluded,
                    &excluded_vendors,
                    &context.cancellation,
                    &context.deadline,
                )
                .await
            {
                Ok(policy) => policy,
                Err(error)
                    if last_error.is_some()
                        && matches!(
                            error.code.as_str(),
                            "model_unavailable"
                                | "provider_unavailable"
                                | "invalid_request"
                                | "allowance_suspended"
                        ) =>
                {
                    break 'targets;
                }
                Err(error)
                    if matches!(
                        error.code.as_str(),
                        "target_rpm_exceeded" | "deadline_exceeded"
                    ) && last_error.as_ref().is_some_and(|failure| {
                        failure.retry_kind == Some(AiErrorKind::QuotaExceeded)
                    }) =>
                {
                    break 'targets;
                }
                Err(error) => {
                    return Err(match error.code.as_str() {
                        "model_unavailable" => anyhow::anyhow!("Route has no eligible Target"),
                        "route_purpose_unconfigured" => anyhow::anyhow!(
                            "Route purpose is unconfigured; select and save a purpose"
                        ),
                        _ => error.into(),
                    });
                }
            };
            // A Route owns one admission lease per Vendor it has actually reached.
            // Later Targets for that Vendor freeze new connection snapshots under
            // the same component and cancellation boundary; untouched Vendors stay lazy.
            let Some(target) = policy.next_healthy() else {
                break;
            };
            let Some((target_provider_id, target_model_id)) = target.destination.as_provider() else {
                excluded.insert(selected_target_key(&target));
                continue 'targets;
            };
            let mut prepared: Option<PreparedVendorExecution> = None;
            let mut auth_recovered = false;
            loop {
                if context.cancellation.is_cancelled() {
                    return Err(RuntimeError::Cancelled.into());
                }
                if !policy.retry_current() {
                    break;
                }
                let provider = tokio::select! {
                    biased;
                    _ = any_vendor_cancelled(&vendor_leases) => {
                        return Err(RuntimeError::Cancelled.into());
                    }
                    result = self.storage.providers().get(target_provider_id.as_str()) => result?,
                }
                .ok_or_else(|| anyhow::anyhow!("Target Provider is unavailable"))?;
                if !provider.is_enabled {
                    policy.skip_current();
                    excluded.insert(selected_target_key(&target));
                    continue 'targets;
                }
                let attempt = {
                    AttemptObservation::new(
                        context.observer.clone(),
                        capability_observation.id.clone(),
                        selected_target_key(&target),
                        provider.id.clone(),
                        provider.name.clone(),
                        target_model_id.clone().into(),
                        provider.protocol.clone(),
                        provider.base_url.clone(),
                        None,
                        AttemptCostContext {
                            pricing: target.pricing.clone(),
                            worker_cost: None,
                            cost_basis: provider.cost_basis,
                            billing: route.billing.clone(),
                            billable: true,
                            currency: self.custom_currency_snapshot(),
                            route_purpose: route.purpose,
                        },
                    )
                    .with_usage_ledger(context.root_request.confirmed_usage.clone())
                };
                let preparation_failure = if prepared.is_none() {
                    let vendor_id = provider
                        .vendor
                        .as_deref()
                        .map(str::trim)
                        .filter(|vendor| !vendor.is_empty())
                        .map(str::to_owned)
                        .ok_or_else(|| anyhow::anyhow!("Target Provider has no Vendor plugin"))?;
                    let existing_lease = vendor_leases.get(&vendor_id).cloned();
                    let preparation = tokio::select! {
                        biased;
                        _ = any_vendor_cancelled(&vendor_leases) => {
                            Err(RuntimeError::Cancelled.into())
                        }
                        result = async {
                            if let Some(lease) = existing_lease.as_ref() {
                                self.prepare_vendor_execution_with_lease(
                                    lease,
                                    target_provider_id.as_str(),
                                    Some(target_model_id.as_str()),
                                    operation,
                                    &context,
                                )
                                .await
                            } else {
                                self.prepare_vendor_execution(
                                    target_provider_id.as_str(),
                                    Some(target_model_id.as_str()),
                                    operation,
                                    &context,
                                )
                                .await
                            }
                        } => result,
                    };
                    match preparation {
                        Ok(execution) => {
                            vendor_leases
                                .entry(execution.vendor_id().to_owned())
                                .or_insert_with(|| execution.clone());
                            prepared = Some(execution);
                            None
                        }
                        Err(error) => {
                            if error.is::<crate::plugin::execution::ProviderDisabledError>() {
                                Some(RouteFailure::new(
                                    super::ModelTurnError::new(
                                        "target_ineligible",
                                        "Target Provider is disabled",
                                    )
                                    .into(),
                                    false,
                                ))
                            } else {
                                Some(RouteFailure::new(error, false))
                            }
                        }
                    }
                } else {
                    None
                };
                if context.cancellation.is_cancelled() {
                    return Err(RuntimeError::Cancelled.into());
                }
                if !policy.retry_current() {
                    break;
                }
                if !self.route_target_output_matches(
                    &route.model_id,
                    target_provider_id.as_str(),
                    target_model_id.as_str(),
                    capability,
                ).await? || (requires_transparent_image_background && prepared.as_ref().is_some_and(|execution| {
                    !execution.descriptor().supports_transparent_image_background
                })) || (image_reference_count > 0 && prepared.as_ref().is_some_and(|execution| {
                    let selector = execution.provider().model_metadata.as_ref()
                        .and_then(|metadata| metadata.selector.as_deref());
                    image_reference_count > execution.descriptor().max_image_references_for(target_model_id.as_str(), selector)
                })) {
                    break;
                }
                let sent = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
                let result = if let Some(failure) = preparation_failure {
                    Err(failure)
                } else {
                    let mut attempt_context = clone_context(&context);
                    if capability == Capability::Search {
                        if let Some(level) = resolved_search_thinking_level(route, &target) {
                            attempt_context.metadata.insert(
                                "default_thinking_level".into(),
                                serde_json::Value::String(level),
                            );
                        } else {
                            attempt_context.metadata.remove("default_thinking_level");
                        }
                    }
                    attempt_context.send_admission = Some(crate::rpm::SendAdmission {
                        admission: self.rpm_admission.clone(),
                        root: context.root_request.clone(),
                        key: crate::rpm::DestinationKey::for_target(&target),
                        cancellation: context.cancellation.clone(),
                        deadline: context.deadline.clone(),
                        failure: std::sync::Arc::default(),
                        sent: sent.clone(),
                        upstream_state: None,
                        eligibility: Some(crate::rpm::runtime::SendEligibility {
                            storage: self.storage.clone(),
                            routes: self.model_cache.clone(),
                            admitted_component: prepared
                                .as_ref()
                                .expect("prepared execution exists after admission")
                                .pinned_component(),
                            admitted_provider_id: prepared
                                .as_ref()
                                .expect("prepared execution exists after admission")
                                .descriptor()
                                .provider_id
                                .clone(),
                            route_id: route.id.to_string(),
                            target: target.destination.clone(),
                            principal: principal.clone(),
                            authorization: super::ModelTurnAuthorization::CapabilityGrant,
                            health: policy.state().clone(),
                            target_key: selected_target_key(&target),
                            epoch: policy.current_epoch(),
                            single_attempt: policy.current_is_probe(),
                            capability,
                            requires_video: false,
                            requires_image,
                            image_reference_count,
                            requires_transparent_image_background,
                        }),
                    });
                    attempt_context.model_turn_id = Some(capability_observation.id.clone());
                    attempt_context.attempt_id = Some(attempt.id.clone());
                    Box::pin(self.execute_independent_attempt(
                        prepared
                            .as_mut()
                            .expect("prepared execution exists after admission"),
                        clone_request(&request),
                        attempt_context,
                        &vendor_leases,
                        &mut auth_recovered,
                        || {
                            policy.state().try_record_recovery_failure(
                                &selected_target_key(&target),
                                policy.current_epoch(),
                                target.target_retry_budget,
                                target.target_cooldown_ms,
                            )
                        },
                    ))
                    .await
                };
                match result {
                    Ok(execution) => {
                        let output_matches = matches!(
                            (&request, &execution.output),
                            (VendorRequest::Search(_), OperationOutput::Search(_))
                                | (VendorRequest::MediaImage(_), OperationOutput::MediaImage(_))
                        );
                        if !output_matches {
                            // 本地协议契约失败，不是上游错误。
                            attempt.finish(
                                "failed",
                                None,
                                Some("vendor_output_invalid".into()),
                                None,
                                Some(&crate::interaction_observation::FailureDiagnostic {
                                    source: Some("platform".into()),
                                    code: Some("vendor_output_invalid".into()),
                                    message: Some(
                                        "Vendor returned an output for the wrong operation".into(),
                                    ),
                                    status_code: None,
                                    upstream_code: None,
                                }),
                            );
                            anyhow::bail!("Vendor returned an output for the wrong operation");
                        }
                        let image_count = operation_image_count(&execution.output);
                        if let Some(usage) = operation_usage(&execution.output) {
                            attempt.confirm_usage_with_physical(usage, image_count, None, None);
                        } else if image_count.is_some() {
                            attempt.confirm_confirmed_usage(
                                crate::interaction_observation::ConfirmedUsage {
                                    image_count,
                                    ..Default::default()
                                },
                            );
                        } else {
                            attempt.record_unreported_usage();
                        }
                        attempt.finish("completed", None, None, None, None);
                        let target_id = selected_target_key(&target);
                        policy
                            .state()
                            .record_success(
                                policy.context(),
                                &target_id,
                                policy.current_epoch(),
                            )
                            .await;
                        policy.accept_current();
                        capability_observation.finish("completed");
                        let (provider_id, upstream_model) = target
                            .destination
                            .into_parts()
                            .expect("capability execution only selects provider targets");
                        return Ok(VendorRouteExecution {
                            output: execution.output,
                            publication: execution.publication,
                            provider_id: provider_id.into(),
                            upstream_model: upstream_model.into(),
                            target_id,
                        });
                    }
                    Err(failure) => {
                        if let Some(error) = failure.error.downcast_ref::<super::ModelTurnError>()
                            && matches!(
                                error.code.as_str(),
                                "target_rpm_busy" | "target_ineligible" | "target_purpose_mismatch"
                            )
                        {
                            if !sent.load(std::sync::atomic::Ordering::Acquire) {
                                policy.release_unsent_exception();
                            }
                            // 未发送的本地失败：来源固定为 platform，不能计入上游错误。
                            attempt.finish(
                                "failed",
                                None,
                                Some(error.code.clone()),
                                None,
                                Some(&crate::interaction_observation::FailureDiagnostic {
                                    source: Some("platform".into()),
                                    code: Some(error.code.clone()),
                                    message: Some(error.message.clone()),
                                    status_code: None,
                                    upstream_code: None,
                                }),
                            );
                            policy.skip_current();
                            if matches!(error.code.as_str(), "target_ineligible" | "target_purpose_mismatch") {
                                excluded.insert(selected_target_key(&target));
                                last_error = Some(failure);
                            }
                            continue 'targets;
                        }
                        // ADR-0111：确定性上游账号受限/需验证证据 → 持久化账号挂起。
                        if let Some(execution) = &prepared
                            && let Some(signal) = failure
                                .error
                                .downcast_ref::<RuntimeError>()
                                .and_then(RuntimeError::account_hold_signal)
                        {
                            self.record_provider_account_hold(
                                target_provider_id.as_str(),
                                execution.account_hold_evidence(&signal),
                            )
                            .await;
                        } else if let Some(execution) = &prepared
                            && execution.oauth_connection_id().is_none()
                            && crate::plugin::execution::is_credential_rejection(&failure.error)
                        {
                            // ADR-0073：上游确认的凭据拒绝按执行快照的凭据代际
                            // 条件写 Provider 失效；失败只记 warn，不影响重试决策。
                            self.mark_provider_credential_invalid(
                                target_provider_id.as_str(),
                                execution.credential_version(),
                            )
                            .await;
                        }
                        let secrets = context
                            .observer
                            .as_ref()
                            .map(crate::interaction_observation::RunObserver::protected_secrets);
                        let diagnostic = failure.diagnostic(secrets.as_ref());
                        attempt.finish(
                            "failed",
                            diagnostic.status_code,
                            Some(failure.code.to_owned()),
                            None,
                            Some(&diagnostic),
                        );
                        if failure.vendor_invalid_request {
                            policy.skip_current();
                            if let Some(vendor) = self
                                .storage
                                .providers()
                                .get(target_provider_id.as_str())
                                .await
                                .ok()
                                .flatten()
                                .and_then(|provider| {
                                    crate::router::vendor_rejection::normalize_vendor(
                                        provider.vendor.as_deref(),
                                    )
                                })
                            {
                                excluded_vendors.insert(vendor);
                            }
                            last_error = Some(failure);
                            break;
                        }
                        let Some(kind) = failure.retry_kind.clone() else {
                            return Err(failure.error);
                        };
                        if let Some(delay) = super::model_allowance_retry_after(
                            &target,
                            Some(&kind),
                            diagnostic.status_code,
                            failure.retry_after,
                        ) && super::suspend_model_allowance(self, &target, delay).await
                        {
                            policy.skip_current();
                            last_error = Some(failure);
                            break;
                        }
                        let disposition = policy.record_failure(
                            &target,
                            AttemptFailureSignal {
                                kind,
                                client_output_committed: false,
                                retry_after: failure.retry_after,
                                now_ms: self.route_policy_state.now_ms(),
                                jitter_sample: rand::random(),
                            },
                        );
                        let retry_after = failure.retry_after;
                        last_error = Some(failure);
                        match disposition {
                            AttemptFailureDisposition::RetrySame { delay } => {
                                // Retry-After 在首 Token 窗口内时完整等待；
                                // 总 deadline 放不下时保留上游错误并切换 Target。
                                if retry_after.is_some() && delay >= context.deadline.remaining() {
                                    policy.skip_current();
                                    break;
                                }
                                wait_for_retry(delay, &context, &vendor_leases).await?;
                            }
                            AttemptFailureDisposition::TryNextTarget => break,
                            AttemptFailureDisposition::Stop => {
                                return Err(last_error.expect("failed attempt").error);
                            }
                        }
                    }
                }
            }
            excluded.insert(selected_target_key(&target));
        }

        Err(last_error
            .map(|failure| failure.error)
            .unwrap_or_else(|| anyhow::anyhow!("Route has no eligible Target")))
            } => result,
        }
    }

    async fn execute_independent_attempt(
        &self,
        prepared: &mut PreparedVendorExecution,
        request: VendorRequest,
        mut context: VendorCallContext,
        route_leases: &BTreeMap<String, PreparedVendorExecution>,
        auth_recovered: &mut bool,
        allow_recovery: impl FnOnce() -> bool,
    ) -> Result<crate::plugin::VendorExecution, RouteFailure> {
        if prepared.oauth_connection_id().is_none() {
            return self
                .execute_independent_attempt_once(
                    prepared.clone(),
                    request,
                    &mut context,
                    route_leases,
                )
                .await;
        }
        match self
            .execute_independent_attempt_once(
                prepared.clone(),
                request.clone(),
                &mut context,
                route_leases,
            )
            .await
        {
            Ok(execution) => return Ok(execution),
            Err(failure) if crate::plugin::execution::is_credential_rejection(&failure.error) => {
                if *auth_recovered || !allow_recovery() {
                    self.mark_provider_credential_invalid(
                        prepared.provider_id(),
                        prepared.credential_version(),
                    )
                    .await;
                    return Err(failure);
                }
            }
            Err(failure) => return Err(failure),
        }
        self.admin_runtime()
            .recover_provider_auth_with_lease(
                self,
                prepared.provider_id(),
                prepared,
                context.cancellation.clone(),
                context.deadline.clone(),
                context.observer.as_ref(),
            )
            .await
            .map_err(|error| RouteFailure::new(error, true))?;
        *auth_recovered = true;
        let refreshed = self
            .prepare_vendor_execution_with_lease(
                prepared,
                prepared.provider_id(),
                prepared.provider().model.as_deref(),
                request.operation(),
                &context,
            )
            .await
            .map_err(|error| RouteFailure::new(error, false))?;
        // Keep the refreshed connection snapshot for ordinary retries too, while
        // retaining the Target's original component lease and recovery boundary.
        *prepared = refreshed;
        // 独立能力只在完整结果返回后提交，恢复可重发，但不重放失败事件。
        let result = self
            .execute_independent_attempt_once(prepared.clone(), request, &mut context, route_leases)
            .await;
        if let Err(failure) = &result
            && crate::plugin::execution::is_credential_rejection(&failure.error)
        {
            self.mark_provider_credential_invalid(
                prepared.provider_id(),
                prepared.credential_version(),
            )
            .await;
        }
        result
    }

    async fn execute_independent_attempt_once(
        &self,
        prepared: PreparedVendorExecution,
        request: VendorRequest,
        context: &mut VendorCallContext,
        route_leases: &BTreeMap<String, PreparedVendorExecution>,
    ) -> Result<crate::plugin::VendorExecution, RouteFailure> {
        let (events, mut receiver) = tokio::sync::mpsc::channel(32);
        let admission_failure = context
            .send_admission
            .as_ref()
            .map(|admission| admission.failure.clone());
        context.events = Some(events);
        let mut execution = Box::pin(self.execute_prepared_vendor(prepared, request, context));
        let mut result = None;
        let mut upstream_started = false;
        let mut event_failure = None;

        loop {
            tokio::select! {
                biased;
                _ = any_vendor_cancelled(route_leases) => {
                    result = Some(Err(RuntimeError::Cancelled.into()));
                    break;
                }
                event = receiver.recv() => match event {
                    Some(event) => consume_independent_event(
                        event,
                        &mut upstream_started,
                        &mut event_failure,
                    ),
                    None => break,
                },
                completed = &mut execution => {
                    result = Some(completed);
                    break;
                }
            }
        }
        if result.is_none() {
            result = Some(execution.await);
        }
        while let Ok(event) = receiver.try_recv() {
            consume_independent_event(event, &mut upstream_started, &mut event_failure);
        }
        let result = result
            .expect("Vendor execution result")
            .and_then(|execution| {
                if let Some(error) = event_failure {
                    Err(error)
                } else {
                    Ok(execution)
                }
            });
        if let Some(failure) = admission_failure.and_then(|failure| failure.lock().take()) {
            return Err(RouteFailure::new(failure.model_error().into(), false));
        }
        result.map_err(|error| RouteFailure::new(error, upstream_started))
    }
}

fn consume_independent_event(
    event: VendorEvent,
    upstream_started: &mut bool,
    failure: &mut Option<anyhow::Error>,
) {
    if event.publication.ensure_current().is_err() {
        failure.get_or_insert_with(|| anyhow::anyhow!("Vendor result can no longer be published"));
        return;
    }
    match event.event {
        RuntimeEvent::UpstreamStarted => *upstream_started = true,
        RuntimeEvent::Failed {
            kind,
            message,
            upstream_status,
        } => {
            failure.get_or_insert_with(|| {
                anyhow::Error::new(RuntimeError::from_guest(kind, message, upstream_status))
            });
        }
        _ => {
            failure.get_or_insert_with(|| {
                anyhow::anyhow!("Vendor emitted an invalid event for an independent operation")
            });
        }
    }
}

struct RouteFailure {
    error: anyhow::Error,
    retry_kind: Option<AiErrorKind>,
    retry_after: Option<Duration>,
    code: &'static str,
    /// 上游请求是否已经发出。取消、未发送的本地失败不得计入上游错误。
    upstream_started: bool,
    vendor_invalid_request: bool,
}

impl RouteFailure {
    fn new(error: anyhow::Error, upstream_started: bool) -> Self {
        let runtime = error.downcast_ref::<RuntimeError>();
        let upstream_status = runtime.and_then(RuntimeError::upstream_status);
        if runtime
            .and_then(RuntimeError::account_hold_signal)
            .is_some()
        {
            return Self {
                error,
                retry_kind: Some(AiErrorKind::AuthorizationError),
                retry_after: None,
                code: "provider_account_held",
                upstream_started: true,
                vendor_invalid_request: false,
            };
        }
        if runtime.is_some_and(RuntimeError::is_vendor_invalid_request) {
            return Self {
                error,
                retry_kind: Some(AiErrorKind::InvalidRequest),
                retry_after: None,
                code: "upstream_invalid_request",
                upstream_started: true,
                vendor_invalid_request: true,
            };
        }
        let retry_kind = runtime
            .filter(|runtime| upstream_started && runtime.is_upstream_failure())
            .map(|runtime| {
                runtime.model_error_kind().unwrap_or_else(|| {
                    upstream_status
                        .map(|status| AiError::kind_from_status(status, None))
                        .unwrap_or(AiErrorKind::Unknown)
                })
            })
            // 上下文超限与内容过滤是请求级错误，换 Target 只会重复同一失败。
            .filter(|kind| {
                !matches!(
                    kind,
                    AiErrorKind::ContextLengthExceeded | AiErrorKind::ContentFiltered
                )
            })
            .map(|kind| {
                // 错误类别可能合并不同 HTTP 状态；同 Target 重试范围不能因此扩大，
                // 但仍然是上游失败，按非瞬时失败直接换 Target。
                let transient_status =
                    upstream_status.is_none_or(super::is_retryable_same_target_status);
                if kind.is_retryable() && !transient_status {
                    AiErrorKind::Unknown
                } else {
                    kind
                }
            });
        let retry_after = runtime.and_then(RuntimeError::retry_after);
        let code = match runtime {
            Some(RuntimeError::Cancelled)
            | Some(RuntimeError::Plugin {
                kind: stravia_vendor_sdk::ErrorKind::Cancelled,
                ..
            }) => "cancelled",
            Some(RuntimeError::DeadlineExceeded)
            | Some(RuntimeError::Plugin {
                kind: stravia_vendor_sdk::ErrorKind::DeadlineExceeded,
                ..
            }) => "deadline_exceeded",
            _ if retry_kind.is_some() => "vendor_upstream_failed",
            _ => "vendor_operation_failed",
        };
        Self {
            error,
            retry_kind,
            retry_after,
            code,
            upstream_started,
            vendor_invalid_request: false,
        }
    }

    /// 尝试行错误来源。上游可用率只统计真正由上游产生、或上游已开始后
    /// 超时的失败；本地准备失败、未发送与取消保持 platform。
    /// `retry_kind` 会过滤请求级 4xx 且不表达取消，不能作为来源判定。
    fn diagnostic(
        &self,
        secrets: Option<&crate::interaction_observation::ProtectedSecrets>,
    ) -> crate::interaction_observation::FailureDiagnostic {
        use stravia_vendor_sdk::ErrorKind;
        let runtime = self.error.downcast_ref::<RuntimeError>();
        let upstream = runtime.is_some_and(|runtime| {
            runtime.is_upstream_failure()
                || crate::plugin::execution::is_credential_rejection(&self.error)
                || (self.upstream_started
                    && matches!(
                        runtime,
                        RuntimeError::DeadlineExceeded
                            | RuntimeError::Plugin {
                                kind: ErrorKind::DeadlineExceeded,
                                ..
                            }
                    ))
        });
        let mut message = runtime
            .and_then(RuntimeError::diagnostic_message)
            .map_or_else(|| self.error.to_string(), str::to_owned);
        if let Some(secrets) = secrets {
            secrets.text(&mut message);
        }
        let message = crate::interaction_observation::redact_text(&message);
        crate::interaction_observation::FailureDiagnostic {
            source: Some(if upstream { "upstream" } else { "platform" }.into()),
            code: Some(self.code.into()),
            message: Some(message),
            status_code: runtime.and_then(RuntimeError::upstream_status),
            upstream_code: None,
        }
    }
}

fn operation_usage(
    output: &OperationOutput,
) -> Option<&stravia_runtime_contract::protocol::ir::Usage> {
    match output {
        OperationOutput::Search(response) => response.usage.as_ref(),
        OperationOutput::MediaImage(response) => response.usage.as_ref(),
        _ => None,
    }
}

fn operation_image_count(output: &OperationOutput) -> Option<i64> {
    match output {
        OperationOutput::MediaImage(response) => i64::try_from(response.artifacts.len())
            .ok()
            .filter(|n| *n > 0),
        _ => None,
    }
}

fn clone_request(request: &VendorRequest) -> VendorRequest {
    request.clone()
}

fn resolved_search_thinking_level(
    route: &RouteConfig,
    target: &crate::router::SelectedTarget,
) -> Option<String> {
    use stravia_runtime_contract::thinking::{TargetThinkingControl, ThinkingLevel};

    let raw = route.default_thinking_level.as_deref()?;
    let level = ThinkingLevel::from_wire(raw).ok()?;
    let route_target = route
        .targets
        .iter()
        .find(|candidate| candidate.destination == target.destination);
    if let Some(mapping) = route_target.and_then(|candidate| {
        candidate
            .thinking_level_map
            .iter()
            .find(|row| row.level == level)
    }) {
        match &mapping.control {
            TargetThinkingControl::Effort { value } => {
                let normalized = value.trim();
                if stravia_runtime_contract::thinking::effort_is_off(normalized) {
                    return Some(ThinkingLevel::Off.as_str().to_owned());
                }
                if !normalized.is_empty() {
                    return Some(normalized.to_owned());
                }
            }
            TargetThinkingControl::Hidden => {}
        }
    }
    Some(level.as_str().to_owned())
}

fn clone_context(context: &VendorCallContext) -> VendorCallContext {
    let mut cloned = VendorCallContext::new(context.cancellation.clone(), context.deadline.clone());
    cloned.atomic_state = context.atomic_state.clone();
    cloned.history_boundary_candidate = context.history_boundary_candidate.clone();
    cloned.observer = context.observer.clone();
    cloned.model_turn_id = context.model_turn_id.clone();
    cloned.attempt_id = context.attempt_id.clone();
    cloned.websocket_affinity = context.websocket_affinity.clone();
    cloned.response_continuation_available = context.response_continuation_available.clone();
    cloned.client_headers = context.client_headers.clone();
    cloned.metadata = context.metadata.clone();
    cloned.root_request = context.root_request.clone();
    cloned.send_admission = context.send_admission.clone();
    cloned
}

fn estimated_input_tokens(request: &VendorRequest) -> u64 {
    let bytes = match request {
        VendorRequest::Search(request) => request.query.len(),
        VendorRequest::MediaImage(request) => request
            .references
            .iter()
            .fold(request.prompt.len(), |total, reference| {
                total.saturating_add(reference.bytes.len())
            }),
        _ => 0,
    };
    bytes.div_ceil(4) as u64
}

async fn wait_for_retry(
    delay: Duration,
    context: &VendorCallContext,
    vendor_leases: &BTreeMap<String, PreparedVendorExecution>,
) -> anyhow::Result<()> {
    tokio::select! {
        biased;
        _ = context.cancellation.cancelled() => Err(RuntimeError::Cancelled.into()),
        _ = any_vendor_cancelled(vendor_leases) => Err(RuntimeError::Cancelled.into()),
        () = context.deadline.wait() => {
            Err(RuntimeError::DeadlineExceeded.into())
        }
        _ = tokio::time::sleep(delay) => Ok(()),
    }
}

async fn any_vendor_cancelled(vendor_leases: &BTreeMap<String, PreparedVendorExecution>) {
    if vendor_leases.is_empty() {
        std::future::pending::<()>().await;
    }
    let mut cancellations = vendor_leases
        .values()
        .map(PreparedVendorExecution::cancelled)
        .collect::<FuturesUnordered<_>>();
    let _ = cancellations.next().await;
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn capability_failure_diagnostic_redacts_protected_secrets_and_standalone_keys() {
        let secrets = crate::interaction_observation::ProtectedSecrets::default();
        secrets.register(["PROVIDER_SECRET_9876543210"]);
        let failure = RouteFailure {
            error: anyhow::Error::new(RuntimeError::Plugin {
                kind: stravia_vendor_sdk::ErrorKind::Trapped,
                safe_summary: "upstream failed",
                diagnostic_message:
                    "upstream echoed PROVIDER_SECRET_9876543210 and sk-ant-api03-REALKEY1234567890 and AIzaSyREALGOOGLEKEY123456789"
                        .into(),
                upstream_status: Some(401),
            }),
            code: "upstream_error",
            retry_kind: None,
            retry_after: None,
            vendor_invalid_request: false,
            upstream_started: true,
        };
        let diagnostic = failure.diagnostic(Some(&secrets));
        let message = diagnostic.message.expect("diagnostic message");
        assert!(!message.contains("PROVIDER_SECRET_9876543210"), "{message}");
        assert!(
            !message.contains("sk-ant-api03-REALKEY1234567890"),
            "{message}"
        );
        assert!(
            !message.contains("AIzaSyREALGOOGLEKEY123456789"),
            "{message}"
        );
    }
}
