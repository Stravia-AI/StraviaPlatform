use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::time::{Duration, Instant};

use bytes::Bytes;
use semver::Version;
use sha2::{Digest, Sha256};
use stravia_vendor_sdk::{VendorDescriptor, VendorKind};

use crate::Gateway;
use crate::plugin::artifacts::MAX_COMPONENT_BYTES;
use crate::plugin::builtin::record_admission;
use crate::plugin::store::{DataReset, InstalledPlugin, ProviderReset, has_plugin_model_metadata};
use crate::plugin::types::{
    ConfirmPluginUpdate, PluginDataDiscard, PluginInstallOrigin, PluginPreview, PluginSource,
    PluginSummary,
};

use super::impact::{
    binding_impacts, declared_permissions, permission_key, provider_fingerprint, provider_states,
    provider_view, retired_channel_providers,
};
use super::{
    AdmittedPlugin, Entry, PluginCancellationStarted, PluginCommitted, PluginRejected,
    VendorPlugins, descriptor_icon_svg, recorded_descriptor, resolved_entry,
};

const MAX_PREVIEWS: usize = 8;
const PREVIEW_LIFETIME: Duration = Duration::from_secs(15 * 60);

// 数据兼容性只依赖持久化身份和格式代际，不依赖某一版表单展示契约能否解码。
#[derive(serde::Deserialize)]
struct RecordedDataManifest {
    providers: Vec<RecordedDataProfile>,
}

#[derive(serde::Deserialize)]
struct RecordedDataProfile {
    provider_id: String,
    data_compat: stravia_vendor_sdk::DataCompatibility,
    config_fields: Vec<RecordedDataField>,
}

#[derive(serde::Deserialize)]
struct RecordedDataField {
    key: String,
    #[serde(default)]
    secret: bool,
}

pub(super) struct Pending {
    pub(super) preview: PluginPreview,
    record: InstalledPlugin,
    loaded: AdmittedPlugin,
    expected_revision: Option<i64>,
    provider_fingerprint: Vec<u8>,
    data_fingerprint: Vec<u8>,
    resolution_fingerprint: Vec<u8>,
    scope_ids: BTreeSet<String>,
    resets: Vec<ProviderReset>,
    data_incompatible: bool,
    pub(super) persistent: bool,
    created: Instant,
}

impl Pending {
    pub(super) fn ensure_channels_available(
        &self,
    ) -> Result<(), crate::plugin::marketplace::MarketError> {
        if self.preview.retired_channel_providers.is_empty() {
            return Ok(());
        }
        Err(crate::plugin::marketplace::MarketError::new(
            "retired_channel_in_use",
            "Delete the listed retired-channel connections first, then preview again. Deleting a connection removes its targets. If no enabled targets remain on an affected route, the route and its disabled targets are also deleted. If a platform feature uses that route, unbind it before deleting the connection.",
        ))
    }
}

impl VendorPlugins {
    fn resolution_fingerprint(&self, scope_ids: &BTreeSet<String>) -> anyhow::Result<Vec<u8>> {
        let entries = self.entries.read();
        let mut digest = Sha256::new();
        for id in scope_ids {
            digest.update(serde_json::to_vec(&(
                id,
                resolved_entry(&entries, id).map(|entry| {
                    (
                        &entry.record.vendor_id,
                        entry.record.revision,
                        entry.record.data_epoch,
                    )
                }),
            ))?);
        }
        Ok(digest.finalize().to_vec())
    }

    pub(super) fn scope_ids(
        &self,
        descriptor: &VendorDescriptor,
        previous: Option<&VendorDescriptor>,
    ) -> BTreeSet<String> {
        let entries = self.entries.read();
        descriptor
            .providers
            .iter()
            .chain(
                previous
                    .into_iter()
                    .flat_map(|manifest| &manifest.providers),
            )
            .map(|profile| &profile.provider_id)
            .filter(|id| {
                descriptor.kind != VendorKind::Fallback || !entries.contains_key(id.as_str())
            })
            .cloned()
            .collect()
    }

    pub async fn preview(
        &self,
        gw: &Gateway,
        bytes: Bytes,
        source: PluginSource,
        expected_vendor: Option<&str>,
    ) -> anyhow::Result<PluginPreview> {
        anyhow::ensure!(
            source != PluginSource::Marketplace,
            "marketplace installs require a verified origin"
        );
        self.preview_inner(gw, bytes, source, expected_vendor, None, None, None)
            .await
    }

