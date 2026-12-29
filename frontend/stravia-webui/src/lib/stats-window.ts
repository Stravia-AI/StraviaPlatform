import { liveStatsWindow as liveWindow, parseLocalStatsDateTime as parseTime } from '@dawnroof/ui/utils/stats-window'
import type { StatsWindow } from '#lib/types/stats.js'
export { STATS_QUARTER_MS } from '@dawnroof/ui/utils/stats-window'
export function liveStatsWindow(spanMs: number, now = Date.now()): StatsWindow {
  const { startMs, endMs } = liveWindow(spanMs, now)
  return { start_at: startMs, end_at: endMs }
}
export function parseLocalStatsDateTime(value: string): number | null {
  return parseTime(value) || null
}
export function statsPresentationBucket(spanMs: number, requestedSeconds: number): number {
  const base = Math.max(900, requestedSeconds)
  return Math.max(base, Math.ceil(spanMs / (base * 1_000 * 512)) * base)
}
