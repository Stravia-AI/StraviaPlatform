export interface ResourceBlocker {
  kind: string
  id: string
  label: string
  detail?: string | null
}

export type WorkerDeploymentMode = 'managed_sidecar' | 'remote'

export type WorkerAdminState = 'pending' | 'active' | 'draining' | 'disabled' | 'revoked'

export type WorkerRuntimeConnectionState = 'offline' | 'online' | 'reconnecting_grace'

export type AcceleratorBackend = 'cuda' | 'vulkan' | 'metal' | 'cpu' | (string & {})

export type WorkerCapability = 'tts' | 'stt' | 'media_preprocess' | 'image_generation' | (string & {})

export interface OnlineWorkerRef {
  id: string
  name: string
}

export interface WorkerQuotaWarning {
  code: string
  message: string
  max_online_workers: number
  active_online_worker: OnlineWorkerRef
}

export interface WorkerGpuSummary {
  primary_name: string
  backend: AcceleratorBackend
  gpu_count: number
  total_vram_bytes: number
  used_vram_bytes: number
  free_vram_bytes: number
}

export interface WorkerStorageSummary {
  runtime_root_total_bytes: number
  runtime_root_available_bytes: number
}

export interface WorkerTelemetrySummary {
  active_tasks: number
  queued_tasks: number
  active_downloads: number
  total_slots: number
  used_slots: number
  available_slots: number
  available_capabilities: WorkerCapability[]
}

export interface InstalledComponentSummary {
  component_id: string
  version: string
  variant?: string | null
  active: boolean
}

/** Merged per-worker list row returned by `GET /api/v1/workers` (zero N+1). */
export interface WorkerSummaryView {
  id: string
  deployment_mode: WorkerDeploymentMode
  name: string
  notes: string
  tags: string[]
  admin_state: WorkerAdminState
  connection_state: WorkerRuntimeConnectionState
  runtime_id?: string | null
  worker_software_version?: string | null
  os?: string | null
  arch?: string | null
  hostname?: string | null
  gpu_summary?: WorkerGpuSummary | null
  storage_summary?: WorkerStorageSummary | null
  telemetry_summary?: WorkerTelemetrySummary | null
  installed_components: InstalledComponentSummary[]
  installed_model_count: number
  route_count: number
  active_task_count: number
  active_download_count: number
  last_seen_at?: number | null
  connected_at?: number | null
  created_at: number
  updated_at: number
}

export type WorkerCredentialStatus = 'active' | 'retiring' | 'revoked'

/** Redacted credential metadata (never carries secret hash or plaintext credential). */
export interface WorkerCredentialView {
  key_id: string
  status: WorkerCredentialStatus
  expires_at?: number | null
  created_at: number
  last_used_at?: number | null
}

export type OutboundProxyPolicy =
  | { mode: 'none' }
  | { mode: 'system' }
  | { mode: 'explicit'; url: string; no_proxy?: string[] }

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
  proxy_override?: OutboundProxyPolicy | null
  extension_policies?: Record<string, unknown>
}

export interface GpuDeviceSnapshot {
  device_id: string
  vendor: string
  name: string
  backend: AcceleratorBackend
  total_vram_bytes: number
  free_vram_bytes: number
  driver_version?: string | null
  unified_memory?: boolean
}

export interface StorageSnapshot {
  runtime_root_total_bytes: number
  runtime_root_available_bytes: number
  state_dir_available_bytes?: number | null
}

export interface HardwareSnapshot {
  os: string
  arch: string
  hostname?: string | null
  cpu_model: string
  cpu_cores: number
  total_memory_bytes: number
  available_memory_bytes: number
  gpu_devices: GpuDeviceSnapshot[]
  storage: StorageSnapshot
}

export interface InstalledComponentSnapshot {
  component_id: string
  version: string
  variant?: string | null
  active: boolean
  disk_bytes?: number | null
}

