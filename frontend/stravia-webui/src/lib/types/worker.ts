import type * as Admin from '#lib/generated/admin/types.gen.js'
import type { NullableOptional } from './nullable-optional'

export type {
  DeploymentMode as WorkerDeploymentMode,
  WorkerAdminState,
  WorkerRuntimeConnectionState,
  OnlineWorkerRef,
  WorkerQuotaWarning,
  WorkerStorageSummary,
  WorkerCredentialStatus,
  OutboundProxyPolicy,
  ProtocolVersion,
  WorkerDownloadJobStatus,
  WorkerDownloadJobStage,
  DrainWorkerRequest,
  IssueEnrollmentTokenRequest,
  /** One-time response carrying plaintext `swe_<token>` ONLY on creation/issuance. */
  IssuedEnrollmentTokenView,
  WorkerEnrollmentTokenStatus,
  HubKind,
  MirrorPreference,
  WorkerModelVramState,
  WorkerModelSelectionPolicy,
  WorkerTaskKind,
  // ── Online Component Management & Preflight Doctor (Ticket 13 / 16) ──
  EngineSpecSourceKind,
  PreflightSeverity,
  // ── 4-Tier Hardware Fit, Installed Model Ops, Discovery, Hub, Card & Downloads ──
  HardwareFitTier,
  FileChecksum,
  WorkerModelDeleteResult,
  ProbeLocalModelsApiRequest,
  ImportLocalModelsApiRequest,
  StorageGcApiRequest,
  DiscoverFacetCount,
  DiscoverFacets,
  RecordLicenseAcceptanceRequest,
  WorkerModelLicenseAcceptanceRecord,
  // ── Worker Historical Hardware & Capacity Telemetry ──
  WorkerTelemetryHistoryWindow,
  WorkerGpuTelemetryHistoryPoint,
  WorkerTelemetryGpuDeviceInfo,
  WorkerTelemetryHistoryPoint,
} from '#lib/generated/admin/types.gen.js'

export interface ResourceBlocker {
  kind: string
  id: string
  label: string
  detail?: string | null
}

export type AcceleratorBackend = 'cuda' | 'vulkan' | 'metal' | 'cpu' | (string & {})

export type WorkerCapability =
  'tts' | 'stt' | 'embedding' | 'rerank' | 'media_preprocess' | 'image_generation' | (string & {})

export interface WorkerGpuSummary extends Omit<Admin.WorkerGpuSummary, 'backend'> {
  backend: AcceleratorBackend
}

export interface WorkerTelemetrySummary extends Omit<Admin.WorkerTelemetrySummary, 'available_capabilities'> {
  available_capabilities: WorkerCapability[]
}

export type InstalledComponentSummary = NullableOptional<Admin.InstalledComponentSummary>

/** Merged per-worker list row returned by `GET /api/v1/workers` (zero N+1). */
export interface WorkerSummaryView extends Omit<
  NullableOptional<Admin.WorkerSummaryView>,
  'gpu_summary' | 'telemetry_summary' | 'installed_components'
> {
  gpu_summary?: WorkerGpuSummary | null
  telemetry_summary?: WorkerTelemetrySummary | null
  installed_components: InstalledComponentSummary[]
}

/** Redacted credential metadata (never carries secret hash or plaintext credential). */
export type WorkerCredentialView = NullableOptional<Admin.WorkerCredentialView>

export interface NodePolicy {
  disabled_capabilities?: WorkerCapability[]
  allowed_capabilities?: WorkerCapability[] | null
  max_vram_mb?: number | null
  max_concurrent_sessions?: number | null
  max_concurrent_tasks?: number | null
  max_download_bytes_per_sec?: number | null
  idle_unload_secs?: number | null
  keep_warm?: boolean | null
  keep_warm_models?: string[]
  proxy_override?: Admin.OutboundProxyPolicy | null
  extension_policies?: Record<string, unknown>
}

