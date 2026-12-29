<script lang="ts">
import { resourceWrites } from '#lib/resource-writes.js'
import { verifySnapshot } from '#lib/snapshot-policy.js'
import * as m from '#lib/paraglide/messages.js'
import { goto } from '$app/navigation'
import { resolve } from '$app/paths'
import { page } from '$app/state'
import { createQuery, useQueryClient } from '@tanstack/svelte-query'
import ArrowLeftIcon from '@lucide/svelte/icons/arrow-left'
import CpuIcon from '@lucide/svelte/icons/cpu'
import DownloadIcon from '@lucide/svelte/icons/download'
import KeyRoundIcon from '@lucide/svelte/icons/key-round'
import MoreHorizontalIcon from '@lucide/svelte/icons/more-horizontal'
import PauseIcon from '@lucide/svelte/icons/pause'
import PlayIcon from '@lucide/svelte/icons/play'
import PowerIcon from '@lucide/svelte/icons/power'
import RotateCwIcon from '@lucide/svelte/icons/rotate-cw'
import type { WorkerDetailTabSlotProps } from '#lib/extensions/registry.js'
import type { Component } from 'svelte'
import { onDestroy, tick, untrack } from 'svelte'
import { toast } from 'svelte-sonner'

import {
  admin,
  capabilitiesQueryOptions,
  isResourceConflictError,
  isWorkerQuotaExceededError,
  workerDetailQueryOptions,
  workerSwitchPending,
  verifyWorkerFailure,
} from '#lib/admin-client.js'
import { localizeBackendErrorMessage } from '#lib/backend-error.js'
import {
  DESKTOP_WORKER_STATE_QUERY_KEY,
  desktopWorkerStateQueryOptions,
  disableDesktopWorker,
  enableDesktopWorker,
  hasBrowserCapabilitySignal,
  isDesktopSidecarOperationActive,
  isDesktopWorkerAvailable,
  openDesktopWorkerLogs,
  restartDesktopWorker,
  subscribeDesktopWorkerState,
  type DesktopWorkerProcessState,
  type DesktopWorkerState,
} from '#lib/desktop-worker.js'
import {
  localizeDesktopWorkerError,
  resolveWorkerStatusWithHost,
  type QuotaOnlineWorkerRef,
} from '#lib/desktop-worker-presentation.js'
import { ensureBuildExtensionsRegistered, type WorkerDetailTabContribution } from '#lib/extensions/index.js'
import { formatBytes } from '#lib/format.js'
import type {
  OnlineWorkerRef,
  ResourceBlocker,
  WorkerDeploymentMode,
  WorkerDetailView,
  WorkerTelemetryHistoryView,
} from '#lib/types/worker.js'
import {
  patchComponentJobsFromSse,
  patchDownloadJobsFromSse,
  type LiveComponentJobState,
  type LiveDownloadJob,
} from '#lib/worker-models-workspace.js'
import { applyWorkerTelemetrySseToHistory } from '#lib/worker-telemetry-history.js'
import { subscribeWorkerEvents } from '#lib/workers-sse.js'
import {
  applyWorkerSseToDetail,
  formatWorkerOsArch,
  resolveWorkerStatus,
  workerDeploymentModeLabel,
  workerDisplayName,
} from '#lib/workers.js'
import DesktopWorkerRuntimeSettings from '#lib/components/settings/desktop-worker-runtime-settings.svelte'
import ExtensionSlot from '#lib/components/extension-slot.svelte'
import PageHeader from '@dawnroof/ui/components/page-header'
import RequestFailure from '#lib/components/request-failure.svelte'
import RoutePage from '@dawnroof/ui/components/route-page'
import RouteTabs from '#lib/components/route-tabs.svelte'
import ResourceConflictDialog from '#lib/components/ResourceConflictDialog.svelte'
import StatusIndicator from '@dawnroof/ui/components/status-indicator'
import TechnicalValue from '#lib/components/technical-value.svelte'
import WorkerComponentsSection from '#lib/components/workers/worker-components-section.svelte'
import WorkerDesktopHostSection from '#lib/components/workers/worker-desktop-host-section.svelte'
import WorkerModelsView from '#lib/components/workers/worker-models-view.svelte'
import WorkerOverviewView from '#lib/components/workers/worker-overview-view.svelte'
import WorkerQuotaSwitchDialog from '#lib/components/workers/worker-quota-switch-dialog.svelte'
import WorkerSwitchVerification from '#lib/components/workers/worker-switch-verification.svelte'
import WorkerRoutesView from '#lib/components/workers/worker-routes-view.svelte'
import WorkerSettingsView from '#lib/components/workers/worker-settings-view.svelte'
import WorkerTasksView from '#lib/components/workers/worker-tasks-view.svelte'
import * as AlertDialog from '#lib/components/ui/alert-dialog/index.js'
import { Badge } from '#lib/components/ui/badge/index.js'
import { Button } from '#lib/components/ui/button/index.js'
import * as DropdownMenu from '#lib/components/ui/dropdown-menu/index.js'
import { Skeleton } from '#lib/components/ui/skeleton/index.js'
import { Spinner } from '#lib/components/ui/spinner/index.js'

const BUILTIN_VIEWS = ['overview', 'models', 'routes', 'tasks', 'settings'] as const

const workerId = $derived(page.params.id ?? '')
const queryClient = useQueryClient()
const extensions = ensureBuildExtensionsRegistered()
const desktopAvailable = isDesktopWorkerAvailable()

const capabilitiesQuery = createQuery(() => capabilitiesQueryOptions())
const capabilities = $derived(capabilitiesQuery.data?.capabilities ?? [])
const isCeEdition = $derived((capabilitiesQuery.data?.edition ?? 'ce') === 'ce')

