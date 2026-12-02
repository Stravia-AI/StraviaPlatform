<script lang="ts">
import * as m from '#lib/paraglide/messages.js'
import { goto } from '$app/navigation'
import { resolve } from '$app/paths'
import { page } from '$app/state'
import { createQuery, useQueryClient } from '@tanstack/svelte-query'
import ArrowLeftIcon from '@lucide/svelte/icons/arrow-left'
import KeyRoundIcon from '@lucide/svelte/icons/key-round'
import MoreHorizontalIcon from '@lucide/svelte/icons/more-horizontal'
import PauseIcon from '@lucide/svelte/icons/pause'
import PlayIcon from '@lucide/svelte/icons/play'
import type { Component } from 'svelte'
import { untrack } from 'svelte'
import { toast } from 'svelte-sonner'

import {
  admin,
  capabilitiesQueryOptions,
  isResourceConflictError,
  isWorkerQuotaExceededError,
} from '#lib/admin-client.js'
import { localizeBackendErrorMessage } from '#lib/backend-error.js'
import { ensureBuildExtensionsRegistered, type WorkerDetailTabContribution } from '#lib/extensions/index.js'
import { formatBytes } from '#lib/format.js'
import type { OnlineWorkerRef, ResourceBlocker, WorkerDetailView, WorkerSseEvent } from '#lib/types/worker.js'
import { patchComponentJobsFromSse, type LiveComponentJobState } from '#lib/worker-models-workspace.js'
import { subscribeWorkerEvents } from '#lib/workers-sse.js'
import {
  applyWorkerSseToDetail,
  formatWorkerOsArch,
  resolveWorkerStatus,
  workerDeploymentModeLabel,
  workerDisplayName,
} from '#lib/workers.js'
import ExtensionSlot from '#lib/components/extension-slot.svelte'
import PageHeader from '#lib/components/page-header.svelte'
import RequestFailure from '#lib/components/request-failure.svelte'
import ResourceConflictDialog from '#lib/components/ResourceConflictDialog.svelte'
import StatusIndicator from '#lib/components/status-indicator.svelte'
import TechnicalValue from '#lib/components/technical-value.svelte'
import WorkerComponentsSection from '#lib/components/workers/worker-components-section.svelte'
import WorkerModelsView from '#lib/components/workers/worker-models-view.svelte'
import WorkerOverviewView from '#lib/components/workers/worker-overview-view.svelte'
import WorkerQuotaSwitchDialog from '#lib/components/workers/worker-quota-switch-dialog.svelte'
import WorkerRoutesView from '#lib/components/workers/worker-routes-view.svelte'
import WorkerTasksView from '#lib/components/workers/worker-tasks-view.svelte'
import * as AlertDialog from '#lib/components/ui/alert-dialog/index.js'
import { Badge } from '#lib/components/ui/badge/index.js'
import { Button } from '#lib/components/ui/button/index.js'
import * as DropdownMenu from '#lib/components/ui/dropdown-menu/index.js'
import { Skeleton } from '#lib/components/ui/skeleton/index.js'
import { Spinner } from '#lib/components/ui/spinner/index.js'
import { tabsListVariants, tabsTriggerVariants } from '#lib/components/ui/tabs/index.js'

const BUILTIN_VIEWS = ['overview', 'models', 'routes', 'tasks'] as const
type BuiltinView = (typeof BUILTIN_VIEWS)[number]

const workerId = $derived(page.params.id ?? '')
const queryClient = useQueryClient()
const extensions = ensureBuildExtensionsRegistered()

const capabilitiesQuery = createQuery(() => capabilitiesQueryOptions())
const capabilities = $derived(capabilitiesQuery.data?.capabilities ?? [])

const workerQuery = createQuery(() => ({
  queryKey: ['worker', workerId],
  queryFn: () => admin.workers.get(workerId),
  enabled: Boolean(workerId),
}))

