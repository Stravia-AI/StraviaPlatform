use std::collections::BTreeMap;
use std::sync::{Arc, atomic::AtomicBool};

use serde_json::Value;
use stravia_runtime_contract::protocol::ir::AiRequest;
use stravia_runtime_contract::{CancellationToken, Deadline};
use stravia_vendor_runtime::{LoadedPlugin, RuntimeEvent};
#[cfg(test)]
use stravia_vendor_sdk::ErrorKind;
use stravia_vendor_sdk::{
    AllowanceRequest, AuthRequest, ConfigValidationRequest, DiscoverRequest, MediaImageRequest,
    Operation, OperationInput, OperationOutput, ProviderSnapshot, SearchRequest,
};
use tokio::sync::{Mutex, mpsc};

use crate::db::models::ProviderCredentialVersion;

use super::lifecycle::{VendorOperation, VendorPublicationFence};
use super::manager::AdmittedPlugin;
use super::permissions::NetworkPolicy;
use super::store::{PluginStorageError, PluginStore};

mod dispatch;
#[cfg(test)]
pub(crate) mod host_services;
#[cfg(not(test))]
mod host_services;
mod prepare;
mod probe_retry;
mod secrets;
mod snapshot;
mod state;

#[cfg(test)]
mod alignment_tests;

#[cfg(test)]
mod tests;

pub use dispatch::is_credential_rejection;
#[cfg(test)]
pub(crate) use host_services::released_compat_services;
use host_services::{ScopedHostServices, StateScope};
pub use probe_retry::ProbeRetry;
use secrets::register_provider_state_secrets;
#[cfg(test)]
use {
    crate::Gateway, snapshot::provider_snapshot, std::sync::atomic::Ordering,
    stravia_vendor_runtime::RuntimeError,
};

/// Returned when a Provider is disabled during vendor execution preparation.
#[derive(Debug, thiserror::Error)]
#[error("provider is disabled")]
pub(crate) struct ProviderDisabledError;

#[derive(Debug, Clone)]
pub enum VendorRequest {
    Infer(Arc<AiRequest>),
    Compact(Arc<AiRequest>),
    Search(SearchRequest),
    MediaImage(MediaImageRequest),
    Auth(AuthRequest),
    Discover(DiscoverRequest),
    Allowance(AllowanceRequest),
    ConfigValidation(ConfigValidationRequest),
    ConnectionCheck(stravia_vendor_sdk::ConnectionCheckRequest),
}

impl VendorRequest {
    fn encode_for_host(
        self,
        provider: ProviderSnapshot,
    ) -> Result<
        (
            stravia_vendor_sdk::wit::types::OperationKind,
            stravia_vendor_runtime::ExecutionInput,
        ),
        stravia_vendor_sdk::PluginError,
    > {
        let operation = self.operation();
        let input = match self {
            Self::Infer(mut request) | Self::Compact(mut request) => {
                // 按本次 Target 限制显式预算，不能污染重试到其他 Target 的原请求。
                if let Some(explicit) = request.generation.max_tokens {
                    let capped = provider.output_budget(Some(explicit));
                    if capped != explicit {
                        Arc::make_mut(&mut request).generation.max_tokens = Some(capped);
                    }
                }
                if operation == Operation::Infer {
                    return Ok((
                        operation.into(),
                        stravia_vendor_runtime::ExecutionInput::Inference {
                            provider: provider.encode_for_host()?,
                            request,
                        },
                    ));
                }
                let (provider, input) =
                    stravia_vendor_runtime::encode_protocol_selection(&provider, &request)?;
                return Ok((
                    operation.into(),
                    stravia_vendor_sdk::wit::types::OperationInput { provider, input }.into(),
                ));
            }
            Self::Search(request) => OperationInput::Search { provider, request },
            Self::MediaImage(request) => OperationInput::MediaImage { provider, request },
            Self::Auth(request) => OperationInput::Auth { provider, request },
            Self::Discover(request) => OperationInput::Discover { provider, request },
            Self::Allowance(request) => OperationInput::Allowance { provider, request },
            Self::ConfigValidation(request) => {
                OperationInput::ConfigValidation { provider, request }
            }
            Self::ConnectionCheck(request) => OperationInput::ConnectionCheck { provider, request },
        };
        input
            .encode_for_host()
            .map(|(op, input)| (op, input.into()))
    }

