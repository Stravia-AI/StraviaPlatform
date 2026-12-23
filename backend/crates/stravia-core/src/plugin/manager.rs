use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::path::PathBuf;
use std::sync::Arc;
use std::time::{Duration, Instant};

use bytes::Bytes;
use parking_lot::RwLock;
use semver::Version;
use sha2::{Digest, Sha256};
use stravia_vendor_runtime::{LoadedPlugin, VendorRuntime};
use stravia_vendor_sdk::{ProviderDescriptor, VendorDescriptor, VendorKind};
use tokio::sync::Mutex;

use crate::Gateway;
use crate::db::models::Provider;

use super::artifacts::{MAX_COMPONENT_BYTES, PluginArtifacts};
use super::builtin::{BundledPlugins, CompileCache, record_admission};
use super::lifecycle::{VendorOperation, VendorOperationTracker, WritePermit};
use super::network::shape::ShapeRegistry;
use super::permissions::resolve_permissions;
use super::store::{
    DataReset, InstalledPlugin, PluginStore, ProviderReset, has_plugin_model_metadata,
};
use super::types::*;

/// 仅标记安装记录已落盘、重建响应失败的路径。
#[derive(Debug, thiserror::Error)]
#[error("Plugin installed; reload the plugin list.")]
pub struct PluginCommitted;

/// 排空或会话取消已经发起；后续 CAS 拒绝并不能撤销这些副作用。
#[derive(Debug, thiserror::Error)]
#[error("Vendor operation cancellation started; reload before retrying.")]
pub struct PluginCancellationStarted;

#[derive(Debug, thiserror::Error)]
#[error("{message}")]
pub struct PluginRejected {
    pub conflict: bool,
    message: &'static str,
}

mod sync;

const MAX_PREVIEWS: usize = 8;
const PREVIEW_LIFETIME: Duration = Duration::from_secs(15 * 60);

/// 组件与出站形态作为一个准入快照发布，更新不能混用两个代际。
#[derive(Clone)]
pub struct AdmittedPlugin {
    pub component: LoadedPlugin,
    pub(crate) shapes: Arc<ShapeRegistry>,
    vendor_profile_json: Arc<parking_lot::Mutex<HashMap<String, serde_json::Value>>>,
}

impl AdmittedPlugin {
    fn new(component: LoadedPlugin, builtins: &Arc<ShapeRegistry>) -> anyhow::Result<Self> {
        let shapes =
            builtins.with_plugin(component.identity(), &component.descriptor().egress_shapes)?;
        Ok(Self {
            component,
            shapes,
            vendor_profile_json: Arc::new(parking_lot::Mutex::new(HashMap::new())),
        })
    }

    /// Lazily serializes a `ProviderDescriptor` into `serde_json::Value` once
    /// per `(admitted plugin, provider_id)` instead of re-converting large
    /// descriptors (icons, localized config fields) on every inference call.
    pub(crate) fn vendor_profile_json(
        &self,
        descriptor: &stravia_vendor_sdk::ProviderDescriptor,
    ) -> anyhow::Result<serde_json::Value> {
        if let Some(cached) = self
            .vendor_profile_json
            .lock()
            .get(&descriptor.provider_id)
            .cloned()
        {
            return Ok(cached);
        }
        let encoded = serde_json::to_value(descriptor)
            .map_err(|_| anyhow::anyhow!("vendor profile descriptor is not serializable"))?;
        self.vendor_profile_json
            .lock()
            .insert(descriptor.provider_id.clone(), encoded.clone());
        Ok(encoded)
    }
}

struct Entry {
    record: InstalledPlugin,
    loaded: Option<AdmittedPlugin>,
    /// Catalog profiles the advertised set dropped. They stay inside the
    /// effective descriptor so saved connections keep executing, but are
    /// hidden from every creation/listing surface.
    retired_profiles: BTreeSet<String>,
}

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

struct Pending {
    preview: PluginPreview,
    record: InstalledPlugin,
    loaded: AdmittedPlugin,
    expected_revision: Option<i64>,
    provider_fingerprint: Vec<u8>,
    data_fingerprint: Vec<u8>,
    resolution_fingerprint: Vec<u8>,
    scope_ids: BTreeSet<String>,
    resets: Vec<ProviderReset>,
    data_incompatible: bool,
    persistent: bool,
    created: Instant,
}

impl Pending {
    fn ensure_channels_available(&self) -> Result<(), super::marketplace::MarketError> {
        if self.preview.retired_channel_providers.is_empty() {
            return Ok(());
        }
        Err(super::marketplace::MarketError::new(
            "retired_channel_in_use",
            "Delete the listed retired-channel connections first, then preview again. Deleting a connection removes its targets. If no enabled targets remain on an affected route, the route and its disabled targets are also deleted. If a platform feature uses that route, unbind it before deleting the connection.",
        ))
    }
}

#[derive(serde::Serialize)]
struct ProviderState {
    provider: Provider,
    oauth: Option<crate::db::models::OAuthCredential>,
    models: Vec<crate::provider_models::ProviderModelRecord>,
    private_state: Option<(String, Vec<u8>)>,
    atomic_state: bool,
}

