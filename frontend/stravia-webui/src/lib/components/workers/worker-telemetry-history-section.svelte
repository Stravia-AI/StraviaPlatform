<script lang="ts">
import { createQuery } from '@tanstack/svelte-query'
import { Axis, Chart, Circle, Path, Svg, Tooltip, type ChartState } from 'layerchart'

import { admin } from '#lib/admin-client.js'
import { localizeBackendErrorMessage } from '#lib/backend-error.js'
import { chartMotion } from '#lib/chart-motion.svelte.js'
import { formatBytes, formatNumber } from '#lib/format.js'
import { localeState } from '#lib/localization.svelte.js'
import * as m from '#lib/paraglide/messages.js'
import { smoothCubicBandPath, smoothCubicPath, type ChartBandPoint, type ChartXYPoint } from '#lib/stats-chart.js'
import type { WorkerDetailView, WorkerTelemetryHistoryWindow } from '#lib/types/worker.js'
import {
  WORKER_TELEMETRY_WINDOWS,
  buildWorkerTelemetryChartDataset,
  formatTelemetryAxisTick,
  formatTelemetryTooltipTime,
  resolveTelemetryGpuDevices,
  shortenGpuModelName,
  type WorkerGpuScope,
  type WorkerTelemetryChartPoint,
} from '#lib/worker-telemetry-history.js'
import RequestFailure from '#lib/components/request-failure.svelte'
import { Button } from '#lib/components/ui/button/index.js'
import * as Field from '#lib/components/ui/field/index.js'
import { SegmentedControl, type SegmentedControlOption } from '#lib/components/ui/segmented-control/index.js'
import { Skeleton } from '#lib/components/ui/skeleton/index.js'

interface Props {
  worker: WorkerDetailView
}

type TelemetryChartContext = ChartState<WorkerTelemetryChartPoint>
type HardwareSeriesKey = 'vram' | 'gpuUtil' | 'ram' | 'gpuTemp' | 'cpu'
type WorkloadSeriesKey = 'slots' | 'activeTasks'

interface HardwareSeriesConfig {
  key: HardwareSeriesKey
  label: string
  color: string
  strokeWidth: number
  dashArray?: string
  axis: 'y' | 'y1'
  getAvg: (point: WorkerTelemetryChartPoint) => number | null
  getMax: (point: WorkerTelemetryChartPoint) => number | null
  showPeakBand: boolean
}

interface WorkloadSeriesConfig {
  key: WorkloadSeriesKey
  label: string
  color: string
  strokeWidth: number
  dashArray?: string
  getAvg: (point: WorkerTelemetryChartPoint) => number | null
  getMax: (point: WorkerTelemetryChartPoint) => number | null
  showPeakBand: boolean
}

interface PeakReadoutItem {
  key: string
  label: string
  value: string
  detail?: string
}

let { worker }: Props = $props()

const motion = chartMotion()
const uid = $props.id()
const hardwareDescId = `${uid}-hardware-desc`
const workloadDescId = `${uid}-workload-desc`
const hardwareClipId = `${uid}-hardware-clip`
const workloadClipId = `${uid}-workload-clip`

let selectedWindow = $state<WorkerTelemetryHistoryWindow>('1h')
let selectedGpuId = $state<WorkerGpuScope>('all')
let hiddenHardwareSeries = $state<Partial<Record<HardwareSeriesKey, boolean>>>({})
let hiddenWorkloadSeries = $state<Partial<Record<WorkloadSeriesKey, boolean>>>({})

let hardwareContext = $state<TelemetryChartContext>()
let workloadContext = $state<TelemetryChartContext>()
let hardwareKeyboardIndex = $state(0)
let workloadKeyboardIndex = $state(0)
let hardwareTouchPointer = false
let workloadTouchPointer = false

const historyQuery = createQuery(() => ({
  queryKey: ['worker-telemetry-history', worker.id, selectedWindow] as const,
  queryFn: ({ signal }) => admin.workers.telemetryHistory(worker.id, selectedWindow, signal),
  enabled: Boolean(worker.id),
  refetchInterval: 60_000,
}))
const history = $derived(historyQuery.data)
const gpuDevices = $derived(resolveTelemetryGpuDevices(history, worker))
const isMultiGpu = $derived(gpuDevices.length > 1)
const effectiveGpuScope = $derived<WorkerGpuScope>(
  selectedGpuId !== 'all' && gpuDevices.some((g) => g.device_id === selectedGpuId) ? selectedGpuId : 'all',
)
const activeGpuInfo = $derived(
  effectiveGpuScope !== 'all' ? (gpuDevices.find((g) => g.device_id === effectiveGpuScope) ?? null) : null,
)
const activeGpuIndex = $derived(
  activeGpuInfo ? gpuDevices.findIndex((g) => g.device_id === activeGpuInfo.device_id) + 1 : 0,
)
const activeGpuLabel = $derived(
  activeGpuInfo
    ? m.workers_telemetry_gpu_chip({ index: activeGpuIndex, name: shortenGpuModelName(activeGpuInfo.name) })
    : null,
)

const dataset = $derived(history ? buildWorkerTelemetryChartDataset(history, effectiveGpuScope) : null)
const points = $derived(dataset?.points ?? [])
const samplePoints = $derived(points.filter((point) => !point.isGap))
const summary = $derived(dataset?.summary ?? null)
const retentionDays = $derived(history?.retention_days ?? 7)
const locale = $derived(localeState.current)

const windowOptions = $derived<SegmentedControlOption<WorkerTelemetryHistoryWindow>[]>(
  WORKER_TELEMETRY_WINDOWS.map((win) => ({ value: win, label: windowLabel(win) })),
)

function windowLabel(win: WorkerTelemetryHistoryWindow): string {
  switch (win) {
    case '1h':
      return m.workers_telemetry_window_1h()
    case '6h':
      return m.workers_telemetry_window_6h()
    case '24h':
      return m.workers_telemetry_window_24h()
    case '7d':
      return m.workers_telemetry_window_7d()
  }
}

function granularityLabel(win: WorkerTelemetryHistoryWindow): string {
  switch (win) {
    case '1h':
      return m.workers_telemetry_granularity_1h()
    case '6h':
      return m.workers_telemetry_granularity_6h()
    case '24h':
      return m.workers_telemetry_granularity_24h()
    case '7d':
      return m.workers_telemetry_granularity_7d()
  }
}

const metaCaption = $derived(
  m.workers_telemetry_meta_caption({ granularity: granularityLabel(selectedWindow), days: retentionDays }),
)

// ── Adaptive series configuration ──

