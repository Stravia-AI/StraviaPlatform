import * as m from '#lib/paraglide/messages.js'
import { formatBytes } from '#lib/format.js'
import { getLocale, type Locale } from '#lib/paraglide/runtime.js'
import type {
  WorkerAdminState,
  WorkerDeploymentMode,
  WorkerDetailView,
  WorkerRuntimeConnectionState,
  WorkerSseEvent,
  WorkerSummaryView,
} from '#lib/types/worker.js'

export type WorkerStatusTone = 'healthy' | 'warning' | 'error' | 'neutral'

export type WorkerStatusKey =
  'online' | 'reconnecting' | 'draining' | 'draining_offline' | 'pending' | 'disabled' | 'revoked' | 'offline'

export interface WorkerStatusPresentation {
  key: WorkerStatusKey
  tone: WorkerStatusTone
  label: string
}

export function resolveWorkerStatus(
  worker: Pick<WorkerSummaryView, 'admin_state' | 'connection_state'>,
  locale: Locale = getLocale(),
): WorkerStatusPresentation {
  const options = { locale }
  const adminState: WorkerAdminState = worker.admin_state
  const connState: WorkerRuntimeConnectionState = worker.connection_state

  if (adminState === 'revoked') {
    return { key: 'revoked', tone: 'error', label: m.workers_status_revoked({}, options) }
  }
  if (adminState === 'disabled') {
    return { key: 'disabled', tone: 'neutral', label: m.workers_status_disabled({}, options) }
  }
  if (adminState === 'pending') {
    return { key: 'pending', tone: 'warning', label: m.workers_status_pending({}, options) }
  }
  if (adminState === 'draining') {
    if (connState === 'offline') {
      return { key: 'draining_offline', tone: 'warning', label: m.workers_status_draining_offline({}, options) }
    }
    return { key: 'draining', tone: 'warning', label: m.workers_status_draining({}, options) }
  }
  if (connState === 'online') {
    return { key: 'online', tone: 'healthy', label: m.workers_status_online({}, options) }
  }
  if (connState === 'reconnecting_grace') {
    return { key: 'reconnecting', tone: 'warning', label: m.workers_status_reconnecting({}, options) }
  }
  return { key: 'offline', tone: 'neutral', label: m.workers_status_offline({}, options) }
}

export function workerStatusSortOrder(worker: Pick<WorkerSummaryView, 'admin_state' | 'connection_state'>): number {
  switch (resolveWorkerStatus(worker).key) {
    case 'online':
      return 0
    case 'draining':
      return 1
    case 'reconnecting':
      return 2
    case 'pending':
      return 3
    case 'draining_offline':
      return 4
    case 'offline':
      return 5
    case 'disabled':
      return 6
    case 'revoked':
      return 7
  }
}

export function workerDeploymentModeLabel(mode: WorkerDeploymentMode, locale: Locale = getLocale()): string {
  const options = { locale }
  return mode === 'managed_sidecar' ? m.workers_source_local_sidecar({}, options) : m.workers_source_remote({}, options)
}

export function formatWorkerOsArch(os?: string | null, arch?: string | null): string | null {
  const parts = [os?.trim(), arch?.trim()].filter((part): part is string => Boolean(part))
  return parts.length > 0 ? parts.join('/') : null
}

export function formatAcceleratorBackend(backend: string): string {
  switch (backend.toLowerCase()) {
    case 'cuda':
      return 'CUDA'
    case 'vulkan':
      return 'Vulkan'
    case 'metal':
      return 'Metal'
    case 'cpu':
      return 'CPU'
    default:
      return backend.toUpperCase()
  }
}

export function formatWorkerCapability(capability: string, locale: Locale = getLocale()): string {
  const opts = { locale }
  switch (capability.trim().toLowerCase()) {
    case 'tts':
      return m.workers_cap_tts({}, opts)
    case 'stt':
      return m.workers_cap_stt({}, opts)
    case 'media_preprocess':
      return m.workers_cap_media_preprocess({}, opts)
    case 'image_generation':
      return m.workers_cap_image_generation({}, opts)
    case 'chat':
    case 'llm':
    case 'llm_chat':
      return m.workers_cap_chat({}, opts)
    case 'rerank':
      return m.route_purpose_rerank({}, opts)
    case 'embedding':
    case 'embeddings':
      return m.workers_cap_embedding({}, opts)
    case 'browser':
    case 'browser_automation':
      return m.workers_cap_browser({}, opts)
    default:
      return capability
  }
}

export function formatBytesPerSec(bytesPerSec: number | null | undefined, locale: Locale = getLocale()): string {
  if (bytesPerSec == null || !Number.isFinite(bytesPerSec) || bytesPerSec <= 0) return '–'
  return `${formatBytes(bytesPerSec, locale)}/s`
}

const BYTES_PER_MIB = 1024 * 1024

export function mibToBytesPerSec(rawMib: string): number | null {
  const trimmed = rawMib.trim()
  if (!trimmed) return null
  const num = Number(trimmed)
  if (!Number.isFinite(num) || num <= 0) return null
  return Math.max(1, Math.round(num * BYTES_PER_MIB))
}

