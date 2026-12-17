import { getLocalTimeZone, parseDateTime, resetLocalTimeZone } from '@internationalized/date'
import { isLocalDate, isLocalTime, localDateTime } from '#lib/local-date-time.js'
import * as m from '#lib/paraglide/messages.js'
import { getLocale } from '#lib/paraglide/runtime.js'
import type { Project, SpendResetPolicy } from '#lib/types.js'

type SpendSettings = Pick<Project, 'spend_limit' | 'spend_reset_policy'>

/** Serializable editor state; incomplete fields never become part of a saved policy. */
export interface SpendDraft {
  amount: string
  mode: 'unlimited' | 'fixed' | SpendResetPolicy['type']
  day: number | undefined
  days: number | undefined
  firstDate: string
  time: string
  readonly deviceZone: string
  original?: { saved: SpendResetPolicy; local: SpendResetPolicy | null }
}

// 跨区的月计划以服务端下次边界为准；间隔计划换算首次边界，保留周期起点。
function localPolicy(saved: SpendResetPolicy, timezone: string, next?: string | null): SpendResetPolicy | null {
  if (saved.timezone === timezone) return saved
  let sourceDay: Intl.DateTimeFormat
  try {
    sourceDay = new Intl.DateTimeFormat('en-US', { day: 'numeric', timeZone: saved.timezone })
  } catch (error) {
    // 旧 WebView 可能不认识服务端已支持的地区；不把原钟点冒充本地时间。
    if (error instanceof RangeError) return null
    throw error
  }
  if (sourceDay.resolvedOptions().timeZone === timezone) return { ...saved, timezone }
  if (saved.type === 'monthly') {
    if (!next) return null
    const date = new Date(next)
    // 换算没有跨日时保留原计划日，不能把短月的 28 日写回每月 31 日计划。
    const day = Number(sourceDay.format(date)) === date.getDate() ? saved.day : date.getDate()
    return { type: saved.type, day, time: localDateTime(date).slice(11), timezone }
  }
  const instant = parseDateTime(`${saved.first_reset_date}T${saved.time}`).toDate(saved.timezone)
  const [date, time] = localDateTime(instant).split('T')
  return { ...saved, time, timezone, first_reset_date: date }
}

/** 把打开时的计划投影到本地；不同地区的自然日周期不一定等价，未编辑时必须保留原计划。 */
export function spendDraft(source?: SpendSettings & Pick<Project, 'spend'>): SpendDraft {
  // 长驻页面可能跨设备时区切换；每次打开重读一次，预览和提交共用快照。
  resetLocalTimeZone()
  const deviceZone = getLocalTimeZone()
  const saved = source?.spend_reset_policy
  const policy = saved ? localPolicy(saved, deviceZone, source?.spend?.next_reset_at) : null
  return {
    amount: source?.spend_limit ?? '',
    mode: saved?.type ?? (source?.spend_limit == null ? 'unlimited' : 'fixed'),
    day: policy?.type === 'monthly' ? policy.day : 1,
    days: policy?.type === 'interval_days' ? policy.days : 7,
    firstDate: policy?.type === 'interval_days' ? policy.first_reset_date : '',
    time: policy?.time ?? '00:00',
    deviceZone,
    original: saved && saved !== policy ? { saved, local: policy } : undefined,
  }
}

/** Return a localized amount error, or an empty string for a valid limit. */
export function amountIssue(draft: SpendDraft): string {
  if (draft.mode === 'unlimited') return ''
  const value = draft.amount.trim()
  return /^(?:0|[1-9]\d*)(?:\.\d+)?$/.test(value) && /[1-9]/.test(value) ? '' : m.spend_limit_invalid()
}

/** 预览和提交使用同一份计划；只有修改周期时才按当前设备的自然日重新安排。 */
export function resetPolicy(draft: SpendDraft): SpendResetPolicy | null {
  const { original } = draft
  if (original && !original.local && draft.mode === original.saved.type) return original.saved
  const policy = draftPolicy(draft)
  return original?.local && samePolicy(policy, original.local) ? original.saved : policy
}

function draftPolicy(draft: SpendDraft): SpendResetPolicy | null {
  const { mode, day, days, firstDate, time, deviceZone: timezone } = draft
  if (!isLocalTime(time)) return null
  if (mode === 'monthly' && day && Number.isInteger(day) && day >= 1 && day <= 31)
    return { type: mode, day, time, timezone }
  if (
    mode === 'interval_days' &&
    days &&
    Number.isInteger(days) &&
    days >= 1 &&
    days <= 36500 &&
    isLocalDate(firstDate)
  )
    return { type: mode, days, first_reset_date: firstDate, time, timezone }
  return null
}

/** Return the first blocking draft error, including incomplete schedules. */
export function spendIssue(draft: SpendDraft): string {
  return (
    amountIssue(draft) ||
    ((draft.mode === 'monthly' || draft.mode === 'interval_days') && !resetPolicy(draft)
      ? m.spend_schedule_invalid()
      : '')
  )
}

/** Compare schedule semantics without depending on JSON field order. */
export function samePolicy(a: SpendResetPolicy | null, b: SpendResetPolicy | null): boolean {
  if (!a || !b) return a === b
  if (a.time !== b.time || a.timezone !== b.timezone) return false
  return a.type === 'monthly'
    ? b.type === 'monthly' && a.day === b.day
    : b.type === 'interval_days' && a.days === b.days && a.first_reset_date === b.first_reset_date
}

/** Serialize a validated draft for creation or emit only changes relative to the opened snapshot. */
export function spendChanges(draft: SpendDraft, initial?: SpendSettings): SpendSettings {
  const changes: SpendSettings = {}
  const limit = draft.amount.trim() || null
  const policy = resetPolicy(draft)
  if (!initial || limit !== (initial.spend_limit ?? null)) changes.spend_limit = limit
  if (!samePolicy(policy, initial?.spend_reset_policy ?? null)) changes.spend_reset_policy = policy
  return changes
}

/** 将服务端的 UTC 重置时刻显示为当前设备的本地日期和时间。 */
export function resetTime(instant: string): string {
  const date = new Date(instant)
  if (!Number.isFinite(date.getTime())) return '—'
  return date.toLocaleString(getLocale(), {
    year: 'numeric',
    month: '2-digit',
    day: '2-digit',
    hour: '2-digit',
    minute: '2-digit',
    hourCycle: 'h23',
  })
}

/** One timer per query. Keep long intervals inside browser limits and back off stale server projections. */
export function resetDelay(next: string | null | undefined, now = Date.now()): number | false {
  if (!next) return false
  const remaining = Date.parse(next) - now
  if (!Number.isFinite(remaining)) return false
  return remaining <= 0 ? 60_000 : Math.min(remaining + 250, 2_147_483_647)
}

/** Schedule a single refetch for the earliest project/key boundary, including in a background tab. */
export const spendRefresh = {
  refetchIntervalInBackground: true,
  refetchInterval({ state }: { state: { data?: Pick<Project, 'spend'> | Pick<Project, 'spend'>[] } }): number | false {
    const data = state.data
    if (!Array.isArray(data)) return resetDelay(data?.spend?.next_reset_at)
    const now = Date.now()
    let earliest: number | false = false
    for (const item of data) {
      const delay = resetDelay(item.spend?.next_reset_at, now)
      if (delay !== false && (earliest === false || delay < earliest)) earliest = delay
    }
    return earliest
  },
}
