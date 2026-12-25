import { describe, expect, test } from 'bun:test'

import {
  buildActivityGrid,
  buildAvailabilityChart,
  buildAvailabilitySummary,
  buildLatencyChart,
  computeAvailabilityAxis,
  computeMetricAxis,
  estimateAxisLabelWidthPx,
  planActivityGrid,
  sampleSmoothCubicY,
  seriesBucketSeconds,
  smoothCubicAreaPath,
  smoothCubicBandPath,
  smoothCubicPath,
  sumTokenBreakdown,
  separateInputTokens,
  tokenBreakdown,
  tokenUsage,
} from '../src/lib/stats-chart'

const HOUR_MS = 3_600_000
const DAY_MS = 86_400_000
const QUARTER_MS = 900_000
const MAX_BUCKETS = 512

describe('latency chart', () => {
  test('missing latency points follow the requested coarse grain, not the base quarter hour', () => {
    const start = Date.UTC(2026, 8, 2, 18, 15)
    const points = buildLatencyChart(
      [
        { bucket_start: start, avg_first_token_ms: 0, avg_output_tps: null },
        { bucket_start: start + 8_100_000, avg_first_token_ms: null, avg_output_tps: 12 },
      ],
      2_700_000,
    )
    expect(points).toEqual([
      { bucket: new Date(start), firstToken: 0, outputTps: null },
      { bucket: new Date(start + 2_700_000), firstToken: null, outputTps: null },
      { bucket: new Date(start + 5_400_000), firstToken: null, outputTps: null },
      { bucket: new Date(start + 8_100_000), firstToken: null, outputTps: 12 },
    ])
  })
  test('breaks both series across buckets without requests', () => {
    const start = Date.UTC(2026, 8, 2, 18)
    const points = buildLatencyChart(
      [
        { bucket_start: start, avg_first_token_ms: 1_000, avg_output_tps: 50 },
        { bucket_start: start + 2 * HOUR_MS, avg_first_token_ms: 2_000, avg_output_tps: null },
        { bucket_start: start + 3 * HOUR_MS, avg_first_token_ms: null, avg_output_tps: 0 },
      ],
      HOUR_MS,
    )

    expect(points).toEqual([
      { bucket: new Date(start), firstToken: 1, outputTps: 50 },
      { bucket: new Date(start + HOUR_MS), firstToken: null, outputTps: null },
      { bucket: new Date(start + 2 * HOUR_MS), firstToken: 2, outputTps: null },
      { bucket: new Date(start + 3 * HOUR_MS), firstToken: null, outputTps: 0 },
    ])
  })

  test('keeps unique time coordinates when first and last buckets share a localized label', () => {
    // 跨日 24h 窗口返回 25 个小时桶，首尾同为 19:00；显示标签重名，
    // 但 x 坐标必须保持真实时刻，否则会折回左端画出斜线。
    const start = Date.UTC(2026, 8, 2, 19)
    const points = buildLatencyChart(
      Array.from({ length: 25 }, (_, i) => ({
        bucket_start: start + i * HOUR_MS,
        avg_first_token_ms: 1_000,
        avg_output_tps: 20,
      })),
      HOUR_MS,
    )

    expect(points).toHaveLength(25)
    expect(points[0].bucket.toISOString().slice(11, 16)).toBe('19:00')
    expect(points[24].bucket.toISOString().slice(11, 16)).toBe('19:00')
    const times = points.map((point) => point.bucket.getTime())
    expect(times).toEqual([...times].sort((a, b) => a - b))
    expect(new Set(times).size).toBe(times.length)
    expect(points.every((point) => point.bucket instanceof Date)).toBe(true)
  })
})

