<script lang="ts">
import { formatCompactCount, formatExactCount, formatMinuteTime, formatMonthDay } from '#lib/format.js'
import * as m from '#lib/paraglide/messages.js'
import {
  computeMetricAxis,
  estimateAxisLabelWidthPx,
  tokenTotal,
  sampleSmoothCubicY,
  smoothCubicPath,
  type ChartXYPoint,
} from '#lib/stats-chart.js'
import type { StatsSeries, StatsWindow } from '#lib/types.js'

let { rows, range, tokens, label }: { rows: StatsSeries[]; range: StatsWindow; tokens: boolean; label: string } =
  $props()

const id = $props.id()
const height = 160
let width = $state(0)
const bucketMs = $derived(rows[0].bucket_ms)
const start = $derived(range.start_at)
const end = $derived(range.end_at)
const buckets = $derived.by(() => {
  const points = new Array<StatsSeries | undefined>(Math.ceil((end - start) / bucketMs)).fill(undefined)
  for (const row of rows) {
    if (row.request_count > 0) points[(row.bucket_start - start) / bucketMs] = row
  }
  return points
})
const values = $derived.by(() => {
  if (!tokens) return buckets.map((row) => row?.request_count ?? 0)
  if (!buckets.some((row) => row && tokenTotal(row) != null)) return []
  return buckets.map((row) => (row ? tokenTotal(row) : 0))
})
const axis = $derived(computeMetricAxis(values, { anchorZero: true, targetIntervals: 3 }))
const axisTicks = $derived(
  axis.ticks.filter((tick) => Number.isInteger(tick)).map((tick) => ({ tick, label: formatCompactCount(tick, 3) })),
)
const yAxisLeftPx = $derived(
  estimateAxisLabelWidthPx(
    axisTicks.map((item) => item.label),
    { minWidthPx: 56, maxWidthPx: 112, gapPx: 16, fontSizePx: 13 },
  ),
)
// `.plot` 字号为 `0.8125rem`（13px @ 16px 根字号），左侧留白换算为 rem 随根字号同比例缩放。
const yAxisLeftRem = $derived(`${yAxisLeftPx / 16}rem`)
const last = $derived(values.length - 1)
const x = (index: number) => (last > 0 ? (width * index) / last : width / 2)
const y = (value: number) => height * (1 - value / axis.domain[1])
const time = (index: number) => start + index * bucketMs
const tickStep = $derived(Math.ceil(values.length / Math.max(1, Math.min(6, Math.floor(width / 72)))))

// 缺桶为零；有请求但没有报告 Token 的桶不能连线或画成零。
const runs = $derived.by(() => {
  const groups: ChartXYPoint[][] = []
  let group: ChartXYPoint[] | undefined
  values.forEach((value, index) => {
    if (value == null) {
      group = undefined
      return
    }
    if (!group) {
      group = []
      groups.push(group)
    }
    group.push({ x: x(index), y: y(value) })
  })
  return groups.map((points) => {
    const line = smoothCubicPath(points)
    const first = points[0]
    const tail = points[points.length - 1]
    const area = line && `${line}L${tail.x},${height}L${first.x},${height}Z`
    return { points, line, area, first, tail }
  })
})

let active = $state<number | null>(null)
let bottomClipped = $state(false)
const index = $derived(Math.min(active ?? 0, last))
const at = $derived(time(index))
const selectedX = $derived(x(index))
const selectedY = $derived.by(() => {
  if (active == null || values[index] == null) return null
  const run = runs.find(({ first, tail }) => first.x <= selectedX && selectedX <= tail.x)
  return run ? sampleSmoothCubicY(run.points, selectedX) : null
})
const timestamp = $derived(
  `${formatMonthDay(at)} ${formatMinuteTime(at)}–${formatMinuteTime(Math.min(at + bucketMs, end))}`,
)
const reading = $derived(`${tokens ? m.stats_activity_token() : label}: ${formatExactCount(values[index])}`)

function point(event: PointerEvent & { currentTarget: HTMLDivElement }) {
  const bounds = event.currentTarget.getBoundingClientRect()
  bottomClipped = bounds.bottom > window.innerHeight
  active = Math.round(Math.max(0, Math.min(1, (event.clientX - bounds.left) / bounds.width)) * last)
}

