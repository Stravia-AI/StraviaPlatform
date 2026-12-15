import { formatNumber, formatPercent, formatMinuteTime, formatMonthDay } from '#lib/format.js'
import * as m from '#lib/paraglide/messages.js'
import type { Locale } from '#lib/paraglide/runtime.js'
import { remainingPercent, type AllowanceSummary, type AllowanceWindow } from '#lib/provider-allowance-summary.js'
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
function knownAllowanceLabel(key: string): string | undefined {
  switch (key) {
    case '5h':
    case 'five_hour':
      return m.allowances_label_five_hour()
    case '7d':
    case 'weekly':
      return m.allowances_label_weekly()
    case 'daily':
      return m.allowances_label_daily()
    case 'monthly':
      return m.allowances_label_monthly()
    case 'billing_cycle':
      return m.allowances_label_billing_cycle()
    case 'credits_unlimited':
      return m.allowances_label_unlimited_credits()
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

/** Translate known window labels, preserving custom upstream text. */
export function allowanceLabel(allowance: Allowance): string {
  // 各供应商余额 key 不一致（credits、credits_balance_cny、balance_usd 等），统一显示为账户余额
  if (
    allowance.key === 'credits' ||
    allowance.key.startsWith('credits_balance') ||
    allowance.key.startsWith('balance_')
  ) {
    return m.allowances_label_balance()
  }
  const known = knownAllowanceLabel(allowance.key) ?? knownAllowanceLabel(allowance.label)
  if (known) return known
  // 只识别已知上游标签组合；未知模型组或窗口保持原文，不从持久化 key 推断。
  const disabled = allowance.label.endsWith(' (disabled)')
  const label = disabled ? allowance.label.slice(0, -' (disabled)'.length) : allowance.label
  let localized: string
  switch (label) {
    case 'Claude and GPT models / Five Hour Limit Remaining (5h)':
      localized = m.allowances_label_models_five_hour_remaining({ models: m.allowances_label_claude_gpt_models() })
      break
    case 'Claude and GPT models / Weekly Limit Remaining (weekly)':
      localized = m.allowances_label_models_weekly_remaining({ models: m.allowances_label_claude_gpt_models() })
      break
    case 'Gemini Models / Five Hour Limit Remaining (5h)':
      localized = m.allowances_label_models_five_hour_remaining({ models: m.allowances_label_gemini_models() })
      break
    case 'Gemini Models / Weekly Limit Remaining (weekly)':
      localized = m.allowances_label_models_weekly_remaining({ models: m.allowances_label_gemini_models() })
      break
    default:
      return allowance.label
  }
  return disabled ? m.allowances_label_disabled({ label: localized }) : localized
}

/** Safe explanation of the reported upstream error category. */
export function allowanceErrorMessage(category: ProviderAllowanceErrorCategory): string {
  switch (category) {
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
  if (snapshot.status === 'stale') return m.allowances_stale_message()
  if (snapshot.error) return allowanceErrorMessage(snapshot.error.category)
  return snapshot.status === 'fresh' ? undefined : m.allowances_failed()
}

/** Localized facets for every state returned by summarizeAllowance. */
export function allowanceStateOptions() {
  return [
    { id: 'alert', label: m.allowances_alerts(), quick: true },
    { id: 'normal', label: m.allowances_normal() },
    { id: 'stale', label: m.allowances_expired() },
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
    case 'failed':
      return { label: m.allowances_failed(), tone: 'error' } as const
    case 'unchecked':
      return { label: refreshing ? m.allowances_checking() : m.allowances_unchecked(), tone: 'neutral' } as const
    case 'unknown':
      return { label: m.allowances_condition_unknown(), tone: 'neutral' } as const
  }
}