describe('availability chart', () => {
  const row = (
    bucket_start: number,
    counts: {
      terminal: number
      failed: number
      recovered: number
      known: number
      upstream: number
      upstreamErrors: number
    },
  ) => ({
    bucket_start,
    terminal_request_count: counts.terminal,
    failed_request_count: counts.failed,
    recovered_request_count: counts.recovered,
    recovery_known_request_count: counts.known,
    upstream_request_count: counts.upstream,
    upstream_error_count: counts.upstreamErrors,
  })

  test('missing buckets stay null so both lines and the recovery band break', () => {
    const start = Date.UTC(2026, 8, 2, 18, 15)
    const points = buildAvailabilityChart(
      [
        row(start, { terminal: 4, failed: 1, recovered: 1, known: 4, upstream: 8, upstreamErrors: 2 }),
        row(start + 8_100_000, { terminal: 4, failed: 0, recovered: 3, known: 4, upstream: 4, upstreamErrors: 4 }),
      ],
      2_700_000,
    )

    expect(points).toEqual([
      {
        bucket: new Date(start),
        terminalRequests: 4,
        failedRequests: 1,
        recoveredRequests: 1,
        recoveryKnownRequests: 4,
        upstreamRequests: 8,
        upstreamErrors: 2,
        final: 0.75,
        firstPass: 0.5,
        recoveryGainPoints: 25,
        upstreamAttemptSuccess: 0.75,
      },
      {
        bucket: new Date(start + 2_700_000),
        terminalRequests: 0,
        failedRequests: 0,
        recoveredRequests: 0,
        recoveryKnownRequests: 0,
        upstreamRequests: 0,
        upstreamErrors: 0,
        final: null,
        firstPass: null,
        recoveryGainPoints: null,
        upstreamAttemptSuccess: null,
      },
      {
        bucket: new Date(start + 5_400_000),
        terminalRequests: 0,
        failedRequests: 0,
        recoveredRequests: 0,
        recoveryKnownRequests: 0,
        upstreamRequests: 0,
        upstreamErrors: 0,
        final: null,
        firstPass: null,
        recoveryGainPoints: null,
        upstreamAttemptSuccess: null,
      },
      {
        bucket: new Date(start + 8_100_000),
        terminalRequests: 4,
        failedRequests: 0,
        recoveredRequests: 3,
        recoveryKnownRequests: 4,
        upstreamRequests: 4,
        upstreamErrors: 4,
        final: 1,
        firstPass: 0.25,
        recoveryGainPoints: 75,
        upstreamAttemptSuccess: 0,
      },
    ])
  })

  test('a zero denominator is unknown while zero recovery keeps both lines together', () => {
    const start = Date.UTC(2026, 8, 2, 18)
    const points = buildAvailabilityChart(
      [
        row(start, { terminal: 0, failed: 0, recovered: 0, known: 0, upstream: 3, upstreamErrors: 0 }),
        row(start + HOUR_MS, { terminal: 5, failed: 0, recovered: 0, known: 5, upstream: 0, upstreamErrors: 0 }),
        row(start + 2 * HOUR_MS, { terminal: 5, failed: 5, recovered: 0, known: 5, upstream: 3, upstreamErrors: 3 }),
        row(start + 3 * HOUR_MS, { terminal: 4, failed: 1, recovered: 1, known: 3, upstream: 4, upstreamErrors: 0 }),
      ],
      HOUR_MS,
    )

    expect(
      points.map((point) => [point.final, point.firstPass, point.recoveryGainPoints, point.upstreamAttemptSuccess]),
    ).toEqual([
      [null, null, null, 1],
      [1, 1, 0, null],
      [0, 0, 0, 0],
      [0.75, null, null, 1],
    ])
  })

  test('one missing recovery record bounds first-pass success without claiming every request passed', () => {
    const totals = row(0, { terminal: 1300, failed: 0, recovered: 0, known: 1299, upstream: 1300, upstreamErrors: 0 })
    const [point] = buildAvailabilityChart([totals], HOUR_MS)
    for (const result of [point, buildAvailabilitySummary(totals)]) {
      expect(result.final).toBe(1)
      expect(result.firstPass).toBeNull()
      expect(result.firstPassRange).toEqual([1299 / 1300, 1])
    }
    const unknown = { ...totals, recovery_known_request_count: 0 }
    expect(buildAvailabilitySummary(unknown).firstPassRange).toBeUndefined()
    expect(buildAvailabilityChart([unknown], HOUR_MS)[0].firstPassRange).toBeUndefined()
  })

  test('the window aggregate divides overview totals instead of averaging buckets', () => {
    const start = Date.UTC(2026, 8, 2, 18)
    const points = buildAvailabilityChart(
      [
        row(start, { terminal: 1, failed: 0, recovered: 0, known: 1, upstream: 1, upstreamErrors: 0 }),
        row(start + HOUR_MS, { terminal: 9, failed: 1, recovered: 2, known: 9, upstream: 9, upstreamErrors: 0 }),
      ],
      HOUR_MS,
    )

    expect(points.map((point) => point.final)).toEqual([1, 1 - 1 / 9])
    // 聚合只读概览的整数总量：最终 9/10、一次通过 7/10；请求总数取概览而不是折线求和。
    expect(
      buildAvailabilitySummary({
        terminal_request_count: 10,
        failed_request_count: 1,
        recovered_request_count: 2,
        recovery_known_request_count: 10,
        upstream_request_count: 10,
        upstream_error_count: 0,
      }),
    ).toEqual({ final: 0.9, firstPass: 0.7, upstreamAttemptSuccess: 1 })
  })

  test('an empty window has no points and neutral overview aggregates', () => {
    expect(buildAvailabilityChart([], HOUR_MS)).toEqual([])
    expect(
      buildAvailabilitySummary({
        terminal_request_count: 0,
        failed_request_count: 0,
        recovered_request_count: 0,
        recovery_known_request_count: 0,
        upstream_request_count: 0,
        upstream_error_count: 0,
      }),
    ).toEqual({ final: null, firstPass: null, upstreamAttemptSuccess: null })
    // 只有上游尝试、没有已终结请求时，两条请求线仍然未知，上游成功率仍按真实尝试计数给出。
    expect(
      buildAvailabilitySummary({
        terminal_request_count: 0,
        failed_request_count: 0,
        recovered_request_count: 0,
        recovery_known_request_count: 0,
        upstream_request_count: 4,
        upstream_error_count: 1,
      }),
    ).toEqual({ final: null, firstPass: null, upstreamAttemptSuccess: 0.75 })
    // 已知 2 个恢复、1 个失败；剩余 1 个未知请求可能是一次通过，也可能是恢复成功。
    expect(
      buildAvailabilitySummary({
        terminal_request_count: 10,
        failed_request_count: 1,
        recovered_request_count: 2,
        recovery_known_request_count: 9,
        upstream_request_count: 10,
        upstream_error_count: 0,
      }),
    ).toEqual({ final: 0.9, firstPass: null, firstPassRange: [0.6, 0.7], upstreamAttemptSuccess: 1 })
  })
})