    pub async fn preview_marketplace(
        &self,
        gw: &Gateway,
        bytes: Bytes,
        origin: PluginInstallOrigin,
        expected_vendor: &str,
        expected_version: &str,
        expected_canonical_format_version: u32,
    ) -> anyhow::Result<PluginPreview> {
        anyhow::ensure!(
            !self.is_fallback_package(expected_vendor),
            "fallback vendor plugins cannot be installed from the marketplace"
        );
        self.preview_inner(
            gw,
            bytes,
            PluginSource::Marketplace,
            Some(expected_vendor),
            Some(expected_version),
            Some(expected_canonical_format_version),
            Some(origin),
        )
        .await
    }

    #[allow(clippy::too_many_arguments)]
    async fn preview_inner(
        &self,
        gw: &Gateway,
        bytes: Bytes,
        source: PluginSource,
        expected_vendor: Option<&str>,
        expected_version: Option<&str>,
        expected_canonical_format_version: Option<u32>,
        origin: Option<PluginInstallOrigin>,
    ) -> anyhow::Result<PluginPreview> {
        let prepared = self
            .prepare(
                gw,
                bytes,
                source,
                expected_vendor,
                expected_version,
                expected_canonical_format_version,
                origin,
            )
            .await?;
        let preview = prepared.preview.clone();
        let mut pending = self.pending.lock().await;
        pending.retain(|_, pending| {
            pending.persistent || pending.created.elapsed() < PREVIEW_LIFETIME
        });
        anyhow::ensure!(
            source == PluginSource::Builtin
                || pending
                    .values()
                    .filter(|pending| !pending.persistent)
                    .count()
                    < MAX_PREVIEWS,
            "too many pending plugin updates; complete or let an existing preview expire"
        );
        pending.insert(preview.id.clone(), prepared);
        Ok(preview)
    }

