//! 模型管理 HTTP 边界。节点协议允许扩展字段，管理写入则拒绝未知字段。
#![allow(dead_code)]
use super::schema::{
    EngineSpecSourceKind, MirrorPreference, WorkerDownloadJobStage, WorkerDownloadJobStatus,
};
use serde::Deserialize;
use stravia_admin::worker_models as models;
use stravia_worker_contract as wire;
use utoipa::ToSchema;

fn default_true() -> bool {
    true
}
fn present<'de, T: Deserialize<'de>, D: serde::Deserializer<'de>>(
    d: D,
) -> Result<Option<Option<T>>, D::Error> {
    Option::deserialize(d).map(Some)
}

#[derive(ToSchema, Deserialize)]
#[serde(rename_all = "snake_case")]
pub(super) enum HardwareFitTier {
    Recommended,
    Compatible,
    InsufficientMemory,
    EngineUnavailable,
    SizeUnknown,
}
impl From<HardwareFitTier> for models::HardwareFitTier {
    fn from(v: HardwareFitTier) -> Self {
        match v {
            HardwareFitTier::Recommended => Self::Recommended,
            HardwareFitTier::Compatible => Self::Compatible,
            HardwareFitTier::InsufficientMemory => Self::InsufficientMemory,
            HardwareFitTier::EngineUnavailable => Self::EngineUnavailable,
            HardwareFitTier::SizeUnknown => Self::SizeUnknown,
        }
    }
}

#[derive(ToSchema)]
pub(super) struct HardwareFitEstimate {
    pub(super) tier: HardwareFitTier,
    pub(super) estimated_vram_bytes: u64,
    #[schema(nullable = false)]
    pub(super) available_memory_bytes: Option<u64>,
    #[schema(nullable = false)]
    pub(super) active_backend: Option<String>,
    pub(super) reason: String,
}

#[derive(ToSchema, Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct UpdateWorkerModelRequest {
    #[serde(default)]
    pub(super) selection_policy: Option<String>,
    #[serde(default, deserialize_with = "present")]
    pub(super) display_name: Option<Option<String>>,
    #[serde(default)]
    pub(super) defaults_json: Option<serde_json::Value>,
    #[serde(default, deserialize_with = "present")]
    pub(super) cost_config_json: Option<Option<serde_json::Value>>,
}
impl From<UpdateWorkerModelRequest> for models::UpdateWorkerModelRequest {
    fn from(req: UpdateWorkerModelRequest) -> Self {
        Self {
            selection_policy: req.selection_policy,
            display_name: req.display_name,
            defaults_json: req.defaults_json,
            cost_config_json: req.cost_config_json,
        }
    }
}

#[derive(ToSchema, Deserialize, utoipa::IntoParams)]
#[into_params(parameter_in=Query)]
#[serde(deny_unknown_fields)]
pub(super) struct DeleteWorkerModelQuery {
    #[serde(default)]
    pub(super) run_gc: bool,
}

#[derive(ToSchema)]
pub(super) struct WorkerModelDeleteResult {
    pub(super) deleted: bool,
    pub(super) reclaimed_bytes: u64,
}

#[derive(ToSchema)]
pub(super) struct ModelUpdateChangedFile {
    pub(super) path: String,
    pub(super) size_bytes: u64,
    #[schema(nullable = false)]
    pub(super) checksum: Option<FileChecksum>,
}

#[derive(ToSchema)]
pub(super) struct ModelCheckUpdateResponse {
    pub(super) has_update: bool,
    pub(super) net_download_bytes: u64,
    pub(super) changed_files: Vec<ModelUpdateChangedFile>,
    #[schema(nullable = false)]
    pub(super) current_revision: Option<String>,
    #[schema(nullable = false)]
    pub(super) remote_revision: Option<String>,
}

