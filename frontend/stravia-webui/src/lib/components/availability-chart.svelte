<script lang="ts">
import { Axis, Chart, Circle, Path, Svg, Tooltip, type ChartState } from 'layerchart'

import { chartMotion } from '#lib/chart-motion.svelte.js'
import * as m from '#lib/paraglide/messages.js'
import { formatExactCount, formatNumber, formatPercent, formatPercentRange, formatTime } from '#lib/format.js'
import {
  computeAvailabilityAxis,
  estimateAxisLabelWidthPx,
  sampleSmoothCubicY,
  smoothCubicPath,
  type AvailabilityChartPoint,
  type AvailabilityMode,
  type ChartXYPoint,
} from '#lib/stats-chart.js'

type AvailabilityChartContext = ChartState<AvailabilityChartPoint>
type RequestCoord = ChartXYPoint & { top: number; bottom: number }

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
const leftPaddingPx = $derived(
  estimateAxisLabelWidthPx(
    axis.ticks.map((value) => formatPercent(value)),
    { minWidthPx: 44, maxWidthPx: 88, gapPx: 14, fontSizePx: 12 },
  ),
)

// 仅收集有实测值的点用于保界平滑曲线与贴线高亮采样，空桶不断线；单点由独立圆点呈现。
function upstreamSeries(chart: AvailabilityChartContext): ChartXYPoint[] {
  const scale = chart.yScale
  if (!scale) return []
  const coords: ChartXYPoint[] = []
  for (const point of points) {
    const value = point.upstreamAttemptSuccess
    if (value == null) continue
    const x = Number(chart.xScale(point.bucket))
    const y = Number(scale(value))
    if (Number.isFinite(x) && Number.isFinite(y)) coords.push({ x, y })
  }
  return coords
}

/** 每段共用横向控制点和两端的水平切线，确保曲线穿过各桶实测值且上下界不交叉。反向用于闭合色带。 */
function requestPath(coords: RequestCoord[], field: 'y' | 'top' | 'bottom', reverse = false): string {
  if (coords.length < 2) return ''
  const step = reverse ? -1 : 1
  let i = reverse ? coords.length - 1 : 0
  let prev = coords[i]
  let path = `${reverse ? 'L' : 'M'}${prev.x},${prev[field]}`
  for (i += step; i >= 0 && i < coords.length; i += step) {
    const next = coords[i]
    const middle = (prev.x + next.x) / 2
    path += `C${middle},${prev[field]},${middle},${next[field]},${next.x},${next[field]}`
    prev = next
  }
  return path
}

/** 实测值是上下界重合的特例。部分缺失时虚线沿下界延伸，缺失部分单独着色；完全未知才断开。 */
function requestPlot(chart: AvailabilityChartContext) {
  const scale = chart.yScale
  const final: RequestCoord[] = []
  const segment: RequestCoord[] = []
  const singles: RequestCoord[] = []
  let firstPassPath = ''
  let bandPath = ''
  let rangePath = ''
  let ranges = ''
  let partial = false

  function finishSegment() {
    if (segment.length > 1) {
      firstPassPath += requestPath(segment, 'bottom')
      bandPath += requestPath(segment, 'y') + requestPath(segment, 'top', true) + 'Z'
      if (partial) rangePath += requestPath(segment, 'top') + requestPath(segment, 'bottom', true) + 'Z'
    } else if (segment.length === 1 && !partial) {
      singles.push(segment[0])
    }
    segment.length = 0
    partial = false
  }

  if (scale) {
    for (const point of points) {
      if (point.final == null) continue
      const x = Number(chart.xScale(point.bucket))
      const y = Number(scale(point.final))
      if (!Number.isFinite(x) || !Number.isFinite(y)) continue
      const coord = { x, y, top: y, bottom: y }
      final.push(coord)
      if (point.firstPassRange) {
        coord.top = Number(scale(point.firstPassRange[1]))
        coord.bottom = Number(scale(point.firstPassRange[0]))
        partial = true
        ranges += `M${x - 3},${coord.top}h6m-3,0V${coord.bottom}m-3,0h6`
      } else if (point.firstPass != null) {
        coord.top = coord.bottom = Number(scale(point.firstPass))
      } else {
        finishSegment()
        continue
      }
      segment.push(coord)
    }
    finishSegment()
  }
  return { finalPath: requestPath(final, 'y'), final, firstPassPath, singles, bandPath, rangePath, ranges }
}