pub struct VendorPlugins {
    pub(crate) runtime: VendorRuntime,
    pub store: PluginStore,
    operations: VendorOperationTracker,
    entries: RwLock<HashMap<String, Entry>>,
    bundled: Arc<BundledPlugins>,
    shapes: Arc<ShapeRegistry>,
    artifacts: Option<PluginArtifacts>,
    pending: Mutex<HashMap<String, Pending>>,
    updates: Mutex<()>,
    recovery_locks: parking_lot::Mutex<HashMap<String, std::sync::Weak<Mutex<()>>>>,
    recovery_failures: RwLock<HashMap<String, sync::RecoveryFailure>>,
}

impl VendorPlugins {
    pub(crate) async fn open(
        store: PluginStore,
        plugin_directory: PathBuf,
        compile_cache: Option<CompileCache>,
        shapes: Arc<ShapeRegistry>,
    ) -> anyhow::Result<Arc<Self>> {
        // 内置组件跨实例共享；内存存储共享无缓存运行时，持久存储的本地插件
        // 则各自使用 data_dir 下的文件映射编译缓存，不写入其他实例的目录。
        // 测试上下文启用共享编译/准入缓存时，跨进程复用同一内容寻址镜像目录。
        #[cfg(any(test, feature = "test-support"))]
        let compile_cache = crate::test_support::shared_compile_cache()
            .or_else(|| compile_cache.filter(|_| store.is_persistent()));
        #[cfg(not(any(test, feature = "test-support")))]
        let compile_cache = compile_cache.filter(|_| store.is_persistent());
        let (bundled, runtime) = match BundledPlugins::load(compile_cache.as_ref()).await {
            Ok(loaded) => loaded,
            Err(error)
                if compile_cache.is_some()
                    && matches!(
                        error.downcast_ref::<stravia_vendor_runtime::LoadError>(),
                        Some(stravia_vendor_runtime::LoadError::CompilationCache(_))
                    ) =>
            {
                tracing::warn!(
                    cache_directory = ?compile_cache.as_ref().map(|cache| &cache.wasmtime),
                    %error,
                    "persistent plugin compilation cache is unavailable; continuing without it"
                );
                BundledPlugins::load(None).await?
            }
            Err(error) => return Err(error),
        };
        let artifacts = if store.is_persistent() {
            Some(PluginArtifacts::open(plugin_directory, &store).await?)
        } else {
            None
        };
        let mut entries = HashMap::new();
        for mut record in store.list().await? {
            let embedded = bundled
                .plugins
                .get(&record.vendor_id)
                .filter(|bundle| bundle.digest == record.digest);
            let package = match embedded {
                // 内置记录与当前二进制内嵌字节相同：直接复用，无需读取任何文件。
                // 记录标为 builtin 但摘要不同时（旧发行版内嵌字节或同版本不同构建），
                // 与其他安装一样按 digest 读取 artifact，不能因与当前内嵌字节不同
                // 就判为不可用。
                Some(bundle) if record.source == PluginSource::Builtin.as_str() => {
                    // 为旧版本未落盘的 builtin 幂等补齐回退文件；已存在时不解压内嵌字节。
                    if let Some(artifacts) = &artifacts
                        && !artifacts.is_available(&record.digest).await
                    {
                        let backfill = async {
                            artifacts.store(&record.digest, bundle.component_bytes().await?).await
                        }.await;
                        if let Err(error) = backfill {
                            tracing::warn!(vendor_id = %record.vendor_id, %error,
                                "builtin plugin artifact backfill failed; using embedded component");
                        }
                    }
                    Ok(bundle.loaded.clone())
                }
                _ => match &artifacts {
                    Some(artifacts) if !artifacts.is_available(&record.digest).await => {
                        let error = anyhow::anyhow!("plugin artifact is missing or has an invalid size");
                        let pending_builtin_update = record.source == PluginSource::Builtin.as_str()
                            && bundled.plugins.get(&record.vendor_id).is_some_and(|bundle| {
                                Version::parse(&record.version).is_ok_and(|version| {
                                    bundle.loaded.descriptor().version >= version
                                })
                            });
                        if pending_builtin_update {
                            tracing::debug!(vendor_id = %record.vendor_id, "bundled plugin update awaits reconciliation");
                        } else {
                            tracing::warn!(vendor_id = %record.vendor_id, %error, "installed plugin artifact is unavailable");
                        }
                        Err(error)
                    }
                    _ => match embedded {
                        Some(bundle) => Ok(bundle.loaded.clone()),
                        None => load_recorded(&runtime, artifacts.as_ref(), &record)
                            .await
                            .inspect_err(|error| {
                                tracing::warn!(vendor_id = %record.vendor_id, %error, "installed plugin artifact is unavailable");
                            }),
                    },
                },
            };
            let loaded = match package {
                Ok(package)
                    if package.descriptor().vendor_id == record.vendor_id
                        && package.descriptor().version.to_string() == record.version =>
                {
                    match AdmittedPlugin::new(package, &shapes) {
                        Ok(admitted) => Some(admitted),
                        Err(error) => {
                            tracing::warn!(vendor_id = %record.vendor_id, %error, "installed plugin egress shapes are invalid");
                            None
                        }
                    }
                }
                _ => None,
            };
            if let Some(package) = &loaded {
                record.descriptor = serde_json::to_string(package.component.descriptor())?;
            }
            record.component = Bytes::new();
            entries.insert(
                record.vendor_id.clone(),
                Entry {
                    record,
                    loaded,
                    retired_profiles: BTreeSet::new(),
                },
            );
        }
        Ok(Arc::new(Self {
            runtime,
            store,
            operations: VendorOperationTracker::default(),
            entries: RwLock::new(entries),
            bundled,
            shapes,
            artifacts,
            pending: Mutex::new(HashMap::new()),
            updates: Mutex::new(()),
            recovery_locks: parking_lot::Mutex::new(HashMap::new()),
            recovery_failures: RwLock::new(HashMap::new()),
        }))
    }

