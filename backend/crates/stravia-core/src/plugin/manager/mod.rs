use std::collections::{BTreeSet, HashMap};
use std::path::PathBuf;
use std::sync::Arc;
#[allow(unused_imports)]
use std::time::{Duration, Instant};

use bytes::Bytes;
use parking_lot::RwLock;
use semver::Version;
#[allow(unused_imports)]
use sha2::{Digest, Sha256};
use stravia_vendor_runtime::{LoadedPlugin, VendorRuntime};
use stravia_vendor_sdk::{VendorDescriptor, VendorKind};
use tokio::sync::Mutex;

#[allow(unused_imports)]
use crate::Gateway;

use super::artifacts::PluginArtifacts;
use super::builtin::{BundledPlugins, CompileCache, record_admission};
use super::lifecycle::{VendorOperation, VendorOperationTracker, WritePermit};
use super::network::shape::ShapeRegistry;
use super::store::{InstalledPlugin, PluginStore};
use super::types::*;

mod catalog;
mod impact;
mod install;
mod sync;

#[cfg(test)]
mod tests;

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

    fn with_component(&self, component: LoadedPlugin) -> Self {
        Self {
            component,
            shapes: Arc::clone(&self.shapes),
            vendor_profile_json: Arc::new(parking_lot::Mutex::new(HashMap::new())),
        }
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

pub struct VendorPlugins {
    pub(crate) runtime: VendorRuntime,
    pub store: PluginStore,
    operations: VendorOperationTracker,
    entries: RwLock<HashMap<String, Entry>>,
    bundled: Arc<BundledPlugins>,
    shapes: Arc<ShapeRegistry>,
    artifacts: Option<PluginArtifacts>,
    pending: Mutex<HashMap<String, install::Pending>>,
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
                            artifacts
                                .store(&record.digest, bundle.component_bytes().await?)
                                .await
                        }
                        .await;
                        if let Err(error) = backfill {
                            tracing::warn!(vendor_id = %record.vendor_id, %error,
                                "builtin plugin artifact backfill failed; using embedded component");
                        }
                    }
                    Ok(bundle.loaded.clone())
                }
                _ => match &artifacts {
                    Some(artifacts) if !artifacts.is_available(&record.digest).await => {
                        let error =
                            anyhow::anyhow!("plugin artifact is missing or has an invalid size");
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

fn descriptor_icon_svg(descriptor: &VendorDescriptor) -> Option<String> {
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

fn recorded_descriptor(record: &InstalledPlugin) -> Option<VendorDescriptor> {
    match serde_json::from_str(&record.descriptor) {
        Ok(descriptor) => Some(descriptor),
        Err(_) => {
            tracing::warn!(vendor_id = %record.vendor_id, "stored vendor descriptor is invalid");
            None
        }
    }
}
