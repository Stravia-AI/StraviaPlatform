import { formatCompactLogTime, formatMinuteTime, formatMonthDay } from '#lib/format.js'
import { getLocale, type Locale } from '#lib/paraglide/runtime.js'
import {
  computeMetricAxis,
  tokenTotal,
  smoothCubicAreaPath,
  smoothCubicBandPath,
  smoothCubicPath,
  type ChartAxisScale,
  type ChartBandPoint,
  type ChartXYPoint,
} from '#lib/stats-chart.js'
import type { Readings, ResourcePoint, ResourceRange } from '#lib/types/runtime-resources.js'
import type { StatsSeries, StatsWindow } from '#lib/types/stats.js'

const SECOND_MS = 1_000
const MINUTE_MS = 60 * SECOND_MS
const HOUR_MS = 60 * MINUTE_MS
const DAY_MS = 24 * HOUR_MS

const KIB = 1024
const MIB = KIB * 1024
const GIB = MIB * 1024
const TIB = GIB * 1024

const KB = 1_000
const MB = KB * 1_000
const GB = MB * 1_000

export const RESOURCE_RANGES = ['hour', 'day', 'month'] as const satisfies readonly ResourceRange[]

export const RESOURCE_RANGE_SPAN_MS: Record<ResourceRange, number> = { hour: HOUR_MS, day: DAY_MS, month: 30 * DAY_MS }

export const RESOURCE_DEFAULT_INTERVAL_MS: Record<ResourceRange, number> = {
  hour: 5 * SECOND_MS,
  day: MINUTE_MS,
  month: 15 * MINUTE_MS,
}

/** Polling intervals decoupled by range: never poll day/month every 5s. */
export const RESOURCE_POLL_MS: Record<ResourceRange, number> = {
  hour: 5 * SECOND_MS,
  day: MINUTE_MS,
  month: 5 * MINUTE_MS,
}

export const RESOURCE_TRAFFIC_BUCKET_SECONDS: Record<ResourceRange, number> = { hour: 900, day: 3_600, month: 86_400 }

export const RESOURCE_TRAFFIC_POLL_MS: Record<ResourceRange, number> = {
  hour: MINUTE_MS,
  day: 2 * MINUTE_MS,
  month: 5 * MINUTE_MS,
}

const integerFormatters: Record<Locale, Intl.NumberFormat> = {
  'en-US': new Intl.NumberFormat('en-US', { maximumFractionDigits: 0 }),
  'zh-CN': new Intl.NumberFormat('zh-CN', { maximumFractionDigits: 0 }),
}

const oneDecimalFormatters: Record<Locale, Intl.NumberFormat> = {
  'en-US': new Intl.NumberFormat('en-US', { maximumFractionDigits: 1 }),
  'zh-CN': new Intl.NumberFormat('zh-CN', { maximumFractionDigits: 1 }),
}

const fixedOneDecimalFormatters: Record<Locale, Intl.NumberFormat> = {
  'en-US': new Intl.NumberFormat('en-US', { minimumFractionDigits: 1, maximumFractionDigits: 1 }),
  'zh-CN': new Intl.NumberFormat('zh-CN', { minimumFractionDigits: 1, maximumFractionDigits: 1 }),
}

const secondTimeFormatters: Record<Locale, Intl.DateTimeFormat> = {
  'en-US': new Intl.DateTimeFormat('en-US', { hour: '2-digit', minute: '2-digit', second: '2-digit', hour12: false }),
  'zh-CN': new Intl.DateTimeFormat('zh-CN', { hour: '2-digit', minute: '2-digit', second: '2-digit', hour12: false }),
}

export function isFiniteReading(value: number | null | undefined): value is number {
  return typeof value === 'number' && Number.isFinite(value)
}

/** Sums two nullable readings; returns null only when both are unavailable so missing metrics never become 0. */
export function sumKnown(a: number | null | undefined, b: number | null | undefined): number | null {
  const hasA = isFiniteReading(a)
  const hasB = isFiniteReading(b)
  if (!hasA && !hasB) return null
  return (hasA ? a : 0) + (hasB ? b : 0)
}

