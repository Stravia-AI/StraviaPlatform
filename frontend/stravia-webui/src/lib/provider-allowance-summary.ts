import type { Allowance, AllowanceCondition, ProviderAllowanceSnapshot } from '#lib/types.js'

export type ForecastBucket = 'exhausted' | 'will_exhaust' | 'no_risk' | 'unknown'

function auxiliaryZero(item: Allowance): boolean {
  return (
    !item.guarded &&
    item.key === 'credits_balance' &&
    item.condition == null &&
    (item.remaining?.value ?? Infinity) <= 0
  )
}

export function effectiveAllowanceCondition(allowance: Allowance): AllowanceCondition | undefined {
  if (allowance.blocked_by || auxiliaryZero(allowance)) return undefined
  if (
    allowance.upstream_allowed === false ||
    (allowance.kind === 'balance' && (allowance.remaining?.value ?? Infinity) <= 0)
  )
    return 'exhausted'
  return allowance.condition
}

export function forecastBucket(allowance: Allowance): ForecastBucket {
  if (allowance.blocked_by || auxiliaryZero(allowance) || allowanceSpecialState(allowance)) return 'unknown'
  if (effectiveAllowanceCondition(allowance) === 'exhausted') return 'exhausted'
  switch (allowance.forecast.status) {
    case 'will_exhaust':
      return 'will_exhaust'
    case 'no_risk':
      return 'no_risk'
    default:
      return 'unknown'
  }
}

/** 仅识别上游明确标记的禁用或无限额度。这两类读数保留展示和守护，但不参与消耗预警。 */
export function allowanceSpecialState(item: Allowance): 'disabled' | 'unlimited' | undefined {
  if (item.label?.endsWith(' (disabled)')) return 'disabled'
  if (item.kind === 'balance' && item.key === 'credits_unlimited') return 'unlimited'
}

/** 优先使用上游百分比，否则以同计量的剩余值和正上限推算；缺少依据时不返回比例。 */
export function remainingPercent(
  allowance: Pick<Allowance, 'used_percent' | 'remaining' | 'limit'>,
): number | undefined {
  if (allowance.used_percent != null && Number.isFinite(allowance.used_percent)) {
    return Math.max(0, 100 - allowance.used_percent)
  }
  if (
    allowance.remaining &&
    allowance.limit &&
    Number.isFinite(allowance.remaining.value) &&
    allowance.limit.value > 0
  ) {
    return Math.max(0, (allowance.remaining.value / allowance.limit.value) * 100)
  }
  return undefined
}

export function usableRemainingPercent(allowance: Allowance): number | undefined {
  if (allowance.blocked_by || effectiveAllowanceCondition(allowance) === 'exhausted') return undefined
  return remainingPercent(allowance)
}

export function projectedRemainingPercent(allowance: Allowance): number | undefined {
  if (allowance.blocked_by || forecastBucket(allowance) === 'exhausted') return undefined
  const value = allowance.forecast.projected_remaining_percent
  return value != null && Number.isFinite(value) ? value : undefined
}

export function worstAllowanceCondition(
  conditions: (AllowanceCondition | undefined)[],
): AllowanceCondition | undefined {
  let result: AllowanceCondition | undefined
  const rank = { normal: 1, tight: 2, exhausted: 3 } satisfies Record<AllowanceCondition, number>
  for (const condition of conditions) {
    if (condition && (!result || rank[condition] > rank[result])) result = condition
  }
  return result
}

export function exhaustedAllowances(allowances: readonly Allowance[]): Allowance[] {
  return allowances.filter((allowance) => effectiveAllowanceCondition(allowance) === 'exhausted')
}

function soonestResetAt(allowances: readonly Allowance[]): number | undefined {
  const resets = allowances
    .filter((item) => !item.blocked_by)
    .map((allowance) => allowance.reset_at)
    .filter((value): value is number => value != null)
  return resets.length ? Math.min(...resets) : undefined
}

export function hasTimelineReset(item: Allowance, items: readonly Allowance[], now: number): boolean {
  if (item.reset_at == null) return false
  if (!item.blocked_by) return true
  const parentResetAt = items.find((parent) => parent.key === item.blocked_by)?.reset_at
  return parentResetAt != null && parentResetAt > now && item.reset_at >= parentResetAt
}