export interface GpuDeviceSnapshot extends Omit<Admin.GpuDeviceSnapshot, 'backend' | 'driver_version'> {
  backend: AcceleratorBackend
  driver_version?: string | null
}

export type StorageSnapshot = NullableOptional<Admin.StorageSnapshot>

export interface HardwareSnapshot extends Omit<NullableOptional<Admin.HardwareSnapshot>, 'gpu_devices' | 'storage'> {
  gpu_devices: GpuDeviceSnapshot[]
  storage: StorageSnapshot
}

export interface InstalledComponentSnapshot extends Omit<NullableOptional<Admin.InstalledComponentSnapshot>, 'active'> {
  active: boolean
}

export interface InstalledEngineRuntimeSnapshot extends Omit<
  NullableOptional<Admin.InstalledEngineRuntimeSnapshot>,
  'supported_backends'
> {
  supported_backends: AcceleratorBackend[]
}

export interface WorkerRuntimeSnapshot {
  worker_software_version: string
  protocol_version: Admin.ProtocolVersion | string
  supported_features: string[]
  installed_components: InstalledComponentSnapshot[]
  installed_engines: InstalledEngineRuntimeSnapshot[]
}

export interface CapabilitySlot extends Omit<NullableOptional<Admin.CapabilitySlot>, 'capability' | 'loaded_models'> {
  capability: WorkerCapability
  loaded_models: string[]
}

export type GpuDeviceTelemetry = NullableOptional<Admin.GpuDeviceTelemetry>

export interface TelemetrySnapshot {
  gpu_devices: GpuDeviceTelemetry[]
  active_tasks: number
  queued_tasks: number
  active_downloads: number
  runtime_root_available_bytes?: number | null
  available_memory_bytes?: number | null
}

export interface WorkerEntitlementSummary {
  generation: number
  has_official_grant: boolean
  node_policy: NodePolicy
  effective_capabilities: WorkerCapability[]
}

export type WorkerDownloadJobSummary = NullableOptional<Admin.WorkerDownloadJobSummary>

/** Full worker detail returned by `GET /api/v1/workers/{id}`. */
export interface WorkerDetailView extends Omit<
  NullableOptional<Admin.WorkerDetailView>,
  | 'node_policy'
  | 'hardware_snapshot'
  | 'runtime_snapshot'
  | 'capability_slots'
  | 'available_capabilities'
  | 'telemetry'
  | 'entitlement_summary'
  | 'active_downloads'
  | 'credentials'
> {
  node_policy: NodePolicy
  hardware_snapshot?: HardwareSnapshot | null
  runtime_snapshot?: WorkerRuntimeSnapshot | null
  capability_slots: CapabilitySlot[]
  available_capabilities: WorkerCapability[]
  telemetry?: TelemetrySnapshot | null
  entitlement_summary: WorkerEntitlementSummary
  active_downloads: WorkerDownloadJobSummary[]
  credentials: WorkerCredentialView[]
}

export interface CreateWorkerRequest extends Omit<Admin.CreateWorkerRequest, 'node_policy'> {
  node_policy?: NodePolicy
}

export interface UpdateWorkerRequest extends Omit<Admin.UpdateWorkerRequest, 'node_policy'> {
  node_policy?: NodePolicy
}

export interface CreateWorkerResponse {
  worker: WorkerDetailView
  enrollment_token: Admin.IssuedEnrollmentTokenView
  quota_warning?: Admin.WorkerQuotaWarning | null
}

/** Redacted enrollment token metadata (never carries plaintext token). */
export type WorkerEnrollmentTokenView = NullableOptional<Admin.WorkerEnrollmentTokenView>

export interface RotateWorkerCredentialResponse {
  credential: WorkerCredentialView
}

export interface WorkerDownloadSettings {
  mirror_preference: Admin.MirrorPreference
  hf_mirrors: string[]
  modelscope_repo_mappings: Record<string, string>
  max_download_bytes_per_sec?: number | null
  shard_concurrency?: number | null
}

