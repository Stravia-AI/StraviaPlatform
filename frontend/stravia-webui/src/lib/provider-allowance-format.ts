import { formatCompactCount, formatNumber, formatPercent, formatMinuteTime, formatMonthDay } from '#lib/format.js'
import * as m from '#lib/paraglide/messages.js'
import { getLocale, type Locale } from '#lib/paraglide/runtime.js'
import {
  allowanceSpecialState,
  remainingPercent,
  type AllowanceSummary,
  type AllowanceWindow,
} from '#lib/provider-allowance-summary.js'
import type {
  Allowance,
  AllowanceAmount,
  ProviderAllowanceErrorCategory,
  ProviderAllowanceSnapshot,
} from '#lib/types.js'

// Credits and currency always show two decimals; Intl's default rounding takes halves away from zero.
const twoDecimalOptions = { minimumFractionDigits: 2, maximumFractionDigits: 2 }
const twoDecimalAmountFormatters: Record<Locale, Intl.NumberFormat> = {
  'en-US': new Intl.NumberFormat('en-US', twoDecimalOptions),
  'zh-CN': new Intl.NumberFormat('zh-CN', twoDecimalOptions),
}

function amountNumber(amount: AllowanceAmount | undefined, locale: Locale): string {
  if (!amount || !Number.isFinite(amount.value)) return '–'
  if (
    (amount.unit === 'tokens' || amount.unit === 'requests') &&
    Number.isSafeInteger(amount.value) &&
    amount.value >= 0
  ) {
    return formatCompactCount(amount.value)
  }
  return amount.unit === 'credits' || amount.unit === 'currency'
    ? twoDecimalAmountFormatters[locale].format(amount.value)
    : formatNumber(amount.value, locale)
}

export function formatAllowanceAmount(
  amount: AllowanceAmount | undefined,
  locale: Locale,
  limit?: AllowanceAmount,
): string {
  const denomination = limit ?? amount
  if (!denomination || !Number.isFinite(denomination.value)) return '–'
  const unit = denomination.currency?.trim() || localizedAllowanceUnit(denomination.unit, locale)
  const value = limit
    ? `${amountNumber(amount, locale)} / ${amountNumber(limit, locale)}`
    : amountNumber(amount, locale)
  return unit ? `${value} ${unit}` : value
}

export function formatAllowancePercent(value: number | undefined, locale: Locale): string {
  if (value == null || !Number.isFinite(value)) return '–'
  // 防止未耗尽值（如 99.996% 已用 / 0.004% 剩余）在两位小数舍入后显示为 100% 或 0%，与状态徽章矛盾
  const display = value > 99.99 && value < 100 ? 99.99 : value > 0 && value < 0.01 ? 0.01 : value
  return formatPercent(display / 100, locale)
}

function localizedAllowanceUnit(unit: string, locale: Locale): string {
  const options = { locale }
  switch (unit.trim()) {
    case 'unknown':
      return ''
    case 'tokens':
      return m.allowances_unit_tokens({}, options)
    case 'requests':
      return m.allowances_unit_requests({}, options)
    case 'credits':
      return m.allowances_unit_credits({}, options)
    case 'units':
      return m.allowances_unit_units({}, options)
    case 'currency':
      return m.allowances_unit_currency({}, options)
    default:
      return unit.trim()
  }
}
/** Use the reported percentage first, then an available ratio. */
export function usedPercent(allowance: Allowance): number | undefined {
  if (allowance.used_percent != null && Number.isFinite(allowance.used_percent)) return allowance.used_percent
  const remaining = remainingPercent(allowance)
  return remaining == null ? undefined : 100 - remaining
}

/** 总览从短到长排列已明确标识的周期；账单周期不等同于自然月。 */
export const allowancePeriods = ['5h', 'daily', 'weekly', 'monthly', 'billing_cycle'] as const