export function bytesPerSecToMibInput(bytesPerSec: number | null | undefined): string {
  if (bytesPerSec == null || !Number.isFinite(bytesPerSec) || bytesPerSec <= 0) return ''
  const mib = bytesPerSec / BYTES_PER_MIB
  return Number.isInteger(mib) ? String(mib) : mib.toFixed(1).replace(/\.0$/, '')
}

export function formatGraceRemaining(
  expiresAtMs: number | null | undefined,
  nowMs: number = Date.now(),
): string | null {
  if (expiresAtMs == null || !Number.isFinite(expiresAtMs)) return null
  const remainingSec = Math.max(0, Math.ceil((expiresAtMs - nowMs) / 1000))
  if (remainingSec === 0) return '0s'
  const minutes = Math.floor(remainingSec / 60)
  const seconds = remainingSec % 60
  if (minutes === 0) return `${seconds}s`
  return `${minutes}m ${String(seconds).padStart(2, '0')}s`
}

function shellSingleQuote(value: string): string {
  return `'${value.replaceAll("'", "'\\''")}'`
}

/**
 * Builds the remote worker enrollment command using `--token-stdin` so the one-time
 * `swe_` token NEVER appears in CLI arguments (`ps` output).
 */
export function buildEnrollmentCommand(platformUrl: string, token: string): string {
  const normalizedUrl = platformUrl.trim().replace(/\/+$/, '') || 'http://localhost:8080'
  return `printf '%s\\n' ${shellSingleQuote(token)} | stravia-worker enroll --platform-url ${shellSingleQuote(normalizedUrl)} --token-stdin --write-config`
}

export function defaultPlatformOrigin(): string {
  if (typeof window !== 'undefined' && window.location?.origin && window.location.origin !== 'null') {
    return window.location.origin
  }
  return 'http://localhost:8080'
}

export function workerDisplayName(worker: Pick<WorkerSummaryView, 'id' | 'name'>): string {
  return worker.name.trim() || worker.id
}

export function workerSearchText(worker: WorkerSummaryView, locale: Locale = getLocale()): string {
  return [
    worker.name,
    worker.id,
    worker.hostname,
    worker.os,
    worker.arch,
    worker.worker_software_version,
    worker.gpu_summary?.primary_name,
    worker.gpu_summary?.backend,
    workerDeploymentModeLabel(worker.deployment_mode, locale),
    resolveWorkerStatus(worker, locale).label,
    ...worker.tags,
  ]
    .filter(Boolean)
    .join(' ')
    .toLocaleLowerCase()
}

/** Merge one event by worker ID without mutating cached rows. Refetch unknown workers and changed connections. */
export function applyWorkerSseToList(
  workers: readonly WorkerSummaryView[],
  event: WorkerSseEvent,
): { workers: WorkerSummaryView[]; needsRefetch: boolean } {
  const workerId = event.payload.worker_id
  const index = workers.findIndex((item) => item.id === workerId)
  if (index === -1) {
    return { workers: [...workers], needsRefetch: true }
  }
  const current = workers[index]
  let updated: WorkerSummaryView = current
  let needsRefetch = false

  switch (event.type) {
    case 'worker_state': {
      updated = {
        ...current,
        admin_state: event.payload.admin_state,
        connection_state: event.payload.connection_state,
        runtime_id: event.payload.runtime_id ?? current.runtime_id,
        last_seen_at: event.payload.timestamp_ms,
        updated_at: event.payload.timestamp_ms,
      }
      if (
        event.payload.connection_state === 'online' &&
        (current.connection_state !== 'online' || updated.runtime_id !== current.runtime_id)
      ) {
        // Do not expose the previous connection's load while the new snapshot is in flight.
        updated.telemetry_summary = null
        updated.active_task_count = 0
        updated.active_download_count = 0
        needsRefetch = true
      }
      break
    }
    case 'worker_telemetry': {
      const { telemetry, capability_slots: slots, timestamp_ms } = event.payload
      const totalSlots = slots.reduce((sum, s) => sum + s.total_slots, 0)
      const usedSlots = slots.reduce((sum, s) => sum + s.used_slots, 0)
      const availableSlots = slots.reduce((sum, s) => sum + s.available_slots, 0)
      let gpuSummary = current.gpu_summary ?? null
      if (gpuSummary && telemetry && telemetry.gpu_devices.length > 0) {
        const usedVram = telemetry.gpu_devices.reduce((sum, g) => sum + g.used_vram_bytes, 0)
        const freeVram = telemetry.gpu_devices.reduce((sum, g) => sum + g.free_vram_bytes, 0)
        gpuSummary = { ...gpuSummary, used_vram_bytes: usedVram, free_vram_bytes: freeVram }
      }
      let storageSummary = current.storage_summary ?? null
      if (storageSummary && telemetry?.runtime_root_available_bytes != null) {
        storageSummary = { ...storageSummary, runtime_root_available_bytes: telemetry.runtime_root_available_bytes }
      }
      const activeTasks =
        telemetry?.active_tasks ?? current.telemetry_summary?.active_tasks ?? current.active_task_count
      const queuedTasks = telemetry?.queued_tasks ?? current.telemetry_summary?.queued_tasks ?? 0
      const activeDownloads =
        telemetry?.active_downloads ?? current.telemetry_summary?.active_downloads ?? current.active_download_count
      updated = {
        ...current,
        gpu_summary: gpuSummary,
        storage_summary: storageSummary,
        telemetry_summary: {
          active_tasks: activeTasks,
          queued_tasks: queuedTasks,
          active_downloads: activeDownloads,
          total_slots: totalSlots,
          used_slots: usedSlots,
          available_slots: availableSlots,
          available_capabilities: current.telemetry_summary?.available_capabilities ?? [
            ...new Set(slots.map((s) => s.capability)),
          ],
        },
        active_task_count: activeTasks,
        active_download_count: activeDownloads,
        last_seen_at: timestamp_ms,
      }
      break
    }
    case 'worker_models_changed': {
      const readyCount = event.payload.models.filter((model) => model.install_state === 'ready').length
      updated = { ...current, installed_model_count: readyCount, updated_at: event.payload.timestamp_ms }
      break
    }
    case 'worker_tasks_changed': {
      const activeCount = event.payload.active_task_ids.length
      updated = {
        ...current,
        active_task_count: activeCount,
        telemetry_summary: current.telemetry_summary
          ? { ...current.telemetry_summary, active_tasks: activeCount }
          : current.telemetry_summary,
        last_seen_at: event.payload.timestamp_ms,
      }
      break
    }
    case 'model_download':
    case 'component_job': {
      if (event.payload.finished) needsRefetch = true
      break
    }
  }

  if (updated === current) return { workers: [...workers], needsRefetch }
  const next = [...workers]
  next[index] = updated
  return { workers: next, needsRefetch }
}

