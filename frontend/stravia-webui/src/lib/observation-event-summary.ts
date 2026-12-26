import { computeTps, formatCompactCount, formatLatency, formatNumber, formatTps, type TpsInput } from '#lib/format.js'
import { separateInputTokens } from '#lib/stats-chart.js'
import { formatAmount } from '#lib/money.js'
import { failureOriginLabel, observationContextStatusLabel, observationStatusLabel } from '#lib/observation-labels.js'
import { payloadCount, payloadRecord, payloadString } from '#lib/observation-payload.js'
import {
  formatPrefixDivergence,
  formatPrefixMatchUnits,
  parsePrefixDiagnostics,
  prefixAffinitySourceLabel,
} from '#lib/observation-prefix-diagnostics.js'
import { resolveExecutionBackend } from '#lib/observation-worker.js'
import { formatAudioDuration, formatCharCount, formatImageCount } from '#lib/physical-metrics.js'
import * as m from '#lib/paraglide/messages.js'
import type { DiagnosticMode } from '#lib/observation-diagnostic-mode.js'
import type { RunMetrics } from '#lib/observation-timeline.js'
import type { ObservationEvent } from '#lib/types/observation.js'

type EventSummary = {
  title: string
  facts: Array<{ label: string; value: string; count?: number; hideLabel?: boolean }>
  note?: string
  tone: 'neutral' | 'success' | 'warning' | 'error'
}

// 思考与可见正文按 Canonical Item 各落一行；确认用量随尝试结束携带（首个尝试并入 model_turn_started，
// 最后一个并入 model_turn_finished，由 observation-timeline 拆回尝试行后再汇总）。
const TITLES: Record<string, () => string> = {
  run_admitted: m.observation_event_run_admitted,
  retained_tail_associated: m.observation_event_retained_tail_associated,
  native_compaction_associated: m.observation_event_native_compaction_associated,
  model_turn_started: m.observation_event_model_turn_started,
  model_turn_finished: m.observation_event_model_turn_finished,
  target_attempt_started: m.observation_event_target_attempt_started,
  target_attempt_finished: m.observation_event_target_attempt_finished,
  platform_tool_started: m.observation_event_platform_tool_started,
  platform_tool_finished: m.observation_event_platform_tool_finished,
  client_tool_handoff: m.observation_event_client_tool_handoff,
  client_tool_result: m.observation_event_client_tool_result,
  model_thinking: m.observation_event_model_thinking,
  compaction_operation: m.observation_event_compaction_operation,
  run_finished: m.observation_event_run_finished,
  run_state_changed: m.observation_event_run_state_changed,
  request_rejected: m.observation_event_request_rejected,
  request_failed: m.observation_request_failed,
  observation_gap: m.observation_event_observation_gap,
  client_visible_content: m.observation_event_client_visible_content,
  user_input_recorded: m.observation_event_user_input_recorded,
  credential_mappings_created: m.observation_event_credential_mappings_created,
  credential_mappings_reused: m.observation_event_credential_mappings_reused,
  checkpoint: m.observation_event_checkpoint,
  wire: m.observation_event_wire,
}

const record = payloadRecord
const count = payloadCount

function text(value: unknown): string | undefined {
  return typeof value === 'string' && value.trim() ? value : undefined
}

/** Attempt amounts arrive already converted to the display currency; the UI only formats them. */
function displayMoney(value: unknown): string | undefined {
  const amount = record(value)
  const decimal = text(amount?.amount)
  if (!decimal) return undefined
  const currency = record(amount?.currency)
  return formatAmount(decimal, text(currency?.symbol) ?? '$')
}

function observationGapNote(reason: string | undefined): string {
  if (reason === 'generation_parent_observation_unavailable') {
    return m.observation_gap_generation_parent_unavailable()
  }
  if (reason === 'unfinished_observation_activity') return m.observation_gap_unfinished_activity()
  if (reason?.startsWith('settlement_generation_commit:')) {
    return m.observation_gap_delivered_history_not_saved()
  }
  return m.observation_event_gap_note()
}

export function diagnosticProviderName(name: string | null): string | null {
  if (!name) return null
  const words = name.trim().split(/\s+/u)
  // 只处理开头完整重复的短名称，保留后缀、相似词及原始记录。
  for (let n = Math.min(4, Math.floor(words.length / 2)); n > 0; n--) {
    if (words.slice(0, n).every((word, i) => word === words[n + i])) return words.slice(n).join(' ')
  }
  return name.trim()
}

