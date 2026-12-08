import type { Locale } from '#lib/paraglide/runtime.js'
import type {
  WorkerDetailView,
  WorkerGpuTelemetryHistoryPoint,
  WorkerSseEvent,
  WorkerTelemetryGpuDeviceInfo,
  WorkerTelemetryHistoryPoint,
  WorkerTelemetryHistoryResolution,
  WorkerTelemetryHistoryView,
  WorkerTelemetryHistoryWindow,
} from '#lib/types/worker.js'

export const WORKER_TELEMETRY_WINDOWS = [
  '1h',
  '6h',
  '24h',
  '7d',
] as const satisfies readonly WorkerTelemetryHistoryWindow[]

/** `'all'` aggregates across all GPUs; any other value targets a specific GPU `device_id`. */
export type WorkerGpuScope = 'all' | (string & {})

const ONE_HOUR_MS = 3_600_000
const LIVE_MERGE_INTERVAL_MS = 10_000
const MAX_LIVE_1H_POINTS = 480

/**
 * Produces a concise GPU model label suitable for multi-GPU switcher pills
 * while keeping full model names in tooltips.
 */
export function shortenGpuModelName(name: string): string {
  const cleaned = name
    .trim()
    .replace(/^NVIDIA\s+/i, '')
    .replace(/^GeForce\s+/i, '')
    .replace(/^Tesla\s+/i, '')
    .replace(/^AMD\s+Radeon\s+/i, 'Radeon ')
    .replace(/^Intel\(R\)\s+/i, 'Intel ')
  return cleaned || name.trim()
}

/**
 * Resolves the canonical ordered list of GPU devices for the switcher legend,
 * merging history metadata with the worker's latest hardware snapshot.
 */
export function resolveTelemetryGpuDevices(
  history: WorkerTelemetryHistoryView | undefined,
  worker: WorkerDetailView | undefined,
): WorkerTelemetryGpuDeviceInfo[] {
  const devices: WorkerTelemetryGpuDeviceInfo[] = []
  const seen = new Set<string>()

  const hwDevices = worker?.hardware_snapshot?.gpu_devices ?? []
  for (const dev of hwDevices) {
    const id = dev.device_id.trim()
    if (!id || seen.has(id)) continue
    seen.add(id)
    devices.push({ device_id: id, name: dev.name, backend: dev.backend, vram_total_bytes: dev.total_vram_bytes })
  }

  for (const dev of history?.gpu_devices ?? []) {
    const id = dev.device_id.trim()
    if (!id || seen.has(id)) continue
    seen.add(id)
    devices.push({ device_id: id, name: dev.name || id, backend: dev.backend, vram_total_bytes: dev.vram_total_bytes })
  }

  return devices
}

export interface WorkerTelemetryChartPoint {
  bucket: Date
  timestampMs: number
  isGap: boolean
  resolution: WorkerTelemetryHistoryResolution | null
  sampleCount: number
  vramTotalBytes: number | null
  vramUsedBytesAvg: number | null
  vramUsedBytesMax: number | null
  vramPercentAvg: number | null
  vramPercentMax: number | null
  gpuUtilAvg: number | null
  gpuUtilMax: number | null
  gpuTempAvg: number | null
  gpuTempMax: number | null
  ramTotalBytes: number | null
  ramUsedBytesAvg: number | null
  ramUsedBytesMax: number | null
  ramPercentAvg: number | null
  ramPercentMax: number | null
  cpuUtilAvg: number | null
  cpuUtilMax: number | null
  diskTotalBytes: number | null
  diskAvailableBytesMin: number | null
  slotsTotalMax: number | null
  slotsUsedAvg: number | null
  slotsUsedMax: number | null
  activeTasksAvg: number | null
  activeTasksMax: number | null
  queuedTasksMax: number | null
  activeDownloadsMax: number | null
}

