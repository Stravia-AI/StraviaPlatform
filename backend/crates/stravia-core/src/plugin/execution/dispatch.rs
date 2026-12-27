use std::collections::BTreeMap;
use std::sync::{
    Arc,
    atomic::{AtomicBool, Ordering},
};

use serde_json::Value;
use stravia_runtime_contract::protocol::ir::AiErrorKind;
use stravia_runtime_contract::{CancellationToken, Deadline};
use stravia_vendor_runtime::{OperationScope, RuntimeError};
use stravia_vendor_sdk::{ErrorKind, Operation, ProviderSnapshot};

use crate::Gateway;
use crate::interaction_observation::ProtectedSecrets;
use crate::plugin::atomic_lease::AtomicLeaseGuard;
use crate::plugin::lifecycle::VendorOperation;
use crate::plugin::manager::AdmittedPlugin;
use crate::plugin::network::{VendorNetwork, VendorNetworkConfig};
use crate::plugin::permissions::NetworkPolicy;
use crate::plugin::store::{EffectiveProvider, PluginStore};
use crate::plugin::trajectory::{
    ExecutionTrajectory, TRAJECTORY_RESERVED_METADATA_KEYS, TrajectoryInputs,
};

#[cfg(test)]
use crate::plugin::trajectory::effective_provider_changed;

use super::host_services::{
    PrefixDiagnosticsEmitter, ScopedHostServices, StateScope, plugin_storage_failure,
};
use super::secrets::register_snapshot_secrets;
use super::snapshot::{
    CLIENT_INSTALLATION_ID, apply_host_metadata, filtered_client_headers, pinned_protocol,
    selected_channel,
};
use super::{
    ModelTurnRegistration, PreparedVendorExecution, ProbeRetry, VendorCallContext, VendorExecution,
    VendorFailureCredentialVersion, VendorRequest, VendorSessionScope,
};

impl PreparedVendorExecution {
    /// ADR-0111 优先于 ADR-0073。Continue 表示已在原租约内恢复，调用方必须重装快照再发送；
    /// Break 携带条件写后的凭据代际，供连接检查确认。刷新本身失败不是旧凭据失效的证据。
    #[allow(clippy::too_many_arguments)]
    pub(crate) async fn govern_failure(
        &self,
        gateway: &Gateway,
        hold: Option<&stravia_vendor_sdk::AccountHoldSignal>,
        rejected: bool,
        recovered: &mut bool,
        allow_recovery: impl FnOnce() -> bool,
        parent: Option<&CancellationToken>,
        cancellation: CancellationToken,
        deadline: Deadline,
        observer: Option<&crate::interaction_observation::RunObserver>,
    ) -> anyhow::Result<std::ops::ControlFlow<VendorFailureCredentialVersion>> {
        let mut version = self.credential_version();
        if let Some(signal) = hold {
            gateway
                .record_provider_account_hold(
                    self.provider_id(),
                    self.account_hold_evidence(signal),
                )
                .await;
        } else if rejected {
            if !*recovered && allow_recovery() {
                let runtime = gateway.admin_runtime();
                let refresh = Box::pin(runtime.recover_provider_auth_with_lease(
                    gateway,
                    self.provider_id(),
                    self,
                    cancellation.clone(),
                    deadline.clone(),
                    observer,
                ));
                // 流式调用有独立的操作令牌。只中断刷新，不丢弃已经确认的账号/凭据证据。
                if let Some(parent) = parent {
                    tokio::select! {
                        biased;
                        _ = parent.cancelled() => {
                            cancellation.cancel();
                            return Err(RuntimeError::Cancelled.into());
                        }
                        () = deadline.wait() => {
                            cancellation.cancel();
                            return Err(RuntimeError::DeadlineExceeded.into());
                        }
                        result = refresh => result?,
                    }
                } else {
                    refresh.await?;
                }
                *recovered = true;
                return Ok(std::ops::ControlFlow::Continue(()));
            }
            if gateway
                .mark_provider_credential_invalid(self.provider_id(), version)
                .await
            {
                version.provider_revision += 1;
            }
        }
        Ok(std::ops::ControlFlow::Break(
            VendorFailureCredentialVersion(version),
        ))
    }

