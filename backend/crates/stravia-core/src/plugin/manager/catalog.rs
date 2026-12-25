use std::collections::{BTreeMap, BTreeSet};

use stravia_vendor_sdk::{ProviderDescriptor, VendorKind};

use crate::Gateway;
use crate::plugin::types::{
    BundledPluginSummary, PluginSource, PluginSummary, ProviderMetadata, ProviderPluginSource,
};

use super::impact::{binding_impacts, vendor_providers};
use super::{
    VendorPlugins, descriptor_icon_svg, entry_is_fallback, recorded_descriptor, resolved_entry,
};

impl VendorPlugins {
    pub fn descriptor(&self, vendor_id: &str) -> anyhow::Result<ProviderDescriptor> {
        resolved_entry(&self.entries.read(), vendor_id)
            .and_then(|entry| entry.loaded.as_ref())
            .and_then(|plugin| plugin.component.descriptor().provider(vendor_id))
            .cloned()
            .ok_or_else(|| anyhow::anyhow!("vendor plugin is unavailable"))
    }

    /// Read the installed profile's per-model editing limit without cloning its descriptor.
    pub(crate) fn max_image_references(
        &self,
        vendor_id: &str,
        model_id: &str,
        selector: Option<&str>,
    ) -> anyhow::Result<usize> {
        resolved_entry(&self.entries.read(), vendor_id)
            .and_then(|entry| entry.loaded.as_ref())
            .and_then(|plugin| plugin.component.descriptor().provider(vendor_id))
            .map(|profile| profile.max_image_references_for(model_id, selector))
            .ok_or_else(|| anyhow::anyhow!("vendor plugin is unavailable"))
    }

    /// Read whether the installed profile supports transparent image backgrounds.
    pub(crate) fn supports_transparent_image_background(
        &self,
        vendor_id: &str,
    ) -> anyhow::Result<bool> {
        resolved_entry(&self.entries.read(), vendor_id)
            .and_then(|entry| entry.loaded.as_ref())
            .and_then(|plugin| plugin.component.descriptor().provider(vendor_id))
            .map(|profile| profile.supports_transparent_image_background)
            .ok_or_else(|| anyhow::anyhow!("vendor plugin is unavailable"))
    }

    /// Replace the base vendor's reported provider set with the profiles the
    /// guest derived from the latest catalog snapshot. The swap only changes
    /// the effective descriptor view — the compiled component, install record
    /// version, and dedicated-vendor takeover rules are untouched.
    ///
    /// A profile absent from `providers` is retired, not removed: it stays
    /// admitted for `acquire`/descriptor resolution so saved connections keep
    /// executing, while `descriptors()`/creation paths hide it. `seeded` carries
    /// the retired set restored from disk at bootstrap. Returns the retired
    /// profiles for the host to persist.
    pub(crate) fn apply_catalog_overlay(
        &self,
        providers: Vec<ProviderDescriptor>,
        seeded: Vec<ProviderDescriptor>,
    ) -> anyhow::Result<Vec<ProviderDescriptor>> {
        let mut entries = self.entries.write();
        let entry = entries
            .values_mut()
            .find(|entry| entry_is_fallback(entry))
            .ok_or_else(|| anyhow::anyhow!("fallback vendor plugin is not installed"))?;
        let loaded = entry
            .loaded
            .as_ref()
            .ok_or_else(|| anyhow::anyhow!("fallback vendor plugin is unavailable"))?;
        let fresh: BTreeSet<String> = providers
            .iter()
            .map(|profile| profile.provider_id.clone())
            .collect();
        let mut descriptor = loaded.component.descriptor().clone();
        // Every profile the effective set once carried but the fresh set drops
        // is retained as retired; a profile returning to the advertised set is
        // active again because it arrives through `providers`.
        let mut retired: BTreeMap<String, ProviderDescriptor> = descriptor
            .providers
            .iter()
            .filter(|profile| !fresh.contains(&profile.provider_id))
            .map(|profile| (profile.provider_id.clone(), profile.clone()))
            .collect();
        for profile in seeded {
            if !fresh.contains(&profile.provider_id) {
                retired
                    .entry(profile.provider_id.clone())
                    .or_insert(profile);
            }
        }
        entry.retired_profiles = retired.keys().cloned().collect();
        descriptor.providers = providers;
        descriptor.providers.extend(retired.values().cloned());
        entry.loaded =
            Some(loaded.with_component(loaded.component.with_descriptor(descriptor.clone())));
        entry.record.descriptor = serde_json::to_string(&descriptor)?;
        Ok(retired.into_values().collect())
    }