describe('smooth cubic spline paths', () => {
  test('returns empty string for 0 or 1 points and straight segment for 2 points', () => {
    expect(smoothCubicPath([])).toBe('')
    expect(smoothCubicPath([{ x: 10, y: 20 }])).toBe('')
    expect(
      smoothCubicPath([
        { x: 0, y: 100 },
        { x: 50, y: 20 },
      ]),
    ).toBe('M0,100L50,20')
  })

  test('never overshoots flat boundaries, passes exact endpoints and emits one continuous monotonic subpath', () => {
    const points = [
      { x: 0, y: 0 },
      { x: 20, y: 0 },
      { x: 40, y: 100 },
      { x: 80, y: 100 },
      { x: 100, y: 50 },
    ]
    const path = smoothCubicPath(points)
    expect(path.match(/M/g)?.length).toBe(1)
    expect(path.startsWith('M0,0C')).toBe(true)
    expect(path.endsWith(',100,50')).toBe(true)

    // 所有贝塞尔控制点与端点 y 均落在 [0, 100] 内，无过冲，且 x 非递减。
    const segments = path.slice(1).split('C').slice(1)
    expect(segments.length).toBe(points.length + 1)
    let prevX = 0
    for (const seg of segments) {
      const nums = seg.split(',').map(Number)
      expect(nums).toHaveLength(6)
      for (const x of [nums[0], nums[2], nums[4]]) {
        expect(x).toBeGreaterThanOrEqual(prevX - 1e-6)
        prevX = Math.max(prevX, x)
      }
      for (const y of [nums[1], nums[3], nums[5]]) {
        expect(y).toBeGreaterThanOrEqual(0)
        expect(y).toBeLessThanOrEqual(100)
      }
    }
  })

  test('preserves collinear straight lines without bowing', () => {
    const line = [
      { x: 0, y: 10 },
      { x: 25, y: 35 },
      { x: 50, y: 60 },
      { x: 100, y: 110 },
    ]
    for (const x of [0, 12.5, 25, 37.5, 50, 75, 100]) {
      expect(sampleSmoothCubicY(line, x)).toBeCloseTo(x + 10, 5)
    }
  })

  test('area path closes smoothly down to the baseline', () => {
    expect(smoothCubicAreaPath([{ x: 0, y: 10 }], 100)).toBe('')
    const area = smoothCubicAreaPath(
      [
        { x: 0, y: 40 },
        { x: 50, y: 20 },
        { x: 100, y: 60 },
      ],
      120,
    )
    expect(area.startsWith('M0,40C')).toBe(true)
    expect(area.endsWith('L100,120L0,120Z')).toBe(true)
  })

  test('band path closes smoothly without crossing upper and lower envelopes', () => {
    const upper = [
      { x: 0, y: 0 },
      { x: 30, y: 0 },
      { x: 60, y: 10 },
      { x: 90, y: 5 },
    ]
    const lower = [
      { x: 0, y: 20 },
      { x: 30, y: 40 },
      { x: 60, y: 50 },
      { x: 90, y: 25 },
    ]
    const band = smoothCubicBandPath(
      upper.map((point, index) => ({ x: point.x, yUpper: point.y, yLower: lower[index].y })),
    )
    expect(band.startsWith('M0,0C')).toBe(true)
    expect(band.endsWith('Z')).toBe(true)
    expect(band.match(/M/g)?.length).toBe(1)
    expect(band.match(/C/g)?.length).toBe((upper.length + 1) * 2)
    for (let x = 0; x <= 90; x += 5) {
      expect(sampleSmoothCubicY(upper, x)!).toBeLessThanOrEqual(sampleSmoothCubicY(lower, x)! + 1e-6)
    }
  })

  test('sampleSmoothCubicY handles 0/1/2/3+ points, exact endpoints and bounded interior sampling', () => {
    expect(sampleSmoothCubicY([], 10)).toBeNull()
    expect(sampleSmoothCubicY([{ x: 15, y: 42 }], 99)).toBe(42)
    expect(
      sampleSmoothCubicY(
        [
          { x: 0, y: 10 },
          { x: 100, y: 50 },
        ],
        25,
      ),
    ).toBeCloseTo(20, 6)

    const wave = [
      { x: 0, y: 100 },
      { x: 30, y: 10 },
      { x: 60, y: 90 },
      { x: 90, y: 20 },
    ]
    expect(sampleSmoothCubicY(wave, -10)).toBe(100)
    expect(sampleSmoothCubicY(wave, 0)).toBe(100)
    expect(sampleSmoothCubicY(wave, 90)).toBe(20)
    expect(sampleSmoothCubicY(wave, 120)).toBe(20)
    for (let x = 0; x <= 90; x += 3) {
      const y = sampleSmoothCubicY(wave, x)!
      expect(y).toBeGreaterThanOrEqual(10 - 1e-6)
      expect(y).toBeLessThanOrEqual(100 + 1e-6)
    }
  })
})

