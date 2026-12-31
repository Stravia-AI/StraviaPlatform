use super::*;
use rust_decimal::prelude::ToPrimitive;

mod capabilities;
mod check;
mod configuration;
mod interface;

pub use check::ProviderConnectionCheckInput;
pub(super) use check::probe_saved_connection;
use configuration::{
    NormalizedConfiguration, require_descriptor, resolved_permissions,
    validate_configuration_fields, validate_persisted_configuration_fields,
    validate_provider_base_url,
};
pub use configuration::{
    ProviderConfigurationPreview, ProviderConfigurationPreviewInput, ProviderNetworkPermission,
};
pub(crate) use interface::{
    ProviderConnection, ProviderReconnect, ProviderReconnectCallback, ProviderReconnectResult,
    ProviderReconnectStart, ProviderSave, UpdatePurpose,
};

// 与 OAuth 会话一样按网关实例隔离。只保存请求摘要和服务端生成的连接 ID，
// 不能使用客户端操作号派生设备身份。已删除连接的收据在过期前也不能重用。
type CopyKey = (String, uuid::Uuid);
type Ledger = std::sync::Arc<parking_lot::Mutex<CopyLedger>>;
type Claim = tokio::sync::OwnedMutexGuard<Option<stravia_core::plugin::VendorPublicationFence>>;

#[derive(Default)]
pub(crate) struct CopyLedger {
    entries: std::collections::HashMap<CopyKey, CopyReceipt>,
    #[cfg(test)]
    pub(crate) lose_ack: Option<(
        tokio::sync::oneshot::Sender<String>,
        tokio::sync::oneshot::Receiver<()>,
    )>,
}

#[derive(Clone, Copy, PartialEq)]
enum CopyPhase {
    Preparing,
    Unknown,
    Committed,
}

struct CopyReceipt {
    digest: [u8; 32],
    provider_id: String,
    phase: CopyPhase,
    expires: std::time::Instant,
}

impl CopyLedger {
    fn prune(&mut self) {
        let now = std::time::Instant::now();
        self.entries
            .retain(|_, entry| entry.phase == CopyPhase::Preparing || entry.expires > now);
    }
}

pub(super) struct CopyRequest {
    ledger: Ledger,
    key: CopyKey,
    id: String,
    targets: bool,
    _routes: tokio::sync::OwnedMutexGuard<()>,
}

impl CopyRequest {
    fn transition(&self, phase: CopyPhase) {
        if let Some(entry) = self.ledger.lock().entries.get_mut(&self.key) {
            entry.phase = phase;
            entry.expires = std::time::Instant::now() + std::time::Duration::from_secs(1800);
        }
    }
}

impl Drop for CopyRequest {
    fn drop(&mut self) {
        // 字段在 Drop 后才析构，下一位路由写者不可能看到已取消的预留。
        let mut ledger = self.ledger.lock();
        if ledger
            .entries
            .get(&self.key)
            .is_some_and(|entry| entry.phase == CopyPhase::Preparing)
        {
            ledger.entries.remove(&self.key);
        }
    }
}

pub(super) async fn remove_claimed_session(gw: &Gateway, id: &str, guard: Claim) {
    // 先移除可领取的会话，再交还 publication 锁，不能让迟到的 Poll 在两步之间发布。
    gw.auth_sessions.write().await.remove(id);
    drop(guard);
}

fn configured_secret_value(value: &Value) -> bool {
    match value {
        Value::Null => false,
        Value::String(value) => !value.trim().is_empty(),
        _ => true,
    }
}

#[derive(Debug, thiserror::Error)]
#[error("Provider saved, but allowance refresh failed.")]
pub struct ProviderAllowanceRefreshFailed;

/// ADR-0073：凭据健康字段（credential_status/credential_invalid_at/revision）
/// 不属于配置代际——并发 mark/clear 不应中断进行中的 OAuth 刷新或
/// 配置保存校验，这些写入本身就携带新凭据证据。
pub(crate) fn same_provider_generation(left: &Provider, right: &Provider) -> bool {
    left.id == right.id
        && left.name == right.name
        && left.vendor == right.vendor
        && left.protocol == right.protocol
        && left.base_url == right.base_url
        && left.preset_key == right.preset_key
        && left.channel == right.channel
        && left.models_source == right.models_source
        && left.static_models == right.static_models
        && left.api_key == right.api_key
        && left.adapter_credentials == right.adapter_credentials
        && left.vendor_options == right.vendor_options
        && left.auth_mode == right.auth_mode
        && left.proxy_mode == right.proxy_mode
        && left.last_test_success == right.last_test_success
        && left.last_test_at == right.last_test_at
        && left.is_enabled == right.is_enabled
        && left.created_at == right.created_at
        && left.updated_at == right.updated_at
}

fn legacy_credential_field<'a>(
    descriptor: &'a stravia_vendor_sdk::ProviderDescriptor,
    preferred: &str,
) -> anyhow::Result<&'a str> {
    if let Some(field) = descriptor
        .config_fields
        .iter()
        .find(|field| field.secret && field.key == preferred)
    {
        return Ok(&field.key);
    }
    let mut candidates = descriptor
        .config_fields
        .iter()
        .filter(|field| field.secret)
        .filter(|field| {
            matches!(
                &field.kind,
                stravia_vendor_sdk::ConfigFieldKind::String { .. }
            )
        });
    let candidate = candidates
        .next()
        .ok_or_else(|| anyhow::anyhow!("Vendor does not declare a string credential field"))?;
    anyhow::ensure!(
        candidates.next().is_none(),
        "Vendor declares multiple credential fields; submit named credential values"
    );
    Ok(&candidate.key)
}

pub(super) fn ensure_configuration_accepted(
    preview: &ProviderConfigurationPreview,
    saved_base_url: &str,
) -> anyhow::Result<()> {
    anyhow::ensure!(
        preview.issues.is_empty(),
        "vendor configuration validation failed: {}",
        serde_json::to_string(&preview.issues)?
    );
    anyhow::ensure!(
        preview.base_url == saved_base_url,
        "vendor proposed Base URL `{}`; preview and explicitly save that URL before continuing",
        preview.base_url
    );
    Ok(())
}

impl AdminService {
    // ── Providers ──

    pub async fn preview_provider_configuration(
        &self,
        input: ProviderConfigurationPreviewInput,
    ) -> anyhow::Result<ProviderConfigurationPreview> {
        self.gw
            .vendor_plugins
            .synchronize_vendor(&self.gw, &input.vendor_id)
            .await?;
        self.preview_provider_configuration_current(input).await
    }

    /// Previews against the admitted snapshot after the caller synchronized.
    /// Save/auth publication paths use this while holding their publication
    /// fence: awaiting the update lock there would deadlock an incompatible drain.
    pub(crate) async fn preview_provider_configuration_current(
        &self,
        input: ProviderConfigurationPreviewInput,
    ) -> anyhow::Result<ProviderConfigurationPreview> {
        self.preview_connection_credentials(input, None).await
    }

