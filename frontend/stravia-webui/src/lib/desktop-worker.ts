import { invoke } from '@tauri-apps/api/core'
import { listen, type UnlistenFn } from '@tauri-apps/api/event'
import { queryOptions } from '@tanstack/svelte-query'

import { isTauri } from '#lib/admin-client.js'
import type { ResourceBlocker, WorkerComponentItem, WorkerDetailView } from '#lib/types/worker.js'

export const DESKTOP_WORKER_STATE_CHANGED_EVENT = 'desktop-worker-state-changed'
export const DESKTOP_WORKER_STATE_QUERY_KEY = ['desktop-worker-state'] as const

export type DesktopWorkerProcessState =
  'stopped' | 'starting' | 'running' | 'draining' | 'upgrade_required' | 'crashed_backoff_stopped'

export interface DiskUsageBreakdown {
  worker_core: number
  engine_audio: number
  engine_llama?: number
  iris_bundle: number
  models: number
  worker_state: number
}

export interface DesktopWorkerOperationProgress {
  kind: string
  stage: string
  completed_bytes: number
  total_bytes: number | null
  message: string | null
}

export interface DesktopWorkerState {
  enabled: boolean
  process_state: DesktopWorkerProcessState
  worker_id: string | null
  installed_core_version: string | null
  runtime_root: string
  disk_usage_breakdown: DiskUsageBreakdown
  last_exit_error: string | null
  log_path: string
  consecutive_crash_count: number
  operation_progress: DesktopWorkerOperationProgress | null
}

export interface DesktopWorkerError {
  code: string
  message: string
  blockers?: ResourceBlocker[]
}

export type PickWorkerPathMode = 'directory' | 'file'

export interface PickWorkerPathFilter {
  name: string
  extensions: string[]
}

export interface PickWorkerPathOptions {
  mode?: PickWorkerPathMode
  title?: string
  default_path?: string
  filters?: PickWorkerPathFilter[]
}

export type CoreUpdateDrainMode = 'graceful' | 'force'

export interface DesktopWorkerCoreUpdateCheck {
  channel: string
  platform: string
  current_version: string | null
  latest_version: string
  update_available: boolean
  published_at?: string | null
  notes?: string | null
  protocol_major?: number | null
  artifact_size?: number | null
  artifact_sha256: string
}

export interface DesktopWorkerCoreInstallResult {
  state: DesktopWorkerState
  installed_version: string
  previous_version?: string | null
  rolled_back: boolean
  rollback_reason?: string | null
  old_version_cleaned: boolean
}

export type OfflinePackageKind = 'worker_core' | 'iris_bundle' | 'engine_audio' | 'engine_llama'

export interface OfflinePackageImportRequest {
  package_kind: OfflinePackageKind
  archive_path: string
  signature_path?: string | null
  version?: string | null
  variant?: string | null
  drain_mode?: CoreUpdateDrainMode
}

export interface ComponentProvenance {
  source: string
  trusted_by_stravia_minisign: boolean
  archive_sha256: string
  imported_at_ms: number
  upstream?: string | null
}

export interface OfflinePackageImportResult {
  package_kind: OfflinePackageKind
  version: string
  variant?: string | null
  install_dir: string
  provenance: ComponentProvenance
  core_install?: DesktopWorkerCoreInstallResult | null
}

export function isDesktopWorkerAvailable(): boolean {
  return isTauri || (typeof window !== 'undefined' && '__TAURI_INTERNALS__' in window)
}

async function invokeDesktopWorker<T>(command: string, args?: Record<string, unknown>): Promise<T> {
  if (!isDesktopWorkerAvailable()) {
    throw Object.assign(new Error('Desktop worker controls are only available in Stravia Desktop.'), {
      code: 'DESKTOP_ONLY',
    })
  }
  return invoke<T>(command, args)
}

export function getDesktopWorkerState(): Promise<DesktopWorkerState> {
  return invokeDesktopWorker<DesktopWorkerState>('get_desktop_worker_state')
}

export function enableDesktopWorker(): Promise<DesktopWorkerState> {
  return invokeDesktopWorker<DesktopWorkerState>('enable_desktop_worker')
}

export function disableDesktopWorker(): Promise<DesktopWorkerState> {
  return invokeDesktopWorker<DesktopWorkerState>('disable_desktop_worker')
}