    #[allow(clippy::too_many_arguments)]
    async fn prepare(
        &self,
        gw: &Gateway,
        bytes: Bytes,
        source: PluginSource,
        expected_vendor: Option<&str>,
        expected_version: Option<&str>,
        expected_canonical_format_version: Option<u32>,
        origin: Option<PluginInstallOrigin>,
    ) -> anyhow::Result<Pending> {
        anyhow::ensure!(
            !bytes.is_empty() && bytes.len() <= MAX_COMPONENT_BYTES,
            "plugin component must contain between 1 byte and 64 MiB"
        );
        let loaded = match (source, expected_vendor) {
            (PluginSource::Builtin, Some(vendor_id)) => self
                .bundled
                .plugins
                .get(vendor_id)
                .ok_or_else(|| anyhow::anyhow!("bundled vendor component is unavailable"))?
                .loaded
                .clone(),
            _ => self.runtime.load(&bytes).await?,
        };
        let loaded = match AdmittedPlugin::new(loaded, &self.shapes) {
            Ok(loaded) => loaded,
            Err(error) => {
                let digest = stravia_runtime_contract::protocol::ir::canonical::hash_hex(
                    &Sha256::digest(&bytes).into(),
                );
                let error = stravia_vendor_runtime::LoadError::DescriptorInvalid(error.to_string());
                if let Err(cache_error) = self.runtime.record_rejection(&digest, &error).await {
                    tracing::warn!(%cache_error, "failed to cache plugin shape admission rejection");
                }
                return Err(error.into());
            }
        };
        let descriptor = loaded.component.descriptor();
        if source == PluginSource::Marketplace {
            anyhow::ensure!(
                descriptor.kind != VendorKind::Fallback,
                "fallback vendor plugins cannot be installed from the marketplace"
            );
        }
        if let Some(expected) = expected_vendor {
            anyhow::ensure!(
                descriptor.vendor_id == expected,
                "bundled plugin identity does not match"
            );
        }
        if let Some(expected) = expected_version {
            anyhow::ensure!(
                descriptor.version.to_string() == expected,
                "marketplace plugin version does not match"
            );
        }
        if let Some(expected) = expected_canonical_format_version {
            anyhow::ensure!(
                descriptor.canonical_format_version == expected,
                "marketplace plugin canonical format does not match"
            );
        }
        let _update = self.updates.lock().await;
        let old = self
            .entries
            .read()
            .get(&descriptor.vendor_id)
            .map(|entry| entry.record.clone());
        let old_descriptor = old.as_ref().and_then(recorded_descriptor);
        let mut scope_ids = self.scope_ids(descriptor, old_descriptor.as_ref());
        let recorded_data = {
            let entries = self.entries.read();
            let mut profiles = BTreeMap::new();
            for entry in entries.values() {
                let manifest = match serde_json::from_str::<RecordedDataManifest>(
                    &entry.record.descriptor,
                ) {
                    Ok(manifest) => manifest,
                    Err(_) => {
                        tracing::warn!(vendor_id = %entry.record.vendor_id, "stored vendor data compatibility metadata is invalid");
                        continue;
                    }
                };
                for profile in manifest.providers {
                    let owner = resolved_entry(&entries, &profile.provider_id);
                    if owner.is_some_and(|owner| owner.record.vendor_id == entry.record.vendor_id) {
                        if entry.record.vendor_id == descriptor.vendor_id {
                            scope_ids.insert(profile.provider_id.clone());
                        }
                        profiles.insert(profile.provider_id.clone(), profile);
                    }
                }
            }
            profiles
        };
        let resolution_fingerprint = self.resolution_fingerprint(&scope_ids)?;
        let (previous_profiles, previous_owners, previous_epoch) = {
            let entries = self.entries.read();
            let mut profiles = BTreeMap::new();
            let mut owners = BTreeSet::new();
            let mut epoch = old.as_ref().map_or(0, |record| record.data_epoch);
            let unavailable: HashMap<_, _> = entries
                .values()
                .filter(|entry| entry.loaded.is_none())
                .map(|entry| {
                    (
                        entry.record.vendor_id.as_str(),
                        recorded_descriptor(&entry.record),
                    )
                })
                .collect();
            for id in &scope_ids {
                if let Some(entry) = resolved_entry(&entries, id) {
                    owners.insert(id.clone());
                    if old.is_none() {
                        epoch = epoch.max(entry.record.data_epoch);
                    }
                    let manifest = entry
                        .loaded
                        .as_ref()
                        .map(|loaded| loaded.component.descriptor())
                        .or_else(|| {
                            unavailable
                                .get(entry.record.vendor_id.as_str())
                                .and_then(Option::as_ref)
                        });
                    if let Some(profile) = manifest.and_then(|manifest| manifest.provider(id)) {
                        profiles.insert(id.clone(), profile.clone());
                    }
                }
            }
            (profiles, owners, epoch)
        };
        let states = provider_states(gw, &scope_ids).await?;
        let providers: Vec<_> = states.iter().map(|state| state.provider.clone()).collect();
        let data_incompatible = scope_ids.iter().any(|id| {
            previous_owners.contains(id)
                && descriptor.provider(id).is_some_and(|next| {
                    recorded_data.get(id).map_or_else(
                        || {
                            providers
                                .iter()
                                .any(|provider| provider.vendor.as_ref() == Some(id))
                        },
                        |previous| previous.data_compat != next.data_compat,
                    )
                })
        });
        let mut resets = Vec::new();
        let mut discarded_data = Vec::new();
        for state in &states {
            let provider = &state.provider;
            let vendor_id = provider
                .vendor
                .as_deref()
                .expect("scoped provider has a vendor");
            if !previous_owners.contains(vendor_id) {
                continue;
            }
            let Some(next) = descriptor.provider(vendor_id) else {
                // 删除 profile 使绑定不可用，不构成删除其持久化数据的授权。
                continue;
            };
            let previous = recorded_data.get(vendor_id);
            let mut retained: BTreeMap<String, serde_json::Value> =
                serde_json::from_str(&provider.adapter_credentials)?;
            let secret_keys: BTreeSet<_> = previous
                .into_iter()
                .flat_map(|previous| &previous.config_fields)
                .filter(|field| field.secret)
                .map(|field| field.key.as_str())
                .collect();
            let has_options = !serde_json::from_str::<BTreeMap<String, serde_json::Value>>(
                &provider.vendor_options,
            )?
            .is_empty()
                || retained
                    .keys()
                    .any(|key| !secret_keys.contains(key.as_str()));
            let has_credentials = !provider.api_key.is_empty()
                || state.oauth.is_some()
                || retained
                    .keys()
                    .any(|key| previous.is_none() || secret_keys.contains(key.as_str()));
            let impact = DataReset {
                provider_id: provider.id.clone(),
                options: has_options
                    && previous.is_none_or(|previous| {
                        previous.data_compat.config_fields_format
                            != next.data_compat.config_fields_format
                    }),
                credentials: has_credentials
                    && previous.is_none_or(|previous| {
                        previous.data_compat.credentials_format
                            != next.data_compat.credentials_format
                    }),
                models: state
                    .models
                    .iter()
                    .any(|model| has_plugin_model_metadata(&model.metadata))
                    && previous.is_none_or(|previous| {
                        previous.data_compat.model_metadata_format
                            != next.data_compat.model_metadata_format
                    }),
                private_state: (state.private_state.is_some() || state.atomic_state)
                    && previous.is_none_or(|previous| {
                        previous.data_compat.private_state_format
                            != next.data_compat.private_state_format
                    }),
            };
            let kinds: Vec<String> = [
                ("options", impact.options),
                ("credentials", impact.credentials),
                ("models", impact.models),
                ("private_state", impact.private_state),
            ]
            .into_iter()
            .filter(|(_, changed)| *changed)
            .map(|(name, _)| name.to_owned())
            .collect();
            if kinds.is_empty() {
                continue;
            }
            retained.retain(|key, _| {
                if previous.is_none() {
                    return !impact.options && !impact.credentials;
                }
                if secret_keys.contains(key.as_str()) {
                    !impact.credentials
                } else {
                    !impact.options
                }
            });
            discarded_data.push(PluginDataDiscard {
                provider: provider_view(provider),
                recovery_actions: kinds
                    .iter()
                    .filter(|kind| kind.as_str() != "private_state")
                    .cloned()
                    .collect(),
                kinds,
            });
            resets.push(ProviderReset {
                expected_vendor: vendor_id.to_owned(),
                retained_adapter_credentials: serde_json::to_string(&retained)?,
                retained_options: if impact.options {
                    "{}".to_owned()
                } else {
                    provider.vendor_options.clone()
                },
                impact,
            });
        }
        let mut projected_providers = providers.clone();
        for reset in &resets {
            if let Some(provider) = projected_providers
                .iter_mut()
                .find(|provider| provider.id == reset.impact.provider_id)
            {
                provider
                    .adapter_credentials
                    .clone_from(&reset.retained_adapter_credentials);
                provider.vendor_options.clone_from(&reset.retained_options);
                if reset.impact.credentials {
                    provider.api_key.clear();
                }
            }
        }
        let next_profiles: BTreeMap<_, _> = descriptor
            .providers
            .iter()
            .filter(|profile| scope_ids.contains(&profile.provider_id))
            .map(|profile| (profile.provider_id.clone(), profile.clone()))
            .collect();
        let permissions = declared_permissions(&next_profiles, &projected_providers)?;
        let previous_permissions = declared_permissions(&previous_profiles, &providers)?;
        let previous_origins: BTreeSet<_> =
            previous_permissions.iter().map(permission_key).collect();
        let next_origins: BTreeSet<_> = permissions.iter().map(permission_key).collect();
        let old_version = old
            .as_ref()
            .and_then(|record| Version::parse(&record.version).ok());
        let preview = PluginPreview {
            id: stravia_runtime_contract::identifier::new_type_id(
                stravia_runtime_contract::identifier::prefix::PLG,
            ),
            vendor_id: descriptor.vendor_id.clone(),
            name: descriptor.display_name.clone(),
            author: (!descriptor.authors.is_empty()).then(|| descriptor.authors.join(", ")),
            previous_version: old.as_ref().map(|record| record.version.clone()),
            new_version: descriptor.version.to_string(),
            target_source: source,
            origin: origin.clone(),
            previous_origin: old
                .as_ref()
                .and_then(|record| record.origin.as_deref())
                .map(serde_json::from_str)
                .transpose()?,
            is_downgrade: old_version.is_some_and(|version| descriptor.version < version),
            inherits_credentials: states.iter().any(|state| {
                state.oauth.is_some()
                    || !state.provider.api_key.is_empty()
                    || state.provider.adapter_credentials != "{}"
            }),
            affected_providers: providers.iter().map(provider_view).collect(),
            retired_channel_providers: retired_channel_providers(
                old_descriptor.as_ref(),
                descriptor,
                &providers,
            ),
            network_permissions: permissions
                .into_iter()
                .map(|mut permission| {
                    permission.added = !previous_origins.contains(&permission_key(&permission));
                    permission
                })
                .collect(),
            removed_network_permissions: previous_permissions
                .into_iter()
                .filter(|permission| !next_origins.contains(&permission_key(permission)))
                .map(|permission| permission.origin)
                .collect::<BTreeSet<_>>()
                .into_iter()
                .collect(),
            discarded_data,
            affected_bindings: binding_impacts(
                gw,
                &next_profiles,
                Some(&previous_profiles),
                &providers,
                true,
            )
            .await?,
            cancels_active_operations: data_incompatible,
            active_operations: scope_ids
                .iter()
                .map(|id| self.operations.active_count(id))
                .sum(),
            affected_auth_sessions: {
                let mut sessions = 0;
                for id in &scope_ids {
                    sessions += gw
                        .admin_runtime()
                        .affected_vendor_auth_sessions(gw, id)
                        .await;
                }
                sessions
            },
            icon_svg: descriptor_icon_svg(descriptor),
        };
        let record = InstalledPlugin {
            vendor_id: descriptor.vendor_id.clone(),
            version: descriptor.version.to_string(),
            source: source.as_str().to_owned(),
            origin: origin.as_ref().map(serde_json::to_string).transpose()?,
            descriptor: serde_json::to_string(descriptor)?,
            digest: stravia_runtime_contract::protocol::ir::canonical::hash_hex(
                &Sha256::digest(&bytes).into(),
            ),
            component: bytes,
            revision: old.as_ref().map_or(Ok(1), |record| {
                record
                    .revision
                    .checked_add(1)
                    .ok_or_else(|| anyhow::anyhow!("plugin revisions exhausted"))
            })?,
            data_epoch: previous_epoch
                .checked_add(i64::from(data_incompatible))
                .ok_or_else(|| anyhow::anyhow!("plugin data epochs exhausted"))?,
            installed_at: chrono::Utc::now().timestamp_millis(),
        };
        Ok(Pending {
            preview,
            expected_revision: old.map(|record| record.revision),
            provider_fingerprint: provider_fingerprint(&states, false)?,
            data_fingerprint: provider_fingerprint(&states, true)?,
            resolution_fingerprint,
            scope_ids,
            record,
            loaded,
            resets,
            data_incompatible,
            persistent: false,
            created: Instant::now(),
        })
    }

