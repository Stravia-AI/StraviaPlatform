import type { ToolDiagnosticsLinkProps } from '#lib/extensions/registry.js'
import { formatBytes } from '#lib/format.js'
import { payloadCount, payloadRecord, payloadString } from '#lib/observation-payload.js'
import * as m from '#lib/paraglide/messages.js'
import { getLocale, type Locale } from '#lib/paraglide/runtime.js'
import type { ExecutionBackendKind, PlatformToolDiagnostics } from '#lib/types/observation.js'

export interface ExecutionBackendSource {
  backend_kind?: string | null
  provider_id?: string | null
  provider_name?: string | null
  worker_id?: string | null
  worker_name?: string | null
  engine_id?: string | null
}

export interface ExecutionBackendDisplay {
  kind: ExecutionBackendKind
  /** Provider 行返回供应商名；Worker 行返回 `worker_name · engine_id`（回退 `worker_id`）。 */
  label: string
  workerLabel?: string
  engineId?: string
  isWorker: boolean
}

function nonEmpty(value: unknown): string | undefined {
  if (typeof value !== 'string') return undefined
  const trimmed = value.trim()
  return trimmed ? trimmed : undefined
}

export function resolveExecutionBackend(source: ExecutionBackendSource | null | undefined): ExecutionBackendDisplay {
  if (!source) {
    return { kind: 'provider', label: '—', isWorker: false }
  }
  const workerName = nonEmpty(source.worker_name)
  const workerId = nonEmpty(source.worker_id)
  const engineId = nonEmpty(source.engine_id)
  const isWorker = source.backend_kind === 'worker' || (source.backend_kind == null && Boolean(workerId || workerName))
  if (isWorker) {
    const workerLabel = workerName ?? workerId
    const label = workerLabel && engineId ? `${workerLabel} · ${engineId}` : (workerLabel ?? engineId ?? '—')
    return { kind: 'worker', label, workerLabel, engineId, isWorker: true }
  }
  const label = nonEmpty(source.provider_name) ?? nonEmpty(source.provider_id) ?? '—'
  return { kind: 'provider', label, isWorker: false }
}

/** 仅当已注册至少一个节点、URL 带 `?worker=` 或当前已选定节点筛选时显示 Worker 筛选器。 */
export function shouldShowWorkerFilter(
  registeredWorkersCount: number,
  currentWorkerFilter: string,
  urlWorkerParam?: string | null,
): boolean {
  return (
    registeredWorkersCount > 0 ||
    Boolean(nonEmpty(urlWorkerParam)) ||
    (Boolean(nonEmpty(currentWorkerFilter)) && currentWorkerFilter !== 'all')
  )
}

// 只从平台工具开始事件的结构化输入提取名称，不扫描正文，也不向扩展传递路径或选择器。
export function platformToolResource(payload: unknown): ToolDiagnosticsLinkProps | null {
  const { name, input } = payloadRecord(payload)
  if (name !== 'StraviaRead') return null
  const path = payloadString(payloadRecord(input).path)
  const root = 'stravia://skills'
  if (path === root) return { kind: 'skill', slug: null }
  if (!path?.startsWith(`${root}/`)) return null
  const slug = path.slice(root.length + 1).split('/', 1)[0]
  if (!/^[a-z0-9][a-z0-9-]{0,63}$/.test(slug) || slug.endsWith('-')) return null
  return { kind: 'skill', slug }
}

export function parsePlatformToolDiagnostics(payload: unknown): PlatformToolDiagnostics | null {
  const root = payloadRecord(payload)
  const raw = payloadRecord(root.diagnostics)
  if (Object.keys(raw).length === 0) return null
  const execution_location = nonEmpty(payloadString(raw.execution_location)) ?? null
  const worker_id = nonEmpty(payloadString(raw.worker_id)) ?? null
  const worker_name = nonEmpty(payloadString(raw.worker_name)) ?? null
  const web_provider_id = nonEmpty(payloadString(raw.web_provider_id)) ?? null
  const fetch_stage = nonEmpty(payloadString(raw.fetch_stage)) ?? null
  const fallback_reason = nonEmpty(payloadString(raw.fallback_reason)) ?? null
  const attempts = payloadCount(raw.attempts) ? raw.attempts : null
  const transferred_bytes = payloadCount(raw.transferred_bytes) ? raw.transferred_bytes : null
  if (
    !execution_location &&
    !worker_id &&
    !worker_name &&
    !fetch_stage &&
    !fallback_reason &&
    attempts == null &&
    transferred_bytes == null
  ) {
    return null
  }
  return {
    execution_location,
    worker_id,
    worker_name,
    web_provider_id,
    fetch_stage,
    fallback_reason,
    attempts,
    transferred_bytes,
  }
}

export type ToolDiagnosticsLocationTone = 'local' | 'worker' | 'fallback'