export function restartDesktopWorker(): Promise<DesktopWorkerState> {
  return invokeDesktopWorker<DesktopWorkerState>('restart_desktop_worker')
}

export function checkDesktopWorkerCoreUpdate(): Promise<DesktopWorkerCoreUpdateCheck> {
  return invokeDesktopWorker<DesktopWorkerCoreUpdateCheck>('check_desktop_worker_core_update')
}

export function installDesktopWorkerCoreUpdate(
  drainMode: CoreUpdateDrainMode = 'graceful',
): Promise<DesktopWorkerCoreInstallResult> {
  return invokeDesktopWorker<DesktopWorkerCoreInstallResult>('install_desktop_worker_core_update', { drainMode })
}

export function importDesktopWorkerOfflinePackage(
  request: OfflinePackageImportRequest,
): Promise<OfflinePackageImportResult> {
  return invokeDesktopWorker<OfflinePackageImportResult>('import_desktop_worker_offline_package', { request })
}

export function pickDesktopWorkerPath(options?: PickWorkerPathOptions): Promise<string | null> {
  return invokeDesktopWorker<string | null>('pick_desktop_worker_path', options ? { options } : undefined)
}

export type WorkerStoragePurgeScope = OfflinePackageKind | 'models' | 'worker_state'

export const WORKER_STORAGE_PURGE_SCOPES: readonly WorkerStoragePurgeScope[] = [
  'worker_core',
  'engine_audio',
  'engine_llama',
  'iris_bundle',
  'models',
  'worker_state',
] as const

export function openDesktopWorkerLogs(): Promise<void> {
  return invokeDesktopWorker<void>('open_desktop_worker_logs')
}

export function migrateDesktopWorkerRuntimeRoot(targetPath: string): Promise<DesktopWorkerState> {
  return invokeDesktopWorker<DesktopWorkerState>('migrate_desktop_worker_runtime_root', { target_path: targetPath })
}

export function purgeDesktopWorkerStorage(
  scopes: readonly WorkerStoragePurgeScope[],
  forceWithReferences = false,
): Promise<DesktopWorkerState> {
  return invokeDesktopWorker<DesktopWorkerState>('purge_desktop_worker_storage', {
    scopes: [...scopes],
    force_with_references: forceWithReferences,
  })
}

export function desktopWorkerStateQueryOptions() {
  return queryOptions({
    queryKey: DESKTOP_WORKER_STATE_QUERY_KEY,
    queryFn: getDesktopWorkerState,
    enabled: isDesktopWorkerAvailable(),
  })
}

export function subscribeDesktopWorkerState(onState: (state: DesktopWorkerState) => void): () => void {
  if (!isDesktopWorkerAvailable()) {
    return () => {}
  }
  let active = true
  let unlisten: UnlistenFn | null = null

  void listen<DesktopWorkerState>(DESKTOP_WORKER_STATE_CHANGED_EVENT, (event) => {
    if (!active || !event.payload) return
    onState(event.payload)
  })
    .then((fn) => {
      if (!active) {
        fn()
      } else {
        unlisten = fn
      }
    })
    .catch(() => {
      // Ignore listener setup failures when running outside an active Tauri event bridge.
    })

  return () => {
    active = false
    if (unlisten) {
      unlisten()
      unlisten = null
    }
  }
}

export function asDesktopWorkerError(error: unknown): DesktopWorkerError | null {
  if (!error) return null
  if (typeof error === 'object') {
    const candidate = error as Partial<DesktopWorkerError>
    if (typeof candidate.code === 'string' && typeof candidate.message === 'string') {
      return {
        code: candidate.code,
        message: candidate.message,
        blockers: Array.isArray(candidate.blockers) ? candidate.blockers : undefined,
      }
    }
  }
  if (typeof error === 'string') {
    try {
      const parsed = JSON.parse(error) as unknown
      if (parsed && typeof parsed === 'object') {
        const candidate = parsed as Partial<DesktopWorkerError>
        if (typeof candidate.code === 'string' && typeof candidate.message === 'string') {
          return {
            code: candidate.code,
            message: candidate.message,
            blockers: Array.isArray(candidate.blockers) ? candidate.blockers : undefined,
          }
        }
      }
    } catch {
      // Fall through to plain message parsing.
    }
    const colonIdx = error.indexOf(':')
    if (colonIdx > 0 && /^[A-Z0-9_]+$/.test(error.slice(0, colonIdx).trim())) {
      return { code: error.slice(0, colonIdx).trim(), message: error.slice(colonIdx + 1).trim() || error }
    }
  }
  return null
}