const routesQuery = createQuery(() => ({ queryKey: ['models'], queryFn: admin.models.list }))

const worker = $derived(workerQuery.data)
const status = $derived(worker ? resolveWorkerStatus(worker) : null)

const routeReferenceCount = $derived.by(() => {
  if (!worker) return 0
  if (!routesQuery.data) return worker.route_count
  return routesQuery.data.filter((route) =>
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

// Dynamic component loader for any `worker-detail:tabs` extension tab.
// eslint-disable-next-line @typescript-eslint/no-explicit-any
let loadedExtensionTab = $state<{ id: string; component: Component<any> } | null>(null)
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
let latestModelsEvent = $state<{ seq: number; event: WorkerSseEvent } | null>(null)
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
  latestModelsEvent = null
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
      if (event.type === 'component_job') {
        const patched = patchComponentJobsFromSse(liveComponentJobs, event.payload)
        liveComponentJobs = patched.jobs
        if (patched.finishedOutcome) {
          void queryClient.invalidateQueries({ queryKey: ['worker-components', id] })
          void queryClient.invalidateQueries({ queryKey: ['worker', id] })
        }
      }
      if (event.type === 'model_download' || event.type === 'worker_models_changed') {
        latestModelsEvent = { seq: (latestModelsEvent?.seq ?? 0) + 1, event }
      }
      if (event.type === 'worker_models_changed') {
        void queryClient.invalidateQueries({ queryKey: ['worker-models', id] })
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

const builtinTabs: Array<{ id: BuiltinView; label: () => string; count?: number }> = $derived([
  { id: 'overview', label: m.workers_tab_overview },
  { id: 'models', label: m.workers_tab_models, count: worker?.installed_model_count || undefined },
  { id: 'routes', label: m.workers_tab_routes, count: routeReferenceCount || undefined },
  { id: 'tasks', label: m.workers_tab_tasks, count: activeWorkCount || undefined },
])

// ── Header Lifecycle Actions ──

let acting = $state(false)
let issueTokenSignal = $state(0)
let rotateSignal = $state(0)

let revokeConfirmOpen = $state(false)
let revoking = $state(false)

let deleteConfirmOpen = $state(false)
let deleting = $state(false)

let conflictOpen = $state(false)
let conflictBlockers = $state<ResourceBlocker[]>([])
let conflictRetrying = $state(false)

let quotaSwitchOpen = $state(false)
let quotaTargetWorker = $state<OnlineWorkerRef | null>(null)
let quotaCurrentOnlineWorker = $state<OnlineWorkerRef | null>(null)
let quotaMaxOnlineWorkers = $state(1)

const isRemote = $derived(worker?.deployment_mode === 'remote')
const isOnline = $derived(worker?.connection_state === 'online')
const isRevoked = $derived(worker?.admin_state === 'revoked')
const primaryActionKind = $derived.by((): 'enroll' | 'drain' | 'activate' | null => {
  if (!worker || worker.admin_state === 'revoked') return null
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

async function triggerIssueToken(): Promise<void> {
  if (activeView !== 'overview') {
    await goto(resolve(`workers/${encodeURIComponent(workerId)}?view=overview`), { replaceState: false })
  }
  issueTokenSignal += 1
}

async function triggerRotateCredentials(): Promise<void> {
  if (activeView !== 'overview') {
    await goto(resolve(`workers/${encodeURIComponent(workerId)}?view=overview`), { replaceState: false })
  }
  rotateSignal += 1
}

async function handleDrain(): Promise<void> {
  if (!worker || acting) return
  acting = true
  try {
    const updated = await admin.workers.drain(worker.id)
    queryClient.setQueryData(['worker', worker.id], updated)
    await queryClient.invalidateQueries({ queryKey: ['workers'] })
    toast.success(m.workers_action_drained({ name: workerDisplayName(worker) }))
  } catch (error) {
    toast.error(localizeBackendErrorMessage(error))
  } finally {
    acting = false
  }
}

async function handleActivate(): Promise<void> {
  if (!worker || acting) return
  acting = true
  try {
    const updated = await admin.workers.activate(worker.id)
    queryClient.setQueryData(['worker', worker.id], updated)
    await queryClient.invalidateQueries({ queryKey: ['workers'] })
    toast.success(m.workers_action_activated({ name: workerDisplayName(worker) }))
  } catch (error) {
    if (isWorkerQuotaExceededError(error)) {
      quotaTargetWorker = { id: worker.id, name: workerDisplayName(worker) }
      quotaCurrentOnlineWorker = error.currentOnlineWorker
      quotaMaxOnlineWorkers = error.maxOnlineWorkers
      quotaSwitchOpen = true
    } else {
      toast.error(localizeBackendErrorMessage(error))
    }
  } finally {
    acting = false
  }
}

async function handleDisable(): Promise<void> {
  if (!worker || acting) return
  acting = true
  try {
    const updated = await admin.workers.disable(worker.id)
    queryClient.setQueryData(['worker', worker.id], updated)
    await queryClient.invalidateQueries({ queryKey: ['workers'] })
    toast.success(m.workers_action_disabled({ name: workerDisplayName(worker) }))
  } catch (error) {
    toast.error(localizeBackendErrorMessage(error))
  } finally {
    acting = false
  }
}

async function handleRevoke(): Promise<void> {
  if (!worker || revoking) return
  revoking = true
  try {
    const updated = await admin.workers.revoke(worker.id)
    queryClient.setQueryData(['worker', worker.id], updated)
    await Promise.all([
      queryClient.invalidateQueries({ queryKey: ['workers'] }),
      queryClient.invalidateQueries({ queryKey: ['worker-enrollment-tokens', worker.id] }),
    ])
    revokeConfirmOpen = false
    toast.success(m.workers_action_revoked({ name: workerDisplayName(worker) }))
  } catch (error) {
    toast.error(localizeBackendErrorMessage(error))
  } finally {
    revoking = false
  }
}

async function executeDelete(fromConflictRetry = false): Promise<void> {
  if (!worker || deleting || conflictRetrying) return
  if (fromConflictRetry) conflictRetrying = true
  else deleting = true
  try {
    await admin.workers.delete(worker.id)
    await Promise.all([
      queryClient.invalidateQueries({ queryKey: ['workers'] }),
      queryClient.invalidateQueries({ queryKey: ['models'] }),
    ])
    toast.success(m.workers_action_deleted({ name: workerDisplayName(worker) }))
    deleteConfirmOpen = false
    conflictOpen = false
    await goto(resolve('/workers'))
  } catch (error) {
    if (isResourceConflictError(error)) {
      deleteConfirmOpen = false
      conflictBlockers = error.blockers
      conflictOpen = true
    } else {
      toast.error(localizeBackendErrorMessage(error))
    }
  } finally {
    deleting = false
    conflictRetrying = false
  }
}
</script>

<svelte:head>
  <title>{worker ? workerDisplayName(worker) : m.workers_detail_title()} · Stravia</title>
</svelte:head>

{#if workerQuery.isPending}
  <div class="grid min-h-72 place-items-center"><Spinner /></div>
{:else if workerQuery.isError && !worker}
  <div class="route-page">
    <PageHeader title={m.workers_detail_title()} />
    <RequestFailure
      title={m.workers_detail_load_failed()}
      message={localizeBackendErrorMessage(workerQuery.error)}
      retry={() => workerQuery.refetch()}
      retrying={workerQuery.isFetching} />
    <Button href={resolve('/workers')} variant="outline" class="self-start">
      <ArrowLeftIcon data-icon="inline-start" />{m.workers_back_to_list()}
    </Button>
  </div>
{:else if !worker}
  <div class="route-page">
    <PageHeader title={m.workers_not_found()} />
    <Button href={resolve('/workers')} variant="outline" class="self-start">
      <ArrowLeftIcon data-icon="inline-start" />{m.workers_back_to_list()}
    </Button>
  </div>
{:else}
  <div class="route-page">
    <PageHeader title={workerDisplayName(worker)}>
      {#snippet meta()}
        <div class="flex flex-wrap items-center gap-2">
          <Badge variant="outline" class="text-xs font-normal">
            {workerDeploymentModeLabel(worker.deployment_mode)}
          </Badge>
          {#if status}
            <StatusIndicator compact tone={status.tone} label={status.label} />
          {/if}
          {#if sseEverConnected && !sseConnected}
            <StatusIndicator compact tone="warning" label={m.workers_sse_reconnecting()} />
          {/if}
          {#if hardwareSummaryText}
            <span class="font-technical text-xs text-muted-foreground">{hardwareSummaryText}</span>
          {/if}
          {#if worker.name.trim() && worker.name.trim() !== worker.id}
            <TechnicalValue value={worker.id} copyable class="text-muted-foreground" />
          {/if}
        </div>
      {/snippet}

      {#snippet actions()}
        {#if primaryActionKind === 'enroll'}
          <Button onclick={() => void triggerIssueToken()}>
            <KeyRoundIcon data-icon="inline-start" />{m.workers_action_issue_enrollment()}
          </Button>
        {:else if primaryActionKind === 'drain'}
          <Button variant="outline" disabled={acting} onclick={() => void handleDrain()}>
            {#if acting}
              <Spinner data-icon="inline-start" />
            {:else}
              <PauseIcon data-icon="inline-start" />
            {/if}
            {m.workers_action_drain()}
          </Button>
        {:else if primaryActionKind === 'activate'}
          <Button disabled={acting} onclick={() => void handleActivate()}>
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
              {#if isRemote && !isRevoked && primaryActionKind !== 'enroll'}
                <DropdownMenu.Item onSelect={() => void triggerIssueToken()}>
                  {m.workers_action_issue_enrollment()}
                </DropdownMenu.Item>
              {/if}
              {#if isOnline && !isRevoked}
                <DropdownMenu.Item onSelect={() => void triggerRotateCredentials()}>
                  {m.workers_rotate_credentials()}
                </DropdownMenu.Item>
              {/if}
              {#if worker.admin_state !== 'disabled' && !isRevoked}
                <DropdownMenu.Item disabled={acting} onSelect={() => void handleDisable()}>
                  {m.workers_action_disable()}
                </DropdownMenu.Item>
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

    <div class="flex flex-wrap items-center gap-3">
      <nav class={tabsListVariants()} data-variant="default" aria-label={m.workers_detail_title()}>
        {#each builtinTabs as item (item.id)}
          <a
            class={tabsTriggerVariants()}
            data-state={activeView === item.id ? 'active' : 'inactive'}
            aria-current={activeView === item.id ? 'page' : undefined}
            href={resolve(`workers/${encodeURIComponent(workerId)}?view=${encodeURIComponent(item.id)}`)}>
            {item.label()}
            {#if item.count}<Badge variant="secondary" class="font-technical tabular-nums">{item.count}</Badge>{/if}
          </a>
        {/each}
        {#each extensionTabs as extTab (extTab.id)}
          {@const extBadge = extTab.badge?.(worker)}
          <a
            class={tabsTriggerVariants()}
            data-state={activeView === extTab.view ? 'active' : 'inactive'}
            aria-current={activeView === extTab.view ? 'page' : undefined}
            href={resolve(`workers/${encodeURIComponent(workerId)}?view=${encodeURIComponent(extTab.view)}`)}>
            {extTab.label()}
            {#if extBadge != null && extBadge !== ''}
              <Badge variant="secondary" class="font-technical tabular-nums">{extBadge}</Badge>
            {/if}
          </a>
        {/each}
      </nav>
      <ExtensionSlot slot="worker-detail:tabs" {capabilities} props={{ worker, capabilities }} />
    </div>

    {#key worker.id}
      {#if activeView === 'overview'}
        <WorkerOverviewView
          {worker}
          {issueTokenSignal}
          {rotateSignal}
          onUpdated={(saved: WorkerDetailView) => queryClient.setQueryData(['worker', saved.id], saved)}>
          {#snippet componentsSection(w)}
            <WorkerComponentsSection
              worker={w}
              liveJobs={liveComponentJobs}
              onDismissLiveJob={dismissLiveComponentJob} />
          {/snippet}
        </WorkerOverviewView>
      {:else if activeView === 'models'}
        <WorkerModelsView {worker} latestEvent={latestModelsEvent} />
      {:else if activeView === 'routes'}
        <WorkerRoutesView {worker} />
      {:else if activeView === 'tasks'}
        <WorkerTasksView {worker} refreshSignal={tasksRefreshSignal} />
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
  </div>

  <WorkerQuotaSwitchDialog
    bind:open={quotaSwitchOpen}
    targetWorker={quotaTargetWorker}
    currentOnlineWorker={quotaCurrentOnlineWorker}
    maxOnlineWorkers={quotaMaxOnlineWorkers} />

  <!-- Revoke Worker AlertDialog -->
  <AlertDialog.Root
    open={revokeConfirmOpen}
    onOpenChange={(nextOpen: boolean) => {
      if (!revoking) revokeConfirmOpen = nextOpen
    }}>
    <AlertDialog.Content>
      <AlertDialog.Header>
        <AlertDialog.Title>{m.workers_revoke_confirm_title({ name: workerDisplayName(worker) })}</AlertDialog.Title>
        <AlertDialog.Description>
          {m.workers_revoke_confirm_description({ name: workerDisplayName(worker) })}
        </AlertDialog.Description>
      </AlertDialog.Header>
      <AlertDialog.Footer>
        <AlertDialog.Cancel disabled={revoking}>{m.common_cancel()}</AlertDialog.Cancel>
        <AlertDialog.Action variant="destructive" disabled={revoking} onclick={() => void handleRevoke()}>
          {#if revoking}<Spinner data-icon="inline-start" />{/if}
          {m.workers_action_revoke()}
        </AlertDialog.Action>
      </AlertDialog.Footer>
    </AlertDialog.Content>
  </AlertDialog.Root>

  <!-- Delete Worker AlertDialog -->
  <AlertDialog.Root
    open={deleteConfirmOpen}
    onOpenChange={(nextOpen: boolean) => {
      if (!deleting) deleteConfirmOpen = nextOpen
    }}>
    <AlertDialog.Content>
      <AlertDialog.Header>
        <AlertDialog.Title>{m.workers_delete_confirm_title({ name: workerDisplayName(worker) })}</AlertDialog.Title>
        <AlertDialog.Description>
          {m.workers_delete_confirm_description({ name: workerDisplayName(worker) })}
        </AlertDialog.Description>
      </AlertDialog.Header>
      <AlertDialog.Footer>
        <AlertDialog.Cancel disabled={deleting}>{m.common_cancel()}</AlertDialog.Cancel>
        <AlertDialog.Action variant="destructive" disabled={deleting} onclick={() => void executeDelete(false)}>
          {#if deleting}<Spinner data-icon="inline-start" />{/if}
          {m.workers_action_delete()}
        </AlertDialog.Action>
      </AlertDialog.Footer>
    </AlertDialog.Content>
  </AlertDialog.Root>

  <!-- Shared Ticket 14 ResourceConflictDialog on 409 resource_in_use -->
  <ResourceConflictDialog
    bind:open={conflictOpen}
    title={m.workers_delete_conflict_title({ name: workerDisplayName(worker) })}
    description={m.workers_delete_conflict_description()}
    blockers={conflictBlockers}
    retrying={conflictRetrying}
    onRetry={() => executeDelete(true)} />
{/if}