    pub async fn confirm(
        &self,
        gw: &Gateway,
        input: ConfirmPluginUpdate,
    ) -> anyhow::Result<PluginSummary> {
        let _update = self.updates.lock().await;
        let pending = {
            let mut previews = self.pending.lock().await;
            let pending = previews.get(&input.preview_id).ok_or_else(|| {
                anyhow::anyhow!(PluginRejected {
                    conflict: true,
                    message: "plugin update preview is no longer available"
                })
            })?;
            anyhow::ensure!(
                pending.persistent || pending.created.elapsed() < PREVIEW_LIFETIME,
                PluginRejected {
                    conflict: false,
                    message: "plugin update preview expired"
                }
            );
            anyhow::ensure!(
                pending.resets.is_empty() || input.allow_data_discard,
                PluginRejected {
                    conflict: false,
                    message: "explicit confirmation is required to discard incompatible plugin data"
                }
            );
            previews.remove(&input.preview_id).ok_or_else(|| {
                anyhow::anyhow!(PluginRejected {
                    conflict: true,
                    message: "plugin update preview is no longer available"
                })
            })?
        };
        self.commit(gw, pending, None).await
    }

    /// 后台准备不登记管理员预览，不消费预览配额，也不授予任何丢弃数据或扩权许可。
    pub(crate) async fn install_automatic(
        &self,
        gw: &Gateway,
        verified: crate::plugin::marketplace::VerifiedInstall,
        authorization: &crate::plugin::marketplace::AutomaticAuthorization,
    ) -> Result<PluginSummary, crate::plugin::marketplace::MarketError> {
        use crate::plugin::marketplace::MarketError;
        let pending = self
            .prepare(
                gw,
                verified.component.clone(),
                PluginSource::Marketplace,
                Some(&verified.release.vendor_id),
                Some(&verified.release.version),
                Some(verified.release.compatibility.canonical_format_version),
                Some(verified.origin.clone()),
            )
            .await
            .map_err(|error| {
                error
                    .downcast_ref::<stravia_vendor_runtime::LoadError>()
                    .map(crate::plugin::marketplace::admission_error)
                    .unwrap_or_else(|| MarketError::new("install_failed", error.to_string()))
            })?;
        pending.ensure_channels_available()?;
        // 格式改变即使暂无连接数据也必须人工确认，不能用空影响列表放行。
        if pending.data_incompatible || !pending.resets.is_empty() {
            return Err(MarketError::new(
                "data_reset_required",
                "Plugin data compatibility changed; manual confirmation is required",
            ));
        }
        if pending
            .preview
            .network_permissions
            .iter()
            .any(|permission| permission.added)
        {
            return Err(MarketError::new(
                "network_permission_expansion",
                "Outbound authorization may expand; manual confirmation is required",
            ));
        }
        let _update = self.updates.lock().await;
        let _policy = gw.marketplace.policy_guard().await;
        gw.marketplace
            .validate_automatic(gw, &verified.origin, authorization)
            .await?;
        self.commit(gw, pending, Some(authorization))
            .await
            .map_err(|error| {
                crate::plugin::marketplace::confirm_error(&error)
                    .unwrap_or_else(|| MarketError::new("install_failed", error.to_string()))
            })
    }