    // 绑定前验证将要保存的凭据，不能先覆盖 OAuth 行再验证或回滚。
    pub(super) async fn preview_connection_credentials(
        &self,
        input: ProviderConfigurationPreviewInput,
        replacement: Option<&stravia_core::auth::types::CredentialBundle>,
    ) -> anyhow::Result<ProviderConfigurationPreview> {
        let descriptor = require_descriptor(&self.gw.vendor_plugins, &input.vendor_id)?;
        anyhow::ensure!(
            input.provider_id.is_some()
                || !self.gw.vendor_plugins.is_retired_profile(&input.vendor_id),
            "Vendor `{}` is no longer available for new providers",
            input.vendor_id
        );
        let channel = descriptor
            .channels
            .iter()
            .find(|channel| channel.id == input.channel)
            .ok_or_else(|| {
                anyhow::anyhow!(
                    "Vendor `{}` does not declare channel `{}`",
                    descriptor.provider_id,
                    input.channel
                )
            })?;

        let mut credentials = input.credentials;
        let protocol = if let Some(provider_id) = input.provider_id.as_deref() {
            let provider = self.get_provider(provider_id).await?;
            anyhow::ensure!(
                provider.vendor.as_deref() == Some(descriptor.provider_id.as_str())
                    && provider.channel.as_deref() == Some(input.channel.as_str()),
                "provider identity does not match the configuration preview"
            );
            let saved_credentials = if let Some(bundle) = replacement {
                let mut values = std::collections::BTreeMap::new();
                merge_oauth_fields(
                    &mut values,
                    bundle.raw.clone(),
                    bundle.access_token.clone().unwrap_or_default(),
                    bundle.refresh_token.clone(),
                    bundle.resource_url.clone(),
                    serde_json::to_value(&bundle.scopes)?,
                );
                values
            } else {
                self.provider_configuration_credentials(&provider, &descriptor)
                    .await?
            };
            for field in descriptor.config_fields.iter().filter(|field| field.secret) {
                if credentials
                    .get(&field.key)
                    .is_none_or(|value| !configured_secret_value(value))
                {
                    credentials.remove(&field.key);
                    if let Some(value) = saved_credentials
                        .get(&field.key)
                        .filter(|value| configured_secret_value(value))
                    {
                        credentials.insert(field.key.clone(), value.clone());
                    }
                }
            }
            provider.protocol
        } else {
            channel.protocol.clone().unwrap_or_default()
        };
        let mut protocol = input
            .protocol
            .filter(|value| !value.trim().is_empty())
            .unwrap_or(protocol);
        if protocol.trim().len() != protocol.len() {
            protocol = protocol.trim().to_owned();
        }
        if !channel.protocols.is_empty() {
            anyhow::ensure!(
                channel
                    .protocols
                    .iter()
                    .any(|option| option.value == protocol),
                "Vendor `{}` channel `{}` does not support protocol `{protocol}`",
                descriptor.provider_id,
                channel.id
            );
        }
        let supports_config_validation = channel
            .capabilities
            .contains(&stravia_vendor_sdk::Capability::ConfigValidation);
        // An empty candidate asks the guest to derive a URL from declared fields. The
        // ConfigValidation session is still scoped from this empty snapshot, so the
        // guest's proposal cannot grant that same execution a new base origin.
        let mut base_url = if input.base_url.trim().is_empty() && supports_config_validation {
            String::new()
        } else {
            validate_provider_base_url(&input.base_url)?
        };
        let mut relaxed_descriptor;
        let validation_descriptor = if channel.auth.is_some() {
            relaxed_descriptor = descriptor.clone();
            for field in &mut relaxed_descriptor.config_fields {
                if field.secret {
                    field.required = false;
                }
            }
            &relaxed_descriptor
        } else {
            &descriptor
        };
        let NormalizedConfiguration {
            options,
            credentials,
            mut issues,
        } = validate_configuration_fields(
            validation_descriptor,
            &protocol,
            input.options,
            credentials,
        )?;

        if issues.is_empty() && supports_config_validation {
            let provider = stravia_vendor_sdk::ProviderSnapshot {
                provider_id: descriptor.provider_id.clone(),
                channel: input.channel,
                base_url: base_url.clone(),
                protocol,
                options: options.clone(),
                credentials: credentials.clone(),
                model: None,
                model_metadata: None,
                client_headers: Vec::new(),
                operation_metadata: std::collections::BTreeMap::new(),
            };
            let validation = self
                .validate_provider_configuration_snapshot(
                    provider,
                    stravia_vendor_sdk::ConfigValidationMode::Standard,
                    stravia_core::plugin::VendorCallContext::new(
                        stravia_runtime_contract::CancellationToken::new(),
                        stravia_runtime_contract::Deadline::fixed(
                            std::time::Instant::now() + std::time::Duration::from_secs(30),
                        ),
                    ),
                )
                .await?;
            if let Some(proposed) = validation.proposed_base_url {
                base_url = validate_provider_base_url(&proposed)?;
            }
            issues = validation.issues;
        }

        if issues.is_empty() {
            base_url = validate_provider_base_url(&base_url)?;
        }
        let network_permissions =
            resolved_permissions(&descriptor, &base_url, &options, &credentials)?;
        Ok(ProviderConfigurationPreview {
            base_url,
            issues,
            network_permissions,
        })
    }

    pub(crate) async fn validate_provider_configuration_snapshot(
        &self,
        provider: stravia_vendor_sdk::ProviderSnapshot,
        mode: stravia_vendor_sdk::ConfigValidationMode,
        context: stravia_core::plugin::VendorCallContext,
    ) -> anyhow::Result<stravia_vendor_sdk::ConfigValidationResponse> {
        let request = stravia_vendor_sdk::ConfigValidationRequest {
            options: provider.options.clone(),
            mode,
        };
        let vendor_id = provider.provider_id.clone();
        let scope = self
            .gw
            .create_vendor_session_scope(&vendor_id, None, provider)?;
        let execution = self
            .gw
            .execute_vendor_session(
                &scope,
                stravia_core::plugin::VendorRequest::ConfigValidation(request),
                context,
            )
            .await?;
        let _publication = execution.publication.write_fence().await?;
        let stravia_vendor_sdk::OperationOutput::ConfigValidation(validation) = execution.output
        else {
            anyhow::bail!("vendor returned the wrong configuration validation result")
        };
        Ok(validation)
    }

    async fn normalize_persisted_provider_options(
        &self,
        descriptor: &stravia_vendor_sdk::ProviderDescriptor,
        channel_id: &str,
        protocol: &str,
        base_url: &str,
        options: serde_json::Map<String, Value>,
        credentials: &std::collections::BTreeMap<String, Value>,
    ) -> anyhow::Result<serde_json::Map<String, Value>> {
        let supports_config_validation = descriptor
            .channels
            .iter()
            .find(|channel| channel.id == channel_id)
            .is_some_and(|channel| {
                channel
                    .capabilities
                    .contains(&stravia_vendor_sdk::Capability::ConfigValidation)
            });
        if !supports_config_validation {
            return Ok(options);
        }
        let provider = stravia_vendor_sdk::ProviderSnapshot {
            provider_id: descriptor.provider_id.clone(),
            channel: channel_id.to_owned(),
            base_url: base_url.to_owned(),
            protocol: protocol.to_owned(),
            options: options.clone().into_iter().collect(),
            credentials: credentials.clone(),
            model: None,
            model_metadata: None,
            client_headers: Vec::new(),
            operation_metadata: std::collections::BTreeMap::new(),
        };
        let validation = self
            .validate_provider_configuration_snapshot(
                provider,
                stravia_vendor_sdk::ConfigValidationMode::Standard,
                stravia_core::plugin::VendorCallContext::new(
                    stravia_runtime_contract::CancellationToken::new(),
                    stravia_runtime_contract::Deadline::fixed(
                        std::time::Instant::now() + std::time::Duration::from_secs(30),
                    ),
                ),
            )
            .await?;
        Ok(match validation.normalized_options {
            Some(normalized) => normalized.into_iter().collect(),
            None => options,
        })
    }

