<script lang="ts">
import { Axis, Chart, Circle, Path, Svg, Tooltip, type ChartState } from 'layerchart'

import { chartMotion } from '#lib/chart-motion.svelte.js'
import * as m from '#lib/paraglide/messages.js'
import { formatCompactCount, formatNumber, formatPercent, formatTime } from '#lib/format.js'
import {
  monotoneCubicBandPath,
  monotoneCubicPath,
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

// 窗口、筛选或悬停区间切换时圆点缓动；曲线路径关闭补间避免三次贝塞尔变形扭曲。
const motion = chartMotion()

let context = $state<AvailabilityChartContext>()
let keyboardIndex = $state(0)
let touchPointer = false
const selectedIndex = $derived(
  Math.max(
    0,
    Math.min(
      context?.tooltip.data ? points.indexOf(context.tooltip.data as AvailabilityChartPoint) : keyboardIndex,
      points.length - 1,
    ),
  ),
)
const selectedPoint = $derived(points[selectedIndex])
const descriptionId = $props.id()
const finalSingle = $derived(points.filter((point) => point.final != null).length === 1)
const firstPassSingle = $derived(points.filter((point) => point.firstPass != null).length === 1)
const upstreamSingle = $derived(points.filter((point) => point.upstreamAttemptSuccess != null).length === 1)

// 共用固定的 0–100% 轴，跨窗口与时间桶保持同一刻度，不随数据起伏缩放。
const yDomain: [number, number] = [0, 1]

// 仅收集有实测值的点并用单调三次曲线连续绘制，空桶不断线；单点返回空串由圆点呈现。
function linePath(chart: AvailabilityChartContext, series: AvailabilitySeries): string {
  const scale = chart.yScale
  if (!scale) return ''
  const coords: ChartXYPoint[] = []
  for (const point of points) {
    const value = point[series]
    if (value == null) continue
    const x = Number(chart.xScale(point.bucket))
    const y = Number(scale(value))
    if (Number.isFinite(x) && Number.isFinite(y)) coords.push({ x, y })
  }
  return monotoneCubicPath(coords)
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
  return monotoneCubicBandPath(bandPoints)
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
  class="h-full min-w-0"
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
    {yDomain}
    padding={{ top: 20, right: 16, bottom: 28, left: 44 }}
    tooltipContext={{ mode: 'bisect-x' }}
    bind:context>
    {#snippet children({ context: chart }: { context: AvailabilityChartContext })}
      <Svg>
        <Axis
          placement="left"
          role="group"
          aria-label={m.stats_availability_axis()}
          grid
          ticks={3}
          format={(value: number) => formatPercent(value)}
          tickLabelProps={{ fontSize: 11 }} />
        <Axis
          placement="bottom"
          ticks={4}
          format={formatBucket}
          tickOcclusion={{ priority: 'start-end', padding: 8 }}
          tickLabelProps={{ fontSize: 11 }} />
        {#if mode === 'upstream'}
          <Path
            pathData={linePath(chart, 'upstreamAttemptSuccess')}
            aria-label={m.stats_upstream_success_rate()}
            fill="none"
            stroke="var(--chart-1)"
            strokeWidth={2}
            motion="none" />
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
            pathData={linePath(chart, 'firstPass')}
            aria-label={m.stats_first_pass_success_rate()}
            fill="none"
            stroke="var(--chart-2)"
            strokeWidth={2}
            stroke-dasharray="6 4"
            motion="none" />
          <Path
            pathData={linePath(chart, 'final')}
            aria-label={m.stats_final_success_rate()}
            fill="none"
            stroke="var(--chart-1)"
            strokeWidth={2}
            motion="none" />
        {/if}
        <!-- 圆点仅落在有实测数据的桶上，按序号对位以便平滑跟随数据切换。 -->
        {#each points as point, index (index)}
          {#if mode === 'upstream'}
            {#if point.upstreamAttemptSuccess != null && chart.yScale}
              <Circle
                cx={Number(chart.xScale(point.bucket))}
                cy={Number(chart.yScale(point.upstreamAttemptSuccess))}
                r={upstreamSingle ? 3 : 2}
                fill="var(--chart-1)"
                aria-hidden="true"
                {motion} />
            {/if}
          {:else}
            {#if point.firstPass != null && chart.yScale}
              <Circle
                cx={Number(chart.xScale(point.bucket))}
                cy={Number(chart.yScale(point.firstPass))}
                r={firstPassSingle ? 3 : 2}
                fill="var(--chart-2)"
                aria-hidden="true"
                {motion} />
            {/if}
            {#if point.final != null && chart.yScale}
              <Circle
                cx={Number(chart.xScale(point.bucket))}
                cy={Number(chart.yScale(point.final))}
                r={finalSingle ? 3 : 2}
                fill="var(--chart-1)"
                aria-hidden="true"
                {motion} />
            {/if}
          {/if}
        {/each}
      </Svg>
      <Tooltip.Root context={chart} motion="none" fadeDuration={0} props={{ root: { role: 'tooltip' } }}>
        {#snippet children({ data: point }: { data: AvailabilityChartPoint })}
          <div class="max-w-[calc(100vw-2rem)] font-technical text-xs whitespace-normal tabular-nums">
            <p class="mb-1">{formatBucket(point.bucket)}</p>
            {#if mode === 'upstream'}
              <dl class="grid grid-cols-[auto_auto] gap-x-3 gap-y-1">
                <dt>{m.stats_upstream_success_rate()}</dt>
                <dd class="text-right">{rateText(point.upstreamAttemptSuccess)}</dd>
                <dt>{m.stats_upstream_attempts()}</dt>
                <dd class="text-right">{formatCompactCount(point.upstreamRequests)}</dd>
                <dt>{m.stats_upstream_errors()}</dt>
                <dd class="text-right">{formatCompactCount(point.upstreamErrors)}</dd>
              </dl>
            {:else}
              <dl class="grid grid-cols-[minmax(0,1fr)_minmax(0,2fr)] gap-x-3 gap-y-1">
                <dt>{m.stats_final_success_rate()}</dt>
                <dd class="text-right">
                  <span class="block">{rateText(point.final)}</span>
                  <span class="block text-muted-foreground">
                    {m.stats_availability_final_reading({
                      failed: formatCompactCount(point.failedRequests),
                      total: formatCompactCount(point.terminalRequests),
                    })}
                  </span>
                </dd>
                <dt>{m.stats_first_pass_success_rate()}</dt>
                <dd class="text-right">
                  <span class="block">{rateText(point.firstPass)}</span>
                  {#if point.firstPass != null}
                    <span class="block text-muted-foreground">
                      {m.stats_availability_first_pass_reading({
                        passed: formatCompactCount(
                          point.terminalRequests - point.failedRequests - point.recoveredRequests,
                        ),
                        total: formatCompactCount(point.terminalRequests),
                      })}
                    </span>
                  {/if}
                </dd>
                <dt>{m.stats_recovered_request_count()}</dt>
                <dd class="text-right">
                  {#if point.firstPass == null}
                    <span class="block">—</span>
                  {:else}
                    <span class="block">
                      {m.stats_recovery_gain({
                        count: formatCompactCount(point.recoveredRequests),
                        points: gainText(point.recoveryGainPoints),
                      })}
                    </span>
                  {/if}
                </dd>
                <dt>{m.stats_upstream_attempts()}</dt>
                <dd class="text-right">
                  <span class="block">{formatCompactCount(point.upstreamRequests)}</span>
                  <span class="block text-muted-foreground">
                    {m.stats_upstream_attempt_success_rate()}: {rateText(point.upstreamAttemptSuccess)} ·
                    {m.stats_availability_upstream_reading({
                      errors: formatCompactCount(point.upstreamErrors),
                      total: formatCompactCount(point.upstreamRequests),
                    })}
                  </span>
                </dd>
              </dl>
              {#if point.firstPass == null && point.final != null}
                <p class="mt-1 max-w-64 text-pretty text-muted-foreground">{m.stats_recovery_unknown_reading()}</p>
              {/if}
            {/if}
          </div>
        {/snippet}
      </Tooltip.Root>
    {/snippet}
  </Chart>
</div>