    pub(crate) fn operation(&self) -> Operation {
        match self {
            Self::Infer(_) => Operation::Infer,
            Self::Compact(_) => Operation::Compact,
            Self::Search(_) => Operation::Search,
            Self::MediaImage(_) => Operation::MediaImage,
            Self::Auth(_) => Operation::Auth,
            Self::Discover(_) => Operation::Discover,
            Self::Allowance(_) => Operation::Allowance,
            Self::ConfigValidation(_) => Operation::ConfigValidation,
            Self::ConnectionCheck(_) => Operation::ConnectionCheck,
        }
    }
}

pub struct VendorEvent {
    pub(crate) event: RuntimeEvent,
    pub(crate) publication: VendorPublicationFence,
}

pub struct VendorExecution {
    pub output: OperationOutput,
    pub publication: VendorPublicationFence,
    /// Persisted credential generation actually used by the successful attempt.
    /// Unpersisted sessions have neither a version nor an OAuth connection.
    pub credential_version: Option<ProviderCredentialVersion>,
    pub oauth_connection_id: Option<String>,
    /// Exact protocol hint pinned from the acquired component snapshot.
    pub protocol: String,
}

/// OAuth 恢复和失效标记会推进版本，失败写回不能继续使用准备阶段的旧版本。
#[derive(Debug, thiserror::Error)]
#[error("vendor operation failed for its captured credential generation")]
pub struct VendorFailureCredentialVersion(pub ProviderCredentialVersion);

#[derive(Clone, Debug)]
pub(crate) struct AtomicConversationContext {
    pub(crate) principal: String,
    pub(crate) admission_id: String,
    pub(crate) atomic_lease_id: String,
}

pub(crate) struct ModelTurnRegistration {
    model_turn_id: String,
    atomic_state: AtomicConversationContext,
    atomic_lease: Option<crate::plugin::atomic_lease::AtomicLeaseGuard>,
    state: Mutex<Option<u64>>,
}

impl ModelTurnRegistration {
    pub(crate) fn new(model_turn_id: String, atomic_state: AtomicConversationContext) -> Self {
        Self {
            model_turn_id,
            atomic_state,
            atomic_lease: None,
            state: Mutex::new(None),
        }
    }

    pub(crate) fn with_atomic_lease(
        mut self,
        atomic_lease: Option<crate::plugin::atomic_lease::AtomicLeaseGuard>,
    ) -> Self {
        self.atomic_lease = atomic_lease;
        self
    }

    pub(crate) fn atomic_lease(&self) -> Option<&crate::plugin::atomic_lease::AtomicLeaseGuard> {
        self.atomic_lease.as_ref()
    }

    async fn register(
        &self,
        store: &PluginStore,
        provider_id: &str,
    ) -> Result<super::store::ModelTurnCursor, PluginStorageError> {
        let mut state = self.state.lock().await;
        if let Some(lease) = &self.atomic_lease {
            lease.flush_pending_model_turns().await?;
        }
        let cursor = store
            .register_model_turn(&self.atomic_state, &self.model_turn_id, provider_id, *state)
            .await?;
        *state = Some(cursor.index);
        Ok(cursor)
    }
}

