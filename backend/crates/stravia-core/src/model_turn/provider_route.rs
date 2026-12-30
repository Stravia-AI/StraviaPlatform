//! Provider Route 的首输出前尝试边界。协议适配器只执行一次，不能自行换目标或等待重试。
use std::collections::HashSet;
use std::sync::{
    Arc,
    atomic::{AtomicBool, Ordering},
};
use std::time::Duration;

use super::ModelTurnError;
use crate::Gateway;
use crate::db::models::RouteConfig;
use crate::router::{
    AttemptFailureDisposition, RouteAttemptPolicy, selected_target_key,
    selector::{AttemptFailureSignal, SelectedTarget},
    vendor_rejection::RejectionScope,
};
use stravia_runtime_contract::{
    CancellationToken, Deadline, Principal,
    protocol::ir::{AiErrorKind, CanonicalPrefixView},
};
use stravia_vendor_sdk::Capability;

pub(super) struct ProviderRoute<'a> {
    pub gateway: &'a Gateway,
    pub principal: &'a Principal,
    pub route: &'a RouteConfig,
    pub prefix: &'a CanonicalPrefixView,
    pub capability: Capability,
    pub cancellation: &'a CancellationToken,
    pub deadline: &'a Deadline,
}

pub(super) enum Outcome<T, F> {
    Success(T),
    Skip,
    Failed(Failure<F>),
}

pub(super) enum Action {
    Local {
        reroute: bool,
    },
    Request,
    Vendor,
    Protocol,
    Upstream {
        kind: Option<AiErrorKind>,
        retry_same: bool,
        transport_failure: bool,
        retry_after: Option<Duration>,
        status: Option<u16>,
    },
}

pub(super) struct Failure<F> {
    pub error: F,
    pub code: String,
    pub action: Action,
    pub terminal: bool,
}

impl<F> Failure<F> {
    fn preserve(&self, code: &str) -> bool {
        super::preserves_attempt_failure(code)
            || matches!(code, "target_rpm_exceeded" | "deadline_exceeded")
                && matches!(
                    self.action,
                    Action::Upstream {
                        kind: Some(AiErrorKind::QuotaExceeded),
                        ..
                    }
                )
    }
}

/// 在发送前被取消、资格检查失败或本地准备提前返回时，归还根请求冷却例外。
pub(super) struct Attempt<'a> {
    pub policy: &'a mut RouteAttemptPolicy,
    pub target: &'a SelectedTarget,
    pub excluded: &'a HashSet<String>,
    pub previous: Option<&'a str>,
    pub sent: Arc<AtomicBool>,
}

impl Drop for Attempt<'_> {
    fn drop(&mut self) {
        if !self.sent.load(Ordering::Acquire) {
            self.policy.release_unsent_exception();
        }
    }
}

#[async_trait::async_trait]
pub(super) trait ProviderOperation: Send {
    type Output;
    type Failure;
    type Error: From<ModelTurnError>;
    type Retry: Default;

    async fn select(
        &mut self,
        route: &ProviderRoute<'_>,
        excluded: &HashSet<String>,
        vendors: &HashSet<String>,
    ) -> Result<RouteAttemptPolicy, ModelTurnError>;
    async fn execute(
        &mut self,
        route: &ProviderRoute<'_>,
        attempt: Attempt<'_>,
        retry: &mut Self::Retry,
    ) -> Result<Outcome<Self::Output, Self::Failure>, Self::Error>;
    async fn cancelled(&mut self) {
        std::future::pending::<()>().await
    }
    fn interrupt(&self) -> Self::Error;
    fn selection_error(error: ModelTurnError) -> Self::Error {
        error.into()
    }
    fn finish(&self, last: Option<Self::Failure>) -> Self::Error;
}

