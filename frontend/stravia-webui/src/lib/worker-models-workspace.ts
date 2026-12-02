import * as m from '#lib/paraglide/messages.js'
import { getLocale, type Locale } from '#lib/paraglide/runtime.js'
import { isSafeHttpUrl } from '#lib/safe-markdown.js'
import type {
  ComponentFinished,
  ComponentJobEventPayload,
  DiscoverModelItem,
  DiscoverModelPackage,
  FileChecksum,
  HardwareFitTier,
  HubKind,
  HubResolvedRepoView,
  ModelCheckUpdateResponse,
  ModelDownloadEventPayload,
  ModelDownloadFile,
  WorkerDownloadJobStage,
  WorkerDownloadJobStatus,
  WorkerModelDownloadJobRecord,
  WorkerModelInventoryItem,
  WorkerModelLicenseClass,
  WorkerModelSelectionPolicy,
} from '#lib/types/worker.js'

// ── Shared Workspace Dialog/Sheet Context Types ──

export interface ModelCardTarget {
  hub?: HubKind
  repo_id: string
  revision?: string | null
  engine_family?: string | null
  endpoint_base_url?: string | null
  delegate_to_worker?: boolean
  display_name?: string
  /** Optional discover item when opened from Engine Compatible List (provides structured packages). */
  discoverItem?: DiscoverModelItem
}

export interface LicenseGateContext {
  modelDisplayName: string
  modelSourceKey: string
  licenseId: string
  licenseClass: WorkerModelLicenseClass
  licenseUrl?: string | null
  hub?: HubKind | null
  repoId?: string | null
  gated: boolean
  gatedTokenConfigured: boolean
}

// ── Selection Policy (STRICTLY `auto` | `force_disabled`; NEVER `force_enabled`) ──

export const VALID_SELECTION_POLICIES = ['auto', 'force_disabled'] as const

const SELECTION_POLICY_MAP: Record<WorkerModelSelectionPolicy, true> = {
  auto: true,
  force_disabled: true,
}

export function isValidSelectionPolicy(value: unknown): value is WorkerModelSelectionPolicy {
  return typeof value === 'string' && Object.hasOwn(SELECTION_POLICY_MAP, value)
}

// ── 4-Tier Hardware Fit Classification & Default Filtering ──

export type DiscoverFitFilter = 'suitable' | 'all' | HardwareFitTier

export const DEFAULT_DISCOVER_FIT_FILTER: DiscoverFitFilter = 'suitable'

export const HARDWARE_FIT_ORDER: Record<HardwareFitTier, number> = {
  recommended: 0,
  compatible: 1,
  insufficient_memory: 2,
  engine_unavailable: 3,
}

export function matchesDiscoverFitFilter(tier: HardwareFitTier, filter: DiscoverFitFilter): boolean {
  if (filter === 'all') return true
  if (filter === 'suitable') return tier === 'recommended' || tier === 'compatible'
  return tier === filter
}

export interface HardwareFitPresentation {
  tier: HardwareFitTier
  tone: 'healthy' | 'neutral' | 'warning'
  label: string
  requiresSoftConfirm: boolean
  requiresEngineInstall: boolean
}

export function hardwareFitPresentation(
  tier: HardwareFitTier,
  locale: Locale = getLocale(),
): HardwareFitPresentation {
  const options = { locale }
  switch (tier) {
    case 'recommended':
      return {
        tier,
        tone: 'healthy',
        label: m.workers_fit_recommended({}, options),
        requiresSoftConfirm: false,
        requiresEngineInstall: false,
      }
    case 'compatible':
      return {
        tier,
        tone: 'neutral',
        label: m.workers_fit_compatible({}, options),
        requiresSoftConfirm: false,
        requiresEngineInstall: false,
      }
    case 'insufficient_memory':
      return {
        tier,
        tone: 'warning',
        label: m.workers_fit_insufficient_memory({}, options),
        requiresSoftConfirm: true,
        requiresEngineInstall: false,
      }
    case 'engine_unavailable':
      return {
        tier,
        tone: 'neutral',
        label: m.workers_fit_engine_unavailable({}, options),
        requiresSoftConfirm: false,
        requiresEngineInstall: true,
      }
  }
}