const workerQuery = createQuery(() => ({ ...workerDetailQueryOptions(workerId), enabled: Boolean(workerId) }))

const routesQuery = createQuery(() => ({ queryKey: ['models'], queryFn: admin.models.list }))
const desktopWorkerQuery = createQuery(() => desktopWorkerStateQueryOptions())
const workersListQuery = createQuery(() => ({ queryKey: ['workers'], queryFn: admin.workers.list }))

const worker = $derived(workerQuery.data)
const desktopState = $derived<DesktopWorkerState | null>(desktopAvailable ? (desktopWorkerQuery.data ?? null) : null)
const isDesktopManagedSidecar = $derived(
  Boolean(desktopAvailable && worker && worker.deployment_mode === 'managed_sidecar'),
)
const status = $derived(
  worker
    ? isDesktopManagedSidecar
      ? resolveWorkerStatusWithHost(worker, desktopState)
      : resolveWorkerStatus(worker)
    : null,
)

const routeReferenceCount = $derived.by(() => {
  const routes = routesQuery.data
  if (!worker) return 0
  if (!routes) return worker.route_count
  return routes.filter((route) =>
    route.targets.some((target) => target.backend_kind === 'worker' && target.worker_id === worker.id),
  ).length
})

const extensionTabs = $derived<WorkerDetailTabContribution[]>(
  worker ? extensions.activeWorkerDetailTabs(capabilities, worker.available_capabilities) : [],
)

const rawView = $derived(page.url.searchParams.get('view')?.trim() || 'overview')
const activeExtensionTab = $derived(extensionTabs.find((tab) => tab.view === rawView) ?? null)
const activeView = $derived<string>(
  (BUILTIN_VIEWS as readonly string[]).includes(rawView)
    ? rawView
    : activeExtensionTab
      ? activeExtensionTab.view
      : 'overview',
)

// Shares query cache with `WorkerComponentsSection` (deduplicated by TanStack Query) so EE browser signals
// from `GET /api/v1/workers/{worker_id}/components` also propagate to host offline-import & macOS guidance gating.
const componentsQuery = createQuery(() => ({
  queryKey: ['worker-components', workerId],
  queryFn: ({ queryKey: [, id], signal }) => admin.workers.components.list(id, signal),
  enabled: Boolean(workerId) && (activeView === 'overview' || activeView === 'settings'),
}))

const hasBrowserCapability = $derived(
  hasBrowserCapabilitySignal({
    capabilities,
    components: componentsQuery.data?.components ?? worker?.runtime_snapshot?.installed_components,
    extensionTabCount: extensionTabs.length,
  }),
)

// Dynamic component loader for any `worker-detail:tabs` extension tab.
let loadedExtensionTab = $state<{ id: string; component: Component<WorkerDetailTabSlotProps> } | null>(null)
let extensionTabError = $state<unknown>(null)

$effect(() => {
  const tab = activeExtensionTab
  if (!tab) {
    loadedExtensionTab = null
    extensionTabError = null
    return
  }
  if (untrack(() => loadedExtensionTab?.id === tab.id)) {
    extensionTabError = null
    return
  }
  let cancelled = false
  loadedExtensionTab = null
  extensionTabError = null
  void tab
    .component()
    .then((mod) => {
      if (cancelled) return
      loadedExtensionTab = { id: tab.id, component: mod.default }
    })
    .catch((err: unknown) => {
      if (cancelled) return
      extensionTabError = err
    })
  return () => {
    cancelled = true
  }
})

// Single SSE subscription scoped to this worker.
let tasksRefreshSignal = $state(0)
let liveComponentJobs = $state<Record<string, LiveComponentJobState>>({})
let modelActions = $state.raw<{ downloadFinished(jobId: string): void }>()
let componentActions = $state.raw<{ componentFinished(componentId: string): void }>()
let sseEverConnected = $state(false)
let sseConnected = $state(false)

function dismissLiveComponentJob(componentId: string): void {
  if (!(componentId in liveComponentJobs)) return
  const next = { ...liveComponentJobs }
  delete next[componentId]
  liveComponentJobs = next
}