    /// Run plugin-owned idempotent `ConfigValidation(Standard)` option upgrades across
    /// all persisted providers whose installed vendor plugin supports `ConfigValidation`.
    pub async fn upgrade_installed_provider_configurations(&self) -> anyhow::Result<usize> {
        let providers = self.gw.storage.providers().list().await?;
        let candidates: Vec<_> = providers
            .into_iter()
            .filter_map(|provider| {
                let vendor_id = provider.vendor.clone()?;
                let descriptor = self.gw.vendor_plugins.descriptor(&vendor_id).ok()?;
                let channel_id = provider
                    .channel
                    .as_deref()
                    .or_else(|| descriptor.channels.first().map(|c| c.id.as_str()))?
                    .to_owned();
                let channel = descriptor
                    .channels
                    .iter()
                    .find(|candidate| candidate.id == channel_id)?;
                channel
                    .capabilities
                    .contains(&stravia_vendor_sdk::Capability::ConfigValidation)
                    .then_some((provider, descriptor, channel_id))
            })
            .collect();
        if candidates.is_empty() {
            return Ok(0);
        }

        let total = candidates.len() as u64;
        stravia_core::startup_progress::report(
            "provider_config_upgrade",
            "Upgrading provider configurations",
            0,
            Some(total),
        );

        let mut upgraded = 0usize;
        for (idx, (provider, descriptor, channel_id)) in candidates.into_iter().enumerate() {
            let current_options: serde_json::Map<String, Value> = match serde_json::from_str(
                &provider.vendor_options,
            ) {
                Ok(map) => map,
                Err(error) => {
                    tracing::warn!(
                        provider_id = %provider.id,
                        vendor = %descriptor.provider_id,
                        error = %error,
                        "skipping provider configuration upgrade due to invalid vendor_options JSON"
                    );
                    continue;
                }
            };
            let current_credentials: std::collections::BTreeMap<String, Value> =
                serde_json::from_str(&provider.adapter_credentials).unwrap_or_default();
            match self
                .normalize_persisted_provider_options(
                    &descriptor,
                    &channel_id,
                    &provider.protocol,
                    &provider.base_url,
                    current_options.clone(),
                    &current_credentials,
                )
                .await
            {
                Ok(normalized) if normalized != current_options => {
                    let patch = stravia_core::db::models::UpdateProvider {
                        vendor_options: Some(normalized),
                        preserve_credential_status: true,
                        ..Default::default()
                    };
                    if let Err(error) = self
                        .gw
                        .storage
                        .providers()
                        .update(&provider.id, patch)
                        .await
                    {
                        tracing::warn!(
                            provider_id = %provider.id,
                            vendor = %descriptor.provider_id,
                            error = %error,
                            "failed to persist upgraded provider configuration"
                        );
                    } else {
                        if let Err(error) = self
                            .gw
                            .vendor_plugins
                            .store
                            .recovered(&provider.id, "options")
                            .await
                        {
                            tracing::warn!(
                                provider_id = %provider.id,
                                vendor = %descriptor.provider_id,
                                error = %error,
                                "failed to mark upgraded provider options as recovered"
                            );
                        }
                        upgraded += 1;
                    }
                }
                Ok(_) => {}
                Err(error) => {
                    tracing::warn!(
                        provider_id = %provider.id,
                        vendor = %descriptor.provider_id,
                        error = %error,
                        "vendor plugin configuration upgrade check failed"
                    );
                }
            }
            stravia_core::startup_progress::report(
                "provider_config_upgrade",
                "Upgrading provider configurations",
                (idx + 1) as u64,
                Some(total),
            );
        }

        Ok(upgraded)
    }

    pub(crate) async fn provider_auth_candidate_snapshot(
        &self,
        candidate: &AuthSessionCandidate,
    ) -> anyhow::Result<(
        stravia_vendor_sdk::ProviderSnapshot,
        stravia_vendor_sdk::AuthDescriptor,
    )> {
        let descriptor = require_descriptor(&self.gw.vendor_plugins, &candidate.vendor_id)?;
        anyhow::ensure!(
            candidate.provider_id.is_some()
                || !self
                    .gw
                    .vendor_plugins
                    .is_retired_profile(&candidate.vendor_id),
            "Vendor `{}` is no longer available for new providers",
            candidate.vendor_id
        );
        let channel_id = candidate.channel.as_str();
        let mut credentials = candidate.credentials.clone();
        let channel = descriptor
            .channels
            .iter()
            .find(|candidate| candidate.id == channel_id)
            .ok_or_else(|| {
                anyhow::anyhow!(
                    "Vendor `{}` does not declare channel `{channel_id}`",
                    descriptor.provider_id
                )
            })?;
        anyhow::ensure!(
            channel
                .capabilities
                .contains(&stravia_vendor_sdk::Capability::AuthOauth),
            "Vendor channel does not support authentication"
        );
        let auth = channel
            .auth
            .clone()
            .ok_or_else(|| anyhow::anyhow!("Vendor channel does not declare authentication"))?;

        let existing_protocol = if let Some(provider_id) = candidate.provider_id.as_deref() {
            let provider = self.get_provider(provider_id).await?;
            anyhow::ensure!(
                provider.vendor.as_deref() == Some(descriptor.provider_id.as_str())
                    && provider.channel.as_deref() == Some(channel_id),
                "provider identity does not match the authentication candidate"
            );
            let saved_credentials = self
                .provider_configuration_credentials(&provider, &descriptor)
                .await?;
            for field in descriptor.config_fields.iter().filter(|field| field.secret) {
                if credentials
                    .get(&field.key)
                    .is_none_or(|value| !configured_secret_value(value))
                {
                    credentials.remove(&field.key);
                    if let Some(value) = saved_credentials
                        .get(&field.key)
                        .filter(|value| configured_secret_value(value))
                    {
                        credentials.insert(field.key.clone(), value.clone());
                    }
                }
            }
            Some(provider.protocol)
        } else {
            None
        };
        let protocol = candidate
            .protocol
            .as_deref()
            .map(str::trim)
            .filter(|value| !value.is_empty())
            .map(str::to_owned)
            .or(existing_protocol)
            .or_else(|| channel.protocol.clone())
            .unwrap_or_default();
        // 登录必须使用管理员明确提交的地址，不能把未展示的 Guest 建议变成认证授权。
        let base_url = validate_provider_base_url(&candidate.base_url)?;
        let mut auth_candidate_descriptor = descriptor.clone();
        for field in &mut auth_candidate_descriptor.config_fields {
            if field.secret {
                field.required = false;
            }
        }
        let NormalizedConfiguration {
            options,
            credentials,
            issues,
        } = validate_configuration_fields(
            &auth_candidate_descriptor,
            &protocol,
            candidate.options.clone(),
            credentials,
        )?;
        anyhow::ensure!(
            issues.is_empty(),
            "vendor configuration validation failed: {}",
            serde_json::to_string(&issues)?
        );
        Ok((
            stravia_vendor_sdk::ProviderSnapshot {
                provider_id: descriptor.provider_id.clone(),
                channel: channel_id.to_owned(),
                base_url,
                protocol,
                options,
                credentials,
                model: None,
                model_metadata: None,
                client_headers: Vec::new(),
                operation_metadata: std::collections::BTreeMap::new(),
            },
            auth,
        ))
    }

    pub async fn configured_provider_credential_fields(
        &self,
        provider: &Provider,
    ) -> anyhow::Result<Vec<String>> {
        let Some(descriptor) = provider
            .vendor
            .as_deref()
            .and_then(|vendor_id| self.gw.vendor_plugins.descriptor(vendor_id).ok())
        else {
            // An unavailable package/profile must not hide its saved connection. Do not
            // guess field semantics from another descriptor or expose unclassified keys;
            // restoring the owning profile makes the configured field names visible again.
            return Ok(Vec::new());
        };
        let oauth = self
            .gw
            .storage
            .oauth_credentials()
            .get(&provider.id)
            .await?;
        self.configured_provider_credential_fields_from_oauth(provider, &descriptor, oauth)
    }

    pub async fn configured_provider_credential_fields_batch(
        &self,
        providers: &[Provider],
    ) -> anyhow::Result<std::collections::HashMap<String, Vec<String>>> {
        let mut oauth_lookup_ids = Vec::new();
        let mut descriptors = Vec::with_capacity(providers.len());
        for provider in providers {
            let descriptor = provider
                .vendor
                .as_deref()
                .and_then(|vendor_id| self.gw.vendor_plugins.descriptor(vendor_id).ok());
            if descriptor.is_some() {
                oauth_lookup_ids.push(provider.id.clone());
            }
            descriptors.push(descriptor);
        }
        let mut oauth_by_provider = self
            .gw
            .storage
            .oauth_credentials()
            .list_for_providers(&oauth_lookup_ids)
            .await?;
        let mut out = std::collections::HashMap::with_capacity(providers.len());
        for (provider, descriptor) in providers.iter().zip(descriptors) {
            let fields = match descriptor {
                Some(descriptor) => {
                    let oauth = oauth_by_provider.remove(&provider.id);
                    self.configured_provider_credential_fields_from_oauth(
                        provider,
                        &descriptor,
                        oauth,
                    )?
                }
                None => Vec::new(),
            };
            out.insert(provider.id.clone(), fields);
        }
        Ok(out)
    }