export function diskTotalBps(readings: Readings | null | undefined, scope: 'host' | 'service'): number | null {
  if (!readings) return null
  return scope === 'host'
    ? sumKnown(readings.host_read_bps, readings.host_write_bps)
    : sumKnown(readings.service_read_bps, readings.service_write_bps)
}

export function memoryUsagePercent(
  usedBytes: number | null | undefined,
  totalBytes: number | null | undefined,
): number | null {
  if (!isFiniteReading(usedBytes) || !isFiniteReading(totalBytes) || totalBytes <= 0) return null
  return Math.max(0, Math.min(100, (usedBytes / totalBytes) * 100))
}

export function hasDistinctPeakSeries(points: readonly ResourcePoint[]): boolean {
  for (const point of points) {
    if (point.peak != null) return true
  }
  return false
}

export function formatResourcePercent(value: number | null | undefined, locale: Locale = getLocale()): string {
  if (!isFiniteReading(value)) return '—'
  const clamped = Math.max(0, value)
  if (clamped >= 99.95) return `${integerFormatters[locale].format(Math.round(clamped))}%`
  return `${fixedOneDecimalFormatters[locale].format(clamped)}%`
}

export function formatBinaryBytes(bytes: number | null | undefined, locale: Locale = getLocale()): string {
  if (!isFiniteReading(bytes) || bytes < 0) return '—'
  if (bytes < KIB) return `${integerFormatters[locale].format(Math.round(bytes))} B`
  if (bytes < MIB) {
    const val = bytes / KIB
    return `${(val >= 100 ? integerFormatters : oneDecimalFormatters)[locale].format(val)} KiB`
  }
  if (bytes < GIB) {
    const val = bytes / MIB
    return `${(val >= 100 ? integerFormatters : oneDecimalFormatters)[locale].format(val)} MiB`
  }
  if (bytes < TIB) {
    const val = bytes / GIB
    return `${oneDecimalFormatters[locale].format(val)} GiB`
  }
  return `${oneDecimalFormatters[locale].format(bytes / TIB)} TiB`
}

export function formatRateBps(bps: number | null | undefined, locale: Locale = getLocale()): string {
  if (!isFiniteReading(bps) || bps < 0) return '—'
  if (bps < KB) return `${integerFormatters[locale].format(Math.round(bps))} B/s`
  if (bps < MB) {
    const val = bps / KB
    return `${(val >= 100 ? integerFormatters : oneDecimalFormatters)[locale].format(val)} KB/s`
  }
  if (bps < GB) {
    const val = bps / MB
    return `${oneDecimalFormatters[locale].format(val)} MB/s`
  }
  return `${oneDecimalFormatters[locale].format(bps / GB)} GB/s`
}

export function formatAxisPercent(value: number, locale: Locale = getLocale()): string {
  if (!Number.isFinite(value)) return ''
  return `${oneDecimalFormatters[locale].format(Math.max(0, value))}%`
}

export function formatAxisBytes(bytes: number, locale: Locale = getLocale()): string {
  if (!Number.isFinite(bytes)) return ''
  if (bytes <= 0) return '0'
  return formatBinaryBytes(bytes, locale)
}

export function formatAxisRate(bps: number, locale: Locale = getLocale()): string {
  if (!Number.isFinite(bps)) return ''
  if (bps <= 0) return '0'
  return formatRateBps(bps, locale)
}

export function formatResourceAxisTick(ms: number, range: ResourceRange, locale: Locale = getLocale()): string {
  if (!Number.isFinite(ms)) return ''
  return range === 'month' ? formatMonthDay(ms, locale) : formatMinuteTime(ms, locale)
}

export function formatResourceTooltipTime(ms: number, range: ResourceRange, locale: Locale = getLocale()): string {
  if (!Number.isFinite(ms)) return '—'
  if (range === 'hour') return secondTimeFormatters[locale].format(new Date(ms))
  return formatCompactLogTime(ms, locale)
}

export interface UptimeParts {
  days: number
  hours: number
  minutes: number
}

export function decomposeUptime(secs: number | null | undefined): UptimeParts | null {
  if (!isFiniteReading(secs) || secs < 0) return null
  const totalMinutes = Math.floor(secs / 60)
  const days = Math.floor(totalMinutes / (60 * 24))
  const hours = Math.floor((totalMinutes % (60 * 24)) / 60)
  const minutes = totalMinutes % 60
  return { days, hours, minutes }
}

