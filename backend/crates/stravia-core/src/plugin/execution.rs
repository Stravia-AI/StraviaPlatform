use async_trait::async_trait;
use serde_json::Value;
use sha2::{Digest, Sha256};
use std::collections::{BTreeMap, BTreeSet};
use std::sync::{
    Arc,
    atomic::{AtomicBool, Ordering},
};
use stravia_runtime_contract::protocol::ir::{AiErrorKind, AiRequest};
use stravia_runtime_contract::{CancellationToken, Deadline};
use stravia_vendor_runtime::{
    HostFailure, HostHttpResponse, HostServices, HostWebSocket, LoadedPlugin, LogLevel,
    OperationScope, RuntimeError, RuntimeEvent,
    host::{HostStateCell, StateError, StateScope as AtomicStateScope},
};
use stravia_vendor_sdk::{
    AllowanceRequest, AuthRequest, ConfigValidationRequest, DiscoverRequest, ErrorKind,
    MODELS_SOURCE_CATALOG, MediaImageRequest, ModelMetadata, Operation, OperationInput,
    OperationOutput, ProviderSnapshot, SearchRequest, net,
};
use tokio::sync::{Mutex, mpsc};

use crate::Gateway;
use crate::db::models::{OAuthCredential, Provider, ProviderCredentialVersion};
use crate::interaction_observation::ProtectedSecrets;
use crate::provider_models::ProviderModelRecord;

use super::lifecycle::{VendorOperation, VendorPublicationFence};
use super::manager::AdmittedPlugin;
use super::network::VendorNetwork;
use super::permissions::{NetworkPolicy, resolve_permissions};
use super::store::{PluginStorageError, PluginStore};

mod state;

