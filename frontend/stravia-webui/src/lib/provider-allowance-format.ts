import { formatNumber, formatPercent } from '#lib/format.js'
import * as m from '#lib/paraglide/messages.js'
import type { Locale } from '#lib/paraglide/runtime.js'
import type { AllowanceAmount } from '#lib/types.js'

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
