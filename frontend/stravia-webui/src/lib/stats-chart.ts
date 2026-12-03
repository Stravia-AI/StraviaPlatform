import { statsPresentationBucket } from '#lib/stats-window.js'
import type { StatsOverview, StatsSeries, StatsWindow } from '#lib/types.js'

type LatencyStats = Pick<StatsSeries, 'bucket_start' | 'avg_first_token_ms' | 'avg_output_tps'>
type TokenStats = Pick<
  StatsSeries,
  'bucket_start' | 'total_input_tokens' | 'total_output_tokens' | 'total_cache_read_tokens' | 'total_cache_write_tokens'
>

const HOUR_MS = 3_600_000

export interface LatencyChartPoint {
  /** Bucket 起点的真实时刻；显示文案由轴刻度与 tooltip 按需本地化格式化。 */
  bucket: Date
  firstToken: number | null
  outputTps: number | null
}

export function buildLatencyChart(rows: readonly LatencyStats[], bucketMs: number): LatencyChartPoint[] {
  const points: LatencyChartPoint[] = []
  let previousStart: number | undefined

  for (const row of rows) {
    const start = row.bucket_start
    if (previousStart != null && Number.isFinite(start)) {
      for (let missing = previousStart + bucketMs; missing < start; missing += bucketMs) {
        points.push({ bucket: new Date(missing), firstToken: null, outputTps: null })
      }
    }
    points.push({
      bucket: new Date(start),
      firstToken: row.avg_first_token_ms == null ? null : row.avg_first_token_ms / 1000,
      outputTps: row.avg_output_tps,
    })
    previousStart = Number.isFinite(start) ? start : undefined
  }

  return points
}

type AvailabilityStats = Pick<
  StatsSeries,
  | 'bucket_start'
  | 'terminal_request_count'
  | 'failed_request_count'
  | 'recovered_request_count'
  | 'recovery_known_request_count'
  | 'upstream_request_count'
  | 'upstream_error_count'
>

interface AvailabilityCounts {
  /** 已完成或最终失败、非取消、且不是错误的请求。 */
  terminalRequests: number
  /** 已终结请求中最终失败的请求。 */
  failedRequests: number
  /** 曾因失败触发自动重试或切换、最终成功的请求。 */
  recoveredRequests: number
  /** 自动恢复判定已知的已终结请求数；等于 terminalRequests 时恢复统计完整。 */
  recoveryKnownRequests: number
  /** 已得到上游判定结果的 Target 尝试。 */
  upstreamRequests: number
  /** 上游来源的终态失败尝试。 */
  upstreamErrors: number
}

interface AvailabilityRates {
  /** 0–1 的最终成功率；分母为零表示未知，保持 null 让折线断开。 */
  final: number | null
  /** 0–1 的一次通过率；恢复统计不完整或分母为零时为 null。 */
  firstPass: number | null
  /** 最终成功率与一次通过率之差，单位为百分点；未知时为 null。 */
  recoveryGainPoints: number | null
}

export interface AvailabilityChartPoint extends AvailabilityCounts, AvailabilityRates {
  /** Bucket 起点的真实时刻；显示文案由轴刻度与 tooltip 按需本地化格式化。 */
  bucket: Date
  /** 0–1 的按尝试上游成功率；分母为零表示未知，保持 null。 */
  upstreamAttemptSuccess: number | null
}

export type AvailabilityMode = 'request' | 'upstream'

export interface AvailabilitySummary {
  /** 0–1 的窗口最终成功率；分母为零表示未知。 */
  final: number | null
  /** 0–1 的窗口一次通过率；恢复统计不完整或分母为零时为 null。 */
  firstPass: number | null
  /** 0–1 的窗口上游尝试成功率；分母为零表示未知。 */
  upstreamAttemptSuccess: number | null
}

type AvailabilityTotals = Pick<
  StatsOverview,
  | 'terminal_request_count'
  | 'failed_request_count'
  | 'recovered_request_count'
  | 'recovery_known_request_count'
  | 'upstream_request_count'
  | 'upstream_error_count'
>