#[cfg(test)]
#[path = "../../../../tests/vendor-acceptance/alignment.rs"]
mod alignment_tests;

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
            stravia_vendor_sdk::wit::types::OperationInput,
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
                let (provider, input) =
                    stravia_vendor_runtime::encode_protocol_selection(&provider, &request)?;
                return Ok((
                    operation.into(),
                    stravia_vendor_sdk::wit::types::OperationInput { provider, input },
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
        input.encode_for_host()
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

    pub fn supports_tool_feedback(&self) -> bool {
        self.plugin.component.descriptor().supports_tool_feedback
    }

    /// 不以独立 MediaImage 操作或图片输入能力推断推理工具的编码能力。
    pub(crate) fn forwards_responses_image_generation(&self) -> Option<bool> {
        self.plugin
            .component
            .descriptor()
            .forwards_responses_image_generation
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

struct ConnectionSnapshot {
    provider: Provider,
    oauth: Option<OAuthCredential>,
    model: Option<ProviderModelRecord>,
}

impl Gateway {
    /// Captures the currently loaded component and data epoch for an
    /// unpersisted connection candidate without retaining an operation lease.
    /// The caller must synchronize installations before capturing the scope.
    /// Execution reacquires admission and validates this epoch before use.
    pub fn create_vendor_session_scope(
        &self,
        vendor_id: &str,
        saved_provider_id: Option<&str>,
        mut provider: ProviderSnapshot,
    ) -> anyhow::Result<VendorSessionScope> {
        let (plugin, operation, data_epoch) = self.vendor_plugins.acquire(vendor_id)?;
        anyhow::ensure!(
            provider.provider_id == vendor_id,
            "vendor session provider identity does not match"
        );
        let descriptor = plugin
            .component
            .descriptor()
            .provider(vendor_id)
            .ok_or_else(|| anyhow::anyhow!("loaded vendor plugin does not support the provider"))?;
        provider.protocol = pinned_protocol(
            selected_channel(descriptor, &provider.channel)?,
            &provider.protocol,
        );
        // Runtime catalog profiles are absent from the guest's compiled
        // manifest; temporary checks need the acquired profile just like saved calls.
        provider.operation_metadata.insert(
            "vendor_profile".into(),
            serde_json::to_value(descriptor)
                .map_err(|_| anyhow::anyhow!("vendor profile descriptor is not serializable"))?,
        );
        let origins = NetworkPolicy::compile(
            resolve_permissions(
                descriptor,
                Some(&provider.base_url),
                None,
                None,
                &provider.options,
                &provider.credentials,
            )?
            .into_iter()
            .map(|grant| grant.origin),
        )?;
        provider.operation_metadata.insert(
            CLIENT_INSTALLATION_ID.into(),
            Value::String(client_installation_identity(
                &self.client_installation_id,
                saved_provider_id,
            )),
        );
        drop(operation);
        Ok(VendorSessionScope {
            vendor_id: vendor_id.to_owned(),
            saved_provider_id: saved_provider_id.map(str::to_owned),
            plugin,
            data_epoch,
            provider,
            private_state: Arc::new(Mutex::new(None)),
            origins,
        })
    }

    /// 在任何回放转换前固定实际协议；选择与执行持有同一个组件及操作租约。
    pub async fn select_vendor_protocol(
        &self,
        prepared: &mut PreparedVendorExecution,
        request: &AiRequest,
        context: &VendorCallContext,
    ) -> anyhow::Result<()> {
        prepared.operation.ensure_current()?;
        if let Some(observer) = &context.observer {
            let descriptor = prepared
                .plugin
                .component
                .descriptor()
                .provider(&prepared.provider.provider_id);
            register_snapshot_secrets(
                &observer.protected_secrets(),
                &prepared.provider,
                descriptor,
            );
        }
        // 协议选择本身可进入 Wasm；失败时不会再到达执行入口。
        context.set_vendor_context(
            &prepared.vendor_id,
            Some(&prepared.provider_id),
            &prepared.plugin.component,
        );
        let protocol = {
            let selection = self.vendor_plugins.runtime.select_protocol(
                &prepared.plugin.component,
                prepared.kind,
                &prepared.provider,
                request,
                context.cancellation.clone(),
                context.deadline.clone(),
            );
            tokio::select! {
                biased;
                _ = context.cancellation.cancelled() => {
                    return Err(stravia_vendor_runtime::RuntimeError::Cancelled.into());
                }
                _ = prepared.operation.cancellation().cancelled() => {
                    return Err(stravia_vendor_runtime::RuntimeError::Cancelled.into());
                }
                result = selection => result?,
            }
        };
        prepared.operation.ensure_current()?;
        prepared
            .provider
            .operation_metadata
            .insert("egress_protocol".into(), Value::String(protocol.clone()));
        prepared.provider.protocol = protocol;
        Ok(())
    }

    pub async fn prepare_vendor_execution(
        &self,
        provider_id: &str,
        model: Option<&str>,
        kind: Operation,
        context: &VendorCallContext,
    ) -> anyhow::Result<PreparedVendorExecution> {
        // This first read establishes only the vendor admission key. Its secret
        // fields are deliberately dropped before acquiring the version lease.
        let vendor_id = {
            let provider = tokio::select! {
                biased;
                _ = context.cancellation.cancelled() => return Err(RuntimeError::Cancelled.into()),
                () = context.deadline.wait() => return Err(RuntimeError::DeadlineExceeded.into()),
                result = self.storage.providers().get(provider_id) => result?,
            }
            .ok_or_else(|| anyhow::anyhow!("provider was not found"))?;
            provider
                .vendor
                .as_deref()
                .map(str::trim)
                .filter(|vendor| !vendor.is_empty())
                .map(str::to_owned)
                .ok_or_else(|| anyhow::anyhow!("provider is not backed by a vendor plugin"))?
        };

        tokio::select! {
            biased;
            _ = context.cancellation.cancelled() => return Err(RuntimeError::Cancelled.into()),
            () = context.deadline.wait() => return Err(RuntimeError::DeadlineExceeded.into()),
            result = self.vendor_plugins.synchronize_vendor(self, &vendor_id) => result?,
        }
        let (plugin, operation, data_epoch) = self.vendor_plugins.acquire(&vendor_id)?;
        self.prepare_vendor_execution_with_admission(
            &vendor_id,
            plugin,
            operation,
            data_epoch,
            provider_id,
            model,
            kind,
            context,
            true,
        )
        .await
    }

    /// 仅用于纯本地协议选择/能力探测的准备路径：沿用组件准入与快照校验，
    /// 但绝不触发上游 OAuth 预刷新，也不做执行态二次快照重读。
    pub async fn prepare_vendor_protocol_probe(
        &self,
        provider_id: &str,
        model: Option<&str>,
        kind: Operation,
        context: &VendorCallContext,
    ) -> anyhow::Result<PreparedVendorExecution> {
        let vendor_id = {
            let provider = tokio::select! {
                biased;
                _ = context.cancellation.cancelled() => return Err(RuntimeError::Cancelled.into()),
                () = context.deadline.wait() => return Err(RuntimeError::DeadlineExceeded.into()),
                result = self.storage.providers().get(provider_id) => result?,
            }
            .ok_or_else(|| anyhow::anyhow!("provider was not found"))?;
            provider
                .vendor
                .as_deref()
                .map(str::trim)
                .filter(|vendor| !vendor.is_empty())
                .map(str::to_owned)
                .ok_or_else(|| anyhow::anyhow!("provider is not backed by a vendor plugin"))?
        };

        tokio::select! {
            biased;
            _ = context.cancellation.cancelled() => return Err(RuntimeError::Cancelled.into()),
            () = context.deadline.wait() => return Err(RuntimeError::DeadlineExceeded.into()),
            result = self.vendor_plugins.synchronize_vendor(self, &vendor_id) => result?,
        }
        let (plugin, operation, data_epoch) = self.vendor_plugins.acquire(&vendor_id)?;
        self.prepare_vendor_execution_with_admission(
            &vendor_id,
            plugin,
            operation,
            data_epoch,
            provider_id,
            model,
            kind,
            context,
            false,
        )
        .await
    }

    /// Freezes another Provider connection and operation kind under the same
    /// admitted Vendor component, data epoch, and cancellation boundary.
    pub async fn prepare_vendor_execution_with_lease(
        &self,
        lease: &PreparedVendorExecution,
        provider_id: &str,
        model: Option<&str>,
        kind: Operation,
        context: &VendorCallContext,
    ) -> anyhow::Result<PreparedVendorExecution> {
        lease.operation.ensure_current()?;
        self.prepare_vendor_execution_with_admission(
            &lease.vendor_id,
            lease.plugin.clone(),
            lease.operation.clone(),
            lease.data_epoch,
            provider_id,
            model,
            kind,
            context,
            true,
        )
        .await
    }

    #[allow(clippy::too_many_arguments)]
    async fn prepare_vendor_execution_with_admission(
        &self,
        vendor_id: &str,
        plugin: AdmittedPlugin,
        operation: Arc<VendorOperation>,
        data_epoch: i64,
        provider_id: &str,
        model: Option<&str>,
        kind: Operation,
        context: &VendorCallContext,
        allow_oauth_refresh: bool,
    ) -> anyhow::Result<PreparedVendorExecution> {
        let cancellation = operation.cancellation().clone();
        let prepare = async {
            let connection = self
                .read_connection_after_admission(provider_id, vendor_id, model, allow_oauth_refresh)
                .await?;
            if !connection.provider.is_enabled
                && !matches!(
                    kind,
                    Operation::ConfigValidation | Operation::ConnectionCheck | Operation::Auth
                )
            {
                return Err(ProviderDisabledError.into());
            }
            ensure_recovery_complete(
                &self.vendor_plugins.store,
                provider_id,
                kind,
                model.filter(|_| {
                    connection.model.as_ref().is_none_or(|record| {
                        record.source_kind
                            != crate::provider_models::ProviderModelSourceKind::Manual
                    })
                }),
            )
            .await?;

            let descriptor = plugin
                .component
                .descriptor()
                .provider(vendor_id)
                .ok_or_else(|| {
                    anyhow::anyhow!("loaded vendor plugin does not support the provider")
                })?;
            let effective_models_source = if kind == Operation::Discover {
                self.provider_catalog
                    .resolve_models_source(
                        descriptor,
                        connection.provider.channel.as_deref().unwrap_or_default(),
                        connection.provider.models_source.as_deref(),
                    )
                    .await
            } else {
                None
            };
            let catalog_models = if kind == Operation::Discover
                && effective_models_source == Some(MODELS_SOURCE_CATALOG)
                // Only channels that consume the injected scope warrant a
                // catalog fetch; account-discovery channels resolve the same
                // marker into a live upstream request.
                && connection
                    .provider
                    .channel
                    .as_deref()
                    .and_then(|channel| {
                        descriptor
                            .channels
                            .iter()
                            .find(|declared| declared.id == channel)
                    })
                    .is_some_and(|channel| channel.consumes_catalog_models)
                && connection
                    .provider
                    .static_models
                    .as_deref()
                    .is_none_or(|value| value.trim().is_empty())
            {
                let catalog_id = descriptor
                    .effective_catalog_id(connection.provider.channel.as_deref())
                    .or_else(|| {
                        connection
                            .provider
                            .preset_key
                            .as_deref()
                            .filter(|value| !value.trim().is_empty())
                    })
                    .unwrap_or(vendor_id);
                match self.catalog_sync.provider_scope(catalog_id).await {
                    Ok(scope) => Some(
                        scope
                            .models
                            .into_iter()
                            .map(|model| model.metadata)
                            .collect::<Vec<_>>(),
                    ),
                    Err(error)
                        if error
                            .downcast_ref::<crate::provider_catalog::CatalogError>()
                            .is_some_and(|error| {
                                matches!(
                                    error,
                                    crate::provider_catalog::CatalogError::ProviderNotFound { .. }
                                )
                            }) =>
                    {
                        None
                    }
                    Err(error) => return Err(error),
                }
            } else {
                None
            };
            let oauth_connection_id = if connection.provider.auth_mode.trim() == "oauth" {
                connection
                    .oauth
                    .as_ref()
                    .map(|credential| credential.connection_id.clone())
            } else {
                None
            };
            let credential_version = ProviderCredentialVersion {
                provider_revision: connection.provider.revision,
                oauth_status_version: connection
                    .oauth
                    .as_ref()
                    .map(|credential| credential.status_version),
            };
            let (mut provider, proxy_mode, origins) = provider_snapshot(
                &plugin,
                descriptor,
                &connection,
                model,
                kind,
                effective_models_source,
                context,
                &self.client_installation_id,
            )?;
            if let Some(models) = catalog_models {
                provider
                    .operation_metadata
                    .insert("catalog_models".into(), Value::Array(models));
            }
            operation.ensure_current()?;
            let mut prepared = PreparedVendorExecution {
                plugin,
                operation,
                data_epoch,
                vendor_id: vendor_id.to_owned(),
                provider_id: provider_id.to_owned(),
                provider,
                oauth_connection_id,
                proxy_mode,
                origins,
                kind,
                credential_version,
                started_at_micros: chrono::Utc::now().timestamp_micros(),
            };
            if allow_oauth_refresh
                && kind != Operation::Auth
                && connection.provider.auth_mode.trim() == "oauth"
                && !connection.provider.credential_invalid()
                && connection.oauth.as_ref().is_some_and(|oauth| {
                    self.admin_runtime()
                        .should_refresh_provider_oauth(provider_id, oauth)
                })
            {
                // Auth 本身不触发预刷新；共享协调器只为刷新慢路径装箱。
                self.admin_runtime()
                    .refresh_provider_oauth_with_lease(
                        self,
                        provider_id,
                        &prepared,
                        context.cancellation.clone(),
                        context.deadline.clone(),
                        false,
                        context.observer.as_ref(),
                    )
                    .await?;
                let current = self
                    .read_connection_after_admission(provider_id, vendor_id, model, true)
                    .await?;
                anyhow::ensure!(
                    same_provider_generation(&connection.provider, &current.provider)
                        && connection.model == current.model
                        && current.oauth.as_ref().map(|oauth| &oauth.connection_id)
                            == connection.oauth.as_ref().map(|oauth| &oauth.connection_id),
                    "provider connection changed during OAuth preparation"
                );
                let catalog_models = prepared
                    .provider
                    .operation_metadata
                    .remove("catalog_models");
                let (mut provider, proxy_mode, origins) = provider_snapshot(
                    &prepared.plugin,
                    prepared.descriptor(),
                    &current,
                    model,
                    kind,
                    prepared
                        .provider
                        .operation_metadata
                        .get("models_source")
                        .and_then(Value::as_str),
                    context,
                    &self.client_installation_id,
                )?;
                if let Some(models) = catalog_models {
                    provider
                        .operation_metadata
                        .insert("catalog_models".into(), models);
                }
                prepared.provider = provider;
                prepared.proxy_mode = proxy_mode;
                prepared.origins = origins;
                prepared.credential_version = ProviderCredentialVersion {
                    provider_revision: current.provider.revision,
                    oauth_status_version: current.oauth.as_ref().map(|oauth| oauth.status_version),
                };
                prepared.started_at_micros = chrono::Utc::now().timestamp_micros();
                prepared.operation.ensure_current()?;
            }
            Ok(prepared)
        };
        tokio::select! {
            biased;
            _ = context.cancellation.cancelled() => Err(RuntimeError::Cancelled.into()),
            _ = cancellation.cancelled() => Err(RuntimeError::Cancelled.into()),
            () = context.deadline.wait() => Err(RuntimeError::DeadlineExceeded.into()),
            result = prepare => result,
        }
    }

    pub async fn execute_prepared_vendor(
        &self,
        prepared: PreparedVendorExecution,
        request: VendorRequest,
        context: &VendorCallContext,
    ) -> anyhow::Result<VendorExecution> {
        if matches!(&request, VendorRequest::Allowance(input) if input.reset.is_some()) {
            return self
                .execute_prepared_vendor_once(prepared, request, context)
                .await;
        }
        if !matches!(
            prepared.kind,
            Operation::Discover
                | Operation::Allowance
                | Operation::ConfigValidation
                | Operation::ConnectionCheck
        ) {
            return self
                .execute_prepared_vendor_once(prepared, request, context)
                .await;
        }

        let error = match self
            .execute_prepared_vendor_once(prepared.clone(), request.clone(), context)
            .await
        {
            Ok(execution) => return Ok(execution),
            Err(error) => {
                if let Some(signal) = error
                    .downcast_ref::<RuntimeError>()
                    .and_then(RuntimeError::account_hold_signal)
                {
                    self.record_provider_account_hold(
                        &prepared.provider_id,
                        prepared.account_hold_evidence(&signal),
                    )
                    .await;
                    return Err(error);
                }
                if is_credential_rejection(&error) {
                    error
                } else {
                    return Err(error);
                }
            }
        };
        if prepared.oauth_connection_id().is_none() {
            let mut version = prepared.credential_version();
            if self
                .mark_provider_credential_invalid(&prepared.provider_id, version)
                .await
            {
                version.provider_revision += 1;
            }
            return Err(if prepared.kind == Operation::ConnectionCheck {
                error.context(VendorFailureCredentialVersion(version))
            } else {
                error
            });
        }

        // 管理查询与推理遵守同一规则：先恢复 OAuth，再确认新凭据是否仍被拒绝。
        // 刷新服务的暂时故障直接返回，不把旧 access token 的 401 升级为授权撤销。
        Box::pin(self.admin_runtime().recover_provider_auth_with_lease(
            self,
            &prepared.provider_id,
            &prepared,
            context.cancellation.clone(),
            context.deadline.clone(),
            context.observer.as_ref(),
        ))
        .await?;
        let refreshed = self
            .prepare_vendor_execution_with_lease(
                &prepared,
                &prepared.provider_id,
                prepared.provider.model.as_deref(),
                prepared.kind,
                context,
            )
            .await?;
        let mut version = refreshed.credential_version();
        let result = self
            .execute_prepared_vendor_once(refreshed.clone(), request, context)
            .await;
        if let Err(error) = &result {
            if let Some(signal) = error
                .downcast_ref::<RuntimeError>()
                .and_then(RuntimeError::account_hold_signal)
            {
                self.record_provider_account_hold(
                    &prepared.provider_id,
                    refreshed.account_hold_evidence(&signal),
                )
                .await;
            } else if is_credential_rejection(error)
                && self
                    .mark_provider_credential_invalid(&prepared.provider_id, version)
                    .await
            {
                version.provider_revision += 1;
            }
        }
        result.map_err(|error| {
            if prepared.kind == Operation::ConnectionCheck {
                error.context(VendorFailureCredentialVersion(version))
            } else {
                error
            }
        })
    }

    pub async fn execute_prepared_vendor_once(
        &self,
        mut prepared: PreparedVendorExecution,
        request: VendorRequest,
        context: &VendorCallContext,
    ) -> anyhow::Result<VendorExecution> {
        if context.cancellation.is_cancelled() {
            return Err(RuntimeError::Cancelled.into());
        }
        anyhow::ensure!(
            request.operation() == prepared.kind,
            "prepared vendor operation kind changed"
        );
        // 请求编排可在拿到实际协议后补充提示；连接及权限事实只来自冻结快照。
        for (key, value) in &context.metadata {
            if !matches!(
                key.as_str(),
                "host_platform"
                    | "model_turn_id"
                    | "model_turn_index"
                    | "model_turn_mixed_providers"
                    | MODEL_TURN_PROVIDER_CHANGED
                    | "atomic_lineage_branched"
                    | "atomic_admission_id"
                    | CLIENT_INSTALLATION_ID
                    | "egress_protocol"
                    | "egress_base_url"
                    | "models_source"
                    | "static_models"
                    | "catalog_models"
                    | "vendor_profile"
            ) {
                prepared
                    .provider
                    .operation_metadata
                    .insert(key.clone(), value.clone());
            }
        }
        // 生命周期只认宿主 Model Turn：Target 重试与 recovery 复用，不能由通用 metadata 覆盖。
        for key in [
            "model_turn_id",
            "model_turn_index",
            "model_turn_mixed_providers",
            MODEL_TURN_PROVIDER_CHANGED,
            "atomic_lineage_branched",
            "atomic_admission_id",
        ] {
            prepared.provider.operation_metadata.remove(key);
        }
        if matches!(prepared.kind, Operation::Infer | Operation::Compact)
            && let Some(registration) = &context.model_turn_registration
        {
            let is_fallback_plugin = prepared.plugin.component.descriptor().kind
                == stravia_vendor_sdk::VendorKind::Fallback;
            if is_fallback_plugin && let Some(lease) = &registration.atomic_lease {
                if let Some(failure) = lease.failure() {
                    let failure = plugin_storage_failure(failure.into());
                    return Err(RuntimeError::from_guest(
                        failure.kind,
                        failure.message,
                        failure.upstream_status,
                    )
                    .into());
                }
                lease.defer_model_turn(
                    registration.model_turn_id.clone(),
                    prepared.provider_id.clone(),
                );
            } else {
                let cursor = tokio::select! {
                    biased;
                    _ = context.cancellation.cancelled() => return Err(RuntimeError::Cancelled.into()),
                    () = context.deadline.wait() => return Err(RuntimeError::DeadlineExceeded.into()),
                    result = async {
                        // The durable commit may complete while the caller is cancelled. Keep
                        // its result in the turn resource even if the dispatch future is dropped.
                        let registration = registration.clone();
                        let store = self.vendor_plugins.store.clone();
                        let provider_id = prepared.provider_id.clone();
                        tokio::spawn(async move { registration.register(&store, &provider_id).await })
                            .await
                            .map_err(|_| RuntimeError::from_guest(ErrorKind::Trapped, "model turn registration task failed".into(), None))?
                            .map_err(|error| {
                                let failure = plugin_storage_failure(error);
                                RuntimeError::from_guest(failure.kind, failure.message, failure.upstream_status)
                            })
                    } => result?,
                };
                prepared.provider.operation_metadata.insert(
                    "model_turn_id".into(),
                    Value::String(registration.model_turn_id.clone()),
                );
                prepared
                    .provider
                    .operation_metadata
                    .insert("model_turn_index".into(), Value::from(cursor.index));
                prepared.provider.operation_metadata.insert(
                    "model_turn_mixed_providers".into(),
                    Value::Bool(cursor.mixed_providers),
                );
                // 仅暴露切换事实，不把上一账号或插件的标识交给当前插件。
                let changed = cursor.effective_provider.is_some_and(|previous| {
                    previous.vendor_id != prepared.vendor_id
                        || previous.provider_id != prepared.provider_id
                        || previous.oauth_connection_id != prepared.oauth_connection_id
                });
                prepared
                    .provider
                    .operation_metadata
                    .insert(MODEL_TURN_PROVIDER_CHANGED.into(), Value::Bool(changed));
                prepared.provider.operation_metadata.insert(
                    "atomic_lineage_branched".into(),
                    Value::Bool(cursor.lineage_branched),
                );
                prepared.provider.operation_metadata.insert(
                    "atomic_admission_id".into(),
                    Value::String(registration.atomic_state.admission_id.clone()),
                );
            }
        }
        if let Some(affinity) = &context.websocket_affinity {
            prepared
                .provider
                .operation_metadata
                .insert("transport_affinity".into(), Value::String(affinity.clone()));
        }
        let credential_version = prepared.credential_version;
        let oauth_connection_id = prepared.oauth_connection_id;
        let mut execution = self
            .execute_vendor_input(
                prepared.plugin,
                prepared.operation,
                prepared.data_epoch,
                Some(prepared.provider_id),
                None,
                &prepared.proxy_mode,
                prepared.origins,
                prepared.provider,
                request,
                context,
            )
            .await?;
        execution.credential_version = Some(credential_version);
        execution.oauth_connection_id = oauth_connection_id;
        Ok(execution)
    }

    /// Executes the operations that may legitimately target an
    /// unpersisted connection snapshot. It deliberately does not create a
    /// general bypass around Provider-scoped execution.
    pub async fn execute_vendor_session(
        &self,
        session: &VendorSessionScope,
        request: VendorRequest,
        context: VendorCallContext,
    ) -> anyhow::Result<VendorExecution> {
        if context.cancellation.is_cancelled() {
            return Err(RuntimeError::Cancelled.into());
        }
        let operation_kind = request.operation();
        anyhow::ensure!(
            matches!(
                operation_kind,
                Operation::Auth | Operation::ConfigValidation | Operation::ConnectionCheck
            ),
            "unpersisted vendor sessions only support authentication, configuration validation and connection checks"
        );
        // Admission is intentionally taken from the current manager while an
        // auth component remains pinned to the session's original version.
        let (current_plugin, operation, current_epoch) =
            self.vendor_plugins.acquire(&session.vendor_id)?;
        anyhow::ensure!(
            current_epoch == session.data_epoch,
            "vendor session data is incompatible with the installed plugin"
        );
        anyhow::ensure!(
            session.provider.provider_id == session.vendor_id,
            "vendor session plugin identity does not match"
        );
        let descriptor = session
            .plugin
            .component
            .descriptor()
            .provider(&session.vendor_id)
            .ok_or_else(|| anyhow::anyhow!("vendor session profile is unavailable"))?;
        if matches!(
            operation_kind,
            Operation::ConfigValidation | Operation::ConnectionCheck
        ) {
            anyhow::ensure!(
                current_plugin.component.identity() == session.plugin.component.identity(),
                "vendor plugin changed while preparing the connection snapshot"
            );
        }

        let mut provider = session.provider.clone();
        let channel = selected_channel(descriptor, &provider.channel)?;
        provider.protocol = pinned_protocol(channel, &provider.protocol);
        provider.client_headers = filtered_client_headers(&context.client_headers, channel);
        provider.operation_metadata.extend(
            context
                .metadata
                .iter()
                .filter(|(key, _)| key.as_str() != CLIENT_INSTALLATION_ID)
                .map(|(key, value)| (key.clone(), value.clone())),
        );
        provider.operation_metadata.insert(
            "egress_protocol".into(),
            Value::String(provider.protocol.clone()),
        );
        apply_host_metadata(&mut provider.operation_metadata);
        let proxy_mode = provider
            .operation_metadata
            .get("proxy_mode")
            .and_then(Value::as_str)
            .unwrap_or(crate::outbound_proxy::PROXY_MODE_SYSTEM)
            .to_owned();

        self.execute_vendor_input(
            session.plugin.clone(),
            operation,
            current_epoch,
            None,
            Some(session),
            &proxy_mode,
            session.origins.clone(),
            provider,
            request,
            &context,
        )
        .await
    }

    async fn read_connection_after_admission(
        &self,
        provider_id: &str,
        vendor_id: &str,
        model: Option<&str>,
        verify_snapshot: bool,
    ) -> anyhow::Result<ConnectionSnapshot> {
        let provider = self
            .storage
            .providers()
            .get(provider_id)
            .await?
            .ok_or_else(|| anyhow::anyhow!("provider was removed during vendor admission"))?;
        anyhow::ensure!(
            provider.vendor.as_deref() == Some(vendor_id),
            "provider vendor changed during vendor admission"
        );
        let oauth = if provider.auth_mode.trim() == "oauth" {
            self.storage.oauth_credentials().get(provider_id).await?
        } else {
            None
        };
        let model_record = match model {
            Some(model) => {
                self.storage
                    .provider_models()
                    .find(provider_id, model)
                    .await?
            }
            None => None,
        };

        if !verify_snapshot {
            if provider.auth_mode.trim() == "oauth" {
                anyhow::ensure!(oauth.is_some(), "provider OAuth credential is missing");
            }
            return Ok(ConnectionSnapshot {
                provider,
                oauth,
                model: model_record,
            });
        }

        // Storage backends do not expose a cross-store transaction through the
        // aggregate interface. Re-reading all participating generations keeps
        // one call from combining a changed Provider/OAuth/model connection.
        let current_provider = self
            .storage
            .providers()
            .get(provider_id)
            .await?
            .ok_or_else(|| anyhow::anyhow!("provider was removed during connection snapshot"))?;
        let current_oauth = if current_provider.auth_mode.trim() == "oauth" {
            self.storage.oauth_credentials().get(provider_id).await?
        } else {
            None
        };
        let current_model = match model {
            Some(model) => {
                self.storage
                    .provider_models()
                    .find(provider_id, model)
                    .await?
            }
            None => None,
        };
        anyhow::ensure!(
            same_provider_generation(&provider, &current_provider)
                && oauth == current_oauth
                && model_record == current_model,
            "provider connection changed while preparing the vendor operation"
        );
        anyhow::ensure!(
            current_provider.vendor.as_deref() == Some(vendor_id),
            "provider vendor changed while preparing the vendor operation"
        );
        if current_provider.auth_mode.trim() == "oauth" {
            anyhow::ensure!(
                current_oauth.is_some(),
                "provider OAuth credential is missing"
            );
        }
        Ok(ConnectionSnapshot {
            provider: current_provider,
            oauth: current_oauth,
            model: current_model,
        })
    }

    #[allow(clippy::too_many_arguments)]
    #[tracing::instrument(
        target = "stravia::perf",
        name = "vendor.execute",
        skip_all,
        fields(status)
    )]
    async fn execute_vendor_input(
        &self,
        plugin: AdmittedPlugin,
        operation: Arc<VendorOperation>,
        data_epoch: i64,
        provider_id: Option<String>,
        session: Option<&VendorSessionScope>,
        proxy_mode: &str,
        origins: NetworkPolicy,
        provider: ProviderSnapshot,
        request: VendorRequest,
        context: &VendorCallContext,
    ) -> anyhow::Result<VendorExecution> {
        if context.deadline.is_exceeded() {
            return Err(RuntimeError::DeadlineExceeded.into());
        }
        if context.cancellation.is_cancelled() {
            return Err(RuntimeError::Cancelled.into());
        }
        operation.ensure_current()?;

        // 已保存连接与 OAuth 会话共用入口；会话锁定的组件可能不同于管理器当前版本。
        context.set_vendor_context(
            &provider.provider_id,
            provider_id
                .as_deref()
                .or_else(|| session?.saved_provider_id.as_deref()),
            &plugin.component,
        );
        let descriptor = plugin
            .component
            .descriptor()
            .provider(&provider.provider_id)
            .ok_or_else(|| anyhow::anyhow!("vendor operation profile is unavailable"))?;
        let proxy = self.vendor_proxy_snapshot(proxy_mode).await?;
        if context.cancellation.is_cancelled() {
            return Err(RuntimeError::Cancelled.into());
        }
        if context.deadline.is_exceeded() {
            return Err(RuntimeError::DeadlineExceeded.into());
        }
        operation.ensure_current()?;
        let websocket_scope = websocket_scope_key(
            provider_id.as_deref(),
            plugin.component.identity(),
            &provider.credentials,
            &proxy.reuse_identity()?,
        )?;
        let websocket_affinity = provider_id
            .as_ref()
            .and_then(|_| context.websocket_affinity.clone());
        let cookie_fence = if let Some(provider_id) = provider_id.as_deref() {
            let volatile = self
                .vendor_plugins
                .store
                .volatile_store()
                .ok_or_else(|| anyhow::anyhow!("volatile state is unavailable"))?;
            let _guard = tokio::select! {
                biased;
                _ = context.cancellation.cancelled() => return Err(RuntimeError::Cancelled.into()),
                _ = operation.cancellation().cancelled() => return Err(RuntimeError::Cancelled.into()),
                guard = volatile.read() => guard,
            };
            operation.ensure_current()?;
            Some(tokio::select! {
                biased;
                _ = context.cancellation.cancelled() => return Err(RuntimeError::Cancelled.into()),
                _ = operation.cancellation().cancelled() => return Err(RuntimeError::Cancelled.into()),
                result = self.vendor_plugins.store.open_atomic_provider_fence(&descriptor.provider_id, provider_id, data_epoch) => result?,
            })
        } else {
            None
        };
        operation.ensure_current()?;
        let network = VendorNetwork::new(
            Arc::clone(&self.vendor_transport),
            super::network::VendorNetworkConfig {
                shapes: Arc::clone(&plugin.shapes),
                resolver: Arc::clone(&self.vendor_resolver),
            },
            proxy,
            origins,
            operation.clone(),
            context.cancellation.clone(),
            provider.protocol.clone(),
        );
        let network = if let Some(sink) = context.operation_sink.clone() {
            network.with_operation_sink(Some(sink))
        } else {
            network.with_observer(context.observer.clone())
        };
        let network = network
            .with_observation_scope(context.model_turn_id.clone(), context.attempt_id.clone())
            .with_send_admission(context.send_admission.clone())
            .with_inline_media(context.inline_media.clone())
            .with_response_continuation_available(context.response_continuation_available.clone())
            .with_websocket_pool(
                self.vendor_websocket_pool.clone(),
                websocket_scope,
                websocket_affinity,
            );
        let network = match (provider_id.as_ref(), cookie_fence) {
            (Some(provider_id), Some(fence)) => network.with_cookie_scope(
                self.vendor_plugins.store.clone(),
                descriptor.provider_id.clone(),
                provider_id.clone(),
                data_epoch,
                fence,
            ),
            (None, None) if request.operation() == Operation::ConnectionCheck => {
                network.with_transient_cookies()
            }
            _ => network,
        };
        let secrets = context
            .observer
            .as_ref()
            .map_or_else(ProtectedSecrets::default, |observer| {
                observer.protected_secrets()
            });
        register_snapshot_secrets(&secrets, &provider, Some(descriptor));
        let state = match (provider_id, session) {
            (Some(provider_id), None) => StateScope::Provider {
                store: self.vendor_plugins.store.clone(),
                vendor_id: descriptor.provider_id.clone(),
                provider_id,
                data_epoch,
                format_version: descriptor.data_compat.private_state_format.to_string(),
            },
            (None, Some(session)) => StateScope::Session(session.private_state.clone()),
            _ => anyhow::bail!("vendor operation has an invalid private-state scope"),
        };
        let publication =
            operation.publication_fence(context.cancellation.clone(), context.deadline.clone());
        let services = Arc::new(ScopedHostServices {
            network,
            operation: operation.clone(),
            cancellation: context.cancellation.clone(),
            events: context.events.clone(),
            publication: publication.clone(),
            state,
            atomic_state: context.atomic_state.clone(),
            history_boundary_candidate: context.history_boundary_candidate.clone(),
            secrets,
            event_delivery_failed: AtomicBool::new(false),
        });
        let scope = OperationScope::new(
            services.clone(),
            context.cancellation.clone(),
            context.deadline.clone(),
            0,
        );
        let channel = provider.channel.clone();
        let protocol = provider.protocol.clone();
        // Share canonical snapshots through the final host encoding, then
        // release this call's Arc before guest execution waits on transport.
        let (sdk_operation, sdk_input) = request
            .encode_for_host(provider)
            .map_err(|_| RuntimeError::InvalidOutput)?;
        let execution = self.vendor_plugins.runtime.execute(
            &plugin.component,
            &channel,
            sdk_operation,
            sdk_input,
            scope,
        );
        let output = tokio::select! {
            biased;
            _ = context.cancellation.cancelled() => {
                return Err(RuntimeError::Cancelled.into());
            }
            _ = operation.cancellation().cancelled() => {
                return Err(RuntimeError::Cancelled.into());
            }
            () = context.deadline.wait() => {
                return Err(RuntimeError::DeadlineExceeded.into());
            }
            result = execution => result.map_err(anyhow::Error::from)?,
        };
        anyhow::ensure!(
            !services.event_delivery_failed.load(Ordering::Acquire),
            "vendor model event could not be delivered"
        );

        // 返回值之后仍可能等待凭据持久化、报告校验或 Artifact 收存。
        // 提交许可随结果传递，不把消费方的背压变成不可取消的活跃任务。
        publication.ensure_current()?;
        Ok(VendorExecution {
            output,
            publication,
            credential_version: None,
            oauth_connection_id: None,
            protocol,
        })
    }
}

const MODEL_TURN_PROVIDER_CHANGED: &str = "model_turn_provider_changed";
const CLIENT_INSTALLATION_ID: &str = "client_installation_id";

fn client_installation_identity(installation_id: &str, saved_provider_id: Option<&str>) -> String {
    let Some(provider_id) = saved_provider_id else {
        return uuid::Uuid::new_v4().to_string();
    };
    let mut hash = Sha256::new();
    hash.update(b"stravia:provider-device-id:v1\0");
    hash.update(installation_id.as_bytes());
    hash.update(provider_id.as_bytes());
    let digest = hash.finalize();
    let bytes = digest[..16].try_into().expect("128 bits of SHA-256");
    uuid::Builder::from_random_bytes(bytes)
        .into_uuid()
        .to_string()
}

#[allow(clippy::too_many_arguments)]
fn provider_snapshot(
    plugin: &AdmittedPlugin,
    descriptor: &stravia_vendor_sdk::ProviderDescriptor,
    connection: &ConnectionSnapshot,
    model: Option<&str>,
    kind: Operation,
    discovery_source: Option<&str>,
    context: &VendorCallContext,
    installation_id: &str,
) -> anyhow::Result<(ProviderSnapshot, String, NetworkPolicy)> {
    let proxy_mode = connection.provider.proxy_mode.clone();
    let options = json_object(&connection.provider.vendor_options, "provider options")?;
    let saved_credentials = connection_credentials(&connection.provider)?;
    let channel = connection
        .provider
        .channel
        .as_deref()
        .map(str::trim)
        .filter(|channel| !channel.is_empty())
        .ok_or_else(|| anyhow::anyhow!("provider channel is missing"))?
        .to_owned();
    let selected_channel = selected_channel(descriptor, &channel)?;
    let protocol = pinned_protocol(selected_channel, &connection.provider.protocol);
    let mut base_url = connection.provider.base_url.clone();
    if let Some(field) = descriptor.network.base_url_field.as_deref() {
        base_url = configured_string(field, &options, &saved_credentials)
            .ok_or_else(|| anyhow::anyhow!("configured network address is missing"))?
            .to_owned();
    }
    anyhow::ensure!(!base_url.trim().is_empty(), "provider base URL is missing");
    // OAuth/Guest 返回值不能成为新的目的地址授权来源。
    let origins = NetworkPolicy::compile(
        resolve_permissions(
            descriptor,
            Some(&base_url),
            discovery_source,
            connection.provider.static_models.as_deref(),
            &options,
            &saved_credentials,
        )?
        .into_iter()
        .map(|grant| grant.origin),
    )?;
    let mut credentials = saved_credentials;
    if let Some(oauth) = connection.oauth.as_ref() {
        extend_oauth_credentials(&mut credentials, oauth)?;
    }

    let mut operation_metadata = context.metadata.clone();
    for key in [
        "models_source",
        "static_models",
        "catalog_models",
        "vendor_profile",
    ] {
        operation_metadata.remove(key);
    }
    // Profiles registered at runtime are not in the guest's compiled
    // descriptor; echo the acquired profile back so pure admission paths can
    // accept them without catalog access.
    operation_metadata.insert(
        "vendor_profile".into(),
        plugin.vendor_profile_json(descriptor)?,
    );
    if kind == Operation::Discover {
        if let Some(source) = discovery_source {
            operation_metadata.insert("models_source".into(), Value::String(source.to_owned()));
        }
        if let Some(models) = connection
            .provider
            .static_models
            .as_deref()
            .filter(|value| !value.trim().is_empty())
        {
            operation_metadata.insert(
                "static_models".into(),
                Value::Array(
                    models
                        .lines()
                        .flat_map(|line| line.split(','))
                        .map(str::trim)
                        .filter(|value| !value.is_empty())
                        .map(|value| Value::String(value.to_owned()))
                        .collect(),
                ),
            );
        }
    }
    operation_metadata.insert("egress_protocol".into(), Value::String(protocol.clone()));
    operation_metadata.insert("egress_base_url".into(), Value::String(base_url.clone()));
    apply_host_metadata(&mut operation_metadata);
    operation_metadata.insert(
        CLIENT_INSTALLATION_ID.into(),
        Value::String(client_installation_identity(
            installation_id,
            Some(&connection.provider.id),
        )),
    );
    Ok((
        ProviderSnapshot {
            provider_id: descriptor.provider_id.clone(),
            channel,
            base_url,
            protocol,
            options,
            credentials,
            model: model.map(str::to_owned),
            model_metadata: connection.model.as_ref().map(model_metadata).transpose()?,
            client_headers: filtered_client_headers(&context.client_headers, selected_channel),
            operation_metadata,
        },
        proxy_mode,
        origins,
    ))
}

fn selected_channel<'a>(
    descriptor: &'a stravia_vendor_sdk::ProviderDescriptor,
    channel: &str,
) -> anyhow::Result<&'a stravia_vendor_sdk::ChannelDescriptor> {
    descriptor
        .channels
        .iter()
        .find(|candidate| candidate.id == channel)
        .ok_or_else(|| anyhow::anyhow!("vendor channel is not available in the acquired plugin"))
}

