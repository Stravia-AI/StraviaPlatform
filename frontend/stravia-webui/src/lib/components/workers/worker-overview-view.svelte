<script lang="ts">
import * as m from '#lib/paraglide/messages.js'
import type { Snippet } from 'svelte'

import { isDesktopSidecarOperationActive, type DesktopWorkerState } from '#lib/desktop-worker.js'
import { formatBytes, formatLogTime } from '#lib/format.js'
import type { WorkerDetailView } from '#lib/types/worker.js'
import { formatAcceleratorBackend, formatWorkerCapability, formatWorkerOsArch } from '#lib/workers.js'
import { shortenGpuModelName } from '#lib/worker-telemetry-history.js'
import MetricStrip, { type MetricItem } from '#lib/components/metric-strip.svelte'
import TechnicalValue from '#lib/components/technical-value.svelte'
import WorkerDesktopHostAlerts from './worker-desktop-host-alerts.svelte'
import WorkerTelemetryHistorySection from './worker-telemetry-history-section.svelte'
import { Badge } from '#lib/components/ui/badge/index.js'

interface Props {
  worker: WorkerDetailView
  /** Extension mount point below hardware/telemetry for runtime components management (`#worker-components`). */
  componentsSection?: Snippet<[WorkerDetailView]>
  /** Desktop Sidecar host state (provided only when Tauri + managed_sidecar) for urgent status alerts. */
  desktopState?: DesktopWorkerState | null
  /** True while a desktop host lifecycle action is in flight in the parent route. */
  desktopActionBusy?: boolean
  restarting?: boolean
  openingLogs?: boolean
  onDesktopUpdateCore?: () => void
  onDesktopRestart?: () => void
  onDesktopOpenLogs?: () => void
}

let {
  worker,
  componentsSection,
  desktopState = null,
  desktopActionBusy = false,
  restarting = false,
  openingLogs = false,
  onDesktopUpdateCore,
  onDesktopRestart,
  onDesktopOpenLogs,
}: Props = $props()

const operationActive = $derived(isDesktopSidecarOperationActive(desktopState?.operation_progress))

// ── Hardware & Live Telemetry Strip ──

const hardwareMetrics = $derived.by((): MetricItem[] => {
  const hw = worker.hardware_snapshot
  const tel = worker.telemetry
  const items: MetricItem[] = []

  if (hw && hw.gpu_devices.length > 0) {
    const primary = hw.gpu_devices[0]
    const totalVram = hw.gpu_devices.reduce((sum, g) => sum + g.total_vram_bytes, 0)
    const usedVram =
      tel && tel.gpu_devices.length > 0
        ? tel.gpu_devices.reduce((sum, g) => sum + g.used_vram_bytes, 0)
        : hw.gpu_devices.reduce((sum, g) => sum + Math.max(0, g.total_vram_bytes - g.free_vram_bytes), 0)
    const maxUtil = tel?.gpu_devices.reduce<number | null>(
      (acc, g) =>
        g.utilization_percent != null
          ? acc == null
            ? g.utilization_percent
            : Math.max(acc, g.utilization_percent)
          : acc,
      null,
    )
    const maxTemp = tel?.gpu_devices.reduce<number | null>(
      (acc, g) =>
        g.temperature_celsius != null
          ? acc == null
            ? g.temperature_celsius
            : Math.max(acc, g.temperature_celsius)
          : acc,
      null,
    )
    const detailParts = [
      hw.gpu_devices.length > 1 ? `${primary.name} ×${hw.gpu_devices.length}` : primary.name,
      formatAcceleratorBackend(primary.backend),
      maxUtil != null ? `${maxUtil}%` : null,
      maxTemp != null ? `${maxTemp}°C` : null,
    ].filter(Boolean)
    items.push({
      label: m.workers_metric_vram(),
      value: `${formatBytes(usedVram)} / ${formatBytes(totalVram)}`,
      detail: detailParts.join(' · '),
    })
  } else if (hw) {
    const availMem = tel?.available_memory_bytes ?? hw.available_memory_bytes
    const usedMem = Math.max(0, hw.total_memory_bytes - availMem)
    items.push({
      label: m.workers_metric_memory(),
      value: `${formatBytes(usedMem)} / ${formatBytes(hw.total_memory_bytes)}`,
      detail: m.workers_cpu_summary({ model: hw.cpu_model, cores: hw.cpu_cores }),
    })
  } else {
    items.push({ label: m.workers_metric_compute(), value: '—', detail: m.workers_metric_awaiting_handshake() })
  }

  const totalSlots = worker.capability_slots.reduce((sum, s) => sum + s.total_slots, 0)
  const usedSlots = worker.capability_slots.reduce((sum, s) => sum + s.used_slots, 0)
  const loadedModelsCount = new Set(worker.capability_slots.flatMap((s) => s.loaded_models)).size
  items.push({
    label: m.workers_metric_slots(),
    value: totalSlots > 0 ? `${usedSlots} / ${totalSlots}` : '—',
    detail:
      loadedModelsCount > 0
        ? m.workers_metric_loaded_models({ count: loadedModelsCount })
        : worker.available_capabilities.length > 0
          ? worker.available_capabilities.map((cap) => formatWorkerCapability(cap)).join('、')
          : undefined,
  })

  if (hw?.storage) {
    const availDisk = tel?.runtime_root_available_bytes ?? hw.storage.runtime_root_available_bytes
    items.push({
      label: m.workers_metric_disk_free(),
      value: formatBytes(availDisk),
      detail: m.workers_metric_disk_total({ total: formatBytes(hw.storage.runtime_root_total_bytes) }),
    })
  } else {
    items.push({ label: m.workers_metric_disk_free(), value: '—' })
  }

  const activeTasks = Math.max(worker.active_task_ids.length, tel?.active_tasks ?? 0)
  const queuedTasks = tel?.queued_tasks ?? 0
  const activeDownloads = Math.max(worker.active_downloads.length, tel?.active_downloads ?? 0)
  const workDetails = [
    queuedTasks > 0 ? m.workers_metric_queued({ count: queuedTasks }) : null,
    activeDownloads > 0 ? m.workers_active_downloads_compact({ count: activeDownloads }) : null,
  ].filter(Boolean)
  items.push({
    label: m.workers_metric_active_tasks(),
    value: String(activeTasks),
    detail: workDetails.length > 0 ? workDetails.join(' · ') : m.workers_metric_idle(),
  })

  return items
})

