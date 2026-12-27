//! Model Turn Executor: one canonical Model Turn, no Orchestrator concerns.
//!
//! Callers submit a Principal, Effective Model Request, authorization,
//! optional forwarded upstream hints, and cancel / deadline. The live adapter
//! drives the `router::selection` attempt policy, first-output failover, and
//! Wasm Vendor execution through the host-owned transport boundary.

mod capability;
mod live;
pub(crate) mod preparer;
pub(crate) mod provider;
mod provider_route;
pub(crate) mod support;

/// 同目标可重试的瞬时 HTTP 状态码集合，主模型循环与独立能力路径共享。
pub(super) fn is_retryable_same_target_status(status: u16) -> bool {
    matches!(status, 408 | 429 | 500 | 502 | 503 | 529)
}

/// 后续选路没有可尝试的目标时，保留上次实际请求的失败。
fn preserves_attempt_failure(code: &str) -> bool {
    matches!(
        code,
        "model_unavailable"
            | "provider_unavailable"
            | "invalid_request"
            | "allowance_suspended"
            | "model_routing_hold"
    )
}

/// 只把超过首 Token 窗口的上游限流/额度信号转换为模型暂停；其他 Retry-After 仍走冷却策略。
fn model_allowance_retry_after(
    target: &crate::router::selector::SelectedTarget,
    kind: Option<&stravia_runtime_contract::protocol::ir::AiErrorKind>,
    status: Option<u16>,
    retry_after: Option<std::time::Duration>,
) -> Option<std::time::Duration> {
    use stravia_runtime_contract::protocol::ir::AiErrorKind;

    retry_after.filter(|&delay| {
        target.provider_id().is_some()
            && (status == Some(429)
                || matches!(
                    kind,
                    Some(AiErrorKind::QuotaExceeded | AiErrorKind::RateLimitError)
                ))
            && crate::router::selector::retry_after_exceeds_first_token(target, delay)
    })
}

/// 返回是否已持久化暂停；写失败保留原始上游错误并沿用原冷却策略。
async fn suspend_model_allowance(
    gateway: &crate::Gateway,
    target: &crate::router::selector::SelectedTarget,
    delay: std::time::Duration,
) -> bool {
    let Some((provider_id, model_id)) = target.destination.as_provider() else {
        return false;
    };
    let now = chrono::Utc::now();
    let observed_at = now.timestamp_micros();
    let delay_micros = i64::try_from(delay.as_nanos().div_ceil(1_000)).unwrap_or(i64::MAX);
    let until_ms = observed_at
        .saturating_add(delay_micros)
        .saturating_add(999)
        .div_euclid(1_000)
        .min(chrono::DateTime::<chrono::Utc>::MAX_UTC.timestamp_millis());
    let result = async {
        // 清单上的精确 ID 是暂停身份：同一模型的不同 Route 可使用宽松匹配名称。
        let model = gateway
            .storage
            .provider_models()
            .find(provider_id.as_str(), model_id.as_str())
            .await?
            .ok_or_else(|| anyhow::anyhow!("Provider Model no longer exists"))?;
        gateway
            .storage
            .providers()
            .record_model_allowance_suspension(
                provider_id.as_str(),
                &model.model_id,
                observed_at,
                until_ms,
            )
            .await?;
        gateway.notify_allowance_suspension_changed(provider_id.as_str(), Some(&model.model_id));
        Ok::<_, anyhow::Error>(())
    }
    .await;
    match result {
        Ok(()) => true,
        Err(error) => {
            tracing::warn!(%provider_id, %model_id, %error, "failed to suspend upstream model allowance");
            false
        }
    }
}

/// Whether a Route purpose permits this operation.
pub(crate) fn route_purpose_supports_capability(
    purpose: crate::db::models::RoutePurpose,
    capability: stravia_vendor_sdk::Capability,
) -> bool {
    use crate::db::models::RoutePurpose;
    use stravia_vendor_sdk::Capability;
    match capability {
        Capability::Search => purpose == RoutePurpose::WebSearch,
        Capability::MediaImage => purpose == RoutePurpose::ImageGeneration,
        _ => matches!(
            purpose,
            RoutePurpose::Inference | RoutePurpose::ImageGeneration
        ),
    }
}

