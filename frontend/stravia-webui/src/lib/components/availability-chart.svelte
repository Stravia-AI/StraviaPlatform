<script lang="ts">
import { Axis, Chart, Circle, Path, Svg, Tooltip, type ChartState } from 'layerchart'

import { chartMotion } from '#lib/chart-motion.svelte.js'
import * as m from '#lib/paraglide/messages.js'
import { formatCompactCount, formatNumber, formatPercent, formatTime } from '#lib/format.js'
import {
  computeAvailabilityAxis,
  sampleSmoothCubicY,
  smoothCubicBandPath,
  smoothCubicPath,
  type AvailabilityChartPoint,
  type AvailabilityMode,
  type ChartBandPoint,
  type ChartXYPoint,
} from '#lib/stats-chart.js'

type AvailabilityChartContext = ChartState<AvailabilityChartPoint>
type AvailabilitySeries = 'final' | 'firstPass' | 'upstreamAttemptSuccess'

let {
  points,
  mode = 'request',
  formatBucket = formatTime,
}: { points: AvailabilityChartPoint[]; mode?: AvailabilityMode; formatBucket?: (value: Date) => string } = $props()

// 单点散点在窗口或筛选切换时缓动；平滑曲线关闭补间，避免三次贝塞尔变形扭曲。
const motion = chartMotion()

let context = $state<AvailabilityChartContext>()
let keyboardIndex = $state(0)
let touchPointer = false
const selectedIndex = $derived.by(() => {
  const tooltipIndex = context?.tooltip.data ? points.indexOf(context.tooltip.data as AvailabilityChartPoint) : -1
  return Math.max(0, Math.min(tooltipIndex >= 0 ? tooltipIndex : keyboardIndex, points.length - 1))
})
const selectedPoint = $derived(points[selectedIndex])
const descriptionId = $props.id()

// 顶部锁定 100%，底部按整数百分比阶梯收紧并留出呼吸空间，让高位细微波动清晰可读。
const axis = $derived(computeAvailabilityAxis(points, mode))

// 仅收集有实测值的点用于保界平滑曲线与贴线高亮采样，空桶不断线；单点由独立圆点呈现。
function seriesCoords(chart: AvailabilityChartContext, series: AvailabilitySeries): ChartXYPoint[] {
  const scale = chart.yScale
  if (!scale) return []
  const coords: ChartXYPoint[] = []
  for (const point of points) {
    const value = point[series]
    if (value == null) continue
    const x = Number(chart.xScale(point.bucket))
    const y = Number(scale(value))
    if (Number.isFinite(x) && Number.isFinite(y)) coords.push({ x, y })
  }
  return coords
}

/** 两线之间的自动恢复差值带，仅取最终成功率与一次通过率均已知的实测桶生成连续平滑填充。 */
function bandPath(chart: AvailabilityChartContext): string {
  const scale = chart.yScale
  if (!scale) return ''
  const bandPoints: ChartBandPoint[] = []
  for (const point of points) {
    if (point.final == null || point.firstPass == null) continue
    const x = Number(chart.xScale(point.bucket))
    const yUpper = Number(scale(point.final))
    const yLower = Number(scale(point.firstPass))
    if (Number.isFinite(x) && Number.isFinite(yUpper) && Number.isFinite(yLower)) {
      bandPoints.push({ x, yUpper, yLower })
    }
  }
  return smoothCubicBandPath(bandPoints)
}

function rateText(value: number | null): string {
  return value == null ? '—' : formatPercent(value)
}

/** 百分点读数：零恢复显示 0，正值带 +，未知显示破折号。 */
function gainText(value: number | null): string {
  if (value == null) return '—'
  return `${value > 0 ? '+' : ''}${formatNumber(value)}`
}

function readout(point: AvailabilityChartPoint): string {
  if (mode === 'upstream') {
    return `${formatBucket(point.bucket)} · ${m.stats_upstream_success_rate()}: ${rateText(point.upstreamAttemptSuccess)} · ${m.stats_upstream_attempts()}: ${formatCompactCount(point.upstreamRequests)} · ${m.stats_upstream_errors()}: ${formatCompactCount(point.upstreamErrors)}`
  }
  const final = `${m.stats_final_success_rate()}: ${rateText(point.final)} (${m.stats_availability_final_reading({ failed: formatCompactCount(point.failedRequests), total: formatCompactCount(point.terminalRequests) })})`
  const firstPass =
    point.firstPass == null
      ? `${m.stats_first_pass_success_rate()}: —${point.final == null ? '' : ` · ${m.stats_recovery_unknown_reading()}`}`
      : `${m.stats_first_pass_success_rate()}: ${rateText(point.firstPass)} (${m.stats_availability_first_pass_reading({ passed: formatCompactCount(point.terminalRequests - point.failedRequests - point.recoveredRequests), total: formatCompactCount(point.terminalRequests) })}) · ${m.stats_recovery_gain({ count: formatCompactCount(point.recoveredRequests), points: gainText(point.recoveryGainPoints) })}`
  const upstream = `${m.stats_upstream_attempts()}: ${formatCompactCount(point.upstreamRequests)} · ${m.stats_upstream_attempt_success_rate()}: ${rateText(point.upstreamAttemptSuccess)} · ${m.stats_availability_upstream_reading({ errors: formatCompactCount(point.upstreamErrors), total: formatCompactCount(point.upstreamRequests) })}`
  return `${formatBucket(point.bucket)} · ${final} · ${firstPass} · ${upstream}`
}

