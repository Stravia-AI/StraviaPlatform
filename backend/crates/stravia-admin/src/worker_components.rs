//! Worker online upstream engine management & Preflight Doctor service.

use std::time::Duration;

use serde::{Deserialize, Serialize};
use stravia_worker_contract::llama_builds::{LLAMA_ASSETS, LLAMA_BUILD, LLAMA_RELEASE};
use stravia_worker_contract::{
    AcceleratorBackend, COMPONENT_ID_ENGINE_AUDIO, COMPONENT_ID_ENGINE_LLAMA, ComponentDrainMode,
    ComponentId, ComponentInstall, ComponentInstallSource, ComponentPreflight,
    ComponentPreflightResult, ComponentUninstall, ENGINE_ID_AUDIO_CPP, ENGINE_ID_LLAMA_CPP,
    FEATURE_TEXT_RETRIEVAL, HardwareSnapshot, JobId, RequestId, UpstreamCompanionArchive,
};

use super::AdminService;
use super::workers::{WorkerAdminError, map_dispatch_error};
use stravia_core::error::{ResourceBlocker, ResourceInUseError};
use stravia_worker::{
    EngineSpecSourceKind, UpstreamEngineRelease, UpstreamReleaseAsset, WorkerRuntimeSnapshot,
    normalize_arch, normalize_os,
};

const COMPONENT_PREFLIGHT_TIMEOUT: Duration = Duration::from_secs(30);
const RELEASE_UNAVAILABLE: &str = "Component release information is unavailable.";

/// 唯一的上游引擎与组件映射；签名运行时不能经由此入口安装。
#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) struct Engine {
    pub id: &'static str,
    pub component_id: &'static str,
}

impl Engine {
    pub const AUDIO: Self = Self {
        id: ENGINE_ID_AUDIO_CPP,
        component_id: COMPONENT_ID_ENGINE_AUDIO,
    };
    pub const LLAMA: Self = Self {
        id: ENGINE_ID_LLAMA_CPP,
        component_id: COMPONENT_ID_ENGINE_LLAMA,
    };
    const ALL: [Self; 2] = [Self::AUDIO, Self::LLAMA];

    pub fn supported(self, runtime: Option<&WorkerRuntimeSnapshot>) -> bool {
        self == Self::AUDIO
            || runtime
                .and_then(|rt| rt.negotiated_protocol.as_ref())
                .is_some_and(|p| {
                    p.enabled_features
                        .iter()
                        .any(|f| f == FEATURE_TEXT_RETRIEVAL)
                })
    }