/**
 * 两条请求口径都由已终结请求集合定义：最终成功率 = (N − F) ÷ N，
 * 一次通过率 = (N − F − R) ÷ N，差值即 R ÷ N。
 * 仅当恢复判定覆盖全部已终结请求时才给出恢复相关读数；不 clamp、不推断缺失。
 */
function availabilityRates(counts: AvailabilityCounts): AvailabilityRates {
  const total = counts.terminalRequests
  const recoveryKnown = total > 0 && counts.recoveryKnownRequests === total
  return {
    final: total > 0 ? (total - counts.failedRequests) / total : null,
    firstPass: recoveryKnown ? (total - counts.failedRequests - counts.recoveredRequests) / total : null,
    recoveryGainPoints: recoveryKnown ? (counts.recoveredRequests / total) * 100 : null,
  }
}

/**
 * 窗口聚合取概览的总量相除；概览与折线同一窗口，但聚合不经过桶边界。
 * 没有已终结请求时全部未知；恢复判定不完整时仅保留最终成功率。
 */
export function buildAvailabilitySummary(totals: AvailabilityTotals): AvailabilitySummary {
  const counts: AvailabilityCounts = {
    terminalRequests: totals.terminal_request_count,
    failedRequests: totals.failed_request_count,
    recoveredRequests: totals.recovered_request_count,
    recoveryKnownRequests: totals.recovery_known_request_count,
    upstreamRequests: totals.upstream_request_count,
    upstreamErrors: totals.upstream_error_count,
  }
  const { final, firstPass } = availabilityRates(counts)
  const upstreamAttemptSuccess =
    counts.upstreamRequests > 0 ? (counts.upstreamRequests - counts.upstreamErrors) / counts.upstreamRequests : null
  return { final, firstPass, upstreamAttemptSuccess }
}

export interface ChartXYPoint {
  x: number
  y: number
}

export interface ChartBandPoint {
  x: number
  yUpper: number
  yLower: number
}

interface CubicSegment {
  cx1: number
  cy1: number
  cx2: number
  cy2: number
  x1: number
  y1: number
  x0: number
  y0: number
}

/**
 * 计算 Fritsch–Carlson / d3.curveMonotoneX 单调三次 Hermite 样条切线斜率。
 * 严格保持分段单调，在极值与平坦段斜率归零，不会过冲超出 [min, max] 边界。
 */
function monotoneTangents(points: readonly ChartXYPoint[]): number[] {
  const n = points.length
  const slopes = new Array<number>(n).fill(0)
  if (n < 2) return slopes

  const h = new Array<number>(n - 1)
  const d = new Array<number>(n - 1)
  for (let i = 0; i < n - 1; i += 1) {
    const dx = points[i + 1].x - points[i].x
    h[i] = dx
    d[i] = dx !== 0 ? (points[i + 1].y - points[i].y) / dx : 0
  }

  if (n === 2) {
    slopes[0] = d[0]
    slopes[1] = d[0]
    return slopes
  }

  for (let i = 1; i < n - 1; i += 1) {
    const prev = d[i - 1]
    const next = d[i]
    if (prev === 0 || next === 0 || Math.sign(prev) !== Math.sign(next)) {
      slopes[i] = 0
    } else {
      const w1 = 2 * h[i] + h[i - 1]
      const w2 = h[i] + 2 * h[i - 1]
      slopes[i] = (w1 + w2) / (w1 / prev + w2 / next)
    }
  }

  const endSlope = (h0: number, h1: number, d0: number, d1: number): number => {
    if (h0 + h1 === 0) return d0
    let m = ((2 * h0 + h1) * d0 - h0 * d1) / (h0 + h1)
    if (Math.sign(m) !== Math.sign(d0)) return 0
    if (Math.sign(d0) !== Math.sign(d1) && Math.abs(m) > 3 * Math.abs(d0)) {
      m = 3 * d0
    }
    return m
  }

  slopes[0] = endSlope(h[0], h[1], d[0], d[1])
  slopes[n - 1] = endSlope(h[n - 2], h[n - 3], d[n - 2], d[n - 3])
  return slopes
}

