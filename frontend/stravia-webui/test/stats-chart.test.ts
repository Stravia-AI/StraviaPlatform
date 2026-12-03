import { describe, expect, test } from 'bun:test'

import {
  buildAvailabilityChart,
  buildAvailabilitySummary,
  buildLatencyChart,
  buildTokenActivityChart,
  hoverWindows,
  monotoneCubicBandPath,
  monotoneCubicPath,
  sumTokenBreakdown,
  tokenActivityBucketSeconds,
  tokenBreakdown,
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
    // 恢复判定未覆盖全部已终结请求：最终成功率照常，一次通过率保持未知。
    expect(
      buildAvailabilitySummary({
        terminal_request_count: 10,
        failed_request_count: 1,
        recovered_request_count: 2,
        recovery_known_request_count: 9,
        upstream_request_count: 10,
        upstream_error_count: 0,
      }),
    ).toEqual({ final: 0.9, firstPass: null, upstreamAttemptSuccess: 1 })
  })
})

describe('monotone cubic spline paths', () => {
  test('returns empty string for 0 or 1 points and straight segment for 2 points', () => {
    expect(monotoneCubicPath([])).toBe('')
    expect(monotoneCubicPath([{ x: 10, y: 20 }])).toBe('')
    expect(
      monotoneCubicPath([
        { x: 0, y: 100 },
        { x: 50, y: 20 },
      ]),
    ).toBe('M0,100L50,20')
  })

  test('never overshoots flat boundaries (e.g. 0% / 100% rate plateaus) and emits one continuous subpath', () => {
    const path = monotoneCubicPath([
      { x: 0, y: 0 },
      { x: 20, y: 0 },
      { x: 40, y: 100 },
      { x: 80, y: 100 },
      { x: 100, y: 50 },
    ])
    // 单一连续子路径（仅首部一个 M，无断线）
    expect(path.match(/M/g)?.length).toBe(1)
    expect(path.match(/C/g)?.length).toBe(4)

    // 所有贝塞尔控制点 y 均落在 [0, 100] 内，无过冲
    const segments = path.slice(1).split('C').slice(1)
    for (const seg of segments) {
      const nums = seg.split(',').map(Number)
      expect(nums).toHaveLength(6)
      for (const y of [nums[1], nums[3], nums[5]]) {
        expect(y).toBeGreaterThanOrEqual(0)
        expect(y).toBeLessThanOrEqual(100)
      }
    }
  })

  test('band path closes smoothly with matching cubic control points for upper and lower edges', () => {
    const band = monotoneCubicBandPath([
      { x: 0, yUpper: 0, yLower: 20 },
      { x: 30, yUpper: 0, yLower: 40 },
      { x: 60, yUpper: 10, yLower: 50 },
    ])
    expect(band.startsWith('M0,0C')).toBe(true)
    expect(band.endsWith('Z')).toBe(true)
    expect(band.match(/C/g)?.length).toBe(4)
  })
})

describe('tokenActivityBucketSeconds', () => {
  test.each([
    [6 * HOUR_MS, 900],
    [24 * HOUR_MS, 3_600],
    [72 * HOUR_MS, 3_600],
    [168 * HOUR_MS, 10_800],
    [360 * HOUR_MS, 21_600],
    [720 * HOUR_MS, 43_200],
    [2_160 * HOUR_MS, 86_400],
    [4_320 * HOUR_MS, 172_800],
    [8_760 * HOUR_MS, 604_800],
  ])('selects readable bar counts for preset span %i ms → %i s', (spanMs, expectedSeconds) => {
    const seconds = tokenActivityBucketSeconds(spanMs)
    expect(seconds).toBe(expectedSeconds)
    expect(seconds % 900).toBe(0)
    expect(Math.ceil(spanMs / (seconds * 1_000))).toBeLessThanOrEqual(MAX_BUCKETS)
  })

  test('never exceeds the 512 presentation bucket limit on multi-year custom windows', () => {
    const spanMs = 20 * 365 * DAY_MS
    const seconds = tokenActivityBucketSeconds(spanMs)
    expect(seconds % 900).toBe(0)
    expect(Math.ceil(spanMs / (seconds * 1_000))).toBeLessThanOrEqual(MAX_BUCKETS)
  })
})

