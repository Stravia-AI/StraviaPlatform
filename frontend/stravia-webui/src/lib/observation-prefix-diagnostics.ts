import { formatExactCount } from '#lib/format.js'
import { payloadCount, payloadRecord, payloadString } from '#lib/observation-payload.js'
import * as m from '#lib/paraglide/messages.js'
import type { ConfirmedUsage, PrefixDiagnosticsCheckpoint, RunDetail } from '#lib/types/observation.js'

// 管理读面逐尝试扣除了缓存读，缓存写仍在 input_tokens 中。覆盖不完整时两列可能来自不同尝试。
export function diagnosticCacheRatio(
  usage: Pick<ConfirmedUsage, 'input_tokens' | 'cache_read_tokens' | 'cache_write_tokens' | 'coverage'>,
): number | null {
  const { input_tokens: input, cache_read_tokens: read, coverage } = usage
  if (coverage?.missing_input_tokens || coverage?.missing_cache_read_tokens) return null
  if (
    input == null ||
    read == null ||
    input < 0 ||
    read < 0 ||
    !Number.isSafeInteger(input) ||
    !Number.isSafeInteger(read)
  )
    return null
  const total = input + read
  return total > 0 && Number.isSafeInteger(total) ? read / total : null
}

export function simplePrefixSummary(diag: PrefixDiagnosticsCheckpoint) {
  const changes: string[] = []
  if (diag.provider_switched) changes.push(m.observation_diag_switched())
  if (diag.divergence_item_index != null)
    changes.push(m.observation_diag_fork({ index: formatExactCount(diag.divergence_item_index) }))
  for (const item of formatPrefixDiagnostics(diag).layer2) {
    if (item.warning && item.key.endsWith('_count')) changes.push(`${item.label} ${item.value}`)
  }
  const total = formatExactCount(diag.total_items)
  const trimmed = diag.continuation_trimmed_items
  const context = [
    trimmed > 0 || diag.affinity_source === 'continuation' ? m.observation_diag_resume_channel() : null,
    diag.affinity_source && diag.affinity_source !== 'continuation'
      ? prefixAffinitySourceLabel(diag.affinity_source, true)
      : null,
    trimmed > 0
      ? m.observation_diag_items({ total, trimmed: formatExactCount(trimmed) })
      : m.observation_diag_total({ total }),
  ]
    .filter(Boolean)
    .join(' · ')
  return { context, changes }
}

export interface PrefixDiagnosticsMetricItem {
  key: string
  label: string
  value: string
  technical?: boolean
  muted?: boolean
  warning?: boolean
}

export interface FormattedPrefixDiagnostics {
  controlsHashPrefix: string
  affinitySourceLabel: string | null
  providerSwitched: boolean
  layer1: PrefixDiagnosticsMetricItem[]
  layer2: PrefixDiagnosticsMetricItem[]
}

function optionalNonNegativeInt(value: unknown): number | null | undefined {
  if (value === undefined) return undefined
  if (value === null) return null
  return payloadCount(value) ? value : undefined
}

function isValidOptionalCount(value: unknown): boolean {
  return value === undefined || value === null || payloadCount(value)
}

function isValidOptionalText(value: unknown): boolean {
  return value === undefined || value === null || (typeof value === 'string' && value.trim().length > 0)
}

/**
 * 严格解析 `DecisionCheckpoint::PrefixDiagnostics` 载荷。
 *
 * 兼容直接作为检查点对象传入、事件 payload 顶层承载或 `{ payload: { checkpoint: 'prefix_diagnostics', ... } }`
 * 嵌套形态；对可选字段严格保留 `null`/`undefined`，绝不伪造 `0`。
 */