// ── License Gate Predicate & Presentation ──

export interface LicenseGateCheckInput {
  license_class?: WorkerModelLicenseClass | null
  gated?: boolean
  license_accepted?: boolean
}

/**
 * Mirrors backend `license_requires_acceptance`:
 * CommercialAllowed + non-gated proceeds directly; any non-commercial, conditional,
 * unclear, unknown, or gated model requires explicit instance-wide acceptance first.
 */
export function requiresLicenseAcceptance(input: LicenseGateCheckInput): boolean {
  if (input.license_accepted === true) return false
  if (input.gated === true) return true
  return input.license_class !== 'commercial_allowed'
}

export interface LicenseClassPresentation {
  tone: 'healthy' | 'warning' | 'neutral'
  label: string
  warningDetail: string | null
}

export function licenseClassPresentation(
  licenseClass: WorkerModelLicenseClass | null | undefined,
  locale: Locale = getLocale(),
): LicenseClassPresentation {
  const options = { locale }
  switch (licenseClass) {
    case 'commercial_allowed':
      return {
        tone: 'healthy',
        label: m.workers_license_class_commercial({}, options),
        warningDetail: null,
      }
    case 'non_commercial':
      return {
        tone: 'warning',
        label: m.workers_license_class_non_commercial({}, options),
        warningDetail: m.workers_license_warning_non_commercial({}, options),
      }
    case 'conditional':
      return {
        tone: 'warning',
        label: m.workers_license_class_conditional({}, options),
        warningDetail: m.workers_license_warning_conditional({}, options),
      }
    case 'unclear':
    case 'unknown':
    default:
      return {
        tone: 'warning',
        label: m.workers_license_class_unclear({}, options),
        warningDetail: m.workers_license_warning_unclear({}, options),
      }
  }
}

export function deriveUpstreamLicenseUrl(
  licenseUrl: string | null | undefined,
  hub: HubKind | null | undefined,
  repoId: string | null | undefined,
): string | null {
  const explicit = isSafeHttpUrl(licenseUrl)
  if (explicit) return explicit
  const repo = repoId?.trim()
  if (!repo || !repo.includes('/')) return null
  if (hub === 'modelscope') {
    return isSafeHttpUrl(`https://modelscope.cn/models/${repo}`)
  }
  if (hub === 'huggingface' || !hub) {
    return isSafeHttpUrl(`https://huggingface.co/${repo}`)
  }
  return null
}

// ── TTS `defaults_json` Voice & Alias Serialization ──

export interface VoiceAliasRow {
  alias: string
  target: string
}

export interface TtsModelDefaultsDraft {
  defaultVoice: string
  voiceAliases: VoiceAliasRow[]
  fallbackUnknownVoiceToDefault: boolean
}

export function parseTtsDefaults(defaultsJson: Record<string, unknown> | null | undefined): TtsModelDefaultsDraft {
  const obj = defaultsJson && typeof defaultsJson === 'object' ? defaultsJson : {}
  const defaultVoice = typeof obj.default_voice === 'string' ? obj.default_voice : ''
  const fallbackUnknownVoiceToDefault = Boolean(obj.fallback_unknown_voice_to_default)
  const voiceAliases: VoiceAliasRow[] = []
  const rawAliases = obj.voice_aliases
  if (rawAliases && typeof rawAliases === 'object' && !Array.isArray(rawAliases)) {
    for (const [alias, target] of Object.entries(rawAliases as Record<string, unknown>)) {
      if (typeof target === 'string') {
        voiceAliases.push({ alias, target })
      }
    }
  }
  return {
    defaultVoice,
    voiceAliases,
    fallbackUnknownVoiceToDefault,
  }
}

export function validateVoiceAliasRows(rows: readonly VoiceAliasRow[]): {
  valid: boolean
  duplicateAliases: string[]
  incompleteCount: number
} {
  const seen = new Set<string>()
  const duplicates = new Set<string>()
  let incompleteCount = 0

  for (const row of rows) {
    const alias = row.alias.trim()
    const target = row.target.trim()
    if (!alias && !target) continue
    if (!alias || !target) {
      incompleteCount += 1
      continue
    }
    if (seen.has(alias)) {
      duplicates.add(alias)
    } else {
      seen.add(alias)
    }
  }

  return {
    valid: duplicates.size === 0 && incompleteCount === 0,
    duplicateAliases: [...duplicates],
    incompleteCount,
  }
}