describe('seriesBucketSeconds', () => {
  test.each([
    [6 * HOUR_MS, 3_600],
    [24 * HOUR_MS, 3_600],
    [72 * HOUR_MS, 10_800],
    [168 * HOUR_MS, 21_600],
    [360 * HOUR_MS, 43_200],
    [720 * HOUR_MS, 86_400],
    [2_160 * HOUR_MS, 259_200],
    [4_320 * HOUR_MS, 432_000],
    [8_760 * HOUR_MS, 604_800],
  ])('selects readable trend buckets for preset span %i ms → %i s', (spanMs, expectedSeconds) => {
    const seconds = seriesBucketSeconds(spanMs)
    expect(seconds).toBe(expectedSeconds)
    expect(seconds % 900).toBe(0)
    expect(Math.ceil(spanMs / (seconds * 1_000))).toBeLessThanOrEqual(MAX_BUCKETS)
  })

  test('guards invalid spans and caps multi-year custom windows at 512 buckets', () => {
    expect(seriesBucketSeconds(0)).toBe(3_600)
    expect(seriesBucketSeconds(Number.NaN)).toBe(3_600)
    const spanMs = 20 * 365 * DAY_MS
    const seconds = seriesBucketSeconds(spanMs)
    expect(seconds % 900).toBe(0)
    expect(Math.ceil(spanMs / (seconds * 1_000))).toBeLessThanOrEqual(MAX_BUCKETS)
  })
})

