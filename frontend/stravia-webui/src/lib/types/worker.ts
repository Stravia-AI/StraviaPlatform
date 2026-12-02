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
