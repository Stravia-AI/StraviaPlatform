import { describe, expect, test } from 'bun:test'

import { allowanceReading, formatAllowanceAmount, formatAllowancePercent } from '../src/lib/provider-allowance-format'
import type { Allowance } from '../src/lib/types'

const EN = 'en-US' as const
const ZH = 'zh-CN' as const

describe('provider allowance values', () => {
  test('keeps the upstream unit and currency explicit', () => {
    expect(formatAllowanceAmount({ value: 1_250, unit: 'tokens' }, EN)).toBe('1,250 tokens')
    expect(formatAllowanceAmount({ value: 12, unit: 'requests' }, ZH)).toBe('12 次请求')
    expect(formatAllowanceAmount({ value: 12.5, unit: 'currency', currency: 'USD' }, ZH)).toBe('12.50 USD')
    expect(formatAllowanceAmount(undefined, EN)).toBe('–')
  })

  test('rounds credits and currency to two localized decimals only', () => {
    expect(formatAllowanceAmount({ value: 34_247.465142, unit: 'credits' }, EN)).toBe('34,247.47 credits')
    expect(formatAllowanceAmount({ value: 34_247.465142, unit: 'credits' }, ZH)).toBe('34,247.47 点')
    expect(formatAllowanceAmount({ value: 8.125, unit: 'credits' }, EN, { value: 20, unit: 'credits' })).toBe(
      '8.13 / 20.00 credits',
    )
    expect(formatAllowanceAmount({ value: 34_247.125, unit: 'currency', currency: 'CNY' }, EN)).toBe('34,247.13 CNY')
    expect(formatAllowanceAmount({ value: 34_247, unit: 'currency', currency: 'CNY' }, EN)).toBe('34,247.00 CNY')
    expect(formatAllowanceAmount({ value: 1.25, unit: 'units' }, EN)).toBe('1.25 units')
  })

  test('does not infer unlimited requests or zero usage from a missing count', () => {
    const item: Allowance = {
      key: 'premium_interactions',
      label: 'Premium interactions',
      kind: 'request_allowance',
      guarded: false,
      forecast: { status: 'unknown' },
    }
    expect(allowanceReading(item, 'remaining', ZH).value).toBe('暂无数据')
    expect(allowanceReading({ ...item, limit: { value: 50, unit: 'requests' } }, 'used', EN).value).toBe(
      '– / 50 requests',
    )
    expect(allowanceReading({ ...item, used_percent: 32 }, 'remaining', EN)).toEqual({ value: '68%', percent: 68 })
    expect(allowanceReading({ ...item, used: { value: 2, unit: 'requests' } }, 'remaining', EN).value).toBe(
      'Used 2 requests',
    )
  })

  test('prefers a reported percentage over an opaque zero without dropping an amount-only reading', () => {
    const item: Allowance = {
      key: 'bucket:examples',
      label: 'Example',
      kind: 'quota_window',
      guarded: false,
      forecast: { status: 'unknown' },
      remaining: { value: 0, unit: 'unknown' },
    }
    expect(allowanceReading({ ...item, used_percent: 50 }, 'remaining', EN)).toEqual({ value: '50%', percent: 50 })
    expect(allowanceReading(item, 'remaining', EN).value).toBe('0')
  })

  test('formats the normalized percentage without inventing a quota', () => {
    expect(formatAllowancePercent(76, EN)).toBe('76%')
    expect(formatAllowancePercent(111.25, ZH)).toBe('111.25%')
    expect(formatAllowancePercent(99.996, EN)).toBe('99.99%')
    expect(formatAllowancePercent(0.004, ZH)).toBe('0.01%')
    expect(formatAllowancePercent(100, EN)).toBe('100%')
    expect(formatAllowancePercent(0, EN)).toBe('0%')
    expect(formatAllowancePercent(undefined, EN)).toBe('–')
  })
})
