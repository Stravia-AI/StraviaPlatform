//! Worker installed model operations, zero-catalog discovery, sanitized Model Card,
//! instance-wide license gate, local import/GC, and persistent model download queue APIs.

use std::collections::{BTreeMap, HashMap, HashSet};
use std::time::Duration;

use anyhow::Context;
use serde::{Deserialize, Serialize};
use stravia_worker_contract::ENGINE_ID_AUDIO_CPP;
use stravia_worker_contract::llama_builds::LLAMA_BUILD;
use stravia_worker_contract::{
    AcceleratorBackend, FileChecksum, HardwareSnapshot, HubGatedCredential, HubKind,
    HubRepoSummary, HubResolveOutcome, HubResolveQuery, HubResolveRequest, JobId, MirrorCandidate,
    MirrorPreference, ModelDeleteRequest, ModelDownloadFile, ModelImportLocalRequest,
    ModelImportLocalResponse, ModelInstallState, ModelLicenseClass, ModelProbeLocalRequest,
    ModelProbeLocalResponse, ModelSourceKind, ModelSourceMetadata, RequestId, RuntimeSnapshot,
    StorageGcRequest, StorageGcResponse, WorkerEngineId, WorkerModelId,
};

use super::AdminService;
use super::worker_components::Engine;
use super::workers::{WorkerAdminError, WorkerModelInventoryItem, map_dispatch_error};
use stravia_core::error::{ResourceBlocker, ResourceInUseError};
use stravia_worker::{
    CreateWorkerModelDownloadJob, EngineSpecSourceKind, PersistedDownloadRequestSpec,
    ReportedWorkerModel, TransitionDownloadJob, UpdateWorkerModelOperations,
    UpsertWorkerEngineSpecCache, WorkerDispatchError, WorkerDownloadJobStage,
    WorkerDownloadJobStatus, WorkerModelDownloadJobRecord, WorkerModelLicenseAcceptanceRecord,
    WorkerModelSelectionPolicy, WorkerRuntimeView, get_hub_credential_secret,
    get_hub_credential_summaries, official_hosts_for_hub, parse_hub_url_or_repo_id,
    sanitize_model_card_markdown,
};

const MODEL_RPC_TIMEOUT: Duration = Duration::from_secs(30);
const MODEL_IMPORT_GC_TIMEOUT: Duration = Duration::from_secs(60);
const DEFAULT_ARENA_OVERHEAD_BYTES: u64 = 256 * 1024 * 1024; // 256 MiB fallback
const ENGINE_SPEC_CACHE_STALE_MS: i64 = 15 * 60 * 1000; // 15 minutes SWR threshold
const MAX_FEATURED_PER_GROUP: usize = 4;
const SINGLE_GGUF_REQUIRED: &str = "Select exactly one GGUF file for llama.cpp.";

// ── Hardware Fit Estimation ──

/// Deterministic hardware fit classification for a model on a specific worker node.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum HardwareFitTier {
    Recommended,
    Compatible,
    InsufficientMemory,
    EngineUnavailable,
    SizeUnknown,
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
/// `est_vram ≈ weight_bytes * 1.25 + arena_overhead` (0 when weight is unknown).
pub fn compute_estimated_vram_bytes(weight_bytes: u64, arena_overhead_bytes: Option<u64>) -> u64 {
    if weight_bytes == 0 {
        return 0;
    }
    let scaled = ((weight_bytes as f64) * 1.25).ceil() as u64;
    let overhead = arena_overhead_bytes.unwrap_or(DEFAULT_ARENA_OVERHEAD_BYTES);
    scaled.saturating_add(overhead)
}

/// Estimate hardware fit for an audio catalog package on a worker.
pub fn estimate_hardware_fit(
    weight_bytes: u64,
    arena_overhead_bytes: Option<u64>,
    hardware: Option<&HardwareSnapshot>,
    runtime: Option<&RuntimeSnapshot>,
) -> HardwareFitEstimate {
    estimate_engine_fit(
        Engine::AUDIO,
        weight_bytes,
        arena_overhead_bytes,
        hardware,
        runtime,
    )
}