#[cfg(test)]
mod route_purpose_tests {
    use super::route_purpose_supports_capability;
    use crate::db::models::RoutePurpose;
    use stravia_vendor_sdk::Capability;

    #[test]
    fn fingerprint_routing_hold_preserves_previous_attempt_error() {
        assert!(super::preserves_attempt_failure("model_routing_hold"));
        assert!(!super::preserves_attempt_failure("deadline_exceeded"));
    }

    #[test]
    fn operation_requires_matching_route_purpose() {
        for purpose in RoutePurpose::ALL {
            assert_eq!(
                route_purpose_supports_capability(purpose, Capability::Infer),
                matches!(
                    purpose,
                    RoutePurpose::Inference | RoutePurpose::ImageGeneration
                )
            );
            assert_eq!(
                route_purpose_supports_capability(purpose, Capability::Compact),
                matches!(
                    purpose,
                    RoutePurpose::Inference | RoutePurpose::ImageGeneration
                )
            );
            assert_eq!(
                route_purpose_supports_capability(purpose, Capability::Search),
                purpose == RoutePurpose::WebSearch
            );
            assert_eq!(
                route_purpose_supports_capability(purpose, Capability::MediaImage),
                purpose == RoutePurpose::ImageGeneration
            );
        }
    }
}

/// Static capability eligibility shared by route validation and the final send gate.
pub fn validate_target_capability(
    channel: &stravia_vendor_sdk::ChannelDescriptor,
    model_id: &str,
    model: Option<&crate::provider_models::ProviderModelRecord>,
    capability: stravia_vendor_sdk::Capability,
) -> anyhow::Result<()> {
    use stravia_vendor_sdk::Capability;
    anyhow::ensure!(
        channel.capabilities.contains(&capability),
        "Target Provider channel does not support {}",
        capability.as_str()
    );
    if !matches!(capability, Capability::Search | Capability::MediaImage) {
        anyhow::ensure!(
            model.is_none_or(|model| model.effective_available()),
            "Target Provider Model is unavailable"
        );
        return Ok(());
    }
    anyhow::ensure!(
        !model_id.trim().is_empty() && model_id.trim() != "*",
        "Target Provider Model is invalid"
    );
    let model = model.ok_or_else(|| anyhow::anyhow!("Target Provider Model is unavailable"))?;
    anyhow::ensure!(
        model.effective_available(),
        "Target Provider Model is unavailable"
    );
    let capabilities = model
        .metadata
        .extensions
        .get("capabilities")
        .and_then(serde_json::Value::as_array);
    if capability == Capability::MediaImage
        || capabilities.is_some_and(|values| {
            crate::provider_models::has_explicit_operation_capabilities(values)
        })
    {
        anyhow::ensure!(
            capabilities.is_some_and(|values| values.iter().any(|value| {
                value.as_str() == Some(capability.as_str())
                    || (capability == Capability::MediaImage
                        && value.as_str() == Some("image_output"))
            })),
            "Target Provider Model does not support {}",
            capability.as_str()
        );
    }
    Ok(())
}

pub(crate) use live::LiveModelTurnExecutor;
pub(crate) use live::generation_session_affinity;

use std::sync::{Arc, atomic::AtomicBool};
use std::time::Duration;

use async_trait::async_trait;

