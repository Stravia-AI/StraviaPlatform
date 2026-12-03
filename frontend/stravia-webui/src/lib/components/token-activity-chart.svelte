<script lang="ts">
import { onDestroy } from 'svelte'
import { Axis, Chart, Svg, Tooltip, type ChartState } from 'layerchart'

import * as m from '#lib/paraglide/messages.js'
import { formatCompactCount, formatTime } from '#lib/format.js'
import type { TokenActivityPoint } from '#lib/stats-chart.js'

type TokenActivityChartContext = ChartState<TokenActivityPoint>

interface Props {
  data: TokenActivityPoint[]
  bucketMs: number
  formatBucket?: (value: Date) => string
  onhover?: (start: number | null) => void
}

let { data, bucketMs, formatBucket = formatTime, onhover }: Props = $props()

const uid = $props.id()
const descriptionId = `${uid}-desc`
const clipId = `${uid}-bars`

let context = $state<TokenActivityChartContext>()
let keyboardIndex = $state(0)
let activeStart = $state<number | null>(null)
let touchPointer = false
let lastReportedStart: number | null = null

const activeIndex = $derived(activeStart == null ? -1 : data.findIndex((point) => point.start === activeStart))
const hasActive = $derived(activeIndex >= 0)
const selectedIndex = $derived(
  data.length === 0 ? 0 : activeIndex >= 0 ? activeIndex : Math.max(0, Math.min(keyboardIndex, data.length - 1)),
)
const selectedPoint = $derived(data[selectedIndex])

const xDomain = $derived<[Date, Date] | undefined>(
  data.length > 0 ? [data[0].bucket, new Date(data[data.length - 1].start + bucketMs)] : undefined,
)

const maxTotal = $derived.by(() => {
  let max = 0
  for (const point of data) {
    if (point.total != null && point.total > max) max = point.total
  }
  return max
})
const yDomain = $derived<[number, number]>([0, maxTotal > 0 ? maxTotal * 1.1 : 1])

function emitHover(start: number | null) {
  if (start === lastReportedStart) return
  lastReportedStart = start
  onhover?.(start)
}

onDestroy(() => {
  emitHover(null)
})

$effect(() => {
  if (activeStart != null && activeIndex === -1) {
    context?.tooltip.hide()
    emitHover(null)
  }
})

function formatAxisTick(value: number): string {
  return value > 0 && value < 1 ? '' : formatCompactCount(value)
}

function readout(point: TokenActivityPoint): string {
  const time = formatBucket(point.bucket)
  if (point.total == null) {
    return `${time} · ${m.stats_token_usage_unavailable()}`
  }
  const parts = [
    time,
    `${m.stats_input()}: ${point.input == null ? '—' : formatCompactCount(point.input)}`,
    `${m.stats_output()}: ${point.output == null ? '—' : formatCompactCount(point.output)}`,
    `${m.stats_total()}: ${formatCompactCount(point.total)}`,
  ]
  if (point.cacheRead != null) parts.push(`${m.stats_cache_read()}: ${formatCompactCount(point.cacheRead)}`)
  if (point.cacheWrite != null) parts.push(`${m.stats_cache_write()}: ${formatCompactCount(point.cacheWrite)}`)
  return parts.join(' · ')
}

function slotCenterX(chart: TokenActivityChartContext, point: TokenActivityPoint): number {
  if (!chart.xScale) return 0
  const x0 = Number(chart.xScale(point.bucket))
  const x1 = Number(chart.xScale(new Date(point.start + bucketMs)))
  if (Number.isFinite(x0) && Number.isFinite(x1)) return (x0 + x1) / 2
  return Number.isFinite(x0) ? x0 : 0
}

function showBucket(index: number) {
  if (!context || data.length === 0) return
  const clamped = Math.max(0, Math.min(index, data.length - 1))
  const point = data[clamped]
  keyboardIndex = clamped
  activeStart = point.start
  context.tooltip.show({
    data: point,
    point: { x: slotCenterX(context, point) + context.padding.left, y: context.height / 2 + context.padding.top },
  })
  emitHover(point.start)
}

function clearHover() {
  activeStart = null
  context?.tooltip.hide()
  emitHover(null)
}

function handleBucketPointer(event: PointerEvent, point: TokenActivityPoint, index: number, xCenter: number) {
  if (event.pointerType === 'touch' || !context) return
  keyboardIndex = index
  if (activeStart === point.start && context.tooltip.data === point) return
  activeStart = point.start
  context.tooltip.show({
    data: point,
    point: { x: xCenter + context.padding.left, y: context.height / 2 + context.padding.top },
  })
  emitHover(point.start)
}