/// 单次尝试是否具备「同 `attempt_id` 续接回退全量重放」资格的单一事实源。
///
/// 由 `model_turn::live` 的真实回退分支与 `PrefixDiagnosticsEmitter` 共享，确保：
/// - `compact || continuation_replayed` 下绝不再触发同 `attempt_id` 续接回退；
/// - `ContinuationUnavailable` 仅在保留了本地 fallback 请求（`has_fallback`）时回退/取消发射；
/// - `ContinuationNotFound` 在非 `compact` 且未重放时均可回退/取消发射——除宿主注入或客户端携带
///   `parameters.continuation` 外，也覆盖插件内部自管理的原生续接（如 Claude Code Message Threads）；
/// - 其余终态失败绝不取消发射，由 `Drop` 兜底落盘唯一 1 条诊断。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub(crate) struct ContinuationFallbackPolicy {
    pub(crate) allow_unavailable_replay: bool,
    pub(crate) allow_not_found_replay: bool,
}

impl ContinuationFallbackPolicy {
    pub(crate) const fn new(
        compact: bool,
        continuation_replayed: bool,
        has_fallback: bool,
    ) -> Self {
        if compact || continuation_replayed {
            Self {
                allow_unavailable_replay: false,
                allow_not_found_replay: false,
            }
        } else {
            Self {
                allow_unavailable_replay: has_fallback,
                allow_not_found_replay: true,
            }
        }
    }

    pub(crate) const fn may_retry_same_attempt(self) -> bool {
        self.allow_unavailable_replay || self.allow_not_found_replay
    }

    pub(crate) fn retry_eligible_for_kind(self, kind: &stravia_vendor_sdk::ErrorKind) -> bool {
        match kind {
            stravia_vendor_sdk::ErrorKind::ContinuationUnavailable => self.allow_unavailable_replay,
            stravia_vendor_sdk::ErrorKind::ContinuationNotFound => self.allow_not_found_replay,
            _ => false,
        }
    }

    pub(crate) fn retry_eligible_for_code(self, code: &str) -> bool {
        match code {
            "continuation_unavailable" => self.allow_unavailable_replay,
            "continuation_not_found" => self.allow_not_found_replay,
            _ => false,
        }
    }
}

/// 仅在存在活跃观测 sink 时构造的前缀诊断种子，交由宿主派发层补齐轨迹世代与编码降级计数后发射。
#[derive(Debug, Clone)]
pub(crate) struct PrefixDiagnosticsSeed {
    pub(crate) controls_hash_prefix: String,
    pub(crate) total_items: u32,
    pub(crate) matched_prefix_units: Option<u32>,
    pub(crate) total_units: u32,
    pub(crate) divergence_item_index: Option<u32>,
    pub(crate) affinity_source: Option<String>,
    pub(crate) protected_reasoning_stripped_count: u32,
    pub(crate) configuration_updates_removed_count: u32,
    pub(crate) inline_boundary_preserved: bool,
    pub(crate) continuation_trimmed_items: u32,
    /// 与 `model_turn::live` 共享的续接回退判定策略。
    pub(crate) continuation_fallback: ContinuationFallbackPolicy,
}

#[cfg(test)]
type OperationMetadataObserver = Arc<std::sync::Mutex<Option<BTreeMap<String, Value>>>>;

/// 仅在插件原样透传本次只读检查的宿主传输失败时附加，不依赖错误文案分类。
#[derive(Debug, thiserror::Error)]
#[error("{0}")]
struct TransientProbeFailure(String);

pub struct VendorCallContext {
    pub(crate) model_turn_registration: Option<Arc<ModelTurnRegistration>>,
    pub(crate) history_boundary_candidate:
        Option<crate::generation_chain::HistoryBoundaryCandidate>,
    pub(crate) atomic_state: Option<AtomicConversationContext>,
    pub cancellation: CancellationToken,
    pub deadline: Deadline,
    pub events: Option<mpsc::Sender<VendorEvent>>,
    pub observer: Option<crate::interaction_observation::RunObserver>,
    pub operation_sink: Option<Arc<dyn crate::flight_recorder::OperationSink>>,
    pub model_turn_id: Option<String>,
    pub attempt_id: Option<String>,
    pub websocket_affinity: Option<String>,
    pub response_continuation_available: Arc<AtomicBool>,
    pub client_headers: Vec<(String, String)>,
    pub metadata: BTreeMap<String, Value>,
    pub(crate) send_admission: Option<crate::rpm::SendAdmission>,
    pub(crate) root_request: crate::rpm::RootRequest,
    pub(crate) inline_media: Option<Arc<crate::media::inline_registry::InlineMediaRegistry>>,
    pub(crate) prefix_diagnostics: Option<PrefixDiagnosticsSeed>,
    #[cfg(test)]
    pub(crate) observed_operation_metadata: Option<OperationMetadataObserver>,
}