$effect(() => {
  const id = workerId
  liveComponentJobs = {}
  sseEverConnected = false
  sseConnected = false
  if (!id) return
  let active = true
  const subscription = subscribeWorkerEvents({
    workerId: id,
    onEvent: (event) => {
      if (!active || id !== workerId) return
      let needsRefetch = false
      queryClient.setQueryData<WorkerDetailView>(['worker', id], (current) => {
        if (!current) return current
        const merged = applyWorkerSseToDetail(current, event)
        needsRefetch = merged.needsRefetch
        return merged.detail
      })
      if (event.type === 'worker_telemetry') {
        const latestDetail = queryClient.getQueryData<WorkerDetailView>(['worker', id])
        queryClient.setQueryData<WorkerTelemetryHistoryView>(['worker-telemetry-history', id, '1h'], (current) => {
          if (!current) return current
          return applyWorkerTelemetrySseToHistory(current, latestDetail, event)
        })
      }
      if (event.type === 'worker_state' && event.payload.connection_state === 'online') {
        void queryClient.invalidateQueries({ queryKey: ['worker-telemetry-history', id] })
      }
      if (event.type === 'component_job') {
        const patched = patchComponentJobsFromSse(liveComponentJobs, event.payload)
        liveComponentJobs = patched.jobs
        if (patched.finishedOutcome) {
          componentActions?.componentFinished(event.payload.component_id)
          // 另一组件的终态仍需刷新列表，但不能用这次读取核实尚未完成的写入。
          if (resourceWrites(queryClient, 'worker-components').writing.has(id)) {
            void queryClient.invalidateQueries({ queryKey: ['worker-components', id] })
          } else void verifySnapshot(queryClient, 'worker-components', id)
          void queryClient.invalidateQueries({ queryKey: ['worker', id] })
        }
      }
      if (event.type === 'model_download') {
        // Patch at the event boundary: a reactive latest-event prop coalesces bursts and replays on tab remount.
        const queryKey = ['worker-downloads', id]
        const jobs = queryClient.getQueryData<LiveDownloadJob[]>(queryKey)
        const patched = patchDownloadJobsFromSse(jobs ?? [], event.payload)
        if (jobs) queryClient.setQueryData(queryKey, patched.jobs)
        if (patched.needsRefetch && event.payload.finished && event.payload.worker_id === id) {
          modelActions?.downloadFinished(event.payload.job_id)
          void verifySnapshot(queryClient, 'worker-downloads', id)
        } else if (patched.needsRefetch) void queryClient.invalidateQueries({ queryKey })
        if (patched.completedModel) {
          if (activeView === 'models')
            toast.success(m.workers_downloads_completed_toast({ model: patched.completedModel }))
          void queryClient.invalidateQueries({ queryKey: ['worker-models', id] })
        }
      }
      if (event.type === 'worker_models_changed') {
        void queryClient.invalidateQueries({ queryKey: ['worker-models', id] })
        // 同一模型 ID 的权重可能已漂移，原有路由与目标可用性也须重新读取。
        void queryClient.invalidateQueries({ queryKey: ['models'] })
        void queryClient.invalidateQueries({ queryKey: ['worker-route-target-statuses', id] })
      }
      if (event.type === 'worker_tasks_changed' || event.type === 'model_download' || event.type === 'component_job') {
        tasksRefreshSignal += 1
      }
      if (needsRefetch) {
        void queryClient.invalidateQueries({ queryKey: ['worker', id] })
        void queryClient.invalidateQueries({ queryKey: ['workers'] })
      }
    },
    onConnectionChange: (connected) => {
      if (!active || id !== workerId) return
      sseConnected = connected
      if (connected) sseEverConnected = true
    },
  })
  return () => {
    active = false
    subscription.close()
  }
})

// Live Tauri event subscription for Desktop Sidecar host process transitions.
$effect(() => {
  if (!desktopAvailable) return
  const id = workerId
  const cached = queryClient.getQueryData<DesktopWorkerState>(DESKTOP_WORKER_STATE_QUERY_KEY)
  let lastProcessState: DesktopWorkerProcessState | null = cached?.process_state ?? null

  const unsubscribe = subscribeDesktopWorkerState((nextState) => {
    queryClient.setQueryData(DESKTOP_WORKER_STATE_QUERY_KEY, nextState)
    const transitionedToSteadyState =
      nextState.process_state !== lastProcessState &&
      (nextState.process_state === 'running' || nextState.process_state === 'stopped')
    lastProcessState = nextState.process_state
    if (transitionedToSteadyState) {
      if (id) void queryClient.invalidateQueries({ queryKey: ['worker', id] })
      void queryClient.invalidateQueries({ queryKey: ['workers'] })
    }
  })

  return () => unsubscribe()
})

// 跨页入口附带分区锚点（如 `?view=settings#worker-runtime`）：目标分区渲染后滚动到位。
let scrolledAnchorKey = ''
$effect(() => {
  const hash = page.url.hash.slice(1)
  const currentWorker = worker
  const currentView = activeView
  const desktopHostMounted = isDesktopManagedSidecar
  if (!hash) {
    scrolledAnchorKey = ''
    return
  }
  if (!currentWorker) return
  const key = `${currentWorker.id}:${currentView}:${hash}`
  if (scrolledAnchorKey === key) return
  void desktopHostMounted
  void tick().then(() => {
    const section = document.getElementById(hash)
    const container = section?.closest<HTMLElement>('.shell-scrollbar')
    if (!section || !container) return
    scrolledAnchorKey = key
    container.scrollTop += section.getBoundingClientRect().top - container.getBoundingClientRect().top - 16
  })
})

const hardwareSummaryText = $derived.by(() => {
  if (!worker) return null
  const parts: string[] = []
  const osArch = formatWorkerOsArch(worker.hardware_snapshot?.os, worker.hardware_snapshot?.arch)
  if (osArch) parts.push(osArch)
  const primaryGpu = worker.hardware_snapshot?.gpu_devices[0]
  if (primaryGpu) {
    parts.push(
      worker.hardware_snapshot!.gpu_devices.length > 1
        ? `${primaryGpu.name} ×${worker.hardware_snapshot!.gpu_devices.length}`
        : primaryGpu.name,
    )
  } else if (worker.hardware_snapshot) {
    parts.push(`${worker.hardware_snapshot.cpu_cores}c · ${formatBytes(worker.hardware_snapshot.total_memory_bytes)}`)
  }
  if (worker.worker_software_version) parts.push(`v${worker.worker_software_version}`)
  return parts.length > 0 ? parts.join(' · ') : null
})

const activeWorkCount = $derived.by(() => {
  if (!worker) return 0
  return Math.max(worker.active_task_ids.length, worker.telemetry?.active_tasks ?? 0) + worker.active_downloads.length
})