export function resourceGapThresholdMs(intervalMs: number | null | undefined, range: ResourceRange): number {
  const step = isFiniteReading(intervalMs) && intervalMs > 0 ? intervalMs : RESOURCE_DEFAULT_INTERVAL_MS[range]
  return Math.max(step * 2.5, 10_000)
}

export function resolveDetailTimeDomain(
  points: readonly ResourcePoint[],
  sampledAt: number | null | undefined,
  range: ResourceRange,
  fallbackWindow: StatsWindow,
): [number, number] {
  const span = RESOURCE_RANGE_SPAN_MS[range]
  const lastPointAt = points.length > 0 ? points[points.length - 1].at : null
  const endMs =
    isFiniteReading(sampledAt) && lastPointAt != null
      ? Math.max(sampledAt, lastPointAt)
      : isFiniteReading(sampledAt)
        ? sampledAt
        : (lastPointAt ?? fallbackWindow.end_at)
  const startMs = endMs - span
  return [startMs, endMs]
}

export interface TrendSeriesDef {
  key: string
  label: string
  color: string
  dashed?: boolean
  areaFill?: boolean
  values: readonly (number | null)[]
  peaks?: readonly (number | null)[]
}

export interface SeriesGeometry {
  linePaths: string[]
  areaPaths: string[]
  bandPaths: string[]
  isolatedDots: ChartXYPoint[]
}

export function buildGapAwareSeriesGeometry(opts: {
  timestamps: readonly number[]
  values: readonly (number | null)[]
  peaks?: readonly (number | null)[]
  xDomain: readonly [number, number]
  yDomain: readonly [number, number]
  plotLeft: number
  plotTop: number
  plotWidth: number
  plotHeight: number
  gapThresholdMs: number
  includeArea?: boolean
}): SeriesGeometry {
  const { timestamps, values, peaks, xDomain, yDomain, plotLeft, plotTop, plotWidth, plotHeight, gapThresholdMs } = opts
  const xSpan = xDomain[1] - xDomain[0]
  const ySpan = yDomain[1] - yDomain[0]
  if (xSpan <= 0 || ySpan <= 0 || plotWidth <= 0 || plotHeight <= 0) {
    return { linePaths: [], areaPaths: [], bandPaths: [], isolatedDots: [] }
  }

  const baselineY = plotTop + plotHeight
  const mapX = (at: number) => plotLeft + ((at - xDomain[0]) / xSpan) * plotWidth
  const mapY = (val: number) => {
    const clamped = Math.max(yDomain[0], Math.min(yDomain[1], val))
    return plotTop + plotHeight - ((clamped - yDomain[0]) / ySpan) * plotHeight
  }

  const linePaths: string[] = []
  const areaPaths: string[] = []
  const bandPaths: string[] = []
  const isolatedDots: ChartXYPoint[] = []

  let run: ChartXYPoint[] = []
  let bandRun: ChartBandPoint[] = []
  let hasBandDelta = false
  let prevAt: number | null = null

  const flush = () => {
    if (run.length === 1) {
      isolatedDots.push(run[0])
    } else if (run.length >= 2) {
      const line = smoothCubicPath(run)
      if (line) linePaths.push(line)
      if (opts.includeArea) {
        const area = smoothCubicAreaPath(run, baselineY)
        if (area) areaPaths.push(area)
      }
      if (hasBandDelta && bandRun.length >= 2) {
        const band = smoothCubicBandPath(bandRun)
        if (band) bandPaths.push(band)
      }
    }
    run = []
    bandRun = []
    hasBandDelta = false
    prevAt = null
  }

  for (let i = 0; i < timestamps.length; i += 1) {
    const at = timestamps[i]
    const val = values[i]
    if (!Number.isFinite(at) || at < xDomain[0] - gapThresholdMs || at > xDomain[1] + gapThresholdMs) {
      flush()
      continue
    }
    if (!isFiniteReading(val)) {
      flush()
      continue
    }
    if (prevAt != null && at - prevAt > gapThresholdMs) {
      flush()
    }
    const x = mapX(at)
    const y = mapY(val)
    run.push({ x, y })

    const peakVal = peaks?.[i]
    if (isFiniteReading(peakVal) && peakVal > val) {
      bandRun.push({ x, yUpper: mapY(peakVal), yLower: y })
      hasBandDelta = true
    } else {
      bandRun.push({ x, yUpper: y, yLower: y })
    }
    prevAt = at
  }
  flush()

  return { linePaths, areaPaths, bandPaths, isolatedDots }
}