    /// Whether `vendor_id` resolves to a retired catalog profile — still
    /// admitted for existing connections but unavailable for new ones. A
    /// dedicated package installed for the same id takes over entirely and is
    /// never shadowed by the fallback retired set.
    pub fn is_retired_profile(&self, vendor_id: &str) -> bool {
        let entries = self.entries.read();
        if entries.contains_key(vendor_id) {
            return false;
        }
        entries
            .values()
            .find(|entry| entry_is_fallback(entry))
            .is_some_and(|entry| entry.retired_profiles.contains(vendor_id))
    }

    pub fn descriptors(&self) -> Vec<ProviderDescriptor> {
        let entries = self.entries.read();
        let mut descriptors = Vec::new();
        for entry in entries.values() {
            let Some(loaded) = &entry.loaded else {
                continue;
            };
            let is_fallback = entry_is_fallback(entry);
            descriptors.extend(
                loaded
                    .component
                    .descriptor()
                    .providers
                    .iter()
                    .filter(|profile| {
                        !is_fallback
                            || (!entries.contains_key(&profile.provider_id)
                                && !entry.retired_profiles.contains(&profile.provider_id))
                    })
                    .cloned(),
            );
        }
        descriptors.sort_by(|left, right| left.provider_id.cmp(&right.provider_id));
        descriptors
    }

    /// 元数据来源与选择器规则来自同一安装快照；完整视图保留旧连接的配置入口。
    pub fn provider_metadata(&self, selectable_only: bool) -> Vec<ProviderMetadata> {
        let entries = self.entries.read();
        let installed: BTreeSet<&str> = entries.keys().map(String::as_str).collect();
        let mut fallback = None;
        let mut retired = BTreeSet::new();
        let mut external = Vec::new();
        for (package_id, entry) in entries.iter() {
            let Some(loaded) = &entry.loaded else {
                continue;
            };
            let descriptor = loaded.component.descriptor();
            let package = ProfilePackage {
                source: ProviderPluginSource {
                    id: package_id.clone(),
                    name: descriptor.display_name.clone(),
                },
                profiles: descriptor.providers.clone(),
            };
            if descriptor.kind == VendorKind::Fallback {
                retired.clone_from(&entry.retired_profiles);
                fallback = Some(package);
            } else {
                external.push(package);
            }
        }
        if selectable_only {
            provider_metadata(fallback, external, &installed, &retired)
        } else {
            let mut cards = Vec::new();
            let fallback_id = fallback.as_ref().map(|package| package.source.id.clone());
            for package in fallback.into_iter().chain(external) {
                let is_fallback = fallback_id.as_deref() == Some(package.source.id.as_str());
                for profile in package.profiles {
                    if is_fallback
                        && (installed.contains(profile.provider_id.as_str())
                            || retired.contains(&profile.provider_id))
                    {
                        continue;
                    }
                    cards.push(ProviderMetadata {
                        descriptor: profile,
                        plugin: package.source.clone(),
                    });
                }
            }
            cards.sort_by(|left, right| {
                left.descriptor
                    .provider_id
                    .cmp(&right.descriptor.provider_id)
            });
            cards
        }
    }

    /// 目录授权仅需安装和随附包的目标 ID，不触发组件恢复或出站请求。
    pub async fn management_target_ids(&self) -> anyhow::Result<Vec<String>> {
        let mut ids = self.store.installed_ids().await?;
        ids.extend(self.bundled.plugins.keys().cloned());
        ids.sort_unstable();
        ids.dedup();
        Ok(ids)
    }

    pub async fn list(&self, gw: &Gateway) -> anyhow::Result<Vec<PluginSummary>> {
        let mut ids: Vec<_> = self.entries.read().keys().cloned().collect();
        ids.sort();
        let mut summaries = Vec::with_capacity(ids.len());
        for id in ids {
            summaries.push(self.summary(gw, &id).await?);
        }
        Ok(summaries)
    }

