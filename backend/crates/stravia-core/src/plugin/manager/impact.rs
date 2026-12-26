use std::collections::{BTreeMap, BTreeSet, HashMap};

use sha2::{Digest, Sha256};
use stravia_vendor_sdk::{ProviderDescriptor, VendorDescriptor};

use crate::Gateway;
use crate::db::models::Provider;
use crate::plugin::permissions::resolve_permissions;
use crate::plugin::store::has_plugin_model_metadata;
use crate::plugin::types::{PluginBindingImpact, PluginNetworkPermission, PluginProvider};

#[derive(serde::Serialize)]
pub(super) struct ProviderState {
    pub(super) provider: Provider,
    pub(super) oauth: Option<crate::db::models::OAuthCredential>,
    pub(super) models: Vec<crate::provider_models::ProviderModelRecord>,
    pub(super) private_state: Option<(String, Vec<u8>)>,
    pub(super) atomic_state: bool,
}

#[derive(serde::Deserialize)]
#[serde(deny_unknown_fields)]
struct RetiredChannel {
    plugin: &'static str,
    provider: &'static str,
    channel: &'static str,
}

pub(super) fn retired_channel_providers(
    previous: Option<&VendorDescriptor>,
    next: &VendorDescriptor,
    providers: &[Provider],
) -> Vec<PluginProvider> {
    static RETIRED: std::sync::LazyLock<Vec<RetiredChannel>> = std::sync::LazyLock::new(|| {
        serde_json::from_str(include_str!("../../../../../retired-vendor-channels.json"))
            .expect("invalid product channel retirement policy")
    });
    let mut blocked = Vec::new();
    for rule in RETIRED.iter().filter(|rule| rule.plugin == next.vendor_id) {
        let registered = |descriptor: &VendorDescriptor| {
            descriptor.provider(rule.provider).is_some_and(|profile| {
                profile
                    .channels
                    .iter()
                    .any(|channel| channel.id == rule.channel)
            })
        };
        // 卸载只移除组件，重装时仍需处理原通道的已保存连接。
        if previous.is_none_or(registered) && !registered(next) {
            blocked.extend(
                providers
                    .iter()
                    .filter(|provider| {
                        provider.vendor.as_deref() == Some(rule.provider)
                            && provider.channel.as_deref() == Some(rule.channel)
                    })
                    .map(provider_view),
            );
        }
    }
    blocked
}

pub(super) fn provider_view(provider: &Provider) -> PluginProvider {
    PluginProvider {
        id: provider.id.clone(),
        name: provider.name.clone(),
    }
}

pub(super) async fn vendor_providers(
    gw: &Gateway,
    scope_ids: &BTreeSet<String>,
) -> anyhow::Result<Vec<Provider>> {
    let mut providers: Vec<_> = gw
        .storage
        .providers()
        .list()
        .await?
        .into_iter()
        .filter(|provider| {
            provider
                .vendor
                .as_ref()
                .is_some_and(|id| scope_ids.contains(id))
        })
        .collect();
    providers.sort_by(|left, right| left.id.cmp(&right.id));
    Ok(providers)
}

pub(super) async fn provider_states(
    gw: &Gateway,
    scope_ids: &BTreeSet<String>,
) -> anyhow::Result<Vec<ProviderState>> {
    let providers = vendor_providers(gw, scope_ids).await?;
    let mut states = Vec::with_capacity(providers.len());
    for provider in providers {
        let oauth = gw.storage.oauth_credentials().get(&provider.id).await?;
        let mut models = gw
            .storage
            .provider_models()
            .list_for_provider(&provider.id)
            .await?;
        models.sort_by(|left, right| left.model_id.cmp(&right.model_id));
        let private_state = gw
            .vendor_plugins
            .store
            .read_private_state(
                provider
                    .vendor
                    .as_deref()
                    .expect("scoped provider has a vendor"),
                &provider.id,
            )
            .await?;
        let atomic_state = gw
            .vendor_plugins
            .store
            .has_atomic_state(
                provider
                    .vendor
                    .as_deref()
                    .expect("scoped provider has a vendor"),
                &provider.id,
            )
            .await?;
        states.push(ProviderState {
            provider,
            oauth,
            models,
            private_state,
            atomic_state,
        });
    }
    Ok(states)
}

pub(super) fn provider_fingerprint(
    states: &[ProviderState],
    include_data: bool,
) -> anyhow::Result<Vec<u8>> {
    let mut digest = Sha256::new();
    for state in states {
        digest.update(serde_json::to_vec(&(
            &state.provider,
            &state.provider.api_key,
            &state.provider.adapter_credentials,
        ))?);
        if include_data {
            // 确认授权的是数据类别，不是某次 token、发现结果或私有计数器的字节快照。
            // 新出现的数据仍须重新预览，已披露类别的正常写入不会使更新永远无法完成。
            digest.update(serde_json::to_vec(&(
                state.oauth.is_some(),
                state
                    .models
                    .iter()
                    .any(|model| has_plugin_model_metadata(&model.metadata)),
                state.private_state.is_some() || state.atomic_state,
            ))?);
        }
    }
    Ok(digest.finalize().to_vec())
}