export function computeZeroAnchoredAxis(
  values: readonly (number | null | undefined)[],
  opts?: { targetIntervals?: number; maxCap?: number; floor?: number },
): ChartAxisScale {
  let max = 0
  let hasAny = false
  for (const val of values) {
    if (isFiniteReading(val) && val >= 0) {
      hasAny = true
      if (val > max) max = val
    }
  }
  if (!hasAny) {
    const ceiling = opts?.floor ?? 1
    return { domain: [0, ceiling], ticks: [0, ceiling / 2, ceiling] }
  }

  const effectiveMax = Math.max(max, opts?.floor ?? 0)
  const scale = computeMetricAxis([0, effectiveMax], { targetIntervals: opts?.targetIntervals ?? 2, anchorZero: true })
  if (opts?.maxCap != null && scale.domain[1] > opts.maxCap) {
    const cap = opts.maxCap
    const intervals = Math.max(2, opts.targetIntervals ?? 2)
    const ticks: number[] = []
    for (let i = 0; i <= intervals; i += 1) {
      ticks.push((cap * i) / intervals)
    }
    return { domain: [0, cap], ticks }
  }
  return scale
}

export function findNearestTimestampIndex(
  timestamps: readonly number[],
  targetMs: number,
  maxDistanceMs?: number,
): number {
  const n = timestamps.length
  if (n === 0 || !Number.isFinite(targetMs)) return -1
  let lo = 0
  let hi = n - 1
  while (lo < hi) {
    const mid = (lo + hi) >>> 1
    if (timestamps[mid] < targetMs) lo = mid + 1
    else hi = mid
  }
  let best = lo
  if (lo > 0 && Math.abs(timestamps[lo - 1] - targetMs) < Math.abs(timestamps[lo] - targetMs)) {
    best = lo - 1
  }
  if (maxDistanceMs != null && Math.abs(timestamps[best] - targetMs) > maxDistanceMs) {
    return -1
  }
  return best
}

export interface TrafficCorrelationPoint {
  at: number
  bucketEnd: number
  requests: number
  tokens: number | null
  firstTokenMs: number | null
}

export interface TrafficCorrelationDataset {
  points: TrafficCorrelationPoint[]
  totalRequests: number
  totalTokens: number | null
  hasAnyTraffic: boolean
}

export function buildTrafficCorrelationDataset(
  rows: readonly StatsSeries[],
  window: StatsWindow,
  bucketMs: number,
): TrafficCorrelationDataset {
  const byStart = new Map<number, StatsSeries>()
  for (const row of rows) {
    // 仅有订阅成本的补齐桶与缺桶一样没有流量，不代表有请求但缺少 Token 读数。
    if (row.request_count > 0) byStart.set(row.bucket_start, row)
  }

  const points: TrafficCorrelationPoint[] = []
  let totalRequests = 0
  let tokenSum = 0
  let hasKnownTokens = false

  const step = Math.max(900_000, bucketMs)
  for (let start = window.start_at; start < window.end_at; start += step) {
    const row = byStart.get(start)
    const requests = row?.request_count ?? 0
    totalRequests += requests

    const tokens = row ? tokenTotal(row) : 0
    if (tokens !== null && row) {
      tokenSum += tokens
      hasKnownTokens = true
    }
    const firstTokenMs = row?.avg_first_token_ms ?? null

    points.push({ at: start, bucketEnd: start + step, requests, tokens, firstTokenMs })
  }

  return {
    points,
    totalRequests,
    totalTokens: hasKnownTokens ? tokenSum : totalRequests === 0 ? 0 : null,
    hasAnyTraffic: totalRequests > 0,
  }
}
