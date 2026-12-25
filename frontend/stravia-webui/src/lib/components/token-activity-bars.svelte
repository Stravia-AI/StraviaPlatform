<script lang="ts">
import * as m from '#lib/paraglide/messages.js'
import * as Tooltip from '#lib/components/ui/tooltip/index.js'
import { formatCompactCount, formatMinuteTime, formatMonthDay, formatNumber } from '#lib/format.js'
import { computeMetricAxis, estimateAxisLabelWidthPx, type ActivityGridModel } from '#lib/stats-chart.js'
import { formatActivityCellText } from './token-activity-shared.js'

interface Props {
  model: ActivityGridModel
  /** 容器可用宽度（px），用于按像素步长计算底部时间标签密度。 */
  widthPx?: number
}

let { model, widthPx = 0 }: Props = $props()
let activeStart = $state<number | null>(null)

const DAY_MS = 86_400_000
// 短标签与右侧 LatencySpeedChart 的默认 left: 44、top: 20、bottom: 28 对齐；长标签（如 `5000万`）按实际内容自动扩展。
const MIN_Y_AXIS_WIDTH_PX = 44
const MIN_LABEL_GAP_PX = 64
const MIN_TRAILING_LABEL_PX = 56

const axis = $derived(
  computeMetricAxis(
    model.cells.map((cell) => cell.tokens),
    { anchorZero: true, targetIntervals: 2 },
  ),
)
const formattedTicks = $derived(axis.ticks.map((tick) => ({ tick, label: formatAxisTick(tick) })))
const yAxisWidthPx = $derived(
  estimateAxisLabelWidthPx(
    formattedTicks.map((item) => item.label),
    { minWidthPx: MIN_Y_AXIS_WIDTH_PX, maxWidthPx: 108, gapPx: 12, fontSizePx: 12, mono: true },
  ),
)
// 刻度文本使用 Tailwind `text-xs` + `pr-2`（均以 rem 缩放），轨道宽度同步转成 rem 避免根字号放大时裁切。
const yAxisWidthRem = $derived(`${yAxisWidthPx / 16}rem`)
const maxDomain = $derived(axis.domain[1] > 0 ? axis.domain[1] : 1)
const colCount = $derived(model.cells.length)
const denseBars = $derived(colCount > 32)

function tickRatio(tick: number): number {
  return Math.max(0, Math.min(100, (tick / maxDomain) * 100))
}

function formatAxisTick(value: number): string {
  if (value >= 1_000 || Number.isInteger(value)) return formatCompactCount(value, 3)
  return formatNumber(value)
}

function barHeightStyle(tokens: number): string {
  const pct = Math.min(100, (tokens / maxDomain) * 100)
  return `height:max(3px,${Number(pct.toFixed(2))}%)`
}

const xLabels = $derived.by(() => {
  const first = model.cells[0]
  const last = model.cells.at(-1)
  if (!first || !last || colCount === 0) return []

  const plotWidthPx = Math.max(0, widthPx - yAxisWidthPx)
  const pitch = plotWidthPx > 0 ? plotWidthPx / colCount : 0
  const totalSpanMs = last.start + model.bucketMs - first.start
  const formatLabel = totalSpanMs <= DAY_MS ? formatMinuteTime : formatMonthDay
  const step = pitch > 0 ? Math.max(1, Math.ceil(MIN_LABEL_GAP_PX / pitch)) : Math.max(1, colCount)
  const hasTrailingRoom = (index: number) => index === 0 || (colCount - index) * pitch >= MIN_TRAILING_LABEL_PX

  const labels: { index: number; label: string }[] = []
  for (let index = 0; index < colCount; index += step) {
    if (!hasTrailingRoom(index)) continue
    labels.push({ index, label: formatLabel(model.cells[index].start) })
  }
  return labels
})
</script>

