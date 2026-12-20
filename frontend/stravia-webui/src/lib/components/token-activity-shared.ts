import * as m from '#lib/paraglide/messages.js'
import { formatExactCount, formatMinuteTime, formatMonthDay } from '#lib/format.js'
import type { ActivityCell } from '#lib/stats-chart.js'

const ACTIVITY_DAY_MS = 86_400_000

/*
 * 连续色阶（热力格与标题栏图例共用，单一数据源）：
 * 低端取折线色阶的最浅色 chart-4，高端取最深色 chart-1 再向前景色偏移，两端之间在 oklch 中线性插值，
 * 强度 --t（0–1）即插值比例。折线色阶本身接近等差，所以不必经过 chart-3 / chart-2；向前景偏移是为了加大明度跨度。
 * foreground 在浅色主题偏深、深色主题偏亮，「越多越显眼」的方向无需按主题分写，也不新增全局色值。
 * 低端保持 chart-4 原色，保证最弱的活跃格与空格（secondary）仍有足够差距；克制的 1px 内描边让浅深色主题下的方格轮廓利落。
 */
export const TOKEN_ACTIVITY_SCALE_STYLE = [
  '--activity-low: var(--chart-4)',
  '--activity-high: color-mix(in oklch, var(--chart-1), var(--foreground) 36%)',
  '--activity-edge-empty: color-mix(in oklch, var(--foreground) 8%, transparent)',
  '--activity-edge-active: color-mix(in oklch, var(--foreground) 10%, transparent)',
].join('; ')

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
