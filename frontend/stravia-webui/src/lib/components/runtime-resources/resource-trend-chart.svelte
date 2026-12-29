<script lang="ts">
import * as m from '#lib/paraglide/messages.js'
import { estimateAxisLabelWidthPx } from '#lib/stats-chart.js'
import {
  buildGapAwareSeriesGeometry,
  computeZeroAnchoredAxis,
  findNearestTimestampIndex,
  isFiniteReading,
  type SeriesGeometry,
  type TrendSeriesDef,
} from '#lib/runtime-resources.js'
import { cn } from '#lib/utils.js'

interface Props {
  title: string
  subtitle?: string
  ariaLabel: string
  series: readonly TrendSeriesDef[]
  timestamps: readonly number[]
  xDomain: readonly [number, number]
  gapThresholdMs: number
  hoverSnapMs?: number
  yMaxCap?: number
  yFloor?: number
  formatYTick: (value: number) => string
  formatValue: (value: number | null) => string
  formatXTick: (ms: number) => string
  formatTooltipTime: (ms: number) => string
  hoverAtMs?: number | null
  onHoverChange?: (ms: number | null) => void
  emptyLabel: string
  height?: number
}

let {
  title,
  subtitle,
  ariaLabel,
  series,
  timestamps,
  xDomain,
  gapThresholdMs,
  hoverSnapMs,
  yMaxCap,
  yFloor = 1,
  formatYTick,
  formatValue,
  formatXTick,
  formatTooltipTime,
  hoverAtMs = null,
  onHoverChange,
  emptyLabel,
  height = 136,
}: Props = $props()

const uid = $props.id()
const descId = `${uid}-desc`
const MIN_PAD_LEFT = 54
const PAD_RIGHT = 10
const PAD_TOP = 8
const PAD_BOTTOM = 22

let measuredWidth = $state(0)
let localActive = $state(false)
let keyboardIndex = $state(0)

const svgWidth = $derived(measuredWidth > 0 ? measuredWidth : 360)

const allNumericValues = $derived.by(() => {
  const out: number[] = []
  for (const s of series) {
    for (const v of s.values) {
      if (isFiniteReading(v) && v >= 0) out.push(v)
    }
    if (s.peaks) {
      for (const p of s.peaks) {
        if (isFiniteReading(p) && p >= 0) out.push(p)
      }
    }
  }
  return out
})

const hasAnyData = $derived(allNumericValues.length > 0 && timestamps.length > 0)

const yAxis = $derived(
  computeZeroAnchoredAxis(allNumericValues, { targetIntervals: 2, maxCap: yMaxCap, floor: yFloor }),
)
const formattedYTicks = $derived(yAxis.ticks.map((tick) => ({ tick, label: formatYTick(tick) })))
const padLeft = $derived(
  estimateAxisLabelWidthPx(
    formattedYTicks.map((item) => item.label),
    { minWidthPx: MIN_PAD_LEFT, maxWidthPx: 108, gapPx: 12, fontSizePx: 11, mono: true },
  ),
)
const plotWidth = $derived(Math.max(40, svgWidth - padLeft - PAD_RIGHT))
const plotHeight = $derived(Math.max(40, height - PAD_TOP - PAD_BOTTOM))

const xSpan = $derived(Math.max(1, xDomain[1] - xDomain[0]))
const ySpan = $derived(Math.max(1e-9, yAxis.domain[1] - yAxis.domain[0]))

function mapX(at: number): number {
  return padLeft + ((at - xDomain[0]) / xSpan) * plotWidth
}

function mapY(val: number): number {
  const clamped = Math.max(yAxis.domain[0], Math.min(yAxis.domain[1], val))
  return PAD_TOP + plotHeight - ((clamped - yAxis.domain[0]) / ySpan) * plotHeight
}

const xTicks = $derived.by(() => {
  const count = Math.max(2, Math.min(5, Math.floor(plotWidth / 96) + 1))
  const list: { at: number; x: number; label: string }[] = []
  for (let i = 0; i < count; i += 1) {
    const ratio = count === 1 ? 0 : i / (count - 1)
    const at = xDomain[0] + ratio * xSpan
    list.push({ at, x: mapX(at), label: formatXTick(at) })
  }
  return list
})