const hardwareSeries = $derived.by((): HardwareSeriesConfig[] => {
  if (!summary) return []
  const list: HardwareSeriesConfig[] = []
  if (summary.hasGpu) {
    if (summary.hasVramSeries) {
      list.push({
        key: 'vram',
        label: m.workers_telemetry_series_vram(),
        color: 'var(--chart-1)',
        strokeWidth: 2,
        axis: 'y',
        getAvg: (p) => p.vramPercentAvg,
        getMax: (p) => p.vramPercentMax,
        showPeakBand: true,
      })
    }
    if (summary.hasGpuUtilSeries) {
      list.push({
        key: 'gpuUtil',
        label: m.workers_telemetry_series_gpu_util(),
        color: 'var(--chart-2)',
        strokeWidth: 1.75,
        axis: 'y',
        getAvg: (p) => p.gpuUtilAvg,
        getMax: (p) => p.gpuUtilMax,
        showPeakBand: false,
      })
    }
    if (summary.hasRamSeries) {
      list.push({
        key: 'ram',
        label: m.workers_telemetry_series_ram(),
        color: 'var(--chart-3)',
        strokeWidth: 1.6,
        dashArray: '5 3',
        axis: 'y',
        getAvg: (p) => p.ramPercentAvg,
        getMax: (p) => p.ramPercentMax,
        showPeakBand: false,
      })
    }
    if (summary.hasGpuTempSeries) {
      list.push({
        key: 'gpuTemp',
        label: m.workers_telemetry_series_gpu_temp(),
        color: 'var(--chart-4)',
        strokeWidth: 1.65,
        dashArray: '2.5 3',
        axis: 'y1',
        getAvg: (p) => p.gpuTempAvg,
        getMax: (p) => p.gpuTempMax,
        showPeakBand: false,
      })
    }
    if (summary.hasCpuSeries) {
      list.push({
        key: 'cpu',
        label: m.workers_telemetry_series_cpu(),
        color: 'var(--chart-2)',
        strokeWidth: 1.5,
        dashArray: '7 3 2 3',
        axis: 'y',
        getAvg: (p) => p.cpuUtilAvg,
        getMax: (p) => p.cpuUtilMax,
        showPeakBand: false,
      })
    }
  } else {
    if (summary.hasRamSeries) {
      list.push({
        key: 'ram',
        label: m.workers_telemetry_series_ram(),
        color: 'var(--chart-1)',
        strokeWidth: 2,
        axis: 'y',
        getAvg: (p) => p.ramPercentAvg,
        getMax: (p) => p.ramPercentMax,
        showPeakBand: true,
      })
    }
    if (summary.hasCpuSeries) {
      list.push({
        key: 'cpu',
        label: m.workers_telemetry_series_cpu(),
        color: 'var(--chart-2)',
        strokeWidth: 1.75,
        axis: 'y',
        getAvg: (p) => p.cpuUtilAvg,
        getMax: (p) => p.cpuUtilMax,
        showPeakBand: false,
      })
    }
  }
  return list
})

const workloadSeries = $derived.by((): WorkloadSeriesConfig[] => {
  if (!summary?.hasWorkloadSeries) return []
  return [
    {
      key: 'slots',
      label: m.workers_telemetry_series_slots(),
      color: 'var(--chart-1)',
      strokeWidth: 2,
      getAvg: (p) => p.slotsUsedAvg,
      getMax: (p) => p.slotsUsedMax,
      showPeakBand: true,
    },
    {
      key: 'activeTasks',
      label: m.workers_telemetry_series_active_tasks(),
      color: 'var(--chart-2)',
      strokeWidth: 1.75,
      dashArray: '5 3',
      getAvg: (p) => p.activeTasksAvg,
      getMax: (p) => p.activeTasksMax,
      showPeakBand: false,
    },
  ]
})

function isHardwareVisible(key: HardwareSeriesKey): boolean {
  return !hiddenHardwareSeries[key]
}

function toggleHardwareSeries(key: HardwareSeriesKey): void {
  hiddenHardwareSeries = { ...hiddenHardwareSeries, [key]: !hiddenHardwareSeries[key] }
}

function isWorkloadVisible(key: WorkloadSeriesKey): boolean {
  return !hiddenWorkloadSeries[key]
}

function toggleWorkloadSeries(key: WorkloadSeriesKey): void {
  hiddenWorkloadSeries = { ...hiddenWorkloadSeries, [key]: !hiddenWorkloadSeries[key] }
}

const showGpuTempAxis = $derived(Boolean(summary?.hasGpuTempSeries))
const gpuTempAxisDimmed = $derived(showGpuTempAxis && !isHardwareVisible('gpuTemp'))
const gpuTempAxisMax = $derived.by(() => {
  const peak = summary?.peakGpuTempCelsius ?? 0
  if (peak <= 90) return 100
  return Math.ceil((peak + 10) / 20) * 20
})
const gpuTempTicks = $derived([0, gpuTempAxisMax / 2, gpuTempAxisMax])

const showHardwareChart = $derived(hardwareSeries.length > 0)
const showWorkloadChart = $derived(Boolean(summary?.hasWorkloadSeries))
const sharedRightPadding = $derived(showGpuTempAxis ? 46 : 16)
const sharedLeftPadding = 44

const primaryYAccessor = $derived.by(() => {
  if (!summary) return 'vramPercentAvg' as const
  if (summary.hasGpu) {
    if (summary.hasVramSeries) return 'vramPercentAvg' as const
    if (summary.hasGpuUtilSeries) return 'gpuUtilAvg' as const
    if (summary.hasRamSeries) return 'ramPercentAvg' as const
    return 'vramPercentAvg' as const
  }
  if (summary.hasRamSeries) return 'ramPercentAvg' as const
  return 'cpuUtilAvg' as const
})

const workloadYMax = $derived.by(() => {
  if (!summary) return 2
  const rawMax = Math.max(summary.maxSlotsTotal, summary.peakSlotsUsed, summary.peakActiveTasks)
  if (rawMax <= 2) return 2
  if (rawMax <= 4) return Math.max(4, rawMax)
  return Math.ceil(rawMax * 1.1)
})

const workloadYTicks = $derived.by(() => {
  const max = workloadYMax
  if (max <= 2) return [0, 1, 2]
  const mid = Math.round(max / 2)
  return mid > 0 && mid < max ? [0, mid, max] : [0, max]
})

// ── Synchronized pointer/keyboard hover state across both panes ──

const hoveredHardwarePoint = $derived(
  (hardwareContext?.tooltip.data as WorkerTelemetryChartPoint | null | undefined) ?? null,
)
const hoveredWorkloadPoint = $derived(
  (workloadContext?.tooltip.data as WorkerTelemetryChartPoint | null | undefined) ?? null,
)
const activePoint = $derived(hoveredHardwarePoint ?? hoveredWorkloadPoint)

const selectedHardwareIndex = $derived.by(() => {
  if (samplePoints.length === 0) return 0
  if (hoveredHardwarePoint && !hoveredHardwarePoint.isGap) {
    const idx = samplePoints.indexOf(hoveredHardwarePoint)
    if (idx >= 0) return idx
  }
  return Math.max(0, Math.min(hardwareKeyboardIndex, samplePoints.length - 1))
})

const selectedWorkloadIndex = $derived.by(() => {
  if (samplePoints.length === 0) return 0
  if (hoveredWorkloadPoint && !hoveredWorkloadPoint.isGap) {
    const idx = samplePoints.indexOf(hoveredWorkloadPoint)
    if (idx >= 0) return idx
  }
  return Math.max(0, Math.min(workloadKeyboardIndex, samplePoints.length - 1))
})

// ── Compact Window Peak Strip ──

