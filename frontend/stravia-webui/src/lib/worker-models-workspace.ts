import * as m from '#lib/paraglide/messages.js'
import { getLocale, type Locale } from '#lib/paraglide/runtime.js'
import { isSafeHttpUrl } from '#lib/safe-markdown.js'
import type {
  ComponentJobEventPayload,
  ComponentOutcome,
  DiscoverModelItem,
  DiscoverModelPackage,
  EnqueueModelDownloadRequest,
  FileChecksum,
  HardwareFitTier,
  HubKind,
  HubResolvedRepoView,
  HubResolvedVariant,
  ModelCardApiResponse,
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
  engine_id: string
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

const SELECTION_POLICY_MAP: Record<WorkerModelSelectionPolicy, true> = { auto: true, force_disabled: true }

export function isValidSelectionPolicy(value: unknown): value is WorkerModelSelectionPolicy {
  return typeof value === 'string' && Object.hasOwn(SELECTION_POLICY_MAP, value)
}

// ── 4-Tier Hardware Fit Classification & Default Filtering ──

export type DiscoverFitFilter = 'suitable' | 'all' | HardwareFitTier

export const DEFAULT_DISCOVER_FIT_FILTER: DiscoverFitFilter = 'suitable'

export const HARDWARE_FIT_ORDER: Record<HardwareFitTier, number> = {
  recommended: 0,
  compatible: 1,
  size_unknown: 2,
  insufficient_memory: 3,
  engine_unavailable: 4,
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

export function hardwareFitPresentation(tier: HardwareFitTier, locale: Locale = getLocale()): HardwareFitPresentation {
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
    case 'size_unknown':
      return {
        tier,
        tone: 'neutral',
        label: m.workers_fit_size_unknown({}, options),
        requiresSoftConfirm: false,
        requiresEngineInstall: false,
      }
  }
}

export interface VramUsageBarInfo {
  /** Clamped 0–100 width percentage for the visual bar. */
  barPercent: number
  /** Actual usage percentage (may exceed 100 when OOM). */
  actualPercent: number
  tone: 'healthy' | 'warning' | 'destructive' | 'neutral'
}

export function vramUsageRatio(fit: {
  tier: HardwareFitTier
  estimated_vram_bytes: number
  available_memory_bytes?: number | null
}): VramUsageBarInfo | null {
  if (fit.tier === 'size_unknown' || fit.estimated_vram_bytes <= 0) return null
  const avail = fit.available_memory_bytes
  if (!avail || avail <= 0) return null
  const actualPercent = Math.round((fit.estimated_vram_bytes / avail) * 100)
  const barPercent = Math.min(100, Math.max(4, actualPercent))
  const tone: VramUsageBarInfo['tone'] =
    actualPercent > 100 ? 'destructive' : actualPercent > 80 ? 'warning' : 'healthy'
  return { barPercent, actualPercent, tone }
}

export interface VramHeadroomInfo {
  remainingBytes: number
  availableBytes: number
  exceeded: boolean
}

export function vramHeadroomBytes(fit: {
  tier: HardwareFitTier
  estimated_vram_bytes: number
  available_memory_bytes?: number | null
}): VramHeadroomInfo | null {
  if (fit.tier === 'size_unknown' || fit.estimated_vram_bytes <= 0) return null
  const avail = fit.available_memory_bytes
  if (!avail || avail <= 0) return null
  const remainingBytes = avail - fit.estimated_vram_bytes
  return { remainingBytes, availableBytes: avail, exceeded: remainingBytes < 0 }
}

/**
 * Strip a duplicated model `display_name` prefix from a package label so compact
 * quantization tables surface precision/size tokens (`100M Q8_0 GGUF`, `v4.1 Small Q8_0`)
 * without truncating the suffix.
 */
export function formatCompactPackageLabel(
  displayName: string,
  pkg: Pick<DiscoverModelPackage, 'label' | 'quant' | 'package_id'>,
): string {
  const raw = pkg.label?.trim()
  if (!raw) return pkg.quant?.trim().toUpperCase() || pkg.package_id

  const prefix = displayName.trim()
  if (prefix.length > 0 && raw.toLowerCase().startsWith(prefix.toLowerCase())) {
    const rest = raw.slice(prefix.length)
    if (rest.length === 0) {
      return pkg.quant?.trim().toUpperCase() || pkg.package_id
    }
    if (/^[\s\-_/:(]/.test(rest)) {
      const stripped = rest.replace(/^[\s\-_/:]+/, '').trim()
      if (stripped.length > 0) return stripped
    }
  }
  return raw
}

export interface DiscoverLicenseDisplay {
  label: string
  isRestrictedWarning: boolean
}

/**
 * Format license status for catalog browsing: only explicitly restricted classes
 * (`non_commercial`, `conditional`) use warning emphasis, and upstream repo slugs
 * stored in `license_id` fall back to the localized class label instead of echoing
 * the repository path.
 */
export function discoverLicenseDisplay(
  licenseId: string | null | undefined,
  licenseClass: WorkerModelLicenseClass | null | undefined,
  locale: Locale = getLocale(),
): DiscoverLicenseDisplay {
  const meta = licenseClassPresentation(licenseClass, locale)
  const isRestrictedWarning = licenseClass === 'non_commercial' || licenseClass === 'conditional'
  const trimmedId = licenseId?.trim()
  const looksLikeRepoSlug = Boolean(trimmedId && trimmedId.includes('/'))
  const label = trimmedId && !looksLikeRepoSlug ? trimmedId : meta.label
  return { label, isRestrictedWarning }
}

export function isPackageDownloadable(item: DiscoverModelItem, pkg: DiscoverModelPackage): boolean {
  if (typeof pkg.downloadable === 'boolean') return pkg.downloadable
  return buildFilesFromDiscoverPackage(item, pkg).ok
}

export function isItemDownloadable(item: DiscoverModelItem): boolean {
  if (typeof item.downloadable === 'boolean') return item.downloadable
  return item.packages.some((pkg) => isPackageDownloadable(item, pkg))
}

export function pickDefaultDiscoverPackage(item: DiscoverModelItem): DiscoverModelPackage | null {
  if (item.packages.length === 0) return null
  const downloadablePkgs = item.packages.filter((pkg) => isPackageDownloadable(item, pkg))
  const pool = downloadablePkgs.length > 0 ? downloadablePkgs : item.packages
  return (
    pool.find((p) => p.is_default && p.hardware_fit.tier === 'recommended') ??
    pool.find((p) => p.is_default && p.hardware_fit.tier === 'compatible') ??
    pool.find((p) => p.hardware_fit.tier === 'recommended') ??
    pool.find((p) => p.hardware_fit.tier === 'compatible') ??
    pool.find((p) => p.is_default) ??
    pool[0]
  )
}

export type DiscoverSortOrder = 'recommended' | 'newest' | 'smallest' | 'name'

export function sortDiscoverItems(items: readonly DiscoverModelItem[], sort: DiscoverSortOrder): DiscoverModelItem[] {
  const copy = items.slice()
  const parseTs = (iso?: string | null): number => {
    if (!iso) return 0
    const ms = Date.parse(iso)
    return Number.isFinite(ms) ? ms : 0
  }
  const minWeight = (item: DiscoverModelItem): number => {
    const pkg = pickDefaultDiscoverPackage(item)
    return pkg && pkg.weight_bytes > 0 ? pkg.weight_bytes : Number.MAX_SAFE_INTEGER
  }
  switch (sort) {
    case 'newest':
      copy.sort(
        (a, b) => parseTs(b.released_at) - parseTs(a.released_at) || a.display_name.localeCompare(b.display_name),
      )
      break
    case 'smallest':
      copy.sort((a, b) => minWeight(a) - minWeight(b) || a.display_name.localeCompare(b.display_name))
      break
    case 'name':
      copy.sort((a, b) => a.display_name.localeCompare(b.display_name))
      break
    case 'recommended':
    default:
      copy.sort((a, b) => {
        const featDiff = Number(Boolean(b.featured)) - Number(Boolean(a.featured))
        if (featDiff !== 0) return featDiff
        const rankDiff = (a.featured_rank ?? 9999) - (b.featured_rank ?? 9999)
        if (rankDiff !== 0) return rankDiff
        const dlDiff = Number(isItemDownloadable(b)) - Number(isItemDownloadable(a))
        if (dlDiff !== 0) return dlDiff
        const fitDiff = HARDWARE_FIT_ORDER[a.hardware_fit.tier] - HARDWARE_FIT_ORDER[b.hardware_fit.tier]
        if (fitDiff !== 0) return fitDiff
        const tsDiff = parseTs(b.released_at) - parseTs(a.released_at)
        if (tsDiff !== 0) return tsDiff
        return a.display_name.localeCompare(b.display_name)
      })
      break
  }
  return copy
}

export function formatShortReleaseDate(iso: string | null | undefined): string | null {
  if (!iso) return null
  const trimmed = iso.trim()
  const match = /^(\d{4}-\d{2}-\d{2})/.exec(trimmed)
  if (match) return match[1]
  const parsed = Date.parse(trimmed)
  if (!Number.isFinite(parsed)) return null
  return new Date(parsed).toISOString().slice(0, 10)
}

// ── License Presentation ──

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
      return { tone: 'healthy', label: m.workers_license_class_commercial({}, options), warningDetail: null }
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
  return { defaultVoice, voiceAliases, fallbackUnknownVoiceToDefault }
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

  return { valid: duplicates.size === 0 && incompleteCount === 0, duplicateAliases: [...duplicates], incompleteCount }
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

const ZERO_SHA256 = '0'.repeat(64)

export type DownloadFileBlockReason = 'no_files' | 'missing_checksum'

export type ResolvedDownloadFiles =
  { ok: true; files: ModelDownloadFile[] } | { ok: false; reason: DownloadFileBlockReason; files: [] }

export function downloadFileBlockMessage(reason: DownloadFileBlockReason, locale: Locale = getLocale()): string {
  const options = { locale }
  return reason === 'missing_checksum'
    ? m.workers_download_missing_checksum_hint({}, options)
    : m.workers_download_missing_files_hint({}, options)
}

function coerceFileChecksum(raw: unknown, sizeBytes: number): FileChecksum | null {
  if (raw && typeof raw === 'object') {
    const obj = raw as Record<string, unknown>
    if (obj.kind === 'sha256' && typeof obj.sha256 === 'string') {
      const sha256 = obj.sha256.trim()
      if (sha256 && sha256 !== ZERO_SHA256) {
        return { kind: 'sha256', sha256 }
      }
    }
    if (obj.kind === 'git_blob_sha1' && typeof obj.oid === 'string') {
      const oid = obj.oid.trim()
      if (oid) {
        return { kind: 'git_blob_sha1', oid, size: typeof obj.size === 'number' ? obj.size : sizeBytes }
      }
    }
  }
  if (typeof raw === 'string') {
    const sha256 = raw.trim()
    if (sha256 && sha256 !== ZERO_SHA256) {
      return { kind: 'sha256', sha256 }
    }
  }
  return null
}

export function buildFilesFromDiscoverPackage(
  item: DiscoverModelItem,
  pkg: DiscoverModelPackage,
): ResolvedDownloadFiles {
  const effectiveRepo = pkg.source_repo ?? item.source_repo ?? null
  const revision = pkg.source_revision?.trim() || 'main'
  const files: ModelDownloadFile[] = []
  let sawMissingChecksum = false

  for (const rawFile of pkg.files ?? []) {
    if (!rawFile || typeof rawFile !== 'object') continue
    const fileKey =
      (typeof rawFile.file_key === 'string' && rawFile.file_key.trim()) ||
      (typeof rawFile.path === 'string' && rawFile.path.trim()) ||
      (typeof rawFile.filename === 'string' && rawFile.filename.trim()) ||
      ''
    if (!fileKey) continue
    const sizeBytes =
      typeof rawFile.size_bytes === 'number' ? rawFile.size_bytes : typeof rawFile.size === 'number' ? rawFile.size : 0
    const checksum = coerceFileChecksum(rawFile.checksum ?? rawFile.sha256, sizeBytes)
    if (!checksum) {
      sawMissingChecksum = true
      continue
    }
    const hubPath = typeof rawFile.hub_path === 'string' && rawFile.hub_path.trim() ? rawFile.hub_path.trim() : fileKey
    let candidateUrls: string[] = []
    if (Array.isArray(rawFile.candidate_urls)) {
      candidateUrls = rawFile.candidate_urls.filter((u): u is string => typeof u === 'string' && Boolean(u.trim()))
    } else if (typeof rawFile.url === 'string' && rawFile.url.trim()) {
      candidateUrls = [rawFile.url.trim()]
    } else if (effectiveRepo) {
      candidateUrls = [buildHubCandidateUrl('huggingface', effectiveRepo, revision, hubPath)]
    }
    files.push({ file_key: fileKey, size_bytes: sizeBytes, checksum, candidate_urls: candidateUrls, hub_path: hubPath })
  }

  if (sawMissingChecksum) {
    return { ok: false, reason: 'missing_checksum', files: [] }
  }
  if (files.length === 0) {
    return { ok: false, reason: 'no_files', files: [] }
  }
  return { ok: true, files }
}

/** Resolve every selected path from the manifest or its variant; never enqueue a partial selection. */
export function buildFilesFromHubSelection(
  repo: HubResolvedRepoView,
  selectedPaths: readonly string[],
): ResolvedDownloadFiles {
  const revision = repo.revision?.trim() || 'main'
  if (!selectedPaths.length) return { ok: false, reason: 'no_files', files: [] }
  const files: ModelDownloadFile[] = []
  for (const path of new Set(selectedPaths)) {
    const entry =
      repo.files.find((file) => file.path === path) ?? repo.variants.find((variant) => variant.filename === path)
    if (!entry) return { ok: false, reason: 'no_files', files: [] }
    const checksum = coerceFileChecksum(entry.checksum, entry.size_bytes)
    if (!checksum) {
      return { ok: false, reason: 'missing_checksum', files: [] }
    }
    files.push({
      file_key: path,
      size_bytes: entry.size_bytes,
      checksum,
      candidate_urls: [buildHubCandidateUrl(repo.hub, repo.repo_id, revision, path)],
      hub_path: path,
    })
  }
  return { ok: true, files }
}

export function buildFilesFromCardVariant(
  card: Pick<ModelCardApiResponse, 'hub' | 'repo_id' | 'revision'>,
  variant: Pick<HubResolvedVariant, 'filename' | 'size_bytes' | 'checksum'>,
): ResolvedDownloadFiles {
  const filename = variant.filename.trim()
  if (!filename) {
    return { ok: false, reason: 'no_files', files: [] }
  }
  const checksum = coerceFileChecksum(variant.checksum, variant.size_bytes)
  if (!checksum) {
    return { ok: false, reason: 'missing_checksum', files: [] }
  }
  const revision = card.revision?.trim() || 'main'
  return {
    ok: true,
    files: [
      {
        file_key: filename,
        size_bytes: variant.size_bytes,
        checksum,
        candidate_urls: [buildHubCandidateUrl(card.hub, card.repo_id, revision, filename)],
        hub_path: filename,
      },
    ],
  }
}

/** 保留调用方明确选择的节点引擎；模型系列不是引擎 ID。 */
export function buildCardVariantDownloadRequest(
  card: ModelCardApiResponse,
  variant: HubResolvedVariant,
  engineId: string,
): { ok: true; payload: EnqueueModelDownloadRequest } | { ok: false; reason: DownloadFileBlockReason } {
  const resolved = buildFilesFromCardVariant(card, variant)
  if (!resolved.ok) return { ok: false, reason: resolved.reason }
  const revision = card.revision?.trim() || 'main'
  return {
    ok: true,
    payload: {
      engine_id: engineId,
      worker_model_id: buildHubWorkerModelId(card.hub, card.repo_id, [variant.filename]),
      files: resolved.files,
      source_metadata: {
        source_kind: card.hub === 'modelscope' ? 'modelscope' : 'hf',
        source_repo: card.repo_id,
        source_revision: revision,
        license_id: card.license_id ?? null,
        license_class: card.license_class,
        gated: card.gated,
      },
      model_source_key: card.model_source_key,
      license_id: card.license_id ?? undefined,
      license_class: card.license_class,
      license_url: card.license_url ?? undefined,
      gated: card.gated,
      hub: card.hub,
    },
  }
}

export function buildFilesFromUpdateCheck(
  model: WorkerModelInventoryItem,
  check: ModelCheckUpdateResponse,
): ResolvedDownloadFiles {
  if (check.changed_files.length === 0) {
    return { ok: false, reason: 'no_files', files: [] }
  }
  const hub: HubKind = model.source?.source_kind === 'modelscope' ? 'modelscope' : 'huggingface'
  const repoId = model.source?.source_repo?.trim() ?? ''
  const revision = check.remote_revision?.trim() || model.source?.source_revision?.trim() || 'main'

  const files: ModelDownloadFile[] = []
  for (const file of check.changed_files) {
    const checksum = coerceFileChecksum(file.checksum, file.size_bytes)
    if (!checksum) {
      return { ok: false, reason: 'missing_checksum', files: [] }
    }
    files.push({
      file_key: file.path,
      size_bytes: file.size_bytes,
      checksum,
      candidate_urls: repoId ? [buildHubCandidateUrl(hub, repoId, revision, file.path)] : [],
      hub_path: file.path,
    })
  }
  return { ok: true, files }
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

export function downloadProgressPercent(downloadedBytes: number, totalBytes: number | null | undefined): number | null {
  if (totalBytes == null || !Number.isFinite(totalBytes) || totalBytes <= 0) return null
  return Math.min(100, Math.max(0, Math.round((Math.max(0, downloadedBytes) / totalBytes) * 100)))
}

export function downloadStageLabel(stage: string | null | undefined, locale: Locale = getLocale()): string {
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

/** Patch only the addressed worker's current attempt. Ignore older progress and repeated terminal events. */
export function patchDownloadJobsFromSse(
  jobs: readonly LiveDownloadJob[],
  event: ModelDownloadEventPayload,
): { jobs: LiveDownloadJob[]; needsRefetch: boolean; completedModel: string | null } {
  const idx = jobs.findIndex((item) => item.id === event.job_id && item.worker_id === event.worker_id)
  if (idx === -1) {
    const completedModel = event.finished?.outcome.status === 'completed' ? event.finished.outcome.model.model_id : null
    return { jobs: [...jobs], needsRefetch: true, completedModel }
  }

  const current = jobs[idx]
  if (event.timestamp_ms < current.updated_at || !isActiveDownloadStatus(current.status)) {
    return { jobs: [...jobs], needsRefetch: false, completedModel: null }
  }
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
      errorCode = outcome.error.code || 'download_failed'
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
      completedModel: outcome.status === 'completed' ? outcome.model.model_id || current.worker_model_id : null,
    }
  }

  if (!event.progress) {
    return { jobs: [...jobs], needsRefetch: false, completedModel: null }
  }

  const p = event.progress
  const nextStage: WorkerDownloadJobStage | null | undefined = p.stage === 'unknown' ? current.stage : p.stage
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
  error_code?: string
  rolled_back?: boolean
  updated_at: number
}

export function patchComponentJobsFromSse(
  currentMap: Readonly<Record<string, LiveComponentJobState>>,
  event: ComponentJobEventPayload,
): { jobs: Record<string, LiveComponentJobState>; finishedOutcome?: ComponentOutcome } {
  const prev = currentMap[event.component_id]
  if (event.finished) {
    const outcome = event.finished
    const details = outcome.status === 'failed' ? outcome.error.details : null
    const nextState: LiveComponentJobState = {
      job_id: event.job_id,
      component_id: event.component_id,
      stage: outcome.status,
      downloaded_bytes: prev?.downloaded_bytes ?? 0,
      total_bytes: prev?.total_bytes ?? null,
      message: prev?.message ?? null,
      status: outcome.status,
      error_message: outcome.status === 'failed' ? outcome.error.message : null,
      error_code: outcome.status === 'failed' ? outcome.error.code : undefined,
      rolled_back: !!details && typeof details === 'object' && 'rolled_back' in details && details.rolled_back === true,
      updated_at: event.timestamp_ms,
    }
    return { jobs: { ...currentMap, [event.component_id]: nextState }, finishedOutcome: outcome }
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
  return { jobs: { ...currentMap, [event.component_id]: nextState } }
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

const KNOWN_COMPONENT_JOB_MESSAGES: Record<string, (options: { locale: Locale }) => string> = {
  'verifying worker runtime minisign signature': (opts) => m.workers_comp_job_msg_verifying_signature({}, opts),
  'verifying component archive integrity': (opts) => m.workers_comp_job_msg_verifying_archive({}, opts),
  'extracting and verifying signed component files': (opts) => m.workers_comp_job_msg_extracting_signed({}, opts),
  'activating signed component': (opts) => m.workers_comp_job_msg_activating({}, opts),
  'verifying local offline package': (opts) => m.workers_comp_job_msg_verifying_offline({}, opts),
  'activating offline component': (opts) => m.workers_comp_job_msg_activating_offline({}, opts),
  'downloading engine-llama release archive': (opts) => m.workers_comp_job_msg_downloading_llama({}, opts),
  'extracting upstream engine-llama archive': (opts) => m.workers_comp_job_msg_extracting_llama({}, opts),
  'probing libllama and activating version': (opts) => m.workers_comp_job_msg_probing_llama({}, opts),
  'downloading engine-audio release archive': (opts) => m.workers_comp_job_msg_downloading_audio({}, opts),
  'downloading companion runtime archive': (opts) => m.workers_comp_job_msg_downloading_companion({}, opts),
  'verifying upstream sha-256 digests': (opts) => m.workers_comp_job_msg_verifying_sha256({}, opts),
  'extracting upstream engine-audio archive': (opts) => m.workers_comp_job_msg_extracting_audio({}, opts),
  'probing libaudiocpp abi and activating version': (opts) => m.workers_comp_job_msg_probing_audio({}, opts),
  'downloading component package from transfer grant': (opts) => m.workers_comp_job_msg_downloading_transfer({}, opts),
  'removing component directory and updating active.json': (opts) => m.workers_comp_job_msg_removing({}, opts),
}

export function formatComponentJobMessage(
  message: string | null | undefined,
  status: LiveComponentJobState['status'],
  locale: Locale = getLocale(),
): string | null {
  const trimmed = message?.trim()
  if (!trimmed) return null
  const resolver = KNOWN_COMPONENT_JOB_MESSAGES[trimmed.toLowerCase()]
  if (resolver) {
    // Once installation/uninstallation has finished, suppress stale in-progress status messages
    // (such as "probing libaudiocpp ABI and activating version") next to the terminal badge.
    if (status === 'installed' || status === 'uninstalled') {
      return null
    }
    return resolver({ locale })
  }
  return trimmed
}