const renderedSeries = $derived.by((): Array<{ def: TrendSeriesDef; geometry: SeriesGeometry; gradientId: string }> => {
  if (!hasAnyData) return []
  return series.map((def, idx) => ({
    def,
    gradientId: `${uid}-area-${idx}`,
    geometry: buildGapAwareSeriesGeometry({
      timestamps,
      values: def.values,
      peaks: def.peaks,
      xDomain,
      yDomain: yAxis.domain,
      plotLeft: padLeft,
      plotTop: PAD_TOP,
      plotWidth,
      plotHeight,
      gapThresholdMs,
      includeArea: def.areaFill,
    }),
  }))
})

const activeIndex = $derived.by(() => {
  if (hoverAtMs == null || timestamps.length === 0) return -1
  return findNearestTimestampIndex(timestamps, hoverAtMs, hoverSnapMs ?? gapThresholdMs)
})

const activeTimestamp = $derived(activeIndex >= 0 ? timestamps[activeIndex] : null)
const activeX = $derived(
  activeTimestamp != null
    ? mapX(activeTimestamp)
    : hoverAtMs != null && hoverAtMs >= xDomain[0] && hoverAtMs <= xDomain[1]
      ? mapX(hoverAtMs)
      : null,
)
const tooltipOnLeft = $derived(activeX != null && activeX > padLeft + plotWidth * 0.56)

const activeValueText = $derived.by(() => {
  if (activeIndex < 0 || activeTimestamp == null) return undefined
  const parts = series.map((s) => `${s.label}: ${formatValue(s.values[activeIndex] ?? null)}`)
  return `${formatTooltipTime(activeTimestamp)} · ${parts.join(' · ')}`
})

function handlePointerMove(event: PointerEvent) {
  if (!hasAnyData) return
  const rect = event.currentTarget instanceof Element ? event.currentTarget.getBoundingClientRect() : null
  if (!rect || rect.width <= 0) return
  const relX = event.clientX - rect.left
  const clampedPlotX = Math.max(0, Math.min(plotWidth, relX - padLeft))
  const targetMs = xDomain[0] + (clampedPlotX / plotWidth) * xSpan
  const idx = findNearestTimestampIndex(timestamps, targetMs, hoverSnapMs ?? gapThresholdMs)
  localActive = true
  if (idx >= 0) {
    keyboardIndex = idx
    onHoverChange?.(timestamps[idx])
  } else {
    onHoverChange?.(targetMs)
  }
}

function handlePointerLeave() {
  localActive = false
  onHoverChange?.(null)
}

function handleFocus() {
  if (!hasAnyData) return
  localActive = true
  const clamped = Math.max(0, Math.min(keyboardIndex, timestamps.length - 1))
  keyboardIndex = clamped
  onHoverChange?.(timestamps[clamped])
}

function handleBlur() {
  localActive = false
  onHoverChange?.(null)
}

function handleKeydown(event: KeyboardEvent) {
  if (!hasAnyData) return
  const current = activeIndex >= 0 ? activeIndex : keyboardIndex
  let next: number | undefined
  if (event.key === 'Home') next = 0
  else if (event.key === 'End') next = timestamps.length - 1
  else if (event.key === 'ArrowLeft') next = Math.max(0, current - 1)
  else if (event.key === 'ArrowRight') next = Math.min(timestamps.length - 1, current + 1)
  else if (event.key === 'Escape') {
    localActive = false
    onHoverChange?.(null)
    return
  }
  if (next != null) {
    event.preventDefault()
    localActive = true
    keyboardIndex = next
    onHoverChange?.(timestamps[next])
  }
}
</script>

