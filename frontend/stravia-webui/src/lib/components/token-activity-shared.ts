import * as m from '#lib/paraglide/messages.js'
import { formatCompactCount, formatMinuteTime, formatMonthDay, formatNumber } from '#lib/format.js'
import type { ActivityCell, TokenUsage } from '#lib/stats-chart.js'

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

/** 图表和项目汇总按同一顺序显示紧凑读数。 */
export function tokenMetrics(usage: TokenUsage) {
  return [
    { label: m.stats_total_input(), value: formatCompactCount(usage.input) },
    { label: m.stats_output(), value: formatCompactCount(usage.output) },
    { label: m.stats_total_tokens(), value: formatCompactCount(usage.tokens) },
  ]
}

/** 悬停和键盘读数使用完整精度，每个指标独占一行以适应窄屏。 */
export function formatTokenReading(usage: TokenUsage): string {
  return [
    `${m.stats_total_input()}: ${formatNumber(usage.input)}`,
    `${m.stats_output()}: ${formatNumber(usage.output)}`,
    `${m.stats_total_tokens()}: ${formatNumber(usage.tokens)}`,
  ].join('\n')
}

/** 热力格与条形柱共用的 Tooltip 与无障碍读数文案。 */
export function formatActivityCellText(cell: ActivityCell, bucketMs: number): string {
  const time =
    bucketMs >= ACTIVITY_DAY_MS
      ? formatMonthDay(cell.start)
      : `${formatMonthDay(cell.start)} ${formatMinuteTime(cell.start)}`
  const title = cell.tokens == null ? m.stats_activity_cell_unknown({ time }) : time
  return `${title}\n${formatTokenReading(cell)}`
}