export interface InstalledEngineRuntimeSnapshot {
  engine_id: string
  version: string
  variant: string
  abi_version?: string | null
  source_sha256?: string | null
  supported_backends: AcceleratorBackend[]
  disk_bytes?: number | null
}

export interface ProtocolVersion {
  major: number
  minor: number
}

export interface RuntimeSnapshot {
  worker_software_version: string
  protocol_version: ProtocolVersion | string
  supported_features: string[]
  installed_components: InstalledComponentSnapshot[]
  installed_engines: InstalledEngineRuntimeSnapshot[]
}

export interface CapabilitySlot {
  capability: WorkerCapability
  engine_id?: string | null
  total_slots: number
  used_slots: number
  available_slots: number
  loaded_models: string[]
}

export interface GpuDeviceTelemetry {
  device_id: string
  used_vram_bytes: number
  free_vram_bytes: number
  utilization_percent?: number | null
  temperature_celsius?: number | null
}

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

export type WorkerDownloadJobStatus = 'queued' | 'running' | 'paused' | 'completed' | 'failed' | 'cancelled'

export type WorkerDownloadJobStage = 'preflight' | 'probing_mirrors' | 'downloading' | 'verifying' | 'committing'

export interface WorkerDownloadJobSummary {
  id: string
  engine_id: string
  worker_model_id: string
  status: WorkerDownloadJobStatus
  stage?: WorkerDownloadJobStage | null
  downloaded_bytes: number
  total_bytes: number
  selected_mirror?: string | null
  created_at: number
  updated_at: number
}

/** Full worker detail returned by `GET /api/v1/workers/{id}`. */
export interface WorkerDetailView {
  id: string
  deployment_mode: WorkerDeploymentMode
  name: string
  notes: string
  tags: string[]
  admin_state: WorkerAdminState
  connection_state: WorkerRuntimeConnectionState
  runtime_id?: string | null
  worker_software_version?: string | null
  node_policy: NodePolicy
  hardware_snapshot?: HardwareSnapshot | null
  runtime_snapshot?: RuntimeSnapshot | null
  capability_slots: CapabilitySlot[]
  available_capabilities: WorkerCapability[]
  telemetry?: TelemetrySnapshot | null
  entitlement_summary: WorkerEntitlementSummary
  installed_model_count: number
  route_count: number
  active_task_ids: string[]
  active_component_job_ids: string[]
  active_downloads: WorkerDownloadJobSummary[]
  credentials: WorkerCredentialView[]
  connected_at?: number | null
  disconnected_at?: number | null
  grace_expires_at?: number | null
  last_seen_at?: number | null
  created_at: number
  updated_at: number
}

export interface CreateWorkerRequest {
  name: string
  notes?: string
  tags?: string[]
  node_policy?: NodePolicy
}

export interface UpdateWorkerRequest {
  name?: string
  notes?: string
  tags?: string[]
  node_policy?: NodePolicy
}

export interface DrainWorkerRequest {
  reason?: string
}

export interface IssueEnrollmentTokenRequest {
  revoke_existing?: boolean
}

/** One-time response carrying plaintext `swe_<token>` ONLY on creation/issuance. */
export interface IssuedEnrollmentTokenView {
  id: string
  token: string
  expires_at: number
  created_at: number
}

export interface CreateWorkerResponse {
  worker: WorkerDetailView
  enrollment_token: IssuedEnrollmentTokenView
  quota_warning?: WorkerQuotaWarning | null
}

export type WorkerEnrollmentTokenStatus = 'active' | 'consumed' | 'revoked' | 'expired'

/** Redacted enrollment token metadata (never carries plaintext token). */
export interface WorkerEnrollmentTokenView {
  id: string
  worker_id: string
  status: WorkerEnrollmentTokenStatus
  created_at: number
  expires_at: number
  consumed_at?: number | null
  revoked_at?: number | null
}