export type WorkerModelInstallState = 'ready' | 'unavailable'

export type WorkerModelSourceKind = 'engine_spec' | 'hf' | 'modelscope' | 'local' | 'unknown'

export type WorkerModelLicenseClass = 'commercial_allowed' | 'conditional' | 'non_commercial' | 'unclear' | 'unknown'

export type WorkerModelPurposeKind =
  | 'audio_speech'
  | 'audio_transcription'
  | 'embedding'
  | 'rerank'
  | 'image_generation'
  | 'media_preprocess'
  | (string & {})

export interface WorkerModelCapabilityMetadata {
  supported_purposes: WorkerModelPurposeKind[]
  supports_streaming: boolean
  supports_timestamps: boolean
  supports_word_timestamps: boolean
  supports_diarization: boolean
  supports_instructions: boolean
  supports_speed: boolean
  supports_logprobs: boolean
  languages: string[]
  builtin_voices: string[]
  default_voice?: string | null
  sample_rate_hz?: number | null
  estimated_vram_bytes?: number | null
  extra?: unknown
}

export interface WorkerModelSourceMetadata {
  source_kind: WorkerModelSourceKind
  source_repo?: string | null
  source_revision?: string | null
  license_id?: string | null
  license_class?: WorkerModelLicenseClass | null
  gated: boolean
  manifest_digest?: string | null
}

export type WorkerModelLicenseBadge = NullableOptional<Admin.WorkerModelLicenseBadge>

/** Read-only installed model inventory entry returned by `GET /api/v1/workers/{id}/models`. */
export interface WorkerModelInventoryItem extends Omit<
  NullableOptional<Admin.WorkerModelInventoryItem>,
  'capabilities' | 'source' | 'license_badge' | 'defaults_json'
> {
  capabilities: WorkerModelCapabilityMetadata
  source?: WorkerModelSourceMetadata | null
  license_badge?: WorkerModelLicenseBadge | null
  defaults_json: Record<string, unknown>
}

export interface WorkerModelSnapshot extends Omit<
  NullableOptional<Admin.WorkerModelSnapshot>,
  'capabilities' | 'source'
> {
  capabilities: WorkerModelCapabilityMetadata
  source?: WorkerModelSourceMetadata | null
}

export type WorkerTaskItem = NullableOptional<Admin.WorkerTaskItem>

export interface WorkerTasksPage {
  items: WorkerTaskItem[]
  next_cursor?: string | null
  has_more: boolean
}

export interface WorkerTasksQuery {
  cursor?: string | null
  limit?: number
}

export interface WorkerTaskError {
  code: string
  category?: string | null
  message: string
  details?: unknown
  retry_after_ms?: number | null
}

export interface ComponentProgress {
  job_id: string
  component_id: string
  stage: string
  downloaded_bytes: number
  total_bytes?: number | null
  message?: string | null
}

export type ComponentOutcome =
  | {
      status: 'installed'
      component?: InstalledComponentSnapshot | null
      engine?: InstalledEngineRuntimeSnapshot | null
    }
  | { status: 'uninstalled' }
  | { status: 'failed'; error: WorkerTaskError }
  | { status: 'cancelled' }

export interface ComponentFinished {
  job_id: string
  component_id: string
  outcome: ComponentOutcome
}

export interface ModelDownloadProgress {
  job_id: string
  stage: Admin.WorkerDownloadJobStage | 'unknown'
  downloaded_bytes: number
  total_bytes: number
  bytes_per_sec?: number | null
  selected_mirror?: string | null
  completed_files?: number | null
  total_files?: number | null
  current_file?: string | null
}

export type ModelDownloadOutcome =
  | { status: 'completed'; model: WorkerModelSnapshot }
  | { status: 'failed'; error: WorkerTaskError; staging_retained?: boolean }
  | { status: 'cancelled' }

export interface ModelDownloadFinished {
  job_id: string
  outcome: ModelDownloadOutcome
}

// ── Single Admin SSE Stream (`GET /api/v1/workers/events`) ──