fn pinned_protocol(channel: &stravia_vendor_sdk::ChannelDescriptor, saved_hint: &str) -> String {
    // 管理员已选的 wire hint 是连接配置，不能被一次插件更新的默认值覆盖。
    // 缺省值取自本次实际组件；不解析或猜测第三方协议。
    if saved_hint.trim().is_empty() {
        channel.protocol.clone().unwrap_or_default()
    } else {
        saved_hint.to_owned()
    }
}

fn connection_credentials(provider: &Provider) -> anyhow::Result<BTreeMap<String, Value>> {
    let mut credentials = json_object(&provider.adapter_credentials, "adapter credentials")?;
    if provider.auth_mode != "oauth" && !provider.api_key.trim().is_empty() {
        credentials
            .entry("apiKey".to_owned())
            .or_insert_with(|| Value::String(provider.api_key.trim().to_owned()));
    }
    Ok(credentials)
}

fn extend_oauth_credentials(
    credentials: &mut BTreeMap<String, Value>,
    oauth: &OAuthCredential,
) -> anyhow::Result<()> {
    let meta = serde_json::from_str::<Value>(&oauth.meta)
        .map_err(|_| anyhow::anyhow!("stored OAuth metadata is invalid"))?;
    let raw = meta.get("raw").cloned().unwrap_or_else(|| meta.clone());
    if let Value::Object(values) = &meta {
        for (key, value) in values {
            credentials
                .entry(key.clone())
                .or_insert_with(|| value.clone());
        }
    }
    credentials.insert("raw".into(), raw);
    credentials.insert(
        "access_token".into(),
        Value::String(oauth.access_token.clone()),
    );
    insert_optional(credentials, "refresh_token", oauth.refresh_token.as_deref());
    insert_optional(credentials, "expires_at", oauth.expires_at.as_deref());
    insert_optional(credentials, "resource_url", oauth.resource_url.as_deref());
    insert_optional(credentials, "subject_id", oauth.subject_id.as_deref());
    credentials.insert("driver_key".into(), Value::String(oauth.driver_key.clone()));
    credentials.insert("scheme".into(), Value::String(oauth.scheme.clone()));
    let scopes = serde_json::from_str::<Value>(&oauth.scopes).unwrap_or_else(|_| {
        Value::Array(
            oauth
                .scopes
                .split_whitespace()
                .map(|scope| Value::String(scope.to_owned()))
                .collect(),
        )
    });
    credentials.insert("scopes".into(), scopes);
    Ok(())
}

