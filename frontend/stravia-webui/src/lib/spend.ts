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
  timezone: string
}

/** Start an unlimited draft or copy the current project/key settings without its counter. */
export function spendDraft(source?: SpendSettings): SpendDraft {
  const policy = source?.spend_reset_policy
  return {
    amount: source?.spend_limit ?? '',
    mode: policy?.type ?? (source?.spend_limit == null ? 'unlimited' : 'fixed'),
    day: policy?.type === 'monthly' ? policy.day : 1,
    days: policy?.type === 'interval_days' ? policy.days : 7,
    firstDate: policy?.type === 'interval_days' ? policy.first_reset_date : '',
    time: policy?.time ?? '00:00',
    timezone: policy?.timezone ?? Intl.DateTimeFormat().resolvedOptions().timeZone,
  }
}

/** Return a localized amount error, or an empty string for a valid limit. */
export function amountIssue(draft: SpendDraft): string {
  if (draft.mode === 'unlimited') return ''
  const value = draft.amount.trim()
  return /^(?:0|[1-9]\d*)(?:\.\d+)?$/.test(value) && /[1-9]/.test(value) ? '' : m.spend_limit_invalid()
}

/** Build a complete policy for preview or submission; Core validates the IANA zone and computes dates. */
export function resetPolicy(draft: SpendDraft): SpendResetPolicy | null {
  const { mode, day, days, firstDate, time } = draft
  const timezone = draft.timezone.trim()
  if (!timezone || !/^([01]\d|2[0-3]):[0-5]\d$/.test(time)) return null
  if (mode === 'monthly' && day && Number.isInteger(day) && day >= 1 && day <= 31)
    return { type: mode, day, time, timezone }
  if (
    mode === 'interval_days' &&
    days &&
    Number.isInteger(days) &&
    days >= 1 &&
    days <= 36500 &&
    /^\d{4}-\d{2}-\d{2}$/.test(firstDate)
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

/** Render the server's UTC instant in the policy zone, retaining UTC if browser tzdata is older. */
export function resetTime(instant: string, timezone = Intl.DateTimeFormat().resolvedOptions().timeZone): string {
  try {
    const formatter = new Intl.DateTimeFormat(getLocale(), {
      timeZone: timezone,
      year: 'numeric',
      month: '2-digit',
      day: '2-digit',
      hour: '2-digit',
      minute: '2-digit',
      hourCycle: 'h23',
    })
    return `${formatter.format(new Date(instant))} ${timezone}`
  } catch (error) {
    if (error instanceof RangeError) return instant
    throw error
  }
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