use crate::interaction_observation::RunObserver;
use stravia_runtime_contract::CancellationToken;
use stravia_runtime_contract::Deadline;
use stravia_runtime_contract::Principal;
use stravia_runtime_contract::hook::{GenerateExposureScope, ReadExposureScope, RouteContext};
use stravia_runtime_contract::protocol::ir::AiRequest;
#[cfg(any(test, feature = "test-support"))]
use stravia_runtime_contract::protocol::ir::{AiResponse, AiStreamDelta};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ModelTurnAuthorization {
    RouteBinding,
    /// 平台能力绑定内部 RouteKey；request.model 不按公开模型名解析。
    CapabilityGrant,
    /// 平台管理内部任务（已通过 Admin 边界鉴权）；绑定内部 RouteKey，不依赖用户 API Key。
    AdminInternal,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum ModelTurnPurpose {
    #[default]
    Generation,
    Compact,
}

#[derive(Clone)]
pub(crate) struct CompactionPublication {
    pub record_id: String,
    pub operation_id: String,
    pub model_turn_id: String,
    pub mode: crate::interaction_observation::CompactionMode,
    pub source_generation_id: Option<String>,
    pub state: stravia_runtime_contract::protocol::ir::AiItem,
    pub receipt: CompactionReceipt,
}

#[derive(Clone, Copy, Default, PartialEq, Eq)]
pub(crate) enum CompactionReceipt {
    #[default]
    Pending,
    Delivered,
}

pub(crate) type CompactionPublications = Arc<parking_lot::Mutex<Vec<CompactionPublication>>>;

pub(crate) fn new_tool_feedback_alias() -> String {
    format!(
        "{}{}",
        stravia_vendor_sdk::tool_feedback::ALIAS_PREFIX,
        uuid::Uuid::new_v4().simple()
    )
}

/// 从恢复继承后的客户端请求提取，不从改写后的隐藏轮次反推。
#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum NativeImageIntent {
    Absent,
    Optional,
    Forced,
}

impl NativeImageIntent {
    pub(crate) fn from_request(request: &AiRequest) -> Self {
        use stravia_runtime_contract::protocol::ir::{NativeToolKind, ToolChoice};
        if matches!(
            request.tool_choice,
            Some(ToolChoice::Native(NativeToolKind::ImageGeneration))
        ) {
            Self::Forced
        } else if stravia_protocol_codec::codec::open_responses::hosted_image_generation_requested(
            request,
        ) {
            if matches!(request.tool_choice, Some(ToolChoice::Required))
                && request.tools.as_ref().is_none_or(Vec::is_empty)
                && request.parameters.native_tools.iter().all(|tool| {
                    matches!(
                        tool,
                        stravia_runtime_contract::protocol::ir::NativeTool::ImageGeneration(_)
                    )
                })
            {
                Self::Forced
            } else {
                Self::Optional
            }
        } else {
            Self::Absent
        }
    }
}

/// 仅客户端推理携带；不写入可继承参数或 Vendor metadata。
pub(crate) struct ClientToolPlan {
    pub read: ReadExposureScope,
    /// Hook 授权的完整候选列表；每次尝试按实际出口独立投影。
    pub generation_models: Option<Arc<crate::media_generation::config::AvailableGenerationModels>>,
    pub generate_declared: bool,
    pub native_image: NativeImageIntent,
    pub activity_title: bool,
}

/// 模型轮次输入。客户端工具计划在同一轮所有目标尝试间共享。
pub struct TurnInput {
    pub(crate) client_tools: Option<ClientToolPlan>,
    /// Offered only by an enclosing loop that can handle an error-only tool result.
    pub(crate) tool_feedback_alias: Option<String>,
    pub purpose: ModelTurnPurpose,
    pub principal: Principal,
    /// Canonical input shared across attempts; target preparation owns its edits.
    pub request: Arc<AiRequest>,
    pub authorization: ModelTurnAuthorization,
    pub extra_headers: reqwest::header::HeaderMap,
    pub cancellation: CancellationToken,
    /// Shared idle deadline; vendor host-boundary activity keeps it alive.
    pub deadline: Deadline,
    pub(crate) allow_responses_websocket: bool,
    pub(crate) attachments_normalized: bool,
    pub(crate) observer: Option<RunObserver>,
    pub(crate) compaction_records: CompactionPublications,
    /// Authoritative lineage, atomic lease, parent Target, and History Boundary provenance.
    /// `None` triggers independent admission inside `LiveModelTurnExecutor`.
    pub(crate) lineage: Option<crate::generation_chain::TurnLineage>,
    pub(crate) root_request: crate::rpm::RootRequest,
    pub(crate) inference_admission: Option<Arc<crate::instance_window::InferenceAdmission>>,
}

