//! Worker online component management & Preflight Doctor service (CE `engine-audio` only).

use std::time::Duration;

use serde::{Deserialize, Serialize};
use stravia_worker_contract::constants::{COMPONENT_ID_ENGINE_AUDIO, ENGINE_ID_AUDIO_CPP};
use stravia_worker_contract::{
    ComponentDrainMode, ComponentId, ComponentInstall, ComponentInstallSource, ComponentPreflight,
    ComponentPreflightResult, ComponentUninstall, JobId, RequestId, UpstreamCompanionArchive,
};

use super::AdminService;
use super::workers::{WorkerAdminError, map_dispatch_error};
use crate::error::{ResourceBlocker, ResourceInUseError};
use crate::worker::{EngineSpecSourceKind, UpstreamEngineRelease, normalize_arch, normalize_os};

const COMPONENT_PREFLIGHT_TIMEOUT: Duration = Duration::from_secs(30);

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

fn resolve_release_source_for_variant(
    release: &UpstreamEngineRelease,
    os: Option<&str>,
    arch: Option<&str>,
    variant: &str,
) -> Option<ComponentInstallSource> {
    let primary = release.assets.iter().find(|asset| {
        !asset.is_companion
            && asset.variant.as_deref() == Some(variant)
            && os.is_none_or(|o| asset.os.as_deref() == Some(o))
            && arch.is_none_or(|a| asset.arch.as_deref() == Some(a))
    })?;

    let companion = if variant == "cuda" {
        release
            .assets
            .iter()
            .find(|asset| {
                asset.is_companion
                    && os.is_none_or(|o| asset.os.as_deref() == Some(o))
                    && arch.is_none_or(|a| asset.arch.as_deref() == Some(a))
            })
            .map(|c| UpstreamCompanionArchive {
                download_urls: vec![c.download_url.clone()],
                expected_sha256: c.sha256.clone().unwrap_or_default(),
            })
    } else {
        None
    };

    Some(ComponentInstallSource::UpstreamRelease {
        download_urls: vec![primary.download_url.clone()],
        expected_sha256: primary.sha256.clone().unwrap_or_default(),
        companion,
        expected_abi_major: Some(1),
        accelerator_credential: None,
    })
}

impl AdminService {
    fn ensure_component_allowed(&self, component_id: &str) -> anyhow::Result<()> {
        let allowed = self
            .gw
            .worker_engine_upstream_source()
            .allowed_component_ids();
        if !allowed.iter().any(|id| id == component_id) {
            return Err(WorkerAdminError::NotFound {
                code: "component_not_found",
                message: format!("component `{component_id}` is not available on this edition"),
            }
            .into());
        }
        Ok(())
    }

    /// `GET /api/v1/workers/{id}/components`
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
        let allowed = upstream.allowed_component_ids();
        let source_kind = upstream.source_kind();

        let (release, upstream_degraded, upstream_error) =
            match upstream.fetch_release(ENGINE_ID_AUDIO_CPP, None).await {
                Ok(rel) => (Some(rel), false, None),
                Err(err) => {
                    tracing::warn!(
                        worker_id = %worker_id,
                        error = %err,
                        "upstream audio.cpp release lookup failed; degrading gracefully"
                    );
                    (None, true, Some(err.to_string()))
                }
            };