    fn configured_provider_credential_fields_from_oauth(
        &self,
        provider: &Provider,
        descriptor: &stravia_vendor_sdk::ProviderDescriptor,
        oauth: Option<stravia_core::db::models::OAuthCredential>,
    ) -> anyhow::Result<Vec<String>> {
        let values = provider_configuration_credentials_with_oauth(provider, descriptor, oauth)?;
        let mut configured: Vec<_> = descriptor
            .config_fields
            .iter()
            .filter(|field| field.secret)
            .filter(|field| values.get(&field.key).is_some_and(configured_secret_value))
            .map(|field| field.key.clone())
            .collect();
        configured.sort();
        Ok(configured)
    }

    async fn provider_configuration_credentials(
        &self,
        provider: &Provider,
        descriptor: &stravia_vendor_sdk::ProviderDescriptor,
    ) -> anyhow::Result<std::collections::BTreeMap<String, Value>> {
        let oauth = self
            .gw
            .storage
            .oauth_credentials()
            .get(&provider.id)
            .await?;
        provider_configuration_credentials_with_oauth(provider, descriptor, oauth)
    }
}

fn provider_configuration_credentials_with_oauth(
    provider: &Provider,
    descriptor: &stravia_vendor_sdk::ProviderDescriptor,
    oauth: Option<stravia_core::db::models::OAuthCredential>,
) -> anyhow::Result<std::collections::BTreeMap<String, Value>> {
    let mut values: std::collections::BTreeMap<String, Value> =
        serde_json::from_str(&provider.adapter_credentials)?;
    if !provider.api_key.trim().is_empty()
        && let Ok(key) = legacy_credential_field(descriptor, "apiKey")
    {
        values
            .entry(key.to_owned())
            .or_insert_with(|| Value::String(provider.api_key.clone()));
    }
    if let Some(oauth) = oauth {
        merge_oauth_fields(
            &mut values,
            serde_json::from_str(&oauth.meta)?,
            oauth.access_token,
            oauth.refresh_token,
            oauth.resource_url,
            serde_json::from_str(&oauth.scopes).unwrap_or(Value::Array(Vec::new())),
        );
    }
    Ok(values)
}

fn merge_oauth_fields(
    values: &mut std::collections::BTreeMap<String, Value>,
    meta: Value,
    access_token: String,
    refresh_token: Option<String>,
    resource_url: Option<String>,
    scopes: Value,
) {
    if let Value::Object(meta) = meta {
        values.extend(meta);
    }
    values.insert("access_token".into(), Value::String(access_token));
    if let Some(value) = refresh_token {
        values.insert("refresh_token".into(), Value::String(value));
    }
    if let Some(value) = resource_url {
        values.insert("resource_url".into(), Value::String(value));
    }
    values.insert("scopes".into(), scopes);
}

impl AdminService {
    pub async fn list_providers(&self) -> anyhow::Result<Vec<Provider>> {
        ProviderConnection::new(self).list().await
    }

    pub async fn get_provider(&self, id: &str) -> anyhow::Result<Provider> {
        ProviderConnection::new(self).get(id).await
    }
    pub async fn provider_requires_oauth_session(
        &self,
        input: &CreateProvider,
    ) -> anyhow::Result<bool> {
        ProviderConnection::new(self)
            .requires_oauth_session(input)
            .await
    }

    pub async fn create_provider(&self, input: CreateProvider) -> anyhow::Result<Provider> {
        let save = match &input.source {
            ProviderSourceInput::Catalog { .. } => ProviderSave::Catalog {
                input,
                authorization_id: None,
            },
            ProviderSourceInput::Custom { .. } => ProviderSave::Custom(input),
        };
        ProviderConnection::new(self).save(save).await
    }

    pub(super) async fn create_provider_from_input(
        &self,
        input: CreateProvider,
    ) -> anyhow::Result<Provider> {
        let (provider, _) = self.save_new_connection(input, None, None).await?;
        self.trigger_provider_allowance_refresh_background(&provider.id)
            .await;
        Ok(provider)
    }

    pub async fn connect_provider_copy(
        &self,
        source: &str,
        request_id: uuid::Uuid,
        copy_targets: bool,
        input: CreateProvider,
        session_id: Option<&str>,
    ) -> anyhow::Result<(Provider, bool)> {
        use sha2::{Digest, Sha256};
        anyhow::ensure!(
            request_id.get_version_num() == 4,
            "a random copy request ID is required"
        );
        let key = (source.to_owned(), request_id);
        let digest: [u8; 32] =
            Sha256::digest(serde_json::to_vec(&(&input, session_id, copy_targets))?).into();
        let vendor = match &input.source {
            ProviderSourceInput::Catalog { provider_id, .. } => provider_id,
            ProviderSourceInput::Custom { vendor, .. } => vendor,
        };
        self.gw
            .vendor_plugins
            .synchronize_vendor(&self.gw, vendor)
            .await?;
        // 复制和删除均按 route_media_mutation → configuration_guard 获取锁。
        let guard = self.gw.route_media_mutation.clone().lock_owned().await;
        let ledger =
            crate::runtime::runtime_state_from_gateway(&self.gw, |state| state.copies.clone());
        let id = {
            let mut receipts = ledger.lock();
            receipts.prune();
            if let Some(entry) = receipts.entries.get(&key) {
                anyhow::ensure!(
                    entry.digest == digest,
                    AdminErrorKind::Conflict.plain("copy request ID conflict")
                );
                None
            } else {
                anyhow::ensure!(
                    receipts.entries.len() < 4096,
                    "too many pending provider copies"
                );
                let id = stravia_runtime_contract::identifier::ProviderId::new().into_string();
                receipts.entries.insert(
                    key.clone(),
                    CopyReceipt {
                        digest,
                        provider_id: id.clone(),
                        phase: CopyPhase::Preparing,
                        expires: std::time::Instant::now(),
                    },
                );
                Some(id)
            }
        };
        let Some(id) = id else {
            let provider = self.provider_copy_status(source, request_id).await?;
            let published = !copy_targets || self.publish_provider_bindings().await.is_ok();
            return Ok((provider, published));
        };
        let copy = Some(CopyRequest {
            key,
            id,
            targets: copy_targets,
            ledger,
            _routes: guard,
        });
        let (provider, published) = match session_id {
            Some(session) => {
                self.create_authorized_connection(session, input, copy)
                    .await?
            }
            None => self.save_new_connection(input, None, copy).await?,
        };
        self.trigger_provider_allowance_refresh_background(&provider.id)
            .await;
        Ok((provider, published))
    }

    pub async fn provider_copy_status(
        &self,
        source: &str,
        request_id: uuid::Uuid,
    ) -> anyhow::Result<Provider> {
        let key = (source.to_owned(), request_id);
        let ledger =
            crate::runtime::runtime_state_from_gateway(&self.gw, |state| state.copies.clone());
        let (id, phase) = {
            let mut receipts = ledger.lock();
            receipts.prune();
            let entry = receipts.entries.get(&key).with_context(|| {
                crate::AdminErrorKind::NotFound.plain("provider copy not found")
            })?;
            (entry.provider_id.clone(), entry.phase)
        };
        if phase == CopyPhase::Committed {
            return self
                .gw
                .storage
                .providers()
                .get(&id)
                .await
                .context(OperationCommitted)?
                .with_context(|| {
                    crate::AdminErrorKind::NotFound.plain("copied provider not found")
                });
        }
        if phase == CopyPhase::Unknown
            && let Some(provider) = self.gw.storage.providers().get(&id).await?
        {
            if let Some(entry) = ledger
                .lock()
                .entries
                .get_mut(&key)
                .filter(|entry| entry.provider_id == id)
            {
                entry.phase = CopyPhase::Committed;
            }
            return Ok(provider);
        }
        Err(std::io::Error::other("provider copy outcome pending").into())
    }