function handlePointerLeave(event: PointerEvent) {
  if (event.pointerType === 'touch') return
  clearHover()
}

function onTouchClick(event: MouseEvent & { currentTarget: HTMLDivElement }) {
  if (!touchPointer || !context || data.length === 0 || !context.xScale) return
  touchPointer = false
  const plotX = event.clientX - event.currentTarget.getBoundingClientRect().left - context.padding.left
  let match = -1
  for (let i = 0; i < data.length; i += 1) {
    const x0 = Number(context.xScale(data[i].bucket))
    const x1 = Number(context.xScale(new Date(data[i].start + bucketMs)))
    if (plotX >= x0 && plotX <= x1) {
      match = i
      break
    }
  }
  if (match === -1) {
    match = plotX < 0 ? 0 : data.length - 1
  }
  showBucket(match)
}

function onkeydown(event: KeyboardEvent) {
  const next =
    event.key === 'Home'
      ? 0
      : event.key === 'End'
        ? data.length - 1
        : event.key === 'ArrowLeft'
          ? selectedIndex - 1
          : event.key === 'ArrowRight'
            ? selectedIndex + 1
            : undefined
  if (next != null) {
    event.preventDefault()
    showBucket(next)
  } else if (event.key === 'Escape') {
    clearHover()
  }
}

interface BarLayout {
  x0: number
  slotW: number
  highlightX: number
  highlightW: number
  barX: number
  barW: number
  topR: number
  inputY: number
  inputH: number
  outputY: number
  outputH: number
}

function computeBarLayout(
  chart: TokenActivityChartContext,
  point: TokenActivityPoint,
  baselineY: number,
): BarLayout | null {
  if (!chart.xScale || !chart.yScale || chart.width <= 0 || baselineY <= 0) return null
  const x0 = Number(chart.xScale(point.bucket))
  const x1 = Number(chart.xScale(new Date(point.start + bucketMs)))
  if (!Number.isFinite(x0) || !Number.isFinite(x1)) return null

  const rawSlotW = Math.max(0, x1 - x0)
  const slotW = Math.max(1, rawSlotW)
  const gap = slotW > 6 ? Math.min(3, slotW * 0.22) : slotW > 3 ? 1 : 0
  const barW = Math.min(28, Math.max(1, slotW - gap))
  const barX = Math.max(0, Math.min(chart.width - barW, x0 + (rawSlotW - barW) / 2))
  const topR = barW > 4 ? Math.min(2, barW / 2) : 0
  const hitW = rawSlotW > 0 ? rawSlotW : 1
  const highlightW = Math.min(hitW, barW + 12)
  const highlightX =
    highlightW < hitW ? Math.max(x0, Math.min(x0 + hitW - highlightW, barX + (barW - highlightW) / 2)) : x0

  const empty: BarLayout = {
    x0,
    slotW: hitW,
    highlightX,
    highlightW,
    barX,
    barW,
    topR,
    inputY: baselineY,
    inputH: 0,
    outputY: baselineY,
    outputH: 0,
  }

  if (point.total == null || point.total <= 0) return empty

  const inputVal = Math.max(0, point.input ?? 0)
  const outputVal = Math.max(0, point.output ?? 0)
  const totalVal = inputVal + outputVal
  if (totalVal <= 0) return empty

  const yTotalTop = Number(chart.yScale(totalVal))
  if (!Number.isFinite(yTotalTop)) return null
  const rawTotalH = Math.max(0, baselineY - yTotalTop)

  if (inputVal > 0 && outputVal === 0) {
    const inputH = Math.max(1, rawTotalH)
    return { ...empty, inputY: Math.max(0, baselineY - inputH), inputH }
  }

  if (inputVal === 0 && outputVal > 0) {
    const outputH = Math.max(1, rawTotalH)
    return { ...empty, outputY: Math.max(0, baselineY - outputH), outputH }
  }

  const yInputTop = Number(chart.yScale(inputVal))
  const rawInputH = Number.isFinite(yInputTop) ? Math.max(0, baselineY - yInputTop) : rawTotalH / 2
  if (rawTotalH >= 2) {
    const inputH = Math.max(1, Math.min(rawTotalH - 1, rawInputH))
    const outputH = rawTotalH - inputH
    const inputY = baselineY - inputH
    const outputY = Math.max(0, inputY - outputH)
    return { ...empty, inputY, inputH, outputY, outputH }
  }

  return { ...empty, inputY: Math.max(0, baselineY - 1), inputH: 1, outputY: Math.max(0, baselineY - 2), outputH: 1 }
}
</script>