        let mut components = Vec::new();
        for comp_id in allowed {
            if comp_id == COMPONENT_ID_ENGINE_AUDIO {
                let installed_comp = rt_snap.and_then(|rt| {
                    rt.installed_components
                        .iter()
                        .find(|c| c.component_id.as_str() == COMPONENT_ID_ENGINE_AUDIO)
                });
                let installed_engine = rt_snap.and_then(|rt| {
                    rt.installed_engines
                        .iter()
                        .find(|e| e.engine_id.as_str() == ENGINE_ID_AUDIO_CPP)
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

                let variants = variants_for_os_arch(os.as_deref(), arch.as_deref());
                let available_variants = variants
                    .into_iter()
                    .map(|v| {
                        let matched_asset = release.as_ref().and_then(|rel| {
                            rel.assets.iter().find(|a| {
                                !a.is_companion
                                    && a.variant.as_deref() == Some(v)
                                    && os.as_deref().is_none_or(|o| a.os.as_deref() == Some(o))
                                    && arch
                                        .as_deref()
                                        .is_none_or(|ar| a.arch.as_deref() == Some(ar))
                            })
                        });
                        let has_companion = v == "cuda"
                            && release.as_ref().is_some_and(|rel| {
                                rel.assets.iter().any(|a| {
                                    a.is_companion
                                        && os.as_deref().is_none_or(|o| a.os.as_deref() == Some(o))
                                        && arch
                                            .as_deref()
                                            .is_none_or(|ar| a.arch.as_deref() == Some(ar))
                                })
                            });
                        WorkerComponentVariantOption {
                            variant: v.to_owned(),
                            label: variant_label(v).to_owned(),
                            supported: true,
                            download_available: matched_asset.is_some(),
                            size_bytes: matched_asset.and_then(|a| a.size_bytes),
                            has_companion,
                        }
                    })
                    .collect();

                let latest_version = release.as_ref().map(|r| r.tag.clone());
                let update_available = match (&installed_version, &latest_version) {
                    (Some(inst), Some(latest)) => inst != latest,
                    _ => false,
                };
                let active_job_id = runtime
                    .as_ref()
                    .and_then(|rt| rt.active_component_job_ids.first())
                    .map(|id| id.as_str().to_owned());

                components.push(WorkerComponentItem {
                    component_id: COMPONENT_ID_ENGINE_AUDIO.to_owned(),
                    engine_id: Some(ENGINE_ID_AUDIO_CPP.to_owned()),
                    display_name: "audio.cpp Engine".to_owned(),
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
        }

        Ok(WorkerComponentsView {
            worker_id: worker.id,
            os,
            arch,
            source_kind,
            upstream_degraded,
            upstream_error,
            components,
        })
    }

    /// `POST /api/v1/workers/{id}/components/{component_id}/preflight`
    pub async fn preflight_worker_component(
        &self,
        worker_id: &str,
        component_id: &str,
        req: ComponentPreflightApiRequest,
    ) -> anyhow::Result<ComponentPreflightResult> {
        let _ = self.require_worker(worker_id).await?;
        self.ensure_component_allowed(component_id)?;

        let preflight = ComponentPreflight {
            request_id: RequestId::new(stravia_runtime_contract::identifier::new_id()),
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

    /// `POST /api/v1/workers/{id}/components/{component_id}/install`
    pub async fn install_worker_component(
        &self,
        worker_id: &str,
        component_id: &str,
        req: ComponentInstallApiRequest,
    ) -> anyhow::Result<ComponentJobAccepted> {
        let worker = self.require_worker(worker_id).await?;
        self.ensure_component_allowed(component_id)?;

        let runtime = self
            .gw
            .worker_connection_registry()
            .worker_runtime_state(worker_id)
            .await;
        let hardware = runtime
            .as_ref()
            .and_then(|r| r.hardware_snapshot.as_ref())
            .or(worker.hardware_snapshot.as_ref());
        let os = hardware.map(|h| normalize_os(&h.os));
        let arch = hardware.map(|h| normalize_arch(&h.arch));
        let has_gpu = hardware.is_some_and(|h| !h.gpu_devices.is_empty());

        let selected_variant = req.variant.clone().unwrap_or_else(|| {
            pick_default_variant(os.as_deref(), arch.as_deref(), has_gpu).to_owned()
        });
        let drain_mode = req.drain_mode.unwrap_or(ComponentDrainMode::Graceful);

        let (resolved_version, source) = if let Some(explicit_source) = req.source {
            (
                req.version.unwrap_or_else(|| "local".to_owned()),
                explicit_source,
            )
        } else {
            let upstream = self.gw.worker_engine_upstream_source();
            let release = upstream
                .fetch_release(ENGINE_ID_AUDIO_CPP, req.version.as_deref())
                .await
                .map_err(|err| WorkerAdminError::UpstreamUnavailable {
                    code: "upstream_unavailable",
                    message: format!("failed to fetch upstream audio.cpp release: {err}"),
                })?;
            let resolved_source = resolve_release_source_for_variant(
                &release,
                os.as_deref(),
                arch.as_deref(),
                &selected_variant,
            )
            .ok_or_else(|| {
                WorkerAdminError::InvalidInput(format!(
                    "no upstream release asset found for variant `{selected_variant}` (os={:?}, arch={:?}) in release `{}`",
                    os, arch, release.tag
                ))
            })?;
            (release.tag, resolved_source)
        };

        let job_id = stravia_runtime_contract::identifier::new_id();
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

    /// `DELETE /api/v1/workers/{id}/components/{component_id}`
    pub async fn uninstall_worker_component(
        &self,
        worker_id: &str,
        component_id: &str,
        req: ComponentUninstallApiRequest,
    ) -> anyhow::Result<ComponentJobAccepted> {
        let _ = self.require_worker(worker_id).await?;
        self.ensure_component_allowed(component_id)?;

        if !req.force {
            let mut blockers = Vec::new();
            let active_tasks = self
                .gw
                .worker_connection_registry()
                .active_task_ids(worker_id)
                .await;
            for task_id in active_tasks {
                blockers.push(ResourceBlocker::new(
                    "active_task",
                    task_id.as_str(),
                    task_id.as_str(),
                    Some("Active task running on worker".to_owned()),
                ));
            }

            if component_id == COMPONENT_ID_ENGINE_AUDIO {
                let models = self
                    .gw
                    .storage
                    .workers()
                    .list_worker_models(Some(worker_id), Some(ENGINE_ID_AUDIO_CPP))
                    .await?;
                for model in models {
                    let model_blockers = self
                        .gw
                        .storage
                        .workers()
                        .find_worker_model_delete_blockers(
                            worker_id,
                            &model.engine_id,
                            &model.model_id,
                        )
                        .await?;
                    blockers.extend(model_blockers);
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
        let job_id = stravia_runtime_contract::identifier::new_id();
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