export function diagnosticStatusLabel(status: string, mode?: DiagnosticMode): string {
  if (mode === 'simple') {
    if (status === 'superseded') return m.observation_diag_superseded()
    if (status === 'waiting_client') return m.observation_diag_waiting()
  }
  switch (status) {
    case 'completed':
    case 'failed':
    case 'cancelled':
    case 'running':
    case 'interrupted':
    case 'disconnected':
    case 'superseded':
    case 'user_interrupted':
    case 'waiting_client':
      return observationStatusLabel(status)
    default:
      return status
  }
}

/** `target_attempt_finished` 的输出除以该尝试完整耗时，与首字耗时无关。 */
export function attemptTpsInput(payload: Record<string, unknown>): TpsInput {
  const usage = record(payload.usage)
  return {
    output_tokens: count(usage.output_tokens) ? usage.output_tokens : null,
    duration_ms: count(payload.duration_ms) ? payload.duration_ms : null,
  }
}

export function observationStatusTone(status: unknown): EventSummary['tone'] {
  switch (status) {
    case 'completed':
      return 'success'
    case 'failed':
      return 'error'
    case 'cancelled':
    case 'interrupted':
    case 'disconnected':
    case 'user_interrupted':
      return 'warning'
    default:
      return 'neutral'
  }
}