fn insert_optional(map: &mut BTreeMap<String, Value>, key: &str, value: Option<&str>) {
    if let Some(value) = value.map(str::trim).filter(|value| !value.is_empty()) {
        map.insert(key.to_owned(), Value::String(value.to_owned()));
    }
}

fn json_object(value: &str, label: &str) -> anyhow::Result<BTreeMap<String, Value>> {
    let value: Value =
        serde_json::from_str(value).map_err(|_| anyhow::anyhow!("{label} are not valid JSON"))?;
    let Value::Object(values) = value else {
        anyhow::bail!("{label} must be a JSON object");
    };
    Ok(values.into_iter().collect())
}

fn model_metadata(record: &ProviderModelRecord) -> anyhow::Result<ModelMetadata> {
    let value = serde_json::to_value(&record.metadata)?;
    let Value::Object(values) = value else {
        anyhow::bail!("stored Provider Model metadata is invalid");
    };
    let extensions: BTreeMap<String, Value> = values.into_iter().collect();
    let selector = extensions
        .get("selector")
        .and_then(Value::as_str)
        .map(str::to_owned);
    let mut capabilities = extensions
        .get("capabilities")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter_map(Value::as_str)
        .map(str::to_owned)
        .collect::<BTreeSet<_>>();
    if record
        .metadata
        .modalities
        .as_ref()
        .is_some_and(|modalities| stravia_media::platform::supports_image(&modalities.input))
    {
        capabilities.insert("image_input".to_owned());
    }
    Ok(ModelMetadata {
        id: Some(record.model_id.clone()),
        family: record.metadata.family.clone(),
        selector,
        capabilities: capabilities.into_iter().collect(),
        extensions,
    })
}

fn configured_string<'a>(
    field: &str,
    options: &'a BTreeMap<String, Value>,
    credentials: &'a BTreeMap<String, Value>,
) -> Option<&'a str> {
    options
        .get(field)
        .and_then(Value::as_str)
        .or_else(|| credentials.get(field).and_then(Value::as_str))
        .map(str::trim)
        .filter(|value| !value.is_empty())
}

fn websocket_scope_key(
    provider_id: Option<&str>,
    plugin_identity: &str,
    credentials: &BTreeMap<String, Value>,
    proxy_reuse_identity: &str,
) -> anyhow::Result<String> {
    let encoded = serde_json::to_vec(credentials)?;
    let credential_hash = stravia_runtime_contract::protocol::ir::canonical::hash_hex(
        &stravia_runtime_contract::protocol::ir::canonical::hash_bytes(&encoded),
    );
    match provider_id {
        Some(provider_id) => Ok(serde_json::to_string(&(
            "provider",
            provider_id,
            plugin_identity,
            credential_hash,
            proxy_reuse_identity,
        ))?),
        None => Ok(serde_json::to_string(&(
            "session",
            plugin_identity,
            credential_hash,
            proxy_reuse_identity,
        ))?),
    }
}