export interface FormattedPlatformToolDiagnostics {
  locationLabel: string | null
  locationTone: ToolDiagnosticsLocationTone
  stageLabel: string | null
  reasonLabel: string | null
  attemptsLabel: string | null
  bytesLabel: string | null
}

function formatFetchStage(stage: string, locale: Locale): string {
  switch (stage) {
    case 'stage1_builtin_http':
      return m.observation_tool_diag_stage1_http({}, { locale })
    case 'stage2_web_provider':
      return m.observation_tool_diag_stage2_web_provider({}, { locale })
    case 'audio_stt_bridge':
      return m.observation_tool_diag_audio_stt_bridge({}, { locale })
    default:
      return stage
  }
}

function formatFallbackReason(reason: string, locale: Locale): string {
  switch (reason) {
    case 'http_401_upgraded':
      return m.observation_tool_diag_reason_http_401({}, { locale })
    case 'http_403_upgraded':
      return m.observation_tool_diag_reason_http_403({}, { locale })
    case 'http_429_upgraded':
      return m.observation_tool_diag_reason_http_429({}, { locale })
    case 'http_503_upgraded':
      return m.observation_tool_diag_reason_http_503({}, { locale })
    case 'waf_challenge_upgraded':
      return m.observation_tool_diag_reason_waf({}, { locale })
    case 'spa_empty_upgraded':
      return m.observation_tool_diag_reason_spa_empty({}, { locale })
    case 'spa_short_upgraded':
      return m.observation_tool_diag_reason_spa_short({}, { locale })
    case 'http_connect_error_upgraded':
      return m.observation_tool_diag_reason_connect({}, { locale })
    case 'http_tls_error_upgraded':
      return m.observation_tool_diag_reason_tls({}, { locale })
    case 'http_timeout_upgraded':
      return m.observation_tool_diag_reason_timeout({}, { locale })
    case 'worker_unavailable_fallback_to_local':
      return m.observation_tool_diag_reason_worker_unavailable({}, { locale })
    case 'stt_cache_hit':
      return m.observation_tool_diag_reason_stt_cache_hit({}, { locale })
    default:
      return reason
  }
}

export function formatPlatformToolDiagnostics(
  diagnostics: PlatformToolDiagnostics | null | undefined,
  workerNames?: ReadonlyMap<string, string>,
  locale: Locale = getLocale(),
): FormattedPlatformToolDiagnostics | null {
  if (!diagnostics) return null

  const rawLocation = nonEmpty(diagnostics.execution_location)
  const rawWorkerId = nonEmpty(diagnostics.worker_id)
  const resolvedWorker =
    nonEmpty(diagnostics.worker_name) ??
    (rawWorkerId ? workerNames?.get(rawWorkerId)?.trim() || rawWorkerId : undefined)
  const rawStage = nonEmpty(diagnostics.fetch_stage)
  const rawReason = nonEmpty(diagnostics.fallback_reason)
  const attempts = typeof diagnostics.attempts === 'number' && diagnostics.attempts > 1 ? diagnostics.attempts : null
  const transferredBytes =
    typeof diagnostics.transferred_bytes === 'number' && diagnostics.transferred_bytes > 0
      ? diagnostics.transferred_bytes
      : null

  let locationLabel: string | null = null
  let locationTone: ToolDiagnosticsLocationTone = 'local'

  const fellBackToLocal =
    rawLocation === 'fallback_to_platform' ||
    ((rawLocation === 'platform_local' || rawLocation === 'local') &&
      rawReason === 'worker_unavailable_fallback_to_local')

  if (fellBackToLocal) {
    locationLabel = m.observation_tool_diag_fallback_platform({}, { locale })
    locationTone = 'fallback'
  } else if (rawLocation === 'worker_offloaded' || rawLocation === 'remote_worker' || rawLocation === 'worker') {
    locationLabel = resolvedWorker
      ? m.observation_tool_diag_worker_offload_named({ worker: resolvedWorker }, { locale })
      : m.observation_tool_diag_worker_offload({}, { locale })
    locationTone = 'worker'
  } else if (rawLocation === 'platform_local' || rawLocation === 'local') {
    locationLabel = m.observation_tool_diag_platform_local({}, { locale })
    locationTone = 'local'
  } else if (rawLocation) {
    locationLabel = rawLocation
    locationTone = 'local'
  }

  const stageLabel = rawStage ? formatFetchStage(rawStage, locale) : null
  const reasonLabel = rawReason ? formatFallbackReason(rawReason, locale) : null
  const attemptsLabel = attempts != null ? m.observation_tool_diag_attempts({ count: attempts }, { locale }) : null
  const bytesLabel = transferredBytes != null ? formatBytes(transferredBytes, locale) : null

  if (!locationLabel && !stageLabel && !reasonLabel && !attemptsLabel && !bytesLabel) {
    return null
  }

  return { locationLabel, locationTone, stageLabel, reasonLabel, attemptsLabel, bytesLabel }
}