function showBucket(index: number) {
  if (!context || points.length === 0) return
  keyboardIndex = Math.max(0, Math.min(index, points.length - 1))
  context.tooltip.show({
    data: points[keyboardIndex],
    point: {
      x: Number(context.xScale(points[keyboardIndex].bucket)) + context.padding.left,
      y: context.height / 2 + context.padding.top,
    },
  })
}

function onTouchClick(event: MouseEvent & { currentTarget: HTMLDivElement }) {
  if (!touchPointer || !context) return
  touchPointer = false
  // 原生触摸离开可能先清空 data；点击按横坐标重新解析，不依赖 hide 与 click 的任务顺序。
  context.tooltip.show({
    point: {
      x: event.clientX - event.currentTarget.getBoundingClientRect().left,
      y: context.height / 2 + context.padding.top,
    },
  })
  const point = context.tooltip.data as AvailabilityChartPoint | undefined
  if (point) keyboardIndex = Math.max(0, points.indexOf(point))
}

function onkeydown(event: KeyboardEvent) {
  const next =
    event.key === 'Home'
      ? 0
      : event.key === 'End'
        ? points.length - 1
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
</script>

<!-- 指针已选中触点所在桶，不能在随后聚焦时重置为首桶。 -->
<div
  class="stats-trend-chart h-full min-w-0"
  role="slider"
  tabindex="0"
  aria-label={mode === 'upstream' ? m.stats_upstream_availability_chart() : m.stats_availability_chart()}
  aria-describedby={descriptionId}
  aria-valuemin={0}
  aria-valuemax={Math.max(0, points.length - 1)}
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
  onclick={onTouchClick}
  onblur={() => context?.tooltip.hide()}
  {onkeydown}>
  <span id={descriptionId} class="sr-only">{m.stats_chart_keyboard_help()}</span>
  <Chart
    data={points}
    x="bucket"
    y={mode === 'upstream' ? 'upstreamAttemptSuccess' : 'final'}
    yDomain={axis.domain}
    padding={{ top: 20, right: 16, bottom: 28, left: 44 }}
    tooltipContext={{ mode: 'bisect-x' }}
    bind:context>
    {#snippet children({ context: chart }: { context: AvailabilityChartContext })}
      {@const upstreamCoords = mode === 'upstream' ? seriesCoords(chart, 'upstreamAttemptSuccess') : []}
      {@const firstPassCoords = mode === 'request' ? seriesCoords(chart, 'firstPass') : []}
      {@const finalCoords = mode === 'request' ? seriesCoords(chart, 'final') : []}
      {@const baselineY = Math.max(0, chart.height)}
      {@const activePoint = chart.tooltip.data as AvailabilityChartPoint | undefined}
      {@const activeX = activePoint ? Number(chart.xScale(activePoint.bucket)) : Number.NaN}
      {@const hasActiveX = Number.isFinite(activeX)}
      {@const activeUpstreamY =
        mode === 'upstream' && hasActiveX && activePoint?.upstreamAttemptSuccess != null
          ? sampleSmoothCubicY(upstreamCoords, activeX)
          : null}
      {@const activeFirstPassY =
        mode === 'request' && hasActiveX && activePoint?.firstPass != null
          ? sampleSmoothCubicY(firstPassCoords, activeX)
          : null}
      {@const activeFinalY =
        mode === 'request' && hasActiveX && activePoint?.final != null
          ? sampleSmoothCubicY(finalCoords, activeX)
          : null}
      <Svg>
        <Axis
          placement="left"
          role="group"
          aria-label={m.stats_availability_axis()}
          grid
          ticks={axis.ticks}
          format={(value: number) => formatPercent(value)}
          tickLabelProps={{ fontSize: 12 }} />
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
        {#if mode === 'upstream'}
          <Path
            pathData={smoothCubicPath(upstreamCoords)}
            aria-label={m.stats_upstream_success_rate()}
            fill="none"
            stroke="var(--chart-1)"
            strokeWidth={2}
            stroke-linecap="round"
            stroke-linejoin="round"
            motion="none" />
          {#if upstreamCoords.length === 1}
            <Circle
              cx={upstreamCoords[0].x}
              cy={upstreamCoords[0].y}
              r={3}
              fill="var(--chart-1)"
              aria-hidden="true"
              {motion} />
          {/if}
          {#if activeUpstreamY != null}
            <circle
              data-slot="active-dot"
              cx={activeX}
              cy={activeUpstreamY}
              r={3.5}
              fill="var(--chart-1)"
              stroke="var(--background)"
              stroke-width="1.75"
              class="pointer-events-none"
              aria-hidden="true" />
          {/if}
        {:else}
          <!-- 差值带先铺底，随后一次通过虚线、最终成功实线；重叠时实线在上方。 -->
          <Path
            pathData={bandPath(chart)}
            data-slot="recovery-band"
            aria-hidden="true"
            fill="var(--chart-2)"
            fillOpacity={0.14}
            stroke="none"
            motion="none" />
          <Path
            pathData={smoothCubicPath(firstPassCoords)}
            aria-label={m.stats_first_pass_success_rate()}
            fill="none"
            stroke="var(--chart-2)"
            strokeWidth={1.85}
            stroke-dasharray="5 4"
            stroke-linecap="round"
            stroke-linejoin="round"
            motion="none" />
          <Path
            pathData={smoothCubicPath(finalCoords)}
            aria-label={m.stats_final_success_rate()}
            fill="none"
            stroke="var(--chart-1)"
            strokeWidth={2}
            stroke-linecap="round"
            stroke-linejoin="round"
            motion="none" />
          {#if firstPassCoords.length === 1}
            <Circle
              cx={firstPassCoords[0].x}
              cy={firstPassCoords[0].y}
              r={3}
              fill="var(--chart-2)"
              aria-hidden="true"
              {motion} />
          {/if}
          {#if finalCoords.length === 1}
            <Circle
              cx={finalCoords[0].x}
              cy={finalCoords[0].y}
              r={3}
              fill="var(--chart-1)"
              aria-hidden="true"
              {motion} />
          {/if}
          {#if activeFirstPassY != null}
            <circle
              data-slot="active-dot"
              cx={activeX}
              cy={activeFirstPassY}
              r={3.5}
              fill="var(--chart-2)"
              stroke="var(--background)"
              stroke-width="1.75"
              class="pointer-events-none"
              aria-hidden="true" />
          {/if}
          {#if activeFinalY != null}
            <circle
              data-slot="active-dot"
              cx={activeX}
              cy={activeFinalY}
              r={3.5}
              fill="var(--chart-1)"
              stroke="var(--background)"
              stroke-width="1.75"
              class="pointer-events-none"
              aria-hidden="true" />
          {/if}
        {/if}
      </Svg>
      <Tooltip.Root
        context={chart}
        variant="none"
        contained="window"
        motion="none"
        fadeDuration={0}
        props={{ root: { role: 'tooltip' } }}
        class="rounded-lg border border-border bg-popover px-3 py-2.5 text-popover-foreground shadow-md">
        {#snippet children({ data: point }: { data: AvailabilityChartPoint })}
          {#if mode === 'upstream'}
            <div class="w-max min-w-[min(12.5rem,calc(100vw-3.5rem))] max-w-[min(18rem,calc(100vw-3.5rem))] text-xs">
              <p class="mb-2 border-b border-border/70 pb-1.5 font-technical font-medium text-foreground tabular-nums">
                {formatBucket(point.bucket)}
              </p>
              <dl class="grid grid-cols-[minmax(0,1fr)_auto] items-center gap-x-4 gap-y-1.5">
                <dt class="flex items-center gap-2 font-sans text-foreground">
                  <span class="w-4 shrink-0 border-t-2 border-chart-1" aria-hidden="true"></span>
                  <span>{m.stats_upstream_success_rate()}</span>
                </dt>
                <dd class="text-right font-technical font-semibold text-foreground tabular-nums">
                  {rateText(point.upstreamAttemptSuccess)}
                </dd>
                <dt class="font-sans text-muted-foreground">{m.stats_upstream_attempts()}</dt>
                <dd class="text-right font-technical text-foreground tabular-nums">
                  {formatCompactCount(point.upstreamRequests)}
                </dd>
                <dt class="font-sans text-muted-foreground">{m.stats_upstream_errors()}</dt>
                <dd
                  class={[
                    'text-right font-technical tabular-nums',
                    point.upstreamErrors > 0 ? 'font-medium text-destructive' : 'text-muted-foreground',
                  ]}>
                  {formatCompactCount(point.upstreamErrors)}
                </dd>
              </dl>
            </div>
          {:else}
            <div class="@container w-[min(21rem,calc(100vw-3.5rem))] text-xs whitespace-normal">
              <p class="mb-2 border-b border-border/70 pb-1.5 font-technical font-medium text-foreground tabular-nums">
                {formatBucket(point.bucket)}
              </p>
              <dl class="space-y-2">
                <div class="grid grid-cols-[minmax(0,1fr)_auto] items-center gap-x-4 gap-y-0.5">
                  <dt class="flex items-center gap-2 font-sans text-foreground">
                    <span class="w-4 shrink-0 border-t-2 border-chart-1" aria-hidden="true"></span>
                    <span>{m.stats_final_success_rate()}</span>
                  </dt>
                  <dd class="text-right font-technical font-semibold text-foreground tabular-nums">
                    {rateText(point.final)}
                  </dd>
                  <dd
                    class="col-span-2 pl-6 font-sans text-[11px] leading-snug text-pretty text-muted-foreground tabular-nums">
                    {m.stats_availability_final_reading({
                      failed: formatCompactCount(point.failedRequests),
                      total: formatCompactCount(point.terminalRequests),
                    })}
                  </dd>
                </div>
                <div class="grid grid-cols-[minmax(0,1fr)_auto] items-center gap-x-4 gap-y-0.5">
                  <dt class="flex items-center gap-2 font-sans text-foreground">
                    <span class="w-4 shrink-0 border-t-2 border-dashed border-chart-2" aria-hidden="true"></span>
                    <span>{m.stats_first_pass_success_rate()}</span>
                  </dt>
                  <dd class="text-right font-technical font-semibold text-foreground tabular-nums">
                    {rateText(point.firstPass)}
                  </dd>
                  {#if point.firstPass != null}
                    <dd
                      class="col-span-2 pl-6 font-sans text-[11px] leading-snug text-pretty text-muted-foreground tabular-nums">
                      {m.stats_availability_first_pass_reading({
                        passed: formatCompactCount(
                          point.terminalRequests - point.failedRequests - point.recoveredRequests,
                        ),
                        total: formatCompactCount(point.terminalRequests),
                      })}
                    </dd>
                  {/if}
                </div>
                <div
                  class="flex flex-col gap-y-0.5 pt-0.5 @[18rem]:flex-row @[18rem]:items-center @[18rem]:justify-between @[18rem]:gap-x-3">
                  <dt class="flex items-center gap-2 font-sans text-muted-foreground">
                    <span
                      class="h-2 w-4 shrink-0 rounded-[2px] border border-chart-2/40 bg-chart-2/20"
                      aria-hidden="true"></span>
                    <span>{m.stats_recovered_request_count()}</span>
                  </dt>
                  <dd
                    class={[
                      'pl-6 font-sans tabular-nums @[18rem]:pl-0 @[18rem]:text-right',
                      point.firstPass != null && point.recoveredRequests > 0
                        ? 'text-foreground'
                        : 'text-muted-foreground',
                    ]}>
                    {#if point.firstPass == null}
                      —
                    {:else}
                      {m.stats_recovery_gain({
                        count: formatCompactCount(point.recoveredRequests),
                        points: gainText(point.recoveryGainPoints),
                      })}
                    {/if}
                  </dd>
                </div>
              </dl>
              {#if point.firstPass == null && point.final != null}
                <p
                  class="mt-2 border-t border-border/70 pt-1.5 font-sans text-[11px] leading-snug text-pretty text-muted-foreground">
                  {m.stats_recovery_unknown_reading()}
                </p>
              {/if}
              <div class="mt-2.5 border-t border-border/70 pt-2">
                <dl class="grid grid-cols-[minmax(0,1fr)_auto] items-center gap-x-4 gap-y-0.5">
                  <dt class="font-sans text-muted-foreground">{m.stats_upstream_attempts()}</dt>
                  <dd class="text-right font-technical font-medium text-foreground tabular-nums">
                    {formatCompactCount(point.upstreamRequests)}
                  </dd>
                  <dd
                    class="col-span-2 font-sans text-[11px] leading-snug text-pretty text-muted-foreground tabular-nums">
                    {m.stats_upstream_attempt_success_rate()}: {rateText(point.upstreamAttemptSuccess)} ·
                    {m.stats_availability_upstream_reading({
                      errors: formatCompactCount(point.upstreamErrors),
                      total: formatCompactCount(point.upstreamRequests),
                    })}
                  </dd>
                </dl>
              </div>
            </div>
          {/if}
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