#[derive(ToSchema, Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct ProbeLocalModelsApiRequest {
    pub(super) path: String,
    /// A local file must be probed with the same engine used for import.
    pub(super) engine_id: String,
}
impl From<ProbeLocalModelsApiRequest> for models::ProbeLocalModelsApiRequest {
    fn from(req: ProbeLocalModelsApiRequest) -> Self {
        Self {
            path: req.path,
            engine_id: req.engine_id,
        }
    }
}

#[derive(ToSchema, Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct ImportLocalModelsApiRequest {
    pub(super) engine_id: String,
    pub(super) worker_model_id: String,
    pub(super) source_paths: Vec<String>,
    #[serde(default = "default_true")]
    pub(super) copy_into_pool: bool,
}
impl From<ImportLocalModelsApiRequest> for models::ImportLocalModelsApiRequest {
    fn from(req: ImportLocalModelsApiRequest) -> Self {
        Self {
            engine_id: req.engine_id,
            worker_model_id: req.worker_model_id,
            source_paths: req.source_paths,
            copy_into_pool: req.copy_into_pool,
        }
    }
}

#[derive(ToSchema, Deserialize, Default)]
#[serde(deny_unknown_fields)]
pub(super) struct StorageGcApiRequest {
    #[serde(default)]
    pub(super) dry_run: bool,
    #[serde(default)]
    pub(super) prune_stale_staging: bool,
}
impl From<StorageGcApiRequest> for models::StorageGcApiRequest {
    fn from(req: StorageGcApiRequest) -> Self {
        Self {
            dry_run: req.dry_run,
            prune_stale_staging: req.prune_stale_staging,
        }
    }
}

#[derive(ToSchema, Deserialize, utoipa::IntoParams)]
#[into_params(parameter_in=Query)]
#[serde(deny_unknown_fields)]
pub(super) struct WorkerModelDiscoverQuery {
    #[serde(default)]
    pub(super) engine: Option<String>,
    #[serde(default)]
    pub(super) category: Option<String>,
    #[serde(default)]
    pub(super) task: Option<String>,
    #[serde(default)]
    pub(super) language: Option<String>,
    #[serde(default)]
    pub(super) streaming: Option<bool>,
    #[serde(default)]
    pub(super) fit: Option<HardwareFitTier>,
    #[serde(default)]
    pub(super) downloadable_only: Option<bool>,
    #[serde(default)]
    pub(super) refresh: Option<bool>,
}
impl From<WorkerModelDiscoverQuery> for models::WorkerModelDiscoverQuery {
    fn from(req: WorkerModelDiscoverQuery) -> Self {
        Self {
            engine: req.engine,
            category: req.category,
            task: req.task,
            language: req.language,
            streaming: req.streaming,
            fit: req.fit.map(Into::into),
            downloadable_only: req.downloadable_only,
            refresh: req.refresh,
        }
    }
}

#[derive(ToSchema)]
pub(super) struct DiscoverFacetCount {
    pub(super) value: String,
    pub(super) count: usize,
}

#[derive(ToSchema)]
pub(super) struct DiscoverFacets {
    pub(super) categories: Vec<DiscoverFacetCount>,
    pub(super) tasks: Vec<DiscoverFacetCount>,
    pub(super) engines: Vec<DiscoverFacetCount>,
    pub(super) languages: Vec<String>,
}

#[derive(ToSchema)]
pub(super) struct DiscoverEngineSummary {
    pub(super) engine_id: String,
    pub(super) display_name: String,
    pub(super) installed: bool,
    #[schema(nullable = false)]
    pub(super) installed_version: Option<String>,
    #[schema(nullable = false)]
    pub(super) latest_tag: Option<String>,
    pub(super) categories: Vec<String>,
    pub(super) model_count: usize,
}