    /// 返回当前程序随附但尚未安装的插件摘要（如升级前已卸载），供界面展示恢复入口或待确认预览。
    pub async fn missing_bundled(&self) -> Vec<BundledPluginSummary> {
        let missing: Vec<_> = {
            let entries = self.entries.read();
            self.bundled
                .plugins
                .iter()
                .filter(|(vendor_id, _)| !entries.contains_key(*vendor_id))
                .map(|(vendor_id, bundle)| {
                    let descriptor = bundle.loaded.descriptor();
                    (
                        vendor_id.clone(),
                        descriptor.display_name.clone(),
                        descriptor.version.to_string(),
                        descriptor_icon_svg(descriptor),
                    )
                })
                .collect()
        };
        if missing.is_empty() {
            return Vec::new();
        }
        let pending = self.pending.lock().await;
        missing
            .into_iter()
            .map(|(vendor_id, name, version, icon_svg)| {
                let pending_update = pending
                    .values()
                    .find(|item| {
                        item.persistent
                            && item.preview.vendor_id == vendor_id
                            && item.preview.target_source == PluginSource::Builtin
                    })
                    .map(|item| item.preview.clone());
                BundledPluginSummary {
                    vendor_id,
                    name,
                    version,
                    pending_update,
                    icon_svg,
                }
            })
            .collect()
    }

    pub(super) async fn summary(
        &self,
        gw: &Gateway,
        vendor_id: &str,
    ) -> anyhow::Result<PluginSummary> {
        let (record, loaded) = {
            let entries = self.entries.read();
            let entry = entries
                .get(vendor_id)
                .ok_or_else(|| anyhow::anyhow!("vendor plugin is not installed"))?;
            (entry.record.clone(), entry.loaded.clone())
        };
        let descriptor = recorded_descriptor(&record);
        let is_fallback = descriptor
            .as_ref()
            .is_some_and(|manifest| manifest.kind == VendorKind::Fallback);
        let mut scope_ids = match &descriptor {
            Some(descriptor) => self.scope_ids(descriptor, None),
            None if is_fallback => BTreeSet::new(),
            None => BTreeSet::from([vendor_id.to_owned()]),
        };
        let providers = if is_fallback {
            let mut providers = gw.storage.providers().list().await?;
            let entries = self.entries.read();
            scope_ids.extend(
                providers
                    .iter()
                    .filter_map(|provider| provider.vendor.as_ref())
                    .filter(|id| !entries.contains_key(*id))
                    .cloned(),
            );
            providers.retain(|provider| {
                provider
                    .vendor
                    .as_ref()
                    .is_some_and(|id| scope_ids.contains(id))
            });
            providers.sort_by(|left, right| left.id.cmp(&right.id));
            providers
        } else {
            vendor_providers(gw, &scope_ids).await?
        };
        let profiles: BTreeMap<_, _> = descriptor
            .as_ref()
            .into_iter()
            .flat_map(|manifest| &manifest.providers)
            .filter(|profile| scope_ids.contains(&profile.provider_id))
            .map(|profile| (profile.provider_id.clone(), profile.clone()))
            .collect();
        let pending_update = self
            .pending
            .lock()
            .await
            .values()
            .find(|pending| {
                pending.persistent
                    && pending.preview.vendor_id == vendor_id
                    && pending.preview.target_source == PluginSource::Builtin
            })
            .map(|pending| pending.preview.clone());
        let builtin_version = self
            .bundled
            .plugins
            .get(vendor_id)
            .map(|bundle| bundle.loaded.descriptor().version.to_string());
        Ok(PluginSummary {
            vendor_id: vendor_id.to_owned(),
            name: descriptor.as_ref().map_or_else(
                || vendor_id.to_owned(),
                |descriptor| descriptor.display_name.clone(),
            ),
            origin: record
                .origin
                .as_deref()
                .map(serde_json::from_str)
                .transpose()?,
            digest: record.digest,
            installed_at: record.installed_at,
            version: record.version,
            source: match record.source.as_str() {
                "builtin" => PluginSource::Builtin,
                "local" => PluginSource::Local,
                "marketplace" => PluginSource::Marketplace,
                _ => anyhow::bail!("invalid recorded plugin source"),
            },
            status: if loaded.is_none() {
                "unavailable"
            } else if pending_update.is_some() {
                "pending_update"
            } else {
                "ready"
            }
            .to_owned(),
            error: loaded
                .is_none()
                .then(|| "Installed component cannot run on this host".to_owned()),
            builtin_version,
            capabilities: profiles
                .values()
                .flat_map(|profile| &profile.capabilities)
                .map(|capability| capability.as_str().to_owned())
                .collect::<BTreeSet<_>>()
                .into_iter()
                .collect(),
            affected_bindings: binding_impacts(gw, &profiles, None, &providers, loaded.is_some())
                .await?,
            pending_update,
            icon_svg: descriptor.as_ref().and_then(descriptor_icon_svg),
        })
    }
}