export function serializeTtsDefaults(
  draft: TtsModelDefaultsDraft,
  existingDefaults?: Record<string, unknown> | null,
): Record<string, unknown> {
  const next: Record<string, unknown> =
    existingDefaults && typeof existingDefaults === 'object' ? { ...existingDefaults } : {}

  const trimmedDefault = draft.defaultVoice.trim()
  if (trimmedDefault) {
    next.default_voice = trimmedDefault
  } else {
    delete next.default_voice
  }

  const aliases: Record<string, string> = {}
  for (const row of draft.voiceAliases) {
    const alias = row.alias.trim()
    const target = row.target.trim()
    if (alias && target) {
      aliases[alias] = target
    }
  }
  if (Object.keys(aliases).length > 0) {
    next.voice_aliases = aliases
  } else {
    delete next.voice_aliases
  }

  next.fallback_unknown_voice_to_default = Boolean(draft.fallbackUnknownVoiceToDefault)
  return next
}

// ── Download File Payload Builders ──

function slugifyVariant(raw: string): string {
  return (
    raw
      .toLowerCase()
      .replace(/\.[^.]+$/, '')
      .replace(/[^a-z0-9._-]+/g, '-')
      .replace(/^-+|-+$/g, '') || 'default'
  )
}

export function buildHubWorkerModelId(hub: HubKind, repoId: string, selectedFiles: readonly string[]): string {
  const prefix = hub === 'modelscope' ? 'ms' : 'hf'
  const firstFile = selectedFiles[0] ?? 'default'
  const baseName = firstFile.split('/').pop() ?? firstFile
  const baseSlug = slugifyVariant(baseName)
  const slug = selectedFiles.length <= 1 ? baseSlug : `${baseSlug}-${selectedFiles.length}f`
  return `${prefix}/${repoId.trim()}@${slug}`
}

function buildHubCandidateUrl(hub: HubKind, repoId: string, revision: string, path: string): string {
  const encodedPath = path
    .split('/')
    .map((seg) => encodeURIComponent(seg))
    .join('/')
  if (hub === 'modelscope') {
    return `https://modelscope.cn/models/${repoId}/resolve/${encodeURIComponent(revision)}/${encodedPath}`
  }
  return `https://huggingface.co/${repoId}/resolve/${encodeURIComponent(revision)}/${encodedPath}`
}

function coerceFileChecksum(raw: unknown, sizeBytes: number): FileChecksum {
  if (raw && typeof raw === 'object') {
    const obj = raw as Record<string, unknown>
    if (obj.kind === 'sha256' && typeof obj.sha256 === 'string' && obj.sha256.trim()) {
      return { kind: 'sha256', sha256: obj.sha256.trim() }
    }
    if (obj.kind === 'git_blob_sha1' && typeof obj.oid === 'string' && obj.oid.trim()) {
      return {
        kind: 'git_blob_sha1',
        oid: obj.oid.trim(),
        size: typeof obj.size === 'number' ? obj.size : sizeBytes,
      }
    }
  }
  if (typeof raw === 'string' && raw.trim()) {
    return { kind: 'sha256', sha256: raw.trim() }
  }
  return { kind: 'sha256', sha256: '0'.repeat(64) }
}