function monotoneCubicSegments(points: readonly ChartXYPoint[]): CubicSegment[] {
  if (points.length < 2) return []
  const slopes = monotoneTangents(points)
  const segments: CubicSegment[] = []
  for (let i = 0; i < points.length - 1; i += 1) {
    const p0 = points[i]
    const p1 = points[i + 1]
    const dx = (p1.x - p0.x) / 3
    const lo = Math.min(p0.y, p1.y)
    const hi = Math.max(p0.y, p1.y)
    segments.push({
      x0: p0.x,
      y0: p0.y,
      cx1: p0.x + dx,
      cy1: Math.max(lo, Math.min(hi, p0.y + slopes[i] * dx)),
      cx2: p1.x - dx,
      cy2: Math.max(lo, Math.min(hi, p1.y - slopes[i + 1] * dx)),
      x1: p1.x,
      y1: p1.y,
    })
  }
  return segments
}

function fmtCoord(value: number): string {
  return Number.isFinite(value) ? Number(value.toFixed(2)).toString() : '0'
}

/**
 * 将有效实测点序列渲染为连续平滑的 SVG 三次贝塞尔路径（单调保形，不过冲、不断线）。
 * 少于 2 个有效点返回空串，由调用方用散点呈现单点。
 */
export function monotoneCubicPath(points: readonly ChartXYPoint[]): string {
  if (points.length < 2) return ''
  if (points.length === 2) {
    return `M${fmtCoord(points[0].x)},${fmtCoord(points[0].y)}L${fmtCoord(points[1].x)},${fmtCoord(points[1].y)}`
  }
  const segments = monotoneCubicSegments(points)
  let path = `M${fmtCoord(points[0].x)},${fmtCoord(points[0].y)}`
  for (const s of segments) {
    path += `C${fmtCoord(s.cx1)},${fmtCoord(s.cy1)},${fmtCoord(s.cx2)},${fmtCoord(s.cy2)},${fmtCoord(s.x1)},${fmtCoord(s.y1)}`
  }
  return path
}

/**
 * 生成两条单调平滑曲线之间的闭合填充带路径，上下边界与各自折线共用同一组控制点。
 */
export function monotoneCubicBandPath(points: readonly ChartBandPoint[]): string {
  if (points.length < 2) return ''
  const upperPoints = points.map((p) => ({ x: p.x, y: p.yUpper }))
  const lowerPoints = points.map((p) => ({ x: p.x, y: p.yLower }))
  const upperSegments = monotoneCubicSegments(upperPoints)
  const lowerSegments = monotoneCubicSegments(lowerPoints)

  let path = `M${fmtCoord(upperPoints[0].x)},${fmtCoord(upperPoints[0].y)}`
  if (points.length === 2) {
    path += `L${fmtCoord(upperPoints[1].x)},${fmtCoord(upperPoints[1].y)}`
    path += `L${fmtCoord(lowerPoints[1].x)},${fmtCoord(lowerPoints[1].y)}`
    path += `L${fmtCoord(lowerPoints[0].x)},${fmtCoord(lowerPoints[0].y)}Z`
    return path
  }

  for (const s of upperSegments) {
    path += `C${fmtCoord(s.cx1)},${fmtCoord(s.cy1)},${fmtCoord(s.cx2)},${fmtCoord(s.cy2)},${fmtCoord(s.x1)},${fmtCoord(s.y1)}`
  }
  const lastLower = lowerPoints[lowerPoints.length - 1]
  path += `L${fmtCoord(lastLower.x)},${fmtCoord(lastLower.y)}`
  for (let i = lowerSegments.length - 1; i >= 0; i -= 1) {
    const s = lowerSegments[i]
    path += `C${fmtCoord(s.cx2)},${fmtCoord(s.cy2)},${fmtCoord(s.cx1)},${fmtCoord(s.cy1)},${fmtCoord(s.x0)},${fmtCoord(s.y0)}`
  }
  return `${path}Z`
}