fn estimate_engine_fit(
    engine: Engine,
    weight_bytes: u64,
    arena_overhead_bytes: Option<u64>,
    hardware: Option<&HardwareSnapshot>,
    runtime: Option<&RuntimeSnapshot>,
) -> HardwareFitEstimate {
    let estimated_vram_bytes = compute_estimated_vram_bytes(weight_bytes, arena_overhead_bytes);
    let installed_engine = runtime.and_then(|rt| {
        rt.installed_engines
            .iter()
            .find(|e| e.engine_id.as_str() == engine.id)
    });
    let component = runtime.and_then(|rt| {
        rt.installed_components
            .iter()
            .find(|c| c.component_id.as_str() == engine.component_id)
    });
    if !component.map_or(installed_engine.is_some(), |c| c.active) {
        return HardwareFitEstimate {
            tier: HardwareFitTier::EngineUnavailable,
            estimated_vram_bytes,
            available_memory_bytes: None,
            active_backend: None,
            reason: format!("{} engine runtime is not active on this worker", engine.id),
        };
    }

    let engine_variant = installed_engine
        .map(|e| e.variant.as_str())
        .or_else(|| component.and_then(|c| c.variant.as_deref()))
        .unwrap_or("cpu")
        .to_ascii_lowercase();
    if weight_bytes == 0 {
        return HardwareFitEstimate {
            tier: HardwareFitTier::SizeUnknown,
            estimated_vram_bytes: 0,
            available_memory_bytes: hardware.map(|hw| {
                hw.gpu_devices
                    .iter()
                    .filter(|g| g.backend.as_str() == engine_variant)
                    .map(|g| g.total_vram_bytes)
                    .max()
                    .filter(|&v| v > 0)
                    .unwrap_or(hw.total_memory_bytes)
            }),
            active_backend: Some(engine_variant),
            reason: "model file sizes have not been resolved from upstream hub".to_owned(),
        };
    }

    let Some(hw) = hardware else {
        return HardwareFitEstimate {
            tier: HardwareFitTier::Compatible,
            estimated_vram_bytes,
            available_memory_bytes: None,
            active_backend: Some(engine_variant),
            reason: "worker hardware snapshot not yet reported".to_owned(),
        };
    };

    let engine_uses_gpu = matches!(engine_variant.as_str(), "cuda" | "vulkan" | "metal")
        || installed_engine.is_some_and(|e| {
            e.supported_backends.iter().any(|b| {
                matches!(
                    b,
                    AcceleratorBackend::Cuda
                        | AcceleratorBackend::Vulkan
                        | AcceleratorBackend::Metal
                )
            })
        });

    if engine_uses_gpu && !hw.gpu_devices.is_empty() {
        let max_gpu_vram = hw
            .gpu_devices
            .iter()
            .filter(|g| {
                g.backend.as_str() == engine_variant
                    || installed_engine.is_some_and(|e| e.supported_backends.contains(&g.backend))
            })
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
    /// A local file must be probed with the same engine used for import.
    #[serde(default)]
    pub engine_id: String,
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
    pub engine: Option<String>,
    #[serde(default)]
    pub category: Option<String>,
    #[serde(default)]
    pub task: Option<String>,
    #[serde(default)]
    pub language: Option<String>,
    #[serde(default)]
    pub streaming: Option<bool>,
    #[serde(default)]
    pub fit: Option<HardwareFitTier>,
    #[serde(default)]
    pub downloadable_only: Option<bool>,
    #[serde(default)]
    pub refresh: Option<bool>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DiscoverFacetCount {
    pub value: String,
    pub count: usize,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct DiscoverFacets {
    #[serde(default)]
    pub categories: Vec<DiscoverFacetCount>,
    #[serde(default)]
    pub tasks: Vec<DiscoverFacetCount>,
    #[serde(default)]
    pub engines: Vec<DiscoverFacetCount>,
    #[serde(default)]
    pub languages: Vec<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DiscoverEngineSummary {
    pub engine_id: String,
    pub display_name: String,
    pub installed: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub installed_version: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub latest_tag: Option<String>,
    #[serde(default)]
    pub categories: Vec<String>,
    pub model_count: usize,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DiscoverModelPackage {
    pub package_id: String,
    pub worker_model_id: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub label: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub quant: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub format: Option<String>,
    #[serde(default)]
    pub is_default: bool,
    pub weight_bytes: u64,
    pub hardware_fit: HardwareFitEstimate,
    #[serde(default)]
    pub downloadable: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub download_block_reason: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub source_repo: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub source_revision: Option<String>,
    #[serde(default)]
    pub available_hubs: Vec<String>,
    #[serde(default)]
    pub files: Vec<serde_json::Value>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DiscoverModelItem {
    pub family: String,
    pub display_name: String,
    pub description: String,
    pub engine_id: String,
    /// Top-level modality category (`audio`, `text`, `image`, `video`).
    #[serde(default = "default_audio_category")]
    pub category: String,
    /// Upstream support tier (`supported`, `community`, `experimental`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub status: Option<String>,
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
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub released_at: Option<String>,
    #[serde(default)]
    pub featured: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub featured_rank: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub featured_reason: Option<String>,
    #[serde(default)]
    pub downloadable: bool,
    pub hardware_fit: HardwareFitEstimate,
    pub packages: Vec<DiscoverModelPackage>,
}

fn default_audio_category() -> String {
    "audio".to_owned()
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
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cached_at: Option<i64>,
    #[serde(default)]
    pub engines: Vec<DiscoverEngineSummary>,
    #[serde(default)]
    pub facets: DiscoverFacets,
    pub items: Vec<DiscoverModelItem>,
}

#[derive(Debug, Clone, Default, Deserialize)]
pub struct HubResolveApiRequest {
    /// Target engine for variant filtering and hardware estimates.
    #[serde(default)]
    pub engine_id: String,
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
    /// Target engine; only audio models use the audio.cpp catalog.
    #[serde(default)]
    pub engine_id: String,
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
    settings: &stravia_worker::WorkerDownloadSettings,
) -> Vec<MirrorCandidate> {
    let mut mirrors = Vec::new();
    match hub {
        HubKind::HuggingFace => {
            let ms_mirrors: Vec<MirrorCandidate> = repo_id
                .map(|repo| settings.resolve_modelscope_repos(repo))
                .unwrap_or_default()
                .into_iter()
                .enumerate()
                .map(|(idx, ms_repo)| MirrorCandidate {
                    name: if idx == 0 {
                        "modelscope-mirror".to_owned()
                    } else {
                        format!("modelscope-mirror-{}", idx + 1)
                    },
                    base_url: "https://modelscope.cn".to_owned(),
                    official: false,
                    mapped_repo_id: Some(ms_repo),
                })
                .collect();
            let hf_mirrors: Vec<MirrorCandidate> = settings
                .hf_mirrors
                .iter()
                .enumerate()
                .filter(|(_, url)| !url.trim().is_empty())
                .map(|(idx, mirror_url)| MirrorCandidate {
                    name: format!("hf-mirror-{}", idx + 1),
                    base_url: mirror_url.trim().to_owned(),
                    official: false,
                    mapped_repo_id: None,
                })
                .collect();
            let hf_official = MirrorCandidate {
                name: "huggingface-official".to_owned(),
                base_url: "https://huggingface.co".to_owned(),
                official: true,
                mapped_repo_id: None,
            };

            match settings.mirror_preference {
                MirrorPreference::PreferGlobal => {
                    mirrors.push(hf_official);
                    mirrors.extend(ms_mirrors);
                    mirrors.extend(hf_mirrors);
                }
                MirrorPreference::PreferCn | MirrorPreference::Auto => {
                    // Direct ModelScope CDN mirrors avoid 308 upstream bounces and are preferred first.
                    mirrors.extend(ms_mirrors);
                    mirrors.extend(hf_mirrors);
                    mirrors.push(hf_official);
                }
            }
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

        let list = self
            .list_worker_models(worker_id)
            .await
            .context(crate::OperationCommitted)?;
        list.into_iter()
            .find(|item| item.engine_id == updated.engine_id && item.model_id == updated.model_id)
            .ok_or_else(|| {
                anyhow::Error::new(WorkerAdminError::NotFound {
                    code: "worker_model_not_found",
                    message: format!(
                        "model `{engine_id}/{model_id}` not found on worker `{worker_id}`"
                    ),
                })
                .context(crate::OperationCommitted)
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
            .worker_control_plane()
            .delete_model(
                worker_id,
                ModelDeleteRequest {
                    request_id: RequestId::new(stravia_runtime_contract::identifier::new_type_id(
                        stravia_runtime_contract::identifier::prefix::REQ,
                    )),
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
        let all_models = workers
            .list_worker_models(Some(worker_id), None)
            .await
            .context(crate::OperationCommitted)?;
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
            .await
            .context(crate::OperationCommitted)?;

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

        let text_model = engine_id == Engine::LLAMA.id;
        if text_model && installed_by_path.is_empty() {
            // 文本能力快照只记录空间与限制；从该变体的已完成任务恢复选中的文件，不能把整个仓库当成更新。
            let jobs = self
                .gw
                .storage
                .workers()
                .list_download_jobs(Some(worker_id), Some(&[WorkerDownloadJobStatus::Completed]))
                .await?;
            if let Some(job) = jobs
                .into_iter()
                .filter(|j| j.engine_id == engine_id && j.worker_model_id == model_id)
                .max_by_key(|j| j.finished_at)
            {
                let spec: PersistedDownloadRequestSpec =
                    serde_json::from_value(job.request_spec_json)?;
                if spec.source_metadata.as_ref().is_some_and(|s| {
                    s.source_kind == source.source_kind
                        && s.source_repo == source.source_repo
                        && s.source_revision == source.source_revision
                }) {
                    for file in spec.files {
                        let hash = match file.checksum {
                            FileChecksum::Sha256 { sha256 } => sha256,
                            FileChecksum::GitBlobSha1 { oid, .. } => oid,
                        };
                        installed_by_path.insert(file.hub_path.unwrap_or(file.file_key), hash);
                    }
                }
            }
        }
        if text_model
            && (installed_by_path.is_empty()
                || installed_by_path
                    .keys()
                    .any(|path| !is_gguf(path) || !repo.files.iter().any(|f| &f.path == path)))
        {
            return Err(WorkerAdminError::Conflict {
                code: "model_variant_unavailable",
                message: "Select the GGUF variant on the Hub again before updating this model."
                    .to_owned(),
            }
            .into());
        }
        let mut changed_files = Vec::new();
        let mut net_download_bytes = 0u64;
        for file in &repo.files {
            if text_model && !installed_by_path.contains_key(&file.path) {
                continue;
            }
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
        let has_update = !changed_files.is_empty() || (!text_model && revision_changed);

        Ok(ModelCheckUpdateResponse {
            has_update,
            net_download_bytes,
            changed_files,
            current_revision: source.source_revision.clone(),
            remote_revision: repo.revision,
        })
    }

    async fn local_model_engine(&self, worker_id: &str, engine_id: &str) -> anyhow::Result<Engine> {
        let engine = self.model_engine(engine_id)?;
        if engine == Engine::LLAMA {
            let runtime = self
                .gw
                .worker_control_plane()
                .worker_runtime_state(worker_id);
            engine.require_support(runtime.as_ref())?;
        }
        Ok(engine)
    }

    /// `POST /api/v1/workers/{id}/models/probe-local`
    pub async fn probe_local_worker_models(
        &self,
        worker_id: &str,
        req: ProbeLocalModelsApiRequest,
    ) -> anyhow::Result<ModelProbeLocalResponse> {
        let _ = self.require_worker(worker_id).await?;
        let engine = self.local_model_engine(worker_id, &req.engine_id).await?;
        let path = req.path.trim();
        if path.is_empty() {
            return Err(WorkerAdminError::InvalidInput("path must not be empty".to_owned()).into());
        }
        let result = self
            .gw
            .worker_control_plane()
            .probe_local_models(
                worker_id,
                ModelProbeLocalRequest {
                    request_id: RequestId::new(stravia_runtime_contract::identifier::new_type_id(
                        stravia_runtime_contract::identifier::prefix::REQ,
                    )),
                    path: path.to_owned(),
                    engine_id: Some(WorkerEngineId::new(engine.id)),
                },
                MODEL_RPC_TIMEOUT,
            )
            .await
            .map_err(map_dispatch_error)?;
        if result
            .candidates
            .iter()
            .any(|candidate| candidate.engine_id.as_str() != engine.id)
        {
            return Err(WorkerAdminError::Conflict {
                code: "model_engine_mismatch",
                message: format!(
                    "The worker returned a candidate for a different engine than {}.",
                    engine.id
                ),
            }
            .into());
        }
        Ok(result)
    }

    /// `POST /api/v1/workers/{id}/models/import-local`
    /// llama.cpp imports one GGUF variant per model, never a group of weights.
    pub async fn import_local_worker_models(
        &self,
        worker_id: &str,
        req: ImportLocalModelsApiRequest,
    ) -> anyhow::Result<ModelImportLocalResponse> {
        let _ = self.require_worker(worker_id).await?;
        let engine = self
            .local_model_engine(worker_id, req.engine_id.trim())
            .await?;
        if req.worker_model_id.trim().is_empty() {
            return Err(WorkerAdminError::InvalidInput(
                "engine_id and worker_model_id must not be empty".to_owned(),
            )
            .into());
        }
        if req.source_paths.is_empty() || req.source_paths.iter().any(|path| path.trim().is_empty())
        {
            return Err(WorkerAdminError::InvalidInput(
                "source_paths must contain at least one path".to_owned(),
            )
            .into());
        }

        if engine == Engine::LLAMA
            && !matches!(req.source_paths.as_slice(), [path] if is_gguf(path))
        {
            return Err(WorkerAdminError::InvalidInput(SINGLE_GGUF_REQUIRED.to_owned()).into());
        }

        let resp = self
            .gw
            .worker_control_plane()
            .import_local_models(
                worker_id,
                ModelImportLocalRequest {
                    request_id: RequestId::new(stravia_runtime_contract::identifier::new_type_id(
                        stravia_runtime_contract::identifier::prefix::REQ,
                    )),
                    engine_id: WorkerEngineId::new(engine.id),
                    worker_model_id: WorkerModelId::new(req.worker_model_id.trim().to_owned()),
                    source_paths: req.source_paths,
                    copy_into_pool: req.copy_into_pool,
                },
                MODEL_IMPORT_GC_TIMEOUT,
            )
            .await
            .map_err(map_dispatch_error)?;

        if resp.error.is_some() {
            return Ok(resp);
        }
        if let Some(snapshot) = resp.model.as_ref() {
            if snapshot.engine_id.as_str() != engine.id
                || snapshot.model_id.as_str() != req.worker_model_id.trim()
                || (engine == Engine::LLAMA
                    && snapshot.install_state == ModelInstallState::Ready
                    && snapshot.capabilities.text().is_none())
            {
                // 节点已报告导入成功，但结果不匹配，不能再自动提交原请求。
                return Err(anyhow::anyhow!(
                    "Imported model does not match the requested model"
                ))
                .context(crate::OperationCommitted);
            }
            let workers = self.gw.storage.workers();
            let now_ms = chrono::Utc::now().timestamp_millis();
            let existing = workers
                .list_worker_models(Some(worker_id), None)
                .await
                .context(crate::OperationCommitted)?;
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
                .await
                .context(crate::OperationCommitted)?;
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
            .worker_control_plane()
            .storage_gc(
                worker_id,
                StorageGcRequest {
                    request_id: RequestId::new(stravia_runtime_contract::identifier::new_type_id(
                        stravia_runtime_contract::identifier::prefix::REQ,
                    )),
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
            .worker_control_plane()
            .worker_runtime_state(worker_id);

        let hardware = runtime
            .as_ref()
            .and_then(|r| r.hardware_snapshot.as_ref())
            .or(worker.hardware_snapshot.as_ref());
        let rt_snap = runtime
            .as_ref()
            .and_then(|r| r.runtime_snapshot.as_ref())
            .or(worker.runtime_snapshot.as_ref());

        let engine = self.model_engine(
            query
                .engine
                .as_deref()
                .map(str::trim)
                .filter(|id| !id.is_empty())
                .unwrap_or(ENGINE_ID_AUDIO_CPP),
        )?;
        let installed_engine_snap = rt_snap.and_then(|rt| {
            rt.installed_engines
                .iter()
                .find(|e| e.engine_id.as_str() == engine.id)
        });
        let installed_tag = installed_engine_snap.map(|e| e.version.clone());

        let upstream = self.gw.worker_engine_upstream_source();
        if engine == Engine::LLAMA {
            // llama.cpp 没有 model_specs；具体文件只通过 Hub 或本地探测选择。
            return Ok(WorkerModelDiscoverResponse {
                worker_id: worker.id,
                engine_id: engine.id.to_owned(),
                engine_tag: installed_tag.clone(),
                source_kind: upstream.source_kind(),
                source_degraded: false,
                degraded_reason: None,
                cached_at: None,
                engines: vec![DiscoverEngineSummary {
                    engine_id: engine.id.to_owned(),
                    display_name: engine.id.to_owned(),
                    installed: installed_tag.is_some(),
                    installed_version: installed_tag,
                    latest_tag: Some(LLAMA_BUILD.to_owned()),
                    categories: vec!["text".to_owned()],
                    model_count: 0,
                }],
                facets: DiscoverFacets::default(),
                items: Vec::new(),
            });
        }
        let workers_store = self.gw.storage.workers();
        let download_settings =
            stravia_worker::WorkerDownloadSettings::load(self.gw.storage.settings())
                .await
                .unwrap_or_default();
        let force_refresh = query.refresh.unwrap_or(false);

        let mut source_degraded = false;
        let mut degraded_reason: Option<String> = None;

        // Determine target tag: installed tag, else latest catalog tag (fast index), else latest cache.
        let target_tag = match installed_tag.clone() {
            Some(tag) => Some(tag),
            None => match upstream.fetch_latest_catalog_tag(ENGINE_ID_AUDIO_CPP).await {
                Ok(Some(tag)) => Some(tag),
                Ok(None) => workers_store
                    .get_latest_engine_spec_cache(ENGINE_ID_AUDIO_CPP)
                    .await?
                    .map(|c| c.engine_tag),
                Err(_) => {
                    source_degraded = true;
                    degraded_reason = Some("Model catalog is temporarily unavailable.".into());
                    workers_store
                        .get_latest_engine_spec_cache(ENGINE_ID_AUDIO_CPP)
                        .await?
                        .map(|c| c.engine_tag)
                }
            },
        };

        let now_ms = chrono::Utc::now().timestamp_millis();
        let cache_record = if let Some(tag) = &target_tag {
            let existing = workers_store
                .get_engine_spec_cache(ENGINE_ID_AUDIO_CPP, tag)
                .await?;
            let needs_legacy_upgrade = existing
                .as_ref()
                .is_some_and(|c| cache_needs_hub_enrichment_upgrade(&c.specs_json));
            let is_stale = existing
                .as_ref()
                .is_some_and(|c| now_ms.saturating_sub(c.fetched_at) > ENGINE_SPEC_CACHE_STALE_MS);

            if existing.is_none() || force_refresh || needs_legacy_upgrade {
                match upstream
                    .fetch_engine_specs(ENGINE_ID_AUDIO_CPP, tag, None)
                    .await
                {
                    Ok(Some(bundle)) => Some(save_engine_specs(workers_store, bundle).await?),
                    Ok(None) => existing, // HTTP 304 Not Modified
                    Err(_) => {
                        tracing::warn!(
                            worker_id = %worker_id,
                            "upstream engine specs fetch failed; degrading gracefully"
                        );
                        source_degraded = true;
                        degraded_reason = Some("Model catalog is temporarily unavailable.".into());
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
                // Stale-while-revalidate: serve immediately from cache, refresh in background.
                if is_stale {
                    let bg_upstream = std::sync::Arc::clone(&upstream);
                    let bg_storage = std::sync::Arc::clone(&self.gw.storage);
                    let bg_tag = tag.clone();
                    let bg_etag = existing.as_ref().and_then(|c| c.etag.clone());
                    tokio::spawn(async move {
                        match bg_upstream
                            .fetch_engine_specs(ENGINE_ID_AUDIO_CPP, &bg_tag, bg_etag.as_deref())
                            .await
                        {
                            Ok(Some(bundle)) => {
                                if save_engine_specs(bg_storage.workers(), bundle)
                                    .await
                                    .is_err()
                                {
                                    tracing::warn!("background engine spec cache write failed");
                                }
                            }
                            // No conditional touch: rewriting a 304 snapshot could undo a concurrent refresh.
                            Ok(None) => {}
                            Err(_) => tracing::warn!("background engine specs fetch failed"),
                        }
                    });
                }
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
        let cached_at = cache_record.as_ref().map(|c| c.fetched_at);

        let mut all_items = Vec::new();
        if let Some(cache) = cache_record.as_ref() {
            let (specs_array, hub_repos, release_published_at) =
                extract_specs_and_hub_repos(&cache.specs_json);
            let licenses_obj = cache.licenses_json.as_object();

            for spec in specs_array {
                if let Some(item) = build_discover_model_item(
                    &spec,
                    hub_repos,
                    release_published_at.as_deref(),
                    licenses_obj,
                    hardware,
                    rt_snap,
                    &accepted_pairs,
                    &download_settings,
                ) {
                    all_items.push(item);
                }
            }
        }

        // Compute per-category featured recent recommendations BEFORE applying optional filters
        // so featured badges remain consistent across filter views.
        assign_featured_recommendations(&mut all_items);

        // Sort deterministically: featured first, then downloadable + best hardware fit, then newest release, then name.
        all_items.sort_by(compare_discover_items);

        let facets = compute_discover_facets(&all_items);
        let engines = vec![DiscoverEngineSummary {
            engine_id: ENGINE_ID_AUDIO_CPP.to_owned(),
            display_name: "audio.cpp".to_owned(),
            installed: installed_engine_snap.is_some(),
            installed_version: installed_tag,
            latest_tag: target_tag.clone(),
            categories: vec!["audio".to_owned()],
            model_count: all_items.len(),
        }];

        // Apply optional query filters.
        let items: Vec<DiscoverModelItem> = all_items
            .into_iter()
            .filter(|item| {
                if let Some(engine_q) = &query.engine {
                    let needle = engine_q.trim();
                    if !needle.is_empty() && !item.engine_id.eq_ignore_ascii_case(needle) {
                        return false;
                    }
                }
                if let Some(cat_q) = &query.category {
                    let needle = cat_q.trim();
                    if !needle.is_empty() && !item.category.eq_ignore_ascii_case(needle) {
                        return false;
                    }
                }
                if let Some(task_q) = &query.task {
                    let norm_q = normalize_discover_task(task_q);
                    if !norm_q.is_empty() && !item.tasks.iter().any(|t| t == &norm_q) {
                        return false;
                    }
                }
                if let Some(lang_q) = &query.language {
                    let needle = lang_q.trim().to_ascii_lowercase();
                    if !needle.is_empty()
                        && !item
                            .languages
                            .iter()
                            .any(|l| l.to_ascii_lowercase() == needle)
                    {
                        return false;
                    }
                }
                if let Some(streaming_q) = query.streaming
                    && item.supports_streaming != streaming_q
                {
                    return false;
                }
                if let Some(fit_q) = query.fit
                    && item.hardware_fit.tier != fit_q
                {
                    return false;
                }
                query.downloadable_only != Some(true) || item.downloadable
            })
            .collect();

        Ok(WorkerModelDiscoverResponse {
            worker_id: worker.id,
            engine_id: ENGINE_ID_AUDIO_CPP.to_owned(),
            engine_tag: target_tag,
            source_kind,
            source_degraded,
            degraded_reason,
            cached_at,
            engines,
            facets,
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
            .worker_control_plane()
            .worker_runtime_state(worker_id);
        let hardware = runtime
            .as_ref()
            .and_then(|r| r.hardware_snapshot.as_ref())
            .or(worker.hardware_snapshot.as_ref());
        let rt_snap = runtime
            .as_ref()
            .and_then(|r| r.runtime_snapshot.as_ref())
            .or(worker.runtime_snapshot.as_ref());

        let engine = self.model_engine(&req.engine_id)?;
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
                    engine,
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
            .worker_control_plane()
            .worker_runtime_state(worker_id);
        let hardware = runtime
            .as_ref()
            .and_then(|r| r.hardware_snapshot.as_ref())
            .or(worker.hardware_snapshot.as_ref());
        let rt_snap = runtime
            .as_ref()
            .and_then(|r| r.runtime_snapshot.as_ref())
            .or(worker.runtime_snapshot.as_ref());

        let engine = self.model_engine(&req.engine_id)?;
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
            engine,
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

        if engine == Engine::AUDIO
            && let Some(cache) = self
                .gw
                .storage
                .workers()
                .get_latest_engine_spec_cache(engine.id)
                .await?
        {
            let (specs, _, _) = extract_specs_and_hub_repos(&cache.specs_json);
            let matched = specs.iter().find(|s| {
                req.engine_family
                    .as_deref()
                    .is_some_and(|f| s.get("family").and_then(|v| v.as_str()) == Some(f))
                    || s.get("source_repo").and_then(|v| v.as_str()) == Some(repo_id.as_str())
                    || s.pointer("/package_defaults/download/repo")
                        .and_then(|v| v.as_str())
                        == Some(repo_id.as_str())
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
    /// Each llama.cpp job must identify a single GGUF variant, even when queued offline.
    pub async fn enqueue_worker_model_download(
        &self,
        worker_id: &str,
        req: EnqueueModelDownloadRequest,
    ) -> anyhow::Result<WorkerModelDownloadJobRecord> {
        let worker = self.require_worker(worker_id).await?;
        let engine = self.model_engine(req.engine_id.trim())?;
        let engine_id = engine.id;
        let worker_model_id = req.worker_model_id.trim();
        if worker_model_id.is_empty() {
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

        if engine == Engine::LLAMA {
            if !matches!(req.files.as_slice(), [file] if is_gguf(&file.file_key)
                && file.hub_path.as_deref().is_none_or(is_gguf))
            {
                return Err(WorkerAdminError::InvalidInput(SINGLE_GGUF_REQUIRED.to_owned()).into());
            }
            let runtime = self
                .gw
                .worker_control_plane()
                .worker_runtime_state(worker_id);
            if runtime
                .as_ref()
                .is_some_and(|rt| rt.connection_state.is_online())
            {
                engine.require_support(runtime.as_ref())?;
            }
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
        if self
            .gw
            .worker_download_scheduler()
            .schedule_next_for_worker(worker_id)
            .await
            .is_err()
        {
            tracing::warn!(
                worker_id = %worker_id,
                job_id = %created.id,
                "failed to trigger model download scheduler after enqueue"
            );
        }

        let latest = workers_store
            .get_download_job(&created.id)
            .await
            .context(crate::OperationCommitted)?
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
                .worker_control_plane()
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
        if self
            .gw
            .worker_download_scheduler()
            .schedule_next_for_worker(worker_id)
            .await
            .is_err()
        {
            tracing::warn!(
                worker_id = %worker_id,
                job_id = %updated.id,
                "failed to trigger model download scheduler after pause"
            );
        }

        Ok(updated)
    }

    /// `POST /api/v1/workers/{id}/model-downloads/{job_id}/resume`
    /// Text downloads paused across a worker change re-enter the negotiated start queue.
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
        // 降级后暂停的任务不属于当前连接；等到协商成功后按原始清单重新 Start。
        let needs_text_start = if job.engine_id == Engine::LLAMA.id && !never_dispatched {
            let runtime = self
                .gw
                .worker_control_plane()
                .worker_runtime_state(worker_id);
            job.error_code.as_deref() == Some("worker_feature_unavailable")
                || !runtime
                    .as_ref()
                    .is_some_and(|rt| rt.connection_state.is_online())
                || !Engine::LLAMA.supported(runtime.as_ref())
        } else {
            false
        };
        if never_dispatched || needs_text_start {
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
            drop(guard);
            if scheduler.schedule_next_for_worker(worker_id).await.is_err() {
                tracing::warn!(
                    worker_id = %worker_id,
                    job_id = %queued.id,
                    "failed to trigger model download scheduler after resuming queued job"
                );
            }
            let latest = workers_store
                .get_download_job(&queued.id)
                .await
                .context(crate::OperationCommitted)?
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
            .worker_control_plane()
            .resume_model_download(worker_id, &JobId::new(resumed.id.clone()))
            .await
        {
            Ok(()) => {}
            Err(WorkerDispatchError::Rejected(err))
                if job.engine_id == Engine::LLAMA.id
                    && err.code == stravia_worker_contract::TaskErrorCode::CapabilityDisabled =>
            {
                // 两次能力检查之间连接被替换，与新连接的 Hello 共用暂停和调度逻辑。
                drop(guard);
                scheduler
                    .handle_worker_online(worker_id)
                    .await
                    .context(crate::OperationCommitted)?;
                return self
                    .require_worker_download_job(worker_id, job_id)
                    .await
                    .context(crate::OperationCommitted);
            }
            Err(err) => return Err(map_dispatch_error(err)).context(crate::OperationCommitted),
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

        if self
            .gw
            .worker_download_scheduler()
            .schedule_next_for_worker(worker_id)
            .await
            .is_err()
        {
            tracing::warn!(
                worker_id = %worker_id,
                job_id = %requeued.id,
                "failed to trigger model download scheduler after retry"
            );
        }

        let latest = workers_store
            .get_download_job(&requeued.id)
            .await
            .context(crate::OperationCommitted)?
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
                .worker_control_plane()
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
        if self
            .gw
            .worker_download_scheduler()
            .schedule_next_for_worker(worker_id)
            .await
            .is_err()
        {
            tracing::warn!(
                worker_id = %worker_id,
                job_id = %cancelled.id,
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
                Err(_) => {
                    tracing::warn!(
                        worker_id = %worker_id,
                        hub = %hub.as_str(),
                        "platform hub resolution failed; attempting worker delegation fallback"
                    );
                    // Try delegating to worker if online.
                    let is_online = self
                        .gw
                        .worker_control_plane()
                        .worker_runtime_state(worker_id)
                        .is_some_and(|s| {
                            s.connection_state
                                == stravia_worker::WorkerRuntimeConnectionState::Online
                        });
                    if !is_online {
                        return Err(WorkerAdminError::UpstreamUnavailable {
                            code: "hub_unreachable",
                            message: "Model repository is unavailable.".into(),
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
            .worker_control_plane()
            .hub_resolve(
                worker_id,
                HubResolveRequest {
                    request_id: RequestId::new(stravia_runtime_contract::identifier::new_type_id(
                        stravia_runtime_contract::identifier::prefix::REQ,
                    )),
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
            HubResolveOutcome::Err { .. } => Err(WorkerAdminError::UpstreamUnavailable {
                code: "hub_resolve_failed",
                message: "Model repository is unavailable.".into(),
            }
            .into()),
        }
    }
}

async fn save_engine_specs(
    store: &dyn stravia_worker::WorkerStore,
    bundle: stravia_worker::UpstreamEngineSpecsBundle,
) -> anyhow::Result<stravia_worker::WorkerEngineSpecCacheRecord> {
    store
        .upsert_engine_spec_cache(UpsertWorkerEngineSpecCache {
            engine_id: bundle.engine_id,
            engine_tag: bundle.engine_tag,
            specs_json: bundle.specs_json,
            licenses_json: bundle.licenses_json,
            etag: bundle.etag,
            source_kind: bundle.source_kind,
            fetched_at: chrono::Utc::now().timestamp_millis(),
        })
        .await
}

fn fit_rank(tier: HardwareFitTier) -> u8 {
    match tier {
        HardwareFitTier::Recommended => 0,
        HardwareFitTier::Compatible => 1,
        HardwareFitTier::SizeUnknown => 2,
        HardwareFitTier::InsufficientMemory => 3,
        HardwareFitTier::EngineUnavailable => 4,
    }
}

/// Extract `(specs_slice, hub_repos_map_opt, release_published_at_opt)` from either
/// legacy JSON array `specs_json` or enriched object `{ specs, hub_repos, published_at }`.
fn extract_specs_and_hub_repos(
    specs_json: &serde_json::Value,
) -> (
    Vec<serde_json::Value>,
    Option<&serde_json::Map<String, serde_json::Value>>,
    Option<String>,
) {
    if let Some(arr) = specs_json.as_array() {
        return (arr.clone(), None, None);
    }
    if let Some(obj) = specs_json.as_object() {
        let specs = obj
            .get("specs")
            .and_then(|v| v.as_array())
            .cloned()
            .unwrap_or_default();
        let hub_repos = obj.get("hub_repos").and_then(|v| v.as_object());
        let published_at = obj
            .get("published_at")
            .and_then(|v| v.as_str())
            .map(ToOwned::to_owned);
        return (specs, hub_repos, published_at);
    }
    (Vec::new(), None, None)
}

/// Detect legacy cached `specs_json` (plain array whose packages have string file paths
/// without resolved hub metadata) so the first request after upgrade transparently enriches sizes.
fn cache_needs_hub_enrichment_upgrade(specs_json: &serde_json::Value) -> bool {
    let Some(arr) = specs_json.as_array() else {
        return false;
    };
    arr.iter().any(|spec| {
        spec.get("packages")
            .and_then(|v| v.as_array())
            .is_some_and(|pkgs| {
                pkgs.iter().any(|pkg| {
                    pkg.get("files")
                        .and_then(|v| v.as_array())
                        .is_some_and(|files| files.iter().any(|f| f.is_string()))
                })
            })
    })
}

fn normalize_discover_task(raw: &str) -> String {
    let trimmed = raw.trim().to_ascii_lowercase();
    match trimmed.as_str() {
        "tts" | "text_to_speech" | "text-to-speech" | "speech" | "audio_speech"
        | "voice_synthesis" => "tts".to_owned(),
        "asr"
        | "stt"
        | "speech_to_text"
        | "speech-to-text"
        | "transcription"
        | "audio_transcription" => "asr".to_owned(),
        "voice_clone" | "voice-clone" | "clone" => "clone".to_owned(),
        "voice_design" | "voice-design" | "design" => "design".to_owned(),
        "music" | "music_generation" | "bgm" | "song" => "music".to_owned(),
        "audio_edit" | "edit" | "inpaint" | "stem" => "edit".to_owned(),
        other => other.to_owned(),
    }
}

fn infer_item_category(spec: &serde_json::Value, tasks: &[String]) -> String {
    if let Some(cat) = spec
        .get("modality")
        .or_else(|| spec.get("category"))
        .and_then(|v| v.as_str())
    {
        match cat.trim().to_ascii_lowercase().as_str() {
            "text" | "llm" | "chat" | "embedding" | "rerank" => return "text".to_owned(),
            "image" | "vision" | "image_generation" => return "image".to_owned(),
            "video" | "video_generation" => return "video".to_owned(),
            "audio" | "tts" | "asr" | "music" | "speech" | "edit" | "clone" => {
                return "audio".to_owned();
            }
            _ => {}
        }
    }
    if tasks
        .iter()
        .any(|t| matches!(t.as_str(), "chat" | "embedding" | "rerank" | "text"))
    {
        return "text".to_owned();
    }
    if tasks.iter().any(|t| t.contains("image")) {
        return "image".to_owned();
    }
    if tasks.iter().any(|t| t.contains("video")) {
        return "video".to_owned();
    }
    "audio".to_owned()
}

fn extract_arena_overhead_bytes(spec: &serde_json::Value) -> Option<u64> {
    if let Some(mb) = spec
        .get("graph_arena_mb")
        .or_else(|| spec.get("arena_mb"))
        .and_then(|v| v.as_u64())
    {
        return Some(mb.saturating_mul(1024 * 1024));
    }
    // Upstream audio.cpp specs declare arena sizes under `options.session[]` as `*_graph_arena_mb`.
    let session_opts = spec
        .pointer("/options/session")
        .and_then(|v| v.as_array())?;
    let mut sum_mb = 0u64;
    let mut found = false;
    for opt in session_opts {
        let name = opt.get("name").and_then(|v| v.as_str()).unwrap_or("");
        if (name.ends_with("graph_arena_mb") || name.ends_with("arena_mb"))
            && let Some(mb) = opt.get("default").and_then(|v| v.as_u64())
        {
            sum_mb = sum_mb.saturating_add(mb);
            found = true;
        }
    }
    if found && sum_mb > 0 {
        Some(sum_mb.saturating_mul(1024 * 1024))
    } else {
        None
    }
}

struct EffectiveDownloadSpec {
    kind: String,
    repo: Option<String>,
    revision: String,
    gated: bool,
    reason: Option<String>,
}

fn resolve_effective_download_spec(
    spec: &serde_json::Value,
    pkg: &serde_json::Value,
) -> EffectiveDownloadSpec {
    let default_dl = spec
        .pointer("/package_defaults/download")
        .and_then(|v| v.as_object());
    let pkg_dl = pkg.get("download").and_then(|v| v.as_object());

    let kind = pkg_dl
        .and_then(|d| d.get("kind").and_then(|v| v.as_str()))
        .or_else(|| default_dl.and_then(|d| d.get("kind").and_then(|v| v.as_str())))
        .unwrap_or("huggingface_snapshot")
        .to_owned();
    let repo = pkg_dl
        .and_then(|d| d.get("repo").and_then(|v| v.as_str()))
        .or_else(|| default_dl.and_then(|d| d.get("repo").and_then(|v| v.as_str())))
        .or_else(|| {
            spec.get("source_repo")
                .or_else(|| spec.get("repo_id"))
                .and_then(|v| v.as_str())
        })
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(ToOwned::to_owned);
    let revision = pkg_dl
        .and_then(|d| d.get("revision").and_then(|v| v.as_str()))
        .or_else(|| default_dl.and_then(|d| d.get("revision").and_then(|v| v.as_str())))
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .unwrap_or("main")
        .to_owned();
    let gated = pkg_dl
        .and_then(|d| d.get("gated").and_then(|v| v.as_bool()))
        .or_else(|| default_dl.and_then(|d| d.get("gated").and_then(|v| v.as_bool())))
        .or_else(|| spec.get("gated").and_then(|v| v.as_bool()))
        .unwrap_or(false);
    let reason = pkg_dl
        .and_then(|d| d.get("reason").and_then(|v| v.as_str()))
        .or_else(|| default_dl.and_then(|d| d.get("reason").and_then(|v| v.as_str())))
        .map(ToOwned::to_owned);

    EffectiveDownloadSpec {
        kind,
        repo,
        revision,
        gated,
        reason,
    }
}

fn build_file_candidate_urls(
    repo: &str,
    revision: &str,
    hub_path: &str,
    hub_repo_meta: Option<&serde_json::Value>,
    available_hubs: &[String],
    settings: &stravia_worker::WorkerDownloadSettings,
) -> Vec<String> {
    let mut ms_urls = Vec::new();
    let mut hf_mirror_urls = Vec::new();
    let mut hf_official_urls = Vec::new();

    let mut ms_repos = Vec::new();
    if let Some(ms_repo) = hub_repo_meta
        .and_then(|m| m.get("modelscope_repo"))
        .and_then(|v| v.as_str())
        .filter(|s| !s.is_empty())
    {
        ms_repos.push(ms_repo.to_owned());
    }
    for mapped in settings.resolve_modelscope_repos(repo) {
        if !ms_repos.iter().any(|existing| existing == &mapped) {
            ms_repos.push(mapped);
        }
    }

    let has_ms = available_hubs.is_empty()
        || available_hubs.iter().any(|h| h == "modelscope")
        || !ms_repos.is_empty();
    if has_ms {
        for ms_repo in ms_repos {
            ms_urls.push(format!(
                "https://modelscope.cn/models/{ms_repo}/resolve/master/{hub_path}"
            ));
        }
    }

    for mirror in &settings.hf_mirrors {
        let base = mirror.trim().trim_end_matches('/');
        if !base.is_empty() {
            hf_mirror_urls.push(format!("{base}/{repo}/resolve/{revision}/{hub_path}"));
        }
    }
    hf_official_urls.push(format!(
        "https://huggingface.co/{repo}/resolve/{revision}/{hub_path}"
    ));

    let mut ordered = Vec::new();
    match settings.mirror_preference {
        MirrorPreference::PreferGlobal => {
            ordered.extend(hf_official_urls);
            ordered.extend(ms_urls);
            ordered.extend(hf_mirror_urls);
        }
        MirrorPreference::PreferCn | MirrorPreference::Auto => {
            ordered.extend(ms_urls);
            ordered.extend(hf_mirror_urls);
            ordered.extend(hf_official_urls);
        }
    }
    ordered
}

#[allow(clippy::too_many_arguments)]
fn build_discover_model_item(
    spec: &serde_json::Value,
    hub_repos: Option<&serde_json::Map<String, serde_json::Value>>,
    release_published_at: Option<&str>,
    licenses_obj: Option<&serde_json::Map<String, serde_json::Value>>,
    hardware: Option<&HardwareSnapshot>,
    rt_snap: Option<&RuntimeSnapshot>,
    accepted_pairs: &HashSet<(String, String)>,
    download_settings: &stravia_worker::WorkerDownloadSettings,
) -> Option<DiscoverModelItem> {
    let family = spec
        .get("family")
        .or_else(|| spec.get("id"))
        .and_then(|v| v.as_str())
        .unwrap_or_default()
        .to_owned();
    if family.is_empty() {
        return None;
    }

    let mut tasks: Vec<String> = extract_str_array(spec.get("tasks"))
        .into_iter()
        .map(|t| normalize_discover_task(&t))
        .filter(|t| !t.is_empty())
        .collect();
    tasks.sort();
    tasks.dedup();
    if tasks.is_empty()
        && let Some(cat) = spec.get("category").and_then(|v| v.as_str())
    {
        let norm = normalize_discover_task(cat);
        if !norm.is_empty() {
            tasks.push(norm);
        }
    }
    if tasks.is_empty() {
        return None;
    }

    let category = infer_item_category(spec, &tasks);
    let status = spec
        .get("status")
        .and_then(|v| v.as_str())
        .map(|s| s.trim().to_ascii_lowercase())
        .filter(|s| !s.is_empty());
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
            modes
                .iter()
                .any(|m| m.eq_ignore_ascii_case("streaming") || m.eq_ignore_ascii_case("stream"))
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
    let default_repo = spec
        .pointer("/package_defaults/download/repo")
        .or_else(|| spec.get("source_repo"))
        .or_else(|| spec.get("repo_id"))
        .and_then(|v| v.as_str())
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(ToOwned::to_owned);
    let arena_overhead_bytes = extract_arena_overhead_bytes(spec);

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
    let mut item_gated = spec
        .pointer("/package_defaults/download/gated")
        .or_else(|| spec.get("gated"))
        .and_then(|v| v.as_bool())
        .unwrap_or(false);

    let mut packages = Vec::new();
    let mut discovered_repos: Vec<String> = Vec::new();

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

            let dl_spec = resolve_effective_download_spec(spec, pkg);
            if dl_spec.gated {
                item_gated = true;
            }
            if let Some(repo) = &dl_spec.repo
                && !discovered_repos.iter().any(|r| r == repo)
            {
                discovered_repos.push(repo.clone());
            }

            let strip_prefix = pkg
                .get("strip_prefix")
                .and_then(|v| v.as_str())
                .or_else(|| {
                    spec.pointer("/package_defaults/strip_prefix")
                        .and_then(|v| v.as_str())
                });

            let hub_repo_meta = dl_spec
                .repo
                .as_deref()
                .and_then(|r| hub_repos.and_then(|map| map.get(r)));
            let hub_files_obj = hub_repo_meta
                .and_then(|m| m.get("files"))
                .and_then(|v| v.as_object());

            let raw_files = pkg
                .get("files")
                .and_then(|v| v.as_array())
                .cloned()
                .unwrap_or_default();

            let mut resolved_files: Vec<serde_json::Value> = Vec::new();
            let mut sum_weight_bytes = 0u64;
            let mut unresolved_files = 0usize;
            let mut pkg_hubs: HashSet<String> = HashSet::new();

            if dl_spec.kind != "unsupported" {
                for raw_file in &raw_files {
                    if let Some(obj) = raw_file.as_object() {
                        // Legacy or already-structured `ModelDownloadFile` object.
                        if let Some(sz) = obj.get("size_bytes").and_then(|v| v.as_u64()) {
                            sum_weight_bytes = sum_weight_bytes.saturating_add(sz);
                        }
                        resolved_files.push(raw_file.clone());
                    } else if let Some(path_str) = raw_file.as_str() {
                        let norm_path = path_str.trim().trim_start_matches('/');
                        if norm_path.is_empty() {
                            continue;
                        }
                        let file_key = strip_prefix
                            .and_then(|p| norm_path.strip_prefix(p))
                            .unwrap_or(norm_path)
                            .to_owned();
                        if let Some(meta) = hub_files_obj.and_then(|m| m.get(norm_path)) {
                            let size_bytes =
                                meta.get("size_bytes").and_then(|v| v.as_u64()).unwrap_or(0);
                            let checksum = if let Some(sha) = meta
                                .get("sha256")
                                .and_then(|v| v.as_str())
                                .filter(|s| !s.is_empty())
                            {
                                Some(FileChecksum::Sha256 {
                                    sha256: sha.to_owned(),
                                })
                            } else {
                                meta.get("git_blob_sha1")
                                    .and_then(|v| v.as_str())
                                    .filter(|s| !s.is_empty())
                                    .map(|oid| FileChecksum::GitBlobSha1 {
                                        oid: oid.to_owned(),
                                        size: size_bytes,
                                    })
                            };

                            let file_hubs = extract_str_array(meta.get("hubs"));
                            for h in &file_hubs {
                                pkg_hubs.insert(h.clone());
                            }

                            if let (Some(checksum), Some(repo)) =
                                (checksum, dl_spec.repo.as_deref())
                            {
                                let candidate_urls = build_file_candidate_urls(
                                    repo,
                                    &dl_spec.revision,
                                    norm_path,
                                    hub_repo_meta,
                                    &file_hubs,
                                    download_settings,
                                );
                                sum_weight_bytes = sum_weight_bytes.saturating_add(size_bytes);
                                if let Ok(val) = serde_json::to_value(ModelDownloadFile {
                                    file_key,
                                    size_bytes,
                                    checksum,
                                    candidate_urls,
                                    hub_path: Some(norm_path.to_owned()),
                                }) {
                                    resolved_files.push(val);
                                }
                            } else {
                                unresolved_files += 1;
                            }
                        } else {
                            unresolved_files += 1;
                        }
                    }
                }
            }

            let explicit_weight = pkg
                .get("weight_bytes")
                .or_else(|| pkg.get("size_bytes"))
                .and_then(|v| v.as_u64())
                .unwrap_or(0);
            let weight_bytes = if sum_weight_bytes > 0 {
                sum_weight_bytes
            } else {
                explicit_weight
            };

            let (downloadable, download_block_reason) = if dl_spec.kind == "unsupported" {
                (
                    false,
                    Some(
                        dl_spec
                            .reason
                            .unwrap_or_else(|| "unsupported_remote_download".to_owned()),
                    ),
                )
            } else if !resolved_files.is_empty() && unresolved_files == 0 {
                (true, None)
            } else if raw_files.is_empty() && explicit_weight > 0 {
                // Legacy synthetic spec without explicit file list
                (false, Some("metadata_missing".to_owned()))
            } else {
                (false, Some("metadata_missing".to_owned()))
            };

            let pkg_arena = pkg
                .get("arena_mb")
                .and_then(|v| v.as_u64())
                .map(|mb| mb.saturating_mul(1024 * 1024))
                .or(arena_overhead_bytes);
            let fit = estimate_hardware_fit(weight_bytes, pkg_arena, hardware, rt_snap);

            let mut available_hubs: Vec<String> = pkg_hubs.into_iter().collect();
            available_hubs.sort();

            packages.push(DiscoverModelPackage {
                package_id: pkg_id.to_owned(),
                worker_model_id: format!("audiocpp/{pkg_id}"),
                label: pkg
                    .get("display_name")
                    .or_else(|| pkg.get("label"))
                    .and_then(|v| v.as_str())
                    .map(ToOwned::to_owned),
                quant: pkg
                    .get("precision")
                    .or_else(|| pkg.get("quant"))
                    .and_then(|v| v.as_str())
                    .map(ToOwned::to_owned),
                format: pkg
                    .get("format")
                    .and_then(|v| v.as_str())
                    .map(ToOwned::to_owned),
                is_default: pkg
                    .get("default")
                    .and_then(|v| v.as_bool())
                    .unwrap_or(false),
                weight_bytes,
                hardware_fit: fit,
                downloadable,
                download_block_reason,
                source_repo: dl_spec.repo,
                source_revision: Some(dl_spec.revision),
                available_hubs,
                files: resolved_files,
            });
        }
    }

    let source_repo = default_repo.or_else(|| discovered_repos.first().cloned());
    let model_source_key = source_repo
        .clone()
        .unwrap_or_else(|| format!("audiocpp/{family}"));
    let license_accepted = !license_requires_acceptance(license_class, item_gated)
        || license_id
            .as_ref()
            .is_some_and(|lid| accepted_pairs.contains(&(model_source_key.clone(), lid.clone())));

    let downloadable = packages.iter().any(|p| p.downloadable);

    // Prefer hardware fit of downloadable packages so unsupported local-only packages don't mask real fit.
    let best_fit = packages
        .iter()
        .filter(|p| p.downloadable)
        .min_by_key(|p| (fit_rank(p.hardware_fit.tier), !p.is_default))
        .or_else(|| {
            packages
                .iter()
                .min_by_key(|p| (fit_rank(p.hardware_fit.tier), !p.is_default))
        })
        .map(|p| p.hardware_fit.clone())
        .unwrap_or_else(|| {
            let fallback_weight = spec
                .get("weight_bytes")
                .and_then(|v| v.as_u64())
                .unwrap_or(0);
            estimate_hardware_fit(fallback_weight, arena_overhead_bytes, hardware, rt_snap)
        });

    // Resolve `released_at`: explicit spec timestamp -> dedicated hub repo created/updated time -> release published_at.
    let released_at = spec
        .get("released_at")
        .or_else(|| spec.get("created_at"))
        .and_then(|v| v.as_str())
        .map(ToOwned::to_owned)
        .or_else(|| {
            let preferred_repo = discovered_repos
                .iter()
                .find(|r| !r.eq_ignore_ascii_case("audio-cpp/audio.cpp-gguf"))
                .or(source_repo.as_ref())?;
            let meta = hub_repos?.get(preferred_repo)?;
            meta.get("created_at")
                .or_else(|| meta.get("modelscope_created_at"))
                .or_else(|| meta.get("last_modified"))
                .or_else(|| meta.get("modelscope_last_updated"))
                .and_then(|v| v.as_str())
                .map(ToOwned::to_owned)
        })
        .or_else(|| release_published_at.map(ToOwned::to_owned));

    Some(DiscoverModelItem {
        family,
        display_name,
        description,
        engine_id: ENGINE_ID_AUDIO_CPP.to_owned(),
        category,
        status,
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
        gated: item_gated,
        license_accepted,
        released_at,
        featured: false,
        featured_rank: None,
        featured_reason: None,
        downloadable,
        hardware_fit: best_fit,
        packages,
    })
}

fn primary_recommendation_group(item: &DiscoverModelItem) -> String {
    if item.category != "audio" {
        return item.category.clone();
    }
    for task in ["tts", "asr", "music", "edit", "clone"] {
        if item.tasks.iter().any(|t| t == task) {
            return format!("audio:{task}");
        }
    }
    "audio:other".to_owned()
}

fn parse_rfc3339_epoch(ts: Option<&str>) -> i64 {
    ts.and_then(|s| chrono::DateTime::parse_from_rfc3339(s).ok())
        .map(|dt| dt.timestamp())
        .unwrap_or(0)
}

/// Select per-category/task-group featured recent models that run smoothly on THIS machine.
///
/// Eligibility:
/// - `downloadable == true` (has verified hub files + checksums)
/// - `status != "experimental"`
/// - `hardware_fit.tier == Recommended` (or `Compatible` on CPU-only workers)
///
/// Ranking within each group:
/// 1. Recency (`released_at` descending — newly published models first)
/// 2. Official `supported` status before `community`
/// 3. Commercial-friendly license (`CommercialAllowed`) bonus
/// 4. Smaller default footprint tie-breaker
fn assign_featured_recommendations(items: &mut [DiscoverModelItem]) {
    let mut groups: BTreeMap<String, Vec<usize>> = BTreeMap::new();
    for (idx, item) in items.iter().enumerate() {
        let is_experimental = item
            .status
            .as_deref()
            .is_some_and(|s| s.eq_ignore_ascii_case("experimental"));
        let is_cpu_only = item
            .hardware_fit
            .active_backend
            .as_deref()
            .is_some_and(|b| b.eq_ignore_ascii_case("cpu"));
        let fit_eligible = item.hardware_fit.tier == HardwareFitTier::Recommended
            || (is_cpu_only && item.hardware_fit.tier == HardwareFitTier::Compatible);
        if item.downloadable && !is_experimental && fit_eligible {
            groups
                .entry(primary_recommendation_group(item))
                .or_default()
                .push(idx);
        }
    }

    for (_group, mut indices) in groups {
        indices.sort_by(|&a, &b| {
            let ia = &items[a];
            let ib = &items[b];
            let ts_a = parse_rfc3339_epoch(ia.released_at.as_deref());
            let ts_b = parse_rfc3339_epoch(ib.released_at.as_deref());
            let supp_a = ia.status.as_deref() == Some("supported");
            let supp_b = ib.status.as_deref() == Some("supported");
            let comm_a = ia.license_class == ModelLicenseClass::CommercialAllowed;
            let comm_b = ib.license_class == ModelLicenseClass::CommercialAllowed;
            let best_wt_a = ia
                .packages
                .iter()
                .filter(|p| p.downloadable && p.weight_bytes > 0)
                .map(|p| p.weight_bytes)
                .min()
                .unwrap_or(u64::MAX);
            let best_wt_b = ib
                .packages
                .iter()
                .filter(|p| p.downloadable && p.weight_bytes > 0)
                .map(|p| p.weight_bytes)
                .min()
                .unwrap_or(u64::MAX);

            ts_b.cmp(&ts_a)
                .then_with(|| supp_b.cmp(&supp_a))
                .then_with(|| comm_b.cmp(&comm_a))
                .then_with(|| best_wt_a.cmp(&best_wt_b))
                .then_with(|| ia.display_name.cmp(&ib.display_name))
        });

        for (rank_idx, item_idx) in indices.into_iter().take(MAX_FEATURED_PER_GROUP).enumerate() {
            let item = &mut items[item_idx];
            item.featured = true;
            item.featured_rank = Some((rank_idx + 1) as u32);
            item.featured_reason =
                Some(if item.hardware_fit.tier == HardwareFitTier::Recommended {
                    "new_release_optimal_fit".to_owned()
                } else {
                    "new_release_compatible_fit".to_owned()
                });
        }
    }
}

fn compare_discover_items(a: &DiscoverModelItem, b: &DiscoverModelItem) -> std::cmp::Ordering {
    b.featured
        .cmp(&a.featured)
        .then_with(|| {
            a.featured_rank
                .unwrap_or(u32::MAX)
                .cmp(&b.featured_rank.unwrap_or(u32::MAX))
        })
        .then_with(|| b.downloadable.cmp(&a.downloadable))
        .then_with(|| fit_rank(a.hardware_fit.tier).cmp(&fit_rank(b.hardware_fit.tier)))
        .then_with(|| {
            parse_rfc3339_epoch(b.released_at.as_deref())
                .cmp(&parse_rfc3339_epoch(a.released_at.as_deref()))
        })
        .then_with(|| {
            a.display_name
                .to_ascii_lowercase()
                .cmp(&b.display_name.to_ascii_lowercase())
        })
}

fn compute_discover_facets(items: &[DiscoverModelItem]) -> DiscoverFacets {
    let mut cat_counts: BTreeMap<String, usize> = BTreeMap::new();
    let mut task_counts: BTreeMap<String, usize> = BTreeMap::new();
    let mut engine_counts: BTreeMap<String, usize> = BTreeMap::new();
    let mut lang_set: BTreeMap<String, ()> = BTreeMap::new();

    for item in items {
        *cat_counts.entry(item.category.clone()).or_insert(0) += 1;
        *engine_counts.entry(item.engine_id.clone()).or_insert(0) += 1;
        for t in &item.tasks {
            *task_counts.entry(t.clone()).or_insert(0) += 1;
        }
        for l in &item.languages {
            let norm = l.trim().to_ascii_lowercase();
            if !norm.is_empty() {
                lang_set.insert(norm, ());
            }
        }
    }

    DiscoverFacets {
        categories: cat_counts
            .into_iter()
            .map(|(value, count)| DiscoverFacetCount { value, count })
            .collect(),
        tasks: task_counts
            .into_iter()
            .map(|(value, count)| DiscoverFacetCount { value, count })
            .collect(),
        engines: engine_counts
            .into_iter()
            .map(|(value, count)| DiscoverFacetCount { value, count })
            .collect(),
        languages: lang_set.into_keys().collect(),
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

fn is_gguf(path: &str) -> bool {
    path.rsplit_once('.')
        .is_some_and(|(_, ext)| ext.eq_ignore_ascii_case("gguf"))
}

fn build_hub_resolved_repo_view(
    engine: Engine,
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
        .filter(|f| {
            if engine == Engine::LLAMA {
                is_gguf(&f.path)
            } else {
                is_weight_file(&f.path)
            }
        })
        .map(|f| HubResolvedVariant {
            filename: f.path.clone(),
            size_bytes: f.size_bytes,
            checksum: f.checksum.clone(),
            hardware_fit: estimate_engine_fit(engine, f.size_bytes, None, hardware, runtime),
        })
        .collect();

    let hardware_fit = variants
        .iter()
        .min_by_key(|v| fit_rank(v.hardware_fit.tier))
        .map(|v| v.hardware_fit.clone())
        .unwrap_or_else(|| {
            let bytes = if engine == Engine::LLAMA {
                0
            } else {
                repo.files
                    .iter()
                    .fold(0u64, |total, f| total.saturating_add(f.size_bytes))
            };
            estimate_engine_fit(engine, bytes, None, hardware, runtime)
        });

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

    #[tokio::test]
    async fn catalog_write_failure_preserves_previous_snapshot() -> anyhow::Result<()> {
        use axum::{Json, Router};
        use stravia_worker::{GitHubAudioCppSource, WorkerEngineUpstreamSource, WorkerStore};

        let app = Router::new().fallback(|| async {
            (
                [("etag", "\"new\"")],
                Json(serde_json::json!({"tree":[],"truncated":false})),
            )
        });
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
        let base = format!("http://{}", listener.local_addr()?);
        let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        let source = GitHubAudioCppSource::with_base_urls(
            reqwest::Client::new(),
            &base,
            &base,
            &base,
            &base,
        );
        let bundle = source
            .fetch_engine_specs(ENGINE_ID_AUDIO_CPP, "v1", None)
            .await?
            .unwrap();
        server.abort();
        let pool = stravia_core::test_support::migrated_sqlite_pool_unleased().await?;
        let storage = stravia_core::storage::SqliteStorage::from_pool(pool.clone());
        let mut previous = bundle.clone();
        previous.etag = Some("\"old\"".into());
        previous.specs_json = serde_json::json!([{"family":"existing"}]);
        let saved = save_engine_specs(&storage, previous).await?;
        sqlx::query("CREATE TRIGGER reject_refresh BEFORE UPDATE ON worker_engine_spec_caches BEGIN SELECT RAISE(ABORT, 'write failed'); END")
            .execute(&pool).await?;
        assert!(save_engine_specs(&storage, bundle).await.is_err());
        let cached = storage
            .get_engine_spec_cache(ENGINE_ID_AUDIO_CPP, "v1")
            .await?
            .unwrap();
        assert_eq!(cached.etag, saved.etag);
        assert_eq!(cached.specs_json, saved.specs_json);
        assert_eq!(cached.fetched_at, saved.fetched_at);
        Ok(())
    }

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
        use std::sync::Arc;
        use stravia_core::config::GatewayConfig;
        use stravia_worker_contract::{DeploymentMode, NodePolicy, WorkerAdminState};

        let dir = tempfile::tempdir()?;
        let storage = Arc::new(stravia_core::storage::memory::MemoryStorage::new(
            Vec::new(),
            Vec::new(),
            Vec::new(),
        ));
        let gw = stravia_core::Gateway::builder(GatewayConfig {
            data_dir: dir.path().to_path_buf(),
            ..Default::default()
        })
        .storage(storage)
        .build()
        .await?;

        let worker = gw
            .storage
            .workers()
            .create_worker(stravia_worker::CreateWorker {
                name: "w-admin-dl".to_owned(),
                deployment_mode: DeploymentMode::Remote,
                notes: String::new(),
                tags: Vec::new(),
                admin_state: WorkerAdminState::Active,
                node_policy: NodePolicy::default(),
                cost_config_json: None,
            })
            .await?;

        let admin = crate::AdminService::new(gw.clone());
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
            .enqueue_worker_model_download(&worker.id, mk_req("llama.cpp", "shared-model"))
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

        // 有进度的暂停任务走 Running 分支；离线时恢复指令未送达，但状态已持久化。
        let store = gw.storage.workers();
        store
            .transition_download_job(
                &job1.id,
                TransitionDownloadJob {
                    expected_statuses: vec![WorkerDownloadJobStatus::Queued],
                    next_status: WorkerDownloadJobStatus::Paused,
                    stage: Some(Some(WorkerDownloadJobStage::Downloading)),
                    downloaded_bytes: Some(1),
                    total_bytes: None,
                    selected_mirror: None,
                    increment_retry_count: false,
                    error_code: None,
                    error_message: None,
                },
                chrono::Utc::now().timestamp_millis(),
            )
            .await?
            .expect("queued job");
        let failure = admin
            .resume_worker_model_download(&worker.id, &job1.id)
            .await
            .unwrap_err();
        assert!(failure.is::<crate::OperationCommitted>());
        assert_eq!(
            store.get_download_job(&job1.id).await?.unwrap().status,
            WorkerDownloadJobStatus::Running
        );

        Ok(())
    }

    #[test]
    fn size_unknown_fit_never_falsely_marks_zero_weight_as_recommended() {
        let hw = sample_hardware(Some(24), 64);
        let rt = sample_runtime(Some("cuda"));
        let est = estimate_hardware_fit(0, None, Some(&hw), Some(&rt));
        assert_eq!(est.tier, HardwareFitTier::SizeUnknown);
        assert_eq!(est.estimated_vram_bytes, 0);
    }

    #[test]
    fn parses_audio_cpp_schema_joins_hub_files_and_ranks_featured_recent_models() {
        let hw = sample_hardware(Some(12), 32);
        let rt = sample_runtime(Some("cuda"));
        let settings = stravia_worker::WorkerDownloadSettings::default();
        assert_eq!(
            settings.resolve_modelscope_repos("audio-cpp/audio.cpp-gguf"),
            vec![
                "audio-cpp/audio.cpp-gguf".to_owned(),
                "HereIsMark/audio.cpp-gguf".to_owned(),
            ]
        );
        assert_eq!(
            settings.resolve_modelscope_repos("audio-cpp/VibeVoice-7B-GGUF"),
            vec!["audio-cpp/VibeVoice-7B-GGUF".to_owned()]
        );

        let hub_repos_val = serde_json::json!({
            "audio-cpp/audio.cpp-gguf": {
                "repo": "audio-cpp/audio.cpp-gguf",
                "revision": "main",
                "modelscope_repo": "audio-cpp/audio.cpp-gguf",
                "created_at": "2026-07-14T05:56:32.000Z",
                "last_modified": "2026-12-08T11:28:59.000Z",
                "files": {
                    "Qwen3-TTS/qwen3-tts-1.7b-q8_0.gguf": {
                        "size_bytes": 1_950_000_000u64,
                        "sha256": "1111111111111111111111111111111111111111111111111111111111111111",
                        "hubs": ["modelscope", "huggingface"]
                    },
                    "Legacy-TTS/old-tts-q8_0.gguf": {
                        "size_bytes": 800_000_000u64,
                        "sha256": "2222222222222222222222222222222222222222222222222222222222222222",
                        "hubs": ["modelscope", "huggingface"]
                    }
                }
            },
            "audio-cpp/New-TTS-2026-GGUF": {
                "repo": "audio-cpp/New-TTS-2026-GGUF",
                "revision": "main",
                "modelscope_repo": "audio-cpp/New-TTS-2026-GGUF",
                "created_at": "2026-12-07T10:00:00Z",
                "files": {
                    "model-q8_0.gguf": {
                        "size_bytes": 1_200_000_000u64,
                        "sha256": "3333333333333333333333333333333333333333333333333333333333333333",
                        "hubs": ["modelscope", "huggingface"]
                    }
                }
            }
        });
        let hub_repos = hub_repos_val.as_object();
        let accepted = HashSet::new();

        let new_tts_spec = serde_json::json!({
            "family": "new_tts_2026",
            "display_name": "New TTS 2026",
            "category": "tts",
            "status": "supported",
            "tasks": ["tts"],
            "languages": ["zh", "en"],
            "options": {
                "session": [
                    { "name": "lm_graph_arena_mb", "default": 256 },
                    { "name": "vocoder_graph_arena_mb", "default": 128 }
                ]
            },
            "package_defaults": {
                "download": {
                    "kind": "huggingface_snapshot",
                    "repo": "audio-cpp/New-TTS-2026-GGUF",
                    "revision": "main",
                    "gated": false
                }
            },
            "packages": [
                {
                    "id": "new_tts_q8_0",
                    "display_name": "New TTS Q8_0",
                    "default": true,
                    "format": "gguf",
                    "precision": "q8_0",
                    "files": ["model-q8_0.gguf"]
                },
                {
                    "id": "new_tts_local_only",
                    "display_name": "Local Convert Only",
                    "download": {
                        "kind": "unsupported",
                        "reason": "Requires local conversion"
                    },
                    "files": []
                }
            ]
        });

        let older_tts_spec = serde_json::json!({
            "family": "qwen3_tts",
            "display_name": "Qwen3-TTS",
            "category": "tts",
            "status": "supported",
            "tasks": ["tts", "clone"],
            "languages": ["zh", "en"],
            "package_defaults": {
                "download": {
                    "kind": "huggingface_snapshot",
                    "repo": "audio-cpp/audio.cpp-gguf",
                    "revision": "main"
                }
            },
            "packages": [
                {
                    "id": "qwen3_tts_1_7b_q8_0",
                    "display_name": "Qwen3-TTS 1.7B Q8_0",
                    "default": true,
                    "format": "gguf",
                    "precision": "q8_0",
                    "strip_prefix": "Qwen3-TTS/",
                    "files": ["Qwen3-TTS/qwen3-tts-1.7b-q8_0.gguf"]
                }
            ]
        });

        let mut items = vec![
            build_discover_model_item(
                &older_tts_spec,
                hub_repos,
                Some("2026-11-30T20:00:00Z"),
                None,
                Some(&hw),
                Some(&rt),
                &accepted,
                &settings,
            )
            .unwrap(),
            build_discover_model_item(
                &new_tts_spec,
                hub_repos,
                Some("2026-11-30T20:00:00Z"),
                None,
                Some(&hw),
                Some(&rt),
                &accepted,
                &settings,
            )
            .unwrap(),
        ];

        // Verify exact resolved weight, strip_prefix file_key, ModelScope-first candidate URLs, and unsupported block.
        let qwen = &items[0];
        assert!(qwen.downloadable);
        assert_eq!(qwen.packages[0].weight_bytes, 1_950_000_000);
        assert_eq!(qwen.packages[0].quant.as_deref(), Some("q8_0"));
        assert_eq!(
            qwen.packages[0].files[0]["file_key"],
            "qwen3-tts-1.7b-q8_0.gguf"
        );
        assert!(
            qwen.packages[0].files[0]["candidate_urls"][0]
                .as_str()
                .unwrap()
                .starts_with("https://modelscope.cn/models/audio-cpp/audio.cpp-gguf/")
        );

        let new_tts = &items[1];
        assert!(new_tts.downloadable);
        assert!(new_tts.packages[0].downloadable);
        assert!(!new_tts.packages[1].downloadable);
        assert_eq!(
            new_tts.packages[1].download_block_reason.as_deref(),
            Some("Requires local conversion")
        );
        // Arena sum = 256 + 128 = 384 MiB
        assert_eq!(
            new_tts.packages[0].hardware_fit.estimated_vram_bytes,
            compute_estimated_vram_bytes(1_200_000_000, Some(384 * 1024 * 1024))
        );

        assign_featured_recommendations(&mut items);
        items.sort_by(compare_discover_items);
        // Newer 2026-12-07 model MUST rank #1 featured ahead of 2026-07-14 model!
        assert_eq!(items[0].family, "new_tts_2026");
        assert!(items[0].featured);
        assert_eq!(items[0].featured_rank, Some(1));
        assert_eq!(items[1].family, "qwen3_tts");
        assert!(items[1].featured);
        assert_eq!(items[1].featured_rank, Some(2));
    }
}