fn is_public_client_header(name: &str) -> bool {
    matches!(
        name.to_ascii_lowercase().as_str(),
        "accept"
            | "accept-language"
            | "idempotency-key"
            | "openai-beta"
            | "session-id"
            | "session_id"
            | "conversation_id"
            | "thread-id"
            | "x-client-request-id"
    )
}

fn filtered_client_headers(
    headers: &[(String, String)],
    channel: &stravia_vendor_sdk::ChannelDescriptor,
) -> Vec<(String, String)> {
    headers
        .iter()
        .filter_map(|(name, value)| {
            let name = name.to_ascii_lowercase();
            let allowed = is_public_client_header(&name) || channel.allows_client_header(&name);
            (allowed
                && !value
                    .bytes()
                    .any(|byte| byte.is_ascii_control() && byte != b'\t'))
            .then(|| (name, value.clone()))
        })
        .collect()
}

fn apply_host_metadata(metadata: &mut BTreeMap<String, Value>) {
    metadata.insert(
        "host_platform".into(),
        Value::String(std::env::consts::OS.into()),
    );
}

async fn ensure_recovery_complete(
    store: &PluginStore,
    provider_id: &str,
    operation: Operation,
    model: Option<&str>,
) -> anyhow::Result<()> {
    let missing = store.recovery(provider_id).await?;
    if missing.iter().any(|kind| kind == "options") && operation != Operation::ConfigValidation {
        anyhow::bail!("provider plugin options must be reconfigured");
    }
    if missing.iter().any(|kind| kind == "credentials")
        && !matches!(operation, Operation::Auth | Operation::ConfigValidation)
    {
        anyhow::bail!("provider plugin credentials must be reconfigured");
    }
    if model.is_some()
        && missing.iter().any(|kind| kind == "models")
        && !matches!(
            operation,
            Operation::Discover | Operation::ConfigValidation | Operation::Auth
        )
    {
        anyhow::bail!("provider model metadata must be rediscovered");
    }
    Ok(())
}

/// ADR-0073：判定 vendor 执行错误是否为"上游确认拒绝当前凭据"的证据，
/// 与推理路径归一化为 upstream `provider_auth_error` 的规则一致：
/// 上游 401、非 403 的 AuthenticationError，或 Vendor 声明的 Auth 拒绝。
/// 本地校验、Hook 拒绝与 403 授权失败不算。
pub fn is_credential_rejection(error: &anyhow::Error) -> bool {
    let Some(error) = error.downcast_ref::<RuntimeError>() else {
        return false;
    };
    if error.account_hold_signal().is_some() {
        return false;
    }
    if error.upstream_status() == Some(403) {
        return false;
    }
    if error.is_upstream_failure() {
        return error.upstream_status() == Some(401)
            || (error.upstream_status() != Some(403)
                && matches!(
                    error.model_error_kind(),
                    Some(AiErrorKind::AuthenticationError)
                ));
    }
    matches!(
        error,
        RuntimeError::Plugin {
            kind: ErrorKind::Auth,
            ..
        }
    )
}

fn same_provider_generation(left: &Provider, right: &Provider) -> bool {
    left.id == right.id
        && left.vendor == right.vendor
        && left.protocol == right.protocol
        && left.base_url == right.base_url
        && left.channel == right.channel
        && left.preset_key == right.preset_key
        && left.models_source == right.models_source
        && left.static_models == right.static_models
        && left.api_key == right.api_key
        && left.adapter_credentials == right.adapter_credentials
        && left.vendor_options == right.vendor_options
        && left.auth_mode == right.auth_mode
        && left.proxy_mode == right.proxy_mode
        && left.is_enabled == right.is_enabled
        && left.updated_at == right.updated_at
}

enum StateScope {
    Provider {
        store: PluginStore,
        vendor_id: String,
        provider_id: String,
        data_epoch: i64,
        format_version: String,
    },
    Session(Arc<Mutex<Option<Vec<u8>>>>),
}

struct ScopedHostServices {
    network: VendorNetwork,
    operation: Arc<VendorOperation>,
    cancellation: CancellationToken,
    events: Option<mpsc::Sender<VendorEvent>>,
    publication: VendorPublicationFence,
    state: StateScope,
    atomic_state: Option<AtomicConversationContext>,
    history_boundary_candidate: Option<crate::generation_chain::HistoryBoundaryCandidate>,
    secrets: ProtectedSecrets,
    event_delivery_failed: AtomicBool,
}

#[cfg(test)]
pub(crate) fn released_compat_services(
    network: VendorNetwork,
    store: PluginStore,
    provider_id: String,
    operation: Arc<VendorOperation>,
    cancellation: CancellationToken,
    deadline: Deadline,
    events: mpsc::Sender<VendorEvent>,
) -> Arc<dyn HostServices> {
    let publication = operation.publication_fence(cancellation.clone(), deadline);
    Arc::new(ScopedHostServices {
        network,
        operation,
        cancellation,
        events: Some(events),
        publication,
        state: StateScope::Provider {
            store,
            vendor_id: "fixture.net-1-0-compat".into(),
            provider_id,
            data_epoch: 1,
            format_version: "1".into(),
        },
        atomic_state: None,
        history_boundary_candidate: None,
        secrets: ProtectedSecrets::default(),
        event_delivery_failed: AtomicBool::new(false),
    })
}

impl ScopedHostServices {
    fn ensure_current(&self) -> Result<(), HostFailure> {
        if self.cancellation.is_cancelled() {
            return Err(cancelled_failure());
        }
        self.operation
            .ensure_current()
            .map_err(|_| cancelled_failure())
    }
}

/// 从 `private_state` 提取需要保护的秘密。
///
/// JSON 载荷只按秘密字段规则提取，避免把 `redirect_uri`、`region`、`kty: "EC"`、`crv: "P-256"`
/// 等普通元数据注册进全局字面替换表；非 JSON 原始载荷仅在满足强秘密判定时注册。
fn register_private_state_secrets(secrets: &ProtectedSecrets, bytes: &[u8]) {
    if let Ok(value) = serde_json::from_slice::<Value>(bytes) {
        match &value {
            Value::Object(_) | Value::Array(_) => register_json_secrets(secrets, &value, false, 0),
            Value::String(text) => register_strong_secret_string(secrets, text),
            Value::Null | Value::Bool(_) | Value::Number(_) => {}
        }
        return;
    }
    if let Ok(text) = std::str::from_utf8(bytes) {
        register_strong_secret_string(secrets, text);
    }
}

/// 从 Provider 级 atomic/volatile state 提取需要保护的秘密（如 Devin 的 `jwt`）。
///
/// 仅检查结构化 JSON 中的凭据字段，跳过普通路由/握手元数据（如 `prod`、`daily`、`turn_metadata`）。
pub(super) fn register_provider_state_secrets(secrets: &ProtectedSecrets, bytes: &[u8]) {
    if let Ok(value @ (Value::Object(_) | Value::Array(_))) = serde_json::from_slice::<Value>(bytes)
    {
        register_json_secrets(secrets, &value, false, 0);
    }
}

#[async_trait]
impl HostServices for ScopedHostServices {
    async fn open_volatile_state(&self, key: String) -> Result<Arc<dyn HostStateCell>, StateError> {
        self.open_volatile_cell(key).await
    }

    async fn open_state(
        &self,
        scope: AtomicStateScope,
        key: String,
    ) -> Result<Arc<dyn HostStateCell>, StateError> {
        self.open_atomic_cell(scope, key).await
    }

    fn validate_net_option(&self, key: &str, value: &str) -> Result<(), net::OptionError> {
        self.network.validate_net_option(key, value)
    }

    fn http_start(
        &self,
        request: net::Request,
        options: net::Options,
    ) -> Result<Arc<dyn HostHttpResponse>, HostFailure> {
        self.ensure_current()?;
        self.network.http_start(request, options)
    }

    async fn ws_connect(
        &self,
        request: net::ConnectRequest,
        options: net::Options,
    ) -> Result<Arc<dyn HostWebSocket>, HostFailure> {
        self.ensure_current()?;
        self.network.ws_connect(request, options).await
    }

    async fn read_private_state(&self) -> Result<Option<Vec<u8>>, HostFailure> {
        self.ensure_current()?;
        let result = match &self.state {
            StateScope::Provider {
                store,
                vendor_id,
                provider_id,
                format_version,
                ..
            } => {
                let stored = tokio::select! {
                    biased;
                    _ = self.cancellation.cancelled() => return Err(cancelled_failure()),
                    _ = self.operation.cancellation().cancelled() => return Err(cancelled_failure()),
                    result = store.read_private_state(vendor_id, provider_id) => result,
                };
                match stored {
                    Ok(Some((stored_format, bytes))) if stored_format == *format_version => {
                        Some(bytes)
                    }
                    Ok(Some(_)) => {
                        return Err(HostFailure::new(
                            ErrorKind::Trapped,
                            "vendor private state has an incompatible format",
                        ));
                    }
                    Ok(None) => None,
                    Err(_) => return Err(storage_failure()),
                }
            }
            StateScope::Session(state) => {
                let guard = tokio::select! {
                    biased;
                    _ = self.cancellation.cancelled() => return Err(cancelled_failure()),
                    _ = self.operation.cancellation().cancelled() => return Err(cancelled_failure()),
                    guard = state.lock() => guard,
                };
                guard.clone()
            }
        };
        self.ensure_current()?;
        if let Some(bytes) = &result {
            register_private_state_secrets(&self.secrets, bytes);
        }
        Ok(result)
    }

    async fn write_private_state(&self, bytes: Vec<u8>) -> Result<(), HostFailure> {
        self.ensure_current()?;
        let fence = self
            .operation
            .write_fence()
            .await
            .map_err(|_| cancelled_failure())?;
        self.ensure_current()?;
        register_private_state_secrets(&self.secrets, &bytes);
        match &self.state {
            StateScope::Provider {
                store,
                vendor_id,
                provider_id,
                data_epoch,
                format_version,
            } => {
                tokio::select! {
                    biased;
                    _ = self.cancellation.cancelled() => return Err(cancelled_failure()),
                    _ = self.operation.cancellation().cancelled() => return Err(cancelled_failure()),
                    result = store.write_private_state(
                        vendor_id,
                        provider_id,
                        *data_epoch,
                        format_version,
                        &bytes,
                    ) => result.map_err(plugin_storage_failure)?,
                }
            }
            StateScope::Session(state) => {
                let mut guard = tokio::select! {
                    biased;
                    _ = self.cancellation.cancelled() => return Err(cancelled_failure()),
                    _ = self.operation.cancellation().cancelled() => return Err(cancelled_failure()),
                    guard = state.lock() => guard,
                };
                self.ensure_current()?;
                *guard = Some(bytes);
            }
        }
        self.ensure_current()?;
        drop(fence);
        Ok(())
    }

    async fn emit_event(&self, mut event: RuntimeEvent) -> Result<(), HostFailure> {
        self.ensure_current()?;
        let Some(events) = &self.events else {
            self.event_delivery_failed.store(true, Ordering::Release);
            return Err(HostFailure::new(
                ErrorKind::Trapped,
                "model events are not accepted for this operation",
            ));
        };
        // 字面秘密与通用凭据结构都要保护，包括 URL 编码后不再匹配原值的回显。
        match &mut event {
            RuntimeEvent::Delta(
                stravia_runtime_contract::protocol::ir::AiStreamDelta::StreamError { error },
            ) => {
                self.secrets.text(&mut error.message);
                error.message = crate::interaction_observation::redact_text(&error.message);
                if let Some(raw) = &mut error.raw {
                    self.secrets.value(raw);
                    crate::interaction_observation::redact_value(raw);
                }
            }
            RuntimeEvent::Failed { message, .. } => {
                self.secrets.text(message);
                *message = crate::interaction_observation::redact_text(message);
            }
            _ => {}
        }
        let fence = self
            .operation
            .write_fence()
            .await
            .map_err(|_| cancelled_failure())?;
        self.ensure_current()?;
        tokio::select! {
            biased;
            _ = self.cancellation.cancelled() => return Err(cancelled_failure()),
            _ = self.operation.cancellation().cancelled() => return Err(cancelled_failure()),
            result = events.send(VendorEvent {
                event,
                publication: self.publication.clone(),
            }) => {
                if result.is_err() {
                    self.event_delivery_failed.store(true, Ordering::Release);
                    return Err(cancelled_failure());
                }
            }
        }
        self.ensure_current()?;
        drop(fence);
        Ok(())
    }

