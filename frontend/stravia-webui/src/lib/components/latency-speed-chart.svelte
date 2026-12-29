<script lang="ts">
import { Axis, Chart, Circle, Path, Svg, Tooltip, type ChartState } from 'layerchart'

import { chartMotion } from '#lib/chart-motion.svelte.js'
import * as m from '#lib/paraglide/messages.js'
import { formatLatency, formatTime, formatNumber, formatTps } from '#lib/format.js'
import {
  computeMetricAxis,
  estimateAxisLabelWidthPx,
  sampleSmoothCubicY,
  smoothCubicAreaPath,
  smoothCubicPath,
  type ChartXYPoint,
  type LatencyChartPoint,
} from '#lib/stats-chart.js'

type LatencyChartContext = ChartState<LatencyChartPoint>

let { data, formatBucket = formatTime }: { data: LatencyChartPoint[]; formatBucket?: (value: Date) => string } =
  $props()

// 单点散点在窗口或筛选切换时缓动；平滑曲线关闭补间，避免三次贝塞尔变形扭曲。
const motion = chartMotion()

const chartId = $props.id()
const descriptionId = `${chartId}-desc`
const areaGradientId = `${chartId}-ttft-area`

let context = $state<LatencyChartContext>()
let keyboardIndex = $state(0)
const selectedIndex = $derived.by(() => {
  const tooltipIndex = context?.tooltip.data ? data.indexOf(context.tooltip.data as LatencyChartPoint) : -1
  return Math.max(0, Math.min(tooltipIndex >= 0 ? tooltipIndex : keyboardIndex, data.length - 1))
})
const selectedPoint = $derived(data[selectedIndex])
const firstTokenAxis = $derived(computeMetricAxis(data.map((point) => point.firstToken)))
const outputTpsAxis = $derived(computeMetricAxis(data.map((point) => point.outputTps)))
const useMs = $derived(firstTokenAxis.domain[1] < 1)
const leftPaddingPx = $derived(
  estimateAxisLabelWidthPx(
    [
      useMs ? 'ms' : 's',
      ...firstTokenAxis.ticks.map((value) =>
        useMs ? formatNumber(value * 1000) : formatAxisTick(value, firstTokenAxis.ticks),
      ),
    ],
    { minWidthPx: 44, maxWidthPx: 96, gapPx: 14, fontSizePx: 12 },
  ),
)
// 右侧顶部单位标签 `tok/s` 在 x = chart.width + 8 处绘制，默认最小 52px 确保 `tok/s` 与常规刻度均完整留白。
const rightPaddingPx = $derived(
  estimateAxisLabelWidthPx(
    ['tok/s', ...outputTpsAxis.ticks.map((value) => formatAxisTick(value, outputTpsAxis.ticks))],
    { minWidthPx: 52, maxWidthPx: 96, gapPx: 14, fontSizePx: 12 },
  ),
)

function formatAxisTick(value: number, ticks: readonly number[]): string {
  const step = ticks.length >= 2 ? Math.abs(ticks[1] - ticks[0]) : 1
  if (step > 0 && Math.abs(step * 100 - Math.round(step * 100)) > 1e-6) {
    return Number(value.toPrecision(12)).toString()
  }
  return formatNumber(value)
}

// 仅收集有实测值的点用于保界平滑曲线与贴线高亮采样，空桶不断线；单点由独立圆点呈现。
function seriesCoords(chart: LatencyChartContext, metric: 'firstToken' | 'outputTps'): ChartXYPoint[] {
  const scale = metric === 'firstToken' ? chart.yScale : chart.y1Scale
  if (!scale) return []
  const coords: ChartXYPoint[] = []
  for (const point of data) {
    const value = point[metric]
    if (value == null) continue
    const x = Number(chart.xScale(point.bucket))
    const y = Number(scale(value))
    if (Number.isFinite(x) && Number.isFinite(y)) coords.push({ x, y })
  }
  return coords
}

function showBucket(index: number) {
  if (!context || data.length === 0) return
  keyboardIndex = Math.max(0, Math.min(index, data.length - 1))
  context.tooltip.show({
    data: data[keyboardIndex],
    point: {
      x: Number(context.xScale(data[keyboardIndex].bucket)) + context.padding.left,
      y: context.height / 2 + context.padding.top,
    },
  })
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
    context?.tooltip.hide()
  }
}