    pub async fn publish_provider_bindings(&self) -> anyhow::Result<()> {
        super::routes::RouteModule::new(&self.gw)
            .publish_bindings()
            .await
    }

    pub(super) async fn save_new_connection(
        &self,
        input: CreateProvider,
        auth: Option<(&AuthSession, &CredentialBundle, Claim)>,
        copy: Option<CopyRequest>,
    ) -> anyhow::Result<(Provider, bool)> {
        let (record, descriptor) = self.resolve_create_provider(input, auth.is_some()).await?;
        self.ensure_provider_name_unique(None, &record.name).await?;
        let vendor_id = descriptor.provider_id.as_str();
        let _configuration = self.gw.vendor_plugins.configuration_guard(vendor_id).await;
        let (loaded, operation, _) = self.gw.vendor_plugins.acquire(vendor_id)?;
        anyhow::ensure!(
            loaded.component.descriptor().provider(vendor_id) == Some(&descriptor),
            "vendor plugin changed while validating provider configuration"
        );
        let publication = auth
            .as_ref()
            .and_then(|(_, _, guard)| guard.as_ref().cloned());
        let _fence = if let Some(fence) = &publication {
            Some(fence.write_fence().await?)
        } else {
            None
        };
        let _permit = if publication.is_none() {
            Some(operation.write_permit().await?)
        } else {
            None
        };
        if auth.is_none() && copy.is_none() {
            let _write = stravia_core::rpm::CONFIG_WRITE.lock().await;
            let provider = self.gw.storage.providers().create(record).await?;
            self.gw
                .rpm_admission
                .apply_provider_limit(&provider.id, provider.rpm_limit);
            stravia_core::storage::bump_config_epoch(self.gw.storage.settings())
                .await
                .context(OperationCommitted)?;
            return Ok((provider, true));
        }
        let (source, id, targets) = match &copy {
            Some(copy) => (Some(copy.key.0.as_str()), copy.id.clone(), copy.targets),
            None => (
                None,
                stravia_runtime_contract::identifier::ProviderId::new().into_string(),
                false,
            ),
        };
        let provider = record.into_provider(id);
        if let Some(source) = source {
            self.ensure_copy_source(source, &provider).await?;
        }
        let mut claim = None;
        let credential = if let Some((session, bundle, guard)) = auth {
            claim = Some((session.id.clone(), guard));
            anyhow::ensure!(
                provider.auth_mode == "oauth"
                    && provider.vendor.as_deref() == Some(&session.driver_key)
                    && provider.channel.as_deref() == Some(&session.channel),
                "authentication session vendor or channel does not match the Provider"
            );
            // 与已保存连接的预览一致，只向配置校验传递声明过的凭据字段。
            let configured =
                provider_configuration_credentials_with_oauth(&provider, &descriptor, None)?;
            let mut credentials = std::collections::BTreeMap::new();
            for field in descriptor.config_fields.iter().filter(|field| field.secret) {
                let key = field.key.as_str();
                let value = match key {
                    "access_token" => bundle.access_token.clone().map(Value::String),
                    "refresh_token" => bundle.refresh_token.clone().map(Value::String),
                    "resource_url" => bundle.resource_url.clone().map(Value::String),
                    "scopes" => Some(serde_json::to_value(&bundle.scopes)?),
                    _ => None,
                }
                .or_else(|| bundle.raw.get(key).cloned())
                .or_else(|| configured.get(key).cloned());
                if let Some(value) = value.filter(configured_secret_value) {
                    credentials.insert(field.key.clone(), value);
                }
            }
            let preview = self
                .preview_provider_configuration_current(ProviderConfigurationPreviewInput {
                    provider_id: None,
                    vendor_id: session.driver_key.clone(),
                    channel: session.channel.clone(),
                    protocol: Some(provider.protocol.clone()),
                    base_url: provider.base_url.clone(),
                    options: serde_json::from_str(&provider.vendor_options)?,
                    credentials,
                })
                .await?;
            ensure_configuration_accepted(&preview, &provider.base_url)?;
            Some(super::auth_data::upsert_credential_from_bundle(
                &session.driver_key,
                &session.scheme,
                bundle,
            ))
        } else {
            None
        };
        operation.ensure_current()?;
        let mut changes = stravia_core::storage::traits::BindingChanges {
            publication,
            ..Default::default()
        };
        let routes = if let Some(source) = source.filter(|_| targets) {
            super::routes::RouteModule::new(&self.gw)
                .prepare_provider_copy(source, &provider, &mut changes)
                .await?
        } else {
            Vec::new()
        };
        changes.connection = Some((provider.clone(), credential));
        // 只有预检全部通过才脱离 HTTP 生命周期，连同路由、配置和授权围栏移交。
        let gw = self.gw.background_clone();
        let (sender, receiver) = tokio::sync::oneshot::channel();
        self.gw.lifecycle.spawn(async move {
            let _guards = (_configuration, _permit, _fence, operation);
            if let Some(request) = &copy {
                request.transition(CopyPhase::Unknown);
            }
            // 从此处起即使任务异常终止也不得再次领取；只有确认未提交才归还。
            let mut auth = claim.map(|(id, mut guard)| {
                let fence = guard.take();
                (id, guard, fence)
            });
            // put_batch 在同一事务发布配置代际；与 reload_config_epoch 串行至本地限额生效。
            let write = stravia_core::rpm::CONFIG_WRITE.lock().await;
            let result = gw.storage.routes().put_batch(routes, changes).await;
            #[cfg(test)]
            let result = if result.is_ok()
                && let Some((entered, release)) =
                    copy.as_ref().and_then(|c| c.ledger.lock().lose_ack.take())
            {
                entered.send(provider.id.clone()).expect("commit observer");
                release.await.expect("release commit");
                Err(
                    anyhow::Error::new(std::io::Error::other("lost acknowledgement"))
                        .context(stravia_core::storage::traits::BindingCommitUnknown),
                )
            } else {
                result
            };
            let result = match result {
                Ok(()) => Ok(provider),
                Err(error) if error.is::<stravia_core::storage::traits::BindingCommitUnknown>() => {
                    match gw.storage.providers().get(&provider.id).await {
                        Ok(Some(saved)) => Ok(saved),
                        Ok(None) => Err(error),
                        Err(read) => Err(read.context(error)),
                    }
                }
                Err(error) => {
                    if let Some((_, guard, fence)) = auth.as_mut() {
                        **guard = fence.take();
                    }
                    if let Some(request) = &copy {
                        request.transition(CopyPhase::Preparing);
                    }
                    Err(error)
                }
            };
            if let Ok(saved) = &result {
                gw.rpm_admission
                    .apply_provider_limit(&saved.id, saved.rpm_limit);
            }
            drop(write);
            if let Some((id, guard, Some(_))) = auth {
                remove_claimed_session(&gw, &id, guard).await;
            }
            if result.is_ok()
                && let Some(request) = &copy
            {
                request.transition(CopyPhase::Committed);
            }
            drop(_guards);
            // 发布属于托管任务，调用方断连也必须刷新本实例。失败只返回发布状态，不回滚连接。
            let result = match result {
                Ok(provider) => {
                    let published = !targets
                        || super::routes::RouteModule::new(&gw)
                            .publish_bindings()
                            .await
                            .is_ok();
                    Ok((provider, published))
                }
                Err(error) => Err(error),
            };
            drop(copy);
            if sender.send(result).is_err() {
                tracing::debug!("connection caller disconnected during commit");
            }
        });
        receiver
            .await
            .map_err(|_| std::io::Error::other("connection commit interrupted"))?
    }

