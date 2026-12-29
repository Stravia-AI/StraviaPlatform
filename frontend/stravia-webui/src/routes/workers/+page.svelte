<script lang="ts">
import * as m from '#lib/paraglide/messages.js'
import { goto } from '$app/navigation'
import { resolve } from '$app/paths'
import { page } from '$app/state'
import { createQuery, useQueryClient } from '@tanstack/svelte-query'
import { createResourceSearch, type ResourceFilter } from '#lib/resource-search.svelte.js'
import ResourceToolbar from '#lib/components/resource-toolbar.svelte'
import ResourceNoResults from '#lib/components/resource-no-results.svelte'
import CpuIcon from '@lucide/svelte/icons/cpu'
import MoreHorizontalIcon from '@lucide/svelte/icons/more-horizontal'
import PlusIcon from '@lucide/svelte/icons/plus'
import SlidersHorizontalIcon from '@lucide/svelte/icons/sliders-horizontal'
import { toast } from 'svelte-sonner'

import {
  admin,
  capabilitiesQueryOptions,
  isResourceConflictError,
  isWorkerQuotaExceededError,
  workerSwitchPending,
  workerSlotPending,
  verifyWorkerFailure,
} from '#lib/admin-client.js'
import { localizeBackendErrorMessage } from '#lib/backend-error.js'
import { getDataTableLabels } from '#lib/data-table-labels.js'
import {
  DESKTOP_WORKER_STATE_QUERY_KEY,
  desktopWorkerProgressPercent,
  desktopWorkerStateQueryOptions,
  disableDesktopWorker,
  enableDesktopWorker,
  isDesktopSidecarOperationActive,
  isDesktopWorkerAvailable,
  restartDesktopWorker,
  subscribeDesktopWorkerState,
  type DesktopWorkerProcessState,
  type DesktopWorkerState,
} from '#lib/desktop-worker.js'
import {
  desktopOperationStageLabel,
  localizeDesktopWorkerError,
  matchesDesktopManagedSidecar,
  resolveWorkerStatusWithHost,
  workerStatusSortOrderWithHost,
  type QuotaOnlineWorkerRef,
} from '#lib/desktop-worker-presentation.js'
import { formatBytes } from '#lib/format.js'
import type {
  CreateWorkerResponse,
  OnlineWorkerRef,
  ResourceBlocker,
  WorkerAdminState,
  WorkerRuntimeConnectionState,
  WorkerDeploymentMode,
  WorkerDetailView,
  WorkerQuotaWarning,
  WorkerSummaryView,
} from '#lib/types/worker.js'
import { subscribeWorkerEvents } from '#lib/workers-sse.js'
import {
  applyWorkerSseToList,
  formatAcceleratorBackend,
  formatWorkerOsArch,
  resolveWorkerStatus,
  workerDeploymentModeLabel,
  workerDisplayName,
  workerSearchText,
  workerStatusSortOrder,
} from '#lib/workers.js'
import PageHeader from '@dawnroof/ui/components/page-header'
import RoutePage from '@dawnroof/ui/components/route-page'
import RequestFailure from '#lib/components/request-failure.svelte'
import ResourceConflictDialog from '#lib/components/ResourceConflictDialog.svelte'
import StatusIndicator from '@dawnroof/ui/components/status-indicator'
import WorkerCreateDialog from '#lib/components/workers/worker-create-dialog.svelte'
import WorkerDownloadSettingsSheet from '#lib/components/workers/worker-download-settings-sheet.svelte'
import WorkerQuotaSwitchDialog from '#lib/components/workers/worker-quota-switch-dialog.svelte'
import WorkerSwitchVerification from '#lib/components/workers/worker-switch-verification.svelte'
import * as AlertDialog from '#lib/components/ui/alert-dialog/index.js'
import { Badge } from '#lib/components/ui/badge/index.js'
import { Button } from '#lib/components/ui/button/index.js'
import {
  DataTable,
  createDataTableColumnHelper,
  type DataTableController,
  type DataTableInstance,
} from '#lib/components/ui/data-table/index.js'
import * as DropdownMenu from '#lib/components/ui/dropdown-menu/index.js'
import * as Empty from '#lib/components/ui/empty/index.js'
import { Progress } from '#lib/components/ui/progress/index.js'
import { Skeleton } from '#lib/components/ui/skeleton/index.js'
import { Spinner } from '#lib/components/ui/spinner/index.js'

const queryClient = useQueryClient()
const desktopAvailable = isDesktopWorkerAvailable()

const capabilitiesQuery = createQuery(() => capabilitiesQueryOptions())
const workersQuery = createQuery(() => ({ queryKey: ['workers'], queryFn: admin.workers.list }))
const desktopWorkerQuery = createQuery(() => desktopWorkerStateQueryOptions())