export interface WorkerTelemetryChartSummary {
  hasGpu: boolean
  gpuCount: number
  selectedGpuId: WorkerGpuScope
  hasSelectedGpuSamples: boolean
  hasVramSeries: boolean
  hasGpuUtilSeries: boolean
  hasGpuTempSeries: boolean
  hasRamSeries: boolean
  hasCpuSeries: boolean
  hasWorkloadSeries: boolean
  pointCount: number
  peakVramUsedBytes: number | null
  vramTotalBytes: number | null
  peakVramPercent: number | null
  peakGpuUtilPercent: number | null
  peakGpuTempCelsius: number | null
  peakRamUsedBytes: number | null
  ramTotalBytes: number | null
  peakRamPercent: number | null
  peakCpuUtilPercent: number | null
  peakSlotsUsed: number
  maxSlotsTotal: number
  peakActiveTasks: number
  peakQueuedTasks: number
}

export interface WorkerTelemetryChartDataset {
  points: WorkerTelemetryChartPoint[]
  summary: WorkerTelemetryChartSummary
  xDomain: [Date, Date]
}

function clampPercent(used: number | null | undefined, total: number | null | undefined): number | null {
  if (used == null || total == null || !Number.isFinite(used) || !Number.isFinite(total) || total <= 0) {
    return null
  }
  const pct = (used / total) * 100
  return Math.round(Math.min(100, Math.max(0, pct)) * 10) / 10
}

function maxNullable(a: number | null, b: number | null): number | null {
  if (a == null) return b
  if (b == null) return a
  return Math.max(a, b)
}

function gapThresholdMs(
  prevResolution: WorkerTelemetryHistoryResolution,
  nextResolution: WorkerTelemetryHistoryResolution,
): number {
  // Stitched boundary (1m persisted bucket -> 15s live ring): allow up to 3 minutes before breaking.
  if (prevResolution !== nextResolution) {
    return 3 * 60_000
  }
  switch (nextResolution) {
    case '15s':
      return 75_000
    case '1m':
      return 3 * 60_000
    case '5m':
      return 15 * 60_000
    case '15m':
      return 45 * 60_000
    case '1h':
      return 3 * 3_600_000
  }
}

function createGapPoint(timestampMs: number): WorkerTelemetryChartPoint {
  return {
    bucket: new Date(timestampMs),
    timestampMs,
    isGap: true,
    resolution: null,
    sampleCount: 0,
    vramTotalBytes: null,
    vramUsedBytesAvg: null,
    vramUsedBytesMax: null,
    vramPercentAvg: null,
    vramPercentMax: null,
    gpuUtilAvg: null,
    gpuUtilMax: null,
    gpuTempAvg: null,
    gpuTempMax: null,
    ramTotalBytes: null,
    ramUsedBytesAvg: null,
    ramUsedBytesMax: null,
    ramPercentAvg: null,
    ramPercentMax: null,
    cpuUtilAvg: null,
    cpuUtilMax: null,
    diskTotalBytes: null,
    diskAvailableBytesMin: null,
    slotsTotalMax: null,
    slotsUsedAvg: null,
    slotsUsedMax: null,
    activeTasksAvg: null,
    activeTasksMax: null,
    queuedTasksMax: null,
    activeDownloadsMax: null,
  }
}

/**
 * Converts backend telemetry history into gap-aware chart points and window summary stats.
 * Offline periods insert explicit null break points so SVG paths never bridge across missing intervals.
 * When `selectedGpuId` targets a specific GPU on a multi-GPU node, VRAM/GPU load/temp series reflect
 * that card alone while RAM, CPU, and workload remain host-level metrics.
 */