export function parsePrefixDiagnostics(value: unknown): PrefixDiagnosticsCheckpoint | null {
  const outer = payloadRecord(value)
  const candidate = outer.checkpoint === 'prefix_diagnostics' ? outer : payloadRecord(outer.payload)
  if (candidate.checkpoint !== 'prefix_diagnostics') return null

  const controlsHashPrefix = payloadString(candidate.controls_hash_prefix)?.trim()
  if (!controlsHashPrefix) return null
  if (
    !payloadCount(candidate.total_items) ||
    !payloadCount(candidate.total_units) ||
    !payloadCount(candidate.trajectory_epoch) ||
    typeof candidate.provider_switched !== 'boolean' ||
    !payloadCount(candidate.protected_reasoning_stripped_count) ||
    !payloadCount(candidate.configuration_updates_removed_count) ||
    typeof candidate.inline_boundary_preserved !== 'boolean' ||
    !payloadCount(candidate.continuation_trimmed_items)
  ) {
    return null
  }
  if (
    !isValidOptionalCount(candidate.matched_prefix_units) ||
    !isValidOptionalCount(candidate.divergence_item_index) ||
    !isValidOptionalText(candidate.affinity_source) ||
    !isValidOptionalCount(candidate.mid_conv_system_downgraded_count)
  ) {
    return null
  }

  return {
    checkpoint: 'prefix_diagnostics',
    controls_hash_prefix: controlsHashPrefix,
    total_items: candidate.total_items,
    total_units: candidate.total_units,
    matched_prefix_units: optionalNonNegativeInt(candidate.matched_prefix_units) ?? null,
    divergence_item_index: optionalNonNegativeInt(candidate.divergence_item_index) ?? null,
    affinity_source: payloadString(candidate.affinity_source)?.trim() ?? null,
    trajectory_epoch: candidate.trajectory_epoch,
    provider_switched: candidate.provider_switched,
    protected_reasoning_stripped_count: candidate.protected_reasoning_stripped_count,
    configuration_updates_removed_count: candidate.configuration_updates_removed_count,
    mid_conv_system_downgraded_count: optionalNonNegativeInt(candidate.mid_conv_system_downgraded_count) ?? null,
    inline_boundary_preserved: candidate.inline_boundary_preserved,
    continuation_trimmed_items: candidate.continuation_trimmed_items,
  }
}

/**
 * 从 Run 详情中提取按时间序排列的 `PrefixDiagnostics` 检查点。
 *
 * 优先消费详情接口从 `FlightRecorder` 真实投影的 `run.prefix_diagnostics`，
 * 未携带时兼容回退扫描 `run.events` 中的 `checkpoint` 事件。
 */
export function extractRunPrefixDiagnostics(
  run: Pick<RunDetail, 'events'> & { prefix_diagnostics?: readonly unknown[] },
): PrefixDiagnosticsCheckpoint[] {
  const projected = run.prefix_diagnostics ? extractPrefixDiagnosticsList(run.prefix_diagnostics) : []
  if (projected.length > 0) return projected

  const result: PrefixDiagnosticsCheckpoint[] = []
  for (const event of run.events) {
    if (event.kind !== 'checkpoint') continue
    const parsed = parsePrefixDiagnostics(event.payload)
    if (parsed) result.push(parsed)
  }
  return result
}

/** 从检查点数组（如平台错误详情）中提取全部合法 `PrefixDiagnostics`。 */
export function extractPrefixDiagnosticsList(checkpoints: readonly unknown[]): PrefixDiagnosticsCheckpoint[] {
  const result: PrefixDiagnosticsCheckpoint[] = []
  for (const item of checkpoints) {
    const parsed = parsePrefixDiagnostics(item)
    if (parsed) result.push(parsed)
  }
  return result
}

/** 路由亲和命中来源的本地化展示文案；无来源时返回中性 `—`。 */
export function prefixAffinitySourceLabel(source: string | null | undefined, simple = false): string {
  switch (source) {
    case 'conversation':
      return simple
        ? m.observation_diag_conversation_channel()
        : m.observation_prefix_diagnostics_affinity_conversation()
    case 'prefix_cache':
      return simple ? m.observation_diag_prefix_channel() : m.observation_prefix_diagnostics_affinity_prefix_cache()
    case 'continuation':
      return simple ? m.observation_diag_resume_channel() : m.observation_prefix_diagnostics_affinity_continuation()
    case 'last_selected':
      return simple ? m.observation_diag_last_channel() : m.observation_prefix_diagnostics_affinity_last_selected()
    default:
      return source?.trim() || (simple ? m.observation_diag_no_channel() : '—')
  }
}

/** 格式化 Layer 1 前缀匹配单元摘要；无基线时不伪造 `0`。 */
export function formatPrefixMatchUnits(matched: number | null | undefined, totalUnits: number): string {
  if (matched == null) return m.observation_prefix_diagnostics_no_baseline({ total: formatExactCount(totalUnits) })
  return `${formatExactCount(matched)} / ${formatExactCount(totalUnits)}`
}