    async fn resolve_create_provider(
        &self,
        input: CreateProvider,
        allow_oauth: bool,
    ) -> anyhow::Result<(CreateProviderRecord, stravia_vendor_sdk::ProviderDescriptor)> {
        let CreateProvider {
            rpm_limit,
            name,
            source,
            credential,
            vendor_options,
            proxy_mode,
        } = input;
        anyhow::ensure!(
            rpm_limit.is_none_or(|n| n > 0),
            "rpm_limit must be positive or null"
        );
        let proxy_selection = stravia_core::outbound_proxy::ProxySelection::parse(&proxy_mode)?;
        if let Some(proxy_id) = proxy_selection.proxy_id() {
            let proxies = stravia_core::outbound_proxy::OutboundProxySettings::load(
                self.gw.storage.settings(),
            )
            .await?;
            anyhow::ensure!(
                proxies.find(proxy_id).is_some(),
                "selected outbound proxy does not exist"
            );
        }
        let proxy_mode = proxy_selection.as_str().to_owned();
        match source {
            ProviderSourceInput::Catalog {
                provider_id,
                channel_id,
                fingerprint,
                base_url_override,
            } => {
                let descriptors = self.gw.vendor_plugins.descriptors();
                let (provider, channel) = self
                    .gw
                    .provider_catalog
                    .resolve_channel(&provider_id, &channel_id, &fingerprint, &descriptors)
                    .await?;
                let descriptor = descriptors
                    .into_iter()
                    .find(|descriptor| descriptor.provider_id == provider.id)
                    .ok_or_else(|| {
                        anyhow::anyhow!("Provider profile `{}` is not installed", provider.id)
                    })?;
                let models_source = self
                    .gw
                    .provider_catalog
                    .resolve_models_source(&descriptor, &channel.id, None)
                    .await
                    .map(str::to_owned);
                let name =
                    normalize_name(name.as_deref().unwrap_or(&provider.name), "provider name")?;
                let (credentials, auth_mode) = match (channel.auth_mode, credential) {
                    (
                        stravia_core::provider_catalog::CatalogAuthMode::OptionalApiKey,
                        ProviderCredentialInput::ApiKey { value },
                    ) => (
                        std::collections::BTreeMap::from([(
                            legacy_credential_field(&descriptor, "apiKey")?.to_owned(),
                            Value::String(value),
                        )]),
                        "apikey".to_string(),
                    ),
                    (
                        stravia_core::provider_catalog::CatalogAuthMode::OptionalApiKey,
                        ProviderCredentialInput::Fields { values },
                    ) => (values, "apikey".to_string()),
                    (
                        stravia_core::provider_catalog::CatalogAuthMode::OptionalApiKey,
                        ProviderCredentialInput::None,
                    ) => (std::collections::BTreeMap::new(), "apikey".to_string()),
                    (
                        stravia_core::provider_catalog::CatalogAuthMode::SetupToken,
                        ProviderCredentialInput::SetupToken { value },
                    ) => (
                        std::collections::BTreeMap::from([(
                            legacy_credential_field(&descriptor, "setup_token")?.to_owned(),
                            Value::String(value),
                        )]),
                        "apikey".to_string(),
                    ),
                    (
                        stravia_core::provider_catalog::CatalogAuthMode::OAuth,
                        ProviderCredentialInput::None,
                    ) if allow_oauth => (std::collections::BTreeMap::new(), "oauth".to_string()),
                    (
                        stravia_core::provider_catalog::CatalogAuthMode::OAuth,
                        ProviderCredentialInput::Fields { values },
                    ) if allow_oauth => (values, "oauth".to_string()),
                    (
                        stravia_core::provider_catalog::CatalogAuthMode::OAuth,
                        ProviderCredentialInput::None,
                    ) => {
                        return Err(AdminErrorKind::Invalid.error(
                            "AUTH_SESSION_REQUIRED",
                            "OAuth providers must be created from a completed OAuth session",
                            Value::Null,
                        ));
                    }
                    _ => anyhow::bail!(
                        "credential type is not allowed for catalog channel {provider_id}/{channel_id}"
                    ),
                };
                let selected_base_url = base_url_override
                    .as_deref()
                    .map(str::trim)
                    .filter(|value| !value.is_empty())
                    .unwrap_or(&channel.base_url);
                let vendor_options = self
                    .normalize_persisted_provider_options(
                        &descriptor,
                        &channel.id,
                        &channel.protocol,
                        selected_base_url,
                        vendor_options,
                        &credentials,
                    )
                    .await?;
                let (vendor_options, credentials) = validate_persisted_configuration_fields(
                    &descriptor,
                    &channel.protocol,
                    vendor_options,
                    credentials,
                    auth_mode == "oauth",
                )?;
                let adapter_credentials = serde_json::to_string(&credentials)?;
                let api_key = credentials
                    .get("apiKey")
                    .and_then(Value::as_str)
                    .unwrap_or_default()
                    .to_owned();
                let base_url = validate_provider_base_url(selected_base_url)?;
                if auth_mode != "oauth" {
                    let preview = self
                        .preview_provider_configuration_current(ProviderConfigurationPreviewInput {
                            provider_id: None,
                            vendor_id: provider.id.clone(),
                            channel: channel.id.clone(),
                            protocol: Some(channel.protocol.clone()),
                            base_url: base_url.clone(),
                            options: vendor_options.clone().into_iter().collect(),
                            credentials: credentials.clone(),
                        })
                        .await?;
                    ensure_configuration_accepted(&preview, &base_url)?;
                }
                Ok((
                    CreateProviderRecord {
                        name,
                        vendor: Some(provider.id),
                        protocol: channel.protocol,
                        base_url,
                        preset_key: provider.catalog_id,
                        channel: Some(channel.id),
                        models_source,
                        static_models: None,
                        api_key,
                        adapter_credentials,
                        vendor_options: serde_json::to_string(&vendor_options)?,
                        auth_mode,
                        rpm_limit,
                        proxy_mode,
                    },
                    descriptor,
                ))
            }
            ProviderSourceInput::Custom {
                vendor,
                channel,
                protocol,
                base_url,
                models_source,
                static_models,
            } => {
                let name = normalize_name(name.as_deref().unwrap_or_default(), "provider name")?;
                let vendor = vendor.trim().to_owned();
                anyhow::ensure!(!vendor.is_empty(), "provider vendor is required");
                let descriptor = require_descriptor(&self.gw.vendor_plugins, &vendor)?;
                anyhow::ensure!(
                    !self.gw.vendor_plugins.is_retired_profile(&vendor),
                    "Vendor `{vendor}` is no longer available for new providers"
                );
                let channel = descriptor
                    .channels
                    .iter()
                    .find(|candidate| candidate.id == channel.as_str())
                    .ok_or_else(|| {
                        anyhow::anyhow!("Vendor `{vendor}` does not declare channel `{channel}`")
                    })?;
                let models_source = self
                    .gw
                    .provider_catalog
                    .resolve_models_source(&descriptor, &channel.id, models_source.as_deref())
                    .await
                    .map(str::to_owned);
                let oauth_requested = channel.auth.is_some();
                let protocol = protocol
                    .as_deref()
                    .map(str::trim)
                    .filter(|value| !value.is_empty())
                    .map(str::to_owned)
                    .or_else(|| channel.protocol.clone())
                    .unwrap_or_default();
                if !channel.protocols.is_empty() {
                    anyhow::ensure!(
                        channel
                            .protocols
                            .iter()
                            .any(|option| option.value == protocol),
                        "Vendor `{vendor}` channel `{}` does not support protocol `{protocol}`",
                        channel.id
                    );
                }
                if oauth_requested && !allow_oauth {
                    return Err(AdminErrorKind::Invalid.error(
                        "AUTH_SESSION_REQUIRED",
                        "OAuth providers must be created from a completed authentication session",
                        Value::Null,
                    ));
                }
                let credentials = match credential {
                    ProviderCredentialInput::ApiKey { value } => {
                        std::collections::BTreeMap::from([(
                            legacy_credential_field(&descriptor, "apiKey")?.to_owned(),
                            Value::String(value),
                        )])
                    }
                    ProviderCredentialInput::Fields { values } => values,
                    ProviderCredentialInput::None => std::collections::BTreeMap::new(),
                    ProviderCredentialInput::SetupToken { value } => {
                        std::collections::BTreeMap::from([(
                            legacy_credential_field(&descriptor, "setup_token")?.to_owned(),
                            Value::String(value),
                        )])
                    }
                };
                let vendor_options = self
                    .normalize_persisted_provider_options(
                        &descriptor,
                        &channel.id,
                        &protocol,
                        &base_url,
                        vendor_options,
                        &credentials,
                    )
                    .await?;
                let (vendor_options, credentials) = validate_persisted_configuration_fields(
                    &descriptor,
                    &protocol,
                    vendor_options,
                    credentials,
                    oauth_requested,
                )?;
                let adapter_credentials = serde_json::to_string(&credentials)?;
                let api_key = credentials
                    .get("apiKey")
                    .and_then(Value::as_str)
                    .unwrap_or_default()
                    .to_owned();
                let base_url = validate_provider_base_url(&base_url)?;
                if !oauth_requested {
                    let preview = self
                        .preview_provider_configuration_current(ProviderConfigurationPreviewInput {
                            provider_id: None,
                            vendor_id: vendor.clone(),
                            channel: channel.id.clone(),
                            protocol: Some(protocol.clone()),
                            base_url: base_url.clone(),
                            options: vendor_options.clone().into_iter().collect(),
                            credentials: credentials.clone(),
                        })
                        .await?;
                    ensure_configuration_accepted(&preview, &base_url)?;
                }
                Ok((
                    CreateProviderRecord {
                        name,
                        vendor: Some(vendor),
                        protocol,
                        base_url,
                        preset_key: descriptor.catalog_id.clone(),
                        channel: Some(channel.id.clone()),
                        models_source,
                        static_models,
                        api_key,
                        adapter_credentials,
                        vendor_options: serde_json::to_string(&vendor_options)?,
                        rpm_limit,
                        auth_mode: if oauth_requested { "oauth" } else { "apikey" }.to_string(),
                        proxy_mode,
                    },
                    descriptor,
                ))
            }
        }
    }