let createOpen = $state(false)
let createQuotaWarningCleared = $state(false)
let createQuotaSourceId = $state<string>()
let downloadSettingsOpen = $state(false)
let table = $state<DataTableController<WorkerSummaryView>>()
let actingWorkerId = $state<string>()
let desktopHostAction = $state<'enable' | 'disable' | 'restart' | null>(null)
let sseEverConnected = $state(false)
let sseConnected = $state(false)

let deleteTarget = $state<WorkerSummaryView | null>(null)
let deleteConfirmOpen = $state(false)
let deleting = $state(false)

let conflictOpen = $state(false)
let conflictTarget = $state<WorkerSummaryView | null>(null)
let conflictBlockers = $state<ResourceBlocker[]>([])
let conflictRetrying = $state(false)

let quotaSwitchOpen = $state(false)
let quotaTargetWorker = $state<OnlineWorkerRef | null>(null)
let quotaCurrentOnlineWorker = $state<QuotaOnlineWorkerRef | null>(null)
let quotaTargetKind = $state<'remote' | 'local_sidecar'>('remote')
let quotaActivateTarget = $state(true)
let quotaMaxOnlineWorkers = $state(1)
let quotaSwitchedContext = $state<'activate' | 'create' | 'enable_local'>('activate')

const workers = $derived(workersQuery.data ?? [])
const desktopState = $derived<DesktopWorkerState | null>(desktopAvailable ? (desktopWorkerQuery.data ?? null) : null)
const isCeEdition = $derived((capabilitiesQuery.data?.edition ?? 'ce') === 'ce')
const workersEmpty = $derived(!workersQuery.isPending && !workersQuery.isError && workers.length === 0)
const showActiveStatus = $derived(workers.some((worker) => worker.admin_state !== 'active'))

const onlineRemoteWorker = $derived(
  workers.find(
    (worker) =>
      worker.deployment_mode === 'remote' &&
      worker.connection_state === 'online' &&
      worker.admin_state !== 'disabled' &&
      worker.admin_state !== 'revoked',
  ) ?? null,
)
const localSidecarWorker = $derived(workers.find((worker) => worker.deployment_mode === 'managed_sidecar') ?? null)
const showDesktopEnableCta = $derived(desktopAvailable && desktopState != null && !desktopState.enabled)
const desktopOperationProgress = $derived(
  desktopState && isDesktopSidecarOperationActive(desktopState.operation_progress)
    ? desktopState.operation_progress
    : null,
)
const desktopOperationPercent = $derived(desktopWorkerProgressPercent(desktopOperationProgress))
const showDesktopInlineProgress = $derived(
  desktopAvailable &&
    (Boolean(desktopOperationProgress) || desktopState?.process_state === 'starting' || desktopHostAction === 'enable'),
)
const desktopInlineProgressLabel = $derived(
  desktopOperationProgress
    ? desktopOperationStageLabel(desktopOperationProgress.stage, undefined, desktopOperationProgress.kind)
    : m.workers_desktop_stage_starting(),
)

const createQuotaSwitchLabel = $derived(
  desktopAvailable &&
    localSidecarWorker != null &&
    (localSidecarWorker.connection_state === 'online' || desktopState?.process_state === 'running')
    ? m.workers_quota_warning_switch_local_action()
    : m.workers_quota_warning_switch_action(),
)

const search = createResourceSearch({
  scope: () => 'admin/workers',
  rows: () => workers,
  text: (worker) =>
    [
      workerSearchText(worker),
      worker.deployment_mode,
      worker.connection_state,
      worker.admin_state,
      connectionStatus(worker.connection_state).label,
      adminStatus(worker.admin_state).label,
      hostStatus(worker)?.label,
    ].join(' '),
  filters: workerFilters,
})

function connectionStatus(connection_state: WorkerRuntimeConnectionState) {
  return resolveWorkerStatus({ connection_state, admin_state: 'active' })
}

function adminStatus(admin_state: WorkerAdminState) {
  if (admin_state === 'active') return { key: 'active', tone: 'neutral' as const, label: m.common_enabled_status() }
  return resolveWorkerStatus({ admin_state, connection_state: 'online' })
}

function hostStatus(worker: WorkerSummaryView) {
  if (!matchesDesktopManagedSidecar(worker, desktopState)) return
  const host = resolveWorkerStatusWithHost(worker, desktopState)
  if (
    host.key !== resolveWorkerStatus(worker).key &&
    host.key !== worker.admin_state &&
    host.key !== connectionStatus(worker.connection_state).key
  )
    return host
}