    fn log(&self, level: LogLevel, message: &str) {
        let mut message = message.to_owned();
        self.secrets.text(&mut message);
        let message = crate::interaction_observation::redact_text(&message);
        match level {
            LogLevel::Debug => {
                tracing::debug!(target: "stravia::vendor", message = %message, "vendor plugin log")
            }
            LogLevel::Info => {
                tracing::info!(target: "stravia::vendor", message = %message, "vendor plugin log")
            }
            LogLevel::Warn => {
                tracing::warn!(target: "stravia::vendor", message = %message, "vendor plugin log")
            }
            LogLevel::Error => {
                tracing::error!(target: "stravia::vendor", message = %message, "vendor plugin log")
            }
        }
    }

    fn generation_is_current(&self, _generation: u64) -> bool {
        self.ensure_current().is_ok()
    }
}

const MAX_EMBEDDED_SECRET_JSON_DEPTH: usize = 4;

#[derive(Clone, Copy, PartialEq, Eq)]
enum SecretKeyKind {
    /// 明确的凭据/认证秘密字段，值本身（或其嵌套秘密字段）直接注册。
    Direct,
    /// 过于泛化的键名（如 `key`/`sig`），仅在值满足强秘密判定时注册，避免误伤 `"default"` 等普通词。
    StrongOnly,
    /// HTTP 头集合（对象或 `[name, value]` 数组），只提取敏感头的值。
    Headers,
    /// 非秘密字段；若外层已在秘密容器内，仅递归或提取强秘密叶子，否则只继续向下查找嵌套秘密键。
    None,
}

/// 复用 `interaction_observation::is_credential_key` 并补充插件状态/OAuth 专有秘密字段，
/// 同时排除明确非秘密的 `*_key` 元数据键（例如 `extend_oauth_credentials` 写入的 `driver_key`）。
fn classify_plugin_secret_key(key: &str) -> SecretKeyKind {
    let lower = key.to_ascii_lowercase();
    if matches!(
        lower.as_str(),
        "driver_key" | "prompt_cache_key" | "key_id" | "public_key" | "publickey"
    ) {
        return SecretKeyKind::None;
    }
    if lower == "headers" || lower.ends_with("_headers") || lower.ends_with("-headers") {
        return SecretKeyKind::Headers;
    }
    if matches!(lower.as_str(), "key" | "sig") {
        return SecretKeyKind::StrongOnly;
    }
    if crate::interaction_observation::is_credential_key(key)
        || matches!(
            lower.as_str(),
            "jwt"
                | "dpopkey"
                | "tokens"
                | "code_verifier"
                | "codeverifier"
                | "verifier"
                | "device_code"
                | "devicecode"
                | "authorization_code"
                | "auth_code"
        )
    {
        SecretKeyKind::Direct
    } else {
        SecretKeyKind::None
    }
}

fn strip_auth_scheme(value: &str) -> Option<&str> {
    for scheme in ["bearer ", "basic "] {
        if let Some((prefix, rest)) = value.split_at_checked(scheme.len())
            && prefix.eq_ignore_ascii_case(scheme)
        {
            let token = rest.trim();
            return (!token.is_empty()).then_some(token);
        }
    }
    None
}

fn register_secret_string(secrets: &ProtectedSecrets, text: &str, depth: usize) {
    let trimmed = text.trim();
    if trimmed.is_empty() {
        return;
    }
    if depth < MAX_EMBEDDED_SECRET_JSON_DEPTH
        && trimmed.starts_with('{')
        && let Ok(parsed @ Value::Object(_)) = serde_json::from_str::<Value>(trimmed)
    {
        secrets.register([trimmed]);
        register_json_secrets(secrets, &parsed, false, depth + 1);
        return;
    }
    secrets.register([trimmed]);
    if let Some(token) = strip_auth_scheme(trimmed) {
        secrets.register([token]);
    }
}

fn register_strong_secret_string(secrets: &ProtectedSecrets, text: &str) {
    let trimmed = text.trim();
    if trimmed.is_empty() {
        return;
    }
    if !stravia_credential_protection::strength::is_weak(trimmed) {
        secrets.register([trimmed]);
    }
    if let Some(token) = strip_auth_scheme(trimmed)
        && !stravia_credential_protection::strength::is_weak(token)
    {
        secrets.register([token]);
    }
}

fn register_headers_value(secrets: &ProtectedSecrets, value: &Value, depth: usize) {
    match value {
        Value::Object(entries) => {
            for (name, val) in entries {
                if super::network::is_sensitive_header_name(name)
                    && let Value::String(text) = val
                {
                    register_secret_string(secrets, text, depth);
                }
            }
        }
        Value::Array(items) => {
            for item in items {
                if let Value::Array(pair) = item
                    && let [Value::String(name), Value::String(val)] = pair.as_slice()
                    && super::network::is_sensitive_header_name(name)
                {
                    register_secret_string(secrets, val, depth);
                }
            }
        }
        _ => {}
    }
}

fn register_secret_value(secrets: &ProtectedSecrets, value: &Value, depth: usize) {
    match value {
        Value::String(text) => register_secret_string(secrets, text, depth),
        // 秘密键指向结构化容器时（如 `dpop_key` JWK 或 `tokens` 缓存表），
        // 嵌套的秘密键直接注册，其余叶子仅在满足强秘密判定时注册，避免把 `"EC"`、`"P-256"` 当作秘密。
        Value::Array(_) | Value::Object(_) => register_json_secrets(secrets, value, true, depth),
        Value::Null | Value::Bool(_) | Value::Number(_) => {}
    }
}

fn register_json_field_secrets(
    secrets: &ProtectedSecrets,
    key: &str,
    value: &Value,
    in_secret_container: bool,
    depth: usize,
) {
    match classify_plugin_secret_key(key) {
        SecretKeyKind::Direct => register_secret_value(secrets, value, depth),
        SecretKeyKind::StrongOnly => match value {
            Value::String(text) => register_strong_secret_string(secrets, text),
            Value::Array(_) | Value::Object(_) => {
                register_json_secrets(secrets, value, true, depth);
            }
            Value::Null | Value::Bool(_) | Value::Number(_) => {}
        },
        SecretKeyKind::Headers => register_headers_value(secrets, value, depth),
        SecretKeyKind::None => register_json_secrets(secrets, value, in_secret_container, depth),
    }
}

fn register_json_secrets(
    secrets: &ProtectedSecrets,
    value: &Value,
    in_secret_container: bool,
    depth: usize,
) {
    match value {
        Value::String(text) if in_secret_container => register_strong_secret_string(secrets, text),
        Value::Array(values) => {
            for item in values {
                register_json_secrets(secrets, item, in_secret_container, depth);
            }
        }
        Value::Object(values) => {
            // 令牌缓存条目的 `value` 是凭据，即使较短也必须注册。
            let cached_credential =
                in_secret_container && values.get("expires_at_unix").is_some_and(Value::is_u64);
            for (key, item) in values {
                if cached_credential && key == "value" {
                    register_secret_value(secrets, item, depth);
                } else {
                    register_json_field_secrets(secrets, key, item, in_secret_container, depth);
                }
            }
        }
        Value::String(_) | Value::Null | Value::Bool(_) | Value::Number(_) => {}
    }
}

fn register_snapshot_secrets(
    secrets: &ProtectedSecrets,
    provider: &ProviderSnapshot,
    descriptor: Option<&stravia_vendor_sdk::ProviderDescriptor>,
) {
    let declared_secrets: BTreeSet<&str> = descriptor
        .into_iter()
        .flat_map(|descriptor| descriptor.config_fields.iter())
        .filter(|field| field.secret)
        .map(|field| field.key.as_str())
        .collect();
    for (key, value) in &provider.credentials {
        if declared_secrets.contains(key.as_str()) {
            register_secret_value(secrets, value, 0);
        } else {
            register_json_field_secrets(secrets, key, value, false, 0);
        }
    }
    for (name, value) in &provider.client_headers {
        if !is_public_client_header(name) && super::network::is_sensitive_header_name(name) {
            register_secret_string(secrets, value, 0);
        }
    }
}

fn cancelled_failure() -> HostFailure {
    HostFailure::new(ErrorKind::Cancelled, "vendor operation was cancelled")
}

fn storage_failure() -> HostFailure {
    HostFailure::new(ErrorKind::Trapped, "vendor private state storage failed")
}