const peakReadouts = $derived.by((): PeakReadoutItem[] => {
  if (!summary || summary.pointCount === 0) return []
  const items: PeakReadoutItem[] = []

  if (summary.hasGpu) {
    if (summary.hasVramSeries) {
      const detail =
        summary.peakVramUsedBytes != null && summary.vramTotalBytes != null
          ? `${formatBytes(summary.peakVramUsedBytes, locale)} / ${formatBytes(summary.vramTotalBytes, locale)}`
          : summary.peakVramUsedBytes != null
            ? formatBytes(summary.peakVramUsedBytes, locale)
            : undefined
      items.push({
        key: 'vram',
        label: m.workers_telemetry_peak_vram(),
        value: formatPct(summary.peakVramPercent),
        detail,
      })
    }
    if (summary.hasGpuUtilSeries) {
      items.push({
        key: 'gpuUtil',
        label: m.workers_telemetry_peak_gpu_util(),
        value: formatPct(summary.peakGpuUtilPercent),
      })
    }
    if (summary.hasGpuTempSeries) {
      items.push({
        key: 'gpuTemp',
        label: m.workers_telemetry_peak_gpu_temp(),
        value: formatTemp(summary.peakGpuTempCelsius),
      })
    }
    if (summary.hasRamSeries) {
      items.push({
        key: 'ram',
        label: m.workers_telemetry_peak_ram(),
        value: formatPct(summary.peakRamPercent),
        detail:
          summary.peakRamUsedBytes != null && summary.ramTotalBytes != null
            ? `${formatBytes(summary.peakRamUsedBytes, locale)} / ${formatBytes(summary.ramTotalBytes, locale)}`
            : undefined,
      })
    }
    if (summary.hasCpuSeries) {
      items.push({ key: 'cpu', label: m.workers_telemetry_peak_cpu(), value: formatPct(summary.peakCpuUtilPercent) })
    }
  } else {
    if (summary.hasRamSeries) {
      items.push({
        key: 'ram',
        label: m.workers_telemetry_peak_ram(),
        value: formatPct(summary.peakRamPercent),
        detail:
          summary.peakRamUsedBytes != null && summary.ramTotalBytes != null
            ? `${formatBytes(summary.peakRamUsedBytes, locale)} / ${formatBytes(summary.ramTotalBytes, locale)}`
            : undefined,
      })
    }
    if (summary.hasCpuSeries) {
      items.push({ key: 'cpu', label: m.workers_telemetry_peak_cpu(), value: formatPct(summary.peakCpuUtilPercent) })
    }
  }

  if (summary.hasWorkloadSeries) {
    items.push({
      key: 'slots',
      label: m.workers_telemetry_peak_slots(),
      value:
        summary.maxSlotsTotal > 0
          ? `${formatCount(summary.peakSlotsUsed)} / ${formatCount(summary.maxSlotsTotal)}`
          : formatCount(summary.peakSlotsUsed),
    })
    items.push({
      key: 'tasks',
      label: m.workers_telemetry_peak_tasks(),
      value: formatCount(summary.peakActiveTasks),
      detail:
        summary.peakQueuedTasks > 0 ? m.workers_telemetry_peak_queued({ count: summary.peakQueuedTasks }) : undefined,
    })
  }

  return items
})

// ── Formatters ──

function formatPct(value: number | null | undefined): string {
  if (value == null || !Number.isFinite(value)) return '—'
  const rounded = Math.round(value * 10) / 10
  return `${formatNumber(rounded, locale)}%`
}

function formatTemp(value: number | null | undefined): string {
  if (value == null || !Number.isFinite(value)) return '—'
  return `${formatNumber(Math.round(value * 10) / 10, locale)} °C`
}

function formatCount(value: number | null | undefined): string {
  if (value == null || !Number.isFinite(value)) return '—'
  return formatNumber(Math.round(value * 10) / 10, locale)
}

function formatMemoryReading(usedBytes: number | null, totalBytes: number | null, percent: number | null): string {
  const pctText = percent != null && Number.isFinite(percent) ? formatPct(percent) : null
  if (usedBytes != null && totalBytes != null && Number.isFinite(usedBytes) && Number.isFinite(totalBytes)) {
    const bytesText = `${formatBytes(usedBytes, locale)} / ${formatBytes(totalBytes, locale)}`
    return pctText ? `${bytesText} (${pctText})` : bytesText
  }
  if (usedBytes != null && Number.isFinite(usedBytes)) {
    return pctText ? `${formatBytes(usedBytes, locale)} (${pctText})` : formatBytes(usedBytes, locale)
  }
  return pctText ?? '—'
}

function hasPeakDelta(avg: number | null, max: number | null, threshold = 0.5): boolean {
  return avg != null && max != null && Number.isFinite(avg) && Number.isFinite(max) && max - avg >= threshold
}

function axisTickLabel(date: Date): string {
  return formatTelemetryAxisTick(date, selectedWindow, locale)
}

// ── Gap-aware monotone cubic path & isolated-point helpers ──

function gapAwareLinePath(
  chart: TelemetryChartContext,
  items: readonly WorkerTelemetryChartPoint[],
  getValue: (point: WorkerTelemetryChartPoint) => number | null,
  axis: 'y' | 'y1',
): string {
  const scale = axis === 'y' ? chart.yScale : chart.y1Scale
  if (!scale) return ''
  const subpaths: string[] = []
  let run: ChartXYPoint[] = []

  const flush = () => {
    if (run.length >= 2) {
      const segment = smoothCubicPath(run)
      if (segment) subpaths.push(segment)
    }
    run = []
  }

  for (const point of items) {
    if (point.isGap) {
      flush()
      continue
    }
    const value = getValue(point)
    if (value == null || !Number.isFinite(value)) {
      flush()
      continue
    }
    const x = Number(chart.xScale(point.bucket))
    const y = Number(scale(value))
    if (Number.isFinite(x) && Number.isFinite(y)) {
      run.push({ x, y })
    } else {
      flush()
    }
  }
  flush()
  return subpaths.join(' ')
}

function gapAwareBandPath(
  chart: TelemetryChartContext,
  items: readonly WorkerTelemetryChartPoint[],
  getAvg: (point: WorkerTelemetryChartPoint) => number | null,
  getMax: (point: WorkerTelemetryChartPoint) => number | null,
  axis: 'y' | 'y1',
): string {
  const scale = axis === 'y' ? chart.yScale : chart.y1Scale
  if (!scale) return ''
  const subpaths: string[] = []
  let run: ChartBandPoint[] = []
  let hasSpread = false

  const flush = () => {
    if (run.length >= 2 && hasSpread) {
      const segment = smoothCubicBandPath(run)
      if (segment) subpaths.push(segment)
    }
    run = []
    hasSpread = false
  }

  for (const point of items) {
    if (point.isGap) {
      flush()
      continue
    }
    const avg = getAvg(point)
    const max = getMax(point)
    if (avg == null || max == null || !Number.isFinite(avg) || !Number.isFinite(max)) {
      flush()
      continue
    }
    const upper = Math.max(avg, max)
    const lower = Math.min(avg, max)
    if (upper - lower > 0.05) hasSpread = true
    const x = Number(chart.xScale(point.bucket))
    const yUpper = Number(scale(upper))
    const yLower = Number(scale(lower))
    if (Number.isFinite(x) && Number.isFinite(yUpper) && Number.isFinite(yLower)) {
      run.push({ x, yUpper, yLower })
    } else {
      flush()
    }
  }
  flush()
  return subpaths.join(' ')
}

function isolatedSeriesPoints(
  items: readonly WorkerTelemetryChartPoint[],
  getValue: (point: WorkerTelemetryChartPoint) => number | null,
): WorkerTelemetryChartPoint[] {
  const result: WorkerTelemetryChartPoint[] = []
  for (let i = 0; i < items.length; i += 1) {
    const current = items[i]
    if (current.isGap) continue
    const value = getValue(current)
    if (value == null || !Number.isFinite(value)) continue
    const prev = items[i - 1]
    const next = items[i + 1]
    const prevValid = prev != null && !prev.isGap && getValue(prev) != null
    const nextValid = next != null && !next.isGap && getValue(next) != null
    if (!prevValid && !nextValid) {
      result.push(current)
    }
  }
  return result
}

function resolveCoord(
  chart: TelemetryChartContext,
  point: WorkerTelemetryChartPoint,
  value: number | null,
  axis: 'y' | 'y1',
): ChartXYPoint | null {
  if (value == null || !Number.isFinite(value)) return null
  const scale = axis === 'y' ? chart.yScale : chart.y1Scale
  if (!scale) return null
  const x = Number(chart.xScale(point.bucket))
  const y = Number(scale(value))
  if (!Number.isFinite(x) || !Number.isFinite(y)) return null
  if (x < -1 || x > chart.width + 1) return null
  return { x, y }
}

function resolveGuideX(chart: TelemetryChartContext, point: WorkerTelemetryChartPoint | null): number | null {
  if (!point) return null
  const x = Number(chart.xScale(point.bucket))
  if (!Number.isFinite(x) || x < 0 || x > chart.width) return null
  return x
}

// ── Keyboard & touch navigation ──