const detailTabs = $derived.by(() => {
  const tabs: Array<{ id: string; label: () => string; badge?: string | number | null }> = [
    { id: 'overview', label: m.workers_tab_overview },
    { id: 'models', label: m.workers_tab_models, badge: worker?.installed_model_count || undefined },
    { id: 'routes', label: m.workers_tab_routes, badge: routeReferenceCount || undefined },
    { id: 'tasks', label: m.workers_tab_tasks, badge: activeWorkCount || undefined },
  ]
  if (worker) {
    for (const tab of extensionTabs) {
      // 与视图分派一致：内置项优先，重名扩展只展示第一个。
      if (tab.view === 'settings' || tabs.some((item) => item.id === tab.view)) continue
      tabs.push({ id: tab.view, label: tab.label, badge: tab.badge?.(worker) })
    }
  }
  tabs.push({ id: 'settings', label: m.workers_tab_settings })
  return tabs
})

// ── Header Lifecycle Actions ──

let acting = $state(false)
let desktopHeaderAction = $state<'enable' | 'disable' | 'restart' | null>(null)
let openingDesktopLogs = $state(false)
let issueTokenSignal = $state(0)
let rotateSignal = $state(0)
let updateCoreSignal = $state(0)

let revokeConfirmOpen = $state(false)
let revoking = $state(false)

let deleteConfirmOpen = $state(false)
let deleting = $state(false)

let conflictOpen = $state(false)
let conflictBlockers = $state<ResourceBlocker[]>([])
let conflictRetrying = $state(false)

let quotaSwitchOpen = $state(false)
let quotaTargetWorker = $state<OnlineWorkerRef | null>(null)
let quotaCurrentOnlineWorker = $state<QuotaOnlineWorkerRef | null>(null)
let quotaTargetKind = $state<'remote' | 'local_sidecar'>('remote')
let quotaMaxOnlineWorkers = $state(1)

const isRemote = $derived(worker?.deployment_mode === 'remote')
const isOnline = $derived(worker?.connection_state === 'online')
const isRevoked = $derived(worker?.admin_state === 'revoked')
const desktopOperationActive = $derived(isDesktopSidecarOperationActive(desktopState?.operation_progress))
const switchPending = $derived(workerSwitchPending(queryClient, workerId))

const primaryActionKind = $derived.by((): 'enroll' | 'drain' | 'activate' | null => {
  if (!worker || worker.admin_state === 'revoked' || isDesktopManagedSidecar) return null
  if (worker.admin_state === 'draining' || worker.admin_state === 'disabled') return 'activate'
  if (
    worker.admin_state === 'pending' ||
    (worker.deployment_mode === 'remote' && worker.connection_state === 'offline')
  ) {
    return 'enroll'
  }
  if (worker.admin_state === 'active' && worker.connection_state === 'online') return 'drain'
  return null
})

const desktopPrimaryAction = $derived.by((): 'update_core' | 'enable' | 'restart' | 'disable' | null => {
  if (!isDesktopManagedSidecar || !worker || isRevoked) return null
  if (desktopState?.process_state === 'upgrade_required') return 'update_core'
  if (desktopState?.process_state === 'crashed_backoff_stopped') return 'restart'
  if (!desktopState?.enabled || desktopState.process_state === 'stopped') return 'enable'
  return 'disable'
})

function resolveOnlineWorkerMode(id: string): WorkerDeploymentMode | undefined {
  const matched = workersListQuery.data?.find((item) => item.id === id)
  if (matched) return matched.deployment_mode
  if (desktopAvailable && desktopState?.worker_id === id) return 'managed_sidecar'
  return undefined
}

async function triggerIssueToken(): Promise<void> {
  if (!isRemote || isRevoked) return
  if (activeView !== 'settings') {
    await goto(resolve(`admin/workers/${encodeURIComponent(workerId)}?view=settings`), { replaceState: false })
    await tick()
    if (activeView !== 'settings') return
  }
  issueTokenSignal += 1
}

async function triggerRotateCredentials(): Promise<void> {
  if (!isRemote || !isOnline || isRevoked || switchPending) return
  if (activeView !== 'settings') {
    await goto(resolve(`admin/workers/${encodeURIComponent(workerId)}?view=settings`), { replaceState: false })
    await tick()
    if (activeView !== 'settings') return
  }
  rotateSignal += 1
}

async function triggerDesktopCoreUpdate(): Promise<void> {
  if (!isDesktopManagedSidecar) return
  if (activeView !== 'settings') {
    await goto(resolve(`admin/workers/${encodeURIComponent(workerId)}?view=settings`), { replaceState: false })
    await tick()
    if (activeView !== 'settings') return
  }
  updateCoreSignal += 1
}

async function handleDesktopEnable(): Promise<void> {
  if (!isDesktopManagedSidecar || !worker || desktopHeaderAction || desktopOperationActive || switchPending) return
  const onlineRemote = (workersListQuery.data ?? []).find(
    (item) =>
      item.deployment_mode === 'remote' &&
      item.connection_state === 'online' &&
      item.admin_state !== 'disabled' &&
      item.admin_state !== 'revoked',
  )
  if (isCeEdition && onlineRemote) {
    quotaTargetKind = 'local_sidecar'
    quotaTargetWorker = { id: worker.id, name: workerDisplayName(worker) }
    quotaCurrentOnlineWorker = {
      id: onlineRemote.id,
      name: workerDisplayName(onlineRemote),
      deployment_mode: onlineRemote.deployment_mode,
    }
    quotaMaxOnlineWorkers = 1
    quotaSwitchOpen = true
    return
  }

  desktopHeaderAction = 'enable'
  try {
    const nextState = await enableDesktopWorker()
    queryClient.setQueryData(DESKTOP_WORKER_STATE_QUERY_KEY, nextState)
    await Promise.all([
      queryClient.invalidateQueries({ queryKey: ['worker', worker.id] }),
      queryClient.invalidateQueries({ queryKey: ['workers'] }),
    ])
    toast.success(m.workers_desktop_enabled_toast())
  } catch (error) {
    toast.error(localizeDesktopWorkerError(error))
  } finally {
    desktopHeaderAction = null
  }
}