export function buildWorkerTelemetryChartDataset(
  history: WorkerTelemetryHistoryView,
  selectedGpuId: WorkerGpuScope = 'all',
): WorkerTelemetryChartDataset {
  const points: WorkerTelemetryChartPoint[] = []
  const targetGpuId = selectedGpuId !== 'all' ? selectedGpuId : null
  const targetGpuMeta = targetGpuId ? (history.gpu_devices?.find((g) => g.device_id === targetGpuId) ?? null) : null
  const fallbackVramTotal = targetGpuId
    ? targetGpuMeta && targetGpuMeta.vram_total_bytes > 0
      ? targetGpuMeta.vram_total_bytes
      : null
    : (history.vram_total_bytes ?? null)

  let hasSelectedGpuSamples = false
  let hasVramSeries = false
  let hasGpuUtilSeries = false
  let hasGpuTempSeries = false
  let hasRamSeries = false
  let hasCpuSeries = false
  let hasWorkloadSeries = false

  let peakVramUsedBytes: number | null = null
  let peakVramPercent: number | null = null
  let peakGpuUtilPercent: number | null = null
  let peakGpuTempCelsius: number | null = null
  let peakRamUsedBytes: number | null = null
  let peakRamPercent: number | null = null
  let peakCpuUtilPercent: number | null = null
  let peakSlotsUsed = 0
  let maxSlotsTotal = 0
  let peakActiveTasks = 0
  let peakQueuedTasks = 0

  let prevPoint: WorkerTelemetryHistoryPoint | null = null

  for (const row of history.points) {
    if (prevPoint != null) {
      const delta = row.timestamp_ms - prevPoint.timestamp_ms
      if (delta > gapThresholdMs(prevPoint.resolution, row.resolution)) {
        points.push(createGapPoint(prevPoint.timestamp_ms + Math.floor(delta / 2)))
      }
    }

    const gpuSlice = targetGpuId ? row.gpu_devices?.find((g) => g.device_id === targetGpuId) : undefined
    if (gpuSlice) {
      hasSelectedGpuSamples = true
    }

    const vramTotal = targetGpuId
      ? (gpuSlice?.vram_total_bytes ?? fallbackVramTotal)
      : (row.vram_total_bytes ?? fallbackVramTotal)
    const vramAvg = targetGpuId ? (gpuSlice?.vram_used_bytes_avg ?? null) : (row.vram_used_bytes_avg ?? null)
    const vramMax = targetGpuId ? (gpuSlice?.vram_used_bytes_max ?? vramAvg) : (row.vram_used_bytes_max ?? vramAvg)
    const vramPctAvg = clampPercent(vramAvg, vramTotal)
    const vramPctMax = clampPercent(vramMax, vramTotal)

    const ramTotal = row.ram_total_bytes ?? history.ram_total_bytes ?? null
    const ramAvg = row.ram_used_bytes_avg ?? null
    const ramMax = row.ram_used_bytes_max ?? ramAvg
    const ramPctAvg = clampPercent(ramAvg, ramTotal)
    const ramPctMax = clampPercent(ramMax, ramTotal)

    const gpuUtilAvg = targetGpuId
      ? (gpuSlice?.gpu_utilization_percent_avg ?? null)
      : (row.gpu_utilization_percent_avg ?? null)
    const gpuUtilMax = targetGpuId
      ? (gpuSlice?.gpu_utilization_percent_max ?? gpuUtilAvg)
      : (row.gpu_utilization_percent_max ?? gpuUtilAvg)
    const gpuTempAvg = targetGpuId
      ? (gpuSlice?.gpu_temperature_celsius_avg ?? null)
      : (row.gpu_temperature_celsius_avg ?? null)
    const gpuTempMax = targetGpuId
      ? (gpuSlice?.gpu_temperature_celsius_max ?? gpuTempAvg)
      : (row.gpu_temperature_celsius_max ?? gpuTempAvg)
    const cpuUtilAvg = row.cpu_utilization_percent_avg ?? null
    const cpuUtilMax = row.cpu_utilization_percent_max ?? cpuUtilAvg

    if (vramPctAvg != null || vramAvg != null) hasVramSeries = true
    if (gpuUtilAvg != null) hasGpuUtilSeries = true
    if (gpuTempAvg != null) hasGpuTempSeries = true
    if (ramPctAvg != null || ramAvg != null) hasRamSeries = true
    if (cpuUtilAvg != null) hasCpuSeries = true
    if (row.slots_total_max > 0 || row.slots_used_max > 0 || row.active_tasks_max > 0 || row.queued_tasks_max > 0) {
      hasWorkloadSeries = true
    }

    peakVramUsedBytes = maxNullable(peakVramUsedBytes, vramMax)
    peakVramPercent = maxNullable(peakVramPercent, vramPctMax)
    peakGpuUtilPercent = maxNullable(peakGpuUtilPercent, gpuUtilMax)
    peakGpuTempCelsius = maxNullable(peakGpuTempCelsius, gpuTempMax)
    peakRamUsedBytes = maxNullable(peakRamUsedBytes, ramMax)
    peakRamPercent = maxNullable(peakRamPercent, ramPctMax)
    peakCpuUtilPercent = maxNullable(peakCpuUtilPercent, cpuUtilMax)
    peakSlotsUsed = Math.max(peakSlotsUsed, row.slots_used_max)
    maxSlotsTotal = Math.max(maxSlotsTotal, row.slots_total_max)
    peakActiveTasks = Math.max(peakActiveTasks, row.active_tasks_max)
    peakQueuedTasks = Math.max(peakQueuedTasks, row.queued_tasks_max)

    points.push({
      bucket: new Date(row.timestamp_ms),
      timestampMs: row.timestamp_ms,
      isGap: false,
      resolution: row.resolution,
      sampleCount: row.sample_count,
      vramTotalBytes: vramTotal,
      vramUsedBytesAvg: vramAvg,
      vramUsedBytesMax: vramMax,
      vramPercentAvg: vramPctAvg,
      vramPercentMax: vramPctMax,
      gpuUtilAvg,
      gpuUtilMax,
      gpuTempAvg,
      gpuTempMax,
      ramTotalBytes: ramTotal,
      ramUsedBytesAvg: ramAvg,
      ramUsedBytesMax: ramMax,
      ramPercentAvg: ramPctAvg,
      ramPercentMax: ramPctMax,
      cpuUtilAvg,
      cpuUtilMax,
      diskTotalBytes: row.disk_total_bytes ?? history.disk_total_bytes ?? null,
      diskAvailableBytesMin: row.disk_available_bytes_min ?? null,
      slotsTotalMax: row.slots_total_max,
      slotsUsedAvg: row.slots_used_avg,
      slotsUsedMax: row.slots_used_max,
      activeTasksAvg: row.active_tasks_avg,
      activeTasksMax: row.active_tasks_max,
      queuedTasksMax: row.queued_tasks_max,
      activeDownloadsMax: row.active_downloads_max,
    })

    prevPoint = row
  }

  const startMs = Math.min(history.start_ms, history.end_ms - 60_000)
  const endMs = Math.max(history.end_ms, startMs + 60_000)

  return {
    points,
    summary: {
      hasGpu: history.has_gpu || hasVramSeries || hasGpuUtilSeries || hasGpuTempSeries,
      gpuCount: history.gpu_count,
      selectedGpuId: targetGpuId ?? 'all',
      hasSelectedGpuSamples: targetGpuId == null ? true : hasSelectedGpuSamples,
      hasVramSeries,
      hasGpuUtilSeries,
      hasGpuTempSeries,
      hasRamSeries,
      hasCpuSeries: history.has_cpu_utilization || hasCpuSeries,
      hasWorkloadSeries,
      pointCount: history.points.length,
      peakVramUsedBytes,
      vramTotalBytes: fallbackVramTotal,
      peakVramPercent,
      peakGpuUtilPercent,
      peakGpuTempCelsius,
      peakRamUsedBytes,
      ramTotalBytes: history.ram_total_bytes ?? null,
      peakRamPercent,
      peakCpuUtilPercent,
      peakSlotsUsed,
      maxSlotsTotal,
      peakActiveTasks,
      peakQueuedTasks,
    },
    xDomain: [new Date(startMs), new Date(endMs)],
  }
}