describe('token activity grid', () => {
  test('restores only cache reads, not writes already in input or reasoning already in output', () => {
    const usage = {
      total_input_tokens: 30,
      total_output_tokens: 12,
      total_cache_write_tokens: 8,
      total_reasoning_tokens: 5,
    }
    expect(tokenUsage({ ...usage, total_cache_read_tokens: 70 })).toEqual({ input: 100, output: 12, tokens: 112 })
    expect(tokenUsage({ ...usage, cache_read_tokens: 70 })).toEqual({ input: 100, output: 12, tokens: 112 })
    expect(tokenUsage({ ...usage, total_cache_read_tokens: 0 })).toEqual({ input: 30, output: 12, tokens: 42 })
    expect(tokenUsage({ ...usage, total_cache_read_tokens: null })).toEqual({ input: 30, output: 12, tokens: 42 })
    expect(tokenUsage({ ...usage, total_input_tokens: 0, total_cache_read_tokens: 70 })).toEqual({
      input: 70,
      output: 12,
      tokens: 82,
    })
    expect(tokenUsage({ ...usage, total_input_tokens: null, total_cache_read_tokens: null })).toEqual({
      input: null,
      output: 12,
      tokens: 12,
    })
  })

  test('covers only the requested window, keeping missing buckets zero and unreported buckets unknown', () => {
    const start = Date.UTC(2026, 8, 17, 8, 15)
    const grid = buildActivityGrid(
      [
        {
          bucket_start: start - QUARTER_MS,
          request_count: 1,
          total_input_tokens: 500,
          total_output_tokens: 0,
          total_cache_read_tokens: null,
          total_cache_write_tokens: null,
        },
        {
          bucket_start: start,
          request_count: 1,
          total_input_tokens: 10,
          total_output_tokens: 2,
          total_cache_read_tokens: 80,
          total_cache_write_tokens: 5,
        },
        {
          bucket_start: start + QUARTER_MS,
          request_count: 1,
          total_input_tokens: null,
          total_output_tokens: null,
          total_cache_read_tokens: null,
          total_cache_write_tokens: null,
        },
      ],
      { startMs: start, endMs: start + 3 * QUARTER_MS, bucketMs: QUARTER_MS },
    )

    expect(grid.cells.map((cell) => ({ start: cell.start, tokens: cell.tokens, intensity: cell.intensity }))).toEqual([
      { start, tokens: 92, intensity: 1 },
      { start: start + QUARTER_MS, tokens: null, intensity: null },
      { start: start + 2 * QUARTER_MS, tokens: 0, intensity: null },
    ])
  })

  describe('rank-based intensities', () => {
    const start = Date.UTC(2026, 8, 17)
    const intensities = (usage: (number | null)[]) =>
      buildActivityGrid(
        usage.map((tokens, index) => ({
          bucket_start: start + index * HOUR_MS,
          request_count: 1,
          total_input_tokens: tokens,
          total_output_tokens: tokens == null ? null : 0,
          total_cache_read_tokens: null,
          total_cache_write_tokens: null,
        })),
        { startMs: start, endMs: start + usage.length * HOUR_MS, bucketMs: HOUR_MS },
      ).cells.map((cell) => cell.intensity)

    test('is rank-based so one outlier peak cannot flatten the rest of the grid', () => {
      expect(intensities([1, 2, 3, 4, 5, 6, 7, 1_000_000])).toEqual([0, 1 / 7, 2 / 7, 3 / 7, 4 / 7, 5 / 7, 6 / 7, 1])
    })

    test('equal usage shares one intensity and the peak is always 1', () => {
      expect(intensities([100, 100, 100, 100, 100, 100, 100, 100, 1_000_000])).toEqual([0, 0, 0, 0, 0, 0, 0, 0, 1])
      expect(intensities([0, 7, null, 0])).toEqual([null, 1, null, null])
      expect(intensities([5, 5, 5])).toEqual([1, 1, 1])
      expect(intensities([10, 30, 30])).toEqual([0, 1, 1])
      expect(intensities([10, 20])).toEqual([0, 1])
    })

    test('zero and unknown usage have no intensity and do not take a rank', () => {
      expect(intensities([0, 0, null, 10, 20, 30, 40])).toEqual([null, null, null, 0, 1 / 3, 2 / 3, 1])
    })
  })

  test('sub-day buckets group into parent-period columns', () => {
    const end = Date.UTC(2026, 8, 17, 12)
    const grid = buildActivityGrid([], { startMs: end - 6 * HOUR_MS, endMs: end, bucketMs: 900_000 })
    expect(grid.cells).toHaveLength(24)
    expect(grid.cells[0].start).toBe(end - 6 * HOUR_MS)
    expect(grid.cells[23].start).toBe(end - 900_000)
    expect(grid.rowCount).toBe(4)
    expect(grid.colCount).toBe(6)
    const positions = new Set(grid.cells.map((cell) => `${cell.col}:${cell.row}`))
    expect(positions.size).toBe(grid.cells.length)
  })
})