export interface WorkerStateEventPayload {
  worker_id: string
  connection_state: Admin.WorkerRuntimeConnectionState
  admin_state: Admin.WorkerAdminState
  runtime_id?: string | null
  timestamp_ms: number
}

export interface WorkerTelemetryEventPayload {
  worker_id: string
  telemetry?: TelemetrySnapshot | null
  capability_slots: CapabilitySlot[]
  timestamp_ms: number
}

export interface ComponentJobEventPayload {
  worker_id: string
  job_id: string
  component_id: string
  progress?: ComponentProgress | null
  finished?: ComponentOutcome | null
  timestamp_ms: number
}

export interface ModelDownloadEventPayload {
  worker_id: string
  job_id: string
  progress?: ModelDownloadProgress | null
  finished?: ModelDownloadFinished | null
  timestamp_ms: number
}

export interface WorkerModelsChangedEventPayload {
  worker_id: string
  models: WorkerModelSnapshot[]
  timestamp_ms: number
}

export interface WorkerTasksChangedEventPayload {
  worker_id: string
  active_task_ids: string[]
  timestamp_ms: number
}

export type WorkerSseEvent =
  | { type: 'worker_state'; payload: WorkerStateEventPayload }
  | { type: 'worker_telemetry'; payload: WorkerTelemetryEventPayload }
  | { type: 'component_job'; payload: ComponentJobEventPayload }
  | { type: 'model_download'; payload: ModelDownloadEventPayload }
  | { type: 'worker_models_changed'; payload: WorkerModelsChangedEventPayload }
  | { type: 'worker_tasks_changed'; payload: WorkerTasksChangedEventPayload }

export type PreflightCheck = NullableOptional<Admin.PreflightCheck>

export interface ComponentPreflightResult extends Omit<
  NullableOptional<Admin.ComponentPreflightResult>,
  'detected_backends' | 'checks'
> {
  detected_backends: AcceleratorBackend[]
  checks: PreflightCheck[]
}

export type WorkerComponentVariantOption = NullableOptional<Admin.WorkerComponentVariantOption>

export interface WorkerComponentItem extends Omit<NullableOptional<Admin.WorkerComponentItem>, 'available_variants'> {
  available_variants: WorkerComponentVariantOption[]
}

export type HardwareFitEstimate = NullableOptional<Admin.HardwareFitEstimate>

export interface UpdateWorkerModelRequest {
  selection_policy?: Admin.WorkerModelSelectionPolicy
  display_name?: string | null
  defaults_json?: Record<string, unknown>
  cost_config_json?: Record<string, unknown> | null
}

export interface DeleteWorkerModelQuery {
  run_gc?: boolean
}

export type ModelUpdateChangedFile = NullableOptional<Admin.ModelUpdateChangedFile>

export interface ModelCheckUpdateResponse extends Omit<
  NullableOptional<Admin.ModelCheckUpdateResponse>,
  'changed_files'
> {
  changed_files: ModelUpdateChangedFile[]
}

export interface LocalModelCandidate extends Omit<Admin.LocalModelCandidate, 'capabilities'> {
  capabilities?: WorkerModelCapabilityMetadata | null
}

export interface ModelProbeLocalResponse {
  request_id: string
  candidates: LocalModelCandidate[]
  error?: WorkerTaskError | null
}

export interface ModelImportLocalResponse {
  request_id: string
  model?: WorkerModelSnapshot | null
  error?: WorkerTaskError | null
}

export interface StorageGcResponse extends Omit<Admin.StorageGcResponse, 'error'> {
  error?: WorkerTaskError | null
}

export interface WorkerModelDiscoverQuery {
  engine?: string
  category?: string
  task?: string
  language?: string
  streaming?: boolean
  fit?: Admin.HardwareFitTier
  downloadable_only?: boolean
  refresh?: boolean
}

export type DiscoverEngineSummary = NullableOptional<Admin.DiscoverEngineSummary>

