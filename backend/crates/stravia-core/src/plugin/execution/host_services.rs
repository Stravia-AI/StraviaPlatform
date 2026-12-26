use std::sync::{
    Arc,
    atomic::{AtomicBool, Ordering},
};

use async_trait::async_trait;
use stravia_runtime_contract::CancellationToken;
#[cfg(test)]
use stravia_runtime_contract::Deadline;
use stravia_vendor_runtime::{
    HostFailure, HostHttpResponse, HostServices, HostWebSocket, LogLevel, RuntimeEvent,
    host::{HostStateCell, StateError, StateScope as AtomicStateScope},
};
use stravia_vendor_sdk::{ErrorKind, net};
use tokio::sync::{Mutex, mpsc};

use crate::interaction_observation::ProtectedSecrets;
use crate::plugin::lifecycle::{VendorOperation, VendorPublicationFence};
use crate::plugin::network::VendorNetwork;
use crate::plugin::store::{PluginStorageError, PluginStore};

use super::secrets::register_private_state_secrets;
use super::{
    AtomicConversationContext, ContinuationFallbackPolicy, PrefixDiagnosticsSeed, VendorEvent,
};

struct PrefixDiagnosticsDraft {
    seed: PrefixDiagnosticsSeed,
    trajectory_epoch: u64,
    provider_switched: bool,
    mid_conv_system_downgraded_count: Option<u32>,
}

/// 单次插件尝试的 `DecisionCheckpoint::PrefixDiagnostics` 幂等发射器。
///
/// 在宿主编码完成后采集 `mid_conv_system_downgraded_count`，并于首次网络出站
/// （`http_start` / `ws_connect`）或 `Drop` 兜底时最多发射 1 次，绝不阻塞主链。
pub(crate) struct PrefixDiagnosticsEmitter {
    sink: Arc<dyn crate::flight_recorder::OperationSink>,
    model_turn_id: Option<String>,
    attempt_id: Option<String>,
    continuation_fallback: ContinuationFallbackPolicy,
    draft: parking_lot::Mutex<Option<PrefixDiagnosticsDraft>>,
}

impl PrefixDiagnosticsEmitter {
    pub(crate) fn new(
        sink: Arc<dyn crate::flight_recorder::OperationSink>,
        model_turn_id: Option<String>,
        attempt_id: Option<String>,
        seed: PrefixDiagnosticsSeed,
        trajectory_epoch: u64,
        provider_switched: bool,
    ) -> Self {
        let continuation_fallback = seed.continuation_fallback;
        Self {
            sink,
            model_turn_id,
            attempt_id,
            continuation_fallback,
            draft: parking_lot::Mutex::new(Some(PrefixDiagnosticsDraft {
                seed,
                trajectory_epoch,
                provider_switched,
                mid_conv_system_downgraded_count: None,
            })),
        }
    }

    /// 显式取消本次诊断发射（例如续接尝试将复用同一 `attempt_id` 回退全量重放）。
    pub(crate) fn disarm(&self) {
        let _ = self.draft.lock().take();
    }

    /// 复用与 `model_turn::live` 相同的单一事实源规则：仅当该错误确会触发
    /// 同 `attempt_id` 续接回退时取消本次发射，终态失败绝不取消。
    pub(crate) fn disarm_if_continuation_retry_eligible(&self, kind: &ErrorKind) {
        if self.continuation_fallback.retry_eligible_for_kind(kind) {
            self.disarm();
        }
    }

    /// 传输成功建立后的通知：非可回退续接请求立即落盘，可回退续接请求等到确认生效后再发。
    pub(crate) fn on_transport_started(&self) {
        if !self.continuation_fallback.may_retry_same_attempt() {
            self.emit_once();
        }
    }

    /// 累加宿主编码或 `prune_request` 阶段上报的对话内指令降级条数。
    ///
    /// 先走 `prune_request` 再走 `encode_request` 的供应商（如 Watsonx/Bedrock/Cohere）
    /// 会在二次编码时返回 `0`，累加语义确保不会被后续 `0` 覆盖，同时保留未统计路径的 `None`。
    pub(crate) fn record_mid_conv_system_downgraded(&self, count: u32) {
        if let Some(draft) = self.draft.lock().as_mut() {
            draft.mid_conv_system_downgraded_count = Some(
                draft
                    .mid_conv_system_downgraded_count
                    .unwrap_or(0)
                    .saturating_add(count),
            );
        }
    }