    pub(crate) async fn govern_runtime_failure(
        &self,
        gateway: &Gateway,
        error: &anyhow::Error,
        context: &VendorCallContext,
        recovered: &mut bool,
        reserve: impl FnOnce() -> bool,
    ) -> anyhow::Result<std::ops::ControlFlow<VendorFailureCredentialVersion>> {
        let hold = error
            .downcast_ref::<RuntimeError>()
            .and_then(RuntimeError::account_hold_signal);
        self.govern_failure(
            gateway,
            hold.as_ref(),
            is_credential_rejection(error),
            recovered,
            || self.oauth_connection_id().is_some() && reserve(),
            None,
            context.cancellation.clone(),
            context.deadline.clone(),
            context.observer.as_ref(),
        )
        .await
    }

    pub(crate) async fn reload_snapshot(
        &self,
        gateway: &Gateway,
        context: &VendorCallContext,
    ) -> anyhow::Result<Self> {
        gateway
            .prepare_vendor_execution_with_lease(
                self,
                self.provider_id(),
                self.provider.model.as_deref(),
                self.kind,
                context,
            )
            .await
    }
}

impl Gateway {
    pub async fn execute_prepared_vendor(
        &self,
        prepared: PreparedVendorExecution,
        request: VendorRequest,
        context: &VendorCallContext,
    ) -> anyhow::Result<VendorExecution> {
        self.execute_prepared_vendor_with_retry(
            prepared,
            request,
            context,
            &mut ProbeRetry::default(),
        )
        .await
    }