/** 缺桶点：没有已终结请求，两条线都从此断开，也不绘制差值带。 */
const ZERO_AVAILABILITY: AvailabilityCounts = {
  terminalRequests: 0,
  failedRequests: 0,
  recoveredRequests: 0,
  recoveryKnownRequests: 0,
  upstreamRequests: 0,
  upstreamErrors: 0,
}

/** 从 series 构造最终成功率与一次通过率两条折线；缺桶补 null（断线），不插值。 */
export function buildAvailabilityChart(rows: readonly AvailabilityStats[], bucketMs: number): AvailabilityChartPoint[] {
  const points: AvailabilityChartPoint[] = []
  let previousStart: number | undefined

  for (const row of rows) {
    const start = row.bucket_start
    if (previousStart != null && Number.isFinite(start)) {
      for (let missing = previousStart + bucketMs; missing < start; missing += bucketMs) {
        points.push({
          bucket: new Date(missing),
          ...ZERO_AVAILABILITY,
          final: null,
          firstPass: null,
          recoveryGainPoints: null,
          upstreamAttemptSuccess: null,
        })
      }
    }
    const counts: AvailabilityCounts = {
      terminalRequests: row.terminal_request_count,
      failedRequests: row.failed_request_count,
      recoveredRequests: row.recovered_request_count,
      recoveryKnownRequests: row.recovery_known_request_count,
      upstreamRequests: row.upstream_request_count,
      upstreamErrors: row.upstream_error_count,
    }
    points.push({
      bucket: new Date(start),
      ...counts,
      ...availabilityRates(counts),
      upstreamAttemptSuccess: counts.upstreamRequests > 0 ? 1 - counts.upstreamErrors / counts.upstreamRequests : null,
    })
    previousStart = Number.isFinite(start) ? start : undefined
  }

  return points
}

export type TokenTotals = Pick<
  TokenStats,
  'total_input_tokens' | 'total_output_tokens' | 'total_cache_read_tokens' | 'total_cache_write_tokens'
>

export interface TokenActivityPoint {
  /** Bucket 起点的真实 epoch ms，用作唯一标识与悬停联动。 */
  start: number
  /** Bucket 起点 Date 对象，供时间轴刻度格式化。 */
  bucket: Date
  /** 该桶上报的净输入 Token（已扣除缓存读取）；未上报为 null，无记录为 0。 */
  input: number | null
  /** 该桶上报的输出 Token；未上报为 null，无记录为 0。 */
  output: number | null
  /** 输入与输出之和；两者均未上报为 null（用量未知），无记录为 0。 */
  total: number | null
  /** 缓存读取 Token（用于 tooltip 完整读数）；未上报或无记录为 null。 */
  cacheRead: number | null
  /** 缓存写入 Token（用于 tooltip 完整读数）；未上报或无记录为 null。 */
  cacheWrite: number | null
}

/**
 * 为 Token 活动堆叠柱状图选择与所选窗口匹配的桶粒度（秒，恒为 900s 整数倍且全窗 ≤ 512 桶）。
 * 常见预设控制在 24–90 根柱子之间，兼顾时间分辨率与柱体可读/可悬停宽度；
 * 24h 与 3d 沿用 3600s，与延迟/成功率序列共用同一份查询缓存。
 */
export function tokenActivityBucketSeconds(spanMs: number): number {
  const hours = spanMs / HOUR_MS
  const requested =
    hours <= 6
      ? 900
      : hours <= 72
        ? 3_600
        : hours <= 168
          ? 10_800
          : hours <= 360
            ? 21_600
            : hours <= 720
              ? 43_200
              : hours <= 2_160
                ? 86_400
                : hours <= 4_320
                  ? 172_800
                  : 604_800
  return statsPresentationBucket(spanMs, requested)
}

function tokenTotal(row: TokenStats): number | null {
  // 管理输入已扣除缓存读取；缓存分项不再加回输入与输出的合计。
  if (row.total_input_tokens == null && row.total_output_tokens == null) return null
  return (row.total_input_tokens ?? 0) + (row.total_output_tokens ?? 0)
}

/**
 * 严格展开所选窗口 [startMs, endMs) 的柱状图时间桶：缺失桶按 0 补齐，有行但输入输出均未上报的桶保持 null（未知），
 * 不包含窗口之外的桶；同一本地时刻（如夏令时回拨）以 epoch `start` 区分而不合并。
 */
