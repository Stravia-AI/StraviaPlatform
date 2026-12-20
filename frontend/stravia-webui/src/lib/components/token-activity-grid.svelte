<script lang="ts">
import * as m from '#lib/paraglide/messages.js'
import * as Tooltip from '#lib/components/ui/tooltip/index.js'
import { formatMinuteTime, formatMonthDay } from '#lib/format.js'
import type { ActivityGridModel } from '#lib/stats-chart.js'
import { formatActivityCellText, TOKEN_ACTIVITY_SCALE_STYLE } from './token-activity-shared.js'

const ACTIVITY_DAY_MS = 86_400_000

interface Props {
  model: ActivityGridModel
  /** 方格边长（px），由容器可用尺寸决定。 */
  cellPx?: number
}

let { model, cellPx = 14 }: Props = $props()
let activeStart = $state<number | null>(null)

const GAP_PX = 4
const MIN_TIME_LABEL_GAP_PX = 56
const MIN_DAY_LABEL_GAP_PX = 64
const MIN_COARSE_LABEL_GAP_PX = 64
// 为 12px 的中英文日期（如「12月28日」）预留尾端宽度。
const MIN_TRAILING_LABEL_PX = 56

// 刻度按严格所选窗口的实际跨度与单列跨度分类：
// - 总跨度 ≤ 24h（如 6h、24h）：按像素间距标时刻（HH:mm），跨本地午夜也不退化成两天日期，与右侧折线图呼应；
// - 总跨度 > 24h 且单列 < 24h（如 3d、7d、15d）：标首列与自然日切换列，并按像素间距节流防止相邻日期重叠；
// - 单列 ≥ 24h（如 30d、90d、1y、2y）：按像素间距标日期。
// 所有分支对非首列保留右端最小剩余宽度，防止尾部标签被裁切。
const colLabels = $derived.by(() => {
  const first = model.cells[0]
  const last = model.cells.at(-1)
  if (!first || !last) return []

  const pitch = cellPx + GAP_PX
  const totalSpanMs = last.start + model.bucketMs - first.start
  const colSpanMs = model.bucketMs * Math.max(1, model.rowCount)
  const hasTrailingRoom = (index: number) =>
    index === 0 || (model.colCount - index) * pitch - GAP_PX >= MIN_TRAILING_LABEL_PX

  if (totalSpanMs <= ACTIVITY_DAY_MS) {
    const step = Math.max(1, Math.ceil(MIN_TIME_LABEL_GAP_PX / pitch))
    return model.colStarts.map((start, index) =>
      hasTrailingRoom(index) && index % step === 0 ? formatMinuteTime(start) : null,
    )
  }

  if (colSpanMs < ACTIVITY_DAY_MS) {
    let lastLabelIndex = Number.NEGATIVE_INFINITY
    return model.colStarts.map((start, index) => {
      if (!hasTrailingRoom(index)) return null
      const previous = model.colStarts[index - 1]
      const startsDay = previous == null || new Date(previous).toDateString() !== new Date(start).toDateString()
      if (!startsDay || (index - lastLabelIndex) * pitch < MIN_DAY_LABEL_GAP_PX) return null
      lastLabelIndex = index
      return formatMonthDay(start)
    })
  }

  const step = Math.max(1, Math.ceil(MIN_COARSE_LABEL_GAP_PX / pitch))
  return model.colStarts.map((start, index) =>
    hasTrailingRoom(index) && index % step === 0 ? formatMonthDay(start) : null,
  )
})
</script>

<div class="token-activity flex w-full min-w-0 flex-col items-center" style={TOKEN_ACTIVITY_SCALE_STYLE}>
  <div class="flex max-w-full flex-col items-start">
    <div
      class="grid w-fit gap-1"
      style="grid-template-columns:repeat({model.colCount},{cellPx}px);grid-auto-rows:{cellPx}px"
      role="group"
      aria-label={m.stats_token_activity()}>
      {#each model.cells as cell (cell.start)}
        {@const label = formatActivityCellText(cell, model.bucketMs)}
        <Tooltip.Root
          bind:open={
            () => activeStart === cell.start,
            (open) => {
              if (open) activeStart = cell.start
              else if (activeStart === cell.start) activeStart = null
            }
          }
          disableCloseOnTriggerClick>
          <Tooltip.Trigger
            type="button"
            class="token-activity-cell cursor-default rounded-[3px] bg-secondary p-0"
            style="grid-column:{cell.col + 1};grid-row:{cell.row + 1};--t:{cell.intensity ?? 0}"
            data-intensity={cell.intensity ?? undefined}
            data-start={cell.start}
            onclick={() => (activeStart = cell.start)}
            aria-label={label} />
          <!-- 方格较小：上方提示会盖住上一行方格，信息提示不参与命中测试才能连续悬停。 -->
          <Tooltip.Content
            side="top"
            sideOffset={4}
            collisionPadding={8}
            class="pointer-events-none max-w-[calc(100vw-1rem)] font-technical tabular-nums whitespace-pre-line wrap-anywhere">
            {label}
          </Tooltip.Content>
        </Tooltip.Root>
      {/each}
    </div>
    {#if colLabels.length > 0}
      <div
        class="font-technical mt-1.5 grid w-fit gap-1 overflow-hidden text-xs leading-4 whitespace-nowrap text-muted-foreground tabular-nums"
        style="grid-template-columns:repeat({model.colCount},{cellPx}px)">
        {#each colLabels as label, index (index)}
          {#if label}
            <span style="grid-column-start:{index + 1};grid-row:1">{label}</span>
          {/if}
        {/each}
      </div>
    {/if}
  </div>
</div>

<style>
/* 格子的 DOM 由 Bits UI 组件渲染，scoped 选择器够不到，必须用 :global；没有 data-intensity 的格子保持空格底色。 */
.token-activity :global(.token-activity-cell) {
  box-shadow: inset 0 0 0 1px var(--activity-edge-empty);
  outline: 1.5px solid transparent;
  outline-offset: 0;
  transition-property: background-color, outline-color, box-shadow;
  transition-duration: 300ms, 140ms, 140ms;
  transition-timing-function: cubic-bezier(0.33, 1, 0.68, 1), cubic-bezier(0.2, 0, 0, 1), cubic-bezier(0.2, 0, 0, 1);
}

.token-activity :global(.token-activity-cell[data-intensity]) {
  background-color: color-mix(in oklch, var(--activity-high) calc(var(--t) * 100%), var(--activity-low));
  box-shadow: inset 0 0 0 1px var(--activity-edge-active);
}

.token-activity :global(.token-activity-cell:hover) {
  position: relative;
  z-index: 1;
  outline-color: color-mix(in oklch, var(--foreground) 72%, transparent);
}

.token-activity :global(.token-activity-cell:focus-visible) {
  position: relative;
  z-index: 2;
  outline: 1.5px solid var(--ring);
  outline-offset: 1px;
}

@media (prefers-reduced-motion: reduce) {
  .token-activity :global(.token-activity-cell) {
    transition-duration: 0.01ms;
  }
}
</style>