export interface DiscoverModelPackage extends Omit<
  NullableOptional<Admin.DiscoverModelPackage>,
  'is_default' | 'hardware_fit' | 'downloadable' | 'available_hubs' | 'files'
> {
  is_default?: boolean
  hardware_fit: HardwareFitEstimate
  downloadable?: boolean
  available_hubs?: string[]
  files: Array<Record<string, unknown>>
}

export interface DiscoverModelItem extends Omit<
  NullableOptional<Admin.DiscoverModelItem>,
  'category' | 'featured' | 'downloadable' | 'hardware_fit' | 'packages'
> {
  category?: string
  featured?: boolean
  downloadable?: boolean
  hardware_fit: HardwareFitEstimate
  packages: DiscoverModelPackage[]
}

export interface WorkerModelDiscoverResponse extends Omit<
  NullableOptional<Admin.WorkerModelDiscoverResponse>,
  'engines' | 'facets' | 'items'
> {
  engines?: DiscoverEngineSummary[]
  facets?: Admin.DiscoverFacets
  items: DiscoverModelItem[]
}

export type HubFileEntry = NullableOptional<Admin.HubFileEntry>

export interface HubResolveApiRequest extends Omit<
  Admin.HubResolveApiRequest,
  'include_readme' | 'delegate_to_worker' | 'limit'
> {
  include_readme?: boolean
  delegate_to_worker?: boolean
  limit?: number
}

export interface HubResolvedVariant extends Omit<NullableOptional<Admin.HubResolvedVariant>, 'hardware_fit'> {
  hardware_fit: HardwareFitEstimate
}

export interface HubResolvedRepoView extends Omit<
  NullableOptional<Admin.HubResolvedRepoView>,
  'files' | 'variants' | 'hardware_fit'
> {
  files: HubFileEntry[]
  variants: HubResolvedVariant[]
  hardware_fit: HardwareFitEstimate
}

export interface HubResolveApiResponse {
  hub: Admin.HubKind
  delegated_to_worker: boolean
  repos: HubResolvedRepoView[]
}

export interface ModelCardApiRequest extends Omit<Admin.ModelCardApiRequest, 'delegate_to_worker'> {
  delegate_to_worker?: boolean
}

export interface ModelCardApiResponse extends Omit<
  NullableOptional<Admin.ModelCardApiResponse>,
  'variants' | 'hardware_fit'
> {
  variants: HubResolvedVariant[]
  hardware_fit: HardwareFitEstimate
}

export interface LicenseAcceptanceRequiredDetails {
  model_source_key: string
  license_id: string
  license_class: WorkerModelLicenseClass
  license_url?: string | null
  gated: boolean
  gated_token_configured: boolean
}

export interface ModelDownloadFile extends Omit<Admin.ModelDownloadFile, 'candidate_urls'> {
  candidate_urls: string[]
}

export interface EnqueueModelDownloadRequest extends Omit<
  Admin.EnqueueModelDownloadRequest,
  'files' | 'source_metadata' | 'gated' | 'private_repo'
> {
  files: ModelDownloadFile[]
  source_metadata?: WorkerModelSourceMetadata | null
  gated?: boolean
  private_repo?: boolean
}

export interface WorkerModelDownloadJobRecord extends Omit<
  Admin.WorkerModelDownloadJobRecord,
  'stage' | 'request_spec_json' | 'selected_mirror' | 'error_code' | 'error_message' | 'finished_at'
> {
  stage?: Admin.WorkerDownloadJobStage | null
  request_spec_json: Record<string, unknown>
  selected_mirror?: string | null
  error_code?: string | null
  error_message?: string | null
  finished_at?: number | null
}

export type WorkerTelemetryHistoryResolution = '15s' | '1m' | '5m' | '15m' | '1h'

export interface WorkerTelemetryHistoryView extends Omit<Admin.WorkerTelemetryHistoryView, 'primary_gpu_name'> {
  primary_gpu_name?: string | null
}