function workerFilters(): ResourceFilter<WorkerSummaryView>[] {
  const modes = new Set(workers.map((worker) => worker.deployment_mode))
  const states = new Set(workers.map((worker) => worker.admin_state))
  const tags = new Set(workers.flatMap((worker) => worker.tags))
  return [
    {
      id: 'connection',
      label: m.workers_connection_label(),
      values: (worker) => worker.connection_state,
      options: [
        { id: 'online', label: m.workers_status_online(), quick: true },
        { id: 'offline', label: m.workers_status_offline(), quick: true },
        ...(workers.some((worker) => worker.connection_state === 'reconnecting_grace')
          ? [{ id: 'reconnecting_grace', label: m.workers_status_reconnecting() }]
          : []),
      ],
    },
    {
      id: 'deployment',
      label: m.workers_deployment_label(),
      values: (worker) => worker.deployment_mode,
      options: Array.from(modes, (id) => ({ id, label: workerDeploymentModeLabel(id) })),
    },
    {
      id: 'admin',
      label: m.workers_admin_state_label(),
      values: (worker) => worker.admin_state,
      options: Array.from(states, (id) => ({ id, label: adminStatus(id).label })),
    },
    {
      id: 'tags',
      label: m.workers_tags_label(),
      values: (worker) => worker.tags,
      options: Array.from(tags, (id) => ({ id, label: id })),
    },
  ]
}

// Support deep-linking from macOS mixed-use guidance (`/admin/workers?create=remote`).
$effect(() => {
  if (page.url.searchParams.get('create') !== 'remote') return
  createQuotaWarningCleared = false
  createOpen = true
  void goto(resolve('admin/workers'), { replace: true, reset: false })
})

// Live SSE subscription for Platform worker state & telemetry.
$effect(() => {
  const subscription = subscribeWorkerEvents({
    onEvent: (event) => {
      let needsRefetch = false
      queryClient.setQueryData<WorkerSummaryView[]>(['workers'], (current) => {
        if (!current) {
          needsRefetch = true
          return current
        }
        const merged = applyWorkerSseToList(current, event)
        needsRefetch = merged.needsRefetch
        return merged.workers
      })
      if (needsRefetch) {
        void queryClient.invalidateQueries({ queryKey: ['workers'] })
      }
    },
    onConnectionChange: (connected) => {
      sseConnected = connected
      if (connected) sseEverConnected = true
    },
  })
  return () => subscription.close()
})

// Live Tauri event subscription for Desktop Sidecar host process state & core download progress.
$effect(() => {
  if (!desktopAvailable) return
  const cached = queryClient.getQueryData<DesktopWorkerState>(DESKTOP_WORKER_STATE_QUERY_KEY)
  let lastProcessState: DesktopWorkerProcessState | null = cached?.process_state ?? null
  let lastWorkerId: string | null = cached?.worker_id ?? null

  const unsubscribe = subscribeDesktopWorkerState((nextState) => {
    queryClient.setQueryData(DESKTOP_WORKER_STATE_QUERY_KEY, nextState)
    const transitionedToSteadyState =
      nextState.process_state !== lastProcessState &&
      (nextState.process_state === 'running' || nextState.process_state === 'stopped')
    const boundNewWorker = Boolean(nextState.worker_id && nextState.worker_id !== lastWorkerId)
    lastProcessState = nextState.process_state
    lastWorkerId = nextState.worker_id
    if (transitionedToSteadyState || boundNewWorker) {
      void queryClient.invalidateQueries({ queryKey: ['workers'] })
    }
  })

  return () => unsubscribe()
})

const columnHelper = createDataTableColumnHelper<WorkerSummaryView>()
const workerColumns = columnHelper.columns([
  columnHelper.accessor(workerDisplayName, { id: 'name', enableHiding: false, meta: { label: m.workers_column_node } }),
  columnHelper.accessor(
    (row) => (desktopAvailable ? workerStatusSortOrderWithHost(row, desktopState) : workerStatusSortOrder(row)),
    { id: 'status', enableHiding: false, meta: { label: m.common_status } },
  ),
  columnHelper.accessor((row) => row.gpu_summary?.total_vram_bytes ?? -1, {
    id: 'compute',
    meta: { label: m.workers_column_compute },
  }),
  columnHelper.accessor((row) => row.installed_model_count, { id: 'models', meta: { label: m.workers_column_models } }),
  columnHelper.accessor((row) => row.route_count, { id: 'routes', meta: { label: m.workers_column_routes } }),
])

function getWorkerRowId(row: WorkerSummaryView): string {
  return row.id
}

function openCreateDialog(): void {
  createQuotaWarningCleared = false
  createOpen = true
}

function resolveOnlineWorkerMode(workerId: string): WorkerDeploymentMode | undefined {
  const matched = workers.find((item) => item.id === workerId)
  if (matched) return matched.deployment_mode
  if (desktopAvailable && desktopState?.worker_id === workerId) return 'managed_sidecar'
  return undefined
}