function mergePerGpuPointSlices(
  prev: readonly WorkerGpuTelemetryHistoryPoint[] | undefined,
  next: readonly WorkerGpuTelemetryHistoryPoint[] | undefined,
): WorkerGpuTelemetryHistoryPoint[] | undefined {
  if (!next || next.length === 0) return prev ? [...prev] : undefined
  if (!prev || prev.length === 0) return [...next]
  const merged = new Map<string, WorkerGpuTelemetryHistoryPoint>()
  for (const item of prev) {
    merged.set(item.device_id, { ...item })
  }
  for (const item of next) {
    const existing = merged.get(item.device_id)
    if (!existing) {
      merged.set(item.device_id, { ...item })
      continue
    }
    merged.set(item.device_id, {
      device_id: item.device_id,
      vram_total_bytes: item.vram_total_bytes ?? existing.vram_total_bytes,
      vram_used_bytes_avg: item.vram_used_bytes_avg ?? existing.vram_used_bytes_avg,
      vram_used_bytes_max: maxNullable(existing.vram_used_bytes_max ?? null, item.vram_used_bytes_max ?? null),
      gpu_utilization_percent_avg: item.gpu_utilization_percent_avg ?? existing.gpu_utilization_percent_avg,
      gpu_utilization_percent_max: maxNullable(
        existing.gpu_utilization_percent_max ?? null,
        item.gpu_utilization_percent_max ?? null,
      ),
      gpu_temperature_celsius_avg: item.gpu_temperature_celsius_avg ?? existing.gpu_temperature_celsius_avg,
      gpu_temperature_celsius_max: maxNullable(
        existing.gpu_temperature_celsius_max ?? null,
        item.gpu_temperature_celsius_max ?? null,
      ),
    })
  }
  return Array.from(merged.values())
}