export interface RotateWorkerCredentialResponse {
  credential: WorkerCredentialView
}

export type HubKind = 'huggingface' | 'modelscope' | 'custom'

export type MirrorPreference = 'auto' | 'prefer_cn' | 'prefer_global'

export interface WorkerDownloadSettings {
  mirror_preference: MirrorPreference
  hf_mirrors: string[]
  modelscope_repo_mappings: Record<string, string>
  max_download_bytes_per_sec?: number | null
  shard_concurrency?: number | null
}

export interface WorkerHubCredentialSummary {
  hub: HubKind
  configured: boolean
  updated_at?: number | null
}

export interface WorkerHubCredentialsSummary {
  huggingface: WorkerHubCredentialSummary
  modelscope: WorkerHubCredentialSummary
}

export interface PutHubCredentialRequest {
  hub: 'huggingface' | 'modelscope'
  token: string
}

export type WorkerModelInstallState = 'ready' | 'unavailable'

export type WorkerModelVramState = 'loaded' | 'idle'

export type WorkerModelSelectionPolicy = 'auto' | 'force_disabled'

export type WorkerModelSourceKind = 'engine_spec' | 'hf' | 'modelscope' | 'local' | 'unknown'

export type WorkerModelLicenseClass = 'commercial_allowed' | 'conditional' | 'non_commercial' | 'unclear' | 'unknown'

export type WorkerModelPurposeKind =
  | 'audio_speech'
  | 'audio_transcription'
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

export interface WorkerModelLicenseBadge {
  license_id?: string | null
  license_class?: WorkerModelLicenseClass | null
  gated: boolean
}

/** Read-only installed model inventory entry returned by `GET /api/v1/workers/{id}/models`. */
export interface WorkerModelInventoryItem {
  worker_id: string
  engine_id: string
  model_id: string
  install_state: WorkerModelInstallState
  vram_state: WorkerModelVramState
  disk_bytes: number
  shared_blob_bytes?: number | null
  capabilities: WorkerModelCapabilityMetadata
  source?: WorkerModelSourceMetadata | null
  license_badge?: WorkerModelLicenseBadge | null
  selection_policy: WorkerModelSelectionPolicy
  display_name?: string | null
  defaults_json: Record<string, unknown>
  route_count: number
  last_reported_at: number
  updated_at: number
}

export interface WorkerModelSnapshot {
  engine_id: string
  model_id: string
  install_state: WorkerModelInstallState
  capabilities: WorkerModelCapabilityMetadata
  disk_bytes: number
  shared_blob_bytes?: number | null
  source?: WorkerModelSourceMetadata | null
}

export type WorkerTaskKind = 'inference_task' | 'component_job' | 'model_download' | 'target_attempt'

export interface WorkerTaskItem {
  id: string
  kind: WorkerTaskKind
  status: string
  active: boolean
  timestamp_ms: number
  engine_id?: string | null
  model_id?: string | null
  route_purpose?: string | null
  interaction_id?: string | null
  run_id?: string | null
  stage?: string | null
  downloaded_bytes?: number | null
  total_bytes?: number | null
  duration_ms?: number | null
  image_count?: number | null
  input_characters?: number | null
  audio_duration_ms?: number | null
  error_code?: string | null
  error_message?: string | null
}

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
  code?: string
  message: string
  retryable?: boolean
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
  stage: WorkerDownloadJobStage | 'unknown'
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
  connection_state: WorkerRuntimeConnectionState
  admin_state: WorkerAdminState
  runtime_id?: string | null
  timestamp_ms: number
}

export interface WorkerTelemetryEventPayload {
  worker_id: string
  telemetry: TelemetrySnapshot
  capability_slots: CapabilitySlot[]
  timestamp_ms: number
}

export interface ComponentJobEventPayload {
  worker_id: string
  job_id: string
  component_id: string
  progress?: ComponentProgress | null
  finished?: ComponentFinished | null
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