    pub(super) async fn ensure_copy_source(
        &self,
        source_id: &str,
        destination: &Provider,
    ) -> anyhow::Result<()> {
        anyhow::ensure!(
            source_id != destination.id,
            "cannot copy targets to the same provider"
        );
        let source = self.get_provider(source_id).await?;

        anyhow::ensure!(
            source.vendor == destination.vendor
                && source.channel == destination.channel
                && source.protocol.trim() == destination.protocol.trim(),
            "provider profile, channel and protocol must match to copy targets"
        );
        Ok(())
    }

    pub async fn update_provider(
        &self,
        id: &str,
        input: UpdateProvider,
    ) -> anyhow::Result<Provider> {
        ProviderConnection::new(self)
            .save(ProviderSave::Update {
                provider_id: id.to_string(),
                input,
            })
            .await
    }

    pub(super) async fn update_provider_record(
        &self,
        id: &str,
        input: UpdateProvider,
        purpose: UpdatePurpose,
    ) -> anyhow::Result<Provider> {
        anyhow::ensure!(
            input.rpm_limit.flatten().is_none_or(|n| n > 0),
            "rpm_limit must be positive or null"
        );
        let current = self.get_provider(id).await?;
        let vendor = current
            .vendor
            .as_deref()
            .map(str::trim)
            .filter(|value| !value.is_empty())
            .ok_or_else(|| anyhow::anyhow!("provider does not have a stable vendor identity"))?
            .to_owned();
        let channel = current
            .channel
            .as_deref()
            .map(str::trim)
            .filter(|value| !value.is_empty())
            .ok_or_else(|| anyhow::anyhow!("provider does not have a vendor channel"))?
            .to_owned();
        let descriptor = require_descriptor(&self.gw.vendor_plugins, &vendor)?;
        let changes_identity = input
            .vendor
            .as_deref()
            .is_some_and(|value| value.trim() != vendor)
            || input
                .channel
                .as_deref()
                .is_some_and(|value| value.trim() != channel)
            || input
                .protocol
                .as_deref()
                .is_some_and(|value| value.trim() != current.protocol)
            || input
                .auth_mode
                .as_deref()
                .is_some_and(|value| value.trim() != current.auth_mode)
            || input
                .preset_key
                .as_deref()
                .is_some_and(|value| Some(value) != current.preset_key.as_deref());
        anyhow::ensure!(
            !changes_identity,
            "provider vendor, channel, protocol, and authentication cannot be changed after creation"
        );

        // ADR-0073：黑名单按 API 输入判定——下方写入总是全字段重写，
        // 不能把"回填现值"误判成凭据变更。
        // 组合保存的配置不是新凭据证据。只有 bind_oauth 的事务能恢复凭据并解除账号限制。
        let old_scope = crate::provider_allowance::sample_scope(&current);
        let before_binding = matches!(purpose, UpdatePurpose::BeforeOAuthBinding);
        let preserve_credential_status = before_binding || !input.resets_credential_status();
        let refresh_allowance =
            !preserve_credential_status || (!current.is_enabled && input.is_enabled == Some(true));
        let changes_options = input.vendor_options.is_some();
        let credential_updates = input.adapter_credentials.clone().unwrap_or_default();
        let changes_credentials = credential_updates.values().any(configured_secret_value)
            || input
                .api_key
                .as_ref()
                .is_some_and(|value| !value.trim().is_empty());
        let name = normalize_name(
            input.name.as_deref().unwrap_or(&current.name),
            "provider name",
        )?;
        self.ensure_provider_name_unique(Some(id), &name).await?;
        let mut credentials = serde_json::from_str::<std::collections::BTreeMap<String, Value>>(
            &current.adapter_credentials,
        )?;
        if !current.api_key.trim().is_empty()
            && let Ok(key) = legacy_credential_field(&descriptor, "apiKey")
        {
            credentials
                .entry(key.to_owned())
                .or_insert_with(|| Value::String(current.api_key.clone()));
        }
        for (key, value) in credential_updates {
            let declared_secret = descriptor
                .config_fields
                .iter()
                .any(|field| field.secret && field.key == key);
            if declared_secret && !configured_secret_value(&value) {
                continue;
            }
            credentials.insert(key, value);
        }
        if let Some(api_key) = input
            .api_key
            .as_ref()
            .filter(|value| !value.trim().is_empty())
        {
            credentials.insert("apiKey".into(), Value::String(api_key.clone()));
        }
        let auth_mode = input
            .auth_mode
            .clone()
            .unwrap_or_else(|| current.auth_mode.clone());
        let options = match input.vendor_options.clone() {
            Some(options) => options,
            None => serde_json::from_str(&current.vendor_options)?,
        };
        let raw_base_url = input.base_url.as_deref().unwrap_or(&current.base_url);
        let options = self
            .normalize_persisted_provider_options(
                &descriptor,
                &channel,
                &current.protocol,
                raw_base_url,
                options,
                &credentials,
            )
            .await?;
        let (options, credentials) = validate_persisted_configuration_fields(
            &descriptor,
            &current.protocol,
            options,
            credentials,
            auth_mode == "oauth",
        )?;
        let base_url = validate_provider_base_url(raw_base_url)?;
        let preview = self
            .preview_provider_configuration_current(ProviderConfigurationPreviewInput {
                provider_id: Some(id.to_owned()),
                vendor_id: vendor.clone(),
                channel: channel.clone(),
                protocol: Some(current.protocol.clone()),
                base_url: base_url.clone(),
                options: options.clone().into_iter().collect(),
                credentials: credentials.clone(),
            })
            .await?;
        ensure_configuration_accepted(&preview, &base_url)?;

        let _configuration = self.gw.vendor_plugins.configuration_guard(&vendor).await;
        let (loaded, operation, _) = self.gw.vendor_plugins.acquire(&vendor)?;
        anyhow::ensure!(
            loaded.component.descriptor().provider(&vendor) == Some(&descriptor),
            "vendor plugin changed while validating provider configuration"
        );
        let _permit = operation.write_permit().await?;
        let unchanged = self
            .gw
            .storage
            .providers()
            .get(id)
            .await?
            .is_some_and(|provider| same_provider_generation(&provider, &current));
        anyhow::ensure!(unchanged, "provider changed while validating configuration");
        _permit.ensure_current()?;

        let api_key = if auth_mode == "oauth" {
            String::new()
        } else {
            credentials
                .get("apiKey")
                .and_then(Value::as_str)
                .unwrap_or_default()
                .to_owned()
        };
        let write = stravia_core::rpm::CONFIG_WRITE.lock().await;
        let provider = self
            .gw
            .storage
            .providers()
            .update(
                id,
                UpdateProvider {
                    name: Some(name),
                    vendor: Some(vendor),
                    protocol: Some(current.protocol),
                    base_url: Some(base_url.clone()),
                    preset_key: current.preset_key,
                    channel: Some(channel),
                    models_source: input.models_source.or(current.models_source),
                    static_models: input.static_models.or(current.static_models),
                    api_key: Some(api_key),
                    adapter_credentials: Some(credentials),
                    vendor_options: Some(options),
                    auth_mode: Some(auth_mode),
                    rpm_limit: input.rpm_limit,
                    proxy_mode: Some({
                        let mode = input.proxy_mode.unwrap_or(current.proxy_mode);
                        let selection = stravia_core::outbound_proxy::ProxySelection::parse(&mode)?;
                        if let Some(proxy_id) = selection.proxy_id() {
                            let proxies =
                                stravia_core::outbound_proxy::OutboundProxySettings::load(
                                    self.gw.storage.settings(),
                                )
                                .await?;
                            anyhow::ensure!(
                                proxies.find(proxy_id).is_some(),
                                "selected outbound proxy does not exist"
                            );
                        }
                        selection.as_str().to_owned()
                    }),
                    is_enabled: Some(input.is_enabled.unwrap_or(current.is_enabled)),
                    preserve_credential_status,
                },
            )
            .await?;
        self.gw
            .rpm_admission
            .apply_provider_limit(id, provider.rpm_limit);
        drop(write);
        if !provider.is_enabled || old_scope != crate::provider_allowance::sample_scope(&provider) {
            self.provider_allowance_state().forget_recovery(id).await;
        }
        if changes_options {
            self.gw
                .vendor_plugins
                .store
                .recovered(id, "options")
                .await
                .context(OperationCommitted)?;
        }
        if changes_credentials && !before_binding {
            self.gw
                .vendor_plugins
                .store
                .recovered(id, "credentials")
                .await
                .context(OperationCommitted)?;
        }
        stravia_core::storage::bump_config_epoch(self.gw.storage.settings())
            .await
            .context(OperationCommitted)?;
        drop(_permit);
        drop(_configuration);
        // 配置与绑定之间不能唤醒停供调度器，否则到期读取会使用旧账号。
        if before_binding {
            return Ok(provider);
        }
        // 断连恢复时允许先保存选项，待重新授权再读取。
        let refresh = refresh_allowance
            && provider.is_enabled
            && (provider.auth_mode != "oauth"
                || self
                    .gw
                    .storage
                    .oauth_credentials()
                    .get(id)
                    .await
                    .context(OperationCommitted)?
                    .is_some());
        self.refresh_changed_allowance(id, refresh).await?;
        Ok(provider)
    }