async function handleEnableLocalWorker(): Promise<void> {
  if (!desktopAvailable || desktopHostAction || desktopOperationProgress || workerSlotPending(queryClient)) return
  if (isCeEdition && onlineRemoteWorker) {
    quotaTargetKind = 'local_sidecar'
    quotaActivateTarget = true
    quotaTargetWorker = localSidecarWorker
      ? { id: localSidecarWorker.id, name: workerDisplayName(localSidecarWorker) }
      : { id: desktopState?.worker_id ?? 'local-sidecar', name: m.workers_source_local_sidecar() }
    quotaCurrentOnlineWorker = {
      id: onlineRemoteWorker.id,
      name: workerDisplayName(onlineRemoteWorker),
      deployment_mode: onlineRemoteWorker.deployment_mode,
    }
    quotaMaxOnlineWorkers = 1
    quotaSwitchedContext = 'enable_local'
    quotaSwitchOpen = true
    return
  }

  desktopHostAction = 'enable'
  try {
    const nextState = await enableDesktopWorker()
    queryClient.setQueryData(DESKTOP_WORKER_STATE_QUERY_KEY, nextState)
    await queryClient.invalidateQueries({ queryKey: ['workers'] })
    toast.success(m.workers_desktop_enabled_toast())
  } catch (error) {
    toast.error(localizeDesktopWorkerError(error))
  } finally {
    desktopHostAction = null
  }
}

async function handleDisableLocalWorker(): Promise<void> {
  if (!desktopAvailable || desktopHostAction || desktopOperationProgress) return
  desktopHostAction = 'disable'
  try {
    const nextState = await disableDesktopWorker()
    queryClient.setQueryData(DESKTOP_WORKER_STATE_QUERY_KEY, nextState)
    await queryClient.invalidateQueries({ queryKey: ['workers'] })
    toast.success(m.workers_desktop_disabled_toast())
  } catch (error) {
    toast.error(localizeDesktopWorkerError(error))
  } finally {
    desktopHostAction = null
  }
}

async function handleRestartLocalWorker(): Promise<void> {
  if (!desktopAvailable || desktopHostAction || desktopOperationProgress) return
  desktopHostAction = 'restart'
  try {
    const nextState = await restartDesktopWorker()
    queryClient.setQueryData(DESKTOP_WORKER_STATE_QUERY_KEY, nextState)
    await queryClient.invalidateQueries({ queryKey: ['workers'] })
    toast.success(m.workers_desktop_restarted_toast())
  } catch (error) {
    toast.error(localizeDesktopWorkerError(error))
  } finally {
    desktopHostAction = null
  }
}

function handleCreateQuotaSwitchRequest(warning: WorkerQuotaWarning, createdWorker: WorkerDetailView): void {
  quotaTargetKind = 'remote'
  quotaActivateTarget = false
  quotaTargetWorker = { id: createdWorker.id, name: workerDisplayName(createdWorker) }
  quotaCurrentOnlineWorker = {
    ...warning.active_online_worker,
    deployment_mode: resolveOnlineWorkerMode(warning.active_online_worker.id),
  }
  quotaMaxOnlineWorkers = warning.max_online_workers
  quotaSwitchedContext = 'create'
  quotaSwitchOpen = true
}

function handleQuotaSwitched(): void {
  if (quotaSwitchedContext === 'create') {
    createQuotaWarningCleared = true
  }
}

async function handleDrain(worker: WorkerSummaryView): Promise<void> {
  if (actingWorkerId || workerSwitchPending(queryClient, worker.id)) return
  actingWorkerId = worker.id
  try {
    await admin.workers.drain(worker.id)
    await queryClient.invalidateQueries({ queryKey: ['workers'] })
    toast.success(m.workers_action_drained({ name: workerDisplayName(worker) }))
  } catch (error) {
    await verifyWorkerFailure(queryClient, error, worker.id)
    toast.error(localizeBackendErrorMessage(error))
  } finally {
    actingWorkerId = undefined
  }
}

async function handleActivate(worker: WorkerSummaryView): Promise<void> {
  if (actingWorkerId || workerSwitchPending(queryClient, worker.id)) return
  actingWorkerId = worker.id
  try {
    await admin.workers.activate(worker.id)
    await queryClient.invalidateQueries({ queryKey: ['workers'] })
    toast.success(m.workers_action_activated({ name: workerDisplayName(worker) }))
  } catch (error) {
    await verifyWorkerFailure(queryClient, error, worker.id)
    if (isWorkerQuotaExceededError(error)) {
      quotaTargetKind = 'remote'
      quotaActivateTarget = true
      quotaTargetWorker = { id: worker.id, name: workerDisplayName(worker) }
      quotaCurrentOnlineWorker = {
        ...error.currentOnlineWorker,
        deployment_mode: resolveOnlineWorkerMode(error.currentOnlineWorker.id),
      }
      quotaMaxOnlineWorkers = error.maxOnlineWorkers
      quotaSwitchedContext = 'activate'
      quotaSwitchOpen = true
    } else {
      toast.error(localizeBackendErrorMessage(error))
    }
  } finally {
    actingWorkerId = undefined
  }
}