function rateText(value: number | null): string {
  return value == null ? '—' : formatPercent(value)
}

/** 百分点读数：零恢复显示 0，正值带 +，未知显示破折号。 */
function gainText(value: number | null): string {
  if (value == null) return '—'
  return `${value > 0 ? '+' : ''}${formatNumber(value)}`
}

function recoveryText(point: AvailabilityChartPoint): string {
  if (point.maxRecoveredRequests != null) {
    return m.stats_recovery_range({
      low: formatNumber(point.recoveredRequests),
      high: formatNumber(point.maxRecoveredRequests),
    })
  }
  if (point.firstPass == null) return '—'
  return m.stats_recovery_gain({
    count: formatExactCount(point.recoveredRequests),
    points: gainText(point.recoveryGainPoints),
  })
}

function missingRecoveryText(point: AvailabilityChartPoint): string {
  return m.stats_recovery_unknown_reading({
    missing: formatNumber(point.terminalRequests - point.recoveryKnownRequests),
    total: formatNumber(point.terminalRequests),
  })
}

function readout(point: AvailabilityChartPoint): string {
  if (mode === 'upstream') {
    return `${formatBucket(point.bucket)} · ${m.stats_upstream_success_rate()}: ${rateText(point.upstreamAttemptSuccess)} · ${m.stats_upstream_attempts()}: ${formatExactCount(point.upstreamRequests)} · ${m.stats_upstream_errors()}: ${formatExactCount(point.upstreamErrors)}`
  }
  const final = `${m.stats_final_success_rate()}: ${rateText(point.final)} (${m.stats_availability_final_reading({ failed: formatExactCount(point.failedRequests), total: formatExactCount(point.terminalRequests) })})`
  const rate = point.firstPassRange ? formatPercentRange(point.firstPassRange) : rateText(point.firstPass)
  let firstPass = `${m.stats_first_pass_success_rate()}: ${rate}`
  if (point.firstPass != null) {
    firstPass += ` (${m.stats_availability_first_pass_reading({ passed: formatExactCount(point.terminalRequests - point.failedRequests - point.recoveredRequests), total: formatExactCount(point.terminalRequests) })})`
  } else if (point.final != null) {
    firstPass += ` · ${missingRecoveryText(point)}`
  }
  if (point.firstPass != null || point.firstPassRange) firstPass += ` · ${recoveryText(point)}`
  const upstream = `${m.stats_upstream_attempts()}: ${formatExactCount(point.upstreamRequests)} · ${m.stats_upstream_attempt_success_rate()}: ${rateText(point.upstreamAttemptSuccess)} · ${m.stats_availability_upstream_reading({ errors: formatExactCount(point.upstreamErrors), total: formatExactCount(point.upstreamRequests) })}`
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
    padding={{ top: 20, right: 16, bottom: 28, left: leftPaddingPx }}
    tooltipContext={{ mode: 'bisect-x' }}
    bind:context>
    {#snippet children({ context: chart }: { context: AvailabilityChartContext })}
      {@const upstreamCoords = mode === 'upstream' ? upstreamSeries(chart) : []}
      {@const recovery = mode === 'request' ? requestPlot(chart) : undefined}
      {@const finalCoords = recovery?.final ?? []}
      {@const baselineY = Math.max(0, chart.height)}
      {@const activePoint = chart.tooltip.data as AvailabilityChartPoint | undefined}
      {@const activeX = activePoint ? Number(chart.xScale(activePoint.bucket)) : Number.NaN}
      {@const hasActiveX = Number.isFinite(activeX)}
      {@const activeUpstreamY =
        mode === 'upstream' && hasActiveX && activePoint?.upstreamAttemptSuccess != null
          ? sampleSmoothCubicY(upstreamCoords, activeX)
          : null}
      {@const activeFirstPassY =
        recovery && hasActiveX && activePoint?.firstPass != null && chart.yScale
          ? Number(chart.yScale(activePoint.firstPass))
          : null}
      {@const activeFinalY =
        recovery && hasActiveX && activePoint?.final != null && chart.yScale
          ? Number(chart.yScale(activePoint.final))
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
          <!-- 虚线画在实线上方，比率相等或很接近时仍能看到两种线型。 -->
          <Path
            pathData={recovery?.bandPath ?? ''}
            data-slot="recovery-band"
            aria-hidden="true"
            fill="var(--chart-2)"
            fillOpacity={0.14}
            stroke="none"
            motion="none" />
          {#if recovery?.rangePath}
            <path d={recovery.rangePath} fill="var(--chart-2)" fill-opacity="0.3" aria-hidden="true" />
          {/if}
          <Path
            pathData={recovery?.finalPath ?? ''}
            aria-label={m.stats_final_success_rate()}
            fill="none"
            stroke="var(--chart-1)"
            strokeWidth={2}
            stroke-linecap="round"
            stroke-linejoin="round"
            motion="none" />
          <Path
            pathData={recovery?.firstPassPath ?? ''}
            aria-label={m.stats_first_pass_success_rate()}
            fill="none"
            stroke="var(--chart-2)"
            strokeWidth={1.85}
            stroke-dasharray="5 4"
            stroke-linecap="round"
            stroke-linejoin="round"
            motion="none" />
          {#if recovery?.ranges}
            <path
              d={recovery.ranges}
              data-slot="first-pass-range"
              stroke="var(--chart-2)"
              stroke-width="2"
              fill="none"
              aria-hidden="true" />
          {/if}
          {#each recovery?.singles ?? [] as coord (coord)}
            <Circle cx={coord.x} cy={coord.bottom} r={3} fill="var(--chart-2)" aria-hidden="true" {motion} />
          {/each}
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
        class="rounded-lg border border-border bg-popover px-3 py-2.5 text-popover-foreground shadow-popover">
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
                  {formatExactCount(point.upstreamRequests)}
                </dd>
                <dt class="font-sans text-muted-foreground">{m.stats_upstream_errors()}</dt>
                <dd
                  class={[
                    'text-right font-technical tabular-nums',
                    point.upstreamErrors > 0 ? 'font-medium text-destructive' : 'text-muted-foreground',
                  ]}>
                  {formatExactCount(point.upstreamErrors)}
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
                      failed: formatExactCount(point.failedRequests),
                      total: formatExactCount(point.terminalRequests),
                    })}
                  </dd>
                </div>
                <div class="grid grid-cols-[minmax(0,1fr)_auto] items-center gap-x-4 gap-y-0.5">
                  <dt class="flex items-center gap-2 font-sans text-foreground">
                    <span class="w-4 shrink-0 border-t-2 border-dashed border-chart-2" aria-hidden="true"></span>
                    <span>{m.stats_first_pass_success_rate()}</span>
                  </dt>
                  <dd class="text-right font-technical font-semibold text-foreground tabular-nums">
                    {point.firstPassRange ? formatPercentRange(point.firstPassRange) : rateText(point.firstPass)}
                  </dd>
                  {#if point.firstPass != null}
                    <dd
                      class="col-span-2 pl-6 font-sans text-[11px] leading-snug text-pretty text-muted-foreground tabular-nums">
                      {m.stats_availability_first_pass_reading({
                        passed: formatExactCount(
                          point.terminalRequests - point.failedRequests - point.recoveredRequests,
                        ),
                        total: formatExactCount(point.terminalRequests),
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
                    {recoveryText(point)}
                  </dd>
                </div>
              </dl>
              {#if point.firstPass == null && point.final != null}
                <p
                  class="mt-2 border-t border-border/70 pt-1.5 font-sans text-[11px] leading-snug text-pretty text-muted-foreground">
                  {missingRecoveryText(point)}
                </p>
              {/if}
              <div class="mt-2.5 border-t border-border/70 pt-2">
                <dl class="grid grid-cols-[minmax(0,1fr)_auto] items-center gap-x-4 gap-y-0.5">
                  <dt class="font-sans text-muted-foreground">{m.stats_upstream_attempts()}</dt>
                  <dd class="text-right font-technical font-medium text-foreground tabular-nums">
                    {formatExactCount(point.upstreamRequests)}
                  </dd>
                  <dd
                    class="col-span-2 font-sans text-[11px] leading-snug text-pretty text-muted-foreground tabular-nums">
                    {m.stats_upstream_attempt_success_rate()}: {rateText(point.upstreamAttemptSuccess)} ·
                    {m.stats_availability_upstream_reading({
                      errors: formatExactCount(point.upstreamErrors),
                      total: formatExactCount(point.upstreamRequests),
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