function firstTokenReading(seconds: number | null): string {
  return formatLatency(seconds == null ? null : seconds * 1000)
}
</script>

<div
  class="stats-trend-chart h-full min-w-0"
  role="slider"
  tabindex="0"
  aria-label={m.stats_latency_speed_chart()}
  aria-describedby={descriptionId}
  aria-valuemin={0}
  aria-valuemax={Math.max(0, data.length - 1)}
  aria-valuenow={selectedIndex}
  aria-valuetext={selectedPoint
    ? `${formatBucket(selectedPoint.bucket)} · ${m.stats_first_token_latency()}: ${firstTokenReading(selectedPoint.firstToken)} · ${m.stats_tps()}: ${formatTps(selectedPoint.outputTps)}`
    : undefined}
  onfocus={() => showBucket(0)}
  onblur={() => context?.tooltip.hide()}
  {onkeydown}>
  <span id={descriptionId} class="sr-only">{m.stats_chart_keyboard_help()}</span>
  <Chart
    {data}
    x="bucket"
    y="firstToken"
    y1="outputTps"
    yDomain={firstTokenAxis.domain}
    y1Domain={outputTpsAxis.domain}
    y1Range={({ height }) => [height, 0]}
    padding={{ top: 20, right: rightPaddingPx, bottom: 28, left: leftPaddingPx }}
    tooltipContext={{ mode: 'bisect-x' }}
    bind:context>
    {#snippet children({ context: chart }: { context: LatencyChartContext })}
      {@const firstTokenCoords = seriesCoords(chart, 'firstToken')}
      {@const outputTpsCoords = seriesCoords(chart, 'outputTps')}
      {@const baselineY = Math.max(0, chart.height)}
      {@const activePoint = chart.tooltip.data as LatencyChartPoint | undefined}
      {@const activeX = activePoint ? Number(chart.xScale(activePoint.bucket)) : Number.NaN}
      {@const hasActiveX = Number.isFinite(activeX)}
      {@const activeFirstTokenY =
        hasActiveX && activePoint?.firstToken != null ? sampleSmoothCubicY(firstTokenCoords, activeX) : null}
      {@const activeOutputTpsY =
        hasActiveX && activePoint?.outputTps != null ? sampleSmoothCubicY(outputTpsCoords, activeX) : null}
      <Svg>
        <defs>
          <linearGradient id={areaGradientId} x1="0" y1="0" x2="0" y2="1">
            <stop offset="0%" stop-color="var(--chart-2)" stop-opacity="0.14" />
            <stop offset="85%" stop-color="var(--chart-2)" stop-opacity="0.02" />
            <stop offset="100%" stop-color="var(--chart-2)" stop-opacity="0" />
          </linearGradient>
        </defs>
        <Axis
          placement="left"
          role="group"
          aria-label={m.stats_first_token_axis()}
          grid
          ticks={firstTokenAxis.ticks}
          format={(value: number) => (useMs ? formatNumber(value * 1000) : formatAxisTick(value, firstTokenAxis.ticks))}
          tickLabelProps={{ fontSize: 12 }} />
        <Axis
          placement="right"
          role="group"
          aria-label={m.stats_tps_axis()}
          scale={chart.y1Scale}
          ticks={outputTpsAxis.ticks}
          format={(value: number) => formatAxisTick(value, outputTpsAxis.ticks)}
          tickLabelProps={{ fontSize: 12 }} />
        <text x="-8" y="-8" text-anchor="end" class="fill-muted-foreground text-xs">{useMs ? 'ms' : 's'}</text>
        <text x={chart.width + 8} y="-8" class="fill-muted-foreground text-xs">tok/s</text>
        <Axis
          placement="bottom"
          ticks={Math.max(2, Math.min(8, Math.floor(chart.width / 104)))}
          format={formatBucket}
          tickOcclusion={{ priority: 'start-end', padding: 8 }}
          tickLabelProps={{ fontSize: 12 }} />
        {#if hasActiveX}
          <line
            data-slot="active-guide"
            x1={activeX}
            x2={activeX}
            y1={0}
            y2={Math.max(0, baselineY)}
            stroke="var(--muted-foreground)"
            stroke-width="1"
            stroke-dasharray="3 3"
            class="pointer-events-none"
            aria-hidden="true" />
        {/if}
        <Path
          pathData={smoothCubicAreaPath(firstTokenCoords, baselineY)}
          aria-hidden="true"
          fill={`url(#${areaGradientId})`}
          stroke="none"
          motion="none" />
        <Path
          pathData={smoothCubicPath(firstTokenCoords)}
          aria-label={m.stats_first_token_latency()}
          fill="none"
          stroke="var(--chart-2)"
          strokeWidth={2}
          stroke-linecap="round"
          stroke-linejoin="round"
          motion="none" />
        <Path
          pathData={smoothCubicPath(outputTpsCoords)}
          aria-label={m.stats_tps()}
          fill="none"
          stroke="var(--chart-1)"
          strokeWidth={1.85}
          stroke-dasharray="5 4"
          stroke-linecap="round"
          stroke-linejoin="round"
          motion="none" />
        {#if firstTokenCoords.length === 1}
          <Circle
            cx={firstTokenCoords[0].x}
            cy={firstTokenCoords[0].y}
            r={3}
            fill="var(--chart-2)"
            aria-hidden="true"
            {motion} />
        {/if}
        {#if outputTpsCoords.length === 1}
          <Circle
            cx={outputTpsCoords[0].x}
            cy={outputTpsCoords[0].y}
            r={3}
            fill="var(--chart-1)"
            aria-hidden="true"
            {motion} />
        {/if}
        {#if activeFirstTokenY != null}
          <circle
            data-slot="active-dot"
            cx={activeX}
            cy={activeFirstTokenY}
            r={3.5}
            fill="var(--chart-2)"
            stroke="var(--background)"
            stroke-width="1.75"
            class="pointer-events-none"
            aria-hidden="true" />
        {/if}
        {#if activeOutputTpsY != null}
          <circle
            data-slot="active-dot"
            cx={activeX}
            cy={activeOutputTpsY}
            r={3.5}
            fill="var(--chart-1)"
            stroke="var(--background)"
            stroke-width="1.75"
            class="pointer-events-none"
            aria-hidden="true" />
        {/if}
      </Svg>
      <Tooltip.Root
        context={chart}
        variant="none"
        contained="window"
        motion="none"
        fadeDuration={0}
        props={{ root: { role: 'tooltip' } }}
        class="rounded-lg border border-border bg-popover px-3 py-2.5 text-popover-foreground shadow-popover">
        {#snippet children({ data: point }: { data: LatencyChartPoint })}
          <div class="w-max min-w-[min(12rem,calc(100vw-3.5rem))] max-w-[min(18rem,calc(100vw-3.5rem))] text-xs">
            <p class="mb-2 border-b border-border/70 pb-1.5 font-technical font-medium text-foreground tabular-nums">
              {formatBucket(point.bucket)}
            </p>
            <dl class="grid grid-cols-[minmax(0,1fr)_auto] items-center gap-x-4 gap-y-1.5">
              <dt class="flex items-center gap-2 font-sans text-foreground">
                <span class="w-4 shrink-0 border-t-2 border-chart-2" aria-hidden="true"></span>
                <span>{m.stats_first_token_latency()}</span>
              </dt>
              <dd class="text-right font-technical font-medium text-foreground tabular-nums">
                {firstTokenReading(point.firstToken)}
              </dd>
              <dt class="flex items-center gap-2 font-sans text-foreground">
                <span class="w-4 shrink-0 border-t-2 border-dashed border-chart-1" aria-hidden="true"></span>
                <span>{m.stats_tps()}</span>
              </dt>
              <dd class="text-right font-technical font-medium text-foreground tabular-nums">
                {formatTps(point.outputTps)}
              </dd>
            </dl>
          </div>
        {/snippet}
      </Tooltip.Root>
    {/snippet}
  </Chart>
</div>

<style>
.stats-trend-chart :global(.lc-grid-y-rule),
.stats-trend-chart :global(.lc-grid-x-rule) {
  stroke: color-mix(in oklch, var(--border) 80%, transparent);
}

.stats-trend-chart :global(.lc-axis-tick-label) {
  fill: var(--muted-foreground);
  font-variant-numeric: tabular-nums;
}
</style>