export function buildFilesFromDiscoverPackage(
  item: DiscoverModelItem,
  pkg: DiscoverModelPackage,
): ModelDownloadFile[] {
  const revision = 'main'
  const files: ModelDownloadFile[] = []

  for (const rawFile of pkg.files ?? []) {
    if (!rawFile || typeof rawFile !== 'object') continue
    const fileKey =
      (typeof rawFile.file_key === 'string' && rawFile.file_key.trim()) ||
      (typeof rawFile.path === 'string' && rawFile.path.trim()) ||
      (typeof rawFile.filename === 'string' && rawFile.filename.trim()) ||
      ''
    if (!fileKey) continue
    const sizeBytes =
      typeof rawFile.size_bytes === 'number'
        ? rawFile.size_bytes
        : typeof rawFile.size === 'number'
          ? rawFile.size
          : 0
    const checksum = coerceFileChecksum(rawFile.checksum ?? rawFile.sha256, sizeBytes)
    const hubPath =
      typeof rawFile.hub_path === 'string' && rawFile.hub_path.trim() ? rawFile.hub_path.trim() : fileKey
    let candidateUrls: string[] = []
    if (Array.isArray(rawFile.candidate_urls)) {
      candidateUrls = rawFile.candidate_urls.filter((u): u is string => typeof u === 'string' && Boolean(u.trim()))
    } else if (typeof rawFile.url === 'string' && rawFile.url.trim()) {
      candidateUrls = [rawFile.url.trim()]
    } else if (item.source_repo) {
      candidateUrls = [buildHubCandidateUrl('huggingface', item.source_repo, revision, hubPath)]
    }
    files.push({
      file_key: fileKey,
      size_bytes: sizeBytes,
      checksum,
      candidate_urls: candidateUrls,
      hub_path: hubPath,
    })
  }

  if (files.length === 0) {
    const fallbackName = `${pkg.package_id}.gguf`
    files.push({
      file_key: fallbackName,
      size_bytes: pkg.weight_bytes,
      checksum: { kind: 'sha256', sha256: '0'.repeat(64) },
      candidate_urls: item.source_repo
        ? [buildHubCandidateUrl('huggingface', item.source_repo, revision, fallbackName)]
        : [],
      hub_path: fallbackName,
    })
  }

  return files
}

export function buildFilesFromHubSelection(
  repo: HubResolvedRepoView,
  selectedPaths: readonly string[],
): ModelDownloadFile[] {
  const revision = repo.revision?.trim() || 'main'
  const selectedSet = new Set(selectedPaths)
  const matchedEntries = repo.files.filter((entry) => selectedSet.has(entry.path))

  if (matchedEntries.length > 0) {
    return matchedEntries.map((entry) => ({
      file_key: entry.path,
      size_bytes: entry.size_bytes,
      checksum: entry.checksum ?? { kind: 'sha256', sha256: '0'.repeat(64) },
      candidate_urls: [buildHubCandidateUrl(repo.hub, repo.repo_id, revision, entry.path)],
      hub_path: entry.path,
    }))
  }

  // Fallback to variants list if `repo.files` was empty (e.g. search summary with variants only)
  return repo.variants
    .filter((variant) => selectedSet.has(variant.filename))
    .map((variant) => ({
      file_key: variant.filename,
      size_bytes: variant.size_bytes,
      checksum: variant.checksum ?? { kind: 'sha256', sha256: '0'.repeat(64) },
      candidate_urls: [buildHubCandidateUrl(repo.hub, repo.repo_id, revision, variant.filename)],
      hub_path: variant.filename,
    }))
}

export function buildFilesFromUpdateCheck(
  model: WorkerModelInventoryItem,
  check: ModelCheckUpdateResponse,
): ModelDownloadFile[] {
  const hub: HubKind = model.source?.source_kind === 'modelscope' ? 'modelscope' : 'huggingface'
  const repoId = model.source?.source_repo?.trim() ?? ''
  const revision = check.remote_revision?.trim() || model.source?.source_revision?.trim() || 'main'

  return check.changed_files.map((file) => ({
    file_key: file.path,
    size_bytes: file.size_bytes,
    checksum: file.checksum ?? { kind: 'sha256', sha256: '0'.repeat(64) },
    candidate_urls: repoId ? [buildHubCandidateUrl(hub, repoId, revision, file.path)] : [],
    hub_path: file.path,
  }))
}

// ── Live SSE Patching: Download Queue & Component Jobs ──

export interface LiveDownloadJob extends WorkerModelDownloadJobRecord {
  bytes_per_sec?: number | null
  current_file?: string | null
  completed_files?: number | null
  total_files?: number | null
}