describe('planActivityGrid', () => {
  const DESKTOP_6_COL = { widthPx: 628, heightPx: 160 }
  const WIDE_6_COL = { widthPx: 948, heightPx: 160 }

  test('switches short windows with too few buckets to bar mode and keeps 24h as a strict heatmap', () => {
    const end = Date.UTC(2026, 8, 17, 12)
    const plan6h = planActivityGrid({ startMs: end - 6 * HOUR_MS, endMs: end, ...DESKTOP_6_COL })
    const model6h = buildActivityGrid([], plan6h)
    expect(plan6h).toEqual({
      mode: 'bar',
      startMs: end - 6 * HOUR_MS,
      endMs: end,
      bucketMs: QUARTER_MS,
      cellPx: 10,
      colCount: 24,
      rowCount: 1,
    })
    expect(model6h.cells).toHaveLength(24)
    expect(model6h.rowCount).toBe(1)
    expect(model6h.colCount).toBe(24)
    expect(model6h.cells[0].start).toBe(end - 6 * HOUR_MS)
    expect(model6h.cells.at(-1)!.start + plan6h.bucketMs).toBe(end)

    const plan24h = planActivityGrid({ startMs: end - 24 * HOUR_MS, endMs: end, ...DESKTOP_6_COL })
    const model24h = buildActivityGrid([], plan24h)
    expect(plan24h).toEqual({
      mode: 'grid',
      startMs: end - 24 * HOUR_MS,
      endMs: end,
      bucketMs: QUARTER_MS,
      cellPx: 22,
      colCount: 24,
      rowCount: 4,
    })
    expect(model24h.cells).toHaveLength(96)
    expect(model24h.cells[0].start).toBe(end - 24 * HOUR_MS)
    expect(model24h.cells.at(-1)!.start + plan24h.bucketMs).toBe(end)
  })

  test('fills multi-day ranges including 3d and 90d cleanly and refines grains on wider viewports', () => {
    const end = Date.UTC(2026, 8, 17)
    const cases = [
      [3 * DAY_MS, 2 * QUARTER_MS, QUARTER_MS],
      [7 * DAY_MS, HOUR_MS, 2 * QUARTER_MS],
      [30 * DAY_MS, 3 * HOUR_MS, 2 * HOUR_MS],
      [90 * DAY_MS, 8 * HOUR_MS, 6 * HOUR_MS],
      [365 * DAY_MS, 2 * DAY_MS, DAY_MS],
    ] as const
    for (const [spanMs, desktopBucket, wideBucket] of cases) {
      const desktop = planActivityGrid({ startMs: end - spanMs, endMs: end, ...DESKTOP_6_COL })
      const wide = planActivityGrid({ startMs: end - spanMs, endMs: end, ...WIDE_6_COL })
      expect(desktop.mode).toBe('grid')
      expect(wide.mode).toBe('grid')
      expect(desktop.startMs).toBe(end - spanMs)
      expect(wide.startMs).toBe(end - spanMs)
      expect(desktop.bucketMs).toBe(desktopBucket)
      expect(wide.bucketMs).toBe(wideBucket)
      expect(wide.bucketMs).toBeLessThan(desktop.bucketMs)
      const wideGridW = wide.colCount * wide.cellPx + (wide.colCount - 1) * 4
      expect(wideGridW / WIDE_6_COL.widthPx).toBeGreaterThanOrEqual(0.9)
    }
  })

  test('coarsens along the calendar ladder on narrow widths without truncating the selected window', () => {
    const end = Date.UTC(2026, 8, 17, 12)
    const plan = planActivityGrid({ startMs: end - 24 * HOUR_MS, endMs: end, widthPx: 90, heightPx: 160 })
    const model = buildActivityGrid([], plan)
    expect(plan.startMs).toBe(end - 24 * HOUR_MS)
    expect(plan.endMs).toBe(end)
    expect(plan.bucketMs % QUARTER_MS).toBe(0)
    expect(plan.bucketMs).toBeGreaterThan(QUARTER_MS)
    expect(model.cells[0].start).toBe(plan.startMs)
    expect(model.cells.at(-1)!.start + plan.bucketMs).toBeGreaterThanOrEqual(end)
  })

  test('keeps grid and bar modes within height, width and 512-bucket limits across all spans', () => {
    const end = Date.UTC(2026, 8, 17)
    for (const spanHours of [6, 12, 24, 72, 168, 360, 720, 2_160, 8_760, 17_520]) {
      const spanMs = spanHours * HOUR_MS
      for (const widthPx of [288, 358, 628, 800, 948]) {
        const plan = planActivityGrid({ startMs: end - spanMs, endMs: end, widthPx, heightPx: 160 })
        expect(plan.startMs).toBe(end - spanMs)
        expect(plan.endMs).toBe(end)
        expect(plan.bucketMs % QUARTER_MS).toBe(0)
        const model = buildActivityGrid([], plan)
        expect(model.cells.length).toBeLessThanOrEqual(MAX_BUCKETS)
        expect(model.colCount).toBe(plan.colCount)
        expect(model.rowCount).toBe(plan.rowCount)
        if (plan.mode === 'bar') {
          expect(plan.rowCount).toBe(1)
          expect(model.cells.length).toBeLessThanOrEqual(48)
        } else {
          expect(plan.cellPx).toBeGreaterThanOrEqual(10)
          expect(plan.cellPx).toBeLessThanOrEqual(22)
          expect(plan.rowCount).toBeGreaterThanOrEqual(4)
          expect(plan.rowCount).toBeLessThanOrEqual(7)
          const gridHeight = plan.rowCount * plan.cellPx + (plan.rowCount - 1) * 4
          expect(gridHeight + 36).toBeLessThanOrEqual(160)
          const gridWidth = plan.colCount * plan.cellPx + (plan.colCount - 1) * 4
          expect(gridWidth).toBeLessThanOrEqual(widthPx)
        }
      }
    }
  })

  test('honors an explicit minimum bucket floor and stays queryable near the epoch boundary', () => {
    const end = Date.UTC(2026, 8, 17, 12)
    const floored = planActivityGrid({ startMs: end - 24 * HOUR_MS, endMs: end, bucketMs: HOUR_MS, ...DESKTOP_6_COL })
    expect(floored.bucketMs).toBe(HOUR_MS)

    const epochPlan = planActivityGrid({ startMs: QUARTER_MS, endMs: 3 * QUARTER_MS, widthPx: 640, heightPx: 160 })
    expect(epochPlan.mode).toBe('bar')
    expect(epochPlan.startMs).toBe(QUARTER_MS)
    expect(epochPlan.endMs).toBe(3 * QUARTER_MS)
    expect(epochPlan.bucketMs).toBe(QUARTER_MS)
  })
})