    #[cfg(debug_assertions)]
    pub(super) fn bundled(&self) -> &BundledPlugins {
        &self.bundled
    }

    /// Vendor 配置与状态写回的复合许可；持有期间该 Vendor 的插件更新无法完成排空。
    pub async fn write_permit(&self, vendor_id: &str) -> anyhow::Result<WritePermit> {
        self.operations.write_permit(vendor_id).await
    }

    /// 只串行化连接配置与包切换的管理写路径。
    pub async fn configuration_guard(&self, vendor_id: &str) -> tokio::sync::OwnedMutexGuard<()> {
        self.operations.configuration_guard(vendor_id).await
    }

    pub fn acquire(
        &self,
        vendor_id: &str,
    ) -> anyhow::Result<(AdmittedPlugin, Arc<VendorOperation>, i64)> {
        // 准入先于版本读取；不兼容更新在 drain 完成前不能换入新版本。
        let operation = self.operations.begin(vendor_id)?;
        let entries = self.entries.read();
        let entry = resolved_entry(&entries, vendor_id)
            .ok_or_else(|| anyhow::anyhow!("vendor plugin is not installed"))?;
        let loaded = entry
            .loaded
            .clone()
            .ok_or_else(|| anyhow::anyhow!("vendor plugin is unavailable"))?;
        anyhow::ensure!(
            loaded.component.descriptor().provider(vendor_id).is_some(),
            "selected vendor plugin does not support this provider"
        );
        operation.ensure_current()?;
        Ok((loaded, operation, entry.record.data_epoch))
    }

    /// Acquire a plugin package without provider admission. Plugin-scoped
    /// exports like `sync-catalog` operate on the component itself, not on
    /// one admitted provider profile.
    pub(crate) fn acquire_package(
        &self,
        package_id: &str,
    ) -> anyhow::Result<(AdmittedPlugin, Arc<VendorOperation>, i64)> {
        let operation = self.operations.begin(package_id)?;
        let entries = self.entries.read();
        let entry = entries
            .get(package_id)
            .ok_or_else(|| anyhow::anyhow!("vendor plugin is not installed"))?;
        let loaded = entry
            .loaded
            .clone()
            .ok_or_else(|| anyhow::anyhow!("vendor plugin is unavailable"))?;
        operation.ensure_current()?;
        Ok((loaded, operation, entry.record.data_epoch))
    }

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
    pub(crate) fn has_fallback_package(&self) -> bool {
        self.entries.read().values().any(entry_is_fallback)
    }

    pub(crate) fn is_fallback_package(&self, vendor_id: &str) -> bool {
        self.entries
            .read()
            .get(vendor_id)
            .is_some_and(entry_is_fallback)
            || self
                .bundled
                .plugins
                .get(vendor_id)
                .is_some_and(|bundle| bundle.loaded.descriptor().kind == VendorKind::Fallback)
    }

    pub(crate) fn has_bundled(&self, vendor_id: &str) -> bool {
        self.bundled.plugins.contains_key(vendor_id)
    }

    pub(crate) fn package_icon_svg(&self, package_id: &str) -> Option<String> {
        let entries = self.entries.read();
        let entry = entries.get(package_id)?;
        let loaded = entry.loaded.as_ref()?;
        descriptor_icon_svg(loaded.component.descriptor())
    }

    pub(crate) fn acquire_fallback_package(
        &self,
    ) -> anyhow::Result<(AdmittedPlugin, Arc<VendorOperation>, i64)> {
        let package_id = {
            let entries = self.entries.read();
            entries
                .iter()
                .find_map(|(id, entry)| entry_is_fallback(entry).then(|| id.clone()))
                .ok_or_else(|| anyhow::anyhow!("fallback vendor plugin is not installed"))?
        };
        self.acquire_package(&package_id)
    }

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
        entry.loaded = Some(AdmittedPlugin {
            component: loaded.component.with_descriptor(descriptor.clone()),
            shapes: Arc::clone(&loaded.shapes),
            vendor_profile_json: Arc::new(parking_lot::Mutex::new(HashMap::new())),
        });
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