    /// 后台只读检查可显式提供一次瞬断预算。退避只包围单次发送，不重走 OAuth 恢复。
    pub async fn execute_prepared_vendor_with_retry(
        &self,
        prepared: PreparedVendorExecution,
        request: VendorRequest,
        context: &VendorCallContext,
        retry: &mut ProbeRetry,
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

        let mut recovered = false;
        let mut prepared = prepared;
        loop {
            let error = match retry
                .run(context, || {
                    self.execute_prepared_vendor_once(prepared.clone(), request.clone(), context)
                })
                .await
            {
                Ok(execution) => return Ok(execution),
                Err(error) => error,
            };
            match prepared
                .govern_runtime_failure(self, &error, context, &mut recovered, || true)
                .await?
            {
                std::ops::ControlFlow::Continue(()) => {
                    prepared = prepared.reload_snapshot(self, context).await?
                }
                std::ops::ControlFlow::Break(version) => {
                    return Err(
                        if prepared.kind == Operation::ConnectionCheck
                            && (recovered || is_credential_rejection(&error))
                        {
                            error.context(version)
                        } else {
                            error
                        },
                    );
                }
            }
        }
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
            if !TRAJECTORY_RESERVED_METADATA_KEYS.contains(&key.as_str())
                && !matches!(
                    key.as_str(),
                    "host_platform"
                        | "model_turn_id"
                        | "model_turn_index"
                        | "model_turn_mixed_providers"
                        | "atomic_lineage_branched"
                        | "atomic_admission_id"
                        | CLIENT_INSTALLATION_ID
                        | "egress_protocol"
                        | "egress_base_url"
                        | "models_source"
                        | "static_models"
                        | "catalog_models"
                        | "vendor_profile"
                )
            {
                prepared
                    .provider
                    .operation_metadata
                    .insert(key.clone(), value.clone());
            }
        }
        // 生命周期与执行轨迹只认宿主派生事实：Target 重试与 recovery 复用，不能由通用 metadata 伪造覆盖。
        for key in [
            "model_turn_id",
            "model_turn_index",
            "model_turn_mixed_providers",
            "atomic_lineage_branched",
            "atomic_admission_id",
        ]
        .into_iter()
        .chain(TRAJECTORY_RESERVED_METADATA_KEYS)
        {
            prepared.provider.operation_metadata.remove(key);
        }
        let mut trajectory_state: Option<(Option<EffectiveProvider>, u64)> = None;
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
                // 保持 defer_model_turn 延迟写语义不破坏 atomic_lease 批提交原子性，
                // 同时通过持久化游标 + 内存待提交队列只读投影生效连接与轨迹世代。
                let effective_state = resolve_fallback_effective_state(
                    &self.vendor_plugins.store,
                    lease,
                    registration,
                    &context.cancellation,
                    &context.deadline,
                )
                .await?;
                trajectory_state = Some(effective_state);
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
                prepared.provider.operation_metadata.insert(
                    "atomic_lineage_branched".into(),
                    Value::Bool(cursor.lineage_branched),
                );
                prepared.provider.operation_metadata.insert(
                    "atomic_admission_id".into(),
                    Value::String(registration.atomic_state.admission_id.clone()),
                );
                trajectory_state = Some((cursor.effective_provider, cursor.trajectory_epoch));
            }
        }
        let mut effective_websocket_affinity = context.websocket_affinity.clone();
        let mut observed_trajectory = (0u64, false);
        if matches!(prepared.kind, Operation::Infer | Operation::Compact) {
            let meta = &prepared.provider.operation_metadata;
            let conversation_id = meta
                .get("client_conversation_id")
                .and_then(Value::as_str)
                .filter(|v| !v.is_empty())
                .map(str::to_owned);
            let base_session_affinity = meta
                .get("session_affinity")
                .and_then(Value::as_str)
                .filter(|v| !v.is_empty())
                .map(str::to_owned);
            let base_transport_affinity = meta
                .get("transport_affinity")
                .and_then(Value::as_str)
                .filter(|v| !v.is_empty())
                .map(str::to_owned);
            let effective_base_transport = effective_websocket_affinity
                .as_deref()
                .filter(|v| !v.is_empty())
                .or(base_transport_affinity.as_deref())
                .map(str::to_owned);
            // 在按轨迹世代轮换 transport_affinity 之前剥离非分叉自指（forked_from == base_transport），
            // 防止 epoch >= 1 轮换 transport_affinity 后下游误判 source != current；真实分叉保持原样供插件识别。
            strip_self_referential_fork_affinity(
                &mut prepared.provider.operation_metadata,
                effective_base_transport.as_deref(),
            );
            let has_session_seed = conversation_id.is_some()
                || base_session_affinity.is_some()
                || base_transport_affinity.is_some()
                || effective_websocket_affinity.is_some();
            if trajectory_state.is_some() || has_session_seed {
                let (previous_effective_provider, persisted_epoch) =
                    trajectory_state.unwrap_or((None, 0));
                let principal = context
                    .model_turn_registration
                    .as_ref()
                    .map(|reg| reg.atomic_state.principal.as_str())
                    .or_else(|| {
                        context
                            .atomic_state
                            .as_ref()
                            .map(|state| state.principal.as_str())
                    });
                let trajectory = ExecutionTrajectory::derive(TrajectoryInputs {
                    principal,
                    vendor_id: &prepared.vendor_id,
                    provider_id: &prepared.provider_id,
                    oauth_connection_id: prepared.oauth_connection_id.as_deref(),
                    conversation_id: conversation_id.as_deref(),
                    base_session_affinity: base_session_affinity.as_deref(),
                    base_transport_affinity: base_transport_affinity.as_deref(),
                    base_websocket_affinity: effective_websocket_affinity.as_deref(),
                    previous_effective_provider: previous_effective_provider.as_ref(),
                    persisted_epoch,
                });
                trajectory.apply_to_metadata(&mut prepared.provider.operation_metadata);
                observed_trajectory = (trajectory.trajectory_epoch, trajectory.provider_changed);
                effective_websocket_affinity = trajectory.websocket_affinity;
            }
        } else if let Some(affinity) = &effective_websocket_affinity {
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
                effective_websocket_affinity,
                observed_trajectory,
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
            None,
            (0, false),
        )
        .await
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
        websocket_affinity: Option<String>,
        observed_trajectory: (u64, bool),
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
        let websocket_affinity = provider_id.as_ref().and(websocket_affinity);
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
        let probe = matches!(
            request.operation(),
            Operation::Discover | Operation::Allowance
        );
        let mut network = VendorNetwork::new(
            Arc::clone(&self.vendor_transport),
            VendorNetworkConfig {
                shapes: Arc::clone(&plugin.shapes),
                resolver: Arc::clone(&self.vendor_resolver),
            },
            proxy,
            origins,
            operation.clone(),
            context.cancellation.clone(),
            provider.protocol.clone(),
        );
        if probe {
            network.transient_probe_failure = Some(Arc::default());
        }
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
        let prefix_diagnostics = context.prefix_diagnostics.clone().and_then(|seed| {
            let sink: Arc<dyn crate::flight_recorder::OperationSink> =
                context.operation_sink.clone().or_else(|| {
                    context
                        .observer
                        .as_ref()
                        .map(|observer| Arc::new(observer.clone()) as Arc<_>)
                })?;
            Some(PrefixDiagnosticsEmitter::new(
                sink,
                context.model_turn_id.clone(),
                context.attempt_id.clone(),
                seed,
                observed_trajectory.0,
                observed_trajectory.1,
            ))
        });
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
            prefix_diagnostics,
        });
        let scope = OperationScope::new(
            services.clone(),
            context.cancellation.clone(),
            context.deadline.clone(),
            0,
        );
        let channel = provider.channel.clone();
        let protocol = provider.protocol.clone();
        #[cfg(test)]
        if let Some(observer) = &context.observed_operation_metadata {
            *observer.lock().expect("operation metadata observer lock") =
                Some(provider.operation_metadata.clone());
        }
        // Share canonical snapshots through the final host encoding, then
        // release this call's Arc before guest execution waits on transport.
        let mut request = request;
        if let VendorRequest::Infer(snapshot) | VendorRequest::Compact(snapshot) = &mut request
            && let std::borrow::Cow::Owned(projected) =
                stravia_vendor_runtime::project_guest_request(
                    plugin.component.descriptor(),
                    &provider,
                    snapshot,
                )
                .map_err(|_| RuntimeError::InvalidOutput)?
        {
            *snapshot = Arc::new(projected);
        }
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
            result = execution => match result {
                Ok(output) => {
                    if let Some(emitter) = &services.prefix_diagnostics {
                        emitter.emit_once();
                    }
                    output
                }
                Err(mut err) => {
                    // 发现和额度诊断会进入平台错误链；仅此处还持有本次调用的动态凭据集合。
                    if probe
                        && let RuntimeError::Plugin { diagnostic_message, .. } = &mut err {
                        let transient = services.network.transient_probe_failure.as_ref()
                            .is_some_and(|failure| failure.lock().as_ref() == Some(diagnostic_message));
                        services.secrets.text(diagnostic_message);
                        if transient {
                            let marker = super::TransientProbeFailure(err.to_string());
                            return Err(anyhow::Error::new(err).context(marker));
                        }
                    }
                    if let RuntimeError::Plugin { kind, .. } = &err
                        && let Some(emitter) = &services.prefix_diagnostics
                    {
                        emitter.disarm_if_continuation_retry_eligible(kind);
                    }
                    return Err(err.into());
                }
            },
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