impl TurnInput {
    pub fn new(principal: Principal, request: impl Into<Arc<AiRequest>>) -> Self {
        let mut request = request.into();
        Arc::make_mut(&mut request).normalize_parameters();
        Self {
            client_tools: None,
            tool_feedback_alias: None,
            purpose: ModelTurnPurpose::Generation,
            principal,
            request,
            authorization: ModelTurnAuthorization::RouteBinding,
            extra_headers: reqwest::header::HeaderMap::new(),
            cancellation: CancellationToken::new(),
            deadline: Deadline::from_now(Duration::from_secs(300)),
            allow_responses_websocket: true,
            attachments_normalized: false,
            observer: None,
            compaction_records: Arc::default(),
            lineage: None,
            root_request: crate::rpm::RootRequest::default(),
            inference_admission: None,
        }
    }

    pub(crate) fn with_tool_feedback_alias(mut self, alias: String) -> Self {
        self.tool_feedback_alias = Some(alias);
        self
    }

    pub fn with_authorization(mut self, authorization: ModelTurnAuthorization) -> Self {
        self.authorization = authorization;
        self
    }

    pub fn with_extra_headers(mut self, mut extra_headers: reqwest::header::HeaderMap) -> Self {
        normalize_request_headers(Arc::make_mut(&mut self.request), |name| {
            extra_headers
                .get(name)
                .and_then(|value| value.to_str().ok())
        });
        for name in PARAMETER_HEADERS {
            extra_headers.remove(*name);
        }
        self.extra_headers = extra_headers;
        self
    }

    pub fn with_execution(mut self, cancellation: CancellationToken, deadline: Deadline) -> Self {
        self.cancellation = cancellation;
        self.deadline = deadline;
        if let Some(lineage) = &self.lineage {
            lineage.link_cancellation(&self.cancellation);
        }
        self
    }

    pub(crate) fn with_lineage(mut self, lineage: crate::generation_chain::TurnLineage) -> Self {
        lineage.link_cancellation(&self.cancellation);
        self.lineage = Some(lineage);
        self
    }

    pub(crate) fn with_observer(mut self, observer: RunObserver) -> Self {
        self.observer = Some(observer);
        self
    }
}

pub(crate) const PARAMETER_HEADERS: &[&str] = &[
    "x-session-id",
    "session-id",
    "session_id",
    "conversation_id",
    "x-session-affinity",
    "x-opencode-session",
    "x-conversation-id",
    "x-claude-code-session-id",
    "x-client-request-id",
    "x-request-id",
    "thread-id",
    "parent-thread-id",
    "x-codex-thread-id",
    "x-codex-parent-thread-id",
    "x-parent-session-id",
    "forked-from-thread-id",
    "x-codex-forked-from-thread-id",
    "x-context-window-id",
    "x-codex-context-window-id",
    "x-turn-id",
    "x-codex-turn-id",
    "x-parent-turn-id",
    "x-codex-parent-turn-id",
    "x-root-turn-id",
    "x-codex-root-turn-id",
    "x-codex-installation-id",
    "x-codex-window-id",
    "x-codex-turn-state",
    "x-codex-turn-metadata",
    "x-codex-routing-hint",
    "x-codex-beta-features",
    "x-openai-subagent",
];

pub(crate) fn normalize_request_headers<'a>(
    request: &mut AiRequest,
    get: impl Fn(&str) -> Option<&'a str>,
) {
    request.parameters.normalize_headers(&get);
}

use stravia_runtime_contract::model_turn::{CanonicalEvent, CanonicalEventStream, ModelTurnError};