async function handleDisable(worker: WorkerSummaryView): Promise<void> {
  if (actingWorkerId || workerSwitchPending(queryClient, worker.id)) return
  actingWorkerId = worker.id
  try {
    await admin.workers.disable(worker.id)
    await queryClient.invalidateQueries({ queryKey: ['workers'] })
    toast.success(m.workers_action_disabled({ name: workerDisplayName(worker) }))
  } catch (error) {
    await verifyWorkerFailure(queryClient, error, worker.id)
    toast.error(localizeBackendErrorMessage(error))
  } finally {
    actingWorkerId = undefined
  }
}

function askDelete(worker: WorkerSummaryView): void {
  if (deleting || actingWorkerId === worker.id) return
  deleteTarget = worker
  deleteConfirmOpen = true
}

async function executeDelete(worker: WorkerSummaryView, fromConflictRetry = false): Promise<void> {
  if (deleting || conflictRetrying || workerSwitchPending(queryClient, worker.id)) return
  if (fromConflictRetry) conflictRetrying = true
  else deleting = true
  actingWorkerId = worker.id
  try {
    await admin.workers.delete(worker.id)
    await Promise.all([
      queryClient.invalidateQueries({ queryKey: ['workers'] }),
      queryClient.invalidateQueries({ queryKey: ['models'] }),
    ])
    toast.success(m.workers_action_deleted({ name: workerDisplayName(worker) }))
    deleteConfirmOpen = false
    conflictOpen = false
    deleteTarget = null
    conflictTarget = null
    conflictBlockers = []
  } catch (error) {
    await verifyWorkerFailure(queryClient, error, worker.id)
    if (isResourceConflictError(error)) {
      deleteConfirmOpen = false
      conflictTarget = worker
      conflictBlockers = error.blockers
      conflictOpen = true
    } else {
      toast.error(localizeBackendErrorMessage(error))
    }
  } finally {
    deleting = false
    conflictRetrying = false
    actingWorkerId = undefined
  }
}
</script>

<svelte:head><title>{m.workers_title()} · Stravia</title></svelte:head>