const protocolVersionText = $derived.by(() => {
  const proto = worker.runtime_snapshot?.protocol_version
  if (!proto) return null
  if (typeof proto === 'string') return proto
  return `v${proto.major}.${proto.minor}`
})

const osArchText = $derived(formatWorkerOsArch(worker.hardware_snapshot?.os, worker.hardware_snapshot?.arch))

const multiGpuCards = $derived.by(() => {
  const hw = worker.hardware_snapshot
  if (!hw || hw.gpu_devices.length <= 1) return []
  const telDevices = worker.telemetry?.gpu_devices ?? []
  return hw.gpu_devices.map((dev, index) => {
    const live = telDevices.find((g) => g.device_id === dev.device_id)
    const usedBytes = live ? live.used_vram_bytes : Math.max(0, dev.total_vram_bytes - dev.free_vram_bytes)
    const pct = dev.total_vram_bytes > 0 ? Math.min(100, Math.round((usedBytes / dev.total_vram_bytes) * 100)) : 0
    const liveStats = [
      live?.utilization_percent != null ? m.workers_overview_gpu_util({ pct: live.utilization_percent }) : null,
      live?.temperature_celsius != null ? m.workers_overview_gpu_temp({ temp: live.temperature_celsius }) : null,
    ]
      .filter(Boolean)
      .join(' · ')
    return {
      deviceId: dev.device_id,
      index: index + 1,
      fullName: dev.name,
      shortName: shortenGpuModelName(dev.name),
      backend: formatAcceleratorBackend(dev.backend),
      usedBytes,
      totalBytes: dev.total_vram_bytes,
      vramPercent: pct,
      liveStats,
    }
  })
})
</script>