    /// 手动与持续授权共用同一不可变产物落盘、并发复检和事务提交路径。
    async fn commit(
        &self,
        gw: &Gateway,
        pending: Pending,
        automatic: Option<&crate::plugin::marketplace::AutomaticAuthorization>,
    ) -> anyhow::Result<PluginSummary> {
        let vendor_id = &pending.record.vendor_id;
        // 手动确认、持续授权与开发环境共用。预览不授权删除，允许丢弃插件数据也不例外。
        pending.ensure_channels_available()?;
        anyhow::ensure!(
            self.entries
                .read()
                .get(vendor_id)
                .map(|entry| entry.record.revision)
                == pending.expected_revision,
            PluginRejected {
                conflict: true,
                message: "installed plugin changed; review the update again"
            }
        );
        anyhow::ensure!(
            self.resolution_fingerprint(&pending.scope_ids)? == pending.resolution_fingerprint,
            PluginRejected {
                conflict: true,
                message: "provider plugin ownership changed; review the update again"
            }
        );
        anyhow::ensure!(
            provider_fingerprint(&provider_states(gw, &pending.scope_ids).await?, false)?
                == pending.provider_fingerprint,
            PluginRejected {
                conflict: true,
                message: "provider configuration or plugin data changed; review the update again"
            }
        );
        if let Some(artifacts) = &self.artifacts {
            artifacts
                .store(&pending.record.digest, pending.record.component.clone())
                .await?;
            // 预览期已完整校验；记录让下次启动不必再实例化它。
            if pending.preview.target_source != PluginSource::Builtin {
                record_admission(&self.runtime, &pending.loaded.component).await;
            }
        }
        let quiescent = if pending.data_incompatible {
            let quiescent = futures::future::try_join_all(
                pending
                    .scope_ids
                    .iter()
                    .map(|id| self.operations.cancel_and_drain(id)),
            )
            .await?;
            for id in &pending.scope_ids {
                gw.admin_runtime().cancel_vendor_sessions(gw, id).await;
            }
            quiescent
        } else {
            Vec::new()
        };
        // 不兼容切换先排空，避免与持发布许可、正在准备连接写入的旧认证流程互锁。
        let mut configuration = Vec::with_capacity(pending.scope_ids.len());
        for id in &pending.scope_ids {
            configuration.push(self.operations.configuration_guard(id).await);
        }
        let persisted = self.persist_update(gw, &pending, automatic).await;
        if pending.data_incompatible {
            persisted.map_err(|error| error.context(PluginCancellationStarted))?;
        } else {
            persisted?;
        }
        let vendor_id = vendor_id.clone();
        // 本地插件已落盘；预览期编译的产物沿用，空闲后释放并按摘要恢复。
        // 内置版本沿用内嵌来源的句柄。
        let mut loaded = pending.loaded;
        if let Some(artifacts) = &self.artifacts
            && pending.preview.target_source != PluginSource::Builtin
        {
            loaded.component = loaded
                .component
                .with_source(artifacts.source(&pending.record.digest));
        }
        let mut record = pending.record;
        record.component = Bytes::new();
        self.entries.write().insert(
            vendor_id.clone(),
            Entry {
                record,
                loaded: Some(loaded),
                retired_profiles: BTreeSet::new(),
            },
        );
        // 新版本已提交，清掉同一插件残留的启动期随附更新预览，避免界面继续提示过期确认。
        self.pending
            .lock()
            .await
            .retain(|_, pending| !(pending.persistent && pending.preview.vendor_id == vendor_id));
        for quiescent in quiescent {
            quiescent.resume();
        }
        drop(configuration);
        self.summary(gw, &pending.preview.vendor_id)
            .await
            .map_err(|error| error.context(PluginCommitted))
    }