{#snippet pageMeta()}
  {#if sseEverConnected && !sseConnected}
    <StatusIndicator compact tone="warning" label={m.workers_sse_reconnecting()} />
  {/if}
{/snippet}

{#snippet pageActions()}
  <Button variant="outline" onclick={() => (downloadSettingsOpen = true)}>
    <SlidersHorizontalIcon data-icon="inline-start" />{m.workers_download_settings_action()}
  </Button>
  {#if showDesktopEnableCta}
    <Button
      disabled={desktopHostAction !== null || Boolean(desktopOperationProgress) || workerSlotPending(queryClient)}
      onclick={() => void handleEnableLocalWorker()}>
      {#if desktopHostAction === 'enable'}
        <Spinner data-icon="inline-start" />
      {:else}
        <CpuIcon data-icon="inline-start" />
      {/if}
      {m.workers_desktop_enable_local()}
    </Button>
    <Button variant="outline" onclick={openCreateDialog}>
      <PlusIcon data-icon="inline-start" />{m.workers_add_remote()}
    </Button>
  {:else if workers.length > 0}
    <Button onclick={openCreateDialog}>
      <PlusIcon data-icon="inline-start" />{m.workers_add_remote()}
    </Button>
  {/if}
{/snippet}

{#snippet desktopInlineProgressBar()}
  <div
    data-slot="desktop-worker-enable-progress"
    aria-live="polite"
    class="flex w-full flex-col gap-2 rounded-lg border border-border bg-card px-4 py-3 text-left">
    <div class="flex flex-wrap items-center justify-between gap-2">
      <StatusIndicator compact tone="warning" label={desktopInlineProgressLabel} />
      {#if desktopOperationProgress?.total_bytes != null && desktopOperationProgress.total_bytes > 0}
        <span class="font-technical text-xs text-muted-foreground tabular-nums">
          {formatBytes(desktopOperationProgress.completed_bytes)} / {formatBytes(desktopOperationProgress.total_bytes)}
          {#if desktopOperationPercent != null}
            ({desktopOperationPercent}%)
          {/if}
        </span>
      {:else if desktopOperationProgress && desktopOperationProgress.completed_bytes > 0}
        <span class="font-technical text-xs text-muted-foreground tabular-nums">
          {formatBytes(desktopOperationProgress.completed_bytes)}
        </span>
      {/if}
    </div>
    <Progress value={desktopOperationPercent} max={100} aria-label={desktopInlineProgressLabel} />
  </div>
{/snippet}

{#snippet workerActions(worker: WorkerSummaryView)}
  {@const isBusy = actingWorkerId === worker.id || workerSwitchPending(queryClient, worker.id)}
  {@const isDesktopSidecarRow =
    desktopAvailable &&
    worker.deployment_mode === 'managed_sidecar' &&
    (!desktopState?.worker_id || worker.id === desktopState.worker_id)}
  {@const desktopSidecarRunning = Boolean(desktopState?.enabled && desktopState.process_state !== 'stopped')}
  {@const desktopSidecarBusy = desktopHostAction !== null || Boolean(desktopOperationProgress)}
  {@const canDrain = worker.admin_state === 'active' && worker.connection_state === 'online'}
  {@const canActivate = worker.admin_state === 'draining' || worker.admin_state === 'disabled'}
  {@const canDisable = worker.admin_state !== 'disabled' && worker.admin_state !== 'revoked'}
  <DropdownMenu.Root>
    <DropdownMenu.Trigger>
      {#snippet child({ props })}
        <Button
          {...props}
          size="icon"
          variant="ghost"
          aria-label={m.workers_more_actions_value({ name: workerDisplayName(worker) })}>
          <MoreHorizontalIcon />
        </Button>
      {/snippet}
    </DropdownMenu.Trigger>
    <DropdownMenu.Content class="w-52" align="end">
      <DropdownMenu.Group>
        {#if isDesktopSidecarRow}
          {#if !desktopSidecarRunning}
            <DropdownMenu.Item disabled={desktopSidecarBusy} onSelect={() => void handleEnableLocalWorker()}>
              {m.workers_desktop_enable_local()}
            </DropdownMenu.Item>
          {:else}
            {#if canDrain}
              <DropdownMenu.Item disabled={isBusy} onSelect={() => void handleDrain(worker)}>
                {m.workers_action_drain()}
              </DropdownMenu.Item>
            {/if}
            <DropdownMenu.Item disabled={desktopSidecarBusy} onSelect={() => void handleRestartLocalWorker()}>
              {m.workers_desktop_restart_local()}
            </DropdownMenu.Item>
            <DropdownMenu.Item disabled={desktopSidecarBusy} onSelect={() => void handleDisableLocalWorker()}>
              {m.workers_desktop_disable_local()}
            </DropdownMenu.Item>
          {/if}
        {:else}
          {#if canDrain}
            <DropdownMenu.Item disabled={isBusy} onSelect={() => void handleDrain(worker)}>
              {m.workers_action_drain()}
            </DropdownMenu.Item>
          {/if}
          {#if canActivate}
            <DropdownMenu.Item disabled={isBusy} onSelect={() => void handleActivate(worker)}>
              {m.workers_action_activate()}
            </DropdownMenu.Item>
          {/if}
          {#if canDisable}
            <DropdownMenu.Item disabled={isBusy} onSelect={() => void handleDisable(worker)}>
              {m.workers_action_disable()}
            </DropdownMenu.Item>
          {/if}
        {/if}
      </DropdownMenu.Group>
      {#if isDesktopSidecarRow || canDrain || canActivate || canDisable}<DropdownMenu.Separator />{/if}
      <DropdownMenu.Group>
        <DropdownMenu.Item variant="destructive" disabled={deleting || isBusy} onSelect={() => askDelete(worker)}>
          {m.workers_action_delete()}
        </DropdownMenu.Item>
      </DropdownMenu.Group>
    </DropdownMenu.Content>
  </DropdownMenu.Root>
{/snippet}

{#snippet workerSection(worker: WorkerSummaryView, compute: boolean, models: boolean, routes: boolean)}
  {@const name = workerDisplayName(worker)}
  {@const path = `admin/workers/${encodeURIComponent(worker.id)}` as const}
  {@const connection = connectionStatus(worker.connection_state)}
  {@const management = adminStatus(worker.admin_state)}
  {@const host = hostStatus(worker)}
  {@const osArch = formatWorkerOsArch(worker.os, worker.arch)}
  {@const online = worker.connection_state === 'online'}
  {@const telemetry = online ? worker.telemetry_summary : null}
  {@const gpu = worker.gpu_summary}
  {@const storage = worker.storage_summary}
  <article
    aria-label={name}
    class="relative min-w-0 border-t px-0.5 py-2 hover:bg-accent/40 @xl/route-page:px-1.5 @xl/route-page:py-4">
    <div class="flex items-start gap-2 @xl/route-page:items-center">
      <div
        class="flex min-w-0 flex-1 flex-col gap-1 @xl/route-page:flex-row @xl/route-page:items-center @xl/route-page:gap-3">
        <div class="flex min-w-0 flex-1 flex-wrap items-center gap-x-2 gap-y-1">
          <h3 class="min-w-0 font-medium">
            <a href={resolve(path)} class="after:absolute after:inset-0">{name}</a>
          </h3>
          <Badge variant="outline" class="h-auto max-w-full whitespace-normal">
            {workerDeploymentModeLabel(worker.deployment_mode)}
          </Badge>
        </div>
        <div class="flex min-w-0 flex-wrap items-center gap-x-3 gap-y-1 text-xs @xl/route-page:max-w-1/2">
          {#if worker.admin_state !== 'active' || showActiveStatus}
            <StatusIndicator compact tone={management.tone} label={management.label} />
          {/if}
          <StatusIndicator compact tone={connection.tone} label={connection.label} />
          {#if host}<StatusIndicator compact tone={host.tone} label={host.label} />{/if}
        </div>
      </div>
      <div class="relative shrink-0">{@render workerActions(worker)}</div>
    </div>
    {#if osArch || worker.worker_software_version || worker.tags.length}
      <div class="mt-1 flex flex-wrap gap-x-3 gap-y-1 text-xs text-muted-foreground">
        {#if osArch}<span class="font-technical">{osArch}</span>{/if}
        {#if worker.worker_software_version}<span class="font-technical">v{worker.worker_software_version}</span>{/if}
        {#if worker.tags.length}<span>{worker.tags.join(' · ')}</span>{/if}
      </div>
    {/if}
    {#if compute && (gpu || storage || (telemetry && telemetry.total_slots > 0))}
      <div
        class="mt-2 flex flex-wrap items-baseline gap-x-3 gap-y-1 font-technical text-xs text-muted-foreground tabular-nums">
        {#if gpu}
          <span class="font-sans text-sm font-medium text-foreground">
            {gpu.primary_name}{#if gpu.gpu_count > 1}
              ×{gpu.gpu_count}{/if}
          </span>
          <span>{formatAcceleratorBackend(gpu.backend)}</span>
          {#if telemetry}
            <span>
              {m.workers_overview_gpu_vram({
                used: formatBytes(gpu.used_vram_bytes),
                total: formatBytes(gpu.total_vram_bytes),
              })}
            </span>
          {:else}
            <span>{m.workers_telemetry_tooltip_vram()} {formatBytes(gpu.total_vram_bytes)}</span>
          {/if}
        {:else if storage}
          <span>{m.workers_cpu_only()}</span>
          {#if telemetry}
            <span>
              {m.workers_disk_free_compact({
                free: formatBytes(storage.runtime_root_available_bytes),
                total: formatBytes(storage.runtime_root_total_bytes),
              })}
            </span>
          {/if}
        {/if}
        {#if telemetry && telemetry.total_slots > 0}
          <span>{m.workers_slots_compact({ used: telemetry.used_slots, total: telemetry.total_slots })}</span>
        {/if}
      </div>
    {/if}
    {#if models || routes || (online && (worker.active_task_count > 0 || worker.active_download_count > 0))}
      <div
        class="metrics mt-2 flex flex-wrap gap-x-4 gap-y-1 border-t pt-1 text-xs text-muted-foreground tabular-nums @xl/route-page:grid @xl/route-page:grid-cols-2 @xl/route-page:border-0 @xl/route-page:pt-0">
        {#if models}
          <a href={resolve(`${path}?view=models`)}>
            {m.workers_column_models()} <span class="font-technical">{worker.installed_model_count}</span>
          </a>
        {/if}
        {#if routes}
          <a href={resolve(`${path}?view=routes`)}>
            {m.workers_column_routes()} <span class="font-technical">{worker.route_count}</span>
          </a>
        {/if}
        {#if online && worker.active_task_count > 0}
          <a class="text-foreground" href={resolve(`${path}?view=tasks`)}>
            {m.workers_active_tasks_compact({ count: worker.active_task_count })}
          </a>
        {/if}
        {#if online && worker.active_download_count > 0}
          <a class="text-brand" href={resolve(`${path}?view=models&tab=downloads`)}>
            {m.workers_active_downloads_compact({ count: worker.active_download_count })}
          </a>
        {/if}
      </div>
    {/if}
  </article>
{/snippet}

<RoutePage resource="list" empty={workersEmpty}>
  <PageHeader title={m.workers_title()} meta={pageMeta} actions={pageActions} />
  <WorkerSwitchVerification />

  <section class="route-section flex flex-col gap-4" aria-labelledby="workers-table-title">
    <h2 id="workers-table-title" class="sr-only">{m.workers_list_heading()}</h2>

    {#if workersQuery.isPending}
      <div class="workers-grid" aria-label={m.workers_loading()}>
        {#each Array(4) as _, index (index)}
          <div class="flex flex-col gap-3 border-t py-4">
            <Skeleton class="h-6 w-3/4" /><Skeleton class="h-4 w-1/2" />
          </div>
        {/each}
      </div>
    {:else if workersQuery.isError}
      <RequestFailure
        title={m.workers_load_failed()}
        message={localizeBackendErrorMessage(workersQuery.error)}
        retry={() => workersQuery.refetch()}
        retrying={workersQuery.isFetching} />
    {:else if workers.length === 0}
      <Empty.Root class="mx-auto my-auto w-full max-w-xl border-0 py-10">
        <Empty.Header>
          <Empty.Title>{m.workers_empty_title()}</Empty.Title>
          <Empty.Description>
            {desktopAvailable ? m.workers_desktop_empty_description() : m.workers_empty_description()}
          </Empty.Description>
        </Empty.Header>
        <Empty.Content class="w-full max-w-md gap-4">
          {#if showDesktopInlineProgress}
            {@render desktopInlineProgressBar()}
          {/if}
          <div class="flex flex-wrap items-center justify-center gap-2">
            {#if showDesktopEnableCta}
              <Button
                disabled={desktopHostAction !== null || Boolean(desktopOperationProgress)}
                onclick={() => void handleEnableLocalWorker()}>
                {#if desktopHostAction === 'enable'}
                  <Spinner data-icon="inline-start" />
                {:else}
                  <CpuIcon data-icon="inline-start" />
                {/if}
                {m.workers_desktop_enable_local()}
              </Button>
              <Button variant="outline" onclick={openCreateDialog}>
                <PlusIcon data-icon="inline-start" />{m.workers_add_remote()}
              </Button>
            {:else}
              <Button onclick={openCreateDialog}>
                <PlusIcon data-icon="inline-start" />{m.workers_add_remote()}
              </Button>
            {/if}
          </div>
        </Empty.Content>
      </Empty.Root>
    {:else}
      {#if showDesktopInlineProgress}
        {@render desktopInlineProgressBar()}
      {/if}

      <ResourceToolbar {search} {table} columns="grid" label={m.workers_table_search()} />
      <DataTable
        bind:this={table}
        data={search.rows}
        columns={workerColumns}
        labels={getDataTableLabels()}
        getRowId={getWorkerRowId}
        sortMode="multiple"
        stateKey="workers-data-table-v1">
        {#snippet collection(model: DataTableInstance<WorkerSummaryView>)}
          {@const rows = model.getCenterRows()}
          {#if rows.length}
            {@const compute = model.getColumn('compute')!.getIsVisible()}
            {@const models = model.getColumn('models')!.getIsVisible()}
            {@const routes = model.getColumn('routes')!.getIsVisible()}
            <div class="workers-grid">
              {#each rows as row (row.id)}
                {@render workerSection(row.original, compute, models, routes)}
              {/each}
            </div>
          {:else}
            <ResourceNoResults {search} />
          {/if}
        {/snippet}
      </DataTable>
    {/if}
  </section>
</RoutePage>

<WorkerCreateDialog
  bind:open={createOpen}
  quotaSwitchActionLabel={createQuotaSwitchLabel}
  onCreated={(created: CreateWorkerResponse) => {
    createQuotaSourceId = created.quota_warning?.active_online_worker.id
  }}
  quotaWarningCleared={createQuotaWarningCleared ||
    (createQuotaSourceId != null &&
      workers.some((row) => row.id === createQuotaSourceId && row.admin_state === 'disabled'))}
  onRequestQuotaSwitch={handleCreateQuotaSwitchRequest} />

<WorkerDownloadSettingsSheet bind:open={downloadSettingsOpen} />

<WorkerQuotaSwitchDialog
  bind:open={quotaSwitchOpen}
  targetWorker={quotaTargetWorker}
  currentOnlineWorker={quotaCurrentOnlineWorker}
  targetKind={quotaTargetKind}
  activateTarget={quotaActivateTarget}
  maxOnlineWorkers={quotaMaxOnlineWorkers}
  onSwitched={handleQuotaSwitched} />

<AlertDialog.Root bind:open={deleteConfirmOpen} pending={deleting}>
  <AlertDialog.Content>
    <AlertDialog.Header>
      <AlertDialog.Title>
        {m.workers_delete_confirm_title({ name: deleteTarget ? workerDisplayName(deleteTarget) : '' })}
      </AlertDialog.Title>
      <AlertDialog.Description>
        {m.workers_delete_confirm_description({ name: deleteTarget ? workerDisplayName(deleteTarget) : '' })}
      </AlertDialog.Description>
    </AlertDialog.Header>
    <AlertDialog.Footer>
      <AlertDialog.Cancel>{m.common_cancel()}</AlertDialog.Cancel>
      <AlertDialog.Action
        variant="destructive"
        disabled={!deleteTarget}
        onclick={() => deleteTarget && void executeDelete(deleteTarget)}>
        {m.workers_action_delete()}
      </AlertDialog.Action>
    </AlertDialog.Footer>
  </AlertDialog.Content>
</AlertDialog.Root>

<ResourceConflictDialog
  bind:open={conflictOpen}
  title={m.workers_delete_conflict_title({ name: conflictTarget ? workerDisplayName(conflictTarget) : '' })}
  description={m.workers_delete_conflict_description()}
  blockers={conflictBlockers}
  retrying={conflictRetrying}
  onRetry={conflictTarget ? () => executeDelete(conflictTarget!, true) : undefined} />

<style>
.workers-grid {
  display: grid;
  grid-template-columns: repeat(auto-fill, minmax(min(100%, 24rem), 1fr));
  column-gap: 2rem;
}
.metrics a {
  position: relative;
  width: fit-content;
  display: inline-flex;
  align-items: center;
  gap: 0.375rem;
}
.metrics a:hover {
  color: var(--foreground);
  text-decoration: underline;
}
</style>