<!-- 指针已选中触点所在桶，不能在随后聚焦时重置为首桶。 -->
<div
  class="h-full min-w-0"
  role="slider"
  tabindex="0"
  aria-label={m.stats_token_activity_chart()}
  aria-describedby={descriptionId}
  aria-valuemin={0}
  aria-valuemax={Math.max(0, data.length - 1)}
  aria-valuenow={selectedIndex}
  aria-valuetext={selectedPoint ? readout(selectedPoint) : undefined}
  onfocus={(event) => {
    if (event.currentTarget.matches(':focus-visible')) showBucket(0)
  }}
  onpointerdown={(event) => {
    touchPointer = event.pointerType === 'touch'
  }}
  onpointercancel={() => {
    touchPointer = false
  }}
  onpointerleave={handlePointerLeave}
  onclick={onTouchClick}
  onblur={clearHover}
  {onkeydown}>
  <span id={descriptionId} class="sr-only">{m.stats_chart_keyboard_help()}</span>
  <Chart
    {data}
    x="bucket"
    y="total"
    {xDomain}
    {yDomain}
    padding={{ top: 20, right: 16, bottom: 28, left: 48 }}
    tooltipContext={{ mode: 'manual' }}
    bind:context>
    {#snippet children({ context: chart }: { context: TokenActivityChartContext })}
      {@const rawBaseline = chart.yScale ? Number(chart.yScale(0)) : chart.height}
      {@const baselineY = Number.isFinite(rawBaseline) ? rawBaseline : chart.height}
      <Svg>
        <defs>
          <clipPath id={clipId}>
            <rect x="0" y="-2" width={Math.max(0, chart.width)} height={Math.max(0, baselineY + 2)} />
          </clipPath>
        </defs>
        <Axis
          placement="left"
          role="group"
          aria-label={m.stats_token_activity_axis()}
          grid
          ticks={3}
          format={formatAxisTick}
          tickLabelProps={{ fontSize: 11 }} />
        <text x="-8" y="-8" text-anchor="end" class="fill-muted-foreground text-[11px]">tok</text>
        <Axis
          placement="bottom"
          ticks={6}
          format={formatBucket}
          tickOcclusion={{ priority: 'start-end', padding: 8 }}
          tickLabelProps={{ fontSize: 11 }} />
        <g data-slot="activity-bars" role="presentation" onpointerleave={handlePointerLeave}>
          {#each data as point, index (point.start)}
            {@const bar = computeBarLayout(chart, point, baselineY)}
            {#if bar}
              {@const isActive = activeStart === point.start}
              <g
                data-bucket-start={point.start}
                data-unknown={point.total == null ? 'true' : undefined}
                data-active={isActive ? 'true' : undefined}>
                <rect
                  x={bar.highlightX}
                  y={0}
                  width={bar.highlightW}
                  height={Math.max(0, baselineY)}
                  rx={bar.highlightW < bar.slotW ? 2 : 0}
                  fill="var(--accent)"
                  class="activity-highlight pointer-events-none"
                  opacity={isActive ? 0.55 : 0} />
                {#if point.total == null}
                  <g
                    class="activity-bar-group pointer-events-none"
                    opacity={hasActive && !isActive ? 0.45 : 1}
                    aria-hidden="true">
                    {#if bar.barW >= 6}
                      <line
                        x1={bar.barX + 1}
                        x2={bar.barX + bar.barW - 1}
                        y1={baselineY - 1.5}
                        y2={baselineY - 1.5}
                        stroke="var(--muted-foreground)"
                        stroke-width="2"
                        stroke-dasharray="2 2"
                        stroke-linecap="round"
                        opacity="0.7" />
                    {:else}
                      <rect
                        x={bar.barX}
                        y={Math.max(0, baselineY - 2)}
                        width={bar.barW}
                        height={2}
                        fill="var(--muted-foreground)"
                        opacity="0.65" />
                    {/if}
                  </g>
                {:else if bar.inputH > 0 || bar.outputH > 0}
                  <g
                    clip-path={`url(#${clipId})`}
                    class="activity-bar-group pointer-events-none"
                    opacity={hasActive && !isActive ? 0.55 : 1}
                    aria-hidden="true">
                    {#if bar.outputH > 0}
                      <rect
                        data-segment="output"
                        class="activity-bar-segment"
                        x={bar.barX}
                        y={bar.outputY}
                        width={bar.barW}
                        height={bar.inputH > 0 ? bar.outputH + Math.min(bar.topR, bar.inputH) : bar.outputH + bar.topR}
                        rx={bar.topR}
                        ry={bar.topR}
                        fill="var(--chart-3)" />
                    {/if}
                    {#if bar.inputH > 0}
                      <rect
                        data-segment="input"
                        class="activity-bar-segment"
                        x={bar.barX}
                        y={bar.inputY}
                        width={bar.barW}
                        height={bar.outputH > 0 ? bar.inputH : bar.inputH + bar.topR}
                        rx={bar.outputH > 0 ? 0 : bar.topR}
                        ry={bar.outputH > 0 ? 0 : bar.topR}
                        fill="var(--chart-1)" />
                    {/if}
                  </g>
                {/if}
                <rect
                  role="presentation"
                  x={bar.x0}
                  y={0}
                  width={bar.slotW}
                  height={Math.max(0, baselineY)}
                  fill="transparent"
                  onpointerenter={(event) => handleBucketPointer(event, point, index, bar.x0 + bar.slotW / 2)}
                  onpointermove={(event) => handleBucketPointer(event, point, index, bar.x0 + bar.slotW / 2)} />
              </g>
            {/if}
          {/each}
        </g>
      </Svg>
      <Tooltip.Root context={chart} motion="none" fadeDuration={0} props={{ root: { role: 'tooltip' } }}>
        {#snippet children({ data: point }: { data: TokenActivityPoint })}
          <div class="max-w-[calc(100vw-2rem)] font-technical text-xs whitespace-normal tabular-nums">
            <p class="mb-1">{formatBucket(point.bucket)}</p>
            {#if point.total == null}
              <dl class="grid grid-cols-[auto_auto] gap-x-3 gap-y-1">
                <dt>{m.stats_input()}</dt>
                <dd class="text-right">—</dd>
                <dt>{m.stats_output()}</dt>
                <dd class="text-right">—</dd>
                {#if point.cacheRead != null}
                  <dt>{m.stats_cache_read()}</dt>
                  <dd class="text-right">{formatCompactCount(point.cacheRead)}</dd>
                {/if}
                {#if point.cacheWrite != null}
                  <dt>{m.stats_cache_write()}</dt>
                  <dd class="text-right">{formatCompactCount(point.cacheWrite)}</dd>
                {/if}
              </dl>
              <p class="mt-1 max-w-56 text-pretty text-muted-foreground">{m.stats_token_usage_unavailable()}</p>
            {:else}
              <dl class="grid grid-cols-[auto_auto] gap-x-3 gap-y-1">
                <dt class="flex items-center gap-1.5">
                  <span class="size-2 shrink-0 rounded-[2px] bg-chart-1" aria-hidden="true"></span>
                  {m.stats_input()}
                </dt>
                <dd class="text-right">{point.input == null ? '—' : formatCompactCount(point.input)}</dd>
                <dt class="flex items-center gap-1.5">
                  <span class="size-2 shrink-0 rounded-[2px] bg-chart-3" aria-hidden="true"></span>
                  {m.stats_output()}
                </dt>
                <dd class="text-right">{point.output == null ? '—' : formatCompactCount(point.output)}</dd>
                <dt class="border-t border-border/50 pt-1 font-medium">{m.stats_total()}</dt>
                <dd class="border-t border-border/50 pt-1 text-right font-medium">{formatCompactCount(point.total)}</dd>
                {#if point.cacheRead != null}
                  <dt>{m.stats_cache_read()}</dt>
                  <dd class="text-right">{formatCompactCount(point.cacheRead)}</dd>
                {/if}
                {#if point.cacheWrite != null}
                  <dt>{m.stats_cache_write()}</dt>
                  <dd class="text-right">{formatCompactCount(point.cacheWrite)}</dd>
                {/if}
              </dl>
            {/if}
          </div>
        {/snippet}
      </Tooltip.Root>
    {/snippet}
  </Chart>
</div>

<style>
.activity-highlight,
.activity-bar-group {
  transition-property: opacity;
  transition-duration: 140ms;
  transition-timing-function: cubic-bezier(0.2, 0, 0, 1);
}

.activity-bar-segment {
  transition-property: y, height;
  transition-duration: 300ms;
  transition-timing-function: cubic-bezier(0.33, 1, 0.68, 1);
}

@media (prefers-reduced-motion: reduce) {
  .activity-highlight,
  .activity-bar-group,
  .activity-bar-segment {
    transition-duration: 0.01ms;
  }
}
</style>
