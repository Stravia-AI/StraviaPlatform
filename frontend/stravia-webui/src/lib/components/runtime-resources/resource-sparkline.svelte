<script lang="ts">
import { buildGapAwareSeriesGeometry, isFiniteReading, type SeriesGeometry } from '#lib/runtime-resources.js'

interface Props {
  timestamps: readonly number[]
  hostValues: readonly (number | null)[]
  serviceValues: readonly (number | null)[]
  xDomain: readonly [number, number] | null
  gapThresholdMs: number
  yMaxCap?: number
  yFloor?: number
  ariaLabel: string
  emptyLabel: string
}

let {
  timestamps,
  hostValues,
  serviceValues,
  xDomain,
  gapThresholdMs,
  yMaxCap,
  yFloor = 1,
  ariaLabel,
  emptyLabel,
}: Props = $props()

const VIEW_WIDTH = 120
const VIEW_HEIGHT = 24
const PAD_X = 2
const PAD_Y = 3

const geometry = $derived.by((): { host: SeriesGeometry; service: SeriesGeometry; hasData: boolean } | null => {
  if (!xDomain || timestamps.length === 0) return null

  let max = 0
  let hasData = false
  for (let i = 0; i < timestamps.length; i += 1) {
    const h = hostValues[i]
    const s = serviceValues[i]
    if (isFiniteReading(h) && h >= 0) {
      hasData = true
      if (h > max) max = h
    }
    if (isFiniteReading(s) && s >= 0) {
      hasData = true
      if (s > max) max = s
    }
  }
  if (!hasData) return null

  let upper = Math.max(max * 1.18, yFloor)
  if (yMaxCap != null && upper > yMaxCap) upper = yMaxCap
  const yDomain: [number, number] = [0, upper]

  const plotLeft = PAD_X
  const plotTop = PAD_Y
  const plotWidth = VIEW_WIDTH - PAD_X * 2
  const plotHeight = VIEW_HEIGHT - PAD_Y * 2

  return {
    hasData,
    host: buildGapAwareSeriesGeometry({
      timestamps,
      values: hostValues,
      xDomain,
      yDomain,
      plotLeft,
      plotTop,
      plotWidth,
      plotHeight,
      gapThresholdMs,
    }),
    service: buildGapAwareSeriesGeometry({
      timestamps,
      values: serviceValues,
      xDomain,
      yDomain,
      plotLeft,
      plotTop,
      plotWidth,
      plotHeight,
      gapThresholdMs,
    }),
  }
})
</script>

<svg
  class="block h-6 w-full max-w-[8.5rem] overflow-visible"
  viewBox={`0 0 ${VIEW_WIDTH} ${VIEW_HEIGHT}`}
  preserveAspectRatio="none"
  role="img"
  aria-label={geometry ? ariaLabel : `${ariaLabel}: ${emptyLabel}`}>
  <line
    x1={PAD_X}
    x2={VIEW_WIDTH - PAD_X}
    y1={VIEW_HEIGHT - PAD_Y}
    y2={VIEW_HEIGHT - PAD_Y}
    stroke="var(--border)"
    stroke-opacity="0.45"
    stroke-width="1"
    vector-effect="non-scaling-stroke" />
  {#if geometry}
    {#each geometry.host.linePaths as pathData, idx (`h-line-${idx}`)}
      <path
        d={pathData}
        fill="none"
        stroke="var(--muted-foreground)"
        stroke-opacity="0.58"
        stroke-width="1.25"
        stroke-linecap="round"
        stroke-linejoin="round"
        vector-effect="non-scaling-stroke" />
    {/each}
    {#each geometry.host.isolatedDots as dot, idx (`h-dot-${idx}`)}
      <circle cx={dot.x} cy={dot.y} r="1.5" fill="var(--muted-foreground)" fill-opacity="0.65" />
    {/each}
    {#each geometry.service.linePaths as pathData, idx (`s-line-${idx}`)}
      <path
        d={pathData}
        fill="none"
        stroke="var(--primary)"
        stroke-width="1.5"
        stroke-linecap="round"
        stroke-linejoin="round"
        vector-effect="non-scaling-stroke" />
    {/each}
    {#each geometry.service.isolatedDots as dot, idx (`s-dot-${idx}`)}
      <circle cx={dot.x} cy={dot.y} r="1.75" fill="var(--primary)" />
    {/each}
  {:else}
    <line
      x1={PAD_X}
      x2={VIEW_WIDTH - PAD_X}
      y1={VIEW_HEIGHT / 2}
      y2={VIEW_HEIGHT / 2}
      stroke="var(--border)"
      stroke-opacity="0.7"
      stroke-width="1"
      stroke-dasharray="2 3"
      vector-effect="non-scaling-stroke" />
  {/if}
</svg>