describe('adaptive chart Y-axes', () => {
  test('computeMetricAxis tightens around narrow fluctuations with clean ticks and supports zero anchor', () => {
    expect(computeMetricAxis([0.82, 0.85])).toEqual({ domain: [0.8, 0.9], ticks: [0.8, 0.85, 0.9] })
    expect(computeMetricAxis([48, 52])).toEqual({ domain: [45, 55], ticks: [45, 50, 55] })
    expect(computeMetricAxis([0.15])).toEqual({ domain: [0.1, 0.2], ticks: [0.1, 0.15, 0.2] })
    expect(computeMetricAxis([null, 0, 120, 686], { anchorZero: true })).toEqual({
      domain: [0, 1000],
      ticks: [0, 500, 1000],
    })
    expect(computeMetricAxis([null, undefined])).toEqual({ domain: [0, 1], ticks: [0, 0.5, 1] })
  })

  test('computeAvailabilityAxis anchors top at 100% and tightens bottom along clean percentage steps', () => {
    const makePoint = (final: number | null, firstPass: number | null, upstream: number | null = final) => ({
      bucket: new Date(0),
      terminalRequests: 100,
      failedRequests: 0,
      recoveredRequests: 0,
      recoveryKnownRequests: 100,
      upstreamRequests: 100,
      upstreamErrors: 0,
      final,
      firstPass,
      recoveryGainPoints: 0,
      upstreamAttemptSuccess: upstream,
    })

    expect(computeAvailabilityAxis([], 'request')).toEqual({ domain: [0, 1], ticks: [0, 0.5, 1] })
    expect(computeAvailabilityAxis([makePoint(0.995, 0.989)], 'request')).toEqual({
      domain: [0.98, 1],
      ticks: [0.98, 0.99, 1],
    })
    expect(computeAvailabilityAxis([makePoint(0.99, 0.97)], 'request')).toEqual({
      domain: [0.96, 1],
      ticks: [0.96, 0.98, 1],
    })
    expect(computeAvailabilityAxis([makePoint(0.98, 0.93)], 'request')).toEqual({
      domain: [0.9, 1],
      ticks: [0.9, 0.95, 1],
    })
    expect(computeAvailabilityAxis([makePoint(0.95, 0.85)], 'request')).toEqual({
      domain: [0.8, 1],
      ticks: [0.8, 0.9, 1],
    })
    expect(computeAvailabilityAxis([makePoint(0.95, 0.8)], 'request')).toEqual({
      domain: [0.6, 1],
      ticks: [0.6, 0.8, 1],
    })
    expect(computeAvailabilityAxis([makePoint(0.99, 0.99, 0.5)], 'upstream')).toEqual({
      domain: [0.4, 1],
      ticks: [0.4, 0.7, 1],
    })
    expect(computeAvailabilityAxis([makePoint(0.2, 0.2)], 'request')).toEqual({ domain: [0, 1], ticks: [0, 0.5, 1] })
  })

  test('estimateAxisLabelWidthPx accounts for mono/proportional metrics, CJK, punctuation, units, and clamps to maxWidthPx', () => {
    expect(estimateAxisLabelWidthPx([])).toBe(44)
    expect(estimateAxisLabelWidthPx(['0', '500', '1K'])).toBe(44)
    expect(estimateAxisLabelWidthPx(['0', '1亿', '5000万'], { mono: true })).toBeGreaterThanOrEqual(56)
    expect(estimateAxisLabelWidthPx(['0', '9999万', '1亿'], { mono: true })).toBeGreaterThanOrEqual(56)
    expect(estimateAxisLabelWidthPx(['0', '2.5万亿', '5万亿'], { mono: true })).toBeGreaterThanOrEqual(61)
    expect(estimateAxisLabelWidthPx(['0', '250万亿', '500万亿'], { mono: true })).toBeGreaterThan(
      estimateAxisLabelWidthPx(['0', '5000万'], { mono: true }),
    )
    expect(estimateAxisLabelWidthPx(['0', '1.25亿', '2.5亿'], { mono: true })).toBeGreaterThanOrEqual(55)
    // 等宽字体下 `.` 与空格等标点占完整字符槽宽，估算宽于比例字体。
    expect(estimateAxisLabelWidthPx(['12,500.5'], { mono: true, minWidthPx: 0 })).toBeGreaterThan(
      estimateAxisLabelWidthPx(['12,500.5'], { mono: false, minWidthPx: 0 }),
    )
    // 比例字体下 `%` 与 `M` 按较宽字形估算，高于普通数字。
    expect(estimateAxisLabelWidthPx(['100%'], { minWidthPx: 0 })).toBeGreaterThan(
      estimateAxisLabelWidthPx(['1000'], { minWidthPx: 0 }),
    )
    expect(estimateAxisLabelWidthPx(['999.9M'], { minWidthPx: 0 })).toBeGreaterThan(
      estimateAxisLabelWidthPx(['999.91'], { minWidthPx: 0 }),
    )
    expect(
      estimateAxisLabelWidthPx(['-12.5', 'ms', 's', 'tok/s'], { minWidthPx: 0, gapPx: 14 }),
    ).toBeGreaterThanOrEqual(52)
    // 资源趋势图 11px 等宽刻度：带单位的速率与字节标签超出原 54px 固定留白。
    expect(
      estimateAxisLabelWidthPx(['0 B', '12.5 GiB'], { minWidthPx: 54, gapPx: 12, fontSizePx: 11, mono: true }),
    ).toBeGreaterThanOrEqual(68)
    expect(
      estimateAxisLabelWidthPx(['0 B/s', '102.4 MB/s'], { minWidthPx: 54, gapPx: 12, fontSizePx: 11, mono: true }),
    ).toBeGreaterThanOrEqual(82)
    expect(
      estimateAxisLabelWidthPx(['0', '2500万亿'], { minWidthPx: 54, gapPx: 12, fontSizePx: 11, mono: true }),
    ).toBeGreaterThanOrEqual(64)
    expect(
      estimateAxisLabelWidthPx(['0', '5000万', '1亿'], { minWidthPx: 56, gapPx: 16, fontSizePx: 13 }),
    ).toBeGreaterThanOrEqual(65)
    // 极端超长数字受 maxWidthPx 上限约束，不会压垮窄屏绘图区。
    expect(estimateAxisLabelWidthPx(['999,999,999,999,999'], { maxWidthPx: 96 })).toBe(96)
    expect(estimateAxisLabelWidthPx(['999,999,999,999,999'], { minWidthPx: 56, maxWidthPx: 112 })).toBe(112)
  })
})