const ACTIVE_DOWNLOAD_STATUSES: Record<WorkerDownloadJobStatus, boolean> = {
  queued: true,
  running: true,
  paused: true,
  completed: false,
  failed: false,
  cancelled: false,
}

export function isActiveDownloadStatus(status: WorkerDownloadJobStatus): boolean {
  return ACTIVE_DOWNLOAD_STATUSES[status]
}

export function downloadProgressPercent(downloadedBytes: number, totalBytes: number): number | null {
  if (!Number.isFinite(totalBytes) || totalBytes <= 0) return null
  return Math.min(100, Math.max(0, Math.round((Math.max(0, downloadedBytes) / totalBytes) * 100)))
}

export function downloadStageLabel(
  stage: string | null | undefined,
  locale: Locale = getLocale(),
): string {
  const options = { locale }
  switch (stage) {
    case 'preflight':
      return m.workers_download_stage_preflight({}, options)
    case 'probing_mirrors':
      return m.workers_download_stage_probing_mirrors({}, options)
    case 'downloading':
      return m.workers_download_stage_downloading({}, options)
    case 'verifying':
      return m.workers_download_stage_verifying({}, options)
    case 'committing':
      return m.workers_download_stage_committing({}, options)
    default:
      return m.workers_download_stage_queued({}, options)
  }
}

export function downloadStatusPresentation(
  status: WorkerDownloadJobStatus,
  locale: Locale = getLocale(),
): { tone: 'healthy' | 'warning' | 'error' | 'neutral'; label: string } {
  const options = { locale }
  switch (status) {
    case 'running':
      return { tone: 'healthy', label: m.workers_tasks_status_running({}, options) }
    case 'queued':
      return { tone: 'warning', label: m.workers_tasks_status_queued({}, options) }
    case 'paused':
      return { tone: 'warning', label: m.workers_tasks_status_paused({}, options) }
    case 'completed':
      return { tone: 'healthy', label: m.workers_tasks_status_completed({}, options) }
    case 'failed':
      return { tone: 'error', label: m.workers_tasks_status_failed({}, options) }
    case 'cancelled':
      return { tone: 'neutral', label: m.workers_tasks_status_cancelled({}, options) }
  }
}

export function patchDownloadJobsFromSse(
  jobs: readonly LiveDownloadJob[],
  event: ModelDownloadEventPayload,
): { jobs: LiveDownloadJob[]; needsRefetch: boolean; completedModel: string | null } {
  const idx = jobs.findIndex((item) => item.id === event.job_id)
  if (idx === -1) {
    const completedModel =
      event.finished?.outcome.status === 'completed' ? event.finished.outcome.model.model_id : null
    return {
      jobs: [...jobs],
      needsRefetch: true,
      completedModel,
    }
  }

  const current = jobs[idx]
  if (event.finished) {
    const outcome = event.finished.outcome
    let nextStatus: WorkerDownloadJobStatus = current.status
    let errorCode: string | null = current.error_code ?? null
    let errorMessage: string | null = current.error_message ?? null
    let downloadedBytes = current.downloaded_bytes
    if (outcome.status === 'completed') {
      nextStatus = 'completed'
      errorCode = null
      errorMessage = null
      downloadedBytes = current.total_bytes || current.downloaded_bytes
    } else if (outcome.status === 'failed') {
      nextStatus = 'failed'
      errorCode = outcome.error.code ?? 'download_failed'
      errorMessage = outcome.error.message
    } else if (outcome.status === 'cancelled') {
      nextStatus = 'cancelled'
      errorCode = null
      errorMessage = null
    }
    const next = [...jobs]
    next[idx] = {
      ...current,
      status: nextStatus,
      downloaded_bytes: downloadedBytes,
      bytes_per_sec: null,
      error_code: errorCode,
      error_message: errorMessage,
      updated_at: event.timestamp_ms,
      finished_at: event.timestamp_ms,
    }
    return {
      jobs: next,
      needsRefetch: true,
      completedModel:
        outcome.status === 'completed' ? outcome.model.model_id || current.worker_model_id : null,
    }
  }

  if (!event.progress) {
    return { jobs: [...jobs], needsRefetch: false, completedModel: null }
  }

  const p = event.progress
  const nextStage: WorkerDownloadJobStage | null | undefined =
    p.stage === 'unknown' ? current.stage : p.stage
  const next = [...jobs]
  next[idx] = {
    ...current,
    status: 'running',
    stage: nextStage,
    downloaded_bytes: p.downloaded_bytes,
    total_bytes: p.total_bytes > 0 ? p.total_bytes : current.total_bytes,
    selected_mirror: p.selected_mirror ?? current.selected_mirror,
    bytes_per_sec: p.bytes_per_sec ?? current.bytes_per_sec ?? null,
    current_file: p.current_file ?? current.current_file ?? null,
    completed_files: p.completed_files ?? current.completed_files ?? null,
    total_files: p.total_files ?? current.total_files ?? null,
    updated_at: event.timestamp_ms,
  }
  return { jobs: next, needsRefetch: false, completedModel: null }
}