function standardPeriod(key: string) {
  switch (key) {
    case '5h':
    case 'five_hour':
      return '5h'
    case '1d':
      return 'daily'
    case '7d':
      return 'weekly'
    case 'daily':
    case 'weekly':
    case 'monthly':
    case 'billing_cycle':
      return key
  }
}

// 列表、卡片与完整名称共用上游标签映射；不拆译文，也不从 bucket ID 猜测共享关系。
const claudeGpt = { pool: 'Claude / GPT', models: m.allowances_label_claude_gpt_models }
const gemini = { pool: 'Gemini', models: m.allowances_label_gemini_models }
function sharedPeriod(label: string) {
  switch (label) {
    case 'Claude and GPT models / Five Hour Limit Remaining (5h)':
      return { ...claudeGpt, period: '5h' } as const
    case 'Claude and GPT models / Weekly Limit Remaining (weekly)':
      return { ...claudeGpt, period: 'weekly' } as const
    case 'Gemini Models / Five Hour Limit Remaining (5h)':
      return { ...gemini, period: '5h' } as const
    case 'Gemini Models / Weekly Limit Remaining (weekly)':
      return { ...gemini, period: 'weekly' } as const
  }
}

/** 识别已知周期和共享池；自定义、禁用项保留完整名称，不从时长推测归属。 */
export function allowancePeriod(
  item: Allowance,
): { period: (typeof allowancePeriods)[number]; pool?: string } | undefined {
  if (item.kind !== 'quota_window' || allowanceSpecialState(item)) return
  const period = standardPeriod(item.key) ?? standardPeriod(item.label)
  return period ? { period } : sharedPeriod(item.label)
}

/** 同为 balance 的预付余额与消费上限有不同语义。只有明确的无限标记才代表无限制。 */
export function allowanceDisplayKind(item: Allowance) {
  if (item.kind === 'balance') {
    if (allowanceSpecialState(item) === 'unlimited') return 'unlimited'
    return item.limit || item.used || item.used_percent != null ? 'measured' : 'balance'
  }
  const unit = (item.limit ?? item.remaining ?? item.used)?.unit
  // 共享池可能同时报告可信比例与无计量含义的 0；不得用后者覆盖比例或拆散共享池。
  if (unit === 'unknown') return 'window'
  if (item.kind === 'request_allowance' || (unit && unit !== 'tokens' && unit !== 'units')) return 'measured'
  return 'window'
}

/** 按选中的方向格式化单条读数及其进度。余额不反转，缺少分母不绘制进度，缺失读数不补零。 */
export function allowanceReading(item: Allowance, mode: 'remaining' | 'used', locale: Locale) {
  const kind = allowanceDisplayKind(item)
  if (kind === 'unlimited') return { value: m.allowances_unlimited({}, { locale }) }
  if (kind === 'balance') {
    return {
      value: item.remaining ? formatAllowanceAmount(item.remaining, locale) : m.allowances_no_data({}, { locale }),
    }
  }
  const amount = item[mode]
  const percent = mode === 'used' ? usedPercent(item) : remainingPercent(item)
  let value: string
  if (amount && (kind === 'measured' || percent == null)) {
    value = formatAllowanceAmount(amount, locale, item.limit)
  } else if (percent != null) {
    value = formatAllowancePercent(percent, locale)
  } else if (item.limit) {
    value = formatAllowanceAmount(undefined, locale, item.limit)
  } else if (mode === 'remaining' && item.used) {
    value = `${m.allowances_used({}, { locale })} ${formatAllowanceAmount(item.used, locale)}`
  } else {
    value = m.allowances_no_data({}, { locale })
  }
  return { value, percent: allowanceSpecialState(item) ? undefined : percent }
}