function keydown(event: KeyboardEvent & { currentTarget: HTMLDivElement }) {
  switch (event.key) {
    case 'Home':
      active = 0
      break
    case 'End':
      active = last
      break
    case 'ArrowUp':
    case 'ArrowRight':
      active = Math.min(last, index + 1)
      break
    case 'ArrowDown':
    case 'ArrowLeft':
      active = Math.max(0, index - 1)
      break
    case 'Escape':
      active = null
      break
    default:
      return
  }
  bottomClipped = event.currentTarget.getBoundingClientRect().bottom > window.innerHeight
  event.preventDefault()
}
</script>

{#if values.length}
  <span id="{id}-instructions" class="sr-only">{m.stats_chart_keyboard_help()}</span>
  <div
    class="plot"
    bind:clientWidth={width}
    style:height="{height}px"
    style:margin-left={yAxisLeftRem}
    role="slider"
    tabindex="0"
    aria-label={label}
    aria-describedby="{id}-instructions"
    aria-valuemin={0}
    aria-valuemax={last}
    aria-valuenow={index}
    aria-valuetext="{timestamp} · {reading}"
    onfocus={() => (active ??= 0)}
    onblur={() => (active = null)}
    onkeydown={keydown}
    onpointerdown={point}
    onpointermove={point}
    onpointerleave={(event) => {
      if (event.pointerType !== 'touch') active = null
    }}
    onpointercancel={() => (active = null)}>
    {#if width}
      <svg width="100%" height="100%" aria-hidden="true">
        <defs>
          <linearGradient id="{id}-fill" gradientUnits="userSpaceOnUse" x2="0" y2={height}>
            <stop stop-color="currentColor" stop-opacity="0.17" />
            <stop offset="1" stop-color="currentColor" stop-opacity="0" />
          </linearGradient>
        </defs>
        {#each axisTicks as item (item.tick)}
          <line x1="0" x2="100%" y1={y(item.tick)} y2={y(item.tick)} />
          <text x="-10" y={y(item.tick)} text-anchor="end" dominant-baseline="middle">
            {item.label}
          </text>
        {/each}
        {#each { length: Math.ceil(values.length / tickStep) } as _, tick (time(tick * tickStep))}
          {@const i = tick * tickStep}
          {#if i === 0 || x(i) <= width - 20}
            <text x={x(i)} y={height + 25} text-anchor={i === 0 ? 'start' : 'middle'}>{formatMinuteTime(time(i))}</text>
          {/if}
        {/each}
        {#each runs as run (run.first.x)}
          {#if run.line}
            <path d={run.area} fill="url(#{id}-fill)" />
            <path d={run.line} fill="none" stroke="currentColor" stroke-width="1.7" stroke-linecap="round" />
          {/if}
          {#if !run.line || run.tail.x === width}
            <circle cx={run.tail.x} cy={run.tail.y} r="3.5" fill="currentColor" />
          {/if}
        {/each}
        {#if active != null}
          <line x1={selectedX} x2={selectedX} y1="0" y2={height} stroke="currentColor" />
          {#if selectedY != null}
            <circle cx={selectedX} cy={selectedY} r="4" fill="currentColor" />
          {/if}
        {/if}
      </svg>
      {#if active != null}
        <div
          class="hint"
          aria-hidden="true"
          style:left="{selectedX}px"
          style:transform="translateX(-{(selectedX / width) * 100}%)"
          class:below={!bottomClipped && selectedY != null && selectedY < height / 2}>
          <span>{timestamp}</span>
          <strong>{reading}</strong>
        </div>
      {/if}
    {/if}
  </div>
{:else}
  <p class="py-4 text-sm text-muted-foreground">{m.stats_no_token_data()}</p>
{/if}

<style>
.plot {
  position: relative;
  margin: 1.5rem 0.375rem 2.25rem 3.5rem;
  color: color-mix(in oklab, oklch(0.78 0.13 292) 52%, var(--foreground));
  font-size: 0.8125rem;
  font-variant-numeric: tabular-nums;
  cursor: crosshair;
  touch-action: pan-y;
  outline-offset: 0.375rem;
}

svg {
  display: block;
  overflow: visible;
  pointer-events: none;
}

text {
  fill: var(--muted-foreground);
}

line {
  stroke-dasharray: 4 4;
}

line:not([stroke]) {
  stroke: var(--border);
}

.hint {
  position: absolute;
  top: 0;
  display: grid;
  width: max-content;
  max-width: 100%;
  padding: 0.5rem 0.75rem;
  border: 1px solid var(--border);
  border-radius: var(--radius);
  background: var(--popover);
  color: var(--muted-foreground);
  overflow-wrap: anywhere;
  pointer-events: none;
}

.below {
  top: auto;
  bottom: 0;
}

strong {
  white-space: pre-line;
  color: var(--popover-foreground);
  font-weight: 550;
}
</style>