function readoutText(point: WorkerTelemetryChartPoint): string {
  const time = formatTelemetryTooltipTime(point.bucket, selectedWindow, locale)
  if (point.isGap) return `${time} · ${m.workers_telemetry_tooltip_offline()}`
  const parts: string[] = [time]
  if (summary?.hasGpu && point.vramPercentAvg != null) {
    parts.push(`${m.workers_telemetry_tooltip_vram()}: ${formatPct(point.vramPercentAvg)}`)
  }
  if (summary?.hasGpu && point.gpuUtilAvg != null) {
    parts.push(`${m.workers_telemetry_tooltip_gpu_util()}: ${formatPct(point.gpuUtilAvg)}`)
  }
  if (summary?.hasGpu && point.gpuTempAvg != null) {
    parts.push(`${m.workers_telemetry_tooltip_gpu_temp()}: ${formatTemp(point.gpuTempAvg)}`)
  }
  if (point.ramPercentAvg != null) {
    parts.push(`${m.workers_telemetry_tooltip_ram()}: ${formatPct(point.ramPercentAvg)}`)
  }
  if (point.cpuUtilAvg != null) {
    parts.push(`${m.workers_telemetry_tooltip_cpu()}: ${formatPct(point.cpuUtilAvg)}`)
  }
  if (summary?.hasWorkloadSeries && point.slotsUsedAvg != null) {
    parts.push(
      `${m.workers_telemetry_tooltip_slots()}: ${formatCount(point.slotsUsedAvg)}/${formatCount(point.slotsTotalMax)}`,
    )
  }
  if (summary?.hasWorkloadSeries && point.activeTasksAvg != null) {
    parts.push(`${m.workers_telemetry_tooltip_active_tasks()}: ${formatCount(point.activeTasksAvg)}`)
  }
  return parts.join(' · ')
}

function showSample(pane: 'hardware' | 'workload', index: number): void {
  const ctx = pane === 'hardware' ? hardwareContext : workloadContext
  if (!ctx || samplePoints.length === 0) return
  const clamped = Math.max(0, Math.min(index, samplePoints.length - 1))
  if (pane === 'hardware') hardwareKeyboardIndex = clamped
  else workloadKeyboardIndex = clamped
  const target = samplePoints[clamped]
  ctx.tooltip.show({
    data: target,
    point: { x: Number(ctx.xScale(target.bucket)) + ctx.padding.left, y: ctx.height / 2 + ctx.padding.top },
  })
}

function handlePaneKeydown(pane: 'hardware' | 'workload', event: KeyboardEvent): void {
  const current = pane === 'hardware' ? selectedHardwareIndex : selectedWorkloadIndex
  const next =
    event.key === 'Home'
      ? 0
      : event.key === 'End'
        ? samplePoints.length - 1
        : event.key === 'ArrowLeft'
          ? current - 1
          : event.key === 'ArrowRight'
            ? current + 1
            : undefined
  if (next != null) {
    event.preventDefault()
    showSample(pane, next)
  } else if (event.key === 'Escape') {
    if (pane === 'hardware') hardwareContext?.tooltip.hide()
    else workloadContext?.tooltip.hide()
  }
}

function handlePaneTouchClick(
  pane: 'hardware' | 'workload',
  event: MouseEvent & { currentTarget: HTMLDivElement },
): void {
  const isTouch = pane === 'hardware' ? hardwareTouchPointer : workloadTouchPointer
  const ctx = pane === 'hardware' ? hardwareContext : workloadContext
  if (!isTouch || !ctx) return
  if (pane === 'hardware') hardwareTouchPointer = false
  else workloadTouchPointer = false
  ctx.tooltip.show({
    point: { x: event.clientX - event.currentTarget.getBoundingClientRect().left, y: ctx.height / 2 + ctx.padding.top },
  })
  const resolved = ctx.tooltip.data as WorkerTelemetryChartPoint | null | undefined
  if (resolved && !resolved.isGap) {
    const idx = samplePoints.indexOf(resolved)
    if (idx >= 0) {
      if (pane === 'hardware') hardwareKeyboardIndex = idx
      else workloadKeyboardIndex = idx
    }
  }
}

const hasEverConnected = $derived(Boolean(worker.connected_at || worker.last_seen_at))
</script>

