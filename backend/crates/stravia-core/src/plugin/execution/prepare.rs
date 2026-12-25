use std::sync::Arc;

use serde_json::Value;
use stravia_runtime_contract::protocol::ir::AiRequest;
use stravia_vendor_runtime::RuntimeError;
use stravia_vendor_sdk::{MODELS_SOURCE_CATALOG, Operation, ProviderSnapshot};
use tokio::sync::Mutex;

use crate::Gateway;
use crate::db::models::{OAuthCredential, Provider, ProviderCredentialVersion};
use crate::plugin::lifecycle::VendorOperation;
use crate::plugin::manager::AdmittedPlugin;
use crate::plugin::permissions::{NetworkPolicy, resolve_permissions};
use crate::plugin::store::PluginStore;
use crate::provider_models::ProviderModelRecord;

use super::secrets::register_snapshot_secrets;
use super::snapshot::{
    CLIENT_INSTALLATION_ID, client_installation_identity, pinned_protocol, provider_snapshot,
    selected_channel,
};
use super::{
    PreparedVendorExecution, ProviderDisabledError, VendorCallContext, VendorSessionScope,
};

pub(super) struct ConnectionSnapshot {
    pub(super) provider: Provider,
    pub(super) oauth: Option<OAuthCredential>,
    pub(super) model: Option<ProviderModelRecord>,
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

    pub(super) async fn read_connection_after_admission(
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