    async fn persist_update(
        &self,
        gw: &Gateway,
        pending: &Pending,
        automatic: Option<&crate::plugin::marketplace::AutomaticAuthorization>,
    ) -> anyhow::Result<()> {
        let current = provider_states(gw, &pending.scope_ids).await?;
        anyhow::ensure!(
            provider_fingerprint(&current, false)? == pending.provider_fingerprint,
            PluginRejected {
                conflict: true,
                message: "provider configuration or plugin data changed; review the update again"
            }
        );
        anyhow::ensure!(
            !pending.data_incompatible
                || provider_fingerprint(&current, true)? == pending.data_fingerprint,
            PluginRejected {
                conflict: true,
                message: "plugin data changed; review the update again"
            }
        );
        if let Some(authorization) = automatic {
            let providers: Vec<_> = current
                .iter()
                .map(|state| (state.provider.id.as_str(), state.provider.revision))
                .collect();
            self.store
                .install_automatic(
                    &pending.record,
                    pending.expected_revision,
                    &crate::plugin::store::AutomaticInstall {
                        revision: &authorization.revision,
                        batch: &authorization.batch,
                        include_prerelease: authorization.include_prerelease,
                        scope_ids: &pending.scope_ids,
                        providers: &providers,
                    },
                )
                .await?;
        } else {
            self.store
                .install(&pending.record, pending.expected_revision, &pending.resets)
                .await?;
        }
        Ok(())
    }