export function buildTokenActivityChart(
  rows: readonly TokenStats[],
  opts: { startMs: number; endMs: number; bucketMs: number },
): TokenActivityPoint[] {
  const { startMs, endMs, bucketMs } = opts
  if (!(endMs > startMs) || !(bucketMs > 0) || !Number.isFinite(bucketMs)) return []

  const byStart = new Map<number, TokenStats>()
  for (const row of rows) byStart.set(row.bucket_start, row)

  const points: TokenActivityPoint[] = []
  for (let start = startMs; start < endMs; start += bucketMs) {
    const row = byStart.get(start)
    if (row) {
      points.push({
        start,
        bucket: new Date(start),
        input: row.total_input_tokens,
        output: row.total_output_tokens,
        total: tokenTotal(row),
        cacheRead: row.total_cache_read_tokens,
        cacheWrite: row.total_cache_write_tokens,
      })
    } else {
      points.push({ start, bucket: new Date(start), input: 0, output: 0, total: 0, cacheRead: null, cacheWrite: null })
    }
  }
  return points
}

export type TokenCategoryKey = 'input' | 'output' | 'cache-read' | 'cache-write'

/** 环形图的一个分项；`slot` 固定其颜色与补间位置。 */
export interface DonutSlice {
  key: string
  label: string
  value: number
  /** 固定槽位；补间按槽位对齐，同一分项在数据切换前后应落在同一槽位。 */
  slot: number
}

export interface TokenCategoryValue {
  key: TokenCategoryKey
  value: number
}

/**
 * 汇总多条模型或时段记录的 Token 构成：某分项全部未上报（null/undefined）时保持 null，
 * 至少一条上报时对已知值求和，与后端统计聚合口径一致。
 */
export function sumTokenBreakdown(items: readonly Partial<TokenTotals>[]): TokenTotals {
  const sumField = (key: keyof TokenTotals): number | null => {
    let total = 0
    let known = false
    for (const item of items) {
      const value = item[key]
      if (value != null) {
        total += value
        known = true
      }
    }
    return known ? total : null
  }
  return {
    total_input_tokens: sumField('total_input_tokens'),
    total_output_tokens: sumField('total_output_tokens'),
    total_cache_read_tokens: sumField('total_cache_read_tokens'),
    total_cache_write_tokens: sumField('total_cache_write_tokens'),
  }
}

/**
 * Token 构成的四个分项，顺序固定。未上报（null）的分项不出现，避免把“未报告”画成 0%。
 * 总览、活动图单桶与模型明细都使用同一组 total_* 字段。
 */
export function tokenBreakdown(totals: Partial<TokenTotals>): TokenCategoryValue[] {
  const categories: [TokenCategoryKey, number | null | undefined][] = [
    ['input', totals.total_input_tokens],
    ['output', totals.total_output_tokens],
    ['cache-read', totals.total_cache_read_tokens],
    ['cache-write', totals.total_cache_write_tokens],
  ]
  return categories.flatMap(([key, value]) => (value == null ? [] : [{ key, value }]))
}

export interface HoverWindows {
  /** 悬停时段自身，用于 Token 构成与模型占比。 */
  period: StatsWindow
  /** 与所选窗口等长、止于悬停时段终点的区间，用于延迟与成功率。 */
  view: StatsWindow
}

/**
 * 悬停的活动时段对应的两个查询区间。末桶可能越过所选窗口终点，所以时段终点向内收；
 * 区间起点必须为正，否则无法作为合法查询窗口，此时不提供悬停区间。
 */
export function hoverWindows(base: StatsWindow, cellStart: number, bucketMs: number): HoverWindows | null {
  const end_at = Math.min(cellStart + bucketMs, base.end_at)
  if (!(end_at > cellStart)) return null
  const start_at = end_at - (base.end_at - base.start_at)
  if (!(start_at > 0)) return null
  return { period: { start_at: cellStart, end_at }, view: { start_at, end_at } }
}
