use std::collections::{BTreeMap, BTreeSet};

use serde_json::Value;
use sha2::{Digest, Sha256};
use stravia_vendor_sdk::{ModelMetadata, Operation, ProviderSnapshot};

use crate::db::models::{OAuthCredential, Provider};
use crate::plugin::manager::AdmittedPlugin;
use crate::plugin::permissions::{NetworkPolicy, resolve_permissions};
use crate::plugin::trajectory::TRAJECTORY_RESERVED_METADATA_KEYS;
use crate::provider_models::ProviderModelRecord;

use super::VendorCallContext;

pub(super) struct ConnectionSnapshot {
    pub(super) provider: Provider,
    pub(super) oauth: Option<OAuthCredential>,
    pub(super) model: Option<ProviderModelRecord>,
}

pub(super) const CLIENT_INSTALLATION_ID: &str = "client_installation_id";

pub(super) fn client_installation_identity(
    installation_id: &str,
    saved_provider_id: Option<&str>,
) -> String {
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
pub(super) fn provider_snapshot(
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
    ]
    .into_iter()
    .chain(TRAJECTORY_RESERVED_METADATA_KEYS)
    {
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

pub(super) fn selected_channel<'a>(
    descriptor: &'a stravia_vendor_sdk::ProviderDescriptor,
    channel: &str,
) -> anyhow::Result<&'a stravia_vendor_sdk::ChannelDescriptor> {
    descriptor
        .channels
        .iter()
        .find(|candidate| candidate.id == channel)
        .ok_or_else(|| anyhow::anyhow!("vendor channel is not available in the acquired plugin"))
}

pub(super) fn pinned_protocol(
    channel: &stravia_vendor_sdk::ChannelDescriptor,
    saved_hint: &str,
) -> String {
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

pub(super) fn model_metadata(record: &ProviderModelRecord) -> anyhow::Result<ModelMetadata> {
    let value = serde_json::to_value(&record.metadata)?;
    let Value::Object(values) = value else {
        anyhow::bail!("stored Provider Model metadata is invalid");
    };
    let mut extensions: BTreeMap<String, Value> = values.into_iter().collect();
    // 运行期快照不参与管理展示或同步 diff；按上下文窗口归一化 limit.output，兜底全部新旧外部插件。
    if let Some(effective_output) = record.metadata.effective_output()
        && record.metadata.registered_output() != Some(effective_output)
        && let Some(limit) = extensions.get_mut("limit").and_then(Value::as_object_mut)
    {
        limit.insert("output".to_owned(), Value::from(effective_output));
    }
    let selector = extensions
        .get("selector")
        .and_then(Value::as_str)
        .map(str::to_owned);
    // Vendor SDK 仍使用 capabilities，仅在边界生成只读投影。
    let mut capabilities = record
        .metadata
        .features
        .iter()
        .cloned()
        .collect::<BTreeSet<_>>();
    capabilities.extend(
        record
            .metadata
            .effective_operations()
            .iter()
            .map(|op| op.vendor_capability().to_owned()),
    );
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

pub(super) fn is_public_client_header(name: &str) -> bool {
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

pub(super) fn filtered_client_headers(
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

pub(super) fn apply_host_metadata(metadata: &mut BTreeMap<String, Value>) {
    metadata.insert(
        "host_platform".into(),
        Value::String(std::env::consts::OS.into()),
    );
}