impl VendorCallContext {
    fn set_vendor_context(
        &self,
        vendor_id: &str,
        provider_id: Option<&str>,
        plugin: &LoadedPlugin,
    ) {
        use crate::flight_recorder::{DecisionCheckpoint, OperationSink, RuntimeSnapshot};

        let Some(sink) = self.operation_sink.as_deref().or_else(|| {
            self.observer
                .as_ref()
                .map(|observer| observer as &dyn OperationSink)
        }) else {
            return;
        };
        let descriptor = plugin.descriptor();
        sink.record_checkpoint(
            self.model_turn_id.clone(),
            self.attempt_id.clone(),
            DecisionCheckpoint::RuntimeSnapshot {
                runtime_snapshot: Box::new(RuntimeSnapshot {
                    provider_id: provider_id.map(str::to_owned),
                    vendor_id: Some(vendor_id.to_owned()),
                    plugin_id: Some(descriptor.vendor_id.clone()),
                    plugin_version: Some(descriptor.version.to_string()),
                    plugin_digest: Some(plugin.identity().to_owned()),
                    ..RuntimeSnapshot::current()
                }),
            },
        );
    }

    pub fn new(cancellation: CancellationToken, deadline: Deadline) -> Self {
        Self {
            history_boundary_candidate: None,
            atomic_state: None,
            cancellation,
            deadline,
            events: None,
            observer: None,
            operation_sink: None,
            model_turn_id: None,
            model_turn_registration: None,
            attempt_id: None,
            websocket_affinity: None,
            response_continuation_available: Arc::new(AtomicBool::new(false)),
            client_headers: Vec::new(),
            metadata: BTreeMap::new(),
            send_admission: None,
            root_request: crate::rpm::current_root_request(),
            inline_media: None,
            prefix_diagnostics: None,
            #[cfg(test)]
            observed_operation_metadata: None,
        }
    }
}

#[derive(Clone)]
pub struct VendorSessionScope {
    pub vendor_id: String,
    saved_provider_id: Option<String>,
    pub(crate) plugin: AdmittedPlugin,
    pub data_epoch: i64,
    pub provider: ProviderSnapshot,
    pub private_state: Arc<Mutex<Option<Vec<u8>>>>,
    origins: NetworkPolicy,
}

#[derive(Clone)]
pub struct PreparedVendorExecution {
    plugin: AdmittedPlugin,
    operation: Arc<VendorOperation>,
    data_epoch: i64,
    vendor_id: String,
    provider_id: String,
    provider: ProviderSnapshot,
    oauth_connection_id: Option<String>,
    proxy_mode: String,
    origins: NetworkPolicy,
    kind: Operation,
    /// ADR-0073：连接快照锁定的凭据代际，供上游凭据拒绝的条件写比对。
    credential_version: ProviderCredentialVersion,
    /// ADR-0111：本次执行准备完成时的 UTC 微秒时间戳，防止已清除后的旧在途请求复活挂起。
    started_at_micros: i64,
}

impl PreparedVendorExecution {
    pub(crate) fn effective_provider(&self) -> super::store::EffectiveProvider {
        super::store::EffectiveProvider {
            vendor_id: self.vendor_id.clone(),
            provider_id: self.provider_id.clone(),
            oauth_connection_id: self.oauth_connection_id.clone(),
        }
    }