describe('sumTokenBreakdown', () => {
  test('sums known categories across models while keeping all-unknown categories null', () => {
    expect(
      sumTokenBreakdown([
        {
          total_input_tokens: 100,
          total_output_tokens: 40,
          total_cache_read_tokens: null,
          total_cache_write_tokens: 10,
        },
        {
          total_input_tokens: null,
          total_output_tokens: 60,
          total_cache_read_tokens: null,
          total_cache_write_tokens: 0,
        },
      ]),
    ).toEqual({
      total_input_tokens: 100,
      total_output_tokens: 100,
      total_cache_read_tokens: null,
      total_cache_write_tokens: 10,
    })

    expect(sumTokenBreakdown([])).toEqual({
      total_input_tokens: null,
      total_output_tokens: null,
      total_cache_read_tokens: null,
      total_cache_write_tokens: null,
    })
  })
})

describe('tokenBreakdown', () => {
  test.each([
    [123, 4, 70, 15, 108, 193, 197],
    [123, 4, 0, 0, 123, 123, 127],
  ])(
    'splits writes out of input only when cache columns are present',
    (input, output, read, write, net, full, total) => {
      const row = {
        total_input_tokens: input,
        total_output_tokens: output,
        total_cache_read_tokens: read,
        total_cache_write_tokens: write,
      }
      expect(tokenUsage(row)).toEqual({ input: full, output, tokens: total })
      const parts = tokenBreakdown(row)
      expect(parts.map((part) => part.value)).toEqual([net, output, read, write])
      expect(parts.reduce((sum, part) => sum + part.value, 0)).toBe(total)
    },
  )

  test('does not invent a zero for inconsistent or unreported input', () => {
    expect(separateInputTokens(10, 11)).toBeNull()
    expect(separateInputTokens(null, 0)).toBeNull()
    expect(separateInputTokens(10, 10)).toBe(0)
    expect(separateInputTokens(10, null)).toBe(10)
  })

  test('keeps the fixed category order and omits unreported categories instead of showing 0%', () => {
    expect(
      tokenBreakdown({
        total_input_tokens: 10,
        total_output_tokens: null,
        total_cache_read_tokens: 0,
        total_cache_write_tokens: 4,
      }),
    ).toEqual([
      { key: 'input', value: 6 },
      { key: 'cache-read', value: 0 },
      { key: 'cache-write', value: 4 },
    ])
  })
})
