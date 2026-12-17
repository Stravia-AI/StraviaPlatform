import { describe, expect, test } from 'bun:test'

import {
  allowanceReading,
  allowanceResetText,
  formatAllowanceAmount,
  formatAllowancePercent,
} from '../src/lib/provider-allowance-format'
import type { Allowance } from '../src/lib/types'

const EN = 'en-US' as const
const ZH = 'zh-CN' as const

describe('allowance reset countdown', () => {
  const now = Date.parse('2026-12-16T12:00:00Z')
  const minute = 60_000
  const hour = 60 * minute
  const day = 24 * hour

  test.each([
    [15 * day + 8 * hour + 32 * minute, '15 天 8 小时后重置', 'Resets in 15d 8h'],
    [2 * day + 3 * hour + 15 * minute, '2 天 3 小时后重置', 'Resets in 2d 3h'],
    [day, '1 天后重置', 'Resets in 1d'],
    [day - 1, '23 小时 59 分钟后重置', 'Resets in 23h 59m'],
    [5 * hour + 20 * minute, '5 小时 20 分钟后重置', 'Resets in 5h 20m'],
    [hour, '1 小时后重置', 'Resets in 1h'],
    [35 * minute, '35 分钟后重置', 'Resets in 35m'],
    [minute, '1 分钟后重置', 'Resets in 1m'],
    [minute - 1, '即将重置', 'Resets soon'],
    [0, '等待更新', 'Waiting for update'],
    [-minute, '等待更新', 'Waiting for update'],
  ] as const)('formats a remaining interval of %i ms', (delta, zh, en) => {
    expect(allowanceResetText(now + delta, now, 'window', ZH)).toBe(zh)
    expect(allowanceResetText(now + delta, now, 'window', EN)).toBe(en)
  })
})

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