    pub(super) async fn refresh_changed_allowance(
        &self,
        id: &str,
        refresh: bool,
    ) -> anyhow::Result<()> {
        let result = if refresh {
            self.refresh_provider_allowance(id)
                .await
                .and_then(|snapshot| {
                    anyhow::ensure!(
                        snapshot.is_none_or(|s| matches!(
                            s.status,
                            crate::provider_allowance::ProviderAllowanceStatus::Fresh
                        )),
                        "no fresh allowance evidence after provider change"
                    );
                    Ok(())
                })
        } else {
            Ok(())
        };
        self.provider_allowance_state().notify_changed();
        result
            .context(ProviderAllowanceRefreshFailed)
            .context(OperationCommitted)
    }

    /// 删除连接和关联目标，同时移除失去全部启用目标的路由。平台能力仍绑定这些路由时
    /// 返回 ResourceInUseError，不更改连接或路由。存储和缓存刷新错误向上传播。
    pub async fn delete_provider(&self, id: &str) -> anyhow::Result<()> {
        crate::provider_connection::ProviderConnection::new(self)
            .delete(id)
            .await
    }

    pub(super) async fn delete_provider_record(&self, id: &str) -> anyhow::Result<()> {
        let provider = self.get_provider(id).await?;
        // 从检查平台引用到发布新路由快照，与能力配置写入、目标绑定和路由删除互斥。
        let _routes_guard = self.gw.route_media_mutation.lock().await;
        let routes = super::routes::RouteModule::new(&self.gw);
        routes.ensure_provider_removal_allowed(id).await?;
        let vendor = provider
            .vendor
            .as_deref()
            .filter(|vendor| !vendor.is_empty());
        // 删除仅清理 Core 自有数据；旧连接的组件即使损坏或无法加载，也必须可清理。
        let _configuration = match vendor {
            Some(vendor) => Some(self.gw.vendor_plugins.configuration_guard(vendor).await),
            None => None,
        };
        let _permit = match vendor {
            Some(vendor) => Some(self.gw.vendor_plugins.write_permit(vendor).await?),
            None => None,
        };
        let unchanged = self
            .gw
            .storage
            .providers()
            .get(id)
            .await?
            .is_some_and(|current| same_provider_generation(&current, &provider));
        anyhow::ensure!(unchanged, "provider changed while preparing deletion");
        if let Some(permit) = &_permit {
            permit.ensure_current()?;
        }

        {
            let _write = stravia_core::rpm::CONFIG_WRITE.lock().await;
            self.gw.storage.providers().delete(id).await?;
            self.gw.rpm_admission.apply_provider_limit(id, None);
            let setting = self
                .gw
                .storage
                .settings()
                .get(stravia_core::rpm::SETTINGS_KEY)
                .await?;
            self.gw.rpm_admission.apply_capacity_config(
                stravia_core::rpm::RpmConfig::from_setting(setting.as_deref())?,
            );
        }
        self.gw.notify_allowance_suspension_changed(id, None);
        self.provider_allowance_state().forget_recovery(id).await;
        self.provider_allowance_state().notify_changed();
        routes.reload_cache().await.context(OperationCommitted)?;
        stravia_core::storage::bump_config_epoch(self.gw.storage.settings())
            .await
            .context(OperationCommitted)?;
        Ok(())
    }

    async fn ensure_provider_name_unique(
        &self,
        exclude_id: Option<&str>,
        name: &str,
    ) -> anyhow::Result<()> {
        if self
            .gw
            .storage
            .providers()
            .exists_by_name(name, exclude_id)
            .await?
        {
            return Err(AdminErrorKind::Conflict.error(
                "PROVIDER_NAME_CONFLICT",
                &format!("provider name already exists: {name}"),
                serde_json::json!({ "name": name }),
            ));
        }
        Ok(())
    }

    pub async fn test_provider(
        &self,
        id: &str,
        input: ProviderConnectionCheckInput,
    ) -> anyhow::Result<ProviderConnectionCheckResult> {
        crate::provider_connection::check::check_provider_connection(self, id, input).await
    }
}
