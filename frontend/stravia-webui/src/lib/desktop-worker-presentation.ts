import * as m from '#lib/paraglide/messages.js'
import { getLocale, type Locale } from '#lib/paraglide/runtime.js'
import { backendErrorDetail, localizeBackendErrorMessage } from '#lib/backend-error.js'
import { asDesktopWorkerError, type DesktopWorkerProcessState, type DesktopWorkerState } from '#lib/desktop-worker.js'
import type { OnlineWorkerRef, WorkerDeploymentMode, WorkerSummaryView } from '#lib/types/worker.js'
import { resolveWorkerStatus, type WorkerStatusTone } from '#lib/workers.js'

export interface QuotaOnlineWorkerRef extends OnlineWorkerRef {
  deployment_mode?: WorkerDeploymentMode
}

export interface DesktopWorkerStatusPresentation {
  key: string
  tone: WorkerStatusTone
  label: string
}

export interface DesktopWorkerErrorPresentation {
  code: string | null
  message: string
  rawDetail: string | null
}

export function resolveDesktopProcessStatus(
  processState: DesktopWorkerProcessState,
  locale: Locale = getLocale(),
): DesktopWorkerStatusPresentation {
  const options = { locale }
  switch (processState) {
    case 'running':
      return { key: 'running', tone: 'healthy', label: m.workers_desktop_process_running({}, options) }
    case 'starting':
      return { key: 'starting', tone: 'warning', label: m.workers_desktop_process_starting({}, options) }
    case 'draining':
      return { key: 'draining', tone: 'warning', label: m.workers_desktop_process_draining({}, options) }
    case 'upgrade_required':
      return { key: 'upgrade_required', tone: 'error', label: m.workers_desktop_process_upgrade_required({}, options) }
    case 'crashed_backoff_stopped':
      return {
        key: 'crashed_backoff_stopped',
        tone: 'error',
        label: m.workers_desktop_process_crashed_backoff({}, options),
      }
    case 'stopped':
      return { key: 'stopped', tone: 'neutral', label: m.workers_desktop_process_stopped({}, options) }
  }
}

export function matchesDesktopManagedSidecar(
  worker: Pick<WorkerSummaryView, 'id' | 'deployment_mode'>,
  desktopState: DesktopWorkerState | null | undefined,
): desktopState is DesktopWorkerState {
  if (worker.deployment_mode !== 'managed_sidecar' || !desktopState) return false
  return !desktopState.worker_id || desktopState.worker_id === worker.id
}

export function resolveWorkerStatusWithHost(
  worker: Pick<WorkerSummaryView, 'id' | 'deployment_mode' | 'admin_state' | 'connection_state'>,
  desktopState: DesktopWorkerState | null | undefined,
  locale: Locale = getLocale(),
): DesktopWorkerStatusPresentation {
  if (!matchesDesktopManagedSidecar(worker, desktopState)) {
    return resolveWorkerStatus(worker, locale)
  }

  const options = { locale }
  if (worker.admin_state === 'revoked') {
    return { key: 'revoked', tone: 'error', label: m.workers_status_revoked({}, options) }
  }

  switch (desktopState.process_state) {
    case 'upgrade_required':
      return { key: 'upgrade_required', tone: 'error', label: m.workers_desktop_process_upgrade_required({}, options) }
    case 'crashed_backoff_stopped':
      return {
        key: 'crashed_backoff_stopped',
        tone: 'error',
        label: m.workers_desktop_process_crashed_backoff({}, options),
      }
    case 'starting':
      return { key: 'starting', tone: 'warning', label: m.workers_desktop_process_starting({}, options) }
    case 'draining':
      return { key: 'draining', tone: 'warning', label: m.workers_status_draining({}, options) }
    case 'stopped':
      if (!desktopState.enabled || worker.admin_state === 'disabled') {
        return { key: 'disabled', tone: 'neutral', label: m.workers_status_disabled({}, options) }
      }
      return { key: 'stopped', tone: 'neutral', label: m.workers_desktop_process_stopped({}, options) }
    case 'running':
      if (worker.admin_state === 'draining') {
        return resolveWorkerStatus(worker, locale)
      }
      if (worker.connection_state === 'online') {
        return { key: 'online', tone: 'healthy', label: m.workers_status_online({}, options) }
      }
      if (worker.connection_state === 'reconnecting_grace') {
        return { key: 'reconnecting', tone: 'warning', label: m.workers_status_reconnecting({}, options) }
      }
      return { key: 'starting', tone: 'warning', label: m.workers_desktop_process_starting({}, options) }
  }
}

export function workerStatusSortOrderWithHost(
  worker: Pick<WorkerSummaryView, 'id' | 'deployment_mode' | 'admin_state' | 'connection_state'>,
  desktopState: DesktopWorkerState | null | undefined,
): number {
  switch (resolveWorkerStatusWithHost(worker, desktopState).key) {
    case 'online':
      return 0
    case 'starting':
      return 1
    case 'draining':
      return 2
    case 'reconnecting':
      return 3
    case 'upgrade_required':
      return 4
    case 'crashed_backoff_stopped':
      return 5
    case 'pending':
      return 6
    case 'draining_offline':
      return 7
    case 'offline':
      return 8
    case 'stopped':
      return 9
    case 'disabled':
      return 10
    case 'revoked':
      return 11
    default:
      return 12
  }
}