#[derive(ToSchema)]
pub(super) struct DiscoverModelPackage {
    pub(super) package_id: String,
    pub(super) worker_model_id: String,
    #[schema(nullable = false)]
    pub(super) label: Option<String>,
    #[schema(nullable = false)]
    pub(super) quant: Option<String>,
    #[schema(nullable = false)]
    pub(super) format: Option<String>,
    pub(super) is_default: bool,
    pub(super) weight_bytes: u64,
    pub(super) hardware_fit: HardwareFitEstimate,
    pub(super) downloadable: bool,
    #[schema(nullable = false)]
    pub(super) download_block_reason: Option<String>,
    #[schema(nullable = false)]
    pub(super) source_repo: Option<String>,
    #[schema(nullable = false)]
    pub(super) source_revision: Option<String>,
    pub(super) available_hubs: Vec<String>,
    pub(super) files: Vec<serde_json::Value>,
}

#[derive(ToSchema)]
pub(super) struct DiscoverModelItem {
    pub(super) family: String,
    pub(super) display_name: String,
    pub(super) description: String,
    pub(super) engine_id: String,
    /// Top-level modality category (`audio`, `text`, `image`, `video`).
    pub(super) category: String,
    /// Upstream support tier (`supported`, `community`, `experimental`).
    #[schema(nullable = false)]
    pub(super) status: Option<String>,
    pub(super) tasks: Vec<String>,
    pub(super) languages: Vec<String>,
    pub(super) supports_streaming: bool,
    pub(super) builtin_voices: Vec<String>,
    #[schema(nullable = false)]
    pub(super) default_voice: Option<String>,
    #[schema(nullable = false)]
    pub(super) source_repo: Option<String>,
    pub(super) model_source_key: String,
    #[schema(nullable = false)]
    pub(super) license_id: Option<String>,
    pub(super) license_class: ModelLicenseClass,
    #[schema(nullable = false)]
    pub(super) license_url: Option<String>,
    pub(super) gated: bool,
    pub(super) license_accepted: bool,
    #[schema(nullable = false)]
    pub(super) released_at: Option<String>,
    pub(super) featured: bool,
    #[schema(nullable = false)]
    pub(super) featured_rank: Option<u32>,
    #[schema(nullable = false)]
    pub(super) featured_reason: Option<String>,
    pub(super) downloadable: bool,
    pub(super) hardware_fit: HardwareFitEstimate,
    pub(super) packages: Vec<DiscoverModelPackage>,
}

#[derive(ToSchema)]
pub(super) struct WorkerModelDiscoverResponse {
    pub(super) worker_id: String,
    pub(super) engine_id: String,
    #[schema(nullable = false)]
    pub(super) engine_tag: Option<String>,
    pub(super) source_kind: EngineSpecSourceKind,
    pub(super) source_degraded: bool,
    #[schema(nullable = false)]
    pub(super) degraded_reason: Option<String>,
    #[schema(nullable = false)]
    pub(super) cached_at: Option<i64>,
    pub(super) engines: Vec<DiscoverEngineSummary>,
    pub(super) facets: DiscoverFacets,
    pub(super) items: Vec<DiscoverModelItem>,
}

#[derive(ToSchema, Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct HubResolveApiRequest {
    /// Target engine for variant filtering and hardware estimates.
    pub(super) engine_id: String,
    #[serde(default)]
    #[schema(value_type=Option<HubKind>)]
    pub(super) hub: Option<wire::HubKind>,
    #[serde(default)]
    pub(super) query: Option<String>,
    #[serde(default)]
    pub(super) repo_id: Option<String>,
    #[serde(default)]
    pub(super) revision: Option<String>,
    #[serde(default)]
    pub(super) endpoint_base_url: Option<String>,
    #[serde(default)]
    pub(super) include_readme: Option<bool>,
    #[serde(default)]
    pub(super) delegate_to_worker: Option<bool>,
    #[serde(default)]
    pub(super) limit: Option<u32>,
}
impl From<HubResolveApiRequest> for models::HubResolveApiRequest {
    fn from(req: HubResolveApiRequest) -> Self {
        Self {
            engine_id: req.engine_id,
            hub: req.hub,
            query: req.query,
            repo_id: req.repo_id,
            revision: req.revision,
            endpoint_base_url: req.endpoint_base_url,
            include_readme: req.include_readme,
            delegate_to_worker: req.delegate_to_worker,
            limit: req.limit,
        }
    }
}

