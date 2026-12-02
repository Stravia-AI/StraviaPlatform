//! Worker installed model operations, zero-catalog discovery, sanitized Model Card,
//! instance-wide license gate, local import/GC, and persistent model download queue APIs.

use std::collections::{HashMap, HashSet};
use std::time::Duration;

use serde::{Deserialize, Serialize};
use stravia_worker_contract::constants::{COMPONENT_ID_ENGINE_AUDIO, ENGINE_ID_AUDIO_CPP};
use stravia_worker_contract::{
    AcceleratorBackend, FileChecksum, HardwareSnapshot, HubGatedCredential, HubKind,
    HubRepoSummary, HubResolveOutcome, HubResolveQuery, HubResolveRequest, JobId, MirrorCandidate,
    MirrorPreference, ModelDeleteRequest, ModelDownloadFile, ModelImportLocalRequest,
    ModelImportLocalResponse, ModelInstallState, ModelLicenseClass, ModelProbeLocalRequest,
    ModelProbeLocalResponse, ModelSourceKind, ModelSourceMetadata, RequestId, RuntimeSnapshot,
    StorageGcRequest, StorageGcResponse, WorkerEngineId, WorkerModelId,
};

use super::AdminService;
use super::workers::{WorkerAdminError, WorkerModelInventoryItem, map_dispatch_error};
use crate::error::{ResourceBlocker, ResourceInUseError};
use crate::worker::{
    CreateWorkerModelDownloadJob, EngineSpecSourceKind, PersistedDownloadRequestSpec,
    ReportedWorkerModel, TransitionDownloadJob, UpdateWorkerModelOperations,
    UpsertWorkerEngineSpecCache, WorkerDispatchError, WorkerDownloadJobStage,
    WorkerDownloadJobStatus, WorkerModelDownloadJobRecord, WorkerModelLicenseAcceptanceRecord,
    WorkerModelSelectionPolicy, get_hub_credential_secret, get_hub_credential_summaries,
    official_hosts_for_hub, parse_hub_url_or_repo_id, sanitize_model_card_markdown,
};

const MODEL_RPC_TIMEOUT: Duration = Duration::from_secs(30);
const MODEL_IMPORT_GC_TIMEOUT: Duration = Duration::from_secs(60);
const DEFAULT_ARENA_OVERHEAD_BYTES: u64 = 256 * 1024 * 1024; // 256 MiB fallback

// ── 4-Tier Hardware Fit Estimation ──

/// Deterministic 4-tier hardware fit classification for a model on a specific worker node.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum HardwareFitTier {
    Recommended,
    Compatible,
    InsufficientMemory,
    EngineUnavailable,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct HardwareFitEstimate {
    pub tier: HardwareFitTier,
    pub estimated_vram_bytes: u64,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub available_memory_bytes: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub active_backend: Option<String>,
    pub reason: String,
}

/// Deterministic VRAM/memory estimation formula:
/// `est_vram ≈ weight_bytes * 1.25 + arena_overhead`
pub fn compute_estimated_vram_bytes(weight_bytes: u64, arena_overhead_bytes: Option<u64>) -> u64 {
    let scaled = ((weight_bytes as f64) * 1.25).ceil() as u64;
    let overhead = arena_overhead_bytes.unwrap_or(DEFAULT_ARENA_OVERHEAD_BYTES);
    scaled.saturating_add(overhead)
}

/// Estimate 4-tier hardware fit for a model on a worker given its `HardwareSnapshot` and `RuntimeSnapshot`.
pub fn estimate_hardware_fit(
    weight_bytes: u64,
    arena_overhead_bytes: Option<u64>,
    hardware: Option<&HardwareSnapshot>,
    runtime: Option<&RuntimeSnapshot>,
) -> HardwareFitEstimate {
    let estimated_vram_bytes = compute_estimated_vram_bytes(weight_bytes, arena_overhead_bytes);

    let installed_audio_engine = runtime.and_then(|rt| {
        rt.installed_engines
            .iter()
            .find(|e| e.engine_id.as_str() == ENGINE_ID_AUDIO_CPP)
    });
    let has_engine_component = runtime.is_some_and(|rt| {
        rt.installed_components
            .iter()
            .any(|c| c.component_id.as_str() == COMPONENT_ID_ENGINE_AUDIO && c.active)
    });

    if installed_audio_engine.is_none() && !has_engine_component {
        return HardwareFitEstimate {
            tier: HardwareFitTier::EngineUnavailable,
            estimated_vram_bytes,
            available_memory_bytes: None,
            active_backend: None,
            reason: "audio.cpp engine runtime is not installed on this worker".to_owned(),
        };
    }

    let Some(hw) = hardware else {
        return HardwareFitEstimate {
            tier: HardwareFitTier::Compatible,
            estimated_vram_bytes,
            available_memory_bytes: None,
            active_backend: installed_audio_engine.map(|e| e.variant.clone()),
            reason: "worker hardware snapshot not yet reported".to_owned(),
        };
    };

    let engine_variant = installed_audio_engine
        .map(|e| e.variant.to_ascii_lowercase())
        .unwrap_or_else(|| "cpu".to_owned());
    let engine_uses_gpu = installed_audio_engine.is_some_and(|e| {
        matches!(
            e.variant.to_ascii_lowercase().as_str(),
            "cuda" | "vulkan" | "metal"
        ) || e.supported_backends.iter().any(|b| {
            matches!(
                b,
                AcceleratorBackend::Cuda | AcceleratorBackend::Vulkan | AcceleratorBackend::Metal
            )
        })
    }) && !hw.gpu_devices.is_empty();

    if engine_uses_gpu {
        let max_gpu_vram = hw
            .gpu_devices
            .iter()
            .map(|g| g.total_vram_bytes)
            .max()
            .unwrap_or(0);
        // Apple Silicon Metal uses unified memory if GPU VRAM isn't reported separately.
        let capacity = if engine_variant == "metal" && max_gpu_vram == 0 {
            hw.total_memory_bytes
        } else {
            max_gpu_vram
        };

        if capacity > 0 && estimated_vram_bytes.saturating_mul(100) <= capacity.saturating_mul(85) {
            return HardwareFitEstimate {
                tier: HardwareFitTier::Recommended,
                estimated_vram_bytes,
                available_memory_bytes: Some(capacity),
                active_backend: Some(engine_variant),
                reason: "accelerated backend ready with ample VRAM headroom".to_owned(),
            };
        }
        if capacity > 0 && estimated_vram_bytes <= capacity {
            return HardwareFitEstimate {
                tier: HardwareFitTier::Compatible,
                estimated_vram_bytes,
                available_memory_bytes: Some(capacity),
                active_backend: Some(engine_variant),
                reason: "fits within GPU VRAM with tight headroom".to_owned(),
            };
        }
        return HardwareFitEstimate {
            tier: HardwareFitTier::InsufficientMemory,
            estimated_vram_bytes,
            available_memory_bytes: Some(capacity),
            active_backend: Some(engine_variant),
            reason: "estimated VRAM exceeds available GPU memory".to_owned(),
        };
    }

    // CPU-only backend: compare against host RAM.
    let ram_capacity = hw.total_memory_bytes;
    if ram_capacity > 0
        && estimated_vram_bytes.saturating_mul(100) <= ram_capacity.saturating_mul(85)
    {
        HardwareFitEstimate {
            tier: HardwareFitTier::Compatible,
            estimated_vram_bytes,
            available_memory_bytes: Some(ram_capacity),
            active_backend: Some("cpu".to_owned()),
            reason: "CPU backend supported within system RAM (slower than GPU)".to_owned(),
        }
    } else {
        HardwareFitEstimate {
            tier: HardwareFitTier::InsufficientMemory,
            estimated_vram_bytes,
            available_memory_bytes: Some(ram_capacity),
            active_backend: Some("cpu".to_owned()),
            reason: "estimated memory exceeds available host RAM".to_owned(),
        }
    }
}

// ── Installed Model Operations DTOs ──

#[derive(Debug, Clone, Default, Deserialize)]
pub struct UpdateWorkerModelRequest {
    #[serde(default)]
    pub selection_policy: Option<String>,
    #[serde(default, deserialize_with = "deserialize_optional_nullable")]
    pub display_name: Option<Option<String>>,
    #[serde(default)]
    pub defaults_json: Option<serde_json::Value>,
    #[serde(default, deserialize_with = "deserialize_optional_nullable")]
    pub cost_config_json: Option<Option<serde_json::Value>>,
}

fn deserialize_optional_nullable<'de, T, D>(deserializer: D) -> Result<Option<Option<T>>, D::Error>
where
    T: Deserialize<'de>,
    D: serde::Deserializer<'de>,
{
    Ok(Some(Option::<T>::deserialize(deserializer)?))
}