export function applyWorkerSseToDetail(
  detail: WorkerDetailView,
  event: WorkerSseEvent,
): { detail: WorkerDetailView; needsRefetch: boolean } {
  if (event.payload.worker_id !== detail.id) {
    return { detail, needsRefetch: false }
  }
  switch (event.type) {
    case 'worker_state': {
      const cameOnline = event.payload.connection_state === 'online' && detail.connection_state !== 'online'
      return {
        detail: {
          ...detail,
          admin_state: event.payload.admin_state,
          connection_state: event.payload.connection_state,
          runtime_id: event.payload.runtime_id ?? detail.runtime_id,
          last_seen_at: event.payload.timestamp_ms,
          updated_at: event.payload.timestamp_ms,
        },
        needsRefetch: cameOnline,
      }
    }
    case 'worker_telemetry':
      return {
        detail: {
          ...detail,
          telemetry: event.payload.telemetry ?? detail.telemetry,
          capability_slots: event.payload.capability_slots,
          last_seen_at: event.payload.timestamp_ms,
        },
        needsRefetch: false,
      }
    case 'worker_models_changed':
      return {
        detail: {
          ...detail,
          installed_model_count: event.payload.models.filter((model) => model.install_state === 'ready').length,
          updated_at: event.payload.timestamp_ms,
        },
        needsRefetch: false,
      }
    case 'worker_tasks_changed':
      return {
        detail: { ...detail, active_task_ids: event.payload.active_task_ids, last_seen_at: event.payload.timestamp_ms },
        needsRefetch: false,
      }
    case 'model_download': {
      const { job_id, progress, finished, timestamp_ms } = event.payload
      if (finished) {
        return {
          detail: {
            ...detail,
            active_downloads: detail.active_downloads.filter((job) => job.id !== job_id),
            updated_at: timestamp_ms,
          },
          needsRefetch: true,
        }
      }
      if (!progress) return { detail, needsRefetch: false }
      const existing = detail.active_downloads.find((job) => job.id === job_id)
      if (!existing) return { detail, needsRefetch: true }
      const stage = progress.stage === 'unknown' ? existing.stage : progress.stage
      return {
        detail: {
          ...detail,
          active_downloads: detail.active_downloads.map((job) =>
            job.id === job_id
              ? {
                  ...job,
                  status: 'running',
                  stage,
                  downloaded_bytes: progress.downloaded_bytes,
                  total_bytes: progress.total_bytes,
                  selected_mirror: progress.selected_mirror ?? job.selected_mirror,
                  updated_at: timestamp_ms,
                }
              : job,
          ),
        },
        needsRefetch: false,
      }
    }
    case 'component_job': {
      const { job_id, finished } = event.payload
      if (finished) {
        return {
          detail: {
            ...detail,
            active_component_job_ids: detail.active_component_job_ids.filter((id) => id !== job_id),
          },
          needsRefetch: true,
        }
      }
      const nextJobs = detail.active_component_job_ids.includes(job_id)
        ? detail.active_component_job_ids
        : [...detail.active_component_job_ids, job_id]
      return { detail: { ...detail, active_component_job_ids: nextJobs }, needsRefetch: false }
    }
  }
}