    pub fn protocol(&self) -> &str {
        &self.provider.protocol
    }

    pub fn provider_id(&self) -> &str {
        &self.provider_id
    }

    pub fn vendor_id(&self) -> &str {
        &self.vendor_id
    }

    fn channel(&self) -> &stravia_vendor_sdk::ChannelDescriptor {
        snapshot::selected_channel(self.descriptor(), &self.provider.channel)
            .expect("prepared execution retains its admitted channel")
    }

    pub(crate) fn has_feature(&self, feature: &stravia_vendor_sdk::ChannelFeature) -> bool {
        self.channel()
            .has_feature(self.plugin.component.descriptor(), feature)
    }

    /// 不以独立 MediaImage 操作或图片输入能力推断推理工具的编码能力。
    pub(crate) fn responses_image_generation_support(
        &self,
    ) -> stravia_vendor_sdk::CapabilitySupport {
        self.channel()
            .responses_image_generation_support(self.plugin.component.descriptor())
    }

    pub fn pinned_component(&self) -> LoadedPlugin {
        self.plugin.component.clone()
    }

    pub fn descriptor(&self) -> &stravia_vendor_sdk::ProviderDescriptor {
        self.plugin
            .component
            .descriptor()
            .provider(&self.provider.provider_id)
            .expect("prepared execution retains its admitted provider profile")
    }

    pub fn provider(&self) -> &ProviderSnapshot {
        &self.provider
    }

    /// ADR-0073：本执行锁定的凭据代际。上游拒绝证据只能按此代际条件写
    /// `credential_status`——代际已变说明拒绝的是旧凭据，放弃标记。
    pub fn credential_version(&self) -> ProviderCredentialVersion {
        self.credential_version
    }

    pub fn started_at_micros(&self) -> i64 {
        self.started_at_micros
    }

    pub fn operation_name(&self) -> &'static str {
        match self.kind {
            Operation::Infer => "infer",
            Operation::Compact => "compact",
            Operation::Search => "search",
            Operation::MediaImage => "media_image",
            Operation::Auth => "auth",
            Operation::Discover => "discover",
            Operation::Allowance => "allowance",
            Operation::ConfigValidation => "config_validation",
            Operation::ConnectionCheck => "connection_check",
        }
    }

    pub(crate) fn account_label_hint(&self) -> Option<String> {
        ["email", "account_email", "username"]
            .into_iter()
            .find_map(|key| {
                self.provider
                    .credentials
                    .get(key)
                    .and_then(Value::as_str)
                    .map(str::trim)
                    .filter(|value| !value.is_empty())
                    .map(str::to_owned)
            })
    }

    /// ADR-0111：根据当前执行快照构造账号挂起条件写证据。
    pub(crate) fn account_hold_evidence(
        &self,
        signal: &stravia_vendor_sdk::AccountHoldSignal,
    ) -> crate::db::models::ProviderAccountHoldEvidence {
        crate::db::models::ProviderAccountHoldEvidence {
            provider_revision: self.credential_version.provider_revision,
            oauth_connection_id: self.oauth_connection_id.clone(),
            started_at_micros: self.started_at_micros,
            reason: signal.reason,
            source_operation: self.operation_name().to_owned(),
            account_label: self.account_label_hint(),
            action_url: signal.action_url.clone(),
            learn_more_url: signal.learn_more_url.clone(),
        }
    }

    pub fn oauth_connection_id(&self) -> Option<&str> {
        self.oauth_connection_id.as_deref()
    }

    pub fn proxy_mode(&self) -> &str {
        &self.proxy_mode
    }

    pub async fn cancelled(&self) {
        self.operation.cancellation().cancelled().await;
    }

    pub async fn write_fence(&self) -> anyhow::Result<tokio::sync::OwnedRwLockReadGuard<()>> {
        self.operation.write_fence().await
    }
}