/** 格式化分叉项位置；区分「有分叉」「有基线且无分叉」与「无基线」。 */
export function formatPrefixDivergence(
  divergenceItemIndex: number | null | undefined,
  matchedPrefixUnits: number | null | undefined,
): string {
  if (divergenceItemIndex != null) {
    return m.observation_prefix_diagnostics_divergence_index({ index: formatExactCount(divergenceItemIndex) })
  }
  if (matchedPrefixUnits != null) {
    return m.observation_prefix_diagnostics_no_divergence()
  }
  return '—'
}

/** 将 `PrefixDiagnosticsCheckpoint` 投影为 Layer 1（IR）与 Layer 2（Egress/轨迹）两组展示项。 */
export function formatPrefixDiagnostics(diag: PrefixDiagnosticsCheckpoint): FormattedPrefixDiagnostics {
  const hasBaseline = diag.matched_prefix_units != null
  const affinityLabel = diag.affinity_source ? prefixAffinitySourceLabel(diag.affinity_source) : null
  const downgradedMeasured = diag.mid_conv_system_downgraded_count != null

  const layer1: PrefixDiagnosticsMetricItem[] = [
    {
      key: 'controls_hash_prefix',
      label: m.observation_prefix_diagnostics_controls_hash(),
      value: diag.controls_hash_prefix,
      technical: true,
    },
    {
      key: 'prefix_match',
      label: m.observation_prefix_diagnostics_prefix_match(),
      value: formatPrefixMatchUnits(diag.matched_prefix_units, diag.total_units),
      technical: hasBaseline,
      muted: !hasBaseline,
    },
    {
      key: 'total_items',
      label: m.observation_prefix_diagnostics_total_items(),
      value: formatExactCount(diag.total_items),
      technical: true,
    },
    {
      key: 'divergence_item_index',
      label: m.observation_prefix_diagnostics_divergence_item(),
      value: formatPrefixDivergence(diag.divergence_item_index, diag.matched_prefix_units),
      technical: diag.divergence_item_index != null,
      muted: !hasBaseline && diag.divergence_item_index == null,
      warning: diag.divergence_item_index != null,
    },
    {
      key: 'affinity_source',
      label: m.observation_prefix_diagnostics_affinity_source(),
      value: affinityLabel ?? '—',
      muted: affinityLabel == null,
    },
  ]

  const layer2: PrefixDiagnosticsMetricItem[] = [
    {
      key: 'trajectory_epoch',
      label: m.observation_prefix_diagnostics_trajectory_epoch(),
      value: `#${formatExactCount(diag.trajectory_epoch)}`,
      technical: true,
      warning: diag.trajectory_epoch > 0,
    },
    {
      key: 'provider_switched',
      label: m.observation_prefix_diagnostics_provider_switched(),
      value: diag.provider_switched ? m.observation_prefix_diagnostics_yes() : m.observation_prefix_diagnostics_no(),
      warning: diag.provider_switched,
    },
    {
      key: 'protected_reasoning_stripped_count',
      label: m.observation_prefix_diagnostics_protected_reasoning_stripped(),
      value: formatExactCount(diag.protected_reasoning_stripped_count),
      technical: true,
      warning: diag.protected_reasoning_stripped_count > 0,
    },
    {
      key: 'configuration_updates_removed_count',
      label: m.observation_prefix_diagnostics_config_updates_removed(),
      value: formatExactCount(diag.configuration_updates_removed_count),
      technical: true,
      warning: diag.configuration_updates_removed_count > 0,
    },
    {
      key: 'mid_conv_system_downgraded_count',
      label: m.observation_prefix_diagnostics_mid_conv_system_downgraded(),
      value: downgradedMeasured
        ? formatExactCount(diag.mid_conv_system_downgraded_count)
        : m.observation_prefix_diagnostics_not_measured(),
      technical: downgradedMeasured,
      muted: !downgradedMeasured,
      warning: (diag.mid_conv_system_downgraded_count ?? 0) > 0,
    },
    {
      key: 'inline_boundary_preserved',
      label: m.observation_prefix_diagnostics_inline_boundary_preserved(),
      value: diag.inline_boundary_preserved
        ? m.observation_prefix_diagnostics_yes()
        : m.observation_prefix_diagnostics_no(),
    },
    {
      key: 'continuation_trimmed_items',
      label: m.observation_prefix_diagnostics_continuation_trimmed(),
      value: formatExactCount(diag.continuation_trimmed_items),
      technical: true,
    },
  ]

  return {
    controlsHashPrefix: diag.controls_hash_prefix,
    affinitySourceLabel: affinityLabel,
    providerSwitched: diag.provider_switched,
    layer1,
    layer2,
  }
}