#[derive(ToSchema)]
pub(super) struct HubResolvedVariant {
    pub(super) filename: String,
    pub(super) size_bytes: u64,
    #[schema(nullable = false)]
    pub(super) checksum: Option<FileChecksum>,
    pub(super) hardware_fit: HardwareFitEstimate,
}

#[derive(ToSchema)]
pub(super) struct HubResolvedRepoView {
    pub(super) hub: HubKind,
    pub(super) repo_id: String,
    #[schema(nullable = false)]
    pub(super) revision: Option<String>,
    pub(super) model_source_key: String,
    #[schema(nullable = false)]
    pub(super) license_id: Option<String>,
    pub(super) license_class: ModelLicenseClass,
    pub(super) gated: bool,
    pub(super) license_accepted: bool,
    pub(super) gated_token_configured: bool,
    pub(super) tags: Vec<String>,
    #[schema(nullable = false)]
    pub(super) downloads: Option<u64>,
    #[schema(nullable = false)]
    pub(super) likes: Option<u64>,
    pub(super) files: Vec<HubFileEntry>,
    pub(super) variants: Vec<HubResolvedVariant>,
    pub(super) hardware_fit: HardwareFitEstimate,
}

#[derive(ToSchema)]
pub(super) struct HubResolveApiResponse {
    pub(super) hub: HubKind,
    pub(super) delegated_to_worker: bool,
    pub(super) repos: Vec<HubResolvedRepoView>,
}

#[derive(ToSchema, Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct ModelCardApiRequest {
    /// Target engine; only audio models use the audio.cpp catalog.
    pub(super) engine_id: String,
    #[serde(default)]
    #[schema(value_type=Option<HubKind>)]
    pub(super) hub: Option<wire::HubKind>,
    pub(super) repo_id: String,
    #[serde(default)]
    pub(super) revision: Option<String>,
    #[serde(default)]
    pub(super) engine_family: Option<String>,
    #[serde(default)]
    pub(super) endpoint_base_url: Option<String>,
    #[serde(default)]
    pub(super) delegate_to_worker: Option<bool>,
}
impl From<ModelCardApiRequest> for models::ModelCardApiRequest {
    fn from(req: ModelCardApiRequest) -> Self {
        Self {
            engine_id: req.engine_id,
            hub: req.hub,
            repo_id: req.repo_id,
            revision: req.revision,
            engine_family: req.engine_family,
            endpoint_base_url: req.endpoint_base_url,
            delegate_to_worker: req.delegate_to_worker,
        }
    }
}

#[derive(ToSchema)]
pub(super) struct ModelCardApiResponse {
    pub(super) hub: HubKind,
    pub(super) repo_id: String,
    #[schema(nullable = false)]
    pub(super) revision: Option<String>,
    pub(super) model_source_key: String,
    pub(super) sanitized_markdown: String,
    pub(super) blocked_external_images: usize,
    pub(super) stripped_html_tags: usize,
    #[schema(nullable = false)]
    pub(super) license_id: Option<String>,
    pub(super) license_class: ModelLicenseClass,
    #[schema(nullable = false)]
    pub(super) license_url: Option<String>,
    pub(super) gated: bool,
    pub(super) license_accepted: bool,
    pub(super) gated_token_configured: bool,
    pub(super) tasks: Vec<String>,
    pub(super) languages: Vec<String>,
    pub(super) supports_streaming: bool,
    pub(super) builtin_voices: Vec<String>,
    #[schema(nullable = false)]
    pub(super) default_voice: Option<String>,
    pub(super) variants: Vec<HubResolvedVariant>,
    pub(super) hardware_fit: HardwareFitEstimate,
}