export function nextRelevantResetAt(allowances: readonly Allowance[]): number | undefined {
  return (
    soonestResetAt(exhaustedAllowances(allowances)) ??
    soonestResetAt(allowances.filter((allowance) => forecastBucket(allowance) === 'will_exhaust')) ??
    soonestResetAt(allowances)
  )
}

export function summarizeForecast(allowances: readonly Allowance[]): {
  exhausted: number
  willExhaust: number
  noRisk: number
  unknown: number
  lowestProjected: number | undefined
} {
  let exhausted = 0
  let willExhaust = 0
  let noRisk = 0
  let unknown = 0
  const projected: number[] = []
  for (const allowance of allowances) {
    if (allowance.blocked_by || auxiliaryZero(allowance) || allowanceSpecialState(allowance)) continue
    switch (forecastBucket(allowance)) {
      case 'exhausted':
        exhausted += 1
        break
      case 'will_exhaust':
        willExhaust += 1
        break
      case 'no_risk':
        noRisk += 1
        break
      case 'unknown':
        unknown += 1
        break
    }
    const remaining = projectedRemainingPercent(allowance)
    if (remaining != null) projected.push(remaining)
  }
  return {
    exhausted,
    willExhaust,
    noRisk,
    unknown,
    lowestProjected: projected.length ? Math.min(...projected) : undefined,
  }
}

/** Sorted readings retain their upstream model identity. Only account readings can carry a routing guard. */
export interface AllowanceWindow {
  item: Allowance
  model?: string
  risk: number
}

/** One risk decision per connection. Stale readings are history, never current alerts or resets. */
export interface AllowanceSummary {
  windows: AllowanceWindow[]
  state: 'alert' | 'normal' | 'stale' | 'held' | 'failed' | 'unknown' | 'unchecked'
  earliestReset?: number
}

function windowRisk(item: Allowance): number {
  if (allowanceSpecialState(item)) return 0
  const bucket = forecastBucket(item)
  if (bucket === 'exhausted') return 3
  if (bucket === 'will_exhaust') return 2
  return effectiveAllowanceCondition(item) === 'tight' ? 1 : 0
}

/**
 * 按预警、可比较的比例、实际读数和重置时间排序。挂起期间可能只有目标上的挂起记录，
 * 或有无窗口的错误快照；两者都表示暂停检测，不等于额度查询失败。
 */
export function summarizeAllowance(
  snapshot?: Pick<ProviderAllowanceSnapshot, 'status' | 'allowances' | 'models' | 'error' | 'account_hold'>,
  accountHold = snapshot?.account_hold,
): AllowanceSummary {
  if (!snapshot) return { windows: [], state: accountHold ? 'held' : 'unchecked' }
  const windows: AllowanceWindow[] = snapshot.allowances.map((item) => ({ item, risk: windowRisk(item) }))
  for (const { model, allowances } of snapshot.models) {
    for (const item of allowances) windows.push({ item, model, risk: windowRisk(item) })
  }
  if (accountHold && !windows.length) return { windows, state: 'held' }
  windows.sort(
    (a, b) =>
      b.risk - a.risk ||
      Number(Boolean(allowanceSpecialState(a.item))) - Number(Boolean(allowanceSpecialState(b.item))) ||
      (remainingPercent(a.item) ?? Infinity) - (remainingPercent(b.item) ?? Infinity) ||
      Number(Boolean(b.item.remaining || b.item.used)) - Number(Boolean(a.item.remaining || a.item.used)) ||
      (a.item.reset_at ?? Infinity) - (b.item.reset_at ?? Infinity),
  )
  if (snapshot.status !== 'fresh' || snapshot.error) {
    return { windows, state: windows.length ? 'stale' : 'failed' }
  }
  let earliestReset: number | undefined
  let available = false
  let allNormal = true
  for (const { item } of windows) {
    const special = allowanceSpecialState(item)
    if (special === 'disabled' || item.blocked_by || auxiliaryZero(item)) continue
    available = true
    if (special === 'unlimited') continue
    if (effectiveAllowanceCondition(item) !== 'normal') allNormal = false
    if (item.reset_at != null && (earliestReset == null || item.reset_at < earliestReset)) earliestReset = item.reset_at
  }
  return { windows, state: windows[0]?.risk ? 'alert' : available && allNormal ? 'normal' : 'unknown', earliestReset }
}