    pub async fn uninstall(&self, gw: &Gateway, vendor_id: &str) -> anyhow::Result<()> {
        let vendor_id = vendor_id.trim();
        anyhow::ensure!(
            !vendor_id.is_empty(),
            PluginRejected {
                conflict: false,
                message: "vendor plugin id is required"
            }
        );
        anyhow::ensure!(
            !self.is_fallback_package(vendor_id),
            PluginRejected {
                conflict: false,
                message: "fallback vendor plugins cannot be uninstalled"
            }
        );
        anyhow::ensure!(
            !self.has_bundled(vendor_id),
            PluginRejected {
                conflict: false,
                message: "bundled vendor plugins cannot be uninstalled; restore the bundled version instead"
            }
        );

        let _update = self.updates.lock().await;
        let revision = self
            .entries
            .read()
            .get(vendor_id)
            .map(|entry| entry.record.revision)
            .ok_or_else(|| {
                anyhow::anyhow!(PluginRejected {
                    conflict: true,
                    message: "vendor plugin is not installed"
                })
            })?;
        // 非 base 包只拥有与 Vendor ID 同名的操作域；卸载异常插件不应依赖描述符解析或加载。
        let quiescent = self.operations.cancel_and_drain(vendor_id).await?;
        gw.admin_runtime()
            .cancel_vendor_sessions(gw, vendor_id)
            .await;
        let configuration = self.operations.configuration_guard(vendor_id).await;
        self.store
            .uninstall(vendor_id, revision)
            .await
            .map_err(|error| anyhow::Error::from(error).context(PluginCancellationStarted))?;
        self.entries.write().remove(vendor_id);
        // 清除依赖旧归属的预览，防止重装后 revision 重用使旧确认再次生效；其他插件的预览保留。
        self.pending.lock().await.retain(|_, pending| {
            pending.preview.vendor_id != vendor_id && !pending.scope_ids.contains(vendor_id)
        });
        quiescent.resume();
        drop(configuration);
        Ok(())
    }

