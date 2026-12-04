<script lang="ts">
import * as m from '#lib/paraglide/messages.js'
import type { Snippet } from 'svelte'

import { isDesktopSidecarOperationActive, type DesktopWorkerState } from '#lib/desktop-worker.js'
import { formatBytes, formatLogTime } from '#lib/format.js'
import type { WorkerDetailView } from '#lib/types/worker.js'
import { formatAcceleratorBackend, formatWorkerOsArch } from '#lib/workers.js'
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
    const primaryTel = tel?.gpu_devices.find((g) => g.device_id === primary.device_id) ?? tel?.gpu_devices[0]
    const detailParts = [
      hw.gpu_devices.length > 1 ? `${primary.name} ×${hw.gpu_devices.length}` : primary.name,
      formatAcceleratorBackend(primary.backend),
      primaryTel?.utilization_percent != null ? `${primaryTel.utilization_percent}%` : null,
      primaryTel?.temperature_celsius != null ? `${primaryTel.temperature_celsius}°C` : null,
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
          ? worker.available_capabilities.join(', ')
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
              <Badge variant="outline" class="font-technical text-[11px]">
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
          <Badge variant="secondary" class="font-technical text-xs tabular-nums">
            {slot.engine_id
              ? `${slot.capability} (${slot.engine_id}): ${slot.used_slots}/${slot.total_slots}`
              : `${slot.capability}: ${slot.used_slots}/${slot.total_slots}`}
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