impl ProviderRoute<'_> {
    pub async fn run<O: ProviderOperation>(&self, mut operation: O) -> Result<O::Output, O::Error> {
        let mut last: Option<Failure<O::Failure>> = None;
        let mut excluded = HashSet::new();
        // 推理选择器还会处理内容过滤和已拒绝全部厂商的错误；独立能力没有 IR 选路阶段。
        let mut vendors = HashSet::new();
        if self.capability != Capability::Infer
            && let Some(RejectionScope::Vendors(rejected)) = self
                .gateway
                .route_policy_state
                .request_rejection(self.principal, &self.route.id, self.prefix)
                .await
        {
            vendors.extend(rejected);
        }
        'targets: loop {
            if self.cancellation.is_cancelled() {
                return Err(operation.interrupt());
            }
            let mut policy = match operation.select(self, &excluded, &vendors).await {
                Ok(policy) => policy,
                Err(error)
                    if last
                        .as_ref()
                        .is_some_and(|failure| failure.preserve(&error.code)) =>
                {
                    break;
                }
                Err(error) => return Err(O::selection_error(error)),
            };
            let Some(target) = policy.next_healthy() else {
                break;
            };
            let key = selected_target_key(&target);
            let mut retry = O::Retry::default();
            loop {
                let attempt = Attempt {
                    policy: &mut policy,
                    target: &target,
                    excluded: &excluded,
                    previous: last.as_ref().map(|f| f.code.as_str()),
                    sent: Arc::default(),
                };
                if self.cancellation.is_cancelled() {
                    return Err(operation.interrupt());
                }
                let Some((provider, model)) = target.destination.as_provider() else {
                    break;
                };
                if !attempt.policy.retry_current()
                    || !self
                        .gateway
                        .route_target_output_matches(
                            &self.route.model_id,
                            provider.as_str(),
                            model.as_str(),
                            self.capability,
                        )
                        .await
                        .map_err(|error| {
                            O::selection_error(ModelTurnError::new(
                                "route_purpose_unavailable",
                                error.to_string(),
                            ))
                        })?
                {
                    break;
                }
                let failure = match operation.execute(self, attempt, &mut retry).await? {
                    Outcome::Success(value) => {
                        policy.accept_current();
                        return Ok(value);
                    }
                    Outcome::Skip => break,
                    Outcome::Failed(failure) => failure,
                };
                match failure.code.as_str() {
                    "target_rpm_busy" => continue 'targets,
                    "target_ineligible"
                    | "target_purpose_mismatch"
                    | "native_image_generation_unsupported" => {
                        if !last.as_ref().is_some_and(|f| {
                            matches!(
                                f.action,
                                Action::Upstream { .. } | Action::Vendor | Action::Protocol
                            )
                        }) {
                            last = Some(failure);
                        }
                        break;
                    }
                    _ => {}
                }
                let disposition = match &failure.action {
                    Action::Local { reroute: true } if !failure.terminal => {
                        AttemptFailureDisposition::TryNextTarget
                    }
                    // Deterministic decode failures can fail over, but are not a health signal.
                    Action::Protocol if !failure.terminal => {
                        AttemptFailureDisposition::TryNextTarget
                    }
                    Action::Local { .. } | Action::Request | Action::Protocol => {
                        AttemptFailureDisposition::Stop
                    }
                    Action::Vendor => {
                        if failure.terminal {
                            return Err(operation.finish(Some(failure.error)));
                        }
                        if let Some(vendor) = provider_vendor(self.gateway, provider.as_str()).await
                        {
                            self.gateway
                                .route_policy_state
                                .record_vendor_rejection(
                                    self.principal,
                                    &self.route.id,
                                    self.prefix,
                                    &vendor,
                                )
                                .await;
                            vendors.insert(vendor);
                        }
                        AttemptFailureDisposition::TryNextTarget
                    }
                    Action::Upstream {
                        kind,
                        retry_same,
                        transport_failure,
                        retry_after,
                        status,
                    } => {
                        if let Some(delay) = super::model_allowance_retry_after(
                            &target,
                            kind.as_ref(),
                            *status,
                            *retry_after,
                        ) && super::suspend_model_allowance(self.gateway, &target, delay).await
                        {
                            if failure.terminal {
                                return Err(operation.finish(Some(failure.error)));
                            }
                            last = Some(failure);
                            break;
                        }
                        // 同一类别可能覆盖多个 HTTP 状态；只有传输故障可绕过状态码限制。
                        if let Some(kind) = kind
                            && !failure.terminal
                            && *retry_same
                            && (*transport_failure
                                || !kind.is_retryable()
                                || status.is_none_or(super::is_retryable_same_target_status))
                        {
                            policy.record_failure(
                                &target,
                                AttemptFailureSignal {
                                    kind: kind.clone(),
                                    client_output_committed: false,
                                    retry_after: *retry_after,
                                },
                            )
                        } else {
                            policy.state().record_failure_with_retry_after(
                                &target,
                                policy.current_epoch(),
                                *retry_after,
                            );
                            if failure.terminal || kind.is_none() {
                                return Err(operation.finish(Some(failure.error)));
                            }
                            AttemptFailureDisposition::TryNextTarget
                        }
                    }
                };
                match disposition {
                    AttemptFailureDisposition::RetrySame { delay } => {
                        // 不能缩短 Retry-After 后提前重发。
                        if matches!(
                            failure.action,
                            Action::Upstream {
                                retry_after: Some(_),
                                ..
                            }
                        ) && delay >= self.deadline.remaining()
                        {
                            last = Some(failure);
                            break;
                        }
                        last = Some(failure);
                        tokio::select! {
                            biased;
                            _ = self.cancellation.cancelled() => return Err(operation.interrupt()),
                            _ = operation.cancelled() => return Err(operation.interrupt()),
                            () = self.deadline.wait() => return Err(operation.interrupt()),
                            _ = tokio::time::sleep(delay) => {}
                        }
                    }
                    AttemptFailureDisposition::TryNextTarget => {
                        last = Some(failure);
                        break;
                    }
                    AttemptFailureDisposition::Stop => {
                        return Err(operation.finish(Some(failure.error)));
                    }
                }
            }
            policy.skip_current();
            excluded.insert(key);
        }
        Err(operation.finish(last.map(|failure| failure.error)))
    }
}

async fn provider_vendor(gateway: &Gateway, provider_id: &str) -> Option<String> {
    match gateway.storage.providers().get(provider_id).await {
        Ok(provider) => provider.and_then(|provider| {
            crate::router::vendor_rejection::normalize_vendor(provider.vendor.as_deref())
        }),
        Err(error) => {
            tracing::warn!(%error, "failed to resolve rejected Vendor");
            None
        }
    }
}