    pub async fn restore(&self, gw: &Gateway, vendor_id: &str) -> anyhow::Result<PluginPreview> {
        let bundle = self
            .bundled
            .plugins
            .get(vendor_id)
            .ok_or_else(|| anyhow::anyhow!("no bundled version exists for this vendor"))?;
        let component = bundle.component_bytes().await?;
        self.preview(gw, component, PluginSource::Builtin, Some(vendor_id))
            .await
    }

    pub(crate) async fn reconcile_bundled(&self, gw: &Gateway) -> anyhow::Result<()> {
        // 首次迁移先建立专属归属，不把尚未安装的专属接入误认成 base 的旧数据格式。
        let mut bundles: Vec<_> = self.bundled.plugins.iter().collect();
        bundles.sort_by_key(|(_, bundle)| bundle.loaded.descriptor().kind == VendorKind::Fallback);
        for (vendor_id, bundle) in bundles {
            let old = self
                .entries
                .read()
                .get(vendor_id)
                .map(|entry| entry.record.clone());
            if old
                .as_ref()
                .is_some_and(|record| record.source != "builtin")
            {
                continue;
            }
            if let Some(old) = &old
                && Version::parse(&old.version).is_ok_and(|version| {
                    let bundled_version = &bundle.loaded.descriptor().version;
                    bundled_version < &version
                        || (bundled_version == &version && bundle.digest == old.digest)
                })
            {
                continue;
            }
            let preview = self.restore(gw, vendor_id).await?;
            let auto_reset = bundle.loaded.descriptor().kind == VendorKind::Fallback;
            if preview.retired_channel_providers.is_empty()
                && (auto_reset || preview.discarded_data.is_empty())
            {
                let discarded_data = preview.discarded_data;
                let confirmed = self
                    .confirm(
                        gw,
                        ConfirmPluginUpdate {
                            preview_id: preview.id,
                            allow_data_discard: auto_reset,
                        },
                    )
                    .await;
                if let Err(error) = confirmed {
                    // 并发启动可能已提交同一内置包；只接纳这一个确定的结果，不重试写入。
                    // 手动确认、不同来源/摘要/版本及其他存储错误仍保留原有冲突保护。
                    if matches!(
                        error.downcast_ref::<crate::plugin::store::PluginStorageError>(),
                        Some(crate::plugin::store::PluginStorageError::Changed)
                    ) && let Some(mut record) = self.store.get(vendor_id).await?
                        && record.source == PluginSource::Builtin.as_str()
                        && record.digest == bundle.digest
                        && Version::parse(&record.version)
                            .is_ok_and(|version| version == bundle.loaded.descriptor().version)
                    {
                        record.descriptor = serde_json::to_string(bundle.loaded.descriptor())?;
                        record.component = Bytes::new();
                        self.entries.write().insert(
                            vendor_id.clone(),
                            Entry {
                                record,
                                loaded: Some(AdmittedPlugin::new(
                                    bundle.loaded.clone(),
                                    &self.shapes,
                                )?),
                                retired_profiles: BTreeSet::new(),
                            },
                        );
                        continue;
                    }
                    return Err(error);
                }
                for discard in discarded_data {
                    tracing::warn!(
                        vendor_id = %vendor_id,
                        provider_id = %discard.provider.id,
                        kinds = ?discard.kinds,
                        "bundled plugin upgrade reset incompatible provider data"
                    );
                }
            } else {
                // 仅启动期需要人工处理的随附更新常驻，交互预览仍有有效期。
                let mut pending = self.pending.lock().await;
                pending.retain(|id, item| {
                    !(item.persistent
                        && item.preview.vendor_id == *vendor_id
                        && item.preview.target_source == PluginSource::Builtin
                        && id != &preview.id)
                });
                if let Some(item) = pending.get_mut(&preview.id) {
                    item.persistent = true;
                }
                tracing::warn!(
                    vendor_id = %vendor_id,
                    discarded_data = ?preview.discarded_data,
                    retired_connections = preview.retired_channel_providers.len(),
                    "bundled plugin update skipped; review required actions in Vendor Plugins"
                );
            }
        }
        Ok(())
    }
}
