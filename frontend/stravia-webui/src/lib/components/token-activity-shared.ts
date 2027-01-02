import * as m from '#lib/paraglide/messages.js'
import { formatExactCount, formatMinuteTime, formatMonthDay } from '#lib/format.js'
import type { ActivityCell } from '#lib/stats-chart.js'

const ACTIVITY_DAY_MS = 86_400_000

/** 柱形图与热力图共用时刻和精确读数，不把未报告的桶当成零。 */
export function formatActivityCellText(cell: ActivityCell, bucketMs: number): string {
  const time =
    bucketMs >= ACTIVITY_DAY_MS
      ? formatMonthDay(cell.start)
      : `${formatMonthDay(cell.start)} ${formatMinuteTime(cell.start)}`
  const title = cell.tokens == null ? m.stats_activity_cell_unknown({ time }) : time
  const value = formatExactCount(cell.tokens)
  return `${title}\n${m.stats_activity_token()}: ${value}`
}