async function handleDesktopDisable(): Promise<void> {
  if (!isDesktopManagedSidecar || !worker || desktopHeaderAction || desktopOperationActive || switchPending) return
  desktopHeaderAction = 'disable'
  try {
    const nextState = await disableDesktopWorker()
    queryClient.setQueryData(DESKTOP_WORKER_STATE_QUERY_KEY, nextState)
    await Promise.all([
      queryClient.invalidateQueries({ queryKey: ['worker', worker.id] }),
      queryClient.invalidateQueries({ queryKey: ['workers'] }),
    ])
    toast.success(m.workers_desktop_disabled_toast())
  } catch (error) {
    toast.error(localizeDesktopWorkerError(error))
  } finally {
    desktopHeaderAction = null
  }
}

async function handleDesktopRestart(): Promise<void> {
  if (!isDesktopManagedSidecar || !worker || desktopHeaderAction || desktopOperationActive) return
  desktopHeaderAction = 'restart'
  try {
    const nextState = await restartDesktopWorker()
    queryClient.setQueryData(DESKTOP_WORKER_STATE_QUERY_KEY, nextState)
    await Promise.all([
      queryClient.invalidateQueries({ queryKey: ['worker', worker.id] }),
      queryClient.invalidateQueries({ queryKey: ['workers'] }),
    ])
    toast.success(m.workers_desktop_restarted_toast())
  } catch (error) {
    toast.error(localizeDesktopWorkerError(error))
  } finally {
    desktopHeaderAction = null
  }
}

async function handleOpenDesktopLogs(): Promise<void> {
  if (!isDesktopManagedSidecar || openingDesktopLogs) return
  openingDesktopLogs = true
  try {
    await openDesktopWorkerLogs()
  } catch (error) {
    toast.error(localizeDesktopWorkerError(error))
  } finally {
    openingDesktopLogs = false
  }
}

// SvelteKit 复用详情页，迟到的结果只允许更新原目标缓存，不能操作新页面的弹窗。
let actionScope = $derived({ id: workerId })
let mounted = true
onDestroy(() => {
  mounted = false
})
function isCurrent(scope: { id: string }, targetId: string) {
  return mounted && scope === actionScope && workerId === targetId
}
$effect(() => {
  if (!actionScope.id) return
  acting = false
  revoking = false
  deleting = false
  conflictRetrying = false
  conflictOpen = false
  revokeConfirmOpen = false
  deleteConfirmOpen = false
  quotaSwitchOpen = false
})

// A→B→A 时旧代次的响应可能早于当前详情，不能覆盖它；重新从服务端取当前值。
async function applyWorkerResult(scope: { id: string }, targetId: string, updated: WorkerDetailView) {
  const queryKey = ['worker', targetId]
  if (isCurrent(scope, targetId)) queryClient.setQueryData(queryKey, updated)
  else await queryClient.invalidateQueries({ queryKey, exact: true })
}

async function handleDrain(): Promise<void> {
  if (!worker || acting || switchPending) return
  const targetId = worker.id
  const targetName = workerDisplayName(worker)
  const scope = actionScope
  acting = true
  try {
    const updated = await admin.workers.drain(targetId)
    await applyWorkerResult(scope, targetId, updated)
    await queryClient.invalidateQueries({ queryKey: ['workers'] })
    if (!isCurrent(scope, targetId)) return
    toast.success(m.workers_action_drained({ name: targetName }))
  } catch (error) {
    await verifyWorkerFailure(queryClient, error, targetId)
    if (!isCurrent(scope, targetId)) return
    toast.error(localizeBackendErrorMessage(error))
  } finally {
    if (isCurrent(scope, targetId)) acting = false
  }
}

async function handleActivate(): Promise<void> {
  if (!worker || acting || switchPending) return
  const targetId = worker.id
  const targetName = workerDisplayName(worker)
  const scope = actionScope
  acting = true
  try {
    const updated = await admin.workers.activate(targetId)
    await applyWorkerResult(scope, targetId, updated)
    await queryClient.invalidateQueries({ queryKey: ['workers'] })
    if (!isCurrent(scope, targetId)) return
    toast.success(m.workers_action_activated({ name: targetName }))
  } catch (error) {
    await verifyWorkerFailure(queryClient, error, targetId)
    if (!isCurrent(scope, targetId)) return
    if (isWorkerQuotaExceededError(error)) {
      quotaTargetKind = 'remote'
      quotaTargetWorker = { id: targetId, name: targetName }
      quotaCurrentOnlineWorker = {
        ...error.currentOnlineWorker,
        deployment_mode: resolveOnlineWorkerMode(error.currentOnlineWorker.id),
      }
      quotaMaxOnlineWorkers = error.maxOnlineWorkers
      quotaSwitchOpen = true
    } else {
      toast.error(localizeBackendErrorMessage(error))
    }
  } finally {
    if (isCurrent(scope, targetId)) acting = false
  }
}

async function handleDisable(): Promise<void> {
  if (!worker || acting || switchPending) return
  const targetId = worker.id
  const targetName = workerDisplayName(worker)
  const scope = actionScope
  acting = true
  try {
    const updated = await admin.workers.disable(targetId)
    await applyWorkerResult(scope, targetId, updated)
    await queryClient.invalidateQueries({ queryKey: ['workers'] })
    if (!isCurrent(scope, targetId)) return
    toast.success(m.workers_action_disabled({ name: targetName }))
  } catch (error) {
    await verifyWorkerFailure(queryClient, error, targetId)
    if (!isCurrent(scope, targetId)) return
    toast.error(localizeBackendErrorMessage(error))
  } finally {
    if (isCurrent(scope, targetId)) acting = false
  }
}