describe('buildTokenActivityChart', () => {
  test('strictly covers [startMs, endMs), excluding outside rows and distinguishing zero vs unknown', () => {
    const start = Date.UTC(2026, 8, 17, 8, 15)
    const points = buildTokenActivityChart(
      [
        {
          bucket_start: start - QUARTER_MS,
          total_input_tokens: 500,
          total_output_tokens: 0,
          total_cache_read_tokens: null,
          total_cache_write_tokens: null,
        },
        {
          bucket_start: start,
          total_input_tokens: 10,
          total_output_tokens: 2,
          total_cache_read_tokens: 80,
          total_cache_write_tokens: 5,
        },
        {
          bucket_start: start + QUARTER_MS,
          total_input_tokens: null,
          total_output_tokens: null,
          total_cache_read_tokens: null,
          total_cache_write_tokens: null,
        },
        {
          bucket_start: start + 3 * QUARTER_MS,
          total_input_tokens: 500,
          total_output_tokens: 0,
          total_cache_read_tokens: null,
          total_cache_write_tokens: null,
        },
      ],
      { startMs: start, endMs: start + 3 * QUARTER_MS, bucketMs: QUARTER_MS },
    )

    expect(points).toEqual([
      { start, bucket: new Date(start), input: 10, output: 2, total: 12, cacheRead: 80, cacheWrite: 5 },
      {
        start: start + QUARTER_MS,
        bucket: new Date(start + QUARTER_MS),
        input: null,
        output: null,
        total: null,
        cacheRead: null,
        cacheWrite: null,
      },
      {
        start: start + 2 * QUARTER_MS,
        bucket: new Date(start + 2 * QUARTER_MS),
        input: 0,
        output: 0,
        total: 0,
        cacheRead: null,
        cacheWrite: null,
      },
    ])
  })

  test.each([
    [100, 20, null, null, 120],
    [100, 20, 80, 10, 120],
    [100, null, null, null, 100],
    [null, 20, 80, 10, 20],
    [null, null, 80, 10, null],
    [null, null, null, null, null],
    [0, 0, 80, 10, 0],
  ])(
    'counts reported input/output without adding cache subsets into total (%s/%s/%s/%s)',
    (input, output, read, write, expectedTotal) => {
      const start = Date.UTC(2026, 8, 17)
      const [point] = buildTokenActivityChart(
        [
          {
            bucket_start: start,
            total_input_tokens: input,
            total_output_tokens: output,
            total_cache_read_tokens: read,
            total_cache_write_tokens: write,
          },
        ],
        { startMs: start, endMs: start + DAY_MS, bucketMs: DAY_MS },
      )
      expect(point.total).toBe(expectedTotal)
      expect(point.cacheRead).toBe(read)
      expect(point.cacheWrite).toBe(write)
    },
  )

  test('preserves separate points for DST-repeated local hours and partial tail buckets', () => {
    const start = Date.UTC(2026, 10, 1, 5)
    const repeated = start + HOUR_MS
    const points = buildTokenActivityChart(
      [
        {
          bucket_start: start,
          total_input_tokens: 3,
          total_output_tokens: 0,
          total_cache_read_tokens: null,
          total_cache_write_tokens: null,
        },
        {
          bucket_start: repeated,
          total_input_tokens: 7,
          total_output_tokens: 1,
          total_cache_read_tokens: null,
          total_cache_write_tokens: null,
        },
      ],
      { startMs: start, endMs: start + 2 * HOUR_MS, bucketMs: QUARTER_MS },
    )
    expect(points).toHaveLength(8)
    expect(points.filter((p) => (p.total ?? 0) > 0).map((p) => [p.start, p.total])).toEqual([
      [start, 3],
      [repeated, 8],
    ])

    const partial = buildTokenActivityChart([], { startMs: start, endMs: start + HOUR_MS, bucketMs: 2_700_000 })
    expect(partial.map((p) => p.start)).toEqual([start, start + 2_700_000])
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
  test('keeps the fixed category order and omits unreported categories instead of showing 0%', () => {
    expect(
      tokenBreakdown({
        total_input_tokens: 10,
        total_output_tokens: null,
        total_cache_read_tokens: 0,
        total_cache_write_tokens: 4,
      }),
    ).toEqual([
      { key: 'input', value: 10 },
      { key: 'cache-read', value: 0 },
      { key: 'cache-write', value: 4 },
    ])
  })
})

describe('hoverWindows', () => {
  const base = { start_at: Date.UTC(2026, 8, 17, 0), end_at: Date.UTC(2026, 8, 18, 0) }

  test('the period is the hovered bucket and the view is a window of the selected length ending at it', () => {
    const cell = Date.UTC(2026, 8, 17, 6)
    expect(hoverWindows(base, cell, HOUR_MS)).toEqual({
      period: { start_at: cell, end_at: cell + HOUR_MS },
      view: { start_at: cell + HOUR_MS - DAY_MS, end_at: cell + HOUR_MS },
    })
  })

  test('the last coarse bucket is clipped to the selected window end', () => {
    const cell = base.end_at - HOUR_MS
    const windows = hoverWindows(base, cell, 6 * HOUR_MS)
    expect(windows?.period).toEqual({ start_at: cell, end_at: base.end_at })
    expect(windows?.view).toEqual(base)
  })

  test('a view that would start at or before the epoch is not offered', () => {
    const early = { start_at: QUARTER_MS, end_at: QUARTER_MS + DAY_MS }
    expect(hoverWindows(early, QUARTER_MS, QUARTER_MS)).toBeNull()
  })

  test('a bucket that starts at or after the window end has no period', () => {
    expect(hoverWindows(base, base.end_at, HOUR_MS)).toBeNull()
  })
})