    pub fn require_support(
        self,
        runtime: Option<&WorkerRuntimeSnapshot>,
    ) -> Result<(), WorkerAdminError> {
        if !self.supported(runtime) {
            return Err(WorkerAdminError::Conflict {
                code: "worker_feature_unavailable",
                message: format!(
                    "Connect a worker with text retrieval support to use {}.",
                    self.id
                ),
            });
        }
        Ok(())
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct WorkerComponentVariantOption {
    pub variant: String,
    pub label: String,
    pub supported: bool,
    pub download_available: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub size_bytes: Option<u64>,
    pub has_companion: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct WorkerComponentItem {
    pub component_id: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub engine_id: Option<String>,
    pub display_name: String,
    pub installed: bool,
    pub running: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub installed_version: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub installed_variant: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub abi_version: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub disk_bytes: Option<u64>,
    pub available_variants: Vec<WorkerComponentVariantOption>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub latest_version: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub latest_published_at: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub latest_release_url: Option<String>,
    pub update_available: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub active_job_id: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct WorkerComponentsView {
    pub worker_id: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub os: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub arch: Option<String>,
    pub source_kind: EngineSpecSourceKind,
    pub upstream_degraded: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub upstream_error: Option<String>,
    pub components: Vec<WorkerComponentItem>,
}

#[derive(Debug, Clone, Default, Deserialize)]
pub struct ComponentPreflightApiRequest {
    #[serde(default)]
    pub variant: Option<String>,
    #[serde(default)]
    pub version: Option<String>,
    #[serde(default)]
    pub required_disk_bytes: Option<u64>,
}

#[derive(Debug, Clone, Default, Deserialize)]
pub struct ComponentInstallApiRequest {
    #[serde(default)]
    pub variant: Option<String>,
    #[serde(default)]
    pub version: Option<String>,
    #[serde(default)]
    pub drain_mode: Option<ComponentDrainMode>,
    #[serde(default)]
    pub source: Option<ComponentInstallSource>,
}

#[derive(Debug, Clone, Default, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ComponentUninstallApiRequest {
    #[serde(default)]
    pub force: bool,
    #[serde(default)]
    pub drain_mode: Option<ComponentDrainMode>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ComponentJobAccepted {
    pub job_id: String,
    pub worker_id: String,
    pub component_id: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub version: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub variant: Option<String>,
    pub drain_mode: ComponentDrainMode,
}

fn variants_for_os_arch(os: Option<&str>, arch: Option<&str>) -> Vec<&'static str> {
    match (os, arch) {
        (Some("macos"), Some("arm64")) => vec!["metal", "cpu"],
        (Some("macos"), _) => vec!["cpu"],
        (Some("linux"), _) => vec!["cuda", "vulkan", "cpu"],
        (Some("windows"), _) => vec!["cuda", "vulkan", "cpu"],
        _ => vec!["cuda", "vulkan", "metal", "cpu"],
    }
}

fn variant_label(variant: &str) -> &'static str {
    match variant {
        "cuda" => "CUDA",
        "vulkan" => "Vulkan",
        "metal" => "Metal",
        "cpu" => "CPU",
        _ => "Custom",
    }
}

fn pick_default_variant(os: Option<&str>, arch: Option<&str>, has_gpu: bool) -> &'static str {
    match (os, arch, has_gpu) {
        (Some("macos"), Some("arm64"), _) => "metal",
        (Some("macos"), _, _) => "cpu",
        (_, _, true) => "cuda",
        _ => "cpu",
    }
}

fn parse_major_minor(raw: &str) -> Option<(u32, u32)> {
    let mut parts = raw.trim().split('.');
    let major = parts.next()?.parse::<u32>().ok()?;
    let minor = parts
        .next()
        .and_then(|p| p.parse::<u32>().ok())
        .unwrap_or(0);
    Some((major, minor))
}

fn parse_driver_major(raw: &str) -> Option<u32> {
    raw.trim().split('.').next()?.parse::<u32>().ok()
}

fn host_cuda_driver_major(hardware: Option<&HardwareSnapshot>) -> Option<u32> {
    hardware?
        .gpu_devices
        .iter()
        .filter(|gpu| gpu.backend == AcceleratorBackend::Cuda)
        .filter_map(|gpu| gpu.driver_version.as_deref().and_then(parse_driver_major))
        .max()
}

/// Minimum NVIDIA display driver major version required for a CUDA toolkit `(major, minor)`.
fn min_driver_major_for_cuda(os: Option<&str>, cuda: (u32, u32)) -> u32 {
    let is_windows = os == Some("windows");
    match cuda {
        (13, 3..) => 595,
        (13, 1..=2) => 590,
        (13, 0) => 580,
        (12, 8..=9) => {
            if is_windows {
                572
            } else {
                570
            }
        }
        (12, 6..=7) => 560,
        (12, 4..=5) => 550,
        (12, 0..=3) => 525,
        (major, _) if major >= 14 => 999,
        _ => 0,
    }
}

fn select_release_assets_for_variant<'a>(
    release: &'a UpstreamEngineRelease,
    os: Option<&str>,
    arch: Option<&str>,
    variant: &str,
    cuda_driver_major: Option<u32>,
) -> Option<(&'a UpstreamReleaseAsset, Option<&'a UpstreamReleaseAsset>)> {
    let llama = release.engine_id == ENGINE_ID_LLAMA_CPP;
    if llama && (release.tag != LLAMA_BUILD || os.is_none() || arch.is_none()) {
        return None;
    }
    let candidates: Vec<&'a UpstreamReleaseAsset> = release
        .assets
        .iter()
        .filter(|asset| {
            !asset.is_companion
                && (!llama || asset.certified_llama_asset().is_some())
                && asset.variant.as_deref() == Some(variant)
                && os.is_none_or(|o| asset.os.as_deref() == Some(o))
                && arch.is_none_or(|a| asset.arch.as_deref() == Some(a))
        })
        .collect();
    if candidates.is_empty() {
        return None;
    }

    let primary = if llama && variant == "cuda" {
        // 已认证构建不允许降级到驱动不支持的 CUDA，亦不能猜测配套包。
        let driver = cuda_driver_major?;
        candidates
            .iter()
            .copied()
            .filter_map(|asset| {
                let cuda = parse_major_minor(asset.certified_llama_asset()?.cuda?)?;
                (min_driver_major_for_cuda(os, cuda) <= driver).then_some((cuda, asset))
            })
            .max_by_key(|(cuda, _)| *cuda)?
            .1
    } else if variant == "cuda" {
        if let Some(driver_major) = cuda_driver_major {
            // Prefer highest CUDA toolkit supported by the host NVIDIA driver; if none are known
            // compatible, fall back to the lowest versioned toolkit (broadest compatibility).
            candidates
                .iter()
                .copied()
                .filter(|asset| {
                    asset
                        .cuda_version()
                        .and_then(|v| parse_major_minor(&v))
                        .is_none_or(|cuda| min_driver_major_for_cuda(os, cuda) <= driver_major)
                })
                .max_by_key(|asset| {
                    asset
                        .cuda_version()
                        .and_then(|v| parse_major_minor(&v))
                        .unwrap_or((0, 0))
                })
                .or_else(|| {
                    candidates.iter().copied().min_by_key(|asset| {
                        asset
                            .cuda_version()
                            .and_then(|v| parse_major_minor(&v))
                            .unwrap_or((u32::MAX, u32::MAX))
                    })
                })?
        } else {
            // Without host driver metadata, prefer the lowest versioned CUDA toolkit (broadest
            // driver compatibility) before unversioned assets.
            candidates.iter().copied().min_by_key(|asset| {
                asset
                    .cuda_version()
                    .and_then(|v| parse_major_minor(&v))
                    .unwrap_or((u32::MAX, u32::MAX))
            })?
        }
    } else {
        // Prefer `-portable` builds (runtime CPU ISA dispatch) over runner-specific builds.
        candidates
            .iter()
            .copied()
            .find(|asset| asset.is_portable())
            .unwrap_or(candidates[0])
    };

    let companion = if variant == "cuda" {
        let primary_cuda_ver = primary.cuda_version();
        let companions: Vec<&'a UpstreamReleaseAsset> = release
            .assets
            .iter()
            .filter(|asset| {
                asset.is_companion
                    && (!llama
                        || (asset.certified_llama_asset().is_some()
                            && asset.variant == primary.variant))
                    && os.is_none_or(|o| asset.os.as_deref() == Some(o))
                    && arch.is_none_or(|a| asset.arch.as_deref() == Some(a))
            })
            .collect();
        match primary_cuda_ver.as_deref() {
            Some(ver) => companions
                .iter()
                .copied()
                .find(|c| c.cuda_version().as_deref() == Some(ver)),
            None => companions
                .iter()
                .copied()
                .find(|c| c.cuda_version().is_none())
                .or_else(|| companions.first().copied()),
        }
    } else {
        None
    };

    if llama
        && companion.is_none()
        && LLAMA_ASSETS.iter().any(|a| {
            a.companion
                && Some(a.os) == os
                && Some(a.arch) == arch
                && a.variant == variant
                && a.cuda == primary.certified_llama_asset().and_then(|p| p.cuda)
        })
    {
        return None;
    }
    Some((primary, companion))
}