/// ADR-0073：判定 vendor 执行错误是否为"上游确认拒绝当前凭据"的证据，
/// 与推理路径归一化为 upstream `provider_auth_error` 的规则一致：
pub(super) fn strip_self_referential_fork_affinity(
    metadata: &mut BTreeMap<String, Value>,
    base_transport_affinity: Option<&str>,
) {
    let should_remove = metadata
        .get("forked_from_thread_transport_affinity")
        .and_then(Value::as_str)
        .is_some_and(|fork_source| {
            fork_source.is_empty() || base_transport_affinity == Some(fork_source)
        });
    if should_remove {
        metadata.remove("forked_from_thread_transport_affinity");
    }
}

async fn resolve_fallback_effective_state(
    store: &PluginStore,
    lease: &AtomicLeaseGuard,
    registration: &ModelTurnRegistration,
    cancellation: &CancellationToken,
    deadline: &Deadline,
) -> Result<(Option<EffectiveProvider>, u64), RuntimeError> {
    let cursor = tokio::select! {
        biased;
        _ = cancellation.cancelled() => return Err(RuntimeError::Cancelled),
        () = deadline.wait() => return Err(RuntimeError::DeadlineExceeded),
        result = store.read_model_turn_cursor(&registration.atomic_state) => {
            result.map_err(|error| {
                // 与 flush_pending_model_turns / checkpoint 一致：底层存储或租约失活后
                // 立刻登记租约失败并取消关联 token，避免同租约后续尝试继续在失活租约上重试。
                lease.record_external_failure(&error);
                let failure = plugin_storage_failure(error);
                RuntimeError::from_guest(failure.kind, failure.message, failure.upstream_status)
            })?
        }
    };
    Ok(lease.project_effective_state(cursor.as_ref()))
}

#[cfg(test)]
#[allow(clippy::too_many_arguments)]
pub(super) async fn resolve_fallback_provider_changed(
    store: &PluginStore,
    lease: &AtomicLeaseGuard,
    registration: &ModelTurnRegistration,
    vendor_id: &str,
    provider_id: &str,
    oauth_connection_id: Option<&str>,
    cancellation: &CancellationToken,
    deadline: &Deadline,
) -> Result<bool, RuntimeError> {
    let (previous, _epoch) =
        resolve_fallback_effective_state(store, lease, registration, cancellation, deadline)
            .await?;
    Ok(effective_provider_changed(
        previous.as_ref(),
        vendor_id,
        provider_id,
        oauth_connection_id,
    ))
}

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