pub(crate) fn allowance_suspended_error() -> ModelTurnError {
    ModelTurnError::new(
        "allowance_suspended",
        "All Targets for this model are paused because their upstream allowance is exhausted.",
    )
}

pub(crate) fn account_held_error() -> ModelTurnError {
    ModelTurnError::new(
        "account_held",
        "All Targets for this model are held pending manual account verification or reset.",
    )
}

pub(crate) fn mixed_allowance_exclusions_error() -> ModelTurnError {
    ModelTurnError::new("provider_unavailable", "No eligible Target remains")
}

#[derive(Clone)]
pub(crate) struct UpstreamErrorResponse;

#[derive(Clone)]
pub(crate) struct VendorPublication {
    provider: Arc<crate::plugin::store::EffectiveProvider>,
    current: Arc<parking_lot::Mutex<Option<crate::plugin::VendorPublicationFence>>>,
}

impl std::fmt::Debug for VendorPublication {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("VendorPublication")
            .field("available", &self.current.lock().is_some())
            .finish()
    }
}

impl VendorPublication {
    pub(crate) fn publish(&self, publication: crate::plugin::VendorPublicationFence) {
        *self.current.lock() = Some(publication);
    }

    pub(crate) fn current(&self) -> anyhow::Result<crate::plugin::VendorPublicationFence> {
        self.current
            .lock()
            .clone()
            .ok_or_else(|| anyhow::anyhow!("Vendor result has no publication fence"))
    }

    pub(crate) async fn write_fence(
        &self,
    ) -> anyhow::Result<tokio::sync::OwnedRwLockReadGuard<()>> {
        self.current()?.write_fence().await
    }
}

/// 一次最终写入可包含多轮、甚至多个 Vendor 的结果。先逐结果校验，再按
/// 活动锁的进程内稳定顺序去重取读锁，避免两个反向跨 Vendor 提交与更新写锁互锁；
/// 全部锁到手后再次逐结果校验，保证去重没有跳过各自的 caller/deadline/epoch。
pub(crate) async fn vendor_write_fences(
    publications: &[crate::plugin::VendorPublicationFence],
) -> anyhow::Result<Vec<tokio::sync::OwnedRwLockReadGuard<()>>> {
    for publication in publications {
        publication.ensure_current()?;
    }
    let mut activities = publications.to_vec();
    activities.sort_by_key(crate::plugin::VendorPublicationFence::activity_order_key);
    activities.dedup_by(|right, left| left.same_activity(right));

    let mut guards = Vec::with_capacity(activities.len());
    for activity in &activities {
        guards.push(activity.write_fence().await?);
    }
    for publication in publications {
        publication.ensure_current()?;
    }
    Ok(guards)
}

#[derive(Debug, Clone)]
pub struct TargetIdentity {
    pub actual_model: String,
    pub provider_id: String,
    pub target_id: String,
    pub(crate) namespace: String,
    pub(crate) thinking_authority: String,
    pub(crate) protocol_hint: String,
    pub(crate) response_continuation_available: Arc<AtomicBool>,
    pub(crate) publication: Option<VendorPublication>,
}

impl TargetIdentity {
    pub(crate) fn protocol_identity(
        &self,
    ) -> Option<stravia_runtime_contract::protocol::ids::ProtocolIdentity> {
        (!self.protocol_hint.is_empty()).then(|| self.protocol_hint.clone().into())
    }

    pub(crate) fn thinking_source(
        &self,
    ) -> stravia_runtime_contract::thinking_provenance::ThinkingSource {
        stravia_runtime_contract::thinking_provenance::ThinkingSource {
            namespace: self.namespace.clone(),
            protocol: self.protocol_identity(),
            actual_model: self.actual_model.clone(),
            target_id: self.target_id.clone(),
            authority: Some(self.thinking_authority.clone()),
            issued: Vec::new(),
        }
    }
}