function knownAllowanceLabel(key: string): string | undefined {
  switch (standardPeriod(key)) {
    case '5h':
      return m.allowances_label_five_hour()
    case 'weekly':
      return m.allowances_label_weekly()
    case 'daily':
      return m.allowances_label_daily()
    case 'monthly':
      return m.allowances_label_monthly()
    case 'billing_cycle':
      return m.allowances_label_billing_cycle()
  }
  switch (key) {
    case 'credits_unlimited':
      return m.allowances_label_credits()
    case 'premium_interactions':
      return m.allowances_label_premium_interactions()
    case 'mcp_tools':
      return m.allowances_label_mcp_tools()
    case 'extra_usage':
      return m.allowances_label_extra_usage()
    case 'trial':
      return m.allowances_label_trial()
    case 'bonus':
      return m.allowances_label_bonus()
    case 'tokens':
      return m.allowances_label_tokens()
  }
}

/** 列表把已知共享池与周期分行显示；自定义窗口保留原名，不推断周期。 */
export function compactAllowanceParts(item: Allowance) {
  const shared = sharedPeriod(item.label)
  if (!shared) return { label: allowanceLabel(item) }
  return {
    label: shared.pool,
    period: shared.period === '5h' ? m.allowances_period_five_hour() : m.allowances_period_weekly(),
  }
}

/** 时间轴在一行内显示同一份简称。 */
export function compactAllowanceLabel(item: Allowance): string {
  const { label, period } = compactAllowanceParts(item)
  return period ? `${label} · ${period}` : label
}

/** Translate known window labels, preserving custom upstream text. */
export function allowanceLabel(allowance: Allowance): string {
  const { key } = allowance
  const disabled = allowanceSpecialState(allowance) === 'disabled'
  const label = disabled ? allowance.label.slice(0, -' (disabled)'.length) : allowance.label
  const shared = sharedPeriod(label)
  let localized: string
  if (
    allowance.kind === 'balance' &&
    (key === 'credits' || key.startsWith('credits_balance') || key.startsWith('balance_'))
  ) {
    localized =
      allowanceDisplayKind(allowance) === 'measured'
        ? m.allowances_label_spending_limit()
        : m.allowances_label_balance()
  } else if (shared) {
    localized = m.allowances_label_model_window({
      models: shared.models(),
      period: shared.period === '5h' ? m.allowances_label_five_hour() : m.allowances_label_weekly(),
    })
  } else {
    localized = knownAllowanceLabel(key) ?? knownAllowanceLabel(label) ?? label
    // 同一周期可能有多种计量，共用守护键。详情、时间轴也必须能区分它们。
    const amount = allowance.limit ?? allowance.remaining ?? allowance.used
    if (amount && standardPeriod(key) && allowanceDisplayKind(allowance) === 'measured') {
      localized += ` · ${amount.currency || localizedAllowanceUnit(amount.unit, getLocale())}`
    }
  }
  return disabled ? m.allowances_label_disabled({ label: localized }) : localized
}

/** Safe explanation of the reported upstream error category. */
export function allowanceErrorMessage(category: ProviderAllowanceErrorCategory): string {
  switch (category) {
    case 'visibility_disabled':
      return m.allowances_error_visibility_disabled()
    case 'no_data':
      return m.allowances_error_no_data()
    case 'permission_denied':
      return m.allowances_error_permission_denied()
    case 'authentication':
      return m.allowances_error_authentication()
    case 'verification_required':
      return m.allowances_error_verification_required()
    case 'rate_limited':
      return m.allowances_error_rate_limited()
    case 'timeout':
      return m.allowances_error_timeout()
    case 'upstream_unavailable':
      return m.allowances_error_upstream_unavailable()
    case 'invalid_response':
      return m.allowances_error_invalid_response()
    default:
      return m.allowances_failed()
  }
}

/** A successful query without readings does not update the last good snapshot. */
export function allowanceStaleMessage(category?: ProviderAllowanceErrorCategory, detail = false): string {
  if (category === 'visibility_disabled' || category === 'no_data') return m.allowances_cached_quota()
  return detail ? m.allowances_history() : m.allowances_stale_message()
}