fn release_source(
    primary: &UpstreamReleaseAsset,
    companion_asset: Option<&UpstreamReleaseAsset>,
) -> ComponentInstallSource {
    let companion = companion_asset.map(|c| UpstreamCompanionArchive {
        download_urls: vec![c.download_url.clone()],
        expected_sha256: c.sha256.clone().unwrap_or_default(),
    });

    ComponentInstallSource::UpstreamRelease {
        download_urls: vec![primary.download_url.clone()],
        expected_sha256: primary.sha256.clone().unwrap_or_default(),
        companion,
        // Defer ABI major verification to the worker's compiled libaudiocpp binding major.
        expected_abi_major: None,
        accelerator_credential: None,
    }
}

fn package_size(
    primary: &UpstreamReleaseAsset,
    companion: Option<&UpstreamReleaseAsset>,
) -> Option<u64> {
    match (primary.size_bytes, companion.and_then(|c| c.size_bytes)) {
        (Some(p), Some(c)) => Some(p.saturating_add(c)),
        (p, c) => p.or(c),
    }
}

impl AdminService {
    fn allowed_engines(&self) -> impl Iterator<Item = Engine> + use<> {
        let allowed = self
            .gw
            .worker_engine_upstream_source()
            .allowed_component_ids();
        Engine::ALL
            .into_iter()
            .filter(move |engine| allowed.iter().any(|id| id == engine.component_id))
    }