#[derive(ToSchema, Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct RecordLicenseAcceptanceRequest {
    pub(super) model_source_key: String,
    pub(super) license_id: String,
    #[serde(default)]
    pub(super) accepted_by: Option<String>,
}
impl From<RecordLicenseAcceptanceRequest> for models::RecordLicenseAcceptanceRequest {
    fn from(req: RecordLicenseAcceptanceRequest) -> Self {
        Self {
            model_source_key: req.model_source_key,
            license_id: req.license_id,
            accepted_by: req.accepted_by,
        }
    }
}

#[derive(ToSchema, Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct EnqueueModelDownloadRequest {
    pub(super) engine_id: String,
    pub(super) worker_model_id: String,
    pub(super) files: Vec<ModelDownloadFile>,
    #[serde(default)]
    pub(super) source_metadata: Option<ModelSourceMetadata>,
    #[serde(default)]
    pub(super) model_source_key: Option<String>,
    #[serde(default)]
    pub(super) license_id: Option<String>,
    #[serde(default)]
    #[schema(value_type=Option<ModelLicenseClass>)]
    pub(super) license_class: Option<wire::ModelLicenseClass>,
    #[serde(default)]
    pub(super) license_url: Option<String>,
    #[serde(default)]
    pub(super) gated: Option<bool>,
    #[serde(default)]
    pub(super) private_repo: Option<bool>,
    #[serde(default)]
    #[schema(value_type=Option<HubKind>)]
    pub(super) hub: Option<wire::HubKind>,
    #[serde(default)]
    #[schema(value_type=Option<MirrorPreference>)]
    pub(super) mirror_preference: Option<wire::MirrorPreference>,
    #[serde(default)]
    pub(super) concurrency: Option<u32>,
    #[serde(default)]
    pub(super) max_download_bytes_per_sec: Option<u64>,
}
impl From<EnqueueModelDownloadRequest> for models::EnqueueModelDownloadRequest {
    fn from(req: EnqueueModelDownloadRequest) -> Self {
        Self {
            engine_id: req.engine_id,
            worker_model_id: req.worker_model_id,
            files: req.files.into_iter().map(Into::into).collect(),
            source_metadata: req.source_metadata.map(Into::into),
            model_source_key: req.model_source_key,
            license_id: req.license_id,
            license_class: req.license_class,
            license_url: req.license_url,
            gated: req.gated,
            private_repo: req.private_repo,
            hub: req.hub,
            mirror_preference: req.mirror_preference,
            concurrency: req.concurrency,
            max_download_bytes_per_sec: req.max_download_bytes_per_sec,
        }
    }
}

#[derive(ToSchema, Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct ModelDownloadFile {
    pub(super) file_key: String,
    pub(super) size_bytes: u64,
    pub(super) checksum: FileChecksum,
    #[serde(default)]
    pub(super) candidate_urls: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(super) hub_path: Option<String>,
}
impl From<ModelDownloadFile> for wire::ModelDownloadFile {
    fn from(req: ModelDownloadFile) -> Self {
        Self {
            file_key: req.file_key,
            size_bytes: req.size_bytes,
            checksum: req.checksum.into(),
            candidate_urls: req.candidate_urls,
            hub_path: req.hub_path,
        }
    }
}

#[derive(ToSchema, Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct ModelSourceMetadata {
    #[schema(value_type=ModelSourceKind)]
    pub(super) source_kind: wire::ModelSourceKind,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(super) source_repo: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(super) source_revision: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(super) license_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[schema(value_type=Option<ModelLicenseClass>)]
    pub(super) license_class: Option<wire::ModelLicenseClass>,
    #[serde(default)]
    pub(super) gated: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(super) manifest_digest: Option<String>,
}
impl From<ModelSourceMetadata> for wire::ModelSourceMetadata {
    fn from(req: ModelSourceMetadata) -> Self {
        Self {
            source_kind: req.source_kind,
            source_repo: req.source_repo,
            source_revision: req.source_revision,
            license_id: req.license_id,
            license_class: req.license_class,
            gated: req.gated,
            manifest_digest: req.manifest_digest,
        }
    }
}