/// 已选定 Target 的模型轮次；执行范围对应最终提供给该 Target 的工具。
pub struct ModelTurn {
    pub(crate) generate_scope: GenerateExposureScope,
    pub(crate) tool_feedback_enabled: bool,
    pub(crate) model_turn_id: String,
    pub(crate) provider_request: Arc<AiRequest>,
    pub route: RouteContext,
    pub target: TargetIdentity,
    pub output: CanonicalEventStream,
    pub(crate) streamed: bool,
}

impl ModelTurn {
    #[cfg(any(test, feature = "test-support"))]
    pub(crate) fn in_memory(
        route: RouteContext,
        request: AiRequest,
        events: impl IntoIterator<Item = Result<CanonicalEvent, ModelTurnError>>,
    ) -> Self {
        let events = events.into_iter().collect::<Vec<_>>();
        Self {
            generate_scope: GenerateExposureScope::default(),
            tool_feedback_enabled: false,
            model_turn_id: stravia_runtime_contract::identifier::new_type_id(
                stravia_runtime_contract::identifier::prefix::TRN,
            ),
            target: TargetIdentity {
                actual_model: request.model.clone(),
                provider_id: route.provider_id.clone(),
                target_id: route.target_id.clone(),
                namespace: String::new(),
                thinking_authority: String::new(),
                protocol_hint: String::new(),
                response_continuation_available: Arc::new(AtomicBool::new(false)),
                publication: None,
            },
            provider_request: Arc::new(request),
            route,
            output: Box::pin(futures::stream::iter(events)),
            streamed: false,
        }
    }
}

#[async_trait]
pub trait ModelTurnExecutor: Send + Sync {
    async fn execute(&self, input: TurnInput) -> Result<ModelTurn, ModelTurnError>;
}

pub(crate) struct UnreachableModelTurnExecutor;

#[async_trait]
impl ModelTurnExecutor for UnreachableModelTurnExecutor {
    async fn execute(&self, _input: TurnInput) -> Result<ModelTurn, ModelTurnError> {
        Err(ModelTurnError::new(
            "internal_error",
            "Model Turn Executor is not assembled",
        ))
    }
}

pub(crate) fn unreachable_executor() -> Arc<dyn ModelTurnExecutor> {
    Arc::new(UnreachableModelTurnExecutor)
}

#[cfg(any(test, feature = "test-support"))]
#[derive(Clone)]
pub struct InMemoryModelTurnExecutor {
    responses:
        Arc<parking_lot::Mutex<std::collections::VecDeque<Result<AiResponse, ModelTurnError>>>>,
    requests: Arc<parking_lot::Mutex<Vec<AiRequest>>>,
}

#[cfg(any(test, feature = "test-support"))]
impl InMemoryModelTurnExecutor {
    pub fn scripted(responses: impl IntoIterator<Item = AiResponse>) -> Self {
        Self {
            responses: Arc::new(parking_lot::Mutex::new(
                responses.into_iter().map(Ok).collect(),
            )),
            requests: Arc::new(parking_lot::Mutex::new(Vec::new())),
        }
    }

    pub fn requests(&self) -> Vec<AiRequest> {
        self.requests.lock().clone()
    }
}

#[cfg(any(test, feature = "test-support"))]
#[async_trait]
impl ModelTurnExecutor for InMemoryModelTurnExecutor {
    async fn execute(&self, input: TurnInput) -> Result<ModelTurn, ModelTurnError> {
        let request = input.request.as_ref().clone();
        self.requests.lock().push(request.clone());
        let response = self
            .responses
            .lock()
            .pop_front()
            .expect("scripted Model Turn")?;
        let route = RouteContext {
            model_id: request.model.clone(),
            provider_id: "in-memory".into(),
            target_id: "in-memory".into(),
            egress: None,
        };
        Ok(ModelTurn::in_memory(
            route,
            request,
            [
                Ok(CanonicalEvent::Delta(AiStreamDelta::TextDelta(
                    response.output_text(),
                ))),
                Ok(CanonicalEvent::Completed(Box::new(response))),
            ],
        ))
    }
}

#[cfg(test)]
mod tests;