<div class="token-activity-bars flex h-full w-full min-w-0 flex-col overflow-hidden pt-5">
  <div class="grid min-h-0 flex-1" style:grid-template-columns="{yAxisWidthRem} minmax(0,1fr)">
    <div class="relative select-none" aria-hidden="true">
      {#each formattedTicks as item (item.tick)}
        <span
          class="font-technical absolute right-0 translate-y-1/2 pr-2 text-right text-xs leading-none whitespace-nowrap text-muted-foreground tabular-nums"
          style="bottom:{tickRatio(item.tick)}%">
          {item.label}
        </span>
      {/each}
    </div>

    <div class="relative min-h-0 min-w-0">
      <div class="pointer-events-none absolute inset-0" aria-hidden="true">
        {#each axis.ticks as tick (tick)}
          <div
            class={['absolute inset-x-0 border-t', tick === 0 ? 'border-border/75' : 'border-border/50']}
            style="bottom:{tickRatio(tick)}%">
          </div>
        {/each}
      </div>

      <div
        class={['relative z-10 grid h-full w-full items-end', denseBars ? 'gap-0.5' : 'gap-1']}
        style={colCount > 0 ? `grid-template-columns:repeat(${colCount},minmax(0,1fr))` : undefined}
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
              class="token-activity-cell flex h-full w-full min-w-0 cursor-default items-end justify-center rounded-t-[3px] p-0"
              data-intensity={cell.intensity ?? undefined}
              data-start={cell.start}
              onclick={() => (activeStart = cell.start)}
              aria-label={label}>
              {#if cell.tokens != null && cell.tokens > 0}
                <span
                  class="token-activity-bar token-activity-bar--active block w-full max-w-7 rounded-t-[3px]"
                  style={barHeightStyle(cell.tokens)}
                  aria-hidden="true"></span>
              {:else if cell.tokens === 0}
                <span
                  class="token-activity-bar token-activity-bar--zero block h-[2px] w-full max-w-7 rounded-t-[1px] bg-secondary"
                  aria-hidden="true"></span>
              {:else}
                <span
                  class="token-activity-bar token-activity-bar--unknown block h-[2px] w-full max-w-7"
                  aria-hidden="true"></span>
              {/if}
            </Tooltip.Trigger>
            <!-- 柱体紧邻排布：信息提示不参与命中测试才能横向连续扫查。 -->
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
    </div>
  </div>

  <div class="grid h-7 shrink-0" style:grid-template-columns="{yAxisWidthRem} minmax(0,1fr)">
    <div aria-hidden="true"></div>
    <div class="relative min-w-0 overflow-hidden" aria-hidden="true">
      {#each xLabels as item (item.index)}
        <span
          class="font-technical absolute top-2 text-xs leading-3 whitespace-nowrap text-muted-foreground tabular-nums"
          style="left:{(item.index / colCount) * 100}%">
          {item.label}
        </span>
      {/each}
    </div>
  </div>
</div>

<style>
.token-activity-bars :global(.token-activity-cell) {
  transition-property: background-color;
  transition-duration: 140ms;
  transition-timing-function: cubic-bezier(0.2, 0, 0, 1);
}

.token-activity-bars :global(.token-activity-cell:hover) {
  background-color: color-mix(in oklch, var(--foreground) 3.5%, transparent);
}

.token-activity-bars :global(.token-activity-cell:focus-visible) {
  position: relative;
  z-index: 2;
  outline: 1.5px solid var(--ring);
  outline-offset: -1px;
}

.token-activity-bars :global(.token-activity-bar) {
  outline: 1.5px solid transparent;
  outline-offset: 0;
  transition-property: background-color, border-color, outline-color, height;
  transition-duration: 140ms, 140ms, 140ms, 300ms;
  transition-timing-function: cubic-bezier(0.2, 0, 0, 1);
}

.token-activity-bars :global(.token-activity-bar--active) {
  background-color: var(--chart-1);
}

.token-activity-bars :global(.token-activity-cell:hover .token-activity-bar--active) {
  background-color: color-mix(in oklch, var(--chart-1) 82%, var(--foreground));
  outline-color: color-mix(in oklch, var(--foreground) 68%, transparent);
}

.token-activity-bars :global(.token-activity-bar--zero) {
  box-shadow: inset 0 0 0 1px color-mix(in oklch, var(--foreground) 10%, transparent);
}

.token-activity-bars :global(.token-activity-cell:hover .token-activity-bar--zero) {
  background-color: color-mix(in oklch, var(--secondary), var(--foreground) 16%);
  outline-color: color-mix(in oklch, var(--foreground) 55%, transparent);
}

.token-activity-bars :global(.token-activity-bar--unknown) {
  border-top: 2px dashed color-mix(in oklch, var(--muted-foreground) 45%, transparent);
}

.token-activity-bars :global(.token-activity-cell:hover .token-activity-bar--unknown) {
  border-top-color: color-mix(in oklch, var(--foreground) 72%, transparent);
}

@media (prefers-reduced-motion: reduce) {
  .token-activity-bars :global(.token-activity-cell),
  .token-activity-bars :global(.token-activity-bar) {
    transition-duration: 0.01ms;
  }
}
</style>