{#snippet seriesSwatch(color: string, dashArray?: string)}
  <svg width="14" height="6" viewBox="0 0 14 6" class="shrink-0" aria-hidden="true">
    <line
      x1="0"
      y1="3"
      x2="14"
      y2="3"
      stroke={color}
      stroke-width="2"
      stroke-dasharray={dashArray}
      stroke-linecap="butt" />
  </svg>
{/snippet}

{#snippet telemetryTooltipContent(point: WorkerTelemetryChartPoint)}
  <div
    class="w-max min-w-[min(18rem,calc(100vw-2rem))] max-w-[calc(100vw-2rem)] font-technical text-xs whitespace-normal tabular-nums">
    <div class="mb-1.5 flex items-baseline justify-between gap-3 border-b border-border/70 pb-1">
      <div class="flex min-w-0 items-baseline gap-2">
        <span class="font-medium text-foreground">
          {formatTelemetryTooltipTime(point.bucket, selectedWindow, locale)}
        </span>
        {#if activeGpuLabel}
          <span class="truncate font-sans text-[11px] text-primary">{activeGpuLabel}</span>
        {/if}
      </div>
      {#if point.resolution}
        <span class="shrink-0 text-[11px] text-muted-foreground">{point.resolution}</span>
      {/if}
    </div>

    {#if point.isGap}
      <p class="font-sans text-xs text-muted-foreground">{m.workers_telemetry_tooltip_offline()}</p>
    {:else}
      {@const showHwRows =
        (summary?.hasGpu && (point.vramUsedBytesAvg != null || point.vramPercentAvg != null)) ||
        (summary?.hasGpu && point.gpuUtilAvg != null) ||
        (summary?.hasGpu && point.gpuTempAvg != null) ||
        point.ramUsedBytesAvg != null ||
        point.ramPercentAvg != null ||
        point.cpuUtilAvg != null}
      {@const showWorkRows =
        Boolean(summary?.hasWorkloadSeries) &&
        (point.slotsUsedAvg != null || point.activeTasksAvg != null || (point.queuedTasksMax ?? 0) > 0)}

      <dl class="grid grid-cols-[auto_minmax(0,1fr)] gap-x-4 gap-y-1">
        {#if summary?.hasGpu && (point.vramUsedBytesAvg != null || point.vramPercentAvg != null)}
          <dt class="flex items-center gap-1.5 font-sans whitespace-nowrap text-muted-foreground">
            <span class="size-1.5 shrink-0 rounded-full bg-chart-1" aria-hidden="true"></span>
            {m.workers_telemetry_tooltip_vram()}
          </dt>
          <dd class="text-right text-foreground">
            <span class="block whitespace-nowrap">
              {formatMemoryReading(point.vramUsedBytesAvg, point.vramTotalBytes, point.vramPercentAvg)}
            </span>
            {#if hasPeakDelta(point.vramPercentAvg, point.vramPercentMax)}
              <span class="block text-[11px] whitespace-nowrap text-muted-foreground">
                {m.workers_telemetry_tooltip_peak({
                  value:
                    point.vramUsedBytesMax != null
                      ? `${formatBytes(point.vramUsedBytesMax, locale)} (${formatPct(point.vramPercentMax)})`
                      : formatPct(point.vramPercentMax),
                })}
              </span>
            {/if}
          </dd>
        {/if}

        {#if summary?.hasGpu && point.gpuUtilAvg != null}
          <dt class="flex items-center gap-1.5 font-sans whitespace-nowrap text-muted-foreground">
            <span class="size-1.5 shrink-0 rounded-full bg-chart-2" aria-hidden="true"></span>
            {m.workers_telemetry_tooltip_gpu_util()}
          </dt>
          <dd class="text-right whitespace-nowrap text-foreground">
            {formatPct(point.gpuUtilAvg)}
            {#if hasPeakDelta(point.gpuUtilAvg, point.gpuUtilMax)}
              <span class="text-[11px] text-muted-foreground">
                · {m.workers_telemetry_tooltip_peak({ value: formatPct(point.gpuUtilMax) })}
              </span>
            {/if}
          </dd>
        {/if}

        {#if summary?.hasGpu && point.gpuTempAvg != null}
          <dt class="flex items-center gap-1.5 font-sans whitespace-nowrap text-muted-foreground">
            <span class="size-1.5 shrink-0 rounded-full bg-chart-4" aria-hidden="true"></span>
            {m.workers_telemetry_tooltip_gpu_temp()}
          </dt>
          <dd class="text-right whitespace-nowrap text-foreground">
            {formatTemp(point.gpuTempAvg)}
            {#if hasPeakDelta(point.gpuTempAvg, point.gpuTempMax)}
              <span class="text-[11px] text-muted-foreground">
                · {m.workers_telemetry_tooltip_peak({ value: formatTemp(point.gpuTempMax) })}
              </span>
            {/if}
          </dd>
        {/if}

        {#if point.ramUsedBytesAvg != null || point.ramPercentAvg != null}
          <dt class="flex items-center gap-1.5 font-sans whitespace-nowrap text-muted-foreground">
            <span
              class={['size-1.5 shrink-0 rounded-full', summary?.hasGpu ? 'bg-chart-3' : 'bg-chart-1']}
              aria-hidden="true"></span>
            {m.workers_telemetry_tooltip_ram()}
          </dt>
          <dd class="text-right text-foreground">
            <span class="block whitespace-nowrap">
              {formatMemoryReading(point.ramUsedBytesAvg, point.ramTotalBytes, point.ramPercentAvg)}
            </span>
            {#if hasPeakDelta(point.ramPercentAvg, point.ramPercentMax)}
              <span class="block text-[11px] whitespace-nowrap text-muted-foreground">
                {m.workers_telemetry_tooltip_peak({
                  value:
                    point.ramUsedBytesMax != null
                      ? `${formatBytes(point.ramUsedBytesMax, locale)} (${formatPct(point.ramPercentMax)})`
                      : formatPct(point.ramPercentMax),
                })}
              </span>
            {/if}
          </dd>
        {/if}

        {#if point.cpuUtilAvg != null}
          <dt class="flex items-center gap-1.5 font-sans whitespace-nowrap text-muted-foreground">
            <span class="size-1.5 shrink-0 rounded-full bg-chart-2" aria-hidden="true"></span>
            {m.workers_telemetry_tooltip_cpu()}
          </dt>
          <dd class="text-right whitespace-nowrap text-foreground">
            {formatPct(point.cpuUtilAvg)}
            {#if hasPeakDelta(point.cpuUtilAvg, point.cpuUtilMax)}
              <span class="text-[11px] text-muted-foreground">
                · {m.workers_telemetry_tooltip_peak({ value: formatPct(point.cpuUtilMax) })}
              </span>
            {/if}
          </dd>
        {/if}

        {#if showHwRows && showWorkRows}
          <div class="col-span-2 my-0.5 border-t border-border/60" role="presentation"></div>
        {/if}

        {#if showWorkRows && point.slotsUsedAvg != null}
          <dt class="flex items-center gap-1.5 font-sans whitespace-nowrap text-muted-foreground">
            <span class="size-1.5 shrink-0 rounded-full bg-chart-1" aria-hidden="true"></span>
            {m.workers_telemetry_tooltip_slots()}
          </dt>
          <dd class="text-right whitespace-nowrap text-foreground">
            {point.slotsTotalMax != null && point.slotsTotalMax > 0
              ? `${formatCount(point.slotsUsedAvg)} / ${formatCount(point.slotsTotalMax)}`
              : formatCount(point.slotsUsedAvg)}
            {#if hasPeakDelta(point.slotsUsedAvg, point.slotsUsedMax, 0.05)}
              <span class="text-[11px] text-muted-foreground">
                · {m.workers_telemetry_tooltip_peak({ value: formatCount(point.slotsUsedMax) })}
              </span>
            {/if}
          </dd>
        {/if}

        {#if showWorkRows && point.activeTasksAvg != null}
          <dt class="flex items-center gap-1.5 font-sans whitespace-nowrap text-muted-foreground">
            <span class="size-1.5 shrink-0 rounded-full bg-chart-2" aria-hidden="true"></span>
            {m.workers_telemetry_tooltip_active_tasks()}
          </dt>
          <dd class="text-right whitespace-nowrap text-foreground">
            {formatCount(point.activeTasksAvg)}
            {#if hasPeakDelta(point.activeTasksAvg, point.activeTasksMax, 0.05)}
              <span class="text-[11px] text-muted-foreground">
                · {m.workers_telemetry_tooltip_peak({ value: formatCount(point.activeTasksMax) })}
              </span>
            {/if}
          </dd>
        {/if}

        {#if point.queuedTasksMax != null && point.queuedTasksMax > 0}
          <dt class="pl-3 font-sans whitespace-nowrap text-muted-foreground">
            {m.workers_telemetry_tooltip_queued_tasks()}
          </dt>
          <dd class="text-right whitespace-nowrap text-foreground">{formatCount(point.queuedTasksMax)}</dd>
        {/if}
      </dl>
    {/if}
  </div>
{/snippet}

<section class="route-section" aria-labelledby="worker-telemetry-history-heading">
  <div class="route-section-header items-center gap-y-2">
    <div class="flex min-w-0 flex-wrap items-baseline gap-x-3 gap-y-1">
      <div class="flex items-center gap-1.5">
        <h2 id="worker-telemetry-history-heading" class="route-section-title">
          {m.workers_telemetry_history_title()}
        </h2>
        <Field.Help hint={m.workers_telemetry_history_help()} />
      </div>
      <span class="font-technical text-xs text-muted-foreground tabular-nums">{metaCaption}</span>
    </div>

    <SegmentedControl
      options={windowOptions}
      value={selectedWindow}
      onValueChange={(next: WorkerTelemetryHistoryWindow) => {
        selectedWindow = next
      }}
      ariaLabel={m.workers_telemetry_window_label()}
      class="min-h-7 shrink-0 **:data-[slot=segmented-control-item]:min-h-5.5 **:data-[slot=segmented-control-item]:px-2.5 **:data-[slot=segmented-control-item]:font-technical **:data-[slot=segmented-control-item]:text-xs" />
  </div>

  {#if historyQuery.isPending}
    <div class="flex flex-col gap-4" role="status" aria-busy="true" aria-label={m.workers_telemetry_loading()}>
      <div class="flex flex-wrap items-center gap-x-6 gap-y-2 border-y border-border/80 py-2.5">
        {#each [0, 1, 2, 3] as idx (idx)}
          <div class="flex items-center gap-2">
            <Skeleton class="h-3.5 w-14" />
            <Skeleton class="h-4 w-16" />
          </div>
        {/each}
      </div>
      <div class="flex flex-wrap gap-2">
        <Skeleton class="h-6 w-20 rounded-md" />
        <Skeleton class="h-6 w-24 rounded-md" />
        <Skeleton class="h-6 w-20 rounded-md" />
      </div>
      <Skeleton class="h-48 w-full rounded-lg" />
      <div class="pt-1">
        <Skeleton class="mb-2 h-4 w-36" />
        <Skeleton class="h-28 w-full rounded-lg" />
      </div>
    </div>
  {:else if historyQuery.isError && !history}
    <RequestFailure
      title={m.workers_telemetry_load_failed()}
      message={localizeBackendErrorMessage(historyQuery.error)}
      retry={() => void historyQuery.refetch()}
      retrying={historyQuery.isFetching} />
  {:else if !dataset || !summary || summary.pointCount === 0}
    <div class="rounded-xl border border-border/80 px-5 py-8 text-center">
      <p class="text-sm font-medium text-foreground">
        {hasEverConnected
          ? m.workers_telemetry_empty_window_title({ window: windowLabel(selectedWindow) })
          : m.workers_telemetry_empty_title()}
      </p>
      <p class="mx-auto mt-1 max-w-md text-xs text-pretty text-muted-foreground">
        {hasEverConnected
          ? m.workers_telemetry_empty_window_description({ days: retentionDays })
          : m.workers_telemetry_empty_description({ days: retentionDays })}
      </p>
      {#if hasEverConnected && selectedWindow !== '7d'}
        <Button type="button" variant="outline" size="sm" class="mt-3" onclick={() => (selectedWindow = '7d')}>
          {m.workers_telemetry_empty_try_7d()}
        </Button>
      {/if}
    </div>
  {:else}
    {#if historyQuery.isError}
      <RequestFailure
        class="mb-4"
        title={m.workers_telemetry_load_failed()}
        message={localizeBackendErrorMessage(historyQuery.error)}
        retry={() => void historyQuery.refetch()}
        retrying={historyQuery.isFetching} />
    {/if}

    <!-- Multi-GPU Switcher Legend (only shown when node has 2+ GPUs) -->
    {#if isMultiGpu}
      {@const liveGpuList = worker.telemetry?.gpu_devices ?? []}
      <div
        class="mt-3 flex flex-wrap items-center gap-1.5"
        role="radiogroup"
        data-slot="worker-telemetry-gpu-switcher"
        aria-label={m.workers_telemetry_gpu_switcher_label()}>
        <button
          type="button"
          role="radio"
          aria-checked={effectiveGpuScope === 'all'}
          class={[
            'inline-flex items-center gap-1.5 rounded-[7px] border px-2.5 py-1 text-xs font-medium transition-[background-color,border-color,color] duration-[140ms]',
            effectiveGpuScope === 'all'
              ? 'border-primary/40 bg-primary/10 text-foreground'
              : 'border-border/70 bg-card/50 text-muted-foreground hover:bg-accent/60 hover:text-foreground',
          ]}
          onclick={() => (selectedGpuId = 'all')}>
          <span
            class={[
              'size-1.5 shrink-0 rounded-full',
              effectiveGpuScope === 'all' ? 'bg-primary' : 'bg-muted-foreground/50',
            ]}
            aria-hidden="true"></span>
          <span>{m.workers_telemetry_gpu_all({ count: gpuDevices.length })}</span>
        </button>

        {#each gpuDevices as gpu, idx (gpu.device_id)}
          {@const selected = effectiveGpuScope === gpu.device_id}
          {@const live = liveGpuList.find((g) => g.device_id === gpu.device_id)}
          {@const chipLabel = m.workers_telemetry_gpu_chip({ index: idx + 1, name: shortenGpuModelName(gpu.name) })}
          <button
            type="button"
            role="radio"
            aria-checked={selected}
            title={`${gpu.name} · ${formatBytes(gpu.vram_total_bytes, locale)} (${gpu.device_id})`}
            class={[
              'inline-flex items-center gap-1.5 rounded-[7px] border px-2.5 py-1 text-xs transition-[background-color,border-color,color] duration-[140ms]',
              selected
                ? 'border-primary/40 bg-primary/10 font-medium text-foreground'
                : 'border-border/70 bg-card/50 text-muted-foreground hover:bg-accent/60 hover:text-foreground',
            ]}
            onclick={() => (selectedGpuId = gpu.device_id)}>
            <span
              class={['size-1.5 shrink-0 rounded-full', selected ? 'bg-chart-1' : 'bg-muted-foreground/45']}
              aria-hidden="true"></span>
            <span>{chipLabel}</span>
            {#if live?.utilization_percent != null}
              <span class="font-technical text-[11px] opacity-75 tabular-nums">{live.utilization_percent}%</span>
            {:else if gpu.vram_total_bytes > 0}
              <span class="font-technical text-[11px] opacity-75 tabular-nums">
                {formatBytes(gpu.vram_total_bytes, locale)}
              </span>
            {/if}
          </button>
        {/each}
      </div>

      {#if effectiveGpuScope !== 'all' && !summary.hasSelectedGpuSamples}
        <p class="mt-2 text-xs text-muted-foreground" role="status">
          {m.workers_telemetry_gpu_no_card_data()}
        </p>
      {/if}
    {/if}

    <!-- Compact Window Peak Strip -->
    {#if peakReadouts.length > 0}
      <dl
        class={[
          'flex flex-wrap items-baseline gap-x-6 gap-y-2 border-y border-border/80 py-2.5 text-xs',
          isMultiGpu ? 'mt-3' : '',
        ]}>
        {#each peakReadouts as item (item.key)}
          <div class="flex min-w-0 items-baseline gap-1.5">
            <dt class="shrink-0 text-muted-foreground">{item.label}</dt>
            <dd class="flex min-w-0 items-baseline gap-1.5 font-technical tabular-nums">
              <span class="font-medium text-foreground">{item.value}</span>
              {#if item.detail}
                <span class="text-[11px] text-muted-foreground">{item.detail}</span>
              {/if}
            </dd>
          </div>
        {/each}
      </dl>
    {/if}

    <!-- Paired synchronized timeline charts -->
    <div class="mt-4 flex min-w-0 flex-col gap-5">
      {#if showHardwareChart}
        <div class="flex min-w-0 flex-col gap-2">
          <!-- Interactive Hardware Series Legend -->
          <div
            class="flex flex-wrap items-center gap-1.5"
            role="group"
            aria-label={m.workers_telemetry_series_toggle_group()}>
            {#each hardwareSeries as series (series.key)}
              {@const visible = isHardwareVisible(series.key)}
              <button
                type="button"
                aria-pressed={visible}
                class={[
                  'inline-flex items-center gap-1.5 rounded-[6px] border px-2 py-0.5 text-xs transition-[background-color,border-color,color,opacity] duration-[140ms] ease-[cubic-bezier(0.2,0,0,1)]',
                  visible
                    ? 'border-border/80 bg-card/70 text-foreground hover:bg-accent/60'
                    : 'border-transparent bg-transparent text-muted-foreground/70 opacity-65 hover:border-border/60 hover:bg-accent/40 hover:opacity-90',
                ]}
                onclick={() => toggleHardwareSeries(series.key)}>
                {@render seriesSwatch(series.color, series.dashArray)}
                <span class={!visible ? 'line-through decoration-muted-foreground/60' : undefined}>
                  {series.label}
                </span>
              </button>
            {/each}
          </div>

          <!-- Primary Hardware Load Chart -->
          <div
            class="h-48 min-w-0 select-none [&_.lc-axis-tick-label]:fill-muted-foreground [&_.lc-axis-tick-label]:font-technical [&_.lc-axis-tick-label]:tabular-nums"
            role="slider"
            tabindex="0"
            aria-label={m.workers_telemetry_hardware_chart_label()}
            aria-describedby={hardwareDescId}
            aria-valuemin={0}
            aria-valuemax={Math.max(0, samplePoints.length - 1)}
            aria-valuenow={selectedHardwareIndex}
            aria-valuetext={samplePoints[selectedHardwareIndex]
              ? readoutText(samplePoints[selectedHardwareIndex])
              : undefined}
            onfocus={(event) => {
              if (event.currentTarget.matches(':focus-visible')) showSample('hardware', selectedHardwareIndex)
            }}
            onpointerdown={(event) => {
              hardwareTouchPointer = event.pointerType === 'touch'
            }}
            onpointercancel={() => {
              hardwareTouchPointer = false
            }}
            onclick={(event) => handlePaneTouchClick('hardware', event)}
            onblur={() => hardwareContext?.tooltip.hide()}
            onkeydown={(event) => handlePaneKeydown('hardware', event)}>
            <span id={hardwareDescId} class="sr-only">{m.stats_chart_keyboard_help()}</span>
            <Chart
              data={points}
              x="bucket"
              xDomain={dataset.xDomain}
              y={primaryYAccessor}
              yDomain={[0, 100]}
              y1={showGpuTempAxis ? 'gpuTempAvg' : undefined}
              y1Domain={showGpuTempAxis ? [0, gpuTempAxisMax] : undefined}
              y1Range={showGpuTempAxis ? ({ height }) => [height, 0] : undefined}
              padding={{
                top: 14,
                right: sharedRightPadding,
                bottom: showWorkloadChart ? 10 : 26,
                left: sharedLeftPadding,
              }}
              tooltipContext={{ mode: 'bisect-x' }}
              bind:context={hardwareContext}>
              {#snippet children({ context: chart }: { context: TelemetryChartContext })}
                {@const guideX = resolveGuideX(chart, activePoint)}
                <Svg>
                  <defs>
                    <clipPath id={hardwareClipId}>
                      <rect x={0} y={-6} width={Math.max(0, chart.width)} height={Math.max(0, chart.height + 12)} />
                    </clipPath>
                  </defs>

                  <Axis
                    placement="left"
                    role="group"
                    aria-label={m.workers_telemetry_hardware_axis_percent()}
                    grid={{ stroke: 'var(--border)', opacity: 0.65 }}
                    ticks={[0, 50, 100]}
                    tickMarks={false}
                    format={(value: number) => `${value}%`}
                    tickLabelProps={{ fontSize: 11, fill: 'var(--muted-foreground)' }} />

                  {#if showGpuTempAxis}
                    <Axis
                      placement="right"
                      role="group"
                      aria-label={m.workers_telemetry_hardware_axis_temp()}
                      scale={chart.y1Scale}
                      ticks={gpuTempTicks}
                      tickMarks={false}
                      format={(value: number) => `${value}°C`}
                      class={gpuTempAxisDimmed
                        ? 'opacity-35 transition-opacity duration-[140ms]'
                        : 'transition-opacity duration-[140ms]'}
                      tickLabelProps={{ fontSize: 11, fill: 'var(--muted-foreground)' }} />
                  {/if}

                  {#if !showWorkloadChart}
                    <Axis
                      placement="bottom"
                      rule={{ stroke: 'var(--border)' }}
                      ticks={5}
                      tickMarks={false}
                      format={axisTickLabel}
                      tickOcclusion={{ priority: 'start-end', padding: 10 }}
                      tickLabelProps={{ fontSize: 11, fill: 'var(--muted-foreground)' }} />
                  {:else}
                    <line
                      x1={0}
                      y1={chart.height}
                      x2={chart.width}
                      y2={chart.height}
                      stroke="var(--border)"
                      stroke-width="1" />
                  {/if}

                  <!-- Clipped data bands & curves -->
                  <g clip-path={`url(#${hardwareClipId})`}>
                    {#each hardwareSeries as series (series.key)}
                      {#if isHardwareVisible(series.key)}
                        {#if series.showPeakBand}
                          {@const band = gapAwareBandPath(chart, points, series.getAvg, series.getMax, series.axis)}
                          {#if band}
                            <Path
                              pathData={band}
                              aria-hidden="true"
                              fill={series.color}
                              fillOpacity={0.14}
                              stroke="none"
                              motion="none" />
                          {/if}
                        {/if}
                        {@const line = gapAwareLinePath(chart, points, series.getAvg, series.axis)}
                        {#if line}
                          <Path
                            pathData={line}
                            aria-label={series.label}
                            fill="none"
                            stroke={series.color}
                            strokeWidth={series.strokeWidth}
                            stroke-dasharray={series.dashArray}
                            stroke-linecap="round"
                            stroke-linejoin="round"
                            motion="none" />
                        {/if}
                      {/if}
                    {/each}
                  </g>

                  <!-- Isolated & single-point markers (never blank SVG for 1-point or post-gap samples) -->
                  {#each hardwareSeries as series (series.key)}
                    {#if isHardwareVisible(series.key)}
                      {#each isolatedSeriesPoints(points, series.getAvg) as isoPoint (isoPoint.timestampMs)}
                        {@const coord = resolveCoord(chart, isoPoint, series.getAvg(isoPoint), series.axis)}
                        {@const maxCoord =
                          series.showPeakBand && hasPeakDelta(series.getAvg(isoPoint), series.getMax(isoPoint))
                            ? resolveCoord(chart, isoPoint, series.getMax(isoPoint), series.axis)
                            : null}
                        {#if coord}
                          {#if maxCoord}
                            <line
                              x1={coord.x}
                              y1={coord.y}
                              x2={maxCoord.x}
                              y2={maxCoord.y}
                              stroke={series.color}
                              stroke-width="1.5"
                              stroke-opacity="0.55"
                              aria-hidden="true" />
                            <Circle
                              cx={maxCoord.x}
                              cy={maxCoord.y}
                              r={2.5}
                              fill="var(--background)"
                              stroke={series.color}
                              strokeWidth={1.5}
                              aria-hidden="true"
                              {motion} />
                          {/if}
                          <Circle
                            cx={coord.x}
                            cy={coord.y}
                            r={3.5}
                            fill={series.color}
                            stroke="var(--background)"
                            strokeWidth={1.5}
                            aria-hidden="true"
                            {motion} />
                        {/if}
                      {/each}
                    {/if}
                  {/each}

                  <!-- Synchronized crosshair & active point markers -->
                  {#if guideX != null && activePoint}
                    <line
                      x1={guideX}
                      y1={0}
                      x2={guideX}
                      y2={chart.height}
                      stroke="var(--muted-foreground)"
                      stroke-width="1"
                      stroke-opacity="0.4"
                      stroke-dasharray={activePoint.isGap ? '3 3' : undefined}
                      pointer-events="none"
                      aria-hidden="true" />
                    {#if !activePoint.isGap}
                      {#each hardwareSeries as series (series.key)}
                        {#if isHardwareVisible(series.key)}
                          {@const coord = resolveCoord(chart, activePoint, series.getAvg(activePoint), series.axis)}
                          {#if coord}
                            <Circle
                              cx={coord.x}
                              cy={coord.y}
                              r={3.5}
                              fill={series.color}
                              stroke="var(--background)"
                              strokeWidth={1.5}
                              pointer-events="none"
                              aria-hidden="true"
                              motion="none" />
                          {/if}
                        {/if}
                      {/each}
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
                  class="rounded-[8px] border border-border bg-popover px-3 py-2 text-popover-foreground shadow-md">
                  {#snippet children({ data: point }: { data: WorkerTelemetryChartPoint })}
                    {@render telemetryTooltipContent(point)}
                  {/snippet}
                </Tooltip.Root>
              {/snippet}
            </Chart>
          </div>
        </div>
      {/if}

      {#if showWorkloadChart}
        <div class="flex min-w-0 flex-col gap-2">
          <!-- Workload Header, Series Toggles & Capacity Reference -->
          <div class="flex flex-wrap items-center justify-between gap-x-3 gap-y-1.5">
            <div class="flex flex-wrap items-center gap-x-3 gap-y-1.5">
              <h3 class="text-xs font-medium text-muted-foreground">{m.workers_telemetry_workload_title()}</h3>
              <div
                class="flex flex-wrap items-center gap-1.5"
                role="group"
                aria-label={m.workers_telemetry_workload_toggle_group()}>
                {#each workloadSeries as series (series.key)}
                  {@const visible = isWorkloadVisible(series.key)}
                  <button
                    type="button"
                    aria-pressed={visible}
                    class={[
                      'inline-flex items-center gap-1.5 rounded-[6px] border px-2 py-0.5 text-xs transition-[background-color,border-color,color,opacity] duration-[140ms] ease-[cubic-bezier(0.2,0,0,1)]',
                      visible
                        ? 'border-border/80 bg-card/70 text-foreground hover:bg-accent/60'
                        : 'border-transparent bg-transparent text-muted-foreground/70 opacity-65 hover:border-border/60 hover:bg-accent/40 hover:opacity-90',
                    ]}
                    onclick={() => toggleWorkloadSeries(series.key)}>
                    {@render seriesSwatch(series.color, series.dashArray)}
                    <span class={!visible ? 'line-through decoration-muted-foreground/60' : undefined}>
                      {series.label}
                    </span>
                  </button>
                {/each}
              </div>
            </div>

            {#if summary.maxSlotsTotal > 0}
              <span class="font-technical text-[11px] text-muted-foreground tabular-nums">
                {m.workers_telemetry_workload_capacity({ count: summary.maxSlotsTotal })}
              </span>
            {/if}
          </div>

          <!-- Compact Workload / Concurrency Chart (pixel-aligned horizontally with hardware chart) -->
          <div
            class="h-28 min-w-0 select-none [&_.lc-axis-tick-label]:fill-muted-foreground [&_.lc-axis-tick-label]:font-technical [&_.lc-axis-tick-label]:tabular-nums"
            role="slider"
            tabindex="0"
            aria-label={m.workers_telemetry_workload_chart_label()}
            aria-describedby={workloadDescId}
            aria-valuemin={0}
            aria-valuemax={Math.max(0, samplePoints.length - 1)}
            aria-valuenow={selectedWorkloadIndex}
            aria-valuetext={samplePoints[selectedWorkloadIndex]
              ? readoutText(samplePoints[selectedWorkloadIndex])
              : undefined}
            onfocus={(event) => {
              if (event.currentTarget.matches(':focus-visible')) showSample('workload', selectedWorkloadIndex)
            }}
            onpointerdown={(event) => {
              workloadTouchPointer = event.pointerType === 'touch'
            }}
            onpointercancel={() => {
              workloadTouchPointer = false
            }}
            onclick={(event) => handlePaneTouchClick('workload', event)}
            onblur={() => workloadContext?.tooltip.hide()}
            onkeydown={(event) => handlePaneKeydown('workload', event)}>
            <span id={workloadDescId} class="sr-only">{m.stats_chart_keyboard_help()}</span>
            <Chart
              data={points}
              x="bucket"
              xDomain={dataset.xDomain}
              y="slotsUsedAvg"
              yDomain={[0, workloadYMax]}
              padding={{ top: 10, right: sharedRightPadding, bottom: 26, left: sharedLeftPadding }}
              tooltipContext={{ mode: 'bisect-x' }}
              bind:context={workloadContext}>
              {#snippet children({ context: chart }: { context: TelemetryChartContext })}
                {@const guideX = resolveGuideX(chart, activePoint)}
                {@const capY =
                  summary.maxSlotsTotal > 0 && chart.yScale ? Number(chart.yScale(summary.maxSlotsTotal)) : null}
                <Svg>
                  <defs>
                    <clipPath id={workloadClipId}>
                      <rect x={0} y={-6} width={Math.max(0, chart.width)} height={Math.max(0, chart.height + 12)} />
                    </clipPath>
                  </defs>

                  <Axis
                    placement="left"
                    role="group"
                    aria-label={m.workers_telemetry_workload_axis()}
                    grid={{ stroke: 'var(--border)', opacity: 0.65 }}
                    ticks={workloadYTicks}
                    tickMarks={false}
                    format={(value: number) => String(Math.round(value))}
                    tickLabelProps={{ fontSize: 11, fill: 'var(--muted-foreground)' }} />

                  <Axis
                    placement="bottom"
                    rule={{ stroke: 'var(--border)' }}
                    ticks={5}
                    tickMarks={false}
                    format={axisTickLabel}
                    tickOcclusion={{ priority: 'start-end', padding: 10 }}
                    tickLabelProps={{ fontSize: 11, fill: 'var(--muted-foreground)' }} />

                  <!-- Capacity ceiling reference line -->
                  {#if capY != null && Number.isFinite(capY)}
                    <line
                      x1={0}
                      y1={capY}
                      x2={chart.width}
                      y2={capY}
                      stroke="var(--muted-foreground)"
                      stroke-opacity="0.45"
                      stroke-width="1"
                      stroke-dasharray="4 4"
                      aria-hidden="true" />
                  {/if}

                  <!-- Clipped workload bands & curves -->
                  <g clip-path={`url(#${workloadClipId})`}>
                    {#each workloadSeries as series (series.key)}
                      {#if isWorkloadVisible(series.key)}
                        {#if series.showPeakBand}
                          {@const band = gapAwareBandPath(chart, points, series.getAvg, series.getMax, 'y')}
                          {#if band}
                            <Path
                              pathData={band}
                              aria-hidden="true"
                              fill={series.color}
                              fillOpacity={0.14}
                              stroke="none"
                              motion="none" />
                          {/if}
                        {/if}
                        {@const line = gapAwareLinePath(chart, points, series.getAvg, 'y')}
                        {#if line}
                          <Path
                            pathData={line}
                            aria-label={series.label}
                            fill="none"
                            stroke={series.color}
                            strokeWidth={series.strokeWidth}
                            stroke-dasharray={series.dashArray}
                            stroke-linecap="round"
                            stroke-linejoin="round"
                            motion="none" />
                        {/if}
                      {/if}
                    {/each}
                  </g>

                  <!-- Isolated & single-point workload markers -->
                  {#each workloadSeries as series (series.key)}
                    {#if isWorkloadVisible(series.key)}
                      {#each isolatedSeriesPoints(points, series.getAvg) as isoPoint (isoPoint.timestampMs)}
                        {@const coord = resolveCoord(chart, isoPoint, series.getAvg(isoPoint), 'y')}
                        {@const maxCoord =
                          series.showPeakBand && hasPeakDelta(series.getAvg(isoPoint), series.getMax(isoPoint), 0.05)
                            ? resolveCoord(chart, isoPoint, series.getMax(isoPoint), 'y')
                            : null}
                        {#if coord}
                          {#if maxCoord}
                            <line
                              x1={coord.x}
                              y1={coord.y}
                              x2={maxCoord.x}
                              y2={maxCoord.y}
                              stroke={series.color}
                              stroke-width="1.5"
                              stroke-opacity="0.55"
                              aria-hidden="true" />
                            <Circle
                              cx={maxCoord.x}
                              cy={maxCoord.y}
                              r={2.5}
                              fill="var(--background)"
                              stroke={series.color}
                              strokeWidth={1.5}
                              aria-hidden="true"
                              {motion} />
                          {/if}
                          <Circle
                            cx={coord.x}
                            cy={coord.y}
                            r={3.5}
                            fill={series.color}
                            stroke="var(--background)"
                            strokeWidth={1.5}
                            aria-hidden="true"
                            {motion} />
                        {/if}
                      {/each}
                    {/if}
                  {/each}

                  <!-- Synchronized crosshair & active point markers -->
                  {#if guideX != null && activePoint}
                    <line
                      x1={guideX}
                      y1={0}
                      x2={guideX}
                      y2={chart.height}
                      stroke="var(--muted-foreground)"
                      stroke-width="1"
                      stroke-opacity="0.4"
                      stroke-dasharray={activePoint.isGap ? '3 3' : undefined}
                      pointer-events="none"
                      aria-hidden="true" />
                    {#if !activePoint.isGap}
                      {#each workloadSeries as series (series.key)}
                        {#if isWorkloadVisible(series.key)}
                          {@const coord = resolveCoord(chart, activePoint, series.getAvg(activePoint), 'y')}
                          {#if coord}
                            <Circle
                              cx={coord.x}
                              cy={coord.y}
                              r={3.5}
                              fill={series.color}
                              stroke="var(--background)"
                              strokeWidth={1.5}
                              pointer-events="none"
                              aria-hidden="true"
                              motion="none" />
                          {/if}
                        {/if}
                      {/each}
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
                  class="rounded-[8px] border border-border bg-popover px-3 py-2 text-popover-foreground shadow-md">
                  {#snippet children({ data: point }: { data: WorkerTelemetryChartPoint })}
                    {@render telemetryTooltipContent(point)}
                  {/snippet}
                </Tooltip.Root>
              {/snippet}
            </Chart>
          </div>
        </div>
      {/if}
    </div>
  {/if}
</section>
