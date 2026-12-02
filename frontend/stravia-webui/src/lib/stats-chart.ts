import type { StatsOverview, StatsSeries, StatsWindow } from '#lib/types.js'

type LatencyStats = Pick<StatsSeries, 'bucket_start' | 'avg_first_token_ms' | 'avg_output_tps'>
type TokenStats = Pick<
  StatsSeries,
  'bucket_start' | 'total_input_tokens' | 'total_output_tokens' | 'total_cache_read_tokens' | 'total_cache_write_tokens'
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

export interface ActivityCell {
  /** Bucket 起点的真实 epoch ms；不按本地墙面时间重新对齐。 */
  start: number
  /** null 表示该时段有请求但 Token 用量未知；无请求为 0。 */
  tokens: number | null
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

/** 每列的目标跨度；列只包含完整粒度的 bucket，不以本地日历定义身份。 */
function activityColumnMs(bucketMs: number): number {
  if (bucketMs >= DAY_MS) return 7 * DAY_MS
  if (bucketMs >= 6 * HOUR_MS) return DAY_MS
  if (bucketMs >= HOUR_MS) return 6 * HOUR_MS
  return HOUR_MS
}

/** 后端 stats series 的 UTC 基准桶；start_at 必须为正且落在基准边界上。 */
const STATS_BASE_BUCKET_MS = 900_000
/** 单图桶上限：与后端 series 的 512 呈现桶上限一致。 */
const MAX_ACTIVITY_BUCKETS = 512
/** gap-1：方格之间的间距。 */
const ACTIVITY_GAP_PX = 4
/** 容器内边距（py-2=16）与列标签、图例（≈38）的预留像素，cellPx 不得侵占。 */
const ACTIVITY_VERTICAL_OVERHEAD_PX = 54
/** 方格可读的最小与最大边长。 */
const MIN_CELL_PX = 10
const MAX_CELL_PX = 24
/** 最早可查询的 15m 对齐边界；向左补历史时 clamp 到此，避免越界或错位起点。 */
const EARLIEST_ALIGNED_START_MS = STATS_BASE_BUCKET_MS

export interface ActivityPlan {
  /** 查询起点（含）；已向左扩展成整列，且落在有效 15m 边界上。 */
  startMs: number
  /** 查询终点（不含）；严格等于所选窗口终点。 */
  endMs: number
  /** 单图统一粒度；通常保持入参粒度，所选范围放不下时按 15min 整数倍合并。 */
  bucketMs: number
  /** 方格边长；同图一致。 */
  cellPx: number
  /** 可视宽度可容纳的列数（受 512 桶上限约束）。 */
  colCount: number
  /** 满列行数，与当前粒度一致。 */
  rowCount: number
}

/**
 * 计算 Token 活动图的真实查询范围与渲染尺寸；纯函数，不发请求。
 *
 * 结束严格等于所选 endMs；粒度通常保持入参值，只有所选范围在可视宽度内放不下时
 * 才按 15min 整数倍逐步合桶（含 512 桶上限），保证完整覆盖所选范围而不截断。
 * 起点由结束点向左扩展整列以填满可视宽度，必要时 clamp 到最早有效的 15m 边界。
 * 返回值可直接用于 stats series 查询与 buildActivityGrid。
 */
export function planActivityGrid(opts: {
  startMs: number
  endMs: number
  bucketMs: number
  widthPx: number
  heightPx: number
}): ActivityPlan {
  const endMs = opts.endMs
  const spanMs = endMs - opts.startMs
  const inputBucketMs = Number.isFinite(opts.bucketMs) && opts.bucketMs > 0 ? opts.bucketMs : STATS_BASE_BUCKET_MS
  let bucketMs = Math.ceil(inputBucketMs / STATS_BASE_BUCKET_MS) * STATS_BASE_BUCKET_MS

  // 正跨度有限；粒度每次翻倍，最终一个桶即可覆盖，循环必然终止。
  for (;;) {
    const rowCount = Math.max(1, Math.ceil(activityColumnMs(bucketMs) / bucketMs))
    // 高度预算：扣除容器内边距、列标签与图例预留，再减去行间间距。
    const usableHeight = opts.heightPx - ACTIVITY_VERTICAL_OVERHEAD_PX - (rowCount - 1) * ACTIVITY_GAP_PX
    const cellPx =
      opts.heightPx > 0 && usableHeight > 0
        ? Math.max(MIN_CELL_PX, Math.min(MAX_CELL_PX, Math.floor(usableHeight / rowCount)))
        : MIN_CELL_PX
    // 可视宽度可容纳的整列数：colCount * cellPx + (colCount - 1) * gap <= widthPx。
    let colCount =
      opts.widthPx > 0 ? Math.max(1, Math.floor((opts.widthPx + ACTIVITY_GAP_PX) / (cellPx + ACTIVITY_GAP_PX))) : 1
    // 512 桶上限装不满整列时缩减列数，避免横向溢出与越界查询。
    if (colCount * rowCount > MAX_ACTIVITY_BUCKETS) {
      colCount = Math.max(1, Math.floor(MAX_ACTIVITY_BUCKETS / rowCount))
    }
    const neededBuckets = Math.ceil(spanMs / bucketMs)
    if (neededBuckets <= colCount * rowCount || bucketMs >= spanMs) {
      const startMs = Math.max(EARLIEST_ALIGNED_START_MS, endMs - colCount * rowCount * bucketMs)
      return { startMs, endMs, bucketMs, cellPx, colCount, rowCount }
    }
    // 合并相邻 bucket；翻倍保持 15min 倍数且保证收敛（spanMs/bucketMs 递减至 1）。
    bucketMs *= 2
  }
}

function tokenTotal(row: TokenStats): number | null {
  // 管理输入已扣除缓存读取；缓存分项不再加回输入与输出的合计。
  if (row.total_input_tokens == null && row.total_output_tokens == null) return null
  return (row.total_input_tokens ?? 0) + (row.total_output_tokens ?? 0)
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
 * Token 构成的四个分项，顺序固定。未上报（null）的分项不出现，避免把“未报告”画成 0%。
 * 总览与活动图的单个桶都是同一组 total_* 字段。
 */
export function tokenBreakdown(
  totals: Pick<
    TokenStats,
    'total_input_tokens' | 'total_output_tokens' | 'total_cache_read_tokens' | 'total_cache_write_tokens'
  >,
): TokenCategoryValue[] {
  const categories: [TokenCategoryKey, number | null][] = [
    ['input', totals.total_input_tokens],
    ['output', totals.total_output_tokens],
    ['cache-read', totals.total_cache_read_tokens],
    ['cache-write', totals.total_cache_write_tokens],
  ]
  return categories.flatMap(([key, value]) => (value == null ? [] : [{ key, value }]))
}

export interface HoverWindows {
  /** 悬停格自身的时段，用于 Token 构成与模型占比。 */
  period: StatsWindow
  /** 与所选窗口等长、止于悬停格终点的区间，用于延迟与成功率。 */
  view: StatsWindow
}

/**
 * 悬停的活动格对应的两个查询区间。最后一格可能越过所选窗口终点，所以时段终点向内收；
 * 区间起点必须为正，否则无法作为合法查询窗口，此时不提供悬停区间。
 */
export function hoverWindows(base: StatsWindow, cellStart: number, bucketMs: number): HoverWindows | null {
  const end_at = Math.min(cellStart + bucketMs, base.end_at)
  if (!(end_at > cellStart)) return null
  const start_at = end_at - (base.end_at - base.start_at)
  if (!(start_at > 0)) return null
  return { period: { start_at: cellStart, end_at }, view: { start_at, end_at } }
}

/**
 * 展开绝对窗口 [startMs, endMs)：无数据的 bucket 占位，但不补窗口之外的边缘格。
 * 时间从选定起点自上而下再向右流动；本地标签重复不会合并 bucket。
 * 调用方选择有效 bucketMs，使整个窗口不超过 512 个 bucket。
 */
export function buildActivityGrid(
  rows: readonly TokenStats[],
  opts: { startMs: number; endMs: number; bucketMs: number },
): ActivityGridModel {
  const { startMs, endMs, bucketMs } = opts
  const totals = new Map<number, number | null>()
  for (const row of rows) totals.set(row.bucket_start, tokenTotal(row))

  // Even grains that do not divide an hour/day/week use distinct integer positions.
  const rowsPerColumn = Math.max(1, Math.ceil(activityColumnMs(bucketMs) / bucketMs))
  const colStarts: number[] = []
  const rawCells: Omit<ActivityCell, 'intensity'>[] = []
  let rowCount = 0
  for (let start = startMs, index = 0; start < endMs; start += bucketMs, index++) {
    const col = Math.floor(index / rowsPerColumn)
    const row = index % rowsPerColumn
    if (row === 0) colStarts.push(start)
    rowCount = Math.max(rowCount, row + 1)
    const tokens = totals.has(start) ? totals.get(start)! : 0
    rawCells.push({ start, tokens, col, row })
  }

  const intensities = activityIntensities(rawCells.map((cell) => cell.tokens))
  const cells = rawCells.map((cell): ActivityCell => ({
    ...cell,
    intensity: cell.tokens ? (intensities.get(cell.tokens) ?? null) : null,
  }))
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