    pub fn worker_component_ids(&self) -> impl Iterator<Item = &'static str> + use<> {
        self.allowed_engines().map(|engine| engine.component_id)
    }

    pub(super) fn model_engine(&self, id: &str) -> Result<Engine, WorkerAdminError> {
        self.allowed_engines().find(|e| e.id == id).ok_or_else(|| {
            WorkerAdminError::InvalidInput("Select an available engine using engine_id.".to_owned())
        })
    }

    fn component_engine(&self, component_id: &str) -> Result<Engine, WorkerAdminError> {
        self.allowed_engines()
            .find(|e| e.component_id == component_id)
            .ok_or_else(|| WorkerAdminError::NotFound {
                code: "component_not_found",
                message: format!("component `{component_id}` is not available on this edition"),
            })
    }

    /// `GET /api/v1/workers/{worker_id}/components`
    pub async fn list_worker_components(
        &self,
        worker_id: &str,
    ) -> anyhow::Result<WorkerComponentsView> {
        let worker = self.require_worker(worker_id).await?;
        let runtime = self
            .gw
            .worker_connection_registry()
            .worker_runtime_state(worker_id)
            .await;

        let hardware = runtime
            .as_ref()
            .and_then(|r| r.hardware_snapshot.as_ref())
            .or(worker.hardware_snapshot.as_ref());
        let rt_snap = runtime
            .as_ref()
            .and_then(|r| r.runtime_snapshot.as_ref())
            .or(worker.runtime_snapshot.as_ref());

        let os = hardware.map(|h| normalize_os(&h.os));
        let arch = hardware.map(|h| normalize_arch(&h.arch));

        let upstream = self.gw.worker_engine_upstream_source();
        let source_kind = upstream.source_kind();
        let mut upstream_error = None;
        let mut components = Vec::new();
        for engine in self.allowed_engines() {
            let release = match upstream.fetch_release(engine.id, None).await {
                Ok(rel) if rel.engine_id == engine.id => Some(rel),
                Ok(_) => {
                    tracing::warn!(
                        worker_id,
                        engine_id = engine.id,
                        "unexpected upstream release engine"
                    );
                    upstream_error = Some(RELEASE_UNAVAILABLE.to_owned());
                    None
                }
                Err(err) => {
                    tracing::warn!(worker_id, engine_id = engine.id, error = %err, "upstream release lookup failed");
                    upstream_error = Some(RELEASE_UNAVAILABLE.to_owned());
                    None
                }
            };
            let installed_comp = rt_snap.and_then(|rt| {
                rt.installed_components
                    .iter()
                    .find(|c| c.component_id.as_str() == engine.component_id)
            });
            let installed_engine = rt_snap.and_then(|rt| {
                rt.installed_engines
                    .iter()
                    .find(|e| e.engine_id.as_str() == engine.id)
            });

            let installed = installed_comp.is_some() || installed_engine.is_some();
            let running = installed_comp.is_some_and(|c| c.active)
                || (installed_comp.is_none() && installed_engine.is_some());
            let installed_version = installed_engine
                .map(|e| e.version.clone())
                .or_else(|| installed_comp.map(|c| c.version.clone()));
            let installed_variant = installed_engine
                .map(|e| e.variant.clone())
                .or_else(|| installed_comp.and_then(|c| c.variant.clone()));
            let abi_version = installed_engine.and_then(|e| e.abi_version.clone());
            let disk_bytes = installed_engine
                .and_then(|e| e.disk_bytes)
                .or_else(|| installed_comp.and_then(|c| c.disk_bytes));

            let cuda_driver_major = host_cuda_driver_major(hardware);
            let variants = variants_for_os_arch(os.as_deref(), arch.as_deref());
            let available_variants: Vec<_> = variants
                .into_iter()
                .filter_map(|v| {
                    let matched = release.as_ref().and_then(|rel| {
                        select_release_assets_for_variant(
                            rel,
                            os.as_deref(),
                            arch.as_deref(),
                            v,
                            cuda_driver_major,
                        )
                    });
                    if engine == Engine::LLAMA
                        && (matched.is_none()
                            || !engine.supported(runtime.as_ref())
                            || (v != "cpu"
                                && !hardware.is_some_and(|h| {
                                    h.gpu_devices.iter().any(|g| g.backend.as_str() == v)
                                })))
                    {
                        return None;
                    }
                    let size_bytes = matched.and_then(|(p, c)| package_size(p, c));
                    let has_companion = matched.is_some_and(|(_, c)| c.is_some());
                    Some(WorkerComponentVariantOption {
                        variant: v.to_owned(),
                        label: variant_label(v).to_owned(),
                        supported: true,
                        download_available: matched.is_some(),
                        size_bytes,
                        has_companion,
                    })
                })
                .collect();

            let release = release.filter(|_| !available_variants.is_empty());
            let latest_version = release.as_ref().map(|r| r.tag.clone());
            let update_available = match (&installed_version, &latest_version) {
                (Some(inst), Some(latest)) => inst != latest,
                _ => false,
            };
            let active_job_id = runtime
                .as_ref()
                .and_then(|rt| {
                    rt.active_component_jobs
                        .iter()
                        .find(|(id, _)| id.as_str() == engine.component_id)
                })
                .map(|(_, id)| id.as_str().to_owned());

            components.push(WorkerComponentItem {
                component_id: engine.component_id.to_owned(),
                engine_id: Some(engine.id.to_owned()),
                display_name: format!("{} Engine", engine.id),
                installed,
                running,
                installed_version,
                installed_variant,
                abi_version,
                disk_bytes,
                available_variants,
                latest_version,
                latest_published_at: release.as_ref().and_then(|r| r.published_at.clone()),
                latest_release_url: release.as_ref().and_then(|r| r.html_url.clone()),
                update_available,
                active_job_id,
            });
        }

        Ok(WorkerComponentsView {
            worker_id: worker.id,
            os,
            arch,
            source_kind,
            upstream_degraded: upstream_error.is_some(),
            upstream_error,
            components,
        })
    }

    async fn resolve_engine_package(
        &self,
        engine: Engine,
        hardware: Option<&HardwareSnapshot>,
        variant: &str,
        version: Option<String>,
        source: Option<ComponentInstallSource>,
    ) -> anyhow::Result<(String, ComponentInstallSource, Option<u64>)> {
        if engine == Engine::AUDIO
            && let Some(source) = source
        {
            return Ok((version.unwrap_or_else(|| "local".to_owned()), source, None));
        }
        let os = hardware.map(|h| normalize_os(&h.os));
        let arch = hardware.map(|h| normalize_arch(&h.arch));
        if engine == Engine::LLAMA {
            if !matches!(version.as_deref(), None | Some(LLAMA_BUILD | LLAMA_RELEASE)) {
                return Err(WorkerAdminError::InvalidInput(format!(
                    "Select llama.cpp {LLAMA_RELEASE} ({LLAMA_BUILD})."
                ))
                .into());
            }
            if variant != "cpu"
                && !hardware
                    .is_some_and(|h| h.gpu_devices.iter().any(|g| g.backend.as_str() == variant))
            {
                return Err(WorkerAdminError::InvalidInput(format!(
                    "No {variant} device reported by this worker."
                ))
                .into());
            }
        }
        let release = if matches!(
            source,
            Some(ComponentInstallSource::LocalOfflinePath { .. })
        ) {
            // 离线导入不查询网络；由平台填入官方摘要，由节点校验实际归档。
            UpstreamEngineRelease::llama_cpp(version.as_deref())?
        } else {
            self.gw
                .worker_engine_upstream_source()
                .fetch_release(engine.id, version.as_deref())
                .await
                .map_err(|err| {
                    tracing::warn!(engine_id=engine.id, error=%err,"component release lookup failed");
                    WorkerAdminError::UpstreamUnavailable {
                        code: "upstream_unavailable",
                        message: RELEASE_UNAVAILABLE.into(),
                    }
                })?
        };
        if release.engine_id != engine.id {
            return Err(WorkerAdminError::UpstreamUnavailable {
                code: "upstream_unavailable",
                message: RELEASE_UNAVAILABLE.into(),
            }
            .into());
        }
        let (primary, companion) = select_release_assets_for_variant(
            &release,
            os.as_deref(),
            arch.as_deref(),
            variant,
            host_cuda_driver_major(hardware),
        )
        .ok_or_else(|| {
            WorkerAdminError::InvalidInput(format!(
                "No compatible {} {} archive for {variant} on {}/{}.",
                engine.id,
                release.tag,
                os.as_deref().unwrap_or("unknown"),
                arch.as_deref().unwrap_or("unknown")
            ))
        })?;
        let size = package_size(primary, companion);
        let resolved = match source {
            None => release_source(primary, companion),
            Some(ComponentInstallSource::LocalOfflinePath {
                path,
                expected_sha256,
                signature_path: None,
            }) if !path.trim().is_empty()
                && companion.is_none()
                && (expected_sha256.is_none() || expected_sha256 == primary.sha256) =>
            {
                ComponentInstallSource::LocalOfflinePath {
                    path,
                    expected_sha256: primary.sha256.clone(),
                    signature_path: None,
                }
            }
            Some(explicit) if explicit == release_source(primary, companion) => explicit,
            Some(_) => {
                return Err(WorkerAdminError::InvalidInput(
                    "Use the verified llama.cpp release or a matching offline archive.".to_owned(),
                )
                .into());
            }
        };
        Ok((
            release.tag,
            resolved,
            size.map(|bytes| bytes.saturating_mul(2)),
        ))
    }

    /// `POST /api/v1/workers/{worker_id}/components/{component_id}/preflight`
    pub async fn preflight_worker_component(
        &self,
        worker_id: &str,
        component_id: &str,
        req: ComponentPreflightApiRequest,
    ) -> anyhow::Result<ComponentPreflightResult> {
        let worker = self.require_worker(worker_id).await?;
        let engine = self.component_engine(component_id)?;
        let mut req = req;
        if engine == Engine::LLAMA {
            let runtime = self
                .gw
                .worker_connection_registry()
                .worker_runtime_state(worker_id)
                .await;
            engine.require_support(runtime.as_ref())?;
            let hardware = runtime
                .as_ref()
                .and_then(|rt| rt.hardware_snapshot.as_ref())
                .or(worker.hardware_snapshot.as_ref());
            let variant = req.variant.get_or_insert_with(|| "cpu".to_owned());
            let (version, _, disk) = self
                .resolve_engine_package(engine, hardware, variant, req.version, None)
                .await?;
            req.version = Some(version);
            req.required_disk_bytes = req.required_disk_bytes.max(disk);
        }
        self.run_component_preflight(worker_id, component_id, req)
            .await
    }

    async fn run_component_preflight(
        &self,
        worker_id: &str,
        component_id: &str,
        req: ComponentPreflightApiRequest,
    ) -> anyhow::Result<ComponentPreflightResult> {
        let preflight = ComponentPreflight {
            request_id: RequestId::new(stravia_runtime_contract::identifier::new_type_id(
                stravia_runtime_contract::identifier::prefix::REQ,
            )),
            component_id: ComponentId::new(component_id.to_owned()),
            variant: req.variant,
            version: req.version,
            required_disk_bytes: req.required_disk_bytes,
        };
        self.gw
            .worker_connection_registry()
            .component_preflight(worker_id, preflight, COMPONENT_PREFLIGHT_TIMEOUT)
            .await
            .map_err(map_dispatch_error)
    }

    /// `POST /api/v1/workers/{worker_id}/components/{component_id}/install`
    pub async fn install_worker_component(
        &self,
        worker_id: &str,
        component_id: &str,
        req: ComponentInstallApiRequest,
    ) -> anyhow::Result<ComponentJobAccepted> {
        let worker = self.require_worker(worker_id).await?;
        let engine = self.component_engine(component_id)?;

        let runtime = self
            .gw
            .worker_connection_registry()
            .worker_runtime_state(worker_id)
            .await;
        let hardware = runtime
            .as_ref()
            .and_then(|r| r.hardware_snapshot.as_ref())
            .or(worker.hardware_snapshot.as_ref());
        engine.require_support(runtime.as_ref())?;
        let selected_variant = req.variant.unwrap_or_else(|| {
            if engine == Engine::LLAMA {
                return "cpu".to_owned();
            }
            let os = hardware.map(|h| normalize_os(&h.os));
            let arch = hardware.map(|h| normalize_arch(&h.arch));
            let has_gpu = hardware.is_some_and(|h| !h.gpu_devices.is_empty());
            pick_default_variant(os.as_deref(), arch.as_deref(), has_gpu).to_owned()
        });
        let drain_mode = req.drain_mode.unwrap_or(ComponentDrainMode::Graceful);
        let (resolved_version, source, required_disk_bytes) = self
            .resolve_engine_package(engine, hardware, &selected_variant, req.version, req.source)
            .await?;
        if engine == Engine::LLAMA {
            // 安装入口本身必须预检，不能信任客户端此前拿到的结果。
            let report = self
                .run_component_preflight(
                    worker_id,
                    component_id,
                    ComponentPreflightApiRequest {
                        variant: Some(selected_variant.clone()),
                        version: Some(resolved_version.clone()),
                        required_disk_bytes,
                    },
                )
                .await?;
            if !report.passed
                || report.component_id.as_str() != component_id
                || required_disk_bytes.is_some_and(|min| report.available_disk_bytes < min)
                || !hardware.is_some_and(|hw| {
                    normalize_os(&hw.os) == normalize_os(&report.os)
                        && normalize_arch(&hw.arch) == normalize_arch(&report.arch)
                })
            {
                return Err(WorkerAdminError::PreconditionRequired {
                    code: "component_preflight_failed",
                    message: "Resolve the worker preflight issues before installing llama.cpp."
                        .to_owned(),
                    params: serde_json::json!({"passed":report.passed,"available_disk_bytes":report.available_disk_bytes}),
                }
                .into());
            }
        }

        let job_id = stravia_runtime_contract::identifier::new_type_id(
            stravia_runtime_contract::identifier::prefix::JOB,
        );
        let install = ComponentInstall {
            job_id: JobId::new(job_id.clone()),
            component_id: ComponentId::new(component_id.to_owned()),
            version: resolved_version.clone(),
            variant: Some(selected_variant.clone()),
            source,
            drain_mode,
        };

        let _handle = self
            .gw
            .worker_connection_registry()
            .component_install(worker_id, install)
            .await
            .map_err(map_dispatch_error)?;

        Ok(ComponentJobAccepted {
            job_id,
            worker_id: worker_id.to_owned(),
            component_id: component_id.to_owned(),
            version: Some(resolved_version),
            variant: Some(selected_variant),
            drain_mode,
        })
    }

    /// `DELETE /api/v1/workers/{worker_id}/components/{component_id}`
    pub async fn uninstall_worker_component(
        &self,
        worker_id: &str,
        component_id: &str,
        req: ComponentUninstallApiRequest,
    ) -> anyhow::Result<ComponentJobAccepted> {
        self.require_worker(worker_id).await?;
        let engine = self.component_engine(component_id)?;
        let runtime = self
            .gw
            .worker_connection_registry()
            .worker_runtime_state(worker_id)
            .await;
        engine.require_support(runtime.as_ref())?;

        if !req.force {
            let mut blockers = Vec::new();
            if let Some(rt) = runtime.as_ref() {
                for task_id in &rt.active_task_ids {
                    // 旧节点和重连对账期间，缺少可证实的任务归属时仍阻止普通卸载。
                    if rt
                        .active_engine_tasks
                        .iter()
                        .any(|(owner, id)| id == task_id && owner.as_str() != engine.id)
                    {
                        continue;
                    }
                    blockers.push(ResourceBlocker::new(
                        "active_task",
                        task_id.as_str(),
                        task_id.as_str(),
                        Some("Active task running on worker".to_owned()),
                    ));
                }
            }
            // 直接查路由，不依赖模型当前是否仍在节点库存中；禁用目标也算引用。
            for route in self.gw.storage.routes().list().await? {
                if route.targets.iter().any(|target| {
                    target.destination.as_worker().is_some_and(|(wid, eid, _)| {
                        wid.as_str() == worker_id && eid.as_str() == engine.id
                    })
                }) {
                    blockers.push(ResourceBlocker::new(
                        "route",
                        route.model_id.as_str(),
                        route.model_id.as_str(),
                        Some(format!("worker={worker_id}, engine={}", engine.id)),
                    ));
                }
            }
            if !blockers.is_empty() {
                return Err(ResourceInUseError::new(
                    format!(
                        "Cannot uninstall component `{component_id}` while active tasks or routes depend on it; pass force=true to drain and uninstall."
                    ),
                    blockers,
                )
                .into());
            }
        }

        let drain_mode = req.drain_mode.unwrap_or(if req.force {
            ComponentDrainMode::Force
        } else {
            ComponentDrainMode::Graceful
        });
        let job_id = stravia_runtime_contract::identifier::new_type_id(
            stravia_runtime_contract::identifier::prefix::JOB,
        );
        let uninstall = ComponentUninstall {
            job_id: JobId::new(job_id.clone()),
            component_id: ComponentId::new(component_id.to_owned()),
            drain_mode,
        };
        let _handle = self
            .gw
            .worker_connection_registry()
            .component_uninstall(worker_id, uninstall)
            .await
            .map_err(map_dispatch_error)?;

        Ok(ComponentJobAccepted {
            job_id,
            worker_id: worker_id.to_owned(),
            component_id: component_id.to_owned(),
            version: None,
            variant: None,
            drain_mode,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use stravia_worker::parse_audio_cpp_asset_name;

    fn make_asset(name: &str, size_bytes: u64) -> UpstreamReleaseAsset {
        let parsed = parse_audio_cpp_asset_name(name).expect("valid asset name");
        UpstreamReleaseAsset {
            name: name.to_owned(),
            download_url: format!("https://example.invalid/{name}"),
            sha256: Some(format!("sha-{name}")),
            size_bytes: Some(size_bytes),
            os: Some(parsed.os),
            arch: Some(parsed.arch),
            variant: parsed.variant,
            is_companion: parsed.is_companion,
        }
    }

    fn v097_sample_release() -> UpstreamEngineRelease {
        UpstreamEngineRelease {
            engine_id: ENGINE_ID_AUDIO_CPP.to_owned(),
            tag: "v0.9.7".to_owned(),
            published_at: None,
            html_url: None,
            source_kind: EngineSpecSourceKind::GithubUpstream,
            assets: vec![
                make_asset("audio-v0.9.7-lib-ubuntu-x64-cpu.tar.gz", 10_000_000),
                make_asset(
                    "audio-v0.9.7-lib-ubuntu-x64-cpu-portable.tar.gz",
                    12_000_000,
                ),
                make_asset("audio-v0.9.7-lib-ubuntu-x64-cuda12.8.tar.gz", 200_000_000),
                make_asset("audio-v0.9.7-lib-ubuntu-x64-cuda13.3.tar.gz", 210_000_000),
                make_asset(
                    "audio-v0.9.7-cudart-ubuntu-x64-cuda12.8.tar.gz",
                    780_000_000,
                ),
                make_asset(
                    "audio-v0.9.7-cudart-ubuntu-x64-cuda13.3.tar.gz",
                    810_000_000,
                ),
                make_asset("audio-v0.9.7-lib-ubuntu-x64-vulkan.tar.gz", 15_000_000),
                make_asset(
                    "audio-v0.9.7-lib-ubuntu-x64-vulkan-portable.tar.gz",
                    16_000_000,
                ),
            ],
        }
    }

    #[test]
    fn selects_driver_compatible_cuda_toolkit_and_matching_companion() {
        let rel = v097_sample_release();

        // Driver 580 supports CUDA 12.8 (needs >= 570) but not CUDA 13.3 (needs >= 595).
        let (p580, c580) = select_release_assets_for_variant(
            &rel,
            Some("linux"),
            Some("x86_64"),
            "cuda",
            Some(580),
        )
        .expect("cuda asset must match");
        assert_eq!(p580.name, "audio-v0.9.7-lib-ubuntu-x64-cuda12.8.tar.gz");
        assert_eq!(
            c580.expect("matching cudart").name,
            "audio-v0.9.7-cudart-ubuntu-x64-cuda12.8.tar.gz"
        );

        // Driver 600 supports CUDA 13.3 and pairs it with the 13.3 companion.
        let (p600, c600) = select_release_assets_for_variant(
            &rel,
            Some("linux"),
            Some("x86_64"),
            "cuda",
            Some(600),
        )
        .expect("cuda asset must match");
        assert_eq!(p600.name, "audio-v0.9.7-lib-ubuntu-x64-cuda13.3.tar.gz");
        assert_eq!(
            c600.expect("matching cudart").name,
            "audio-v0.9.7-cudart-ubuntu-x64-cuda13.3.tar.gz"
        );

        // Unknown driver prefers broadest compatibility (cuda12.8).
        let (p_none, c_none) =
            select_release_assets_for_variant(&rel, Some("linux"), Some("x86_64"), "cuda", None)
                .expect("cuda asset must match");
        assert_eq!(p_none.name, "audio-v0.9.7-lib-ubuntu-x64-cuda12.8.tar.gz");
        assert_eq!(
            c_none.expect("matching cudart").name,
            "audio-v0.9.7-cudart-ubuntu-x64-cuda12.8.tar.gz"
        );
    }

    #[test]
    fn prefers_portable_cpu_and_vulkan_and_defers_abi_major_to_worker() {
        let rel = v097_sample_release();
        let (cpu, cpu_comp) =
            select_release_assets_for_variant(&rel, Some("linux"), Some("x86_64"), "cpu", None)
                .expect("cpu asset must match");
        assert_eq!(cpu.name, "audio-v0.9.7-lib-ubuntu-x64-cpu-portable.tar.gz");
        assert!(cpu_comp.is_none());

        let (vk, _) =
            select_release_assets_for_variant(&rel, Some("linux"), Some("x86_64"), "vulkan", None)
                .expect("vulkan asset must match");
        assert_eq!(
            vk.name,
            "audio-v0.9.7-lib-ubuntu-x64-vulkan-portable.tar.gz"
        );

        let (primary, companion) = select_release_assets_for_variant(
            &rel,
            Some("linux"),
            Some("x86_64"),
            "cuda",
            Some(580),
        )
        .expect("resolved source");
        match release_source(primary, companion) {
            ComponentInstallSource::UpstreamRelease {
                download_urls,
                companion,
                expected_abi_major,
                ..
            } => {
                assert_eq!(
                    download_urls,
                    vec!["https://example.invalid/audio-v0.9.7-lib-ubuntu-x64-cuda12.8.tar.gz"]
                );
                assert_eq!(
                    companion.expect("companion").download_urls,
                    vec!["https://example.invalid/audio-v0.9.7-cudart-ubuntu-x64-cuda12.8.tar.gz"]
                );
                assert_eq!(expected_abi_major, None);
            }
            other => panic!("expected UpstreamRelease, got {other:?}"),
        }
    }
}