async function handleRevoke(): Promise<void> {
  if (!worker || revoking || switchPending) return
  const targetId = worker.id
  const targetName = workerDisplayName(worker)
  const scope = actionScope
  revoking = true
  try {
    const updated = await admin.workers.revoke(targetId)
    await applyWorkerResult(scope, targetId, updated)
    await Promise.all([
      queryClient.invalidateQueries({ queryKey: ['workers'] }),
      queryClient.invalidateQueries({ queryKey: ['worker-enrollment-tokens', targetId] }),
    ])
    if (!isCurrent(scope, targetId)) return
    revokeConfirmOpen = false
    toast.success(m.workers_action_revoked({ name: targetName }))
  } catch (error) {
    await verifyWorkerFailure(queryClient, error, targetId)
    if (!isCurrent(scope, targetId)) return
    toast.error(localizeBackendErrorMessage(error))
  } finally {
    if (isCurrent(scope, targetId)) revoking = false
  }
}

async function executeDelete(fromConflictRetry = false): Promise<void> {
  if (!worker || deleting || conflictRetrying || switchPending) return
  const targetId = worker.id
  const targetName = workerDisplayName(worker)
  const scope = actionScope
  if (fromConflictRetry) conflictRetrying = true
  else deleting = true
  try {
    await admin.workers.delete(targetId)
    await Promise.all([
      queryClient.invalidateQueries({ queryKey: ['workers'] }),
      queryClient.invalidateQueries({ queryKey: ['models'] }),
    ])
    if (!isCurrent(scope, targetId)) return
    toast.success(m.workers_action_deleted({ name: targetName }))
    deleteConfirmOpen = false
    conflictOpen = false
    await goto(resolve('admin/workers'))
  } catch (error) {
    await verifyWorkerFailure(queryClient, error, targetId)
    if (!isCurrent(scope, targetId)) return
    if (isResourceConflictError(error)) {
      deleteConfirmOpen = false
      conflictBlockers = error.blockers
      conflictOpen = true
    } else {
      toast.error(localizeBackendErrorMessage(error))
    }
  } finally {
    if (isCurrent(scope, targetId)) {
      deleting = false
      conflictRetrying = false
    }
  }
}
</script>

<svelte:head>
  <title>{worker ? workerDisplayName(worker) : m.workers_detail_title()} · Stravia</title>
</svelte:head>

