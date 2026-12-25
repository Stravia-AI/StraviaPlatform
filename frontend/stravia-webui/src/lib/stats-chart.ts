import { statsPresentationBucket } from '#lib/stats-window.js'
import type { ProjectStats, StatsOverview, StatsSeries } from '#lib/types.js'

type LatencyStats = Pick<StatsSeries, 'bucket_start' | 'avg_first_token_ms' | 'avg_output_tps'>
type TokenStats = Pick<
  StatsSeries,
  | 'bucket_start'
  | 'request_count'
  | 'total_input_tokens'
  | 'total_output_tokens'
  | 'total_cache_read_tokens'
  | 'total_cache_write_tokens'
>

const HOUR_MS = 3_600_000
const DAY_MS = 86_400_000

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

/**
 * 为延迟/速度与成功率趋势折线选择与所选窗口跨度匹配的可读桶粒度（秒，恒为 900s 倍数且全窗 ≤ 512 桶）。
 * 常见预设落在 24–52 个桶，避免长窗口塞入数百个高频抖动小时桶。
 */
export function seriesBucketSeconds(spanMs: number): number {
  if (!(spanMs > 0) || !Number.isFinite(spanMs)) return 3_600
  const hours = spanMs / HOUR_MS
  const requested =
    hours <= 24
      ? 3_600
      : hours <= 72
        ? 10_800
        : hours <= 168
          ? 21_600
          : hours <= 360
            ? 43_200
            : hours <= 720
              ? 86_400
              : hours <= 2_160
                ? 259_200
                : hours <= 4_320
                  ? 432_000
                  : 604_800
  return statsPresentationBucket(spanMs, requested)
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
  /** 只在恢复记录部分可用时给出一次通过率的上下界，不用估计值代替实测值。 */
  firstPassRange?: readonly [number, number]
  /** 部分覆盖时自动恢复的次数上限；下限是已确认的 recoveredRequests。 */
  maxRecoveredRequests?: number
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

/** 窗口使用与单桶相同的请求成功率口径，分母与覆盖范围取自概览。 */
export interface AvailabilitySummary extends Pick<AvailabilityRates, 'final' | 'firstPass' | 'firstPassRange'> {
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
 * 恢复记录不全时，未判定的成功请求可能全部依赖恢复，也可能全部一次通过。
 */
function availabilityRates(counts: AvailabilityCounts): AvailabilityRates {
  const total = counts.terminalRequests
  const known = counts.recoveryKnownRequests
  const successful = total - counts.failedRequests
  const maxPassed = successful - counts.recoveredRequests
  const complete = total > 0 && known === total
  const rates: AvailabilityRates = {
    final: total > 0 ? successful / total : null,
    firstPass: complete ? maxPassed / total : null,
    recoveryGainPoints: complete ? (counts.recoveredRequests / total) * 100 : null,
  }
  if (known > 0 && known < total) {
    // 旧桶可能连失败请求都没有恢复判定；未判定的成功数不能超过尚未归类的成功数。
    const minPassed = Math.max(0, maxPassed - (total - known))
    rates.firstPassRange = [minPassed / total, maxPassed / total]
    rates.maxRecoveredRequests = successful - minPassed
  }
  return rates
}

/**
 * 窗口聚合取概览的总量相除；概览与折线同一窗口，但聚合不经过桶边界。
 * 没有已终结请求时请求成功率未知；部分覆盖时仅提供一次通过率范围。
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
  const { final, firstPass, firstPassRange } = availabilityRates(counts)
  const upstreamAttemptSuccess =
    counts.upstreamRequests > 0 ? (counts.upstreamRequests - counts.upstreamErrors) / counts.upstreamRequests : null
  return { final, firstPass, firstPassRange, upstreamAttemptSuccess }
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
  x0: number
  y0: number
  cx1: number
  cy1: number
  cx2: number
  cy2: number
  x1: number
  y1: number
}

function blend2(a: number, b: number, wa: number, wb: number): number {
  return a === b ? a : (wa * a + wb * b) / (wa + wb)
}

function blend3(a: number, b: number, c: number): number {
  return a === b && b === c ? a : (a + 4 * b + c) / 6
}

/**
 * 端点三重钳制均匀三次 B 样条转分段三次贝塞尔段。
 * 控制序列 Q = [P0, P0, P0, P1, ..., Pn-1, Pn-1, Pn-1]；每个四元组 (A, B, C, D) 的控制点
 * 均为非负凸组合，因此天然 C² 连续、绝不过冲 [min(y), max(y)]、精确落于起终点、共线保直，
 * 且在 x 递增时保持严格单调不回折。
 */
function smoothCubicSegments(points: readonly ChartXYPoint[]): CubicSegment[] {
  const n = points.length
  if (n < 3) return []

  const at = (index: number): ChartXYPoint => {
    if (index <= 2) return points[0]
    if (index >= n + 1) return points[n - 1]
    return points[index - 2]
  }

  const segments: CubicSegment[] = []
  let prevX = points[0].x
  let prevY = points[0].y

  for (let i = 0; i <= n; i += 1) {
    const b = at(i + 1)
    const c = at(i + 2)
    const d = at(i + 3)
    const cx1 = blend2(b.x, c.x, 2, 1)
    const cy1 = blend2(b.y, c.y, 2, 1)
    const cx2 = blend2(b.x, c.x, 1, 2)
    const cy2 = blend2(b.y, c.y, 1, 2)
    const x1 = i === n ? points[n - 1].x : blend3(b.x, c.x, d.x)
    const y1 = i === n ? points[n - 1].y : blend3(b.y, c.y, d.y)
    segments.push({ x0: prevX, y0: prevY, cx1, cy1, cx2, cy2, x1, y1 })
    prevX = x1
    prevY = y1
  }

  return segments
}

function evalCubic(p0: number, p1: number, p2: number, p3: number, t: number): number {
  const u = 1 - t
  return u * u * u * p0 + 3 * u * u * t * p1 + 3 * u * t * t * p2 + t * t * t * p3
}

function fmtCoord(value: number): string {
  return Number.isFinite(value) ? Number(value.toFixed(2)).toString() : '0'
}

/**
 * 将有效实测点序列渲染为连续平滑的保界 C² 三次 B 样条 SVG 路径（不过冲、不断线）。
 * 少于 2 个有效点返回空串，由调用方用散点呈现单点。
 */
export function smoothCubicPath(points: readonly ChartXYPoint[]): string {
  if (points.length < 2) return ''
  if (points.length === 2) {
    return `M${fmtCoord(points[0].x)},${fmtCoord(points[0].y)}L${fmtCoord(points[1].x)},${fmtCoord(points[1].y)}`
  }
  const segments = smoothCubicSegments(points)
  let path = `M${fmtCoord(points[0].x)},${fmtCoord(points[0].y)}`
  for (const s of segments) {
    path += `C${fmtCoord(s.cx1)},${fmtCoord(s.cy1)},${fmtCoord(s.cx2)},${fmtCoord(s.cy2)},${fmtCoord(s.x1)},${fmtCoord(s.y1)}`
  }
  return path
}

/**
 * 在平滑三次曲线下方生成闭合到基线 `baselineY` 的面积填充路径。
 */
export function smoothCubicAreaPath(points: readonly ChartXYPoint[], baselineY: number): string {
  const line = smoothCubicPath(points)
  if (!line) return ''
  const first = points[0]
  const last = points[points.length - 1]
  return `${line}L${fmtCoord(last.x)},${fmtCoord(baselineY)}L${fmtCoord(first.x)},${fmtCoord(baselineY)}Z`
}

/**
 * 生成两条保界 C² 平滑曲线之间的闭合填充带路径，上下边界共享相同横坐标与非负基函数，绝不交叉。
 */
export function smoothCubicBandPath(points: readonly ChartBandPoint[]): string {
  if (points.length < 2) return ''
  const upperPoints = points.map((p) => ({ x: p.x, y: p.yUpper }))
  const lowerPoints = points.map((p) => ({ x: p.x, y: p.yLower }))

  let path = `M${fmtCoord(upperPoints[0].x)},${fmtCoord(upperPoints[0].y)}`
  if (points.length === 2) {
    path += `L${fmtCoord(upperPoints[1].x)},${fmtCoord(upperPoints[1].y)}`
    path += `L${fmtCoord(lowerPoints[1].x)},${fmtCoord(lowerPoints[1].y)}`
    path += `L${fmtCoord(lowerPoints[0].x)},${fmtCoord(lowerPoints[0].y)}Z`
    return path
  }

  const upperSegments = smoothCubicSegments(upperPoints)
  const lowerSegments = smoothCubicSegments(lowerPoints)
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

/**
 * 在平滑三次曲线上按横坐标 `targetX` 采样纵坐标，使悬停或键盘高亮圆点严丝合缝贴合曲线。
 * 0 点返回 null；1 点返回该点 y；2 点线性插值；3+ 点在覆盖 `targetX` 的三次贝塞尔段上二分求解 t。
 */
export function sampleSmoothCubicY(points: readonly ChartXYPoint[], targetX: number): number | null {
  const n = points.length
  if (n === 0 || !Number.isFinite(targetX)) return null
  if (n === 1) return Number.isFinite(points[0].y) ? points[0].y : null

  const first = points[0]
  const last = points[n - 1]
  if (targetX <= first.x) return first.y
  if (targetX >= last.x) return last.y

  if (n === 2) {
    const dx = last.x - first.x
    if (dx === 0) return first.y
    return first.y + ((last.y - first.y) * (targetX - first.x)) / dx
  }

  const segments = smoothCubicSegments(points)
  let segment = segments[segments.length - 1]
  for (const candidate of segments) {
    if (targetX <= candidate.x1) {
      segment = candidate
      break
    }
  }

  if (targetX <= segment.x0) return segment.y0
  if (targetX >= segment.x1) return segment.y1
  if (segment.x1 === segment.x0) return segment.y0

  let lo = 0
  let hi = 1
  for (let iter = 0; iter < 32; iter += 1) {
    const mid = (lo + hi) * 0.5
    if (evalCubic(segment.x0, segment.cx1, segment.cx2, segment.x1, mid) < targetX) lo = mid
    else hi = mid
  }
  return evalCubic(segment.y0, segment.cy1, segment.cy2, segment.y1, (lo + hi) * 0.5)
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

/**
 * 按格式化后的刻度标签估算纵轴所需最小宽度（单位 px，以 16px 根字号为基准，
 * 供图表左右留白与活动条形图列宽共用）。
 *
 * 区分等宽字体（`mono: true`，如 `font-technical` / IBM Plex Mono / SF Mono）与比例字体
 * （如 IBM Plex Sans / 中文无衬线），并保留跨平台字体回退与 CJK hinting 余量，同时通过
 * `maxWidthPx` 约束极端超长标签不压垮窄屏绘图区。
 */
export function estimateAxisLabelWidthPx(
  labels: readonly string[],
  opts?: { minWidthPx?: number; maxWidthPx?: number; gapPx?: number; fontSizePx?: number; mono?: boolean },
): number {
  const minWidthPx = opts?.minWidthPx ?? 44
  const maxWidthPx = Math.max(minWidthPx, opts?.maxWidthPx ?? 104)
  const gapPx = opts?.gapPx ?? 12
  const fontSizePx = opts?.fontSizePx ?? 12
  const mono = opts?.mono ?? false
  let widestTextPx = 0
  for (const label of labels) {
    let units = 0
    for (const ch of label) {
      if (ch.charCodeAt(0) > 0x7f) {
        // CJK 全角字符及全角标点：预留 1.08em 覆盖 PingFang SC / YaHei / hinting 差异。
        units += 1.08
      } else if (mono) {
        // 等宽字体（IBM Plex Mono 0.60em、SF Mono ~0.625em）：含标点/空格在内所有 ASCII 等宽。
        units += 0.64
      } else if (ch === '.' || ch === ',' || ch === ':' || ch === ' ') {
        units += 0.36
      } else if (ch === '%') {
        // IBM Plex Sans `%` 实测 ~0.927em。
        units += 0.96
      } else if (ch === 'M' || ch === 'W' || ch === 'm' || ch === 'w') {
        // IBM Plex Sans `M`/`W` 实测 ~0.812em+。
        units += 0.86
      } else if (ch === '-' || ch === '+' || ch === '/') {
        units += 0.48
      } else {
        units += 0.66
      }
    }
    const textPx = units * fontSizePx
    if (textPx > widestTextPx) widestTextPx = textPx
  }
  const desired = Math.max(minWidthPx, Math.ceil(widestTextPx + gapPx))
  return Math.min(maxWidthPx, desired)
}

export interface ChartAxisScale {
  domain: [number, number]
  ticks: number[]
}

function cleanAxisNumber(value: number): number {
  const rounded = Number(value.toPrecision(12))
  return rounded === 0 ? 0 : rounded
}

function niceStep(roughStep: number): number {
  if (!(roughStep > 0) || !Number.isFinite(roughStep)) return 1
  const cleanRough = cleanAxisNumber(roughStep)
  const exponent = Math.floor(Math.log10(cleanRough))
  const magnitude = 10 ** exponent
  const fraction = cleanAxisNumber(cleanRough / magnitude)
  const niceFraction = fraction <= 1 ? 1 : fraction <= 2 ? 2 : fraction <= 2.5 ? 2.5 : fraction <= 5 ? 5 : 10
  return cleanAxisNumber(niceFraction * magnitude)
}

/**
 * 为紧凑折线图或条形图计算自适应纵轴范围与等距干净刻度（1 / 2 / 2.5 / 5 × 10^k）。
 * 折线图默认按实测极值留白收紧，放大微小业务波动；条形图传 `anchorZero: true` 锚定零基线。
 */
export function computeMetricAxis(
  values: readonly (number | null | undefined)[],
  opts?: { targetIntervals?: number; anchorZero?: boolean },
): ChartAxisScale {
  let min = Number.POSITIVE_INFINITY
  let max = Number.NEGATIVE_INFINITY
  for (const value of values) {
    if (typeof value !== 'number' || !Number.isFinite(value)) continue
    if (value < min) min = value
    if (value > max) max = value
  }
  if (!Number.isFinite(max) || max <= 0) return { domain: [0, 1], ticks: [0, 0.5, 1] }

  const targetIntervals = Math.max(1, Math.round(opts?.targetIntervals ?? 2))
  const anchorZero = Boolean(opts?.anchorZero)
  const span = max - min
  const pad = span > 0 ? Math.max(span * 0.25, ((min + max) / 2) * 0.015) : Math.max(max * 0.15, 0.05)
  const rawLo = anchorZero ? 0 : Math.max(0, min - pad)
  const rawHi = anchorZero ? max : max + pad

  const step = niceStep((rawHi - rawLo) / targetIntervals)
  const loSteps = anchorZero ? 0 : Math.max(0, Math.floor(cleanAxisNumber(rawLo / step)))
  const hiSteps = Math.max(loSteps + 1, Math.ceil(cleanAxisNumber(rawHi / step)))
  const lo = cleanAxisNumber(loSteps * step)
  const hi = cleanAxisNumber(hiSteps * step)
  const ticks: number[] = []
  for (let i = loSteps; i <= hiSteps; i += 1) {
    ticks.push(cleanAxisNumber(i * step))
  }
  return { domain: [lo, hi], ticks }
}

/**
 * 为成功率折线图计算自适应纵轴：顶部恒定锁定 100%，底部按整数百分比阶梯收紧并保留呼吸空间。
 */
export function computeAvailabilityAxis(
  points: readonly AvailabilityChartPoint[],
  mode: AvailabilityMode,
): ChartAxisScale {
  let min = Number.POSITIVE_INFINITY
  for (const point of points) {
    if (mode === 'upstream') {
      const value = point.upstreamAttemptSuccess
      if (value != null && Number.isFinite(value) && value < min) min = value
    } else {
      if (point.final != null && Number.isFinite(point.final) && point.final < min) min = point.final
      const firstPass = point.firstPass ?? point.firstPassRange?.[0]
      if (firstPass != null && Number.isFinite(firstPass) && firstPass < min) min = firstPass
    }
  }
  if (!Number.isFinite(min)) return { domain: [0, 1], ticks: [0, 0.5, 1] }
  if (min >= 0.985) return { domain: [0.98, 1], ticks: [0.98, 0.99, 1] }
  if (min >= 0.965) return { domain: [0.96, 1], ticks: [0.96, 0.98, 1] }
  if (min >= 0.92) return { domain: [0.9, 1], ticks: [0.9, 0.95, 1] }
  if (min >= 0.82) return { domain: [0.8, 1], ticks: [0.8, 0.9, 1] }
  if (min >= 0.65) return { domain: [0.6, 1], ticks: [0.6, 0.8, 1] }
  if (min >= 0.45) return { domain: [0.4, 1], ticks: [0.4, 0.7, 1] }
  return { domain: [0, 1], ticks: [0, 0.5, 1] }
}

/** 管理统计的含缓存读数；缺桶为零，未报告的分项为 null。 */
export interface TokenUsage {
  input: number | null
  output: number | null
  tokens: number | null
}

/** 柱状图与热力图共用同一时段的读数和相对强度。 */
export interface ActivityCell extends TokenUsage {
  /** Bucket 起点的真实 epoch ms；不按本地墙面时间重新对齐。 */
  start: number
  /** 活跃格在全图用量中的相对强度 0–1（名次，不是线性比例）；无用量或用量未知为 null。 */
  intensity: number | null
  col: number
  row: number
}

export interface ActivityGridModel {
  cells: ActivityCell[]
  /** 每列首个 bucket 的真实时刻，用于本地化列标签。 */
  colStarts: number[]
  colCount: number
  rowCount: number
  bucketMs: number
}

/**
 * 每列候选行数（首位为规范行数）；供 planActivityGrid 择优铺满容器与 buildActivityGrid 默认值共用。
 * 保证热力矩阵始终为 4–7 行，不在多年度等长跨度下退化成单行条。
 */
function activityCandidateRows(bucketMs: number): readonly number[] {
  if (bucketMs < HOUR_MS / 2) return [4, 6] // 15m -> 默认 1h/列，宽屏 3d 可用 1.5h/列
  if (bucketMs < HOUR_MS) return [6, 4] // 30m -> 默认 3h/列，1600px 3d 可用 2h/列
  if (bucketMs < 2 * HOUR_MS) return [6, 4] // 1h -> 6h/4h 列
  if (bucketMs < 3 * HOUR_MS) return [6, 4] // 2h -> 12h/8h 列
  if (bucketMs < 4 * HOUR_MS) return [4, 6] // 3h -> 12h/18h 列
  if (bucketMs < 6 * HOUR_MS) return [6] // 4h -> 1d/列
  if (bucketMs < 8 * HOUR_MS) return [6, 4] // 6h -> 36h/1d 列（90d 宽屏 60×6 铺满）
  if (bucketMs < 12 * HOUR_MS) return [6] // 8h -> 2d/列（90d 1600/1920px 45×6 铺满）
  if (bucketMs < DAY_MS) return [6, 4] // 12h -> 3d/2d 列
  if (bucketMs < 2 * DAY_MS) return [7] // 1d -> 7d/列
  return [6, 4] // ≥ 2d -> 6/4 行/列
}

/** 后端 stats series 的 UTC 基准桶；bucket 必须为正的 900s 整数倍。 */
const STATS_BASE_BUCKET_MS = 900_000
/** 单图桶上限：与后端 series 的 512 呈现桶上限一致。 */
const MAX_ACTIVITY_BUCKETS = 512
/** 短窗口自动切为条形图的桶数阈值：对应 ≤ 12h 原始 15m 桶，覆盖 Last 6h 与短自定义范围。 */
const ACTIVITY_BAR_MAX_BUCKETS = 48
/** 热力图合桶后退化到 ≤ 24 个桶时自动切为条形图，避免稀疏小块与大片留白。 */
const ACTIVITY_FALLBACK_BAR_MAX_BUCKETS = 24
/** 首个规范行数铺满容器宽度的采纳阈值；未达标时在候选行数中取铺满宽度最大者。 */
const ACTIVITY_GRID_FILL_THRESHOLD = 0.8
/** 条形图默认最小左侧 Y 轴占用像素（用于热力图/条形图切换前的宽度估算，渲染期按刻度标签动态扩宽）与每根柱的最小可读槽宽。 */
const ACTIVITY_BAR_AXIS_WIDTH_PX = 44
const MIN_BAR_PITCH_PX = 6
/** gap-1：方格之间的间距。 */
const ACTIVITY_GAP_PX = 4
/** 容器内边距（py-2=16）与底部列标签（mt-1.5+leading-3=18）的预留像素（含 2px 余量）；图例位于标题栏，不占图面高度。 */
const ACTIVITY_VERTICAL_OVERHEAD_PX = 36
/** 方格可读的最小与最大边长；上限 22px 让 24h 4 行矩阵在桌面 6:6 栏宽下铺满而不超出 160px 容器高度。 */
const MIN_CELL_PX = 10
const MAX_CELL_PX = 22
/** 合桶时的干净日历粒度阶梯（均为 900s 整数倍）；超过 7 天后按 2 倍递进。 */
const ACTIVITY_BUCKET_LADDER = [
  900_000,
  1_800_000,
  3_600_000,
  7_200_000,
  10_800_000,
  14_400_000,
  21_600_000,
  28_800_000,
  43_200_000,
  86_400_000,
  2 * DAY_MS,
  3 * DAY_MS,
  7 * DAY_MS,
] as const

function nextActivityBucketMs(bucketMs: number): number {
  for (const candidate of ACTIVITY_BUCKET_LADDER) {
    if (candidate > bucketMs) return candidate
  }
  return bucketMs * 2
}

export type ActivityMode = 'grid' | 'bar'

export interface ActivityPlan {
  /** 查询起点（含）；严格等于所选窗口起点，绝不向左补历史。 */
  startMs: number
  /** 查询终点（不含）；严格等于所选窗口终点。 */
  endMs: number
  /** 单图统一粒度；从基准粒度（或入参下限）沿日历阶梯（900s 整数倍）选择当前容器与 512 桶上限下能放下的最细粒度。 */
  bucketMs: number
  /** 方格边长；热力图同图一致，同时受容器高度与宽度约束；条形图固定为最小边长占位。 */
  cellPx: number
  /** 所选窗口在当前粒度下的实际列数（条形图等于总桶数）。 */
  colCount: number
  /** 所选窗口在当前粒度下的实际行数（热力图满列为 4–7 行，条形图固定为 1）。 */
  rowCount: number
  /** 视图模式：短窗口或桶过少时自动切换为铺满宽度的条形图，其余使用热力矩阵。 */
  mode: ActivityMode
}

function planActivityBars(
  startMs: number,
  endMs: number,
  spanMs: number,
  startBucketMs: number,
  widthPx: number,
): ActivityPlan {
  let bucketMs = startBucketMs
  const usableBarWidth = widthPx > 0 ? Math.max(0, widthPx - ACTIVITY_BAR_AXIS_WIDTH_PX) : Number.POSITIVE_INFINITY
  for (;;) {
    const needed = Math.max(1, Math.ceil(spanMs / bucketMs))
    if (
      (needed <= ACTIVITY_BAR_MAX_BUCKETS && (widthPx <= 0 || usableBarWidth / needed >= MIN_BAR_PITCH_PX)) ||
      bucketMs >= spanMs
    ) {
      return { startMs, endMs, bucketMs, cellPx: MIN_CELL_PX, colCount: needed, rowCount: 1, mode: 'bar' }
    }
    bucketMs = nextActivityBucketMs(bucketMs)
  }
}

/**
 * 计算 Token 活动图的真实查询范围与渲染尺寸；纯函数，不发请求。
 *
 * 严格锁定 [opts.startMs, opts.endMs)，绝不向左扩展到所选范围之前的历史。
 * 起始粒度下桶数 ≤ 48（如 ≤ 12h 的 15m 桶）直接以条形图铺满；其余沿干净日历阶梯（均为 900s 整数倍）
 * 搜索同时满足 ≤ 512 桶上限与正方形方格边长 ≥ 10px 的最细热力矩阵，并按候选行数择优铺满容器宽；
 * 若因极窄或极短退化到 ≤ 24 桶则自动切回条形图。返回值可直接用于 stats series 查询与 buildActivityGrid。
 */
export function planActivityGrid(opts: {
  startMs: number
  endMs: number
  bucketMs?: number
  widthPx: number
  heightPx: number
}): ActivityPlan {
  const { startMs, endMs } = opts
  const rawSpanMs = endMs - startMs
  const spanMs = Number.isFinite(rawSpanMs) ? Math.max(0, rawSpanMs) : 0
  const inputBucketMs =
    opts.bucketMs != null && Number.isFinite(opts.bucketMs) && opts.bucketMs > 0 ? opts.bucketMs : STATS_BASE_BUCKET_MS
  let bucketMs = Math.ceil(inputBucketMs / STATS_BASE_BUCKET_MS) * STATS_BASE_BUCKET_MS

  if (Math.max(1, Math.ceil(spanMs / bucketMs)) <= ACTIVITY_BAR_MAX_BUCKETS) {
    return planActivityBars(startMs, endMs, spanMs, bucketMs, opts.widthPx)
  }

  // 正跨度有限；粒度沿阶梯严格递增并在 7d 后翻倍，最终一个桶即可覆盖，循环必然终止。
  for (;;) {
    const needed = Math.max(1, Math.ceil(spanMs / bucketMs))
    if (needed <= ACTIVITY_FALLBACK_BAR_MAX_BUCKETS) {
      return planActivityBars(startMs, endMs, spanMs, bucketMs, opts.widthPx)
    }

    if (needed <= MAX_ACTIVITY_BUCKETS) {
      const candidates = activityCandidateRows(bucketMs)
      let best: { cellPx: number; colCount: number; rowCount: number; gridWidth: number } | null = null
      for (let index = 0; index < candidates.length; index += 1) {
        const rowsPerCol = candidates[index]
        const colCount = Math.ceil(needed / rowsPerCol)
        const rowCount = Math.min(rowsPerCol, needed)
        // 高度预算：扣除容器内边距与底部列标签预留，再减去行间间距。
        const usableHeight = opts.heightPx - ACTIVITY_VERTICAL_OVERHEAD_PX - (rowCount - 1) * ACTIVITY_GAP_PX
        const byHeight = opts.heightPx > 0 ? Math.floor(usableHeight / rowCount) : MIN_CELL_PX
        // 宽度预算：colCount * cellPx + (colCount - 1) * gap <= widthPx。
        const byWidth =
          opts.widthPx > 0 ? Math.floor((opts.widthPx + ACTIVITY_GAP_PX) / colCount) - ACTIVITY_GAP_PX : MIN_CELL_PX
        const cellPx = Math.min(MAX_CELL_PX, byHeight, byWidth)
        if (cellPx < MIN_CELL_PX) continue

        const gridWidth = colCount * cellPx + (colCount - 1) * ACTIVITY_GAP_PX
        if (index === 0 && (opts.widthPx <= 0 || gridWidth >= opts.widthPx * ACTIVITY_GRID_FILL_THRESHOLD)) {
          return { startMs, endMs, bucketMs, cellPx, colCount, rowCount, mode: 'grid' }
        }
        if (!best || gridWidth > best.gridWidth) {
          best = { cellPx, colCount, rowCount, gridWidth }
        }
      }
      if (best) {
        return {
          startMs,
          endMs,
          bucketMs,
          cellPx: best.cellPx,
          colCount: best.colCount,
          rowCount: best.rowCount,
          mode: 'grid',
        }
      }
    }

    if (bucketMs >= spanMs) {
      return planActivityBars(startMs, endMs, spanMs, bucketMs, opts.widthPx)
    }
    bucketMs = nextActivityBucketMs(bucketMs)
  }
}

export type TokenTotals = Pick<
  TokenStats,
  'total_input_tokens' | 'total_output_tokens' | 'total_cache_read_tokens' | 'total_cache_write_tokens'
>

type UsageStats = TokenTotals | Pick<ProjectStats, 'total_input_tokens' | 'total_output_tokens' | 'cache_read_tokens'>

/** 只用于管理统计：输入已扣除缓存读，仍包含缓存写；原始协议用量不经过这里。 */
export function totalInputTokens(row: UsageStats): number | null {
  if (row.total_input_tokens == null) return null
  const read = 'cache_read_tokens' in row ? row.cache_read_tokens : row.total_cache_read_tokens
  return row.total_input_tokens + (read ?? 0)
}

/** 管理输入已扣缓存读、仍含缓存写。单列缓存时只扣写；矛盾的上报不能截为零。 */
export function separateInputTokens(input: number | null | undefined, write: number | null | undefined): number | null {
  if (input == null || input < (write ?? 0)) return null
  return input - (write ?? 0)
}

function sumKnownTokens(input: number | null, output: number | null): number | null {
  return input == null && output == null ? null : (input ?? 0) + (output ?? 0)
}

/** 合计已报告的总输入和输出；输出已含推理，均未上报时返回 null。 */
export function tokenTotal(row: UsageStats): number | null {
  return sumKnownTokens(totalInputTokens(row), row.total_output_tokens)
}

const ZERO_USAGE: TokenUsage = { input: 0, output: 0, tokens: 0 }

/** 为汇总和时间点生成同口径读数。仅缺桶时传 undefined，不将未报告的用量补零。 */
export function tokenUsage(row: UsageStats | undefined): TokenUsage {
  if (!row) return ZERO_USAGE
  const input = totalInputTokens(row)
  const output = row.total_output_tokens
  return { input, output, tokens: sumKnownTokens(input, output) }
}

/**
 * 展开绝对窗口 [startMs, endMs)：无数据的 bucket 占位，但不补窗口之外的边缘格。
 * 时间从选定起点自上而下再向右流动；本地标签重复不会合并 bucket。
 * 调用方选择有效 bucketMs，使整个窗口不超过 512 个 bucket。
 */
export function buildActivityGrid(
  rows: readonly TokenStats[],
  opts: { startMs: number; endMs: number; bucketMs: number; rowCount?: number },
): ActivityGridModel {
  const { startMs, endMs, bucketMs } = opts
  const byStart = new Map<number, TokenStats>()
  for (const row of rows) {
    // 仅有订阅成本的补齐桶没有请求，和缺桶一样展示零用量。
    if (row.request_count > 0) byStart.set(row.bucket_start, row)
  }

  const rowsPerColumn =
    opts.rowCount != null && Number.isFinite(opts.rowCount) && opts.rowCount >= 1
      ? Math.floor(opts.rowCount)
      : activityCandidateRows(bucketMs)[0]
  const colStarts: number[] = []
  const cells: ActivityCell[] = []
  let rowCount = 0
  for (let start = startMs, index = 0; start < endMs; start += bucketMs, index++) {
    const col = Math.floor(index / rowsPerColumn)
    const row = index % rowsPerColumn
    if (row === 0) colStarts.push(start)
    rowCount = Math.max(rowCount, row + 1)
    cells.push({ start, ...tokenUsage(byStart.get(start)), col, row, intensity: null })
  }

  const intensities = activityIntensities(cells.map((cell) => cell.tokens))
  for (const cell of cells) {
    if (cell.tokens) cell.intensity = intensities.get(cell.tokens) ?? null
  }
  return { cells, colStarts, colCount: colStarts.length, rowCount, bucketMs }
}

/**
 * 把活跃格（用量为正）按用量名次映射到 0–1：最小为 0，最大为 1，其间按名次均匀分布；无用量与未知不入名次。
 * 不按峰值线性缩放：用量分布有长尾，少数峰值会把其余格子都压到接近 0，整张图看不出强弱。
 * 用量相同的格子必须同强度，并列取较低名次；峰值固定为 1，单个活跃格或全部相同时也是。
 * 强度只表示相对强弱，精确用量看提示。
 */
function activityIntensities(usage: readonly (number | null)[]): Map<number, number> {
  const active = usage.filter((tokens): tokens is number => tokens != null && tokens > 0).sort((a, b) => a - b)
  const peak = active.at(-1)
  const intensities = new Map<number, number>()
  active.forEach((tokens, rank) => {
    // 升序下同值首次出现的下标，恰为严格更小的格数；非峰值时至少有两个活跃格，除数不为 0。
    if (intensities.has(tokens)) return
    intensities.set(tokens, tokens === peak ? 1 : rank / (active.length - 1))
  })
  return intensities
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
 * 总览与模型明细都使用同一组 total_* 字段。
 */
export function tokenBreakdown(totals: Partial<TokenTotals>): TokenCategoryValue[] {
  const categories: [TokenCategoryKey, number | null | undefined][] = [
    ['input', separateInputTokens(totals.total_input_tokens, totals.total_cache_write_tokens)],
    ['output', totals.total_output_tokens],
    ['cache-read', totals.total_cache_read_tokens],
    ['cache-write', totals.total_cache_write_tokens],
  ]
  return categories.flatMap(([key, value]) => (value == null ? [] : [{ key, value }]))
}