export function desktopOperationStageLabel(
  stage: string | null | undefined,
  locale: Locale = getLocale(),
  kind?: string | null,
): string {
  const options = { locale }
  const normalizedStage = (stage ?? '').trim().toLowerCase()
  const normalizedKind = (kind ?? '').trim().toLowerCase()

  if (normalizedKind === 'migration') {
    switch (normalizedStage) {
      case 'preparing':
        return m.workers_desktop_stage_migration_preparing({}, options)
      case 'copying':
        return m.workers_desktop_stage_migration_copying({}, options)
      case 'verifying':
        return m.workers_desktop_stage_migration_verifying({}, options)
      case 'renamed':
      case 'activating':
      case 'starting':
        return m.workers_desktop_stage_migration_switching({}, options)
      default:
        return m.workers_desktop_stage_migration_preparing({}, options)
    }
  }

  switch (normalizedStage) {
    case 'preparing':
      return m.workers_desktop_stage_preparing({}, options)
    case 'fetching_manifest':
      return m.workers_desktop_stage_fetching_manifest({}, options)
    case 'downloading':
      return m.workers_desktop_stage_downloading({}, options)
    case 'verifying':
      return m.workers_desktop_stage_verifying({}, options)
    case 'extracting':
      return m.workers_desktop_stage_extracting({}, options)
    case 'activating':
      return m.workers_desktop_stage_activating({}, options)
    case 'draining':
      return m.workers_desktop_stage_draining({}, options)
    case 'verifying_health':
      return m.workers_desktop_stage_verifying_health({}, options)
    case 'copying':
    case 'renamed':
      return m.workers_desktop_stage_copying({}, options)
    case 'starting':
      return m.workers_desktop_stage_starting({}, options)
    default:
      return m.workers_desktop_stage_working({}, options)
  }
}

export function formatDesktopWorkerError(error: unknown, locale: Locale = getLocale()): DesktopWorkerErrorPresentation {
  const options = { locale }
  const parsed = asDesktopWorkerError(error)
  if (!parsed) {
    return {
      code: null,
      message: localizeBackendErrorMessage(error, locale),
      rawDetail: backendErrorDetail(error) ?? null,
    }
  }

  let localized: string
  switch (parsed.code) {
    case 'SIGNATURE_VERIFICATION_FAILED':
      localized = m.workers_desktop_err_signature_failed({}, options)
      break
    case 'OFFLINE_SIGNATURE_REQUIRED':
      localized = m.workers_desktop_err_signature_required({}, options)
      break
    case 'SHA256_MISMATCH':
      localized = m.workers_desktop_err_sha256_mismatch({}, options)
      break
    case 'ARCHIVE_PATH_TRAVERSAL':
      localized = m.workers_desktop_err_path_traversal({}, options)
      break
    case 'INVALID_ARCHIVE':
      localized = m.workers_desktop_err_invalid_archive({}, options)
      break
    case 'WORKER_CORE_MISSING':
      localized = m.workers_desktop_err_core_missing({}, options)
      break
    case 'DOWNLOAD_FAILED':
      localized = m.workers_desktop_err_download_failed({}, options)
      break
    case 'UPDATE_CHECK_FAILED':
      localized = m.workers_desktop_err_update_check_failed({}, options)
      break
    case 'CORE_HEALTH_CHECK_FAILED':
      localized = m.workers_desktop_err_health_check_failed({}, options)
      break
    case 'LOGS_UNAVAILABLE':
      localized = m.workers_desktop_err_logs_unavailable({}, options)
      break
    case 'PATH_PICKER_FAILED':
      localized = m.workers_desktop_err_picker_failed({}, options)
      break
    case 'INVALID_MIGRATION_TARGET':
      localized = m.workers_desktop_err_invalid_migration_target({}, options)
      break
    case 'MIGRATION_IN_PROGRESS':
      localized = m.workers_desktop_err_migration_in_progress({}, options)
      break
    case 'INSUFFICIENT_DISK_SPACE':
      localized = m.workers_desktop_err_insufficient_disk_space({}, options)
      break
    case 'MIGRATION_FAILED':
      localized = m.workers_desktop_err_migration_failed({}, options)
      break
    case 'WORKER_MUST_BE_STOPPED':
      localized = m.workers_desktop_err_worker_must_be_stopped({}, options)
      break
    case 'INVALID_PURGE_SCOPE':
      localized = m.workers_desktop_err_invalid_purge_scope({}, options)
      break
    case 'RESOURCE_IN_USE':
      localized = m.workers_desktop_err_resource_in_use({}, options)
      break
    case 'PURGE_FAILED':
      localized = m.workers_desktop_err_purge_failed({}, options)
      break
    default:
      localized = localizeBackendErrorMessage(error, locale)
  }

  const detail = backendErrorDetail(error)
  const rawDetail = detail?.startsWith(`${parsed.code}: `) ? detail.slice(parsed.code.length + 2) : detail
  return { code: parsed.code, message: localized, rawDetail: rawDetail && rawDetail !== localized ? rawDetail : null }
}

export function localizeDesktopWorkerError(error: unknown, locale: Locale = getLocale()): string {
  return formatDesktopWorkerError(error, locale).message
}