<div class="flex min-w-0 flex-col gap-8">
  {#if desktopState && worker.deployment_mode === 'managed_sidecar'}
    <WorkerDesktopHostAlerts
      {desktopState}
      layout="banner"
      controlsDisabled={desktopActionBusy || operationActive}
      updateDisabled={operationActive}
      {restarting}
      {openingLogs}
      onUpdateCore={onDesktopUpdateCore}
      onRestart={onDesktopRestart}
      onOpenLogs={onDesktopOpenLogs} />
  {/if}

  <!-- Live Hardware & SSE Telemetry Readings -->
  <section class="route-section" aria-labelledby="worker-hardware-heading">
    <h2 id="worker-hardware-heading" class="route-section-title">{m.workers_overview_hardware_title()}</h2>

    <MetricStrip metrics={hardwareMetrics} label={m.workers_overview_hardware_title()} />

    {#if multiGpuCards.length > 1}
      <div class="mt-4" data-slot="worker-multi-gpu-strip" aria-label={m.workers_overview_gpus_label()}>
        <p class="mb-2 text-xs font-medium text-muted-foreground">{m.workers_overview_gpus_label()}</p>
        <div class="grid grid-cols-1 gap-2.5 sm:grid-cols-2 lg:grid-cols-3">
          {#each multiGpuCards as gpu (gpu.deviceId)}
            <div
              class="flex flex-col gap-1.5 rounded-lg border border-border/80 bg-card/60 px-3 py-2.5 text-xs"
              title={`${gpu.fullName} (${gpu.deviceId})`}>
              <div class="flex items-center justify-between gap-2">
                <div class="flex min-w-0 items-center gap-1.5">
                  <span class="shrink-0 font-medium text-foreground">
                    {m.workers_overview_gpu_index({ index: gpu.index })}
                  </span>
                  <span class="truncate text-muted-foreground">{gpu.shortName}</span>
                </div>
                <span class="shrink-0 font-technical text-[11px] text-muted-foreground tabular-nums">
                  {gpu.backend}
                </span>
              </div>
              <div class="h-1.5 w-full overflow-hidden rounded-full bg-muted">
                <div
                  class="h-full rounded-full bg-chart-1 transition-[width] duration-200"
                  style:width={`${gpu.vramPercent}%`}>
                </div>
              </div>
              <div
                class="flex flex-wrap items-center justify-between gap-x-3 gap-y-0.5 font-technical text-[11px] tabular-nums">
                <span class="text-foreground">
                  {m.workers_overview_gpu_vram({
                    used: formatBytes(gpu.usedBytes),
                    total: formatBytes(gpu.totalBytes),
                  })}
                </span>
                {#if gpu.liveStats}
                  <span class="text-muted-foreground">{gpu.liveStats}</span>
                {/if}
              </div>
            </div>
          {/each}
        </div>
      </div>
    {/if}

    <dl class="mt-4 grid grid-cols-1 gap-x-8 gap-y-3 border-b pb-5 text-xs sm:grid-cols-2 lg:grid-cols-4">
      <div class="min-w-0">
        <dt class="text-muted-foreground">{m.workers_meta_worker_id()}</dt>
        <dd class="mt-0.5"><TechnicalValue value={worker.id} copyable /></dd>
      </div>
      {#if worker.runtime_id}
        <div class="min-w-0">
          <dt class="text-muted-foreground">{m.workers_meta_runtime_id()}</dt>
          <dd class="mt-0.5"><TechnicalValue value={worker.runtime_id} copyable /></dd>
        </div>
      {/if}
      {#if worker.hardware_snapshot?.hostname}
        <div class="min-w-0">
          <dt class="text-muted-foreground">{m.workers_meta_hostname()}</dt>
          <dd class="mt-0.5 font-technical text-foreground">{worker.hardware_snapshot.hostname}</dd>
        </div>
      {/if}
      {#if osArchText}
        <div class="min-w-0">
          <dt class="text-muted-foreground">{m.workers_meta_platform()}</dt>
          <dd class="mt-0.5 font-technical text-foreground">{osArchText}</dd>
        </div>
      {/if}
      {#if worker.worker_software_version}
        <div class="min-w-0">
          <dt class="text-muted-foreground">{m.workers_meta_software_version()}</dt>
          <dd class="mt-0.5 font-technical text-foreground">
            {protocolVersionText
              ? `v${worker.worker_software_version} (${protocolVersionText})`
              : `v${worker.worker_software_version}`}
          </dd>
        </div>
      {/if}
      {#if worker.connected_at}
        <div class="min-w-0">
          <dt class="text-muted-foreground">{m.workers_meta_connected_at()}</dt>
          <dd class="mt-0.5 font-technical text-foreground">{formatLogTime(worker.connected_at)}</dd>
        </div>
      {/if}
      {#if worker.last_seen_at}
        <div class="min-w-0">
          <dt class="text-muted-foreground">{m.workers_meta_last_seen()}</dt>
          <dd class="mt-0.5 font-technical text-foreground">{formatLogTime(worker.last_seen_at)}</dd>
        </div>
      {/if}
      {#if worker.runtime_snapshot && worker.runtime_snapshot.installed_components.length > 0}
        <div class="min-w-0 sm:col-span-2">
          <dt class="text-muted-foreground">{m.workers_meta_components()}</dt>
          <dd class="mt-1 flex flex-wrap gap-1.5">
            {#each worker.runtime_snapshot.installed_components as component (`${component.component_id}:${component.version}`)}
              <Badge size="compact" variant="outline" class="font-technical">
                {component.variant
                  ? `${component.component_id} ${component.version} · ${component.variant}`
                  : `${component.component_id} ${component.version}`}
              </Badge>
            {/each}
          </dd>
        </div>
      {/if}
    </dl>

    {#if worker.capability_slots.length > 0}
      <div class="mt-4 flex flex-wrap items-center gap-2">
        <span class="text-xs font-medium text-muted-foreground">{m.workers_capability_slots_label()}</span>
        {#each worker.capability_slots as slot (`${slot.capability}:${slot.engine_id ?? ''}`)}
          <Badge variant="secondary" class="text-xs tabular-nums">
            {slot.engine_id ? `${slot.engine_id} · ` : ''}{formatWorkerCapability(slot.capability)}: {slot.used_slots}/{slot.total_slots}
          </Badge>
        {/each}
      </div>
    {/if}
  </section>

  <!-- Historical Hardware Load & Concurrency Charts -->
  <WorkerTelemetryHistorySection {worker} />

  <!-- Runtime Components & Preflight Doctor section (#worker-components) -->
  {#if componentsSection}
    {@render componentsSection(worker)}
  {/if}
</div>
