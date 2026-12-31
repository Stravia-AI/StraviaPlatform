import { expect, test } from 'bun:test'
import { parseLocalStatsDateTime, statsPickerWindow, STATS_QUARTER_MS } from '../src/lib/stats-window'

test('实时预设包含开放桶，固定范围保留选择的整刻钟', () => {
  const startMs = Date.UTC(2026, 9, 11, 6)
  const endMs = Date.UTC(2026, 9, 11, 12)
  const now = endMs + 7 * 60_000
  expect(statsPickerWindow({ live: true, startMs, endMs }, now)).toEqual({
    start_at: startMs + STATS_QUARTER_MS,
    end_at: endMs + STATS_QUARTER_MS,
  })
  expect(statsPickerWindow({ live: false, startMs, endMs }, now)).toEqual({ start_at: startMs, end_at: endMs })
})

test('固定范围拒绝夏令时缺口和回拨的两个重复时刻，保留跨切换的实际时长', () => {
  const timezone = process.env.TZ
  try {
    process.env.TZ = 'America/New_York'
    expect(parseLocalStatsDateTime('2026-03-08T02:15')).toBeNull()
    const endMs = Date.UTC(2026, 10, 1, 8)
    for (const hour of [5, 6]) {
      expect(statsPickerWindow({ live: false, startMs: Date.UTC(2026, 10, 1, hour, 15), endMs })).toBeNull()
    }
    const startMs = Date.UTC(2026, 10, 1, 4)
    expect(statsPickerWindow({ live: false, startMs, endMs })).toEqual({ start_at: startMs, end_at: endMs })
  } finally {
    if (timezone === undefined) delete process.env.TZ
    else process.env.TZ = timezone
  }
})