{#snippet desktopHostSection(w: WorkerDetailView)}
  <WorkerDesktopHostSection
    worker={w}
    {desktopState}
    loading={desktopWorkerQuery.isPending}
    error={desktopWorkerQuery.error}
    onRetry={() => void desktopWorkerQuery.refetch()}
    {hasBrowserCapability}
    updateSignal={updateCoreSignal}
    busyExternal={desktopHeaderAction !== null} />
  <DesktopWorkerRuntimeSettings context="worker-detail" {hasBrowserCapability} />
{/snippet}

{#if workerQuery.isPending}
  <RoutePage>
    <div class="grid min-h-72 place-items-center"><Spinner /></div>
  </RoutePage>
{:else if workerQuery.isError && !worker}
  <RoutePage>
    <PageHeader title={m.workers_detail_title()} />
    <WorkerSwitchVerification workerIds={[workerId]} />
    <RequestFailure
      title={m.workers_detail_load_failed()}
      message={localizeBackendErrorMessage(workerQuery.error)}
      retry={() => workerQuery.refetch()}
      retrying={workerQuery.isFetching} />
    <Button href={resolve('admin/workers')} variant="outline" class="self-start">
      <ArrowLeftIcon data-icon="inline-start" />{m.workers_back_to_list()}
    </Button>
  </RoutePage>
{:else if !worker}
  <RoutePage>
    <PageHeader title={m.workers_not_found()} />
    <Button href={resolve('admin/workers')} variant="outline" class="self-start">
      <ArrowLeftIcon data-icon="inline-start" />{m.workers_back_to_list()}
    </Button>
  </RoutePage>
{:else}
  <RoutePage class="route-tabbed">
    <PageHeader title={workerDisplayName(worker)}>
      {#snippet mark()}
        <div class="grid size-full place-items-center rounded-lg border bg-card text-brand">
          <CpuIcon class="size-3/5" aria-hidden="true" />
        </div>
      {/snippet}
      {#snippet meta()}
        <div class="flex min-w-0 flex-wrap items-center gap-2">
          <Badge variant="outline" class="text-xs font-normal">
            {workerDeploymentModeLabel(worker.deployment_mode)}
          </Badge>
          {#if status}
            <StatusIndicator compact tone={status.tone} label={status.label} />
          {/if}
          {#if sseEverConnected && !sseConnected}
            <StatusIndicator compact tone="warning" label={m.workers_sse_reconnecting()} />
          {/if}
        </div>
      {/snippet}
      {#snippet details()}
        {#if hardwareSummaryText}
          <span class="font-technical text-xs text-muted-foreground">{hardwareSummaryText}</span>
        {/if}
        {#if worker.name.trim() && worker.name.trim() !== worker.id}
          <TechnicalValue value={worker.id} copyable class="text-muted-foreground" />
        {/if}
      {/snippet}

      {#snippet actions()}
        {#if isDesktopManagedSidecar}
          {#if desktopPrimaryAction === 'update_core'}
            <Button disabled={desktopOperationActive} onclick={() => void triggerDesktopCoreUpdate()}>
              <DownloadIcon data-icon="inline-start" />{m.workers_desktop_update_core_action()}
            </Button>
          {:else if desktopPrimaryAction === 'enable'}
            <Button
              disabled={desktopHeaderAction !== null || desktopOperationActive || switchPending}
              onclick={() => void handleDesktopEnable()}>
              {#if desktopHeaderAction === 'enable'}
                <Spinner data-icon="inline-start" />
              {:else}
                <PlayIcon data-icon="inline-start" />
              {/if}
              {m.workers_desktop_enable_local()}
            </Button>
          {:else if desktopPrimaryAction === 'restart'}
            <Button
              disabled={desktopHeaderAction !== null || desktopOperationActive}
              onclick={() => void handleDesktopRestart()}>
              {#if desktopHeaderAction === 'restart'}
                <Spinner data-icon="inline-start" />
              {:else}
                <RotateCwIcon data-icon="inline-start" />
              {/if}
              {m.workers_desktop_restart_local()}
            </Button>
          {:else if desktopPrimaryAction === 'disable'}
            <Button
              variant="outline"
              disabled={desktopHeaderAction !== null || desktopOperationActive || switchPending}
              onclick={() => void handleDesktopDisable()}>
              {#if desktopHeaderAction === 'disable'}
                <Spinner data-icon="inline-start" />
              {:else}
                <PowerIcon data-icon="inline-start" />
              {/if}
              {m.workers_desktop_disable_local()}
            </Button>
          {/if}
        {:else if primaryActionKind === 'enroll'}
          <Button onclick={() => void triggerIssueToken()}>
            <KeyRoundIcon data-icon="inline-start" />{m.workers_action_issue_enrollment()}
          </Button>
        {:else if primaryActionKind === 'drain'}
          <Button variant="outline" disabled={acting || switchPending} onclick={() => void handleDrain()}>
            {#if acting}
              <Spinner data-icon="inline-start" />
            {:else}
              <PauseIcon data-icon="inline-start" />
            {/if}
            {m.workers_action_drain()}
          </Button>
        {:else if primaryActionKind === 'activate'}
          <Button disabled={acting || switchPending} onclick={() => void handleActivate()}>
            {#if acting}
              <Spinner data-icon="inline-start" />
            {:else}
              <PlayIcon data-icon="inline-start" />
            {/if}
            {m.workers_action_activate()}
          </Button>
        {/if}

        <DropdownMenu.Root>
          <DropdownMenu.Trigger>
            {#snippet child({ props })}
              <Button
                {...props}
                variant="outline"
                size="icon"
                aria-label={m.workers_more_actions_value({ name: workerDisplayName(worker) })}>
                <MoreHorizontalIcon />
              </Button>
            {/snippet}
          </DropdownMenu.Trigger>
          <DropdownMenu.Content class="w-52" align="end">
            <DropdownMenu.Group>
              {#if isDesktopManagedSidecar}
                {#if desktopState?.enabled && desktopState.process_state !== 'stopped' && desktopPrimaryAction !== 'restart'}
                  <DropdownMenu.Item
                    disabled={desktopHeaderAction !== null || desktopOperationActive}
                    onSelect={() => void handleDesktopRestart()}>
                    {m.workers_desktop_restart_local()}
                  </DropdownMenu.Item>
                {/if}
                <DropdownMenu.Item onSelect={() => void handleOpenDesktopLogs()}>
                  {m.workers_desktop_open_logs()}
                </DropdownMenu.Item>
                {#if worker.admin_state === 'active' && isOnline}
                  <DropdownMenu.Item disabled={acting || switchPending} onSelect={() => void handleDrain()}>
                    {m.workers_action_drain()}
                  </DropdownMenu.Item>
                {/if}
                {#if desktopState?.enabled && desktopPrimaryAction !== 'disable'}
                  <DropdownMenu.Item
                    disabled={desktopHeaderAction !== null || desktopOperationActive || switchPending}
                    onSelect={() => void handleDesktopDisable()}>
                    {m.workers_desktop_disable_local()}
                  </DropdownMenu.Item>
                {/if}
              {:else}
                {#if isRemote && !isRevoked && primaryActionKind !== 'enroll'}
                  <DropdownMenu.Item onSelect={() => void triggerIssueToken()}>
                    {m.workers_action_issue_enrollment()}
                  </DropdownMenu.Item>
                {/if}
                {#if isRemote && isOnline && !isRevoked}
                  <DropdownMenu.Item disabled={switchPending} onSelect={() => void triggerRotateCredentials()}>
                    {m.workers_rotate_credentials()}
                  </DropdownMenu.Item>
                {/if}
                {#if worker.admin_state !== 'disabled' && !isRevoked}
                  <DropdownMenu.Item disabled={acting || switchPending} onSelect={() => void handleDisable()}>
                    {m.workers_action_disable()}
                  </DropdownMenu.Item>
                {/if}
              {/if}
            </DropdownMenu.Group>
            <DropdownMenu.Separator />
            <DropdownMenu.Group>
              {#if !isRevoked}
                <DropdownMenu.Item
                  variant="destructive"
                  disabled={revoking || acting}
                  onSelect={() => (revokeConfirmOpen = true)}>
                  {m.workers_action_revoke()}
                </DropdownMenu.Item>
              {/if}
              <DropdownMenu.Item
                variant="destructive"
                disabled={deleting || acting}
                onSelect={() => (deleteConfirmOpen = true)}>
                {m.workers_action_delete()}
              </DropdownMenu.Item>
            </DropdownMenu.Group>
          </DropdownMenu.Content>
        </DropdownMenu.Root>
      {/snippet}
    </PageHeader>
    <WorkerSwitchVerification workerIds={[workerId]} />

    <RouteTabs
      label={m.workers_detail_title()}
      items={detailTabs}
      current={activeView}
      href={(id: string) => `admin/workers/${encodeURIComponent(workerId)}?view=${encodeURIComponent(id)}`}>
      {#snippet suffix(item: (typeof detailTabs)[number])}
        {#if item.badge != null && item.badge !== ''}
          <Badge variant="secondary" class="font-technical tabular-nums">{item.badge}</Badge>
        {/if}
      {/snippet}
      {#snippet actions()}
        <ExtensionSlot slot="worker-detail:tabs" {capabilities} props={{ worker, capabilities }} />
      {/snippet}
    </RouteTabs>

    {#key worker.id}
      {#if activeView === 'overview'}
        <WorkerOverviewView
          {worker}
          desktopState={isDesktopManagedSidecar ? desktopState : null}
          desktopActionBusy={desktopHeaderAction !== null}
          restarting={desktopHeaderAction === 'restart'}
          openingLogs={openingDesktopLogs}
          onDesktopUpdateCore={() => void triggerDesktopCoreUpdate()}
          onDesktopRestart={() => void handleDesktopRestart()}
          onDesktopOpenLogs={() => void handleOpenDesktopLogs()}>
          {#snippet componentsSection(w)}
            <WorkerComponentsSection
              bind:this={componentActions}
              worker={w}
              liveJobs={liveComponentJobs}
              onDismissLiveJob={dismissLiveComponentJob}
              {hasBrowserCapability} />
          {/snippet}
        </WorkerOverviewView>
      {:else if activeView === 'models'}
        <WorkerModelsView bind:this={modelActions} {worker} routes={routesQuery.data ?? []} />
      {:else if activeView === 'routes'}
        <WorkerRoutesView {worker} />
      {:else if activeView === 'tasks'}
        <WorkerTasksView {worker} refreshSignal={tasksRefreshSignal} />
      {:else if activeView === 'settings'}
        {#key worker.id}
          <WorkerSettingsView
            {worker}
            {issueTokenSignal}
            {rotateSignal}
            hostSection={isDesktopManagedSidecar ? desktopHostSection : undefined}
            onUpdated={(saved: WorkerDetailView) => queryClient.setQueryData(['worker', saved.id], saved)} />
        {/key}
      {:else if activeExtensionTab}
        {#if extensionTabError}
          <RequestFailure
            title={m.workers_detail_load_failed()}
            message={localizeBackendErrorMessage(extensionTabError)} />
        {:else if loadedExtensionTab && loadedExtensionTab.id === activeExtensionTab.id}
          {@const ExtTabComponent = loadedExtensionTab.component}
          <ExtTabComponent {worker} {capabilities} />
        {:else}
          <div class="flex flex-col gap-4">
            <Skeleton class="h-10 w-56" />
            <Skeleton class="h-40 w-full" />
          </div>
        {/if}
      {/if}
    {/key}
  </RoutePage>

  <WorkerQuotaSwitchDialog
    bind:open={quotaSwitchOpen}
    targetWorker={quotaTargetWorker}
    currentOnlineWorker={quotaCurrentOnlineWorker}
    targetKind={quotaTargetKind}
    maxOnlineWorkers={quotaMaxOnlineWorkers} />

  <!-- Revoke Worker AlertDialog -->
  <AlertDialog.Root bind:open={revokeConfirmOpen} pending={revoking}>
    <AlertDialog.Content>
      <AlertDialog.Header>
        <AlertDialog.Title>{m.workers_revoke_confirm_title({ name: workerDisplayName(worker) })}</AlertDialog.Title>
        <AlertDialog.Description>
          {m.workers_revoke_confirm_description({ name: workerDisplayName(worker) })}
        </AlertDialog.Description>
      </AlertDialog.Header>
      <AlertDialog.Footer>
        <AlertDialog.Cancel>{m.common_cancel()}</AlertDialog.Cancel>
        <AlertDialog.Action variant="destructive" onclick={() => void handleRevoke()}>
          {m.workers_action_revoke()}
        </AlertDialog.Action>
      </AlertDialog.Footer>
    </AlertDialog.Content>
  </AlertDialog.Root>

  <!-- Delete Worker AlertDialog -->
  <AlertDialog.Root bind:open={deleteConfirmOpen} pending={deleting}>
    <AlertDialog.Content>
      <AlertDialog.Header>
        <AlertDialog.Title>{m.workers_delete_confirm_title({ name: workerDisplayName(worker) })}</AlertDialog.Title>
        <AlertDialog.Description>
          {m.workers_delete_confirm_description({ name: workerDisplayName(worker) })}
        </AlertDialog.Description>
      </AlertDialog.Header>
      <AlertDialog.Footer>
        <AlertDialog.Cancel>{m.common_cancel()}</AlertDialog.Cancel>
        <AlertDialog.Action variant="destructive" onclick={() => void executeDelete(false)}>
          {m.workers_action_delete()}
        </AlertDialog.Action>
      </AlertDialog.Footer>
    </AlertDialog.Content>
  </AlertDialog.Root>

  <ResourceConflictDialog
    bind:open={conflictOpen}
    title={m.workers_delete_conflict_title({ name: workerDisplayName(worker) })}
    description={m.workers_delete_conflict_description()}
    blockers={conflictBlockers}
    retrying={conflictRetrying}
    onRetry={() => executeDelete(true)} />
{/if}