fn plugin_storage_failure(error: PluginStorageError) -> HostFailure {
    match error {
        PluginStorageError::StaleOperation
        | PluginStorageError::Changed
        | PluginStorageError::MissingLineage => cancelled_failure(),
        PluginStorageError::KeyChanged | PluginStorageError::VersionConflict => {
            HostFailure::new(ErrorKind::Trapped, error.to_string())
        }
        PluginStorageError::Storage | PluginStorageError::Limit => storage_failure(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[cfg(not(feature = "no-bundled-vendors"))]
    #[tokio::test]
    async fn platform_error_uses_pinned_component_not_provider_profile() -> anyhow::Result<()> {
        use crate::flight_recorder::{FlightRecorderEngine, PlatformOpHandle};
        use crate::plugin::builtin::BundledPlugins;

        let cache = crate::test_support::shared_compile_cache();
        let (plugins, _) = BundledPlugins::load(cache.as_ref()).await?;
        let base = &plugins.plugins["base"];
        let directory = tempfile::tempdir()?;
        let recorder = FlightRecorderEngine::new(directory.path().to_path_buf(), 7)?;
        let op = PlatformOpHandle::start(
            recorder.clone(),
            "oauth_session",
            Some("connection".into()),
            None,
            7,
        );
        op.set_vendor_context(Some("profile".into()), None, None);
        let mut context = VendorCallContext::new(
            CancellationToken::new(),
            Deadline::fixed(std::time::Instant::now() + std::time::Duration::from_secs(30)),
        );
        context.operation_sink = Some(Arc::new(op.clone()));
        context.set_vendor_context("profile", Some("connection"), &base.loaded);
        op.finish_error("failed", "operation failed", None, false)
            .await;
        let snapshot = recorder
            .get_platform_error(op.op_id())
            .unwrap()
            .runtime_snapshot;
        assert_eq!(snapshot.provider_id.as_deref(), Some("connection"));
        assert_eq!(snapshot.vendor_id.as_deref(), Some("profile"));
        assert_eq!(snapshot.plugin_id.as_deref(), Some("base"));
        assert_eq!(
            snapshot.plugin_digest.as_deref(),
            Some(base.loaded.identity())
        );
        assert_eq!(
            snapshot.plugin_version.unwrap(),
            base.loaded.descriptor().version.to_string()
        );
        recorder.shutdown().await;
        Ok(())
    }

    #[tokio::test]
    async fn registration_freezes_interleaved_turns_and_accumulates_provider_evidence()
    -> anyhow::Result<()> {
        let directory = tempfile::tempdir()?;
        let pool = crate::test_support::migrated_sqlite_file_pool(directory.path()).await?;
        let store = PluginStore::sqlite(pool);
        let context = AtomicConversationContext {
            principal: "turn-registration".into(),
            admission_id: stravia_runtime_contract::identifier::GenerationChainId::new()
                .into_string(),
            atomic_lease_id: stravia_runtime_contract::identifier::GenerationChainId::new()
                .into_string(),
        };
        store
            .fork_atomic_state(
                &context.principal,
                &context.admission_id,
                None,
                &context.atomic_lease_id,
            )
            .await?;
        let a = ModelTurnRegistration::new("turn-a".into(), context.clone());
        let b = ModelTurnRegistration::new("turn-b".into(), context);
        let facts = |cursor: crate::plugin::store::ModelTurnCursor| {
            (
                cursor.index,
                cursor.mixed_providers,
                cursor.lineage_branched,
            )
        };
        assert_eq!(
            facts(a.register(&store, "provider-a").await?),
            (0, false, false)
        );
        assert_eq!(
            facts(b.register(&store, "provider-a").await?),
            (1, false, false)
        );
        assert_eq!(
            facts(a.register(&store, "provider-a").await?),
            (0, false, false)
        );
        assert_eq!(
            facts(a.register(&store, "provider-b").await?),
            (0, true, false)
        );
        assert_eq!(
            facts(a.register(&store, "provider-a").await?),
            (0, true, false)
        );
        let c = ModelTurnRegistration::new("turn-c".into(), b.atomic_state.clone());
        assert_eq!(
            facts(c.register(&store, "provider-a").await?),
            (2, true, false)
        );
        let recreated = ModelTurnRegistration::new("turn-c".into(), b.atomic_state.clone());
        assert_eq!(
            facts(recreated.register(&store, "provider-a").await?),
            (2, true, false)
        );

        let second_context = AtomicConversationContext {
            principal: "same-turn-registration".into(),
            admission_id: stravia_runtime_contract::identifier::GenerationChainId::new()
                .into_string(),
            atomic_lease_id: stravia_runtime_contract::identifier::GenerationChainId::new()
                .into_string(),
        };
        store
            .fork_atomic_state(
                &second_context.principal,
                &second_context.admission_id,
                None,
                &second_context.atomic_lease_id,
            )
            .await?;
        let first = ModelTurnRegistration::new("first".into(), second_context.clone());
        assert_eq!(
            facts(first.register(&store, "provider-a").await?),
            (0, false, false)
        );
        assert_eq!(
            facts(first.register(&store, "provider-b").await?),
            (0, true, false)
        );
        let next = ModelTurnRegistration::new("next".into(), second_context.clone());
        assert_eq!(
            facts(next.register(&store, "provider-a").await?),
            (1, true, false)
        );
        let recreated_next = ModelTurnRegistration::new("next".into(), second_context);
        assert_eq!(
            facts(recreated_next.register(&store, "provider-a").await?),
            (1, true, false)
        );

        // Verify fork_count -> branched flag: first child is linear (false), second fork from
        // the same parent checkpoint is branched (true).
        let parent_admission =
            stravia_runtime_contract::identifier::GenerationChainId::new().into_string();
        let parent_lease =
            stravia_runtime_contract::identifier::GenerationChainId::new().into_string();
        store
            .fork_atomic_state("fork-principal", &parent_admission, None, &parent_lease)
            .await?;
        let checkpoint_id =
            stravia_runtime_contract::identifier::GenerationChainId::new().into_string();
        store
            .checkpoint_atomic_state(
                "fork-principal",
                &parent_admission,
                &checkpoint_id,
                &parent_lease,
            )
            .await?;

        let child1_admission =
            stravia_runtime_contract::identifier::GenerationChainId::new().into_string();
        let child1_lease =
            stravia_runtime_contract::identifier::GenerationChainId::new().into_string();
        store
            .fork_atomic_state(
                "fork-principal",
                &child1_admission,
                Some(&checkpoint_id),
                &child1_lease,
            )
            .await?;
        let child1 = ModelTurnRegistration::new(
            "child1-turn".into(),
            AtomicConversationContext {
                principal: "fork-principal".into(),
                admission_id: child1_admission,
                atomic_lease_id: child1_lease,
            },
        );
        assert_eq!(
            facts(child1.register(&store, "provider-a").await?),
            (0, false, false)
        );

        // Second child from the same parent checkpoint marks lineage branched = true.
        let child2_admission =
            stravia_runtime_contract::identifier::GenerationChainId::new().into_string();
        let child2_lease =
            stravia_runtime_contract::identifier::GenerationChainId::new().into_string();
        store
            .fork_atomic_state(
                "fork-principal",
                &child2_admission,
                Some(&checkpoint_id),
                &child2_lease,
            )
            .await?;
        let child2 = ModelTurnRegistration::new(
            "child2-turn".into(),
            AtomicConversationContext {
                principal: "fork-principal".into(),
                admission_id: child2_admission,
                atomic_lease_id: child2_lease,
            },
        );
        assert_eq!(
            facts(child2.register(&store, "provider-a").await?),
            (0, false, true)
        );
        Ok(())
    }

    fn header_channel(id: &str, names: &[&str]) -> stravia_vendor_sdk::ChannelDescriptor {
        stravia_vendor_sdk::ChannelDescriptor {
            id: id.into(),
            catalog_id: None,
            name: stravia_vendor_sdk::LocalizedText::english(id),
            description: None,
            auth: None,
            protocol: None,
            protocols: Vec::new(),
            static_protocol: None,
            default_base_url: None,
            default_models_source: None,
            consumes_catalog_models: false,
            capabilities: BTreeSet::from([stravia_vendor_sdk::Capability::Infer]),
            client_header_names: names.iter().map(|name| (*name).into()).collect(),
            model_capabilities: BTreeSet::new(),
        }
    }

    #[test]
    fn client_header_consumer_uses_exact_channel_declarations_and_preserves_public_headers() {
        let declared = header_channel("declared", &["x-plugin-context"]);
        let undeclared = header_channel("undeclared", &[]);
        let headers = vec![
            ("X-Plugin-Context".into(), "declared-value".into()),
            ("x-plugin-context-extra".into(), "not-declared".into()),
            ("x-other-plugin-context".into(), "not-declared".into()),
        ];
        assert_eq!(
            filtered_client_headers(&headers, &declared),
            vec![("x-plugin-context".into(), "declared-value".into())],
        );
        assert!(filtered_client_headers(&headers, &undeclared).is_empty());

        let public: Vec<_> = [
            "accept",
            "accept-language",
            "idempotency-key",
            "openai-beta",
            "session-id",
            "session_id",
            "conversation_id",
            "thread-id",
            "x-client-request-id",
        ]
        .into_iter()
        .map(|name| (name.into(), "public-value".into()))
        .collect();
        assert_eq!(filtered_client_headers(&public, &undeclared), public);
    }

    #[test]
    fn client_header_consumer_defends_unvalidated_declarations_and_control_bytes() {
        let denied = [
            "authorization",
            "proxy-authorization",
            "cookie",
            "set-cookie",
            "x-api-key",
            "api-key",
            "x-goog-api-key",
            "connection",
            "proxy-connection",
            "keep-alive",
            "transfer-encoding",
            "upgrade",
            "host",
            "content-length",
            "te",
            "trailer",
            "x-plugin-*",
            "X-Plugin-Mixed",
            "invalid header",
        ];
        let mut channel = header_channel("unvalidated", &denied);
        channel
            .client_header_names
            .insert("x-plugin-context".into());
        let headers: Vec<_> = denied
            .into_iter()
            .map(|name| (name.into(), "secret".into()))
            .chain([("x-plugin-unlisted".into(), "not-declared".into())])
            .collect();
        assert!(filtered_client_headers(&headers, &channel).is_empty());
        for byte in (0_u8..=31).filter(|byte| *byte != b'\t').chain([127]) {
            let value = format!("before{}after", char::from(byte));
            let headers = vec![
                ("x-plugin-context".into(), value.clone()),
                ("accept".into(), value),
            ];
            assert!(
                filtered_client_headers(&headers, &channel).is_empty(),
                "byte {byte}"
            );
        }
        assert_eq!(
            filtered_client_headers(
                &[("X-Plugin-Context".into(), "safe value".into())],
                &channel
            ),
            vec![("x-plugin-context".into(), "safe value".into())],
        );
        let legal_values = vec![
            ("x-plugin-context".into(), "before\tafter".into()),
            ("accept".into(), "text/plain;\tq=0.8".into()),
            ("accept-language".into(), "en,\tzh;q=0.8".into()),
            ("x-plugin-context".into(), "opaque-é".into()),
        ];
        assert_eq!(
            filtered_client_headers(&legal_values, &channel),
            legal_values
        );
    }

    fn runtime(kind: ErrorKind, upstream_status: Option<u16>) -> anyhow::Error {
        RuntimeError::from_guest(kind, "diagnostic".to_string(), upstream_status).into()
    }

    #[test]
    fn credential_rejection_requires_upstream_evidence() {
        // 上游 401 是最直接的凭据拒绝证据
        assert!(is_credential_rejection(&runtime(
            ErrorKind::upstream(None, None),
            Some(401),
        )));
        // 上游明确分类为 AuthenticationError（非 403）同样算证据
        assert!(is_credential_rejection(&runtime(
            ErrorKind::upstream(Some(AiErrorKind::AuthenticationError), None),
            Some(400),
        )));
        // vendor 直接声明凭据失败（如 OAuth 不可刷新）
        assert!(is_credential_rejection(&runtime(ErrorKind::Auth, None)));

        // 403 是授权问题而非凭据失效——key 有效但无权限
        assert!(!is_credential_rejection(&runtime(
            ErrorKind::upstream(Some(AiErrorKind::AuthenticationError), None),
            Some(403),
        )));
        assert!(!is_credential_rejection(&runtime(
            ErrorKind::upstream(Some(AiErrorKind::AuthorizationError), None),
            Some(403),
        )));
        assert!(!is_credential_rejection(&runtime(
            ErrorKind::Auth,
            Some(403)
        )));
        // 非认证类上游失败（限流、无效请求）不算
        assert!(!is_credential_rejection(&runtime(
            ErrorKind::upstream(Some(AiErrorKind::RateLimitError), None),
            Some(429),
        )));
        assert!(!is_credential_rejection(&runtime(
            ErrorKind::upstream(None, None),
            Some(500),
        )));
        // 本地/插件失败不是上游证据
        assert!(!is_credential_rejection(&runtime(ErrorKind::Invalid, None)));
        assert!(!is_credential_rejection(&runtime(ErrorKind::Trapped, None)));
        // 非 RuntimeError（如本地 anyhow）不算
        assert!(!is_credential_rejection(&anyhow::anyhow!("local")));
    }

    #[test]
    fn snapshot_secrets_protect_credentials_without_redacting_metadata_or_public_headers() {
        use serde_json::json;

        let mut credentials = BTreeMap::new();
        credentials.insert("access_token".into(), json!("tok_live_access_1234567890"));
        credentials.insert("refresh_token".into(), json!("tok_live_refresh_1234567890"));
        credentials.insert("driver_key".into(), json!("codex"));
        credentials.insert("scheme".into(), json!("Bearer"));
        credentials.insert(
            "scopes".into(),
            json!(["openid", "profile", "email", "offline_access"]),
        );
        credentials.insert(
            "resource_url".into(),
            json!("https://chatgpt.com/backend-api/codex"),
        );
        credentials.insert(
            "raw".into(),
            json!({
                "token_type": "Bearer",
                "scope": "openid profile email",
                "id_token": "tok_live_id_1234567890",
            }),
        );
        credentials.insert(
            "dpopKey".into(),
            json!({
                "kty": "EC",
                "crv": "P-256",
                "x": "XXXXXXXXXXXXXXXXXXXXXXXXXXXXXXXXXXXXXXXXXXX",
                "y": "YYYYYYYYYYYYYYYYYYYYYYYYYYYYYYYYYYYYYYYYYYY",
                "d": "ZZZZZZZZZZZZZZZZZZZZZZZZZZZZZZZZZZZZZZZZZZZ",
            }),
        );
        credentials.insert("customPassphrase".into(), json!("测试用口令"));
        credentials.insert(
            "credentials".into(),
            json!(
                r#"{"type":"service_account","project_id":"demo-proj","private_key":"-----BEGIN PRIVATE KEY-----\nSECRET_KEY_MATERIAL\n-----END PRIVATE KEY-----\n"}"#
            ),
        );
        let provider = ProviderSnapshot {
            provider_id: "codex".into(),
            channel: "oauth".into(),
            base_url: "https://chatgpt.com/backend-api/codex".into(),
            protocol: "open-responses".into(),
            options: BTreeMap::new(),
            credentials,
            model: Some("gpt-6.2-sol".into()),
            model_metadata: None,
            client_headers: vec![
                ("accept".into(), "*/*".into()),
                ("accept-language".into(), "en".into()),
                ("idempotency-key".into(), "req-idemp-1".into()),
                ("x-custom-token".into(), "hdr-secret-999".into()),
            ],
            operation_metadata: BTreeMap::new(),
        };
        let descriptor = stravia_vendor_sdk::ProviderDescriptor {
            provider_id: "codex".into(),
            icon_svg: None,
            catalog_id: None,
            display_name: "Codex".into(),
            description: None,
            channels: Vec::new(),
            capabilities: BTreeSet::new(),
            image_reference_limits: BTreeMap::new(),
            default_image_reference_limit: None,
            supports_transparent_image_background: false,
            config_groups: Vec::new(),
            config_fields: vec![
                stravia_vendor_sdk::ConfigField {
                    key: "customPassphrase".into(),
                    label: stravia_vendor_sdk::LocalizedText::english("Passphrase"),
                    description: None,
                    kind: stravia_vendor_sdk::ConfigFieldKind::String { multiline: false },
                    required: false,
                    default_json: None,
                    group: None,
                    secret: true,
                    min: None,
                    max: None,
                    max_length: None,
                    pattern: None,
                    visible_when: None,
                },
                stravia_vendor_sdk::ConfigField {
                    key: "credentials".into(),
                    label: stravia_vendor_sdk::LocalizedText::english("Service Account"),
                    description: None,
                    kind: stravia_vendor_sdk::ConfigFieldKind::String { multiline: true },
                    required: false,
                    default_json: None,
                    group: None,
                    secret: true,
                    min: None,
                    max: None,
                    max_length: None,
                    pattern: None,
                    visible_when: None,
                },
            ],
            network: stravia_vendor_sdk::NetworkDeclaration {
                base_url_field: None,
                extra_origins: Vec::new(),
                field_origins: Vec::new(),
            },
            data_compat: stravia_vendor_sdk::DataCompatibility::default(),
            website: None,
            implementation: None,
        };

        let secrets = ProtectedSecrets::default();
        register_snapshot_secrets(&secrets, &provider, Some(&descriptor));

        let mut safe_error = "codex Bearer openid profile email EC P-256 service_account demo-proj en */* req-idemp-1".to_owned();
        secrets.text(&mut safe_error);
        assert_eq!(
            safe_error,
            "codex Bearer openid profile email EC P-256 service_account demo-proj en */* req-idemp-1"
        );

        let mut leaked = "access=tok_live_access_1234567890 refresh=tok_live_refresh_1234567890 id=tok_live_id_1234567890 dpop=ZZZZZZZZZZZZZZZZZZZZZZZZZZZZZZZZZZZZZZZZZZZ pass=测试用口令 hdr=hdr-secret-999 pem=-----BEGIN PRIVATE KEY-----\nSECRET_KEY_MATERIAL\n-----END PRIVATE KEY-----\n".to_owned();
        secrets.text(&mut leaked);
        assert_eq!(
            leaked,
            "access=*** refresh=*** id=*** dpop=*** pass=*** hdr=*** pem=***\n"
        );
    }

    #[tokio::test]
    async fn emit_event_preserves_usage_limit_after_codex_lite_journal_and_redacts_real_secrets()
    -> anyhow::Result<()> {
        use serde_json::json;
        use stravia_runtime_contract::identifier::GenerationChainId;
        use stravia_runtime_contract::protocol::ir::{AiError, AiErrorKind, AiStreamDelta};
        use stravia_vendor_runtime::host::{HostServices, RuntimeEvent, StateScope as AtomicScope};

        let storage: crate::storage::DynStorage =
            Arc::new(crate::storage::MemoryStorage::new(vec![], vec![], vec![]));
        let store = storage.vendor_plugins().clone();
        store
            .install(
                &crate::plugin::store::InstalledPlugin {
                    vendor_id: "openai-codex".into(),
                    version: "test".into(),
                    source: "local".into(),
                    descriptor: "{}".into(),
                    component: bytes::Bytes::new(),
                    digest: "test".into(),
                    revision: 1,
                    data_epoch: 1,
                    installed_at: 1,
                    origin: None,
                },
                None,
                &[],
            )
            .await?;
        let provider = storage
            .providers()
            .create(crate::db::models::CreateProviderRecord {
                name: "Codex".into(),
                vendor: Some("openai-codex".into()),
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
        let atomic_state = AtomicConversationContext {
            principal: "omp".into(),
            admission_id: GenerationChainId::new().into_string(),
            atomic_lease_id: GenerationChainId::new().into_string(),
        };
        store
            .fork_atomic_state(
                &atomic_state.principal,
                &atomic_state.admission_id,
                None,
                &atomic_state.atomic_lease_id,
            )
            .await?;

        let tracker = crate::plugin::lifecycle::VendorOperationTracker::default();
        let operation = tracker.begin("openai-codex").unwrap();
        let cancellation = CancellationToken::new();
        let deadline = Deadline::from_now(std::time::Duration::from_secs(30));
        let publication = operation.publication_fence(cancellation.clone(), deadline.clone());
        let (tx, mut rx) = mpsc::channel(4);
        let secrets = ProtectedSecrets::default();

        let mut credentials = BTreeMap::new();
        credentials.insert("access_token".into(), json!("tok_live_codex_secret_12345"));
        credentials.insert("driver_key".into(), json!("codex"));
        credentials.insert("scheme".into(), json!("Bearer"));
        credentials.insert("scopes".into(), json!(["openid", "profile", "email"]));
        let snapshot = ProviderSnapshot {
            provider_id: "openai-codex".into(),
            channel: "oauth".into(),
            base_url: "https://chatgpt.com/backend-api/codex".into(),
            protocol: "open-responses".into(),
            options: BTreeMap::new(),
            credentials,
            model: Some("gpt-6.2-sol".into()),
            model_metadata: None,
            client_headers: vec![("accept-language".into(), "en".into())],
            operation_metadata: BTreeMap::new(),
        };
        register_snapshot_secrets(&secrets, &snapshot, None);

        let services = ScopedHostServices {
            network: VendorNetwork::new(
                Arc::new(crate::plugin::network::transport::VendorTransport::new()),
                crate::plugin::network::VendorNetworkConfig {
                    shapes: Arc::new(crate::plugin::network::shape::ShapeRegistry::builtin()?),
                    resolver: Arc::new(crate::plugin::network::transport::SystemResolver),
                },
                crate::outbound_proxy::ResolvedOutboundProxy::Direct,
                NetworkPolicy::compile([])?,
                operation.clone(),
                cancellation.clone(),
                "open-responses".into(),
            ),
            operation,
            cancellation,
            events: Some(tx),
            publication,
            state: StateScope::Provider {
                store,
                vendor_id: "openai-codex".into(),
                provider_id: provider.id.clone(),
                data_epoch: 1,
                format_version: "1".into(),
            },
            atomic_state: Some(atomic_state),
            history_boundary_candidate: None,
            secrets,
            event_delivery_failed: AtomicBool::new(false),
        };

        let cell = services
            .open_state(AtomicScope::Conversation, "codex-lite-history".into())
            .await
            .map_err(|err| anyhow::anyhow!("{}: {}", err.code, err.message))?;
        let update = json!({
            "boundary_id": "b1",
            "signature": "s1",
            "items": [{
                "type": "additional_tools",
                "tools": [{"type": "function", "name": "glob", "parameters": {"required": ["path", "limit"]}}]
            }, {
                "type": "message",
                "role": "developer",
                "content": [{"type": "input_text", "text": "prompt"}]
            }]
        })
        .to_string();
        let entry = cell
            .journal_append(update, None)
            .await
            .map_err(|err| anyhow::anyhow!("{}: {}", err.code, err.message))?;
        let _ = entry
            .read()
            .await
            .map_err(|err| anyhow::anyhow!("{}: {}", err.code, err.message))?;

        services
            .emit_event(RuntimeEvent::Delta(AiStreamDelta::StreamError {
                error: AiError::new(
                    AiErrorKind::RateLimitError,
                    "The usage limit has been reached",
                ),
            }))
            .await
            .map_err(|err| anyhow::anyhow!("{}", err.message))?;
        services
            .emit_event(RuntimeEvent::Delta(AiStreamDelta::StreamError {
                error: AiError::new(
                    AiErrorKind::AuthenticationError,
                    "rejected tok_live_codex_secret_12345 for codex Bearer",
                ),
            }))
            .await
            .map_err(|err| anyhow::anyhow!("{}", err.message))?;

        let first = rx.recv().await.expect("first event");
        match first.event {
            RuntimeEvent::Delta(AiStreamDelta::StreamError { error }) => {
                assert_eq!(error.message, "The usage limit has been reached");
            }
            other => panic!("unexpected event: {other:?}"),
        }
        let second = rx.recv().await.expect("second event");
        match second.event {
            RuntimeEvent::Delta(AiStreamDelta::StreamError { error }) => {
                assert_eq!(error.message, "rejected *** for codex Bearer");
            }
            other => panic!("unexpected event: {other:?}"),
        }
        Ok(())
    }

    #[test]
    fn private_and_provider_state_secrets_protect_tokens_without_polluting_common_words() {
        use serde_json::json;

        let secrets = ProtectedSecrets::default();
        let private_json = serde_json::to_vec(&json!({
            "version": 1,
            "code_verifier": "pkce_verifier_secret_value_12345",
            "redirect_uri": "http://127.0.0.1/callback",
            "region": "us-east-1",
            "dpop_key": {
                "kty": "EC",
                "crv": "P-256",
                "x": "AAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA",
                "y": "BBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBB",
                "d": "CCCCCCCCCCCCCCCCCCCCCCCCCCCCCCCCCCCCCCCCCCC"
            },
            "tokens": {
                "vertex:default": {
                    "value": "ya29.a0AfH6SM_cached_cloud_bearer_token_98765",
                    "expires_at_unix": 999999
                },
                "sap:default": {
                    "value": "tk-7Q3",
                    "expires_at_unix": 999999
                }
            },
            "gitlab": {
                "config_fingerprint": "fp-non-secret",
                "token": "glpat-direct-token-12345",
                "headers": [
                    ["Authorization", "Bearer glpat-header-token-67890"],
                    ["X-Instance", "prod"]
                ]
            }
        }))
        .unwrap();
        register_private_state_secrets(&secrets, &private_json);

        // 非 JSON 强秘密受保护，弱短词不污染
        register_private_state_secrets(&secrets, b"ok");
        register_private_state_secrets(&secrets, b"raw-opaque-private-secret-98765");

        // Provider 作用域状态：Devin jwt 受保护，Antigravity 路由状态不污染
        let devin_provider_state = serde_json::to_vec(&json!({
            "assignments": {
                "conv-1": {
                    "jwt": "eyJhbGciOiJIUzI1NiJ9.devin.secret",
                    "model_uid": "gpt-6"
                }
            }
        }))
        .unwrap();
        let antigravity_route_state = serde_json::to_vec(&json!({
            "ccpa_endpoint": "prod",
            "user_tier": "limit",
            "key": "default",
            "metadata": {"value": "prod", "expires_at_unix": 999999}
        }))
        .unwrap();
        register_provider_state_secrets(&secrets, &devin_provider_state);
        register_provider_state_secrets(&secrets, &antigravity_route_state);

        let mut prose = "EC P-256 prod limit default ok fp-non-secret gpt-6 us-east-1".to_owned();
        secrets.text(&mut prose);
        assert_eq!(
            prose,
            "EC P-256 prod limit default ok fp-non-secret gpt-6 us-east-1"
        );

        let mut leaked = "v=pkce_verifier_secret_value_12345 d=CCCCCCCCCCCCCCCCCCCCCCCCCCCCCCCCCCCCCCCCCCC c=ya29.a0AfH6SM_cached_cloud_bearer_token_98765 s=tk-7Q3 g=glpat-direct-token-12345 h=glpat-header-token-67890 r=raw-opaque-private-secret-98765 j=eyJhbGciOiJIUzI1NiJ9.devin.secret".to_owned();
        secrets.text(&mut leaked);
        assert_eq!(leaked, "v=*** d=*** c=*** s=*** g=*** h=*** r=*** j=***");
    }
}