    pub(crate) fn emit_once(&self) {
        let Some(draft) = self.draft.lock().take() else {
            return;
        };
        let PrefixDiagnosticsDraft {
            seed,
            trajectory_epoch,
            provider_switched,
            mid_conv_system_downgraded_count,
        } = draft;
        self.sink.record_checkpoint(
            self.model_turn_id.clone(),
            self.attempt_id.clone(),
            crate::flight_recorder::DecisionCheckpoint::PrefixDiagnostics {
                controls_hash_prefix: seed.controls_hash_prefix,
                total_items: seed.total_items,
                matched_prefix_units: seed.matched_prefix_units,
                total_units: seed.total_units,
                divergence_item_index: seed.divergence_item_index,
                affinity_source: seed.affinity_source,
                trajectory_epoch,
                provider_switched,
                protected_reasoning_stripped_count: seed.protected_reasoning_stripped_count,
                mid_conv_system_downgraded_count,
                configuration_updates_removed_count: seed.configuration_updates_removed_count,
                inline_boundary_preserved: seed.inline_boundary_preserved,
                continuation_trimmed_items: seed.continuation_trimmed_items,
            },
        );
    }
}

impl Drop for PrefixDiagnosticsEmitter {
    fn drop(&mut self) {
        self.emit_once();
    }
}

pub(super) enum StateScope {
    Provider {
        store: PluginStore,
        vendor_id: String,
        provider_id: String,
        data_epoch: i64,
        format_version: String,
    },
    Session(Arc<Mutex<Option<Vec<u8>>>>),
}

pub(super) struct ScopedHostServices {
    pub(super) network: VendorNetwork,
    pub(super) operation: Arc<VendorOperation>,
    pub(super) cancellation: CancellationToken,
    pub(super) events: Option<mpsc::Sender<VendorEvent>>,
    pub(super) publication: VendorPublicationFence,
    pub(super) state: StateScope,
    pub(super) atomic_state: Option<AtomicConversationContext>,
    pub(super) history_boundary_candidate:
        Option<crate::generation_chain::HistoryBoundaryCandidate>,
    pub(super) secrets: ProtectedSecrets,
    pub(super) event_delivery_failed: AtomicBool,
    pub(super) prefix_diagnostics: Option<PrefixDiagnosticsEmitter>,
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
        prefix_diagnostics: None,
    })
}

impl ScopedHostServices {
    pub(super) fn ensure_current(&self) -> Result<(), HostFailure> {
        if self.cancellation.is_cancelled() {
            return Err(cancelled_failure());
        }
        self.operation
            .ensure_current()
            .map_err(|_| cancelled_failure())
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
        let response = match self.network.http_start(request, options) {
            Ok(response) => response,
            Err(err) => {
                if let Some(emitter) = &self.prefix_diagnostics {
                    emitter.disarm_if_continuation_retry_eligible(&err.kind);
                }
                return Err(err);
            }
        };
        if let Some(emitter) = &self.prefix_diagnostics {
            emitter.on_transport_started();
        }
        Ok(response)
    }

    async fn ws_connect(
        &self,
        request: net::ConnectRequest,
        options: net::Options,
    ) -> Result<Arc<dyn HostWebSocket>, HostFailure> {
        self.ensure_current()?;
        let socket = match self.network.ws_connect(request, options).await {
            Ok(socket) => socket,
            Err(err) => {
                if let Some(emitter) = &self.prefix_diagnostics {
                    emitter.disarm_if_continuation_retry_eligible(&err.kind);
                }
                return Err(err);
            }
        };
        if let Some(emitter) = &self.prefix_diagnostics {
            emitter.on_transport_started();
        }
        Ok(socket)
    }

    fn record_mid_conv_system_downgraded(&self, count: u32) {
        if let Some(emitter) = &self.prefix_diagnostics {
            emitter.record_mid_conv_system_downgraded(count);
        }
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
        // 显式穷举全部 RuntimeEvent 变体，防止响应前事件（如 UpstreamStarted）绕过续接延迟守卫抢发诊断。
        match &mut event {
            RuntimeEvent::UpstreamStarted => {
                if let Some(emitter) = &self.prefix_diagnostics {
                    emitter.on_transport_started();
                }
            }
            RuntimeEvent::Delta(
                stravia_runtime_contract::protocol::ir::AiStreamDelta::StreamError { error },
            ) => {
                stravia_runtime_contract::redaction::strip_platform_redaction_marker(error);
                self.secrets.text(&mut error.message);
                error.message = crate::interaction_observation::redact_text(&error.message);
                if let Some(raw) = &mut error.raw {
                    self.secrets.value(raw);
                    crate::interaction_observation::redact_value(raw);
                }
            }
            RuntimeEvent::Delta(_) | RuntimeEvent::Completed | RuntimeEvent::Compacted => {
                if let Some(emitter) = &self.prefix_diagnostics {
                    emitter.emit_once();
                }
            }
            RuntimeEvent::Failed { kind, message, .. } => {
                if let Some(emitter) = &self.prefix_diagnostics {
                    emitter.disarm_if_continuation_retry_eligible(kind);
                }
                self.secrets.text(message);
                *message = crate::interaction_observation::redact_text(message);
            }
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

fn cancelled_failure() -> HostFailure {
    HostFailure::new(ErrorKind::Cancelled, "vendor operation was cancelled")
}

fn storage_failure() -> HostFailure {
    HostFailure::new(ErrorKind::Trapped, "vendor private state storage failed")
}

pub(super) fn plugin_storage_failure(error: PluginStorageError) -> HostFailure {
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