<div class="flex min-w-0 flex-col gap-1.5">
  <div class="flex flex-wrap items-baseline justify-between gap-x-3 gap-y-1">
    <div class="flex min-w-0 flex-wrap items-baseline gap-x-3 gap-y-0.5">
      <h4 class="text-sm font-medium text-foreground">{title}</h4>
      {#if subtitle}
        <span class="text-xs text-muted-foreground">{subtitle}</span>
      {/if}
      <div class="flex flex-wrap items-center gap-x-3 gap-y-0.5 text-xs text-muted-foreground">
        {#each series as item (item.key)}
          <span class="inline-flex items-center gap-1.5">
            <svg width="14" height="6" viewBox="0 0 14 6" aria-hidden="true" class="shrink-0">
              <line
                x1="0"
                y1="3"
                x2="14"
                y2="3"
                stroke={item.color}
                stroke-width="1.75"
                stroke-dasharray={item.dashed ? '3 2.5' : undefined}
                stroke-linecap="round" />
            </svg>
            <span>{item.label}</span>
          </span>
        {/each}
      </div>
    </div>
    {#if series.length > 1}
      <div
        class="flex flex-wrap items-center gap-x-3 gap-y-0.5 font-technical text-xs text-muted-foreground tabular-nums">
        {#each series as item (item.key)}
          {@const peak = (item.peaks ?? item.values).reduce<number | null>(
            (max, value) => (value == null ? max : Math.max(max ?? value, value)),
            null,
          )}
          {#if peak != null}
            <span>{item.label} {m.runtime_resources_peak_short({ value: formatValue(peak) })}</span>
          {/if}
        {/each}
      </div>
    {/if}
  </div>

  {#if !hasAnyData}
    <div class="flex h-20 items-center border-t border-border/50 text-xs text-muted-foreground">
      {emptyLabel}
    </div>
  {:else}
    <div
      class="relative min-w-0 select-none rounded-sm focus-visible:outline-none focus-visible:ring-2 focus-visible:ring-ring"
      bind:clientWidth={measuredWidth}
      role="slider"
      tabindex="0"
      aria-label={ariaLabel}
      aria-describedby={descId}
      aria-valuemin={0}
      aria-valuemax={Math.max(0, timestamps.length - 1)}
      aria-valuenow={Math.max(0, activeIndex >= 0 ? activeIndex : keyboardIndex)}
      aria-valuetext={activeValueText}
      onpointermove={handlePointerMove}
      onpointerleave={handlePointerLeave}
      onfocus={handleFocus}
      onblur={handleBlur}
      onkeydown={handleKeydown}>
      <span id={descId} class="sr-only">{m.runtime_resources_chart_keyboard_help()}</span>
      <svg
        width={svgWidth}
        {height}
        viewBox={`0 0 ${svgWidth} ${height}`}
        class="block w-full overflow-visible"
        aria-hidden="true">
        <defs>
          {#each renderedSeries as item (item.def.key)}
            {#if item.def.areaFill}
              <linearGradient id={item.gradientId} x1="0" y1="0" x2="0" y2="1">
                <stop offset="0%" stop-color={item.def.color} stop-opacity="0.16" />
                <stop offset="85%" stop-color={item.def.color} stop-opacity="0.03" />
                <stop offset="100%" stop-color={item.def.color} stop-opacity="0" />
              </linearGradient>
            {/if}
          {/each}
        </defs>

        <!-- Horizontal gridlines and Y ticks -->
        {#each formattedYTicks as item (item.tick)}
          {@const y = mapY(item.tick)}
          <line
            x1={padLeft}
            x2={padLeft + plotWidth}
            y1={y}
            y2={y}
            stroke="var(--border)"
            stroke-opacity="0.55"
            stroke-width="1" />
          <text
            x={padLeft - 8}
            y={y + 3.5}
            text-anchor="end"
            class="fill-muted-foreground font-technical text-[11px] tabular-nums">
            {item.label}
          </text>
        {/each}

        <!-- X ticks -->
        {#each xTicks as tick, idx (`x-${idx}`)}
          <text
            x={tick.x}
            y={height - 4}
            text-anchor={idx === 0 ? 'start' : idx === xTicks.length - 1 ? 'end' : 'middle'}
            class="fill-muted-foreground font-technical text-[11px] tabular-nums">
            {tick.label}
          </text>
        {/each}

        <!-- Peak bands (aggregated day/month views) -->
        {#each renderedSeries as item (item.def.key)}
          {#each item.geometry.bandPaths as d, idx (`${item.def.key}-band-${idx}`)}
            <path {d} fill={item.def.color} fill-opacity="0.14" stroke="none" />
          {/each}
        {/each}

        <!-- Subtle area fills -->
        {#each renderedSeries as item (item.def.key)}
          {#each item.geometry.areaPaths as d, idx (`${item.def.key}-area-${idx}`)}
            <path {d} fill={`url(#${item.gradientId})`} stroke="none" />
          {/each}
        {/each}

        <!-- Main lines and isolated points -->
        {#each renderedSeries as item (item.def.key)}
          {#each item.geometry.linePaths as d, idx (`${item.def.key}-line-${idx}`)}
            <path
              {d}
              fill="none"
              stroke={item.def.color}
              stroke-width="1.75"
              stroke-dasharray={item.def.dashed ? '4 3' : undefined}
              stroke-linecap="round"
              stroke-linejoin="round" />
          {/each}
          {#each item.geometry.isolatedDots as dot, idx (`${item.def.key}-dot-${idx}`)}
            <circle cx={dot.x} cy={dot.y} r="2.75" fill={item.def.color} />
          {/each}
        {/each}

        <!-- Synchronized crosshair and active dots -->
        {#if activeX != null}
          <line
            x1={activeX}
            x2={activeX}
            y1={PAD_TOP}
            y2={PAD_TOP + plotHeight}
            stroke="var(--muted-foreground)"
            stroke-opacity="0.7"
            stroke-width="1"
            stroke-dasharray="3 3" />
          {#if activeIndex >= 0}
            {#each series as item (item.key)}
              {@const val = item.values[activeIndex]}
              {#if isFiniteReading(val)}
                <circle
                  cx={activeX}
                  cy={mapY(val)}
                  r="3.5"
                  fill={item.color}
                  stroke="var(--background)"
                  stroke-width="1.5" />
              {/if}
            {/each}
          {/if}
        {/if}
      </svg>

      {#if localActive && activeIndex >= 0 && activeTimestamp != null && activeX != null}
        <div
          role="tooltip"
          class={cn(
            'pointer-events-none absolute top-1 z-20 w-max max-w-[min(17rem,calc(100%-1rem))] rounded-md border border-border bg-popover px-2.5 py-2 text-xs text-popover-foreground shadow-popover',
          )}
          style:left={tooltipOnLeft ? undefined : `${Math.min(svgWidth - 16, activeX + 10)}px`}
          style:right={tooltipOnLeft ? `${Math.max(4, svgWidth - activeX + 10)}px` : undefined}>
          <p class="mb-1.5 border-b border-border/70 pb-1 font-technical font-medium text-foreground tabular-nums">
            {formatTooltipTime(activeTimestamp)}
          </p>
          <dl class="grid grid-cols-[auto_minmax(0,1fr)] items-baseline gap-x-3 gap-y-1">
            {#each series as item (item.key)}
              {@const avgVal = item.values[activeIndex] ?? null}
              {@const peakVal = item.peaks?.[activeIndex] ?? null}
              <dt class="flex items-center gap-1.5 whitespace-nowrap text-muted-foreground">
                <span class="size-1.5 shrink-0 rounded-full" style:background={item.color} aria-hidden="true"></span>
                <span>{item.label}</span>
              </dt>
              <dd class="text-right font-technical tabular-nums text-foreground">
                <span>{formatValue(avgVal)}</span>
                {#if isFiniteReading(peakVal) && isFiniteReading(avgVal) && peakVal > avgVal * 1.01}
                  <span class="block text-[11px] text-muted-foreground">
                    {m.runtime_resources_peak_short({ value: formatValue(peakVal) })}
                  </span>
                {/if}
              </dd>
            {/each}
          </dl>
        </div>
      {/if}
    </div>
  {/if}
</div>