/**
 * Incrementally folds live `worker_telemetry` SSE events into the cached `1h` history window
 * so the overview chart glides forward in near real-time without polling.
 */
export function applyWorkerTelemetrySseToHistory(
  history: WorkerTelemetryHistoryView,
  worker: WorkerDetailView | undefined,
  event: WorkerSseEvent,
): WorkerTelemetryHistoryView {
  if (history.window !== '1h' || event.type !== 'worker_telemetry' || event.payload.worker_id !== history.worker_id) {
    return history
  }
  const { telemetry, capability_slots: slots, timestamp_ms: ts } = event.payload
  const hw = worker?.hardware_snapshot

  const vramTotal =
    hw && hw.gpu_devices.length > 0
      ? hw.gpu_devices.reduce((sum, g) => sum + g.total_vram_bytes, 0)
      : telemetry && telemetry.gpu_devices.length > 0
        ? telemetry.gpu_devices.reduce((sum, g) => sum + g.used_vram_bytes + g.free_vram_bytes, 0)
        : (history.vram_total_bytes ?? null)
  const vramUsed =
    telemetry && telemetry.gpu_devices.length > 0
      ? telemetry.gpu_devices.reduce((sum, g) => sum + g.used_vram_bytes, 0)
      : null

  let gpuUtil: number | null = null
  let gpuTemp: number | null = null
  if (telemetry) {
    for (const dev of telemetry.gpu_devices) {
      if (dev.utilization_percent != null) {
        gpuUtil = gpuUtil == null ? dev.utilization_percent : Math.max(gpuUtil, dev.utilization_percent)
      }
      if (dev.temperature_celsius != null) {
        gpuTemp = gpuTemp == null ? dev.temperature_celsius : Math.max(gpuTemp, dev.temperature_celsius)
      }
    }
  }

  const perGpuSlices: WorkerGpuTelemetryHistoryPoint[] | undefined =
    telemetry && telemetry.gpu_devices.length > 1
      ? telemetry.gpu_devices
          .map((dev): WorkerGpuTelemetryHistoryPoint | null => {
            const deviceId = dev.device_id.trim()
            if (!deviceId) return null
            const hwMatch = hw?.gpu_devices.find((g) => g.device_id.trim() === deviceId)
            const devTotal =
              hwMatch && hwMatch.total_vram_bytes > 0
                ? hwMatch.total_vram_bytes
                : dev.used_vram_bytes + dev.free_vram_bytes > 0
                  ? dev.used_vram_bytes + dev.free_vram_bytes
                  : null
            return {
              device_id: deviceId,
              vram_total_bytes: devTotal,
              vram_used_bytes_avg: dev.used_vram_bytes,
              vram_used_bytes_max: dev.used_vram_bytes,
              gpu_utilization_percent_avg: dev.utilization_percent ?? null,
              gpu_utilization_percent_max: dev.utilization_percent ?? null,
              gpu_temperature_celsius_avg: dev.temperature_celsius ?? null,
              gpu_temperature_celsius_max: dev.temperature_celsius ?? null,
            }
          })
          .filter((item): item is WorkerGpuTelemetryHistoryPoint => item != null)
      : undefined

  const ramTotal = hw?.total_memory_bytes ?? history.ram_total_bytes ?? null
  const ramUsed =
    ramTotal != null && telemetry?.available_memory_bytes != null
      ? Math.max(0, ramTotal - telemetry.available_memory_bytes)
      : null
  const diskTotal = hw?.storage?.runtime_root_total_bytes ?? history.disk_total_bytes ?? null
  const diskAvailable = telemetry?.runtime_root_available_bytes ?? null

  const slotsTotal = slots.reduce((sum, s) => sum + s.total_slots, 0)
  const slotsUsed = slots.reduce((sum, s) => sum + s.used_slots, 0)
  const activeTasks = Math.max(worker?.active_task_ids.length ?? 0, telemetry?.active_tasks ?? 0)
  const queuedTasks = telemetry?.queued_tasks ?? 0
  const activeDownloads = telemetry?.active_downloads ?? 0

  const nextPoint: WorkerTelemetryHistoryPoint = {
    timestamp_ms: ts,
    resolution: '15s',
    sample_count: 1,
    vram_total_bytes: vramTotal,
    vram_used_bytes_avg: vramUsed,
    vram_used_bytes_max: vramUsed,
    gpu_utilization_percent_avg: gpuUtil,
    gpu_utilization_percent_max: gpuUtil,
    gpu_temperature_celsius_avg: gpuTemp,
    gpu_temperature_celsius_max: gpuTemp,
    ram_total_bytes: ramTotal,
    ram_used_bytes_avg: ramUsed,
    ram_used_bytes_max: ramUsed,
    cpu_utilization_percent_avg: null,
    cpu_utilization_percent_max: null,
    disk_total_bytes: diskTotal,
    disk_available_bytes_min: diskAvailable,
    slots_total_max: slotsTotal,
    slots_used_avg: slotsUsed,
    slots_used_max: slotsUsed,
    active_tasks_avg: activeTasks,
    active_tasks_max: activeTasks,
    queued_tasks_avg: queuedTasks,
    queued_tasks_max: queuedTasks,
    active_downloads_max: activeDownloads,
    ...(perGpuSlices && perGpuSlices.length > 0 ? { gpu_devices: perGpuSlices } : {}),
  }

  const endMs = Math.max(history.end_ms, ts)
  const startMs = endMs - ONE_HOUR_MS
  const nextPoints = history.points.filter((p) => p.timestamp_ms >= startMs - 60_000)

  const last = nextPoints.at(-1)
  if (last && last.resolution === '15s' && ts >= last.timestamp_ms && ts - last.timestamp_ms < LIVE_MERGE_INTERVAL_MS) {
    // Sub-10s event (typically a CapacityUpdate right after Heartbeat): lift peaks without spamming extra samples.
    const mergedGpuSlices = mergePerGpuPointSlices(last.gpu_devices, perGpuSlices)
    nextPoints[nextPoints.length - 1] = {
      ...last,
      vram_used_bytes_avg: vramUsed ?? last.vram_used_bytes_avg,
      vram_used_bytes_max: maxNullable(last.vram_used_bytes_max ?? null, vramUsed),
      gpu_utilization_percent_avg: gpuUtil ?? last.gpu_utilization_percent_avg,
      gpu_utilization_percent_max: maxNullable(last.gpu_utilization_percent_max ?? null, gpuUtil),
      gpu_temperature_celsius_avg: gpuTemp ?? last.gpu_temperature_celsius_avg,
      gpu_temperature_celsius_max: maxNullable(last.gpu_temperature_celsius_max ?? null, gpuTemp),
      ram_used_bytes_avg: ramUsed ?? last.ram_used_bytes_avg,
      ram_used_bytes_max: maxNullable(last.ram_used_bytes_max ?? null, ramUsed),
      slots_total_max: Math.max(last.slots_total_max, slotsTotal),
      slots_used_max: Math.max(last.slots_used_max, slotsUsed),
      active_tasks_max: Math.max(last.active_tasks_max, activeTasks),
      queued_tasks_max: Math.max(last.queued_tasks_max, queuedTasks),
      active_downloads_max: Math.max(last.active_downloads_max, activeDownloads),
      ...(mergedGpuSlices && mergedGpuSlices.length > 0 ? { gpu_devices: mergedGpuSlices } : {}),
    }
  } else if (!last || ts > last.timestamp_ms) {
    nextPoints.push(nextPoint)
  }

  const trimmed = nextPoints.length > MAX_LIVE_1H_POINTS ? nextPoints.slice(-MAX_LIVE_1H_POINTS) : nextPoints
  const gpuDevicesMeta =
    history.gpu_devices && history.gpu_devices.length > 0
      ? history.gpu_devices
      : hw && hw.gpu_devices.length > 0
        ? hw.gpu_devices.map((g) => ({
            device_id: g.device_id,
            name: g.name,
            backend: g.backend,
            vram_total_bytes: g.total_vram_bytes,
          }))
        : history.gpu_devices

  return {
    ...history,
    start_ms: startMs,
    end_ms: endMs,
    has_gpu: history.has_gpu || vramUsed != null || gpuUtil != null,
    gpu_count: Math.max(history.gpu_count, gpuDevicesMeta?.length ?? 0),
    ...(gpuDevicesMeta && gpuDevicesMeta.length > 0 ? { gpu_devices: gpuDevicesMeta } : {}),
    vram_total_bytes: vramTotal ?? history.vram_total_bytes,
    ram_total_bytes: ramTotal ?? history.ram_total_bytes,
    disk_total_bytes: diskTotal ?? history.disk_total_bytes,
    points: trimmed,
  }
}

export function formatTelemetryAxisTick(date: Date, window: WorkerTelemetryHistoryWindow, locale: Locale): string {
  if (window === '7d') {
    return new Intl.DateTimeFormat(locale, { month: 'short', day: 'numeric' }).format(date)
  }
  return new Intl.DateTimeFormat(locale, { hour: '2-digit', minute: '2-digit', hour12: false }).format(date)
}

export function formatTelemetryTooltipTime(date: Date, window: WorkerTelemetryHistoryWindow, locale: Locale): string {
  if (window === '1h') {
    return new Intl.DateTimeFormat(locale, {
      hour: '2-digit',
      minute: '2-digit',
      second: '2-digit',
      hour12: false,
    }).format(date)
  }
  if (window === '6h' || window === '24h') {
    return new Intl.DateTimeFormat(locale, {
      month: 'short',
      day: 'numeric',
      hour: '2-digit',
      minute: '2-digit',
      hour12: false,
    }).format(date)
  }
  return new Intl.DateTimeFormat(locale, {
    month: 'short',
    day: 'numeric',
    hour: '2-digit',
    minute: '2-digit',
    hour12: false,
  }).format(date)
}