export function isDesktopSidecarOperationActive(progress: DesktopWorkerOperationProgress | null | undefined): boolean {
  if (!progress) return false
  return progress.stage !== 'completed' && progress.stage !== 'done'
}

export function desktopWorkerProgressPercent(
  progress: DesktopWorkerOperationProgress | null | undefined,
): number | null {
  if (!progress || progress.total_bytes == null || progress.total_bytes <= 0) return null
  return Math.max(0, Math.min(100, Math.round((progress.completed_bytes / progress.total_bytes) * 100)))
}

/**
 * Detects whether the current Platform / Worker context has any real EE browser capability signal.
 * Strictly returns `false` in CE builds so zero commercial noise ever renders in CE.
 */
export function hasBrowserCapabilitySignal(params: {
  capabilities?: readonly string[]
  components?: readonly Pick<WorkerComponentItem, 'component_id'>[]
  extensionTabCount?: number
}): boolean {
  if (params.capabilities?.includes('worker_iris')) return true
  if (params.components?.some((component) => component.component_id === 'iris-bundle')) return true
  if ((params.extensionTabCount ?? 0) > 0) return true
  return false
}

export function isMacOsPlatform(os?: string | null): boolean {
  if (os && /^(macos|darwin)$/i.test(os.trim())) return true
  if (!os && typeof navigator !== 'undefined') {
    const platform = `${navigator.platform ?? ''} ${navigator.userAgent ?? ''}`
    return /mac|darwin/i.test(platform)
  }
  return false
}

export function isMacOsManagedSidecar(worker: {
  deployment_mode: WorkerDetailView['deployment_mode']
  os?: string | null
  hardware_snapshot?: { os?: string | null } | null
}): boolean {
  if (worker.deployment_mode !== 'managed_sidecar') return false
  return isMacOsPlatform(worker.hardware_snapshot?.os ?? worker.os)
}

export function detectLastExitKind(
  lastExitError: string | null | undefined,
): 'config_error' | 'revoked' | 'generic' | null {
  if (!lastExitError) return null
  const normalized = lastExitError.toLowerCase()
  if (normalized.includes('exit code 11') || normalized.includes('revoked') || normalized.includes('credential')) {
    return 'revoked'
  }
  if (normalized.includes('exit code 2') || normalized.includes('config') || normalized.includes('permission')) {
    return 'config_error'
  }
  return 'generic'
}

export function totalDiskUsageBytes(breakdown: DiskUsageBreakdown | null | undefined): number {
  if (!breakdown) return 0
  return (
    Math.max(0, breakdown.worker_core) +
    Math.max(0, breakdown.engine_audio) +
    Math.max(0, breakdown.engine_llama ?? 0) +
    Math.max(0, breakdown.iris_bundle) +
    Math.max(0, breakdown.models) +
    Math.max(0, breakdown.worker_state)
  )
}

export function isDesktopWorkerStoppedForPurge(state: DesktopWorkerState | null | undefined): boolean {
  return Boolean(state && !state.enabled && state.process_state === 'stopped')
}

/**
 * CE zero-commercial-noise gate for `iris_bundle` storage tier:
 * show ONLY when EE/browser capability signals exist OR local `iris_bundle` occupies > 0 bytes.
 */
export function shouldShowIrisStorageTier(params: {
  hasBrowserCapability: boolean
  breakdown: DiskUsageBreakdown | null | undefined
}): boolean {
  return params.hasBrowserCapability || (params.breakdown?.iris_bundle ?? 0) > 0
}

export function isDesktopWorkerReferenceConflict(error: unknown): DesktopWorkerError | null {
  const parsed = asDesktopWorkerError(error)
  if (!parsed || parsed.code !== 'RESOURCE_IN_USE' || !parsed.blockers || parsed.blockers.length === 0) {
    return null
  }
  return parsed
}

export { isTauri }
