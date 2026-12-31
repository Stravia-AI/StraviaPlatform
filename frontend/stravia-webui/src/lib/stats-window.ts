import { liveStatsWindow as liveWindow, parseLocalStatsDateTime as parseTime } from '@dawnroof/ui/utils/stats-window'
import type { StatsRangeValue } from '@dawnroof/ui/utils/stats-window'
import { localDateTime } from '#lib/local-date-time.js'
import type { StatsWindow } from '#lib/types/stats.js'
export { STATS_QUARTER_MS } from '@dawnroof/ui/utils/stats-window'
export function liveStatsWindow(spanMs: number, now = Date.now()): StatsWindow {
  const { startMs, endMs } = liveWindow(spanMs, now)
  return { start_at: startMs, end_at: endMs }
}
export function parseLocalStatsDateTime(value: string): number | null {
  return parseTime(value) || null
}
/** 选择器的实时终点向下取整；统计查询还要包含正在写入的桶。固定窗口拒绝重复的本地时刻。 */
export function statsPickerWindow({ live, startMs, endMs }: StatsRangeValue, now = Date.now()): StatsWindow | null {
  const span = endMs - startMs
  if (live) return liveStatsWindow(span, now)
  if ([startMs, endMs].some((ms) => parseLocalStatsDateTime(localDateTime(ms)) !== ms)) return null
  return { start_at: startMs, end_at: endMs }
}
export function statsPresentationBucket(spanMs: number, requestedSeconds: number): number {
  const base = Math.max(900, requestedSeconds)
  return Math.max(base, Math.ceil(spanMs / (base * 1_000 * 512)) * base)
}