#[derive(ToSchema, Deserialize)]
#[serde(deny_unknown_fields)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub(super) enum FileChecksum {
    Sha256 { sha256: String },
    GitBlobSha1 { oid: String, size: u64 },
}
impl From<FileChecksum> for wire::FileChecksum {
    fn from(v: FileChecksum) -> Self {
        match v {
            FileChecksum::Sha256 { sha256 } => Self::Sha256 { sha256 },
            FileChecksum::GitBlobSha1 { oid, size } => Self::GitBlobSha1 { oid, size },
        }
    }
}

#[derive(ToSchema)]
#[serde(rename_all = "snake_case")]
pub(super) enum ModelLicenseClass {
    CommercialAllowed,
    Conditional,
    NonCommercial,
    Unclear,
    Unknown,
}

#[derive(ToSchema)]
#[serde(rename_all = "snake_case")]
pub(super) enum ModelSourceKind {
    EngineSpec,
    #[serde(rename = "hf")]
    HuggingFace,
    #[serde(rename = "modelscope")]
    ModelScope,
    Local,
    Unknown,
}

#[derive(ToSchema)]
#[serde(rename_all = "snake_case")]
pub(super) enum HubKind {
    #[serde(rename = "huggingface")]
    HuggingFace,
    #[serde(rename = "modelscope")]
    ModelScope,
    Custom,
}

#[derive(ToSchema)]
#[serde(rename_all = "snake_case")]
pub(super) enum ModelInstallState {
    Ready,
    Unavailable,
}

#[derive(ToSchema)]
pub(super) struct ModelCapabilityMetadata {
    pub(super) supported_purposes: Vec<String>,
    pub(super) supports_streaming: bool,
    pub(super) supports_timestamps: bool,
    pub(super) supports_word_timestamps: bool,
    pub(super) supports_diarization: bool,
    pub(super) supports_instructions: bool,
    pub(super) supports_speed: bool,
    pub(super) supports_logprobs: bool,
    pub(super) languages: Vec<String>,
    pub(super) builtin_voices: Vec<String>,
    #[schema(nullable = false)]
    pub(super) default_voice: Option<String>,
    #[schema(nullable = false)]
    pub(super) sample_rate_hz: Option<u32>,
    #[schema(nullable = false)]
    pub(super) estimated_vram_bytes: Option<u64>,
    #[schema(nullable = false)]
    pub(super) extra: Option<serde_json::Value>,
}

#[derive(ToSchema)]
pub(super) struct WorkerModelSnapshot {
    pub(super) engine_id: String,
    pub(super) model_id: String,
    pub(super) install_state: ModelInstallState,
    pub(super) capabilities: ModelCapabilityMetadata,
    pub(super) disk_bytes: u64,
    #[schema(nullable = false)]
    pub(super) shared_blob_bytes: Option<u64>,
    #[schema(nullable = false)]
    pub(super) source: Option<ModelSourceMetadata>,
}

#[derive(ToSchema)]
pub(super) struct LocalModelCandidate {
    pub(super) engine_id: String,
    pub(super) suggested_model_id: String,
    pub(super) files: Vec<String>,
    pub(super) total_bytes: u64,
    #[schema(nullable = false)]
    pub(super) capabilities: Option<ModelCapabilityMetadata>,
    pub(super) warnings: Vec<String>,
}

#[derive(ToSchema)]
pub(super) struct ModelProbeLocalResponse {
    pub(super) request_id: String,
    pub(super) candidates: Vec<LocalModelCandidate>,
    #[schema(nullable = false)]
    pub(super) error: Option<TaskError>,
}

#[derive(ToSchema)]
pub(super) struct ModelImportLocalResponse {
    pub(super) request_id: String,
    #[schema(nullable = false)]
    pub(super) model: Option<Box<WorkerModelSnapshot>>,
    #[schema(nullable = false)]
    pub(super) error: Option<TaskError>,
}