#[derive(Debug, Clone, Default, Deserialize)]
pub struct DeleteWorkerModelQuery {
    #[serde(default)]
    pub run_gc: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct WorkerModelDeleteResult {
    pub deleted: bool,
    pub reclaimed_bytes: u64,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ModelUpdateChangedFile {
    pub path: String,
    pub size_bytes: u64,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub checksum: Option<FileChecksum>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ModelCheckUpdateResponse {
    pub has_update: bool,
    pub net_download_bytes: u64,
    pub changed_files: Vec<ModelUpdateChangedFile>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub current_revision: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub remote_revision: Option<String>,
}

#[derive(Debug, Clone, Deserialize)]
pub struct ProbeLocalModelsApiRequest {
    pub path: String,
    #[serde(default)]
    pub engine_id: Option<String>,
}

#[derive(Debug, Clone, Deserialize)]
pub struct ImportLocalModelsApiRequest {
    pub engine_id: String,
    pub worker_model_id: String,
    #[serde(default)]
    pub source_paths: Vec<String>,
    #[serde(default = "default_true")]
    pub copy_into_pool: bool,
}

#[derive(Debug, Clone, Default, Deserialize)]
pub struct StorageGcApiRequest {
    #[serde(default)]
    pub dry_run: bool,
    #[serde(default)]
    pub prune_stale_staging: bool,
}

fn default_true() -> bool {
    true
}

// ── Discovery, Hub Resolve, Model Card & License Acceptance DTOs ──

#[derive(Debug, Clone, Default, Deserialize)]
pub struct WorkerModelDiscoverQuery {
    #[serde(default)]
    pub task: Option<String>,
    #[serde(default)]
    pub language: Option<String>,
    #[serde(default)]
    pub streaming: Option<bool>,
    #[serde(default)]
    pub fit: Option<HardwareFitTier>,
    #[serde(default)]
    pub refresh: Option<bool>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DiscoverModelPackage {
    pub package_id: String,
    pub worker_model_id: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub label: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub quant: Option<String>,
    pub weight_bytes: u64,
    pub hardware_fit: HardwareFitEstimate,
    #[serde(default)]
    pub files: Vec<serde_json::Value>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DiscoverModelItem {
    pub family: String,
    pub display_name: String,
    pub description: String,
    pub engine_id: String,
    pub tasks: Vec<String>,
    pub languages: Vec<String>,
    pub supports_streaming: bool,
    pub builtin_voices: Vec<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub default_voice: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub source_repo: Option<String>,
    pub model_source_key: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub license_id: Option<String>,
    pub license_class: ModelLicenseClass,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub license_url: Option<String>,
    pub gated: bool,
    pub license_accepted: bool,
    pub hardware_fit: HardwareFitEstimate,
    pub packages: Vec<DiscoverModelPackage>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct WorkerModelDiscoverResponse {
    pub worker_id: String,
    pub engine_id: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub engine_tag: Option<String>,
    pub source_kind: EngineSpecSourceKind,
    pub source_degraded: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub degraded_reason: Option<String>,
    pub items: Vec<DiscoverModelItem>,
}

#[derive(Debug, Clone, Default, Deserialize)]
pub struct HubResolveApiRequest {
    #[serde(default)]
    pub hub: Option<HubKind>,
    #[serde(default)]
    pub query: Option<String>,
    #[serde(default)]
    pub repo_id: Option<String>,
    #[serde(default)]
    pub revision: Option<String>,
    #[serde(default)]
    pub endpoint_base_url: Option<String>,
    #[serde(default)]
    pub include_readme: Option<bool>,
    #[serde(default)]
    pub delegate_to_worker: Option<bool>,
    #[serde(default)]
    pub limit: Option<u32>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct HubResolvedVariant {
    pub filename: String,
    pub size_bytes: u64,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub checksum: Option<FileChecksum>,
    pub hardware_fit: HardwareFitEstimate,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct HubResolvedRepoView {
    pub hub: HubKind,
    pub repo_id: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub revision: Option<String>,
    pub model_source_key: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub license_id: Option<String>,
    pub license_class: ModelLicenseClass,
    pub gated: bool,
    pub license_accepted: bool,
    pub gated_token_configured: bool,
    pub tags: Vec<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub downloads: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub likes: Option<u64>,
    pub files: Vec<stravia_worker_contract::HubFileEntry>,
    pub variants: Vec<HubResolvedVariant>,
    pub hardware_fit: HardwareFitEstimate,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct HubResolveApiResponse {
    pub hub: HubKind,
    pub delegated_to_worker: bool,
    pub repos: Vec<HubResolvedRepoView>,
}

#[derive(Debug, Clone, Deserialize)]
pub struct ModelCardApiRequest {
    #[serde(default)]
    pub hub: Option<HubKind>,
    pub repo_id: String,
    #[serde(default)]
    pub revision: Option<String>,
    #[serde(default)]
    pub engine_family: Option<String>,
    #[serde(default)]
    pub endpoint_base_url: Option<String>,
    #[serde(default)]
    pub delegate_to_worker: Option<bool>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ModelCardApiResponse {
    pub hub: HubKind,
    pub repo_id: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub revision: Option<String>,
    pub model_source_key: String,
    pub sanitized_markdown: String,
    pub blocked_external_images: usize,
    pub stripped_html_tags: usize,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub license_id: Option<String>,
    pub license_class: ModelLicenseClass,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub license_url: Option<String>,
    pub gated: bool,
    pub license_accepted: bool,
    pub gated_token_configured: bool,
    pub tasks: Vec<String>,
    pub languages: Vec<String>,
    pub supports_streaming: bool,
    pub builtin_voices: Vec<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub default_voice: Option<String>,
    pub variants: Vec<HubResolvedVariant>,
    pub hardware_fit: HardwareFitEstimate,
}

#[derive(Debug, Clone, Deserialize)]
pub struct RecordLicenseAcceptanceRequest {
    pub model_source_key: String,
    pub license_id: String,
    #[serde(default)]
    pub accepted_by: Option<String>,
}

// ── Download Queue DTOs ──

#[derive(Debug, Clone, Deserialize)]
pub struct EnqueueModelDownloadRequest {
    pub engine_id: String,
    pub worker_model_id: String,
    #[serde(default)]
    pub files: Vec<ModelDownloadFile>,
    #[serde(default)]
    pub source_metadata: Option<ModelSourceMetadata>,
    #[serde(default)]
    pub model_source_key: Option<String>,
    #[serde(default)]
    pub license_id: Option<String>,
    #[serde(default)]
    pub license_class: Option<ModelLicenseClass>,
    #[serde(default)]
    pub license_url: Option<String>,
    #[serde(default)]
    pub gated: Option<bool>,
    #[serde(default)]
    pub private_repo: Option<bool>,
    #[serde(default)]
    pub hub: Option<HubKind>,
    #[serde(default)]
    pub mirror_preference: Option<MirrorPreference>,
    #[serde(default)]
    pub concurrency: Option<u32>,
    #[serde(default)]
    pub max_download_bytes_per_sec: Option<u64>,
}

// ── Helpers ──

fn classify_license_str(
    commercial_use: Option<&str>,
    license_id: Option<&str>,
) -> ModelLicenseClass {
    if let Some(comm) = commercial_use {
        match comm.trim().to_ascii_lowercase().as_str() {
            "yes" | "allowed" | "commercial_allowed" => {
                return ModelLicenseClass::CommercialAllowed;
            }
            "no" | "non_commercial" | "non-commercial" => return ModelLicenseClass::NonCommercial,
            "conditional" => return ModelLicenseClass::Conditional,
            "unclear" => return ModelLicenseClass::Unclear,
            _ => {}
        }
    }
    if let Some(id) = license_id {
        let lower = id.trim().to_ascii_lowercase();
        if lower.contains("nc")
            || lower.contains("noncommercial")
            || lower.contains("non-commercial")
        {
            return ModelLicenseClass::NonCommercial;
        }
        if matches!(
            lower.as_str(),
            "mit"
                | "apache-2.0"
                | "apache 2.0"
                | "bsd-2-clause"
                | "bsd-3-clause"
                | "isc"
                | "cc0-1.0"
                | "cc-by-4.0"
                | "unlicense"
        ) {
            return ModelLicenseClass::CommercialAllowed;
        }
        if lower.contains("llama") || lower.contains("qwen") || lower.contains("rail") {
            return ModelLicenseClass::Conditional;
        }
        if !lower.is_empty() {
            return ModelLicenseClass::Unclear;
        }
    }
    ModelLicenseClass::Unclear
}

fn license_requires_acceptance(license_class: ModelLicenseClass, gated: bool) -> bool {
    gated || !matches!(license_class, ModelLicenseClass::CommercialAllowed)
}

fn is_weight_file(path: &str) -> bool {
    let lower = path.to_ascii_lowercase();
    lower.ends_with(".gguf") || lower.ends_with(".safetensors") || lower.ends_with(".bin")
}

fn normalize_task_filter(raw: &str) -> &'static str {
    match raw.trim().to_ascii_lowercase().as_str() {
        "tts" | "speech" | "audio_speech" => "tts",
        "asr" | "stt" | "transcription" | "audio_transcription" => "asr",
        _ => "",
    }
}

fn extract_str_array(val: Option<&serde_json::Value>) -> Vec<String> {
    val.and_then(|v| v.as_array())
        .map(|arr| {
            arr.iter()
                .filter_map(|item| item.as_str().map(ToOwned::to_owned))
                .collect()
        })
        .unwrap_or_default()
}

fn build_candidate_mirrors(
    hub: HubKind,
    repo_id: Option<&str>,
    settings: &crate::worker::WorkerDownloadSettings,
) -> Vec<MirrorCandidate> {
    let mut mirrors = Vec::new();
    match hub {
        HubKind::HuggingFace => {
            for (idx, mirror_url) in settings.hf_mirrors.iter().enumerate() {
                if !mirror_url.trim().is_empty() {
                    mirrors.push(MirrorCandidate {
                        name: format!("hf-mirror-{}", idx + 1),
                        base_url: mirror_url.trim().to_owned(),
                        official: false,
                        mapped_repo_id: None,
                    });
                }
            }
            if let Some(repo) = repo_id
                && let Some(ms_repo) = settings.modelscope_repo_mappings.get(repo)
            {
                mirrors.push(MirrorCandidate {
                    name: "modelscope-mirror".to_owned(),
                    base_url: "https://modelscope.cn".to_owned(),
                    official: false,
                    mapped_repo_id: Some(ms_repo.clone()),
                });
            }
            mirrors.push(MirrorCandidate {
                name: "huggingface-official".to_owned(),
                base_url: "https://huggingface.co".to_owned(),
                official: true,
                mapped_repo_id: None,
            });
        }
        HubKind::ModelScope => {
            mirrors.push(MirrorCandidate {
                name: "modelscope-official".to_owned(),
                base_url: "https://modelscope.cn".to_owned(),
                official: true,
                mapped_repo_id: None,
            });
        }
        HubKind::Custom => {}
    }
    mirrors
}

impl AdminService {
    // ── Installed Model Operations ──

    /// `PUT /api/v1/workers/{id}/models/{engine_id}/{model_id}`
    pub async fn update_worker_model(
        &self,
        worker_id: &str,
        engine_id: &str,
        model_id: &str,
        req: UpdateWorkerModelRequest,
    ) -> anyhow::Result<WorkerModelInventoryItem> {
        let _ = self.require_worker(worker_id).await?;

        let selection_policy = match req.selection_policy.as_deref() {
            None => None,
            Some("auto") => Some(WorkerModelSelectionPolicy::Auto),
            Some("force_disabled") => Some(WorkerModelSelectionPolicy::ForceDisabled),
            Some("force_enabled") => {
                return Err(WorkerAdminError::InvalidInput(
                    "selection_policy `force_enabled` is forbidden; only `auto` or `force_disabled` are allowed"
                        .to_owned(),
                )
                .into());
            }
            Some(other) => {
                return Err(WorkerAdminError::InvalidInput(format!(
                    "invalid selection_policy `{other}`; expected `auto` or `force_disabled`"
                ))
                .into());
            }
        };

        if let Some(defaults) = &req.defaults_json
            && !defaults.is_object()
        {
            return Err(WorkerAdminError::InvalidInput(
                "defaults_json must be a JSON object".to_owned(),
            )
            .into());
        }

        let now_ms = chrono::Utc::now().timestamp_millis();
        let updated = self
            .gw
            .storage
            .workers()
            .update_worker_model_operations(
                worker_id,
                engine_id,
                model_id,
                UpdateWorkerModelOperations {
                    selection_policy,
                    display_name: req.display_name,
                    defaults_json: req.defaults_json,
                    cost_config_json: req.cost_config_json,
                },
                now_ms,
            )
            .await?
            .ok_or_else(|| WorkerAdminError::NotFound {
                code: "worker_model_not_found",
                message: format!(
                    "model `{engine_id}/{model_id}` not found on worker `{worker_id}`"
                ),
            })?;

        let list = self.list_worker_models(worker_id).await?;
        list.into_iter()
            .find(|item| item.engine_id == updated.engine_id && item.model_id == updated.model_id)
            .ok_or_else(|| {
                WorkerAdminError::NotFound {
                    code: "worker_model_not_found",
                    message: format!(
                        "model `{engine_id}/{model_id}` not found on worker `{worker_id}`"
                    ),
                }
                .into()
            })
    }

    /// `DELETE /api/v1/workers/{id}/models/{engine_id}/{model_id}`
    pub async fn delete_worker_model(
        &self,
        worker_id: &str,
        engine_id: &str,
        model_id: &str,
        run_gc: bool,
    ) -> anyhow::Result<WorkerModelDeleteResult> {
        let _ = self.require_worker(worker_id).await?;
        let workers = self.gw.storage.workers();

        let existing = workers
            .get_worker_model(worker_id, engine_id, model_id)
            .await?
            .ok_or_else(|| WorkerAdminError::NotFound {
                code: "worker_model_not_found",
                message: format!(
                    "model `{engine_id}/{model_id}` not found on worker `{worker_id}`"
                ),
            })?;

        // Check ALL route targets (enabled or disabled) referencing this model.
        let blockers = workers
            .find_worker_model_delete_blockers(worker_id, engine_id, model_id)
            .await?;
        if !blockers.is_empty() {
            return Err(ResourceInUseError::new(
                format!(
                    "Cannot uninstall model `{engine_id}/{model_id}` while still referenced by routes."
                ),
                blockers,
            )
            .into());
        }

        let resp = self
            .gw
            .worker_connection_registry()
            .delete_model(
                worker_id,
                ModelDeleteRequest {
                    request_id: RequestId::new(stravia_runtime_contract::identifier::new_id()),
                    engine_id: WorkerEngineId::new(engine_id.to_owned()),
                    worker_model_id: WorkerModelId::new(model_id.to_owned()),
                    run_gc,
                },
                MODEL_RPC_TIMEOUT,
            )
            .await
            .map_err(map_dispatch_error)?;

        if let Some(err) = resp.error {
            return Err(WorkerAdminError::Conflict {
                code: "model_delete_failed",
                message: err.message,
            }
            .into());
        }
        if !resp.deleted {
            return Err(WorkerAdminError::Conflict {
                code: "model_delete_failed",
                message: format!("worker refused to delete model `{engine_id}/{model_id}`"),
            }
            .into());
        }

        // Mark this model snapshot `unavailable` while preserving operational overrides and all other models.
        let all_models = workers.list_worker_models(Some(worker_id), None).await?;
        let now_ms = chrono::Utc::now().timestamp_millis();
        let updated_reported: Vec<ReportedWorkerModel> = all_models
            .into_iter()
            .map(|m| {
                let is_target =
                    m.engine_id == existing.engine_id && m.model_id == existing.model_id;
                ReportedWorkerModel {
                    engine_id: m.engine_id,
                    model_id: m.model_id,
                    install_state: if is_target {
                        ModelInstallState::Unavailable
                    } else {
                        m.install_state
                    },
                    capabilities: m.capabilities,
                    source: m.source,
                    disk_bytes: if is_target { 0 } else { m.disk_bytes },
                    last_reported_at: now_ms,
                }
            })
            .collect();
        let _ = workers
            .sync_worker_models(worker_id, &updated_reported, now_ms)
            .await?;

        Ok(WorkerModelDeleteResult {
            deleted: true,
            reclaimed_bytes: resp.reclaimed_bytes,
        })
    }

    /// `POST /api/v1/workers/{id}/models/{engine_id}/{model_id}/check-update`
    pub async fn check_worker_model_update(
        &self,
        worker_id: &str,
        engine_id: &str,
        model_id: &str,
    ) -> anyhow::Result<ModelCheckUpdateResponse> {
        let _ = self.require_worker(worker_id).await?;
        let model = self
            .gw
            .storage
            .workers()
            .get_worker_model(worker_id, engine_id, model_id)
            .await?
            .ok_or_else(|| WorkerAdminError::NotFound {
                code: "worker_model_not_found",
                message: format!(
                    "model `{engine_id}/{model_id}` not found on worker `{worker_id}`"
                ),
            })?;

        let source = model.source.as_ref().ok_or_else(|| {
            WorkerAdminError::InvalidInput(
                "model has no remote source metadata; cannot check for updates".to_owned(),
            )
        })?;
        let repo_id = source.source_repo.as_deref().ok_or_else(|| {
            WorkerAdminError::InvalidInput(
                "model has no source_repo; cannot check for updates".to_owned(),
            )
        })?;
        let hub = match source.source_kind {
            ModelSourceKind::ModelScope => HubKind::ModelScope,
            _ => HubKind::HuggingFace,
        };

        let (repos, _delegated) = self
            .resolve_hub_with_fallback(
                worker_id,
                hub,
                None,
                HubResolveQuery::InspectRepo {
                    repo_id: repo_id.to_owned(),
                    revision: None,
                    include_readme: false,
                },
                false,
                source.gated,
            )
            .await?;

        let repo =
            repos
                .into_iter()
                .next()
                .ok_or_else(|| WorkerAdminError::UpstreamUnavailable {
                    code: "hub_repo_not_found",
                    message: format!("remote repository `{repo_id}` not found"),
                })?;

        // Extract installed file checksums and local content-addressed blob hashes from capabilities.extra.
        let mut installed_by_path: HashMap<String, String> = HashMap::new();
        let mut local_blob_hashes: HashSet<String> = HashSet::new();
        if let Some(extra) = model.capabilities.extra.as_ref() {
            if let Some(files) = extra.get("installed_files").and_then(|v| v.as_array()) {
                for f in files {
                    let path = f.get("path").and_then(|v| v.as_str());
                    let hash = f
                        .get("sha256")
                        .or_else(|| f.get("oid"))
                        .and_then(|v| v.as_str());
                    if let (Some(p), Some(h)) = (path, hash) {
                        installed_by_path.insert(p.to_owned(), h.to_owned());
                        local_blob_hashes.insert(h.to_owned());
                    }
                }
            }
            if let Some(blobs) = extra.get("local_blob_sha256s").and_then(|v| v.as_array()) {
                for b in blobs {
                    if let Some(h) = b.as_str() {
                        local_blob_hashes.insert(h.to_owned());
                    }
                }
            }
        }
        if let Some(digest) = source.manifest_digest.as_deref() {
            local_blob_hashes.insert(digest.to_owned());
        }

        let mut changed_files = Vec::new();
        let mut net_download_bytes = 0u64;
        for file in &repo.files {
            let remote_hash = match file.checksum.as_ref() {
                Some(FileChecksum::Sha256 { sha256 }) => Some(sha256.as_str()),
                Some(FileChecksum::GitBlobSha1 { oid, .. }) => Some(oid.as_str()),
                None => None,
            };

            let already_present = match remote_hash {
                Some(h) => {
                    installed_by_path.get(&file.path).map(String::as_str) == Some(h)
                        || local_blob_hashes.contains(h)
                }
                None => false,
            };

            if !already_present {
                net_download_bytes = net_download_bytes.saturating_add(file.size_bytes);
                changed_files.push(ModelUpdateChangedFile {
                    path: file.path.clone(),
                    size_bytes: file.size_bytes,
                    checksum: file.checksum.clone(),
                });
            }
        }

        let revision_changed = match (source.source_revision.as_deref(), repo.revision.as_deref()) {
            (Some(cur), Some(rem)) => cur != rem,
            _ => false,
        };
        let has_update = !changed_files.is_empty() || revision_changed;

        Ok(ModelCheckUpdateResponse {
            has_update,
            net_download_bytes,
            changed_files,
            current_revision: source.source_revision.clone(),
            remote_revision: repo.revision,
        })
    }

    /// `POST /api/v1/workers/{id}/models/probe-local`
    pub async fn probe_local_worker_models(
        &self,
        worker_id: &str,
        req: ProbeLocalModelsApiRequest,
    ) -> anyhow::Result<ModelProbeLocalResponse> {
        let _ = self.require_worker(worker_id).await?;
        let path = req.path.trim();
        if path.is_empty() {
            return Err(WorkerAdminError::InvalidInput("path must not be empty".to_owned()).into());
        }
        self.gw
            .worker_connection_registry()
            .probe_local_models(
                worker_id,
                ModelProbeLocalRequest {
                    request_id: RequestId::new(stravia_runtime_contract::identifier::new_id()),
                    path: path.to_owned(),
                    engine_id: req.engine_id.map(WorkerEngineId::new),
                },
                MODEL_RPC_TIMEOUT,
            )
            .await
            .map_err(map_dispatch_error)
    }

    /// `POST /api/v1/workers/{id}/models/import-local`
    pub async fn import_local_worker_models(
        &self,
        worker_id: &str,
        req: ImportLocalModelsApiRequest,
    ) -> anyhow::Result<ModelImportLocalResponse> {
        let _ = self.require_worker(worker_id).await?;
        if req.engine_id.trim().is_empty() || req.worker_model_id.trim().is_empty() {
            return Err(WorkerAdminError::InvalidInput(
                "engine_id and worker_model_id must not be empty".to_owned(),
            )
            .into());
        }
        if req.source_paths.is_empty() {
            return Err(WorkerAdminError::InvalidInput(
                "source_paths must contain at least one path".to_owned(),
            )
            .into());
        }

        let resp = self
            .gw
            .worker_connection_registry()
            .import_local_models(
                worker_id,
                ModelImportLocalRequest {
                    request_id: RequestId::new(stravia_runtime_contract::identifier::new_id()),
                    engine_id: WorkerEngineId::new(req.engine_id.trim().to_owned()),
                    worker_model_id: WorkerModelId::new(req.worker_model_id.trim().to_owned()),
                    source_paths: req.source_paths,
                    copy_into_pool: req.copy_into_pool,
                },
                MODEL_IMPORT_GC_TIMEOUT,
            )
            .await
            .map_err(map_dispatch_error)?;

        if let Some(snapshot) = resp.model.as_ref() {
            let workers = self.gw.storage.workers();
            let now_ms = chrono::Utc::now().timestamp_millis();
            let existing = workers.list_worker_models(Some(worker_id), None).await?;
            let mut reported: Vec<ReportedWorkerModel> = existing
                .into_iter()
                .filter(|m| {
                    !(m.engine_id == snapshot.engine_id.as_str()
                        && m.model_id == snapshot.model_id.as_str())
                })
                .map(|m| ReportedWorkerModel {
                    engine_id: m.engine_id,
                    model_id: m.model_id,
                    install_state: m.install_state,
                    capabilities: m.capabilities,
                    source: m.source,
                    disk_bytes: m.disk_bytes,
                    last_reported_at: m.last_reported_at,
                })
                .collect();
            reported.push(ReportedWorkerModel {
                engine_id: snapshot.engine_id.as_str().to_owned(),
                model_id: snapshot.model_id.as_str().to_owned(),
                install_state: snapshot.install_state,
                capabilities: snapshot.capabilities.clone(),
                source: snapshot.source.clone(),
                disk_bytes: snapshot.disk_bytes,
                last_reported_at: now_ms,
            });
            let _ = workers
                .sync_worker_models(worker_id, &reported, now_ms)
                .await?;
        }

        Ok(resp)
    }

    /// `POST /api/v1/workers/{id}/storage/gc`
    pub async fn gc_worker_storage(
        &self,
        worker_id: &str,
        req: StorageGcApiRequest,
    ) -> anyhow::Result<StorageGcResponse> {
        let _ = self.require_worker(worker_id).await?;
        self.gw
            .worker_connection_registry()
            .storage_gc(
                worker_id,
                StorageGcRequest {
                    request_id: RequestId::new(stravia_runtime_contract::identifier::new_id()),
                    dry_run: req.dry_run,
                    prune_stale_staging: req.prune_stale_staging,
                },
                MODEL_IMPORT_GC_TIMEOUT,
            )
            .await
            .map_err(map_dispatch_error)
    }

    // ── Zero-Official-Catalog Discovery, Hub Resolve, Model Card & License Gate ──

    /// `GET /api/v1/workers/{id}/models/discover`
    pub async fn discover_worker_models(
        &self,
        worker_id: &str,
        query: WorkerModelDiscoverQuery,
    ) -> anyhow::Result<WorkerModelDiscoverResponse> {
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

        let installed_tag = rt_snap.and_then(|rt| {
            rt.installed_engines
                .iter()
                .find(|e| e.engine_id.as_str() == ENGINE_ID_AUDIO_CPP)
                .map(|e| e.version.clone())
        });

        let upstream = self.gw.worker_engine_upstream_source();
        let workers_store = self.gw.storage.workers();
        let force_refresh = query.refresh.unwrap_or(false);

        let mut source_degraded = false;
        let mut degraded_reason: Option<String> = None;

        // Determine target tag: installed tag, else latest upstream release tag, else latest cache.
        let target_tag = match installed_tag {
            Some(tag) => Some(tag),
            None => match upstream.fetch_release(ENGINE_ID_AUDIO_CPP, None).await {
                Ok(rel) => Some(rel.tag),
                Err(err) => {
                    source_degraded = true;
                    degraded_reason = Some(err.to_string());
                    workers_store
                        .get_latest_engine_spec_cache(ENGINE_ID_AUDIO_CPP)
                        .await?
                        .map(|c| c.engine_tag)
                }
            },
        };

        let cache_record = if let Some(tag) = &target_tag {
            let existing = workers_store
                .get_engine_spec_cache(ENGINE_ID_AUDIO_CPP, tag)
                .await?;
            if existing.is_none() || force_refresh {
                let if_none_match = existing.as_ref().and_then(|c| c.etag.as_deref());
                match upstream
                    .fetch_engine_specs(ENGINE_ID_AUDIO_CPP, tag, if_none_match)
                    .await
                {
                    Ok(Some(bundle)) => {
                        let now_ms = chrono::Utc::now().timestamp_millis();
                        let saved = workers_store
                            .upsert_engine_spec_cache(UpsertWorkerEngineSpecCache {
                                engine_id: bundle.engine_id,
                                engine_tag: bundle.engine_tag,
                                specs_json: bundle.specs_json,
                                licenses_json: bundle.licenses_json,
                                etag: bundle.etag,
                                source_kind: bundle.source_kind,
                                fetched_at: now_ms,
                            })
                            .await?;
                        Some(saved)
                    }
                    Ok(None) => existing, // HTTP 304 Not Modified
                    Err(err) => {
                        tracing::warn!(
                            worker_id = %worker_id,
                            engine_tag = %tag,
                            error = %err,
                            "upstream engine specs fetch failed; degrading gracefully"
                        );
                        source_degraded = true;
                        degraded_reason = Some(err.to_string());
                        if existing.is_some() {
                            existing
                        } else {
                            workers_store
                                .get_latest_engine_spec_cache(ENGINE_ID_AUDIO_CPP)
                                .await?
                        }
                    }
                }
            } else {
                existing
            }
        } else {
            None
        };

        let acceptances = workers_store.list_model_license_acceptances(None).await?;
        let accepted_pairs: HashSet<(String, String)> = acceptances
            .into_iter()
            .map(|a| (a.model_source_key, a.license_id))
            .collect();

        let source_kind = cache_record
            .as_ref()
            .map(|c| c.source_kind)
            .unwrap_or_else(|| upstream.source_kind());

        let mut items = Vec::new();
        if let Some(cache) = cache_record.as_ref() {
            let specs_array = cache.specs_json.as_array().cloned().unwrap_or_default();
            let licenses_obj = cache.licenses_json.as_object();

            for spec in specs_array {
                let family = spec
                    .get("family")
                    .or_else(|| spec.get("id"))
                    .and_then(|v| v.as_str())
                    .unwrap_or_default()
                    .to_owned();
                if family.is_empty() {
                    continue;
                }
                let tasks: Vec<String> = extract_str_array(spec.get("tasks"))
                    .into_iter()
                    .map(|t| {
                        let norm = normalize_task_filter(&t);
                        if norm.is_empty() {
                            t.to_ascii_lowercase()
                        } else {
                            norm.to_owned()
                        }
                    })
                    .collect();
                // Only surface `tts` / `asr` families.
                if !tasks.iter().any(|t| t == "tts" || t == "asr") {
                    continue;
                }

                let display_name = spec
                    .get("display_name")
                    .and_then(|v| v.as_str())
                    .unwrap_or(&family)
                    .to_owned();
                let description = spec
                    .get("description")
                    .and_then(|v| v.as_str())
                    .unwrap_or_default()
                    .to_owned();
                let languages = extract_str_array(spec.get("languages"));
                let modes = extract_str_array(spec.get("modes"));
                let supports_streaming = spec
                    .get("supports_streaming")
                    .and_then(|v| v.as_bool())
                    .unwrap_or_else(|| {
                        modes.iter().any(|m| {
                            m.eq_ignore_ascii_case("streaming") || m.eq_ignore_ascii_case("stream")
                        })
                    });
                let builtin_voices = extract_str_array(
                    spec.pointer("/ui/builtin_voices")
                        .or_else(|| spec.get("builtin_voices")),
                );
                let default_voice = spec
                    .pointer("/ui/default_voice")
                    .or_else(|| spec.get("default_voice"))
                    .and_then(|v| v.as_str())
                    .map(ToOwned::to_owned);
                let source_repo = spec
                    .get("source_repo")
                    .or_else(|| spec.get("repo_id"))
                    .and_then(|v| v.as_str())
                    .map(ToOwned::to_owned);
                let arena_overhead_bytes = spec
                    .get("graph_arena_mb")
                    .or_else(|| spec.get("arena_mb"))
                    .and_then(|v| v.as_u64())
                    .map(|mb| mb.saturating_mul(1024 * 1024));

                let lic_entry = licenses_obj.and_then(|m| m.get(&family.to_ascii_lowercase()));
                let license_id = lic_entry
                    .and_then(|e| e.get("license_id"))
                    .and_then(|v| v.as_str())
                    .or_else(|| spec.get("license").and_then(|v| v.as_str()))
                    .map(ToOwned::to_owned);
                let commercial_str = lic_entry
                    .and_then(|e| e.get("commercial_use"))
                    .and_then(|v| v.as_str());
                let license_url = lic_entry
                    .and_then(|e| e.get("license_url"))
                    .and_then(|v| v.as_str())
                    .map(ToOwned::to_owned);
                let license_class = classify_license_str(commercial_str, license_id.as_deref());
                let gated = spec.get("gated").and_then(|v| v.as_bool()).unwrap_or(false);
                let model_source_key = source_repo
                    .clone()
                    .unwrap_or_else(|| format!("audiocpp/{family}"));
                let license_accepted = !license_requires_acceptance(license_class, gated)
                    || license_id.as_ref().is_some_and(|lid| {
                        accepted_pairs.contains(&(model_source_key.clone(), lid.clone()))
                    });

                let mut packages = Vec::new();
                if let Some(raw_pkgs) = spec.get("packages").and_then(|v| v.as_array()) {
                    for pkg in raw_pkgs {
                        let pkg_id = pkg
                            .get("id")
                            .or_else(|| pkg.get("package_id"))
                            .and_then(|v| v.as_str())
                            .unwrap_or_default();
                        if pkg_id.is_empty() {
                            continue;
                        }
                        let weight_bytes = pkg
                            .get("weight_bytes")
                            .or_else(|| pkg.get("size_bytes"))
                            .and_then(|v| v.as_u64())
                            .unwrap_or(0);
                        let pkg_arena = pkg
                            .get("arena_mb")
                            .and_then(|v| v.as_u64())
                            .map(|mb| mb.saturating_mul(1024 * 1024))
                            .or(arena_overhead_bytes);
                        let fit = estimate_hardware_fit(weight_bytes, pkg_arena, hardware, rt_snap);
                        packages.push(DiscoverModelPackage {
                            package_id: pkg_id.to_owned(),
                            worker_model_id: format!("audiocpp/{pkg_id}"),
                            label: pkg
                                .get("label")
                                .and_then(|v| v.as_str())
                                .map(ToOwned::to_owned),
                            quant: pkg
                                .get("quant")
                                .and_then(|v| v.as_str())
                                .map(ToOwned::to_owned),
                            weight_bytes,
                            hardware_fit: fit,
                            files: pkg
                                .get("files")
                                .and_then(|v| v.as_array())
                                .cloned()
                                .unwrap_or_default(),
                        });
                    }
                }

                let best_fit = packages
                    .iter()
                    .min_by_key(|p| fit_rank(p.hardware_fit.tier))
                    .map(|p| p.hardware_fit.clone())
                    .unwrap_or_else(|| {
                        let fallback_weight = spec
                            .get("weight_bytes")
                            .and_then(|v| v.as_u64())
                            .unwrap_or(0);
                        estimate_hardware_fit(
                            fallback_weight,
                            arena_overhead_bytes,
                            hardware,
                            rt_snap,
                        )
                    });

                // Apply query filters.
                if let Some(task_q) = &query.task {
                    let norm_q = normalize_task_filter(task_q);
                    if !norm_q.is_empty() && !tasks.iter().any(|t| t == norm_q) {
                        continue;
                    }
                }
                if let Some(lang_q) = &query.language {
                    let needle = lang_q.trim().to_ascii_lowercase();
                    if !needle.is_empty()
                        && !languages.iter().any(|l| l.to_ascii_lowercase() == needle)
                    {
                        continue;
                    }
                }
                if let Some(streaming_q) = query.streaming
                    && supports_streaming != streaming_q
                {
                    continue;
                }
                if let Some(fit_q) = query.fit
                    && best_fit.tier != fit_q
                {
                    continue;
                }

                items.push(DiscoverModelItem {
                    family,
                    display_name,
                    description,
                    engine_id: ENGINE_ID_AUDIO_CPP.to_owned(),
                    tasks,
                    languages,
                    supports_streaming,
                    builtin_voices,
                    default_voice,
                    source_repo,
                    model_source_key,
                    license_id,
                    license_class,
                    license_url,
                    gated,
                    license_accepted,
                    hardware_fit: best_fit,
                    packages,
                });
            }
        }

        Ok(WorkerModelDiscoverResponse {
            worker_id: worker.id,
            engine_id: ENGINE_ID_AUDIO_CPP.to_owned(),
            engine_tag: target_tag,
            source_kind,
            source_degraded,
            degraded_reason,
            items,
        })
    }

    /// `POST /api/v1/workers/{id}/models/hub-resolve`
    pub async fn hub_resolve_worker_models(
        &self,
        worker_id: &str,
        req: HubResolveApiRequest,
    ) -> anyhow::Result<HubResolveApiResponse> {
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

        let default_hub = req.hub.unwrap_or(HubKind::HuggingFace);
        let mut resolved_hub = default_hub;
        let mut endpoint_base_url = req.endpoint_base_url.clone();

        let hub_query =
            if let Some(raw_repo) = req.repo_id.as_deref().filter(|s| !s.trim().is_empty()) {
                let repo_id = if let Some((parsed_hub, parsed_endpoint, parsed_repo)) =
                    parse_hub_url_or_repo_id(raw_repo, default_hub)
                {
                    resolved_hub = parsed_hub;
                    if endpoint_base_url.is_none() {
                        endpoint_base_url = parsed_endpoint;
                    }
                    parsed_repo
                } else {
                    raw_repo.trim().to_owned()
                };
                HubResolveQuery::InspectRepo {
                    repo_id,
                    revision: req.revision.clone(),
                    include_readme: req.include_readme.unwrap_or(false),
                }
            } else if let Some(raw_q) = req.query.as_deref().filter(|s| !s.trim().is_empty()) {
                if let Some((parsed_hub, parsed_endpoint, parsed_repo)) =
                    parse_hub_url_or_repo_id(raw_q, default_hub)
                {
                    resolved_hub = parsed_hub;
                    if endpoint_base_url.is_none() {
                        endpoint_base_url = parsed_endpoint;
                    }
                    HubResolveQuery::InspectRepo {
                        repo_id: parsed_repo,
                        revision: req.revision.clone(),
                        include_readme: req.include_readme.unwrap_or(false),
                    }
                } else {
                    HubResolveQuery::Search {
                        query: raw_q.trim().to_owned(),
                        tags: Vec::new(),
                        limit: req.limit,
                    }
                }
            } else {
                return Err(WorkerAdminError::InvalidInput(
                    "either `query` or `repo_id` must be provided".to_owned(),
                )
                .into());
            };

        let (repos, delegated_to_worker) = self
            .resolve_hub_with_fallback(
                worker_id,
                resolved_hub,
                endpoint_base_url.as_deref(),
                hub_query,
                req.delegate_to_worker.unwrap_or(false),
                true,
            )
            .await?;

        let cred_summaries = get_hub_credential_summaries(self.gw.storage.settings()).await?;
        let gated_token_configured = match resolved_hub {
            HubKind::HuggingFace => cred_summaries.huggingface.configured,
            HubKind::ModelScope => cred_summaries.modelscope.configured,
            HubKind::Custom => false,
        };
        let acceptances = self
            .gw
            .storage
            .workers()
            .list_model_license_acceptances(None)
            .await?;
        let accepted_pairs: HashSet<(String, String)> = acceptances
            .into_iter()
            .map(|a| (a.model_source_key, a.license_id))
            .collect();

        let views = repos
            .into_iter()
            .map(|repo| {
                build_hub_resolved_repo_view(
                    resolved_hub,
                    repo,
                    hardware,
                    rt_snap,
                    gated_token_configured,
                    &accepted_pairs,
                )
            })
            .collect();

        Ok(HubResolveApiResponse {
            hub: resolved_hub,
            delegated_to_worker,
            repos: views,
        })
    }

    /// `POST /api/v1/workers/{id}/models/card`
    pub async fn fetch_worker_model_card(
        &self,
        worker_id: &str,
        req: ModelCardApiRequest,
    ) -> anyhow::Result<ModelCardApiResponse> {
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

        let default_hub = req.hub.unwrap_or(HubKind::HuggingFace);
        let (hub, endpoint_override, repo_id) = parse_hub_url_or_repo_id(&req.repo_id, default_hub)
            .unwrap_or_else(|| (default_hub, None, req.repo_id.trim().to_owned()));
        if repo_id.is_empty() {
            return Err(
                WorkerAdminError::InvalidInput("repo_id must not be empty".to_owned()).into(),
            );
        }
        let endpoint = req
            .endpoint_base_url
            .as_deref()
            .or(endpoint_override.as_deref());

        let (repos, _delegated) = self
            .resolve_hub_with_fallback(
                worker_id,
                hub,
                endpoint,
                HubResolveQuery::InspectRepo {
                    repo_id: repo_id.clone(),
                    revision: req.revision.clone(),
                    include_readme: true,
                },
                req.delegate_to_worker.unwrap_or(false),
                true,
            )
            .await?;

        let repo = repos
            .into_iter()
            .next()
            .ok_or_else(|| WorkerAdminError::NotFound {
                code: "model_card_not_found",
                message: format!("repository `{repo_id}` not found on hub `{}`", hub.as_str()),
            })?;

        // Run STRICT Platform-side whitelist Markdown/HTML sanitizer on untrusted remote README.md!
        let sanitized = sanitize_model_card_markdown(repo.readme_markdown.as_deref().unwrap_or(""));

        let cred_summaries = get_hub_credential_summaries(self.gw.storage.settings()).await?;
        let gated_token_configured = match hub {
            HubKind::HuggingFace => cred_summaries.huggingface.configured,
            HubKind::ModelScope => cred_summaries.modelscope.configured,
            HubKind::Custom => false,
        };
        let acceptances = self
            .gw
            .storage
            .workers()
            .list_model_license_acceptances(None)
            .await?;
        let accepted_pairs: HashSet<(String, String)> = acceptances
            .into_iter()
            .map(|a| (a.model_source_key, a.license_id))
            .collect();

        let view = build_hub_resolved_repo_view(
            hub,
            repo,
            hardware,
            rt_snap,
            gated_token_configured,
            &accepted_pairs,
        );

        // Optionally enrich structured capabilities/voices from cached engine specs if `engine_family` matches.
        let mut tasks = Vec::new();
        let mut languages = Vec::new();
        let mut supports_streaming = false;
        let mut builtin_voices = Vec::new();
        let mut default_voice = None;
        let mut license_url = None;

        if let Some(cache) = self
            .gw
            .storage
            .workers()
            .get_latest_engine_spec_cache(ENGINE_ID_AUDIO_CPP)
            .await?
        {
            if let Some(specs) = cache.specs_json.as_array() {
                let matched = specs.iter().find(|s| {
                    req.engine_family
                        .as_deref()
                        .is_some_and(|f| s.get("family").and_then(|v| v.as_str()) == Some(f))
                        || s.get("source_repo").and_then(|v| v.as_str()) == Some(repo_id.as_str())
                });
                if let Some(spec) = matched {
                    tasks = extract_str_array(spec.get("tasks"));
                    languages = extract_str_array(spec.get("languages"));
                    supports_streaming = spec
                        .get("supports_streaming")
                        .and_then(|v| v.as_bool())
                        .unwrap_or(false);
                    builtin_voices = extract_str_array(
                        spec.pointer("/ui/builtin_voices")
                            .or_else(|| spec.get("builtin_voices")),
                    );
                    default_voice = spec
                        .pointer("/ui/default_voice")
                        .or_else(|| spec.get("default_voice"))
                        .and_then(|v| v.as_str())
                        .map(ToOwned::to_owned);
                    if let Some(fam) = spec.get("family").and_then(|v| v.as_str()) {
                        license_url = cache
                            .licenses_json
                            .get(fam.to_ascii_lowercase())
                            .and_then(|l| l.get("license_url"))
                            .and_then(|v| v.as_str())
                            .map(ToOwned::to_owned);
                    }
                }
            }
        }

        Ok(ModelCardApiResponse {
            hub: view.hub,
            repo_id: view.repo_id,
            revision: view.revision,
            model_source_key: view.model_source_key,
            sanitized_markdown: sanitized.markdown,
            blocked_external_images: sanitized.blocked_external_images,
            stripped_html_tags: sanitized.stripped_html_tags,
            license_id: view.license_id,
            license_class: view.license_class,
            license_url,
            gated: view.gated,
            license_accepted: view.license_accepted,
            gated_token_configured: view.gated_token_configured,
            tasks,
            languages,
            supports_streaming,
            builtin_voices,
            default_voice,
            variants: view.variants,
            hardware_fit: view.hardware_fit,
        })
    }

    /// `POST /api/v1/workers/{id}/models/license-acceptances`
    pub async fn record_worker_model_license_acceptance(
        &self,
        worker_id: &str,
        req: RecordLicenseAcceptanceRequest,
    ) -> anyhow::Result<WorkerModelLicenseAcceptanceRecord> {
        let _ = self.require_worker(worker_id).await?;
        let model_source_key = req.model_source_key.trim();
        let license_id = req.license_id.trim();
        if model_source_key.is_empty() || license_id.is_empty() {
            return Err(WorkerAdminError::InvalidInput(
                "model_source_key and license_id must not be empty".to_owned(),
            )
            .into());
        }
        let accepted_by = req
            .accepted_by
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .unwrap_or("admin");
        let now_ms = chrono::Utc::now().timestamp_millis();
        self.gw
            .storage
            .workers()
            .record_model_license_acceptance(model_source_key, license_id, accepted_by, now_ms)
            .await
    }

    // ── Persistent Model Download Queue & Serial Scheduler ──

    /// `GET /api/v1/workers/{id}/model-downloads`
    pub async fn list_worker_model_downloads(
        &self,
        worker_id: &str,
    ) -> anyhow::Result<Vec<WorkerModelDownloadJobRecord>> {
        let _ = self.require_worker(worker_id).await?;
        let mut jobs = self
            .gw
            .storage
            .workers()
            .list_download_jobs(Some(worker_id), None)
            .await?;
        // Active jobs first (running -> queued -> paused), then recent terminal jobs newest-first.
        jobs.sort_by(|a, b| {
            download_status_order(a.status)
                .cmp(&download_status_order(b.status))
                .then_with(|| b.updated_at.cmp(&a.updated_at))
        });
        Ok(jobs)
    }

    /// `POST /api/v1/workers/{id}/model-downloads`
    pub async fn enqueue_worker_model_download(
        &self,
        worker_id: &str,
        req: EnqueueModelDownloadRequest,
    ) -> anyhow::Result<WorkerModelDownloadJobRecord> {
        let worker = self.require_worker(worker_id).await?;
        let engine_id = req.engine_id.trim();
        let worker_model_id = req.worker_model_id.trim();
        if engine_id.is_empty() || worker_model_id.is_empty() {
            return Err(WorkerAdminError::InvalidInput(
                "engine_id and worker_model_id must not be empty".to_owned(),
            )
            .into());
        }
        if req.files.is_empty() {
            return Err(WorkerAdminError::InvalidInput(
                "files must contain at least one file to download".to_owned(),
            )
            .into());
        }

        // 1. License Gate (instance-wide across all workers).
        let gated = req
            .gated
            .unwrap_or_else(|| req.source_metadata.as_ref().is_some_and(|s| s.gated));
        let license_id = req.license_id.clone().or_else(|| {
            req.source_metadata
                .as_ref()
                .and_then(|s| s.license_id.clone())
        });
        let license_class = req
            .license_class
            .or_else(|| req.source_metadata.as_ref().and_then(|s| s.license_class))
            .unwrap_or_else(|| classify_license_str(None, license_id.as_deref()));

        if license_requires_acceptance(license_class, gated) {
            let model_source_key = req
                .model_source_key
                .clone()
                .or_else(|| {
                    req.source_metadata
                        .as_ref()
                        .and_then(|s| s.source_repo.clone())
                })
                .unwrap_or_else(|| worker_model_id.to_owned());
            let effective_license_id = license_id.clone().unwrap_or_else(|| "unknown".to_owned());

            let accepted = self
                .gw
                .storage
                .workers()
                .get_model_license_acceptance(&model_source_key, &effective_license_id)
                .await?;
            if accepted.is_none() {
                let cred_summaries =
                    get_hub_credential_summaries(self.gw.storage.settings()).await?;
                let hub = req.hub.unwrap_or_else(|| {
                    match req.source_metadata.as_ref().map(|s| s.source_kind) {
                        Some(ModelSourceKind::ModelScope) => HubKind::ModelScope,
                        _ => HubKind::HuggingFace,
                    }
                });
                let gated_token_configured = match hub {
                    HubKind::HuggingFace => cred_summaries.huggingface.configured,
                    HubKind::ModelScope => cred_summaries.modelscope.configured,
                    HubKind::Custom => false,
                };
                return Err(WorkerAdminError::PreconditionRequired {
                    code: "license_acceptance_required",
                    message: format!(
                        "Model `{worker_model_id}` requires explicit administrator license acceptance before downloading."
                    ),
                    params: serde_json::json!({
                        "model_source_key": model_source_key,
                        "license_id": effective_license_id,
                        "license_class": license_class,
                        "license_url": req.license_url,
                        "gated": gated,
                        "gated_token_configured": gated_token_configured,
                    }),
                }
                .into());
            }
        }

        // 2. Active-model deduplication (`409 resource_in_use`).
        let workers_store = self.gw.storage.workers();
        let active_jobs = workers_store
            .list_download_jobs(
                Some(worker_id),
                Some(&[
                    WorkerDownloadJobStatus::Queued,
                    WorkerDownloadJobStatus::Running,
                    WorkerDownloadJobStatus::Paused,
                ]),
            )
            .await?;
        if let Some(dup) = active_jobs
            .iter()
            .find(|j| j.engine_id == engine_id && j.worker_model_id == worker_model_id)
        {
            return Err(ResourceInUseError::new(
                format!(
                    "Worker `{worker_id}` already has an active download job for model `{worker_model_id}`."
                ),
                vec![ResourceBlocker::new(
                    "model_download_job",
                    &dup.id,
                    &dup.worker_model_id,
                    Some(format!("status={}", dup.status.as_str())),
                )],
            )
            .into());
        }

        // 3. Merge global WorkerDownloadSettings + worker node_policy.
        let global_settings = self.get_worker_download_settings().await?;
        let hub =
            req.hub.unwrap_or_else(
                || match req.source_metadata.as_ref().map(|s| s.source_kind) {
                    Some(ModelSourceKind::ModelScope) => HubKind::ModelScope,
                    _ => HubKind::HuggingFace,
                },
            );
        let mirror_preference = req
            .mirror_preference
            .unwrap_or(global_settings.mirror_preference);
        let concurrency = req.concurrency.or(global_settings.shard_concurrency);
        let max_download_bytes_per_sec = req
            .max_download_bytes_per_sec
            .or(worker.node_policy.max_download_bytes_per_sec)
            .or(global_settings.max_download_bytes_per_sec);
        let candidate_mirrors = build_candidate_mirrors(
            hub,
            req.source_metadata
                .as_ref()
                .and_then(|s| s.source_repo.as_deref()),
            &global_settings,
        );
        let total_bytes: u64 = req
            .files
            .iter()
            .fold(0u64, |acc, f| acc.saturating_add(f.size_bytes));

        // 4. Persist strictly NON-SECRET request_spec_json (ZERO hub tokens!).
        let persisted_spec = PersistedDownloadRequestSpec {
            files: req.files,
            mirror_preference,
            candidate_mirrors,
            concurrency,
            max_download_bytes_per_sec,
            source_metadata: req.source_metadata,
            hub: Some(hub),
            gated,
            private_repo: req.private_repo.unwrap_or(false),
        };
        let request_spec_json = serde_json::to_value(&persisted_spec)?;

        let now_ms = chrono::Utc::now().timestamp_millis();
        let created = workers_store
            .create_download_job(
                CreateWorkerModelDownloadJob {
                    worker_id: worker_id.to_owned(),
                    engine_id: engine_id.to_owned(),
                    worker_model_id: worker_model_id.to_owned(),
                    request_spec_json,
                    total_bytes,
                    selected_mirror: None,
                },
                now_ms,
            )
            .await?;

        // 5. Trigger single-worker serial scheduler (starts immediately if worker is online & idle;
        //    otherwise stays `queued` until the currently running job completes/pauses/cancels).
        if let Err(err) = self
            .gw
            .worker_download_scheduler()
            .schedule_next_for_worker(worker_id)
            .await
        {
            tracing::warn!(
                worker_id = %worker_id,
                job_id = %created.id,
                error = ?err,
                "failed to trigger model download scheduler after enqueue"
            );
        }

        let latest = workers_store
            .get_download_job(&created.id)
            .await?
            .unwrap_or(created);
        Ok(latest)
    }

    /// `POST /api/v1/workers/{id}/model-downloads/{job_id}/pause`
    pub async fn pause_worker_model_download(
        &self,
        worker_id: &str,
        job_id: &str,
    ) -> anyhow::Result<WorkerModelDownloadJobRecord> {
        let job = self.require_worker_download_job(worker_id, job_id).await?;
        if !matches!(
            job.status,
            WorkerDownloadJobStatus::Running | WorkerDownloadJobStatus::Queued
        ) {
            return Err(WorkerAdminError::Conflict {
                code: "invalid_download_state",
                message: format!(
                    "cannot pause download job in state `{}`",
                    job.status.as_str()
                ),
            }
            .into());
        }

        if job.status == WorkerDownloadJobStatus::Running {
            match self
                .gw
                .worker_connection_registry()
                .pause_model_download(worker_id, &JobId::new(job.id.clone()))
                .await
            {
                Ok(())
                | Err(WorkerDispatchError::WorkerOffline { .. })
                | Err(WorkerDispatchError::WorkerInReconnectGrace { .. }) => {}
                Err(err) => return Err(map_dispatch_error(err)),
            }
        }

        let now_ms = chrono::Utc::now().timestamp_millis();
        let updated = self
            .gw
            .storage
            .workers()
            .transition_download_job(
                &job.id,
                TransitionDownloadJob {
                    expected_statuses: vec![
                        WorkerDownloadJobStatus::Running,
                        WorkerDownloadJobStatus::Queued,
                    ],
                    next_status: WorkerDownloadJobStatus::Paused,
                    stage: None,
                    downloaded_bytes: None,
                    total_bytes: None,
                    selected_mirror: None,
                    increment_retry_count: false,
                    error_code: None,
                    error_message: None,
                },
                now_ms,
            )
            .await?
            .ok_or_else(|| WorkerAdminError::Conflict {
                code: "invalid_download_state",
                message: "download job state changed concurrently".to_owned(),
            })?;

        // Freeing the single running slot allows the next queued job to auto-start!
        if let Err(err) = self
            .gw
            .worker_download_scheduler()
            .schedule_next_for_worker(worker_id)
            .await
        {
            tracing::warn!(
                worker_id = %worker_id,
                job_id = %updated.id,
                error = ?err,
                "failed to trigger model download scheduler after pause"
            );
        }

        Ok(updated)
    }

    /// `POST /api/v1/workers/{id}/model-downloads/{job_id}/resume`
    pub async fn resume_worker_model_download(
        &self,
        worker_id: &str,
        job_id: &str,
    ) -> anyhow::Result<WorkerModelDownloadJobRecord> {
        let scheduler = self.gw.worker_download_scheduler();
        let lock = scheduler.worker_lock(worker_id);
        let guard = lock.lock().await;

        let job = self.require_worker_download_job(worker_id, job_id).await?;
        if job.status != WorkerDownloadJobStatus::Paused {
            return Err(WorkerAdminError::Conflict {
                code: "invalid_download_state",
                message: format!(
                    "cannot resume download job in state `{}` (expected `paused`)",
                    job.status.as_str()
                ),
            }
            .into());
        }

        let workers_store = self.gw.storage.workers();
        let now_ms = chrono::Utc::now().timestamp_millis();

        // If the job was paused while `queued` (or before any download progress left preflight),
        // re-enqueue it and invoke the scheduler so it dispatches `ModelDownloadStart` instead of
        // `ModelDownloadResume` on a job the Worker may never have seen.
        let never_dispatched = job.downloaded_bytes == 0
            && matches!(job.stage, None | Some(WorkerDownloadJobStage::Preflight));
        if never_dispatched {
            let queued = workers_store
                .transition_download_job(
                    &job.id,
                    TransitionDownloadJob {
                        expected_statuses: vec![WorkerDownloadJobStatus::Paused],
                        next_status: WorkerDownloadJobStatus::Queued,
                        stage: None,
                        downloaded_bytes: None,
                        total_bytes: None,
                        selected_mirror: None,
                        increment_retry_count: false,
                        error_code: None,
                        error_message: None,
                    },
                    now_ms,
                )
                .await?
                .ok_or_else(|| WorkerAdminError::Conflict {
                    code: "invalid_download_state",
                    message: "download job state changed concurrently".to_owned(),
                })?;
            drop(guard);
            if let Err(err) = scheduler.schedule_next_for_worker(worker_id).await {
                tracing::warn!(
                    worker_id = %worker_id,
                    job_id = %queued.id,
                    error = ?err,
                    "failed to trigger model download scheduler after resuming queued job"
                );
            }
            let latest = workers_store
                .get_download_job(&queued.id)
                .await?
                .unwrap_or(queued);
            return Ok(latest);
        }

        let running_jobs = workers_store
            .list_download_jobs(Some(worker_id), Some(&[WorkerDownloadJobStatus::Running]))
            .await?;

        if !running_jobs.is_empty() {
            // Another job is currently running on this worker; re-enqueue to preserve serial limit.
            let queued = workers_store
                .transition_download_job(
                    &job.id,
                    TransitionDownloadJob {
                        expected_statuses: vec![WorkerDownloadJobStatus::Paused],
                        next_status: WorkerDownloadJobStatus::Queued,
                        stage: None,
                        downloaded_bytes: None,
                        total_bytes: None,
                        selected_mirror: None,
                        increment_retry_count: false,
                        error_code: None,
                        error_message: None,
                    },
                    now_ms,
                )
                .await?
                .ok_or_else(|| WorkerAdminError::Conflict {
                    code: "invalid_download_state",
                    message: "download job state changed concurrently".to_owned(),
                })?;
            return Ok(queued);
        }

        let resumed = workers_store
            .transition_download_job(
                &job.id,
                TransitionDownloadJob {
                    expected_statuses: vec![WorkerDownloadJobStatus::Paused],
                    next_status: WorkerDownloadJobStatus::Running,
                    stage: Some(Some(WorkerDownloadJobStage::Downloading)),
                    downloaded_bytes: None,
                    total_bytes: None,
                    selected_mirror: None,
                    increment_retry_count: false,
                    error_code: None,
                    error_message: None,
                },
                now_ms,
            )
            .await?
            .ok_or_else(|| WorkerAdminError::Conflict {
                code: "invalid_download_state",
                message: "download job state changed concurrently".to_owned(),
            })?;

        match self
            .gw
            .worker_connection_registry()
            .resume_model_download(worker_id, &JobId::new(resumed.id.clone()))
            .await
        {
            Ok(())
            | Err(WorkerDispatchError::WorkerOffline { .. })
            | Err(WorkerDispatchError::WorkerInReconnectGrace { .. }) => {}
            Err(err) => return Err(map_dispatch_error(err)),
        }

        Ok(resumed)
    }

    /// `POST /api/v1/workers/{id}/model-downloads/{job_id}/retry`
    pub async fn retry_worker_model_download(
        &self,
        worker_id: &str,
        job_id: &str,
    ) -> anyhow::Result<WorkerModelDownloadJobRecord> {
        let job = self.require_worker_download_job(worker_id, job_id).await?;
        if job.status != WorkerDownloadJobStatus::Failed {
            return Err(WorkerAdminError::Conflict {
                code: "invalid_download_state",
                message: format!(
                    "cannot retry download job in state `{}` (expected `failed`)",
                    job.status.as_str()
                ),
            }
            .into());
        }

        let workers_store = self.gw.storage.workers();
        let now_ms = chrono::Utc::now().timestamp_millis();
        let requeued = workers_store
            .transition_download_job(
                &job.id,
                TransitionDownloadJob {
                    expected_statuses: vec![WorkerDownloadJobStatus::Failed],
                    next_status: WorkerDownloadJobStatus::Queued,
                    stage: Some(None),
                    downloaded_bytes: None,
                    total_bytes: None,
                    selected_mirror: None,
                    increment_retry_count: false,
                    error_code: Some(None),
                    error_message: Some(None),
                },
                now_ms,
            )
            .await?
            .ok_or_else(|| WorkerAdminError::Conflict {
                code: "invalid_download_state",
                message: "download job state changed concurrently".to_owned(),
            })?;

        if let Err(err) = self
            .gw
            .worker_download_scheduler()
            .schedule_next_for_worker(worker_id)
            .await
        {
            tracing::warn!(
                worker_id = %worker_id,
                job_id = %requeued.id,
                error = ?err,
                "failed to trigger model download scheduler after retry"
            );
        }

        let latest = workers_store
            .get_download_job(&requeued.id)
            .await?
            .unwrap_or(requeued);
        Ok(latest)
    }

    /// `POST /api/v1/workers/{id}/model-downloads/{job_id}/cancel`
    pub async fn cancel_worker_model_download(
        &self,
        worker_id: &str,
        job_id: &str,
    ) -> anyhow::Result<WorkerModelDownloadJobRecord> {
        let job = self.require_worker_download_job(worker_id, job_id).await?;
        if job.status.is_terminal() {
            return Err(WorkerAdminError::Conflict {
                code: "invalid_download_state",
                message: format!(
                    "cannot cancel download job already in terminal state `{}`",
                    job.status.as_str()
                ),
            }
            .into());
        }

        if matches!(
            job.status,
            WorkerDownloadJobStatus::Running | WorkerDownloadJobStatus::Paused
        ) {
            match self
                .gw
                .worker_connection_registry()
                .cancel_model_download(worker_id, &JobId::new(job.id.clone()), true)
                .await
            {
                Ok(())
                | Err(WorkerDispatchError::WorkerOffline { .. })
                | Err(WorkerDispatchError::WorkerInReconnectGrace { .. }) => {}
                Err(err) => return Err(map_dispatch_error(err)),
            }
        }

        let now_ms = chrono::Utc::now().timestamp_millis();
        let cancelled = self
            .gw
            .storage
            .workers()
            .transition_download_job(
                &job.id,
                TransitionDownloadJob {
                    expected_statuses: vec![
                        WorkerDownloadJobStatus::Queued,
                        WorkerDownloadJobStatus::Running,
                        WorkerDownloadJobStatus::Paused,
                    ],
                    next_status: WorkerDownloadJobStatus::Cancelled,
                    stage: None,
                    downloaded_bytes: None,
                    total_bytes: None,
                    selected_mirror: None,
                    increment_retry_count: false,
                    error_code: None,
                    error_message: None,
                },
                now_ms,
            )
            .await?
            .ok_or_else(|| WorkerAdminError::Conflict {
                code: "invalid_download_state",
                message: "download job state changed concurrently".to_owned(),
            })?;

        // Freeing the running slot allows the next queued job to auto-start!
        if let Err(err) = self
            .gw
            .worker_download_scheduler()
            .schedule_next_for_worker(worker_id)
            .await
        {
            tracing::warn!(
                worker_id = %worker_id,
                job_id = %cancelled.id,
                error = ?err,
                "failed to trigger model download scheduler after cancel"
            );
        }

        Ok(cancelled)
    }

    // ── Internal Helpers ──

    async fn require_worker_download_job(
        &self,
        worker_id: &str,
        job_id: &str,
    ) -> anyhow::Result<WorkerModelDownloadJobRecord> {
        let _ = self.require_worker(worker_id).await?;
        let job = self
            .gw
            .storage
            .workers()
            .get_download_job(job_id)
            .await?
            .filter(|j| j.worker_id == worker_id)
            .ok_or_else(|| WorkerAdminError::NotFound {
                code: "download_job_not_found",
                message: format!("download job `{job_id}` not found for worker `{worker_id}`"),
            })?;
        Ok(job)
    }

    async fn resolve_hub_with_fallback(
        &self,
        worker_id: &str,
        hub: HubKind,
        endpoint_base_url: Option<&str>,
        query: HubResolveQuery,
        force_delegate: bool,
        allow_gated_token: bool,
    ) -> anyhow::Result<(Vec<HubRepoSummary>, bool)> {
        let gated_secret = if allow_gated_token && !matches!(hub, HubKind::Custom) {
            get_hub_credential_secret(self.gw.storage.settings(), hub).await?
        } else {
            None
        };

        if !force_delegate {
            let token_str = gated_secret.as_ref().map(|s| s.expose_secret());
            match self
                .gw
                .worker_engine_upstream_source()
                .resolve_hub(hub, endpoint_base_url, &query, token_str)
                .await
            {
                Ok(repos) => return Ok((repos, false)),
                Err(platform_err) => {
                    tracing::warn!(
                        worker_id = %worker_id,
                        hub = %hub.as_str(),
                        error = %platform_err,
                        "platform hub resolution failed; attempting worker delegation fallback"
                    );
                    // Try delegating to worker if online.
                    let is_online = self
                        .gw
                        .worker_connection_registry()
                        .worker_runtime_state(worker_id)
                        .await
                        .is_some_and(|s| {
                            s.connection_state
                                == crate::worker::WorkerRuntimeConnectionState::Online
                        });
                    if !is_online {
                        return Err(WorkerAdminError::UpstreamUnavailable {
                            code: "hub_unreachable",
                            message: format!(
                                "failed to reach hub `{}`: {platform_err}",
                                hub.as_str()
                            ),
                        }
                        .into());
                    }
                }
            }
        }

        let gated_credential = gated_secret.and_then(|token| {
            let hosts = official_hosts_for_hub(hub);
            if hosts.is_empty() {
                None
            } else {
                Some(HubGatedCredential {
                    token,
                    allowed_official_hosts: hosts,
                })
            }
        });

        let resp = self
            .gw
            .worker_connection_registry()
            .hub_resolve(
                worker_id,
                HubResolveRequest {
                    request_id: RequestId::new(stravia_runtime_contract::identifier::new_id()),
                    hub,
                    endpoint_base_url: endpoint_base_url.map(ToOwned::to_owned),
                    query,
                    gated_credential,
                    timeout_ms: MODEL_RPC_TIMEOUT.as_millis() as u64,
                },
            )
            .await
            .map_err(map_dispatch_error)?;

        match resp.outcome {
            HubResolveOutcome::Ok { repos } => Ok((repos, true)),
            HubResolveOutcome::Err { error } => Err(WorkerAdminError::UpstreamUnavailable {
                code: "hub_resolve_failed",
                message: error.message,
            }
            .into()),
        }
    }
}

fn fit_rank(tier: HardwareFitTier) -> u8 {
    match tier {
        HardwareFitTier::Recommended => 0,
        HardwareFitTier::Compatible => 1,
        HardwareFitTier::InsufficientMemory => 2,
        HardwareFitTier::EngineUnavailable => 3,
    }
}

fn download_status_order(status: WorkerDownloadJobStatus) -> u8 {
    match status {
        WorkerDownloadJobStatus::Running => 0,
        WorkerDownloadJobStatus::Queued => 1,
        WorkerDownloadJobStatus::Paused => 2,
        WorkerDownloadJobStatus::Failed => 3,
        WorkerDownloadJobStatus::Completed => 4,
        WorkerDownloadJobStatus::Cancelled => 5,
    }
}

fn build_hub_resolved_repo_view(
    hub: HubKind,
    repo: HubRepoSummary,
    hardware: Option<&HardwareSnapshot>,
    runtime: Option<&RuntimeSnapshot>,
    gated_token_configured: bool,
    accepted_pairs: &HashSet<(String, String)>,
) -> HubResolvedRepoView {
    let license_class = classify_license_str(None, repo.license_id.as_deref());
    let model_source_key = format!("{}:{}", hub.as_str(), repo.repo_id);
    let license_accepted = !license_requires_acceptance(license_class, repo.gated)
        || repo.license_id.as_ref().is_some_and(|lid| {
            accepted_pairs.contains(&(model_source_key.clone(), lid.clone()))
                || accepted_pairs.contains(&(repo.repo_id.clone(), lid.clone()))
        });

    let variants: Vec<HubResolvedVariant> = repo
        .files
        .iter()
        .filter(|f| is_weight_file(&f.path))
        .map(|f| HubResolvedVariant {
            filename: f.path.clone(),
            size_bytes: f.size_bytes,
            checksum: f.checksum.clone(),
            hardware_fit: estimate_hardware_fit(f.size_bytes, None, hardware, runtime),
        })
        .collect();

    let total_weight_bytes = variants
        .iter()
        .map(|v| v.size_bytes)
        .min()
        .unwrap_or_else(|| repo.files.iter().map(|f| f.size_bytes).sum());
    let hardware_fit = variants
        .iter()
        .min_by_key(|v| fit_rank(v.hardware_fit.tier))
        .map(|v| v.hardware_fit.clone())
        .unwrap_or_else(|| estimate_hardware_fit(total_weight_bytes, None, hardware, runtime));

    HubResolvedRepoView {
        hub,
        repo_id: repo.repo_id,
        revision: repo.revision,
        model_source_key,
        license_id: repo.license_id,
        license_class,
        gated: repo.gated,
        license_accepted,
        gated_token_configured,
        tags: repo.tags,
        downloads: repo.downloads,
        likes: repo.likes,
        files: repo.files,
        variants,
        hardware_fit,
    }
}

#[cfg(test)]
mod tests {
    use stravia_worker_contract::{
        DeviceId, GpuDeviceSnapshot, InstalledEngineRuntimeSnapshot, ProtocolVersion,
        StorageSnapshot,
    };

    use super::*;

    fn sample_hardware(gpu_vram_gb: Option<u64>, ram_gb: u64) -> HardwareSnapshot {
        HardwareSnapshot {
            os: "linux".to_owned(),
            arch: "x86_64".to_owned(),
            hostname: Some("gpu-box".to_owned()),
            cpu_model: "EPYC".to_owned(),
            cpu_cores: 16,
            total_memory_bytes: ram_gb * 1024 * 1024 * 1024,
            available_memory_bytes: (ram_gb.saturating_sub(2)) * 1024 * 1024 * 1024,
            gpu_devices: gpu_vram_gb
                .map(|gb| {
                    vec![GpuDeviceSnapshot {
                        device_id: DeviceId::new("cuda:0"),
                        name: "RTX 4090".to_owned(),
                        vendor: "nvidia".to_owned(),
                        backend: AcceleratorBackend::Cuda,
                        total_vram_bytes: gb * 1024 * 1024 * 1024,
                        free_vram_bytes: gb * 1024 * 1024 * 1024,
                        unified_memory: false,
                        driver_version: Some("550.0".to_owned()),
                    }]
                })
                .unwrap_or_default(),
            storage: StorageSnapshot {
                runtime_root_total_bytes: 500 * 1024 * 1024 * 1024,
                runtime_root_available_bytes: 200 * 1024 * 1024 * 1024,
                state_dir_available_bytes: None,
            },
        }
    }

    fn sample_runtime(installed_variant: Option<&str>) -> RuntimeSnapshot {
        RuntimeSnapshot {
            worker_software_version: "0.1.0".to_owned(),
            protocol_version: ProtocolVersion::new(1, 0),
            supported_features: Vec::new(),
            installed_components: Vec::new(),
            installed_engines: installed_variant
                .map(|variant| {
                    let backend = match variant {
                        "cuda" => AcceleratorBackend::Cuda,
                        "vulkan" => AcceleratorBackend::Vulkan,
                        "metal" => AcceleratorBackend::Metal,
                        _ => AcceleratorBackend::Cpu,
                    };
                    vec![InstalledEngineRuntimeSnapshot {
                        engine_id: WorkerEngineId::new(ENGINE_ID_AUDIO_CPP),
                        version: "v0.9.8".to_owned(),
                        variant: variant.to_owned(),
                        abi_version: Some("1.0".to_owned()),
                        source_sha256: None,
                        supported_backends: vec![backend],
                        disk_bytes: Some(128 * 1024 * 1024),
                    }]
                })
                .unwrap_or_default(),
        }
    }

    #[test]
    fn hardware_fit_4_tier_estimation_covers_all_tiers() {
        let gib = 1024 * 1024 * 1024u64;

        // 1. Engine not installed -> engine_unavailable
        let hw = sample_hardware(Some(24), 64);
        let rt_missing = sample_runtime(None);
        let est = estimate_hardware_fit(
            2 * gib,
            Some(256 * 1024 * 1024),
            Some(&hw),
            Some(&rt_missing),
        );
        assert_eq!(est.tier, HardwareFitTier::EngineUnavailable);

        // 2. GPU with ample VRAM (2 GiB * 1.25 + 0.25 GiB = 2.75 GiB <= 85% of 24 GiB) -> recommended
        let rt_cuda = sample_runtime(Some("cuda"));
        let est_rec =
            estimate_hardware_fit(2 * gib, Some(256 * 1024 * 1024), Some(&hw), Some(&rt_cuda));
        assert_eq!(est_rec.tier, HardwareFitTier::Recommended);
        assert_eq!(
            est_rec.estimated_vram_bytes,
            (2 * gib * 5 / 4) + 256 * 1024 * 1024
        );

        // 3. GPU with tight VRAM (7 GiB * 1.25 + 0.5 GiB = 9.25 GiB on 10 GiB GPU -> >85% but <=100%) -> compatible
        let hw_10g = sample_hardware(Some(10), 32);
        let est_tight = estimate_hardware_fit(
            7 * gib,
            Some(512 * 1024 * 1024),
            Some(&hw_10g),
            Some(&rt_cuda),
        );
        assert_eq!(est_tight.tier, HardwareFitTier::Compatible);

        // 4. GPU with insufficient VRAM (10 GiB * 1.25 + 0.5 GiB = 13 GiB on 10 GiB GPU) -> insufficient_memory
        let est_oom = estimate_hardware_fit(
            10 * gib,
            Some(512 * 1024 * 1024),
            Some(&hw_10g),
            Some(&rt_cuda),
        );
        assert_eq!(est_oom.tier, HardwareFitTier::InsufficientMemory);

        // 5. CPU-only backend with sufficient RAM -> compatible
        let hw_cpu = sample_hardware(None, 32);
        let rt_cpu = sample_runtime(Some("cpu"));
        let est_cpu = estimate_hardware_fit(
            4 * gib,
            Some(256 * 1024 * 1024),
            Some(&hw_cpu),
            Some(&rt_cpu),
        );
        assert_eq!(est_cpu.tier, HardwareFitTier::Compatible);
    }

    #[tokio::test]
    async fn pause_queued_then_resume_and_engine_id_dedup() -> anyhow::Result<()> {
        use crate::config::GatewayConfig;
        use std::sync::Arc;
        use stravia_worker_contract::{DeploymentMode, NodePolicy, WorkerAdminState};

        let dir = tempfile::tempdir()?;
        let storage = Arc::new(crate::storage::memory::MemoryStorage::new(
            Vec::new(),
            Vec::new(),
            Vec::new(),
        ));
        let gw = crate::Gateway::builder(GatewayConfig {
            data_dir: dir.path().to_path_buf(),
            ..Default::default()
        })
        .storage(storage)
        .build()
        .await?;

        let worker = gw
            .storage
            .workers()
            .create_worker(crate::worker::CreateWorker {
                name: "w-admin-dl".to_owned(),
                deployment_mode: DeploymentMode::Remote,
                notes: String::new(),
                tags: Vec::new(),
                admin_state: WorkerAdminState::Active,
                node_policy: NodePolicy::default(),
                cost_config_json: None,
            })
            .await?;

        let admin = crate::admin::AdminService::new(gw.clone());
        let mk_req = |engine_id: &str, model_id: &str| EnqueueModelDownloadRequest {
            engine_id: engine_id.to_owned(),
            worker_model_id: model_id.to_owned(),
            files: vec![ModelDownloadFile {
                file_key: "model.gguf".to_owned(),
                candidate_urls: vec!["https://example.com/model.gguf".to_owned()],
                hub_path: None,
                size_bytes: 1024,
                checksum: stravia_worker_contract::FileChecksum::Sha256 {
                    sha256: "0".repeat(64),
                },
            }],
            mirror_preference: None,
            concurrency: None,
            max_download_bytes_per_sec: None,
            source_metadata: None,
            hub: Some(HubKind::HuggingFace),
            gated: Some(false),
            private_repo: Some(false),
            model_source_key: None,
            license_id: Some("mit".to_owned()),
            license_class: Some(ModelLicenseClass::CommercialAllowed),
            license_url: None,
        };

        // 1. Enqueue while worker is offline -> stays `Queued` with zero downloaded bytes.
        let job1 = admin
            .enqueue_worker_model_download(&worker.id, mk_req("audio.cpp", "shared-model"))
            .await?;
        assert_eq!(job1.status, WorkerDownloadJobStatus::Queued);
        assert_eq!(job1.downloaded_bytes, 0);

        // 2. Same (worker_id, engine_id, worker_model_id) must be deduplicated (409).
        let dup_err = admin
            .enqueue_worker_model_download(&worker.id, mk_req("audio.cpp", "shared-model"))
            .await
            .expect_err("same engine_id + model_id must be rejected");
        assert!(dup_err.downcast_ref::<ResourceInUseError>().is_some());

        // 3. Different engine_id with same worker_model_id MUST be allowed!
        let job2 = admin
            .enqueue_worker_model_download(&worker.id, mk_req("other.engine", "shared-model"))
            .await?;
        assert_eq!(job2.status, WorkerDownloadJobStatus::Queued);

        // 4. Pause a never-dispatched `Queued` job, then resume -> returns to `Queued`
        //    (not `Running` via `ModelDownloadResume` on a job the worker has never seen!).
        let paused = admin
            .pause_worker_model_download(&worker.id, &job1.id)
            .await?;
        assert_eq!(paused.status, WorkerDownloadJobStatus::Paused);
        let resumed = admin
            .resume_worker_model_download(&worker.id, &job1.id)
            .await?;
        assert_eq!(resumed.status, WorkerDownloadJobStatus::Queued);

        Ok(())
    }
}