pub(super) fn permission_key(permission: &PluginNetworkPermission) -> (String, Option<String>) {
    (permission.origin.clone(), permission.provider_id.clone())
}

pub(super) fn declared_permissions(
    profiles: &BTreeMap<String, ProviderDescriptor>,
    providers: &[Provider],
) -> anyhow::Result<Vec<PluginNetworkPermission>> {
    let empty = BTreeMap::new();
    let mut permissions = Vec::new();
    let mut static_origins = BTreeSet::new();
    for profile in profiles.values() {
        permissions.extend(
            resolve_permissions(profile, None, None, None, &empty, &empty)?
                .into_iter()
                .filter(|grant| static_origins.insert(grant.origin.clone()))
                .map(|grant| PluginNetworkPermission {
                    origin: grant.origin.to_string(),
                    provider_id: None,
                    configuration_field: grant.configuration_field,
                    added: false,
                }),
        );
    }
    for provider in providers {
        let Some(descriptor) = provider.vendor.as_ref().and_then(|id| profiles.get(id)) else {
            continue;
        };
        let options: BTreeMap<String, serde_json::Value> =
            serde_json::from_str(&provider.vendor_options)?;
        let mut credentials: BTreeMap<String, serde_json::Value> =
            serde_json::from_str(&provider.adapter_credentials)?;
        if provider.auth_mode != "oauth" && !provider.api_key.trim().is_empty() {
            credentials
                .entry("apiKey".into())
                .or_insert_with(|| serde_json::Value::String(provider.api_key.trim().to_owned()));
        }
        permissions.extend(
            resolve_permissions(
                descriptor,
                Some(&provider.base_url),
                provider.models_source.as_deref(),
                provider.static_models.as_deref(),
                &options,
                &credentials,
            )?
            .into_iter()
            .filter(|grant| grant.connection_scoped)
            .map(|grant| PluginNetworkPermission {
                origin: grant.origin.to_string(),
                provider_id: Some(provider.id.clone()),
                configuration_field: grant.configuration_field,
                added: false,
            }),
        );
    }
    Ok(permissions)
}

pub(super) async fn binding_impacts(
    gw: &Gateway,
    profiles: &BTreeMap<String, ProviderDescriptor>,
    previous: Option<&BTreeMap<String, ProviderDescriptor>>,
    providers: &[Provider],
    available: bool,
) -> anyhow::Result<Vec<PluginBindingImpact>> {
    use stravia_vendor_sdk::Capability;

    if providers.is_empty() {
        return Ok(Vec::new());
    }
    let mut bound_capabilities: HashMap<String, BTreeSet<Capability>> = HashMap::new();
    if let Some(raw) = gw
        .storage
        .settings()
        .get(stravia_web_search::WEB_SEARCH_CONFIG_KEY)
        .await?
    {
        let config: stravia_web_search::WebSearchConfig = serde_json::from_str(&raw)?;
        if let Some(stravia_web_search::WebSearchBackendDraft::External { route_id: Some(id) }) =
            config.backend
        {
            bound_capabilities
                .entry(id)
                .or_default()
                .insert(Capability::Search);
        }
    }
    let providers: HashMap<_, _> = providers
        .iter()
        .map(|provider| (provider.id.as_str(), provider))
        .collect();
    let mut impacts = Vec::new();
    for route in gw.storage.routes().list().await? {
        for target in route.targets {
            let Some((provider_id, model_id)) = target.destination.as_provider() else {
                continue;
            };
            let Some(provider) = providers.get(provider_id.as_str()) else {
                continue;
            };
            let descriptor = provider.vendor.as_ref().and_then(|id| profiles.get(id));
            let previous_descriptor = provider
                .vendor
                .as_ref()
                .and_then(|id| previous.unwrap_or(profiles).get(id));
            let channel = descriptor.and_then(|descriptor| {
                descriptor
                    .channels
                    .iter()
                    .find(|channel| Some(channel.id.as_str()) == provider.channel.as_deref())
            });
            let previous_channel = previous_descriptor.and_then(|descriptor| {
                descriptor
                    .channels
                    .iter()
                    .find(|channel| Some(channel.id.as_str()) == provider.channel.as_deref())
            });
            let mut required = bound_capabilities
                .get(route.model_id.as_str())
                .cloned()
                .unwrap_or_default();
            if route.purpose == Some(crate::db::models::RoutePurpose::ImageGeneration) {
                required.insert(Capability::MediaImage);
            }
            if required.is_empty()
                || previous_channel
                    .is_some_and(|channel| channel.capabilities.contains(&Capability::Infer))
            {
                required.insert(Capability::Infer);
            }
            for capability in required {
                let supported = available
                    && channel.is_some_and(|channel| {
                        channel.capabilities.contains(&capability)
                            && match capability {
                                Capability::Search | Capability::MediaImage => {
                                    let model = model_id.as_str().trim();
                                    !model.is_empty() && model != "*"
                                }
                                _ => true,
                            }
                    });
                if !supported {
                    impacts.push(PluginBindingImpact {
                        route_id: route.model_id.clone().into(),
                        provider_id: provider.id.clone(),
                        upstream_model: model_id.clone().into(),
                        capability: capability.as_str().to_owned(),
                    });
                }
            }
        }
    }
    Ok(impacts)
}