    fn scope_ids(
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
        verified: super::marketplace::VerifiedInstall,
        authorization: &super::marketplace::AutomaticAuthorization,
    ) -> Result<PluginSummary, super::marketplace::MarketError> {
        use super::marketplace::MarketError;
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
                    .map(super::marketplace::admission_error)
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
                super::marketplace::confirm_error(&error)
                    .unwrap_or_else(|| MarketError::new("install_failed", error.to_string()))
            })
    }

    /// 手动与持续授权共用同一不可变产物落盘、并发复检和事务提交路径。
    async fn commit(
        &self,
        gw: &Gateway,
        pending: Pending,
        automatic: Option<&super::marketplace::AutomaticAuthorization>,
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
        automatic: Option<&super::marketplace::AutomaticAuthorization>,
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
                    &super::store::AutomaticInstall {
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
                        error.downcast_ref::<super::store::PluginStorageError>(),
                        Some(super::store::PluginStorageError::Changed)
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

    async fn summary(&self, gw: &Gateway, vendor_id: &str) -> anyhow::Result<PluginSummary> {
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

/// 启动时取得已安装记录对应的插件。此前通过完整校验的组件凭准入记录直接得到
/// descriptor，不读取也不编译；其余读取 artifact 并完整校验后记录准入。两种
/// 结果都绑定 artifact 来源，空闲 60 分钟后释放编译产物，再次使用时按摘要读取
/// 并从持久编译缓存恢复。
async fn load_recorded(
    runtime: &VendorRuntime,
    artifacts: Option<&PluginArtifacts>,
    record: &InstalledPlugin,
) -> anyhow::Result<LoadedPlugin> {
    let Some(artifacts) = artifacts else {
        return Ok(runtime.load(&record.component).await?);
    };
    if let Some(restored) = runtime
        .restore(&record.digest, artifacts.source(&record.digest))
        .await
    {
        return Ok(restored);
    }
    let component = artifacts.read(&record.digest).await?;
    let loaded = runtime.load(&component).await?;
    record_admission(runtime, &loaded).await;
    Ok(loaded.with_source(artifacts.source(&record.digest)))
}

fn entry_is_fallback(entry: &Entry) -> bool {
    if let Some(loaded) = &entry.loaded {
        return loaded.component.descriptor().kind == VendorKind::Fallback;
    }
    recorded_descriptor(&entry.record)
        .is_some_and(|descriptor| descriptor.kind == VendorKind::Fallback)
}

fn descriptor_icon_svg(descriptor: &stravia_vendor_sdk::VendorDescriptor) -> Option<String> {
    if let Some(icon) = &descriptor.icon_svg {
        return Some(icon.clone());
    }
    descriptor
        .providers
        .iter()
        .find(|profile| profile.provider_id == descriptor.vendor_id)
        .and_then(|profile| profile.icon_svg.clone())
        .or_else(|| {
            descriptor
                .providers
                .iter()
                .find_map(|profile| profile.icon_svg.clone())
        })
}

/// 安装记录本身建立接管关系；加载失败也不得绕过记录去调用基础插件。
fn resolved_entry<'a>(entries: &'a HashMap<String, Entry>, provider_id: &str) -> Option<&'a Entry> {
    entries
        .get(provider_id)
        .or_else(|| entries.values().find(|entry| entry_is_fallback(entry)))
}

/// One loaded component's provider profiles with its manifest-derived source.
struct ProfilePackage {
    source: ProviderPluginSource,
    profiles: Vec<ProviderDescriptor>,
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
fn provider_metadata(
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

#[derive(serde::Deserialize)]
#[serde(deny_unknown_fields)]
struct RetiredChannel {
    plugin: &'static str,
    provider: &'static str,
    channel: &'static str,
}

fn retired_channel_providers(
    previous: Option<&VendorDescriptor>,
    next: &VendorDescriptor,
    providers: &[Provider],
) -> Vec<PluginProvider> {
    static RETIRED: std::sync::LazyLock<Vec<RetiredChannel>> = std::sync::LazyLock::new(|| {
        serde_json::from_str(include_str!("../../../../retired-vendor-channels.json"))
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

fn provider_view(provider: &Provider) -> PluginProvider {
    PluginProvider {
        id: provider.id.clone(),
        name: provider.name.clone(),
    }
}

async fn vendor_providers(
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

fn recorded_descriptor(record: &InstalledPlugin) -> Option<VendorDescriptor> {
    match serde_json::from_str(&record.descriptor) {
        Ok(descriptor) => Some(descriptor),
        Err(_) => {
            tracing::warn!(vendor_id = %record.vendor_id, "stored vendor descriptor is invalid");
            None
        }
    }
}

async fn provider_states(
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

fn provider_fingerprint(states: &[ProviderState], include_data: bool) -> anyhow::Result<Vec<u8>> {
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

fn permission_key(permission: &PluginNetworkPermission) -> (String, Option<String>) {
    (permission.origin.clone(), permission.provider_id.clone())
}

pub(crate) fn declared_permissions(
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

async fn binding_impacts(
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

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[cfg(feature = "bundled-vendors")]
    #[tokio::test]
    async fn bundled_vendor_reconciles_changed_bytes_and_preserves_local_override()
    -> anyhow::Result<()> {
        let directory = tempfile::tempdir()?;
        let gw = Gateway::new(crate::config::GatewayConfig {
            data_dir: directory.path().to_owned(),
            update_source_url: Some("https://127.0.0.1:1".into()),
            ..Default::default()
        })
        .await?;
        let plugins = &gw.vendor_plugins;
        let vendor = "openai-codex";
        let bundled = plugins.store.get(vendor).await?.unwrap();
        assert_eq!(bundled.source, PluginSource::Builtin.as_str());
        assert!(plugins.acquire_package(vendor).is_ok());

        assert!(
            plugins
                .uninstall(&gw, vendor)
                .await
                .unwrap_err()
                .to_string()
                .contains("bundled vendor plugins cannot be uninstalled")
        );

        // 自定义段模拟同一版本的旧构建，组件行为与数据格式保持不变。
        let mut previous = plugins.bundled.plugins[vendor]
            .component_bytes()
            .await?
            .to_vec();
        previous.extend_from_slice(&[0, 2, 1, b'x']);
        let previous = Bytes::from(previous);
        let preview = plugins
            .preview(&gw, previous.clone(), PluginSource::Builtin, Some(vendor))
            .await?;
        plugins
            .confirm(
                &gw,
                ConfirmPluginUpdate {
                    preview_id: preview.id,
                    allow_data_discard: false,
                },
            )
            .await?;
        let old = plugins.store.get(vendor).await?.unwrap();
        assert_ne!(old.digest, bundled.digest);
        plugins.reconcile_bundled(&gw).await?;
        let updated = plugins.store.get(vendor).await?.unwrap();
        assert_eq!(updated.version, old.version);
        assert_eq!(updated.digest, bundled.digest);
        assert!(updated.revision > old.revision);
        plugins.reconcile_bundled(&gw).await?;
        assert_eq!(
            plugins.store.get(vendor).await?.unwrap().revision,
            updated.revision
        );

        let preview = plugins
            .preview(&gw, previous, PluginSource::Local, Some(vendor))
            .await?;
        plugins
            .confirm(
                &gw,
                ConfirmPluginUpdate {
                    preview_id: preview.id,
                    allow_data_discard: false,
                },
            )
            .await?;
        let manual = plugins.store.get(vendor).await?.unwrap();
        plugins.reconcile_bundled(&gw).await?;
        let retained = plugins.store.get(vendor).await?.unwrap();
        assert_eq!(retained.source, PluginSource::Local.as_str());
        assert_eq!(retained.digest, manual.digest);
        assert_eq!(retained.revision, manual.revision);
        // 即使被本地覆盖，随附插件仍禁止卸载到未安装状态。
        assert!(
            plugins
                .uninstall(&gw, vendor)
                .await
                .unwrap_err()
                .to_string()
                .contains("bundled vendor plugins cannot be uninstalled")
        );
        // 交互式恢复预览不留驻在 pending_update，避免取消弹窗后状态长期停留在 pending_update。
        let restore_preview = plugins.restore(&gw, vendor).await?;
        assert_eq!(restore_preview.target_source, PluginSource::Builtin);
        assert!(
            plugins
                .list(&gw)
                .await?
                .into_iter()
                .find(|item| item.vendor_id == vendor)
                .unwrap()
                .pending_update
                .is_none()
        );
        // 模拟升级前已卸载（直接删除 DB 行）：missing_bundled 仍须暴露恢复入口，重启可装回随附版本。
        plugins.store.uninstall(vendor, retained.revision).await?;
        plugins.entries.write().remove(vendor);
        let missing = plugins.missing_bundled().await;
        assert!(
            missing
                .iter()
                .any(|item| item.vendor_id == vendor && item.pending_update.is_none()),
            "missing bundled plugin must be exposed for recovery: {missing:?}"
        );
        plugins.reconcile_bundled(&gw).await?;
        assert!(plugins.missing_bundled().await.is_empty());
        let restored = plugins.store.get(vendor).await?.unwrap();
        assert_eq!(restored.source, PluginSource::Builtin.as_str());
        assert_eq!(restored.digest, bundled.digest);
        gw.shutdown().await;
        Ok(())
    }

    #[tokio::test]
    async fn builtin_upgrade_reconcile_persists_artifacts_without_missing_artifact_warn()
    -> anyhow::Result<()> {
        let directory = tempfile::tempdir()?;
        let gw = Gateway::new(crate::config::GatewayConfig {
            data_dir: directory.path().to_owned(),
            update_source_url: Some("https://127.0.0.1:1".into()),
            ..Default::default()
        })
        .await?;
        let vendor = "base";
        let current = gw.vendor_plugins.store.get(vendor).await?.unwrap();
        // 模拟旧版本 builtin 安装记录（无本地 artifact，与升级前的 0.7.18 -> 0.7.19 现场一致）。
        let mut old_record = current.clone();
        old_record.version = "0.1.0".into();
        old_record.digest = "0".repeat(64);
        gw.vendor_plugins
            .store
            .install(&old_record, Some(current.revision), &[])
            .await?;

        // 同时写入一个陈旧孤立 .wasm 文件和一个临时 staging 文件，验证只清理孤立 .wasm。
        let artifacts_dir = directory.path().join("plugins").join("artifacts");
        std::fs::create_dir_all(&artifacts_dir)?;
        let stale_wasm = artifacts_dir.join(format!("{}.wasm", "a".repeat(64)));
        let staging_tmp = artifacts_dir.join(".install-active.tmp");
        std::fs::write(&stale_wasm, b"\0asm stale")?;
        std::fs::write(&staging_tmp, b"staging")?;

        // 重新 open：待升级的 builtin 不应打 "installed plugin artifact is unavailable" 告警。
        let store = gw.vendor_plugins.store.clone();
        let captured = std::sync::Arc::new(parking_lot::Mutex::new(Vec::<String>::new()));
        struct WarnCapture(std::sync::Arc<parking_lot::Mutex<Vec<String>>>);
        impl<S: tracing::Subscriber> tracing_subscriber::Layer<S> for WarnCapture {
            fn on_event(
                &self,
                event: &tracing::Event<'_>,
                _ctx: tracing_subscriber::layer::Context<'_, S>,
            ) {
                if *event.metadata().level() <= tracing::Level::WARN {
                    struct Msg(String);
                    impl tracing::field::Visit for Msg {
                        fn record_debug(
                            &mut self,
                            field: &tracing::field::Field,
                            value: &dyn std::fmt::Debug,
                        ) {
                            if field.name() == "message" {
                                self.0 = format!("{value:?}");
                            }
                        }
                    }
                    let mut msg = Msg(String::new());
                    event.record(&mut msg);
                    self.0.lock().push(msg.0);
                }
            }
        }
        use tracing_subscriber::layer::SubscriberExt as _;
        let subscriber =
            tracing_subscriber::registry().with(WarnCapture(std::sync::Arc::clone(&captured)));
        let reopened = tracing::instrument::WithSubscriber::with_subscriber(
            VendorPlugins::open(
                store.clone(),
                directory.path().join("plugins"),
                None,
                Arc::clone(&gw.vendor_plugins.shapes),
            ),
            subscriber,
        )
        .await?;
        assert!(
            !captured
                .lock()
                .iter()
                .any(|msg| msg.contains("installed plugin artifact is unavailable")),
            "pending bundled builtin upgrade must not warn that old builtin artifact is unavailable; got {:?}",
            *captured.lock()
        );
        reopened.reconcile_bundled(&gw).await?;
        assert!(
            stale_wasm.exists(),
            "another running instance still holds artifact sources"
        );
        assert!(
            staging_tmp.exists(),
            "active .install-*.tmp staging files must not be deleted by pruning"
        );
        let installed = reopened.store.get(vendor).await?.unwrap();
        assert!(
            reopened
                .artifacts
                .as_ref()
                .unwrap()
                .is_available(&installed.digest)
                .await
        );
        drop(reopened);
        gw.shutdown().await;
        Ok(())
    }

    #[tokio::test]
    async fn plugin_uninstall_stale_revision_after_cancellation() -> anyhow::Result<()> {
        let dir = tempfile::tempdir()?;
        let gw = Gateway::new(crate::config::GatewayConfig {
            data_dir: dir.path().to_owned(),
            ..Default::default()
        })
        .await?;
        let vendor =
            super::super::test_support::install_test_fixture_vendor(&gw, "lifecycle-v1").await?;
        let plugins = &gw.vendor_plugins;
        let record = plugins.store.get(&vendor).await?.unwrap();
        // 模拟另一实例已经卸载；当前实例仍持有旧 revision。
        plugins.store.uninstall(&vendor, record.revision).await?;
        let error = plugins.uninstall(&gw, &vendor).await.unwrap_err();
        assert!(error.is::<PluginCancellationStarted>());
        assert!(matches!(
            error.downcast_ref::<crate::plugin::PluginStorageError>(),
            Some(crate::plugin::PluginStorageError::Changed)
        ));
        Ok(())
    }

    #[tokio::test]
    async fn channel_retirement_checks_actual_upgrade_and_rejects_stale_previews()
    -> anyhow::Result<()> {
        use crate::db::models::CreateProviderRecord;
        let data = tempfile::tempdir()?;
        let gw = Gateway::new(crate::config::GatewayConfig {
            data_dir: data.path().to_owned(),
            ..Default::default()
        })
        .await?;
        let vendor = "antigravity";
        super::super::test_support::install_distributed_vendor(&gw, vendor).await?;
        let plugins = &gw.vendor_plugins;
        let record = plugins.store.get(vendor).await?.unwrap();
        let bytes = plugins
            .artifacts
            .as_ref()
            .unwrap()
            .read(&record.digest)
            .await?;
        // 模拟旧包的持久化描述符；不把历史二进制或任何凭据放进夹具。
        let mut old = recorded_descriptor(&record).unwrap();
        let mut removed = old.providers[0].channels[0].clone();
        removed.id = "business".into();
        old.providers[0].channels.push(removed);
        plugins
            .entries
            .write()
            .get_mut(vendor)
            .unwrap()
            .record
            .descriptor = serde_json::to_string(&old)?;
        let preview = || plugins.preview(&gw, bytes.clone(), PluginSource::Local, Some(vendor));
        let confirm = |preview: PluginPreview| {
            plugins.confirm(
                &gw,
                ConfirmPluginUpdate {
                    preview_id: preview.id,
                    allow_data_discard: true,
                },
            )
        };
        let create = |name: &str, profile: &str, channel: &str| {
            gw.storage.providers().create(CreateProviderRecord {
                name: name.into(),
                vendor: Some(profile.into()),
                channel: Some(channel.into()),
                protocol: "google-gemini".into(),
                base_url: "https://fixture.invalid".into(),
                preset_key: None,
                models_source: None,
                static_models: None,
                api_key: String::new(),
                adapter_credentials: "{}".into(),
                vendor_options: "{}".into(),
                auth_mode: "oauth".into(),
                proxy_mode: "none".into(),
            })
        };
        let personal = create("personal", vendor, "oauth").await?;
        let ultra = create("ultra", vendor, "google-ai-ultra").await?;
        let other = create("unrelated", "other", "business").await?;
        let stale = preview().await?;
        assert!(stale.retired_channel_providers.is_empty());
        let team = create("team", vendor, "business").await?;
        assert!(
            confirm(stale)
                .await
                .unwrap_err()
                .to_string()
                .contains("review the update again")
        );
        let blocked = preview().await?;
        let reason = plugins.pending.lock().await[&blocked.id]
            .ensure_channels_available()
            .unwrap_err();
        assert_eq!(reason.code, "retired_channel_in_use");
        assert_eq!(reason.automatic_state(), "manual_required");
        let [entry] = blocked.retired_channel_providers.as_slice() else {
            panic!("expected only the retired connection")
        };
        assert_eq!(entry.id, team.id);
        assert!(
            confirm(blocked)
                .await
                .unwrap_err()
                .to_string()
                .contains("retired-channel")
        );
        assert_eq!(
            plugins.store.get(vendor).await?.unwrap().revision,
            record.revision
        );
        let before_delete = preview().await?;
        let providers = gw.storage.providers().list().await?;
        assert!(retired_channel_providers(Some(&old), &old, &providers).is_empty());
        let mut unrelated = old.clone();
        unrelated.vendor_id = "unrelated".into();
        unrelated.providers[0].channels.pop();
        assert!(retired_channel_providers(Some(&old), &unrelated, &providers).is_empty());
        plugins.uninstall(&gw, vendor).await?;
        assert!(confirm(before_delete).await.is_err());
        let reinstall = preview().await?;
        assert_eq!(reinstall.retired_channel_providers.len(), 1);
        assert_eq!(reinstall.retired_channel_providers[0].id, team.id);
        assert!(
            confirm(reinstall)
                .await
                .unwrap_err()
                .to_string()
                .contains("retired-channel")
        );
        gw.storage.providers().delete(&team.id).await?;
        let fresh = preview().await?;
        assert!(fresh.retired_channel_providers.is_empty());
        confirm(fresh).await?;
        for kept in [personal, ultra, other] {
            assert!(gw.storage.providers().get(&kept.id).await?.is_some());
        }
        gw.shutdown().await;
        Ok(())
    }

    fn profile(
        provider_id: &str,
        catalog_id: Option<&str>,
        display_name: &str,
        channels: &[&str],
    ) -> ProviderDescriptor {
        serde_json::from_value(json!({
            "provider_id": provider_id,
            "catalog_id": catalog_id,
            "display_name": display_name,
            "description": null,
            "channels": channels.iter().map(|id| json!({
                "id": id,
                "name": {"en-US": id},
                "description": null,
                "auth": null,
                "protocol": "openai-compatible",
                "default_base_url": null,
                "capabilities": ["infer"]
            })).collect::<Vec<_>>(),
            "capabilities": ["infer"],
            "config_groups": [],
            "config_fields": [],
            "network": {"base_url_field": null, "extra_origins": [], "field_origins": []},
            "data_compat": {
                "config_fields_format": 1,
                "private_state_format": 1,
                "credentials_format": 1,
                "model_metadata_format": 1
            }
        }))
        .expect("test profile")
    }

    fn package(id: &str, name: &str, profiles: Vec<ProviderDescriptor>) -> ProfilePackage {
        ProfilePackage {
            source: ProviderPluginSource {
                id: id.into(),
                name: name.into(),
            },
            profiles,
        }
    }

    fn base_openai() -> ProfilePackage {
        package(
            "base",
            "Stravia Base Providers",
            vec![profile("openai", Some("openai"), "OpenAI", &["default"])],
        )
    }

    /// `(plugin id, provider_id, display_name, channel ids)` per card.
    type CardView<'a> = (&'a str, &'a str, &'a str, Vec<&'a str>);

    fn view(cards: &[ProviderMetadata]) -> Vec<CardView<'_>> {
        cards
            .iter()
            .map(|card| {
                (
                    card.plugin.id.as_str(),
                    card.descriptor.provider_id.as_str(),
                    card.descriptor.display_name.as_str(),
                    card.descriptor
                        .channels
                        .iter()
                        .map(|channel| channel.id.as_str())
                        .collect(),
                )
            })
            .collect()
    }

    fn merge(
        base: Option<ProfilePackage>,
        external: Vec<ProfilePackage>,
        installed: &[&str],
        retired: &[&str],
    ) -> Vec<ProviderMetadata> {
        let installed: BTreeSet<&str> = installed.iter().copied().collect();
        let retired: BTreeSet<String> = retired.iter().map(|id| (*id).to_owned()).collect();
        provider_metadata(base, external, &installed, &retired)
    }

    #[test]
    fn external_replaces_the_base_card_for_the_same_directory_channel_and_takes_its_name() {
        let external = package(
            "acme-openai",
            "Acme OpenAI",
            vec![profile(
                "acme-openai",
                Some("openai"),
                "Acme Gateway",
                &["default"],
            )],
        );
        let cards = merge(
            Some(base_openai()),
            vec![external],
            &["base", "acme-openai"],
            &[],
        );
        assert_eq!(
            view(&cards),
            [("acme-openai", "acme-openai", "OpenAI", vec!["default"])]
        );
        assert_eq!(cards[0].plugin.name, "Acme OpenAI");
        assert_eq!(cards[0].descriptor.catalog_id.as_deref(), Some("openai"));
    }

    #[test]
    fn two_external_plugins_with_the_same_directory_channel_are_both_kept() {
        let first = package(
            "first",
            "First",
            vec![profile(
                "first",
                Some("openai"),
                "First OpenAI",
                &["default"],
            )],
        );
        let second = package(
            "second",
            "Second",
            vec![profile(
                "second",
                Some("openai"),
                "Second OpenAI",
                &["default"],
            )],
        );
        let cards = merge(
            Some(base_openai()),
            vec![second, first],
            &["base", "first", "second"],
            &[],
        );
        assert_eq!(
            view(&cards),
            [
                ("first", "first", "OpenAI", vec!["default"]),
                ("second", "second", "OpenAI", vec!["default"]),
            ]
        );
        assert_eq!(cards[0].plugin.name, "First");
        assert_eq!(cards[1].plugin.name, "Second");
    }

    #[test]
    fn api_and_codex_channels_of_one_directory_identity_stay_separate() {
        let codex = package(
            "openai-codex",
            "OpenAI Codex",
            vec![profile(
                "openai-codex",
                Some("openai"),
                "OpenAI Codex",
                &["codex"],
            )],
        );
        let cards = merge(
            Some(base_openai()),
            vec![codex],
            &["base", "openai-codex"],
            &[],
        );
        assert_eq!(
            view(&cards),
            [
                ("base", "openai", "OpenAI", vec!["default"]),
                (
                    "openai-codex",
                    "openai-codex",
                    "OpenAI Codex",
                    vec!["codex"]
                ),
            ]
        );
    }

    #[test]
    fn only_the_replaced_channel_leaves_a_multi_channel_base_card() {
        let base = package(
            "base",
            "Stravia Base Providers",
            vec![profile(
                "acme",
                Some("acme"),
                "Acme",
                &["default", "oauth", "enterprise"],
            )],
        );
        let external = package(
            "acme-oauth",
            "Acme OAuth",
            vec![profile(
                "acme-oauth",
                Some("acme"),
                "Acme Login",
                &["oauth"],
            )],
        );
        let cards = merge(Some(base), vec![external], &["base", "acme-oauth"], &[]);
        assert_eq!(
            view(&cards),
            [
                ("base", "acme", "Acme", vec!["default", "enterprise"]),
                ("acme-oauth", "acme-oauth", "Acme", vec!["oauth"]),
            ]
        );
    }

    #[test]
    fn missing_catalog_id_falls_back_to_provider_id_on_both_sides() {
        let base = package(
            "base",
            "Base",
            vec![
                profile("plain", None, "Plain", &["default"]),
                profile("branded", Some("shared"), "Branded", &["default"]),
            ],
        );
        let by_provider_id = package(
            "plain-ext",
            "Plain Ext",
            vec![profile(
                "plain-ext",
                Some("plain"),
                "Plain Ext",
                &["default"],
            )],
        );
        // No catalog_id: its identity is `shared`, the same as `branded`'s
        // catalog_id, so it replaces that card.
        let into_catalog_id = package(
            "shared",
            "Shared",
            vec![profile("shared", None, "Shared", &["default"])],
        );
        let cards = merge(
            Some(base),
            vec![by_provider_id, into_catalog_id],
            &["base", "plain-ext", "shared"],
            &[],
        );
        assert_eq!(
            view(&cards),
            [
                ("plain-ext", "plain-ext", "Plain", vec!["default"]),
                ("shared", "shared", "Branded", vec!["default"]),
            ]
        );
    }

    #[test]
    fn installed_package_id_takes_over_the_base_profile_even_when_unloaded() {
        let base = || {
            package(
                "base",
                "Base",
                vec![
                    profile("deepseek", Some("deepseek"), "DeepSeek", &["default"]),
                    profile("groq", Some("groq"), "Groq", &["default"]),
                ],
            )
        };
        // `deepseek` is installed but contributes no loaded package.
        let cards = merge(Some(base()), Vec::new(), &["base", "deepseek"], &[]);
        assert_eq!(view(&cards), [("base", "groq", "Groq", vec!["default"])]);

        // A loaded dedicated package whose channel does not match still takes
        // over the whole base profile and keeps its own name.
        let dedicated = package(
            "deepseek",
            "Dedicated DeepSeek",
            vec![profile(
                "deepseek",
                Some("deepseek"),
                "Dedicated Search",
                &["dedicated"],
            )],
        );
        let cards = merge(Some(base()), vec![dedicated], &["base", "deepseek"], &[]);
        assert_eq!(
            view(&cards),
            [
                (
                    "deepseek",
                    "deepseek",
                    "Dedicated Search",
                    vec!["dedicated"]
                ),
                ("base", "groq", "Groq", vec!["default"]),
            ]
        );
    }

    #[test]
    fn retired_base_profiles_are_hidden_and_do_not_lend_their_name() {
        let base = package(
            "base",
            "Base",
            vec![
                profile("old", Some("old"), "Old Name", &["default"]),
                profile("fresh", Some("fresh"), "Fresh", &["default"]),
            ],
        );
        let external = package(
            "old-ext",
            "Old Ext",
            vec![profile("old-ext", Some("old"), "Old Ext", &["default"])],
        );
        let cards = merge(Some(base), vec![external], &["base", "old-ext"], &["old"]);
        assert_eq!(
            view(&cards),
            [
                ("base", "fresh", "Fresh", vec!["default"]),
                ("old-ext", "old-ext", "Old Ext", vec!["default"]),
            ]
        );
    }

    #[test]
    fn removing_the_external_restores_the_untouched_base_card() {
        let external = package(
            "acme-openai",
            "Acme OpenAI",
            vec![profile(
                "acme-openai",
                Some("openai"),
                "Acme Gateway",
                &["default"],
            )],
        );
        let replaced = merge(
            Some(base_openai()),
            vec![external],
            &["base", "acme-openai"],
            &[],
        );
        assert!(
            replaced
                .iter()
                .all(|card| card.descriptor.provider_id != "openai")
        );

        let restored = merge(Some(base_openai()), Vec::new(), &["base"], &[]);
        assert_eq!(
            restored,
            [ProviderMetadata {
                descriptor: base_openai().profiles.remove(0),
                plugin: ProviderPluginSource {
                    id: "base".into(),
                    name: "Stravia Base Providers".into(),
                },
            }]
        );
    }
}