export interface LiveComponentJobState {
  job_id: string
  component_id: string
  stage: string
  downloaded_bytes: number
  total_bytes: number | null
  message: string | null
  status: 'running' | 'installed' | 'uninstalled' | 'failed' | 'cancelled'
  error_message: string | null
  updated_at: number
}

export function patchComponentJobsFromSse(
  currentMap: Readonly<Record<string, LiveComponentJobState>>,
  event: ComponentJobEventPayload,
): { jobs: Record<string, LiveComponentJobState>; finishedOutcome?: ComponentFinished['outcome'] } {
  const prev = currentMap[event.component_id]
  if (event.finished) {
    const outcome = event.finished.outcome
    const nextState: LiveComponentJobState = {
      job_id: event.job_id,
      component_id: event.component_id,
      stage: outcome.status,
      downloaded_bytes: prev?.downloaded_bytes ?? 0,
      total_bytes: prev?.total_bytes ?? null,
      message: prev?.message ?? null,
      status: outcome.status,
      error_message: outcome.status === 'failed' ? outcome.error.message : null,
      updated_at: event.timestamp_ms,
    }
    return {
      jobs: { ...currentMap, [event.component_id]: nextState },
      finishedOutcome: outcome,
    }
  }

  if (!event.progress) {
    return { jobs: { ...currentMap } }
  }

  const p = event.progress
  const nextState: LiveComponentJobState = {
    job_id: event.job_id,
    component_id: event.component_id,
    stage: p.stage,
    downloaded_bytes: p.downloaded_bytes,
    total_bytes: p.total_bytes ?? null,
    message: p.message ?? null,
    status: 'running',
    error_message: null,
    updated_at: event.timestamp_ms,
  }
  return {
    jobs: { ...currentMap, [event.component_id]: nextState },
  }
}

export function componentProgressPercent(downloadedBytes: number, totalBytes: number | null | undefined): number | null {
  if (totalBytes == null || !Number.isFinite(totalBytes) || totalBytes <= 0) return null
  return Math.min(100, Math.max(0, Math.round((Math.max(0, downloadedBytes) / totalBytes) * 100)))
}

export function componentStageLabel(stage: string, locale: Locale = getLocale()): string {
  const options = { locale }
  switch (stage.toLowerCase()) {
    case 'preflight':
      return m.workers_comp_stage_preflight({}, options)
    case 'downloading':
      return m.workers_comp_stage_downloading({}, options)
    case 'verifying':
      return m.workers_comp_stage_verifying({}, options)
    case 'extracting':
      return m.workers_comp_stage_extracting({}, options)
    case 'draining':
      return m.workers_comp_stage_draining({}, options)
    case 'activating':
    case 'installing':
      return m.workers_comp_stage_activating({}, options)
    case 'removing':
    case 'uninstalling':
      return m.workers_comp_stage_removing({}, options)
    case 'installed':
      return m.workers_comp_status_installed({}, options)
    case 'uninstalled':
      return m.workers_comp_status_uninstalled({}, options)
    case 'failed':
      return m.workers_tasks_status_failed({}, options)
    case 'cancelled':
      return m.workers_tasks_status_cancelled({}, options)
    default:
      return stage
  }
}