#[derive(ToSchema)]
pub(super) struct StorageGcResponse {
    pub(super) request_id: String,
    pub(super) reclaimed_bytes: u64,
    pub(super) removed_blob_count: u64,
    pub(super) removed_staging_dirs: u64,
    #[schema(nullable = false)]
    pub(super) error: Option<TaskError>,
}

#[derive(ToSchema)]
pub(super) struct HubFileEntry {
    pub(super) path: String,
    pub(super) size_bytes: u64,
    #[schema(nullable = false)]
    pub(super) checksum: Option<FileChecksum>,
    pub(super) lfs: bool,
}

#[derive(ToSchema)]
pub(super) struct TaskError {
    pub(super) code: String,
    /// Optional category sent on the wire so older peers can classify unknown future codes.
    #[schema(nullable = false)]
    pub(super) category: Option<String>,
    pub(super) message: String,
    #[schema(nullable = false)]
    pub(super) details: Option<serde_json::Value>,
    #[schema(nullable = false)]
    pub(super) retry_after_ms: Option<u64>,
}

#[derive(ToSchema)]
#[serde(rename_all = "snake_case")]
pub(super) enum WorkerModelSelectionPolicy {
    Auto,
    ForceDisabled,
}

#[derive(ToSchema)]
pub(super) struct WorkerModelLicenseAcceptanceRecord {
    pub(super) model_source_key: String,
    pub(super) license_id: String,
    pub(super) accepted_by: String,
    pub(super) accepted_at: i64,
}

#[derive(ToSchema)]
pub(super) struct WorkerModelDownloadJobRecord {
    pub(super) id: String,
    pub(super) worker_id: String,
    pub(super) engine_id: String,
    pub(super) worker_model_id: String,
    pub(super) status: WorkerDownloadJobStatus,
    #[schema(required)]
    pub(super) stage: Option<WorkerDownloadJobStage>,
    pub(super) request_spec_json: serde_json::Value,
    pub(super) total_bytes: u64,
    pub(super) downloaded_bytes: u64,
    #[schema(required)]
    pub(super) selected_mirror: Option<String>,
    pub(super) retry_count: u32,
    #[schema(required)]
    pub(super) error_code: Option<String>,
    #[schema(required)]
    pub(super) error_message: Option<String>,
    pub(super) created_at: i64,
    pub(super) updated_at: i64,
    #[schema(required)]
    pub(super) finished_at: Option<i64>,
}

#[derive(ToSchema)]
pub(super) struct WorkerModelInventoryItem {
    pub(super) worker_id: String,
    pub(super) engine_id: String,
    pub(super) model_id: String,
    pub(super) install_state: ModelInstallState,
    pub(super) vram_state: WorkerModelVramState,
    pub(super) disk_bytes: u64,
    #[schema(nullable = false)]
    pub(super) shared_blob_bytes: Option<u64>,
    pub(super) capabilities: ModelCapabilityMetadata,
    #[schema(nullable = false)]
    pub(super) source: Option<ModelSourceMetadata>,
    #[schema(nullable = false)]
    pub(super) license_badge: Option<WorkerModelLicenseBadge>,
    pub(super) selection_policy: WorkerModelSelectionPolicy,
    #[schema(nullable = false)]
    pub(super) display_name: Option<String>,
    pub(super) defaults_json: serde_json::Value,
    pub(super) route_count: usize,
    pub(super) last_reported_at: i64,
    pub(super) updated_at: i64,
}

#[derive(ToSchema)]
#[serde(rename_all = "snake_case")]
pub(super) enum WorkerModelVramState {
    Loaded,
    Idle,
}

#[derive(ToSchema)]
pub(super) struct WorkerModelLicenseBadge {
    #[schema(nullable = false)]
    pub(super) license_id: Option<String>,
    #[schema(nullable = false)]
    pub(super) license_class: Option<ModelLicenseClass>,
    pub(super) gated: bool,
}