/** 为日志生成展示读数；计数另保留同口径的精确值，原始事件不变。 */
export function observationEventSummary(
  event: ObservationEvent,
  mode?: DiagnosticMode,
  run?: RunMetrics,
): EventSummary {
  const known = Object.hasOwn(TITLES, event.kind)
  const summary: EventSummary = {
    title: known ? TITLES[event.kind]() : m.observation_event_unknown(),
    facts: [],
    tone: 'neutral',
  }
  if (!known) {
    summary.note = m.observation_event_unknown_note()
    return summary
  }
  const payload = record(event.payload)
  const simple = mode === 'simple'
  const summarized = mode != null && run?.singleAttemptId != null && run.singleAttemptId === payload.attempt_id
  const add = (label: string, value: unknown, hideLabel = false) => {
    const content = text(value)
    if (content) summary.facts.push(hideLabel ? { label, value: content, hideLabel } : { label, value: content })
  }
  const duration = (key: string, label: string) => {
    if (count(payload[key])) add(label, formatLatency(payload[key]))
  }
  const httpStatus = (from: Record<string, unknown> = payload) => {
    if (count(from.status_code) && from.status_code >= 100 && from.status_code <= 599) {
      add(m.observation_http_status(), String(from.status_code))
    }
  }
  const result = () => {
    const status = text(payload.status)
    if (status) add(m.observation_event_result(), diagnosticStatusLabel(status, mode), simple)
    summary.tone = observationStatusTone(payload.status)
  }
  switch (event.kind) {
    case 'model_turn_started':
      add(m.observation_chat_model(), text(payload.model_display_name) ?? payload.route_id)
      break
    case 'target_attempt_started': {
      if (simple && summarized) {
        summary.title = m.observation_diag_request()
        add(m.observation_protocol(), payload.protocol)
        break
      }
      const backend = resolveExecutionBackend({
        backend_kind: payloadString(payload.backend_kind),
        provider_id: payloadString(payload.provider_id),
        provider_name: payloadString(payload.provider_name),
        worker_id: payloadString(payload.worker_id),
        worker_name: payloadString(payload.worker_name),
        engine_id: payloadString(payload.engine_id),
      })
      if (backend.isWorker) {
        if (backend.label !== '—') add(m.observation_execution_backend(), backend.label)
      } else {
        if (simple) summary.title = m.observation_diag_request()
        add(
          m.observation_event_model_service(),
          diagnosticProviderName(payloadString(payload.provider_name) ?? null),
          mode != null,
        )
      }
      add(m.observation_chat_model(), payload.upstream_model, simple)
      add(m.observation_protocol(), payload.protocol)
      break
    }
    case 'platform_tool_started':
    case 'client_tool_handoff':
      add(m.observation_event_tool(), payload.name)
      break
    case 'client_tool_result': {
      // 一批结果一行：任一项出错即整行按失败展示。
      const failed = Array.isArray(payload.results) && payload.results.some((item) => record(item).is_error === true)
      add(m.observation_event_result(), observationStatusLabel(failed ? 'failed' : 'completed'))
      summary.tone = failed ? 'error' : 'success'
      break
    }
    case 'model_turn_finished':
    case 'platform_tool_finished':
    case 'target_attempt_finished':
    case 'run_finished':
    case 'run_state_changed':
      result()
      if (event.kind === 'target_attempt_finished') {
        httpStatus()
        add(m.observation_error_code(), payload.error_code)
        if (simple) summary.title = m.observation_diag_response()
        if (!summarized || run.firstTokenMs !== payload.first_token_ms)
          duration('first_token_ms', mode ? m.logs_first_token_short() : m.observation_event_first_token())
        if (!summarized || run.durationMs !== payload.duration_ms) duration('duration_ms', m.observation_duration())
        // 确认用量随完成事件同载荷返回（含失败/中断的部分用量），管理面 input 已减缓存读。
        const usage = record(payload.usage)
        const usageFields: Array<[string, () => string]> = [
          ['input_tokens', m.observation_event_tokens_input],
          ['output_tokens', m.observation_event_tokens_output],
          ['cache_read_tokens', m.observation_event_tokens_cache_read],
          ['cache_write_tokens', m.observation_event_tokens_cache_write],
        ]
        for (const [key, label] of simple ? [] : usageFields) {
          const raw = usage[key]
          if (!count(raw)) continue
          const value =
            key === 'input_tokens' && count(usage.cache_write_tokens)
              ? separateInputTokens(raw, usage.cache_write_tokens)
              : raw
          summary.facts.push({ label: label(), value: formatCompactCount(value), count: value ?? undefined })
        }
        const imageCount = count(usage.image_count)
          ? usage.image_count
          : count(payload.image_count)
            ? payload.image_count
            : null
        const inputChars = count(usage.input_characters)
          ? usage.input_characters
          : count(payload.input_characters)
            ? payload.input_characters
            : null
        const audioDurationMs = count(usage.audio_duration_ms)
          ? usage.audio_duration_ms
          : count(payload.audio_duration_ms)
            ? payload.audio_duration_ms
            : null
        if (imageCount != null && imageCount > 0) add(m.stats_images(), formatImageCount(imageCount))
        if (inputChars != null && inputChars > 0) add(m.stats_input_characters(), formatCharCount(inputChars))
        if (audioDurationMs != null && audioDurationMs > 0) {
          add(m.stats_audio_duration(), formatAudioDuration(audioDurationMs))
        }
        const tps = computeTps(attemptTpsInput(payload))
        if ((!mode || tps != null) && (!summarized || tps !== run.tps)) add(m.logs_token_speed(), formatTps(tps))
        // Amounts are frozen at attempt end; subscription costs are equivalent usage cost, not actual cost.
        const costBasis = text(payload.cost_basis)
        if (costBasis) {
          add(
            costBasis === 'subscription' ? m.cost_usage_equivalent() : m.cost_attempt_cost(),
            displayMoney(payload.cost) ?? m.billing_unknown(),
          )
          const billingState = text(payload.billing_state)
          add(
            m.billing_billed_amount(),
            billingState === 'charged'
              ? (displayMoney(payload.billing) ?? m.billing_unknown())
              : billingState === 'unknown'
                ? m.billing_unknown()
                : m.billing_not_billed(),
          )
        }
      }
      if (event.kind === 'platform_tool_finished') {
        duration('duration_ms', m.observation_duration())
      }
      if (event.kind === 'run_finished') {
        add(m.observation_event_reason(), payload.terminal_reason)
        // 交付结果并入 run_finished：delivered/delivery_failed/cancelled 与附带原因。
        const delivery = record(payload.delivery)
        const deliveryStatus = text(delivery.status)
        if (deliveryStatus) {
          const deliveryLabel =
            deliveryStatus === 'delivered'
              ? m.observation_event_delivered()
              : deliveryStatus === 'delivery_failed'
                ? observationStatusLabel('failed')
                : deliveryStatus === 'cancelled'
                  ? observationStatusLabel('cancelled')
                  : deliveryStatus
          add(m.observation_delivery(), deliveryLabel)
          add(m.observation_event_delivery_reason(), delivery.reason)
          if (deliveryStatus === 'delivery_failed' && summary.tone === 'neutral') summary.tone = 'warning'
        }
      }
      break
    case 'retained_tail_associated':
      // 匹配结果只解释诊断关联，不能代表请求成功或执行历史发生变化。
      summary.note = m.observation_diagnostic_only()
      if (
        ['inferred', 'no_match', 'ambiguous', 'index_unavailable', 'resource_limit'].includes(
          text(payload.status) ?? '',
        )
      ) {
        add(m.observation_event_result(), observationContextStatusLabel(event.kind, payload))
      } else {
        add(m.observation_event_result(), payload.status)
      }
      break
    case 'compaction_operation':
      summary.note = m.observation_compaction_unknown_usage()
      if (
        ['started', 'registered', 'published', 'delivery_unconfirmed', 'failed'].includes(text(payload.phase) ?? '')
      ) {
        add(m.observation_event_result(), observationContextStatusLabel(event.kind, payload))
      } else {
        add(m.observation_event_result(), payload.phase)
      }
      summary.tone =
        payload.phase === 'failed' ? 'error' : payload.phase === 'delivery_unconfirmed' ? 'warning' : 'neutral'
      add(m.observation_error_code(), payload.error_code)
      duration('duration_ms', m.observation_duration())
      break
    case 'request_rejected':
      summary.tone = 'error'
      httpStatus()
      add(m.observation_error_code(), payload.code)
      add(m.observation_rejected_stage(), payload.stage)
      break
    case 'request_failed': {
      // 请求级终态失败：上游与平台诊断同源展示；来源或字段缺失不补造。
      const error = record(payload.error)
      summary.tone = 'error'
      add(m.failed_request_origin(), failureOriginLabel(error.source))
      httpStatus(error)
      add(m.observation_error_code(), error.code)
      add(m.observation_upstream_error_code(), error.upstream_code)
      add(m.failed_request_error(), error.message)
      break
    }
    case 'observation_gap':
      summary.tone = 'warning'
      summary.note = observationGapNote(text(payload.reason))
      add(m.observation_event_reason(), payload.reason)
      break
    case 'credential_mappings_created':
    case 'credential_mappings_reused': {
      // 超出单事件上限的映射只留计数，仍属于这次命中。
      const mappings =
        (Array.isArray(payload.discoveries) ? payload.discoveries.length : 0) +
        (count(payload.omitted_discoveries) ? payload.omitted_discoveries : 0)
      if (mappings > 0) {
        add(
          event.kind === 'credential_mappings_created'
            ? m.observation_event_credentials()
            : m.observation_event_credentials_reused(),
          formatNumber(mappings),
        )
      }
      break
    }
    case 'checkpoint': {
      const prefixDiagnostics = parsePrefixDiagnostics(payload)
      if (prefixDiagnostics) {
        summary.title = m.observation_prefix_diagnostics_title()
        if (prefixDiagnostics.affinity_source) {
          add(
            m.observation_prefix_diagnostics_affinity_source(),
            prefixAffinitySourceLabel(prefixDiagnostics.affinity_source),
          )
        }
        add(
          m.observation_prefix_diagnostics_prefix_match(),
          formatPrefixMatchUnits(prefixDiagnostics.matched_prefix_units, prefixDiagnostics.total_units),
        )
        if (prefixDiagnostics.divergence_item_index != null) {
          add(
            m.observation_prefix_diagnostics_divergence_item(),
            formatPrefixDivergence(prefixDiagnostics.divergence_item_index, prefixDiagnostics.matched_prefix_units),
          )
        }
        add(m.observation_prefix_diagnostics_trajectory_epoch(), `#${formatNumber(prefixDiagnostics.trajectory_epoch)}`)
        if (prefixDiagnostics.provider_switched) {
          add(
            m.observation_prefix_diagnostics_provider_switched(),
            m.observation_prefix_diagnostics_provider_switched_badge(),
          )
          summary.tone = 'warning'
        }
        if (prefixDiagnostics.protected_reasoning_stripped_count > 0) {
          add(
            m.observation_prefix_diagnostics_protected_reasoning_stripped(),
            formatNumber(prefixDiagnostics.protected_reasoning_stripped_count),
          )
        }
        if (
          prefixDiagnostics.mid_conv_system_downgraded_count != null &&
          prefixDiagnostics.mid_conv_system_downgraded_count > 0
        ) {
          add(
            m.observation_prefix_diagnostics_mid_conv_system_downgraded(),
            formatNumber(prefixDiagnostics.mid_conv_system_downgraded_count),
          )
        }
      } else {
        add(m.observation_event_stage(), payload.stage)
      }
      break
    }
    case 'wire':
      add(m.observation_protocol(), payload.protocol)
      httpStatus()
      break
    case 'model_thinking':
    case 'client_visible_content':
      // 每个 Canonical Item 一行；complete=false 仅出现在已处理的取消/失败时保留部分正文。
      if (payload.complete === false) {
        add(m.observation_event_result(), m.observation_event_incomplete())
        summary.tone = 'warning'
        summary.note = m.observation_event_content_incomplete()
      }
      break
  }
  return summary
}
