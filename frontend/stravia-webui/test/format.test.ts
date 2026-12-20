import { describe, expect, test } from 'bun:test'
import { numberScale, parseNumberScale } from '../src/lib/number-scale'
import * as m from '../src/lib/paraglide/messages.js'
import {
  computeTps,
  formatBytes,
  formatCompactCount,
  formatCompactLogTime,
  formatDate,
  formatDuration,
  formatNumber,
  formatPercent,
  formatPercentRange,
  formatPixels,
  formatTime,
  formatErrorRate,
  formatExactCount,
  formatLatency,
  formatTps,
} from '../src/lib/format'

const EN = 'en-US' as const
const ZH = 'zh-CN' as const

describe('full duration throughput', () => {
  test.each([
    [896, 13915, 896 / 13.915],
    [5, 49, 5 / 0.049],
    [0, 1000, 0],
    [null, 1000, null],
    [5, null, null],
    [5, 0, null],
    [5, -1, null],
  ])('output=%s and duration=%s preserve known and unknown values', (output, duration, expected) => {
    expect(computeTps({ output_tokens: output, duration_ms: duration })).toBe(expected)
  })
})

describe('locale-aware standalone values', () => {
  test('formats grouped numbers and percentages with an explicit locale', () => {
    expect(formatNumber(1_234_567.89, EN)).toBe('1,234,567.89')
    expect(formatNumber(1_234_567.89, ZH)).toBe('1,234,567.89')
    expect(formatPercent(0.125, EN)).toBe('12.5%')
    expect(formatPercent(0.125, ZH)).toBe('12.5%')
  })

  test('small gaps do not round up to a perfect first-pass rate', () => {
    expect(formatPercentRange([0.999999, 1], ZH)).toBe('99.99%–100%')
    expect(formatPercentRange([0.000001, 0.000002], EN)).toBe('0%–0.01%')
    expect(formatPercentRange([0.57, 0.574], ZH)).toBe('57%–57.4%')
  })

  test('uses locale date order and a 24-hour local time', () => {
    const value = new Date(2026, 0, 2, 23, 4, 5)
    expect(formatDate(value, EN)).toBe('1/2/2026')
    expect(formatDate(value, ZH)).toBe('2026/1/2')
    expect(formatTime(value, EN)).toBe('23:04:05')
    expect(formatTime(value, ZH)).toBe('23:04:05')
  })

  test('omits year and seconds for same-year compact log times and keeps year across years', () => {
    const ref = new Date(2026, 11, 16, 12, 0, 0)
    const sameYear = new Date(2026, 11, 16, 0, 15, 46)
    const priorYear = new Date(2025, 11, 16, 0, 15, 46)
    expect(formatCompactLogTime(sameYear, EN, ref)).toBe('Dec 16 00:15')
    expect(formatCompactLogTime(sameYear, ZH, ref)).toBe('12月16日 00:15')
    expect(formatCompactLogTime(priorYear, EN, ref)).toBe('12/16/2025 00:15')
    expect(formatCompactLogTime(priorYear, ZH, ref)).toBe('2025/12/16 00:15')
    expect(formatCompactLogTime(null, EN, ref)).toBe('–')
  })
})

describe('stable engineering values', () => {
  test('rolls over rounded counts independently of interface language', () => {
    expect(parseNumberScale('zh-CN')).toBe('international')
    expect(formatCompactCount(999)).toBe('999')
    expect(formatCompactCount(1_000)).toBe('1K')
    expect(formatCompactCount(1_250)).toBe('1.25K')
    expect(formatCompactCount(999_949)).toBe('999.9K')
    expect(formatCompactCount(999_950)).toBe('1M')
    expect(formatCompactCount(999_500_000, 3)).toBe('1B')
    expect(formatCompactCount(2_481_120_000)).toBe('2.481B')
    expect(formatCompactCount(2_481_120_000, 3)).toBe('2.48B')
    expect(formatCompactCount(999_950_000_000)).toBe('1T')
    try {
      numberScale.current = 'chinese'
      expect(formatCompactCount(9_999, 3)).toBe('9999')
      expect(formatCompactCount(10_000)).toBe('1万')
      expect(formatCompactCount(99_995_000)).toBe('1亿')
      expect(formatCompactCount(2_481_120_000)).toBe('24.81亿')
      expect(formatCompactCount(2_481_120_000, 3)).toBe('24.8亿')
      expect(formatCompactCount(999_950_000_000)).toBe('1万亿')
      expect(formatExactCount(2_481_120_000)).toBe('2,481,120,000')
    } finally {
      numberScale.current = 'international'
    }
  })

  test('keeps unknown distinct from zero and tiny rates distinct from no errors', () => {
    for (const invalid of [null, undefined, NaN, Infinity, -1]) {
      expect(formatCompactCount(invalid)).toBe('—')
      expect(formatExactCount(invalid)).toBe('—')
    }
    expect(formatCompactCount(0)).toBe('0')
    expect(formatTps(0)).toBe('0 tok/s')
    expect(formatLatency(998)).toBe('998 ms')
    expect(formatLatency(1000)).toBe('1 s')
    expect(formatLatency(90_500)).toBe('90.5 s')
    expect(formatErrorRate(0)).toBe('0%')
    expect(formatErrorRate(1 / 1_000_000)).toBe('<0.01%')
    expect(formatErrorRate(0.0001)).toBe('0.01%')
    expect(formatErrorRate(null)).toBe('—')
  })

  test('formats durations, throughput, bytes, and pixels with standard units', () => {
    expect(formatDuration(999, EN)).toBe('999 ms')
    expect(formatDuration(1_500, ZH)).toBe('1.5 s')
    expect(formatTps(42.25, EN)).toBe('42.3 tok/s')
    expect(formatBytes(1_536, ZH)).toBe('1.5 KiB')
    expect(formatBytes(1_572_864, EN)).toBe('1.5 MiB')
    expect(formatPixels(1024, ZH)).toBe('1,024 px')
  })
})

describe('localized count sentences', () => {
  test('uses English plurals and Chinese word order', () => {
    expect(String(m.provider_model_catalog_used_by_models({ count: 1 }, { locale: EN }))).toBe('Used by 1 model')
    expect(String(m.provider_model_catalog_used_by_models({ count: 2 }, { locale: EN }))).toBe('Used by 2 models')
    expect(String(m.provider_model_catalog_used_by_models({ count: 2 }, { locale: ZH }))).toBe('用于 2 个模型')
  })
})