/// One loaded component's provider profiles with its manifest-derived source.
pub(super) struct ProfilePackage {
    pub(super) source: ProviderPluginSource,
    pub(super) profiles: Vec<ProviderDescriptor>,
}

/// Directory identity shared by cards that present the same upstream service:
/// `catalog_id` when declared, otherwise the profile's own `provider_id`.
fn directory_id(profile: &ProviderDescriptor) -> &str {
    profile
        .catalog_id
        .as_deref()
        .filter(|id| !id.is_empty())
        .unwrap_or(&profile.provider_id)
}

/// Picker cards over loaded components; never used for execution resolution.
///
/// - Every external profile is kept as its own card (tagged with its package),
///   even when several packages share a directory identity and channel.
/// - An external channel replaces the base channel with the same directory
///   identity and `channel.id`; only that base channel is removed, a base card
///   with no channel left disappears, and base channels without a matching
///   external one (for example API versus Codex/OAuth) stay.
/// - A replacing external card takes the matched base profile's `display_name`
///   so same-service cards read alike and are told apart by `plugin`. Cards
///   that match no base channel keep their own name.
/// - A base profile whose `provider_id` is an installed package id, or that the
///   catalog retired, is not offered (same as `descriptors`). Retired profiles
///   do not lend their name.
///
/// `installed` lists every installed package id, loadable or not.
pub(super) fn provider_metadata(
    base: Option<ProfilePackage>,
    external: Vec<ProfilePackage>,
    installed: &BTreeSet<&str>,
    retired: &BTreeSet<String>,
) -> Vec<ProviderMetadata> {
    let (base_source, base_profiles) = match base {
        Some(package) => (
            Some(package.source),
            package
                .profiles
                .into_iter()
                .filter(|profile| !retired.contains(&profile.provider_id))
                .collect::<Vec<_>>(),
        ),
        None => (None, Vec::new()),
    };

    let mut cards = Vec::new();
    let mut claimed: BTreeMap<String, BTreeSet<String>> = BTreeMap::new();
    for package in external {
        for mut profile in package.profiles {
            let identity = directory_id(&profile).to_owned();
            let canonical_name = base_profiles
                .iter()
                .find(|candidate| {
                    directory_id(candidate) == identity
                        && candidate.channels.iter().any(|base_channel| {
                            profile
                                .channels
                                .iter()
                                .any(|channel| channel.id == base_channel.id)
                        })
                })
                .map(|candidate| candidate.display_name.clone());
            if let Some(name) = canonical_name {
                profile.display_name = name;
            }
            claimed
                .entry(identity)
                .or_default()
                .extend(profile.channels.iter().map(|channel| channel.id.clone()));
            cards.push(ProviderMetadata {
                descriptor: profile,
                plugin: package.source.clone(),
            });
        }
    }

    if let Some(source) = base_source {
        for mut profile in base_profiles {
            if installed.contains(profile.provider_id.as_str()) {
                continue;
            }
            if let Some(taken) = claimed.get(directory_id(&profile)) {
                profile
                    .channels
                    .retain(|channel| !taken.contains(&channel.id));
                if profile.channels.is_empty() {
                    continue;
                }
            }
            cards.push(ProviderMetadata {
                descriptor: profile,
                plugin: source.clone(),
            });
        }
    }

    cards.sort_by(|left, right| {
        left.descriptor
            .provider_id
            .cmp(&right.descriptor.provider_id)
            .then_with(|| left.plugin.id.cmp(&right.plugin.id))
    });
    cards
}