/** 用上报的重置时刻和当前时刻（毫秒）生成最多两级的倒计时。到期不代表额度已恢复。 */
export function allowanceResetText(
  resetAt: number,
  now: number,
  mode: 'window' | 'next' | 'timeline' | 'estimated' = 'window',
  locale = getLocale(),
): string {
  const options = { locale }
  if (resetAt <= now) return m.allowances_reset_pending({}, options)
  const minutes = Math.floor((resetAt - now) / 60_000)
  if (minutes < 1) return m.allowances_reset_soon({}, options)

  const hours = Math.floor(minutes / 60)
  const days = Math.floor(hours / 24)
  let time: string
  if (days) {
    time = m.allowances_reset_days({ count: days }, options)
    if (hours % 24) time += ' ' + m.allowances_reset_hours({ count: hours % 24 }, options)
  } else if (hours) {
    time = m.allowances_reset_hours({ count: hours }, options)
    if (minutes % 60) time += ' ' + m.allowances_reset_minutes({ count: minutes % 60 }, options)
  } else {
    time = m.allowances_reset_minutes({ count: minutes }, options)
  }
  switch (mode) {
    case 'next':
      return m.allowances_next_reset({ time }, options)
    case 'timeline':
      return m.allowances_timeline_in({ time }, options)
    case 'estimated':
      return m.allowances_estimated_reset_in({ time }, options)
    case 'window':
      return m.allowances_reset_in({ time }, options)
  }
}

/** Localized date and minute of a reported instant. Never infer a reset from a window duration. */
export function allowanceTime(value: number | string): string {
  const date = new Date(value)
  const time = formatMinuteTime(date)
  return date.toDateString() === new Date().toDateString()
    ? m.allowances_today({ time })
    : formatMonthDay(date) + ' ' + time
}

/** Only current, error-free samples confirm an explicit refresh. */
export function allowanceRefreshFailure(snapshot: ProviderAllowanceSnapshot): string | undefined {
  if (snapshot.status === 'stale') return allowanceStaleMessage(snapshot.error?.category)
  if (snapshot.error) return allowanceErrorMessage(snapshot.error.category)
  return snapshot.status === 'fresh' ? undefined : m.allowances_failed()
}

/** Localized facets for every state returned by summarizeAllowance. */
export function allowanceStateOptions() {
  return [
    { id: 'alert', label: m.allowances_alerts(), quick: true },
    { id: 'normal', label: m.allowances_normal() },
    { id: 'stale', label: m.allowances_expired() },
    { id: 'held', label: m.provider_connection_status_account_hold() },
    { id: 'failed', label: m.allowances_failed() },
    { id: 'unchecked', label: m.allowances_unchecked() },
    { id: 'unknown', label: m.allowances_condition_unknown() },
  ] satisfies { id: AllowanceSummary['state']; label: string; quick?: boolean }[]
}

export function allowanceWindowAlert({ risk, model }: AllowanceWindow) {
  if (risk === 3)
    return { label: model ? m.allowances_model_empty() : m.allowances_forecast_exhausted(), tone: 'error' } as const
  if (risk === 2)
    return { label: model ? m.allowances_model_forecast() : m.allowances_forecast_title(), tone: 'warning' } as const
  if (risk === 1)
    return { label: model ? m.allowances_model_tight() : m.allowances_condition_tight(), tone: 'warning' } as const
}

/** Status for the highest priority window, explicitly distinguishing model-only risk. */
export function allowanceStatus(summary: AllowanceSummary, refreshing = false) {
  switch (summary.state) {
    case 'alert':
      return allowanceWindowAlert(summary.windows[0])!
    case 'normal':
      return { label: m.allowances_condition_normal(), tone: 'healthy' } as const
    case 'stale':
      return { label: m.allowances_expired(), tone: 'neutral' } as const
    case 'held':
      return { label: m.provider_connection_status_account_hold(), tone: 'neutral' } as const
    case 'failed':
      return { label: m.allowances_failed(), tone: 'error' } as const
    case 'unchecked':
      return { label: refreshing ? m.allowances_checking() : m.allowances_unchecked(), tone: 'neutral' } as const
    case 'unknown':
      return { label: m.allowances_condition_unknown(), tone: 'neutral' } as const
  }
}
