<script lang="ts">
import * as m from '#lib/paraglide/messages.js'
import { goto } from '$app/navigation'
import { resolve } from '$app/paths'
import { createQuery, useQueryClient } from '@tanstack/svelte-query'
import { renderSnippet } from '@tanstack/svelte-table'
import MoreHorizontalIcon from '@lucide/svelte/icons/more-horizontal'
import PlusIcon from '@lucide/svelte/icons/plus'
import SearchIcon from '@lucide/svelte/icons/search'
import SlidersHorizontalIcon from '@lucide/svelte/icons/sliders-horizontal'
import { toast } from 'svelte-sonner'

import { admin, isResourceConflictError, isWorkerQuotaExceededError } from '#lib/admin-client.js'
import { localizeBackendErrorMessage } from '#lib/backend-error.js'
import { getDataTableLabels } from '#lib/data-table-labels.js'
import { formatBytes } from '#lib/format.js'
import type { OnlineWorkerRef, ResourceBlocker, WorkerSummaryView } from '#lib/types/worker.js'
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
import PageHeader from '#lib/components/page-header.svelte'
import RequestFailure from '#lib/components/request-failure.svelte'
import ResourceConflictDialog from '#lib/components/ResourceConflictDialog.svelte'
import StatusIndicator from '#lib/components/status-indicator.svelte'
import WorkerCreateDialog from '#lib/components/workers/worker-create-dialog.svelte'
import WorkerDownloadSettingsSheet from '#lib/components/workers/worker-download-settings-sheet.svelte'
import WorkerQuotaSwitchDialog from '#lib/components/workers/worker-quota-switch-dialog.svelte'
import * as AlertDialog from '#lib/components/ui/alert-dialog/index.js'
import { Badge } from '#lib/components/ui/badge/index.js'
import { Button } from '#lib/components/ui/button/index.js'
import {
  DataTable,
  createDataTableColumnHelper,
  type DataTableCellContext,
  type DataTableRowPointerEvent,
} from '#lib/components/ui/data-table/index.js'
import * as DropdownMenu from '#lib/components/ui/dropdown-menu/index.js'
import * as Empty from '#lib/components/ui/empty/index.js'
import * as InputGroup from '#lib/components/ui/input-group/index.js'
import { Skeleton } from '#lib/components/ui/skeleton/index.js'
import { Spinner } from '#lib/components/ui/spinner/index.js'

const queryClient = useQueryClient()
const workersQuery = createQuery(() => ({ queryKey: ['workers'], queryFn: admin.workers.list }))

let createOpen = $state(false)
let downloadSettingsOpen = $state(false)
let query = $state('')
let actingWorkerId = $state<string>()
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
let quotaCurrentOnlineWorker = $state<OnlineWorkerRef | null>(null)
let quotaMaxOnlineWorkers = $state(1)

const workers = $derived(workersQuery.data ?? [])
const workersEmpty = $derived(!workersQuery.isPending && !workersQuery.isError && workers.length === 0)
const normalizedQuery = $derived(query.trim().toLocaleLowerCase())
const visibleWorkers = $derived(
  normalizedQuery ? workers.filter((worker) => workerSearchText(worker).includes(normalizedQuery)) : workers,
)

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

const columnHelper = createDataTableColumnHelper<WorkerSummaryView>()
const workerColumns = columnHelper.columns([
  columnHelper.accessor((row) => workerDisplayName(row), {
    id: 'name',
    header: () => m.workers_column_node(),
    cell: (context) => renderSnippet(workerIdentityCell, context),
    meta: { label: () => m.workers_column_node(), width: 'fill' },
    size: 260,
  }),
  columnHelper.accessor((row) => workerStatusSortOrder(row), {
    id: 'status',
    header: () => m.common_status(),
    cell: (context) => renderSnippet(workerStatusCell, context),
    meta: { label: () => m.common_status(), width: 'compact' },
    size: 140,
  }),
  columnHelper.accessor((row) => row.gpu_summary?.total_vram_bytes ?? -1, {
    id: 'compute',
    header: () => m.workers_column_compute(),
    cell: (context) => renderSnippet(workerComputeCell, context),
    meta: { label: () => m.workers_column_compute(), width: 'fill' },
    size: 240,
  }),
  columnHelper.accessor((row) => row.installed_model_count, {
    id: 'models',
    header: () => m.workers_column_models(),
    cell: (context) => renderSnippet(workerModelsCell, context),
    meta: { label: () => m.workers_column_models(), align: 'end', width: 'compact' },
    size: 96,
  }),
  columnHelper.accessor((row) => row.route_count, {
    id: 'routes',
    header: () => m.workers_column_routes(),
    cell: (context) => renderSnippet(workerRoutesCell, context),
    meta: { label: () => m.workers_column_routes(), align: 'end', width: 'compact' },
    size: 96,
  }),
  columnHelper.display({
    id: 'actions',
    header: () => m.common_actions(),
    cell: (context) => renderSnippet(workerActionsCell, context),
    enableHiding: false,
    enableSorting: false,
    meta: { label: () => m.common_actions(), align: 'end', exportable: false, width: 'compact' },
    size: 80,
  }),
])

const workerTableLabels = $derived({
  ...getDataTableLabels(),
  search: m.workers_table_search(),
  noResults: m.workers_table_no_results(),
})

function getWorkerRowId(row: WorkerSummaryView): string {
  return row.id
}

function handleRowClick({ event, original }: DataTableRowPointerEvent<WorkerSummaryView>): void {
  if (event.target instanceof Element && event.target.closest('a, button, [role="button"]')) return
  void goto(resolve('/workers/[id]', { id: original.id }))
}

async function handleDrain(worker: WorkerSummaryView): Promise<void> {
  if (actingWorkerId) return
  actingWorkerId = worker.id
  try {
    await admin.workers.drain(worker.id)
    await queryClient.invalidateQueries({ queryKey: ['workers'] })
    toast.success(m.workers_action_drained({ name: workerDisplayName(worker) }))
  } catch (error) {
    toast.error(localizeBackendErrorMessage(error))
  } finally {
    actingWorkerId = undefined
  }
}

async function handleActivate(worker: WorkerSummaryView): Promise<void> {
  if (actingWorkerId) return
  actingWorkerId = worker.id
  try {
    await admin.workers.activate(worker.id)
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
    actingWorkerId = undefined
  }
}

async function handleDisable(worker: WorkerSummaryView): Promise<void> {
  if (actingWorkerId) return
  actingWorkerId = worker.id
  try {
    await admin.workers.disable(worker.id)
    await queryClient.invalidateQueries({ queryKey: ['workers'] })
    toast.success(m.workers_action_disabled({ name: workerDisplayName(worker) }))
  } catch (error) {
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
  if (deleting || conflictRetrying) return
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
  {#if workers.length > 0}
    <Button onclick={() => (createOpen = true)}>
      <PlusIcon data-icon="inline-start" />{m.workers_add_remote()}
    </Button>
  {/if}
{/snippet}

{#snippet workerComputeReadout(worker: WorkerSummaryView)}
  {@const gpu = worker.gpu_summary}
  {@const telemetry = worker.telemetry_summary}
  {@const storage = worker.storage_summary}
  <div class="flex min-w-0 flex-col gap-0.5">
    {#if gpu}
      <div class="flex flex-wrap items-center gap-x-1.5 gap-y-0.5">
        <span class="truncate text-sm font-medium" title={gpu.primary_name}>
          {gpu.primary_name}{#if gpu.gpu_count > 1}
            ×{gpu.gpu_count}{/if}
        </span>
        <span class="font-technical text-[11px] text-muted-foreground">
          {formatAcceleratorBackend(gpu.backend)}
        </span>
      </div>
      <div
        class="flex flex-wrap items-center gap-x-2.5 gap-y-0.5 font-technical text-xs text-muted-foreground tabular-nums">
        <span>{formatBytes(gpu.used_vram_bytes)} / {formatBytes(gpu.total_vram_bytes)}</span>
        {#if telemetry && telemetry.total_slots > 0}
          <span>{m.workers_slots_compact({ used: telemetry.used_slots, total: telemetry.total_slots })}</span>
        {/if}
        {#if worker.active_task_count > 0}
          <span class="text-foreground">{m.workers_active_tasks_compact({ count: worker.active_task_count })}</span>
        {/if}
        {#if worker.active_download_count > 0}
          <span class="text-primary">
            {m.workers_active_downloads_compact({ count: worker.active_download_count })}
          </span>
        {/if}
      </div>
    {:else if worker.os || worker.arch || storage || telemetry}
      <div class="flex flex-wrap items-center gap-x-1.5 gap-y-0.5">
        <span class="text-sm font-medium">{m.workers_cpu_only()}</span>
        {#if storage}
          <span class="font-technical text-xs text-muted-foreground tabular-nums">
            {m.workers_disk_free_compact({
              free: formatBytes(storage.runtime_root_available_bytes),
              total: formatBytes(storage.runtime_root_total_bytes),
            })}
          </span>
        {/if}
      </div>
      {#if (telemetry && telemetry.total_slots > 0) || worker.active_task_count > 0 || worker.active_download_count > 0}
        <div
          class="flex flex-wrap items-center gap-x-2.5 gap-y-0.5 font-technical text-xs text-muted-foreground tabular-nums">
          {#if telemetry && telemetry.total_slots > 0}
            <span>{m.workers_slots_compact({ used: telemetry.used_slots, total: telemetry.total_slots })}</span>
          {/if}
          {#if worker.active_task_count > 0}
            <span class="text-foreground">{m.workers_active_tasks_compact({ count: worker.active_task_count })}</span>
          {/if}
          {#if worker.active_download_count > 0}
            <span class="text-primary">
              {m.workers_active_downloads_compact({ count: worker.active_download_count })}
            </span>
          {/if}
        </div>
      {/if}
    {:else}
      <span class="text-muted-foreground">—</span>
    {/if}
  </div>
{/snippet}

{#snippet workerActions(worker: WorkerSummaryView)}
  {@const isBusy = actingWorkerId === worker.id}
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
    <DropdownMenu.Content class="w-48" align="end">
      <DropdownMenu.Group>
        <DropdownMenu.Item onSelect={() => void goto(resolve('/workers/[id]', { id: worker.id }))}>
          {m.workers_open_details()}
        </DropdownMenu.Item>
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
      </DropdownMenu.Group>
      <DropdownMenu.Separator />
      <DropdownMenu.Group>
        <DropdownMenu.Item variant="destructive" disabled={deleting || isBusy} onSelect={() => askDelete(worker)}>
          {m.workers_action_delete()}
        </DropdownMenu.Item>
      </DropdownMenu.Group>
    </DropdownMenu.Content>
  </DropdownMenu.Root>
{/snippet}

{#snippet workerIdentityCell(context: DataTableCellContext<WorkerSummaryView>)}
  {@const worker = context.row.original}
  {@const osArch = formatWorkerOsArch(worker.os, worker.arch)}
  <div class="flex min-w-0 flex-col gap-0.5">
    <div class="flex min-w-0 items-center gap-2">
      <span class="truncate font-medium" title={workerDisplayName(worker)}>{workerDisplayName(worker)}</span>
      <Badge variant="outline" class="shrink-0 text-[11px] font-normal">
        {workerDeploymentModeLabel(worker.deployment_mode)}
      </Badge>
    </div>
    {#if osArch || worker.worker_software_version}
      <div class="flex flex-wrap items-center gap-x-2 font-technical text-xs text-muted-foreground">
        {#if osArch}<span>{osArch}</span>{/if}
        {#if worker.worker_software_version}<span>v{worker.worker_software_version}</span>{/if}
      </div>
    {/if}
  </div>
{/snippet}

{#snippet workerStatusCell(context: DataTableCellContext<WorkerSummaryView>)}
  {@const status = resolveWorkerStatus(context.row.original)}
  <StatusIndicator compact tone={status.tone} label={status.label} />
{/snippet}

{#snippet workerComputeCell(context: DataTableCellContext<WorkerSummaryView>)}
  {@render workerComputeReadout(context.row.original)}
{/snippet}

{#snippet workerModelsCell(context: DataTableCellContext<WorkerSummaryView>)}
  {@const worker = context.row.original}
  {#if worker.installed_model_count === 0}
    <span class="font-technical text-muted-foreground tabular-nums">0</span>
  {:else}
    <a
      class="font-technical tabular-nums hover:underline"
      href={resolve(`workers/${encodeURIComponent(worker.id)}?view=models`)}>
      {worker.installed_model_count}
    </a>
  {/if}
{/snippet}

{#snippet workerRoutesCell(context: DataTableCellContext<WorkerSummaryView>)}
  {@const worker = context.row.original}
  {#if worker.route_count === 0}
    <span class="font-technical text-muted-foreground tabular-nums">0</span>
  {:else}
    <a
      class="font-technical tabular-nums hover:underline"
      href={resolve(`workers/${encodeURIComponent(worker.id)}?view=routes`)}>
      {worker.route_count}
    </a>
  {/if}
{/snippet}

{#snippet workerActionsCell(context: DataTableCellContext<WorkerSummaryView>)}
  <div class="flex justify-end">
    {@render workerActions(context.row.original)}
  </div>
{/snippet}

<div class={['route-page', workersEmpty ? 'route-page-empty' : 'workers-page']}>
  <PageHeader title={m.workers_title()} meta={pageMeta} actions={pageActions} />

  <section class={['route-section', !workersEmpty && 'workers-workspace']} aria-labelledby="workers-table-title">
    <h2 id="workers-table-title" class="sr-only">{m.workers_list_heading()}</h2>

    {#if workersQuery.isPending}
      <div class="flex flex-col border-y" aria-label={m.workers_loading()}>
        {#each Array(4) as _, index (index)}
          <div class="grid grid-cols-[2fr_1fr_2fr_1fr] gap-4 border-b p-3 last:border-b-0">
            <Skeleton class="h-6" /><Skeleton class="h-6" /><Skeleton class="h-6" /><Skeleton class="h-6" />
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
          <Empty.Description>{m.workers_empty_description()}</Empty.Description>
        </Empty.Header>
        <Empty.Content>
          <Button onclick={() => (createOpen = true)}>
            <PlusIcon data-icon="inline-start" />{m.workers_add_remote()}
          </Button>
        </Empty.Content>
      </Empty.Root>
    {:else}
      <div class="route-desktop-table min-h-0 flex-1">
        <DataTable
          workbench
          data={workers}
          columns={workerColumns}
          labels={workerTableLabels}
          getRowId={getWorkerRowId}
          ariaLabel={m.workers_table_aria_label()}
          globalFilterEnabled
          bind:globalFilter={query}
          globalFilterText={workerSearchText}
          globalFilterPlaceholder={m.workers_table_search()}
          columnToggle
          stripedRows
          stickyHeader
          sortMode="multiple"
          resizableColumns
          reorderableColumns
          stateKey="workers-data-table-v1"
          onRowClick={handleRowClick} />
      </div>

      <div class="route-mobile-list">
        <div class="mb-3">
          <InputGroup.Root class="w-full min-w-0">
            <InputGroup.Input
              bind:value={query}
              aria-label={m.workers_table_search()}
              placeholder={m.workers_table_search()} />
            <InputGroup.Addon><SearchIcon /></InputGroup.Addon>
          </InputGroup.Root>
        </div>

        {#if visibleWorkers.length === 0}
          <p class="py-6 text-center text-sm text-muted-foreground" role="status">{m.workers_table_no_results()}</p>
        {/if}

        {#each visibleWorkers as worker (worker.id)}
          {@const status = resolveWorkerStatus(worker)}
          {@const osArch = formatWorkerOsArch(worker.os, worker.arch)}
          <div class="route-mobile-row">
            <div class="min-w-0">
              <div class="flex flex-wrap items-center gap-2">
                <a class="truncate font-medium hover:underline" href={resolve('/workers/[id]', { id: worker.id })}>
                  {workerDisplayName(worker)}
                </a>
                <Badge variant="outline" class="text-[11px] font-normal">
                  {workerDeploymentModeLabel(worker.deployment_mode)}
                </Badge>
              </div>
              <div class="mt-1 flex flex-wrap items-center gap-x-2.5 gap-y-1">
                <StatusIndicator compact tone={status.tone} label={status.label} />
                {#if osArch}
                  <span class="font-technical text-xs text-muted-foreground">{osArch}</span>
                {/if}
              </div>
              <div class="mt-2">
                {@render workerComputeReadout(worker)}
              </div>
              <dl class="mt-2 flex flex-wrap gap-x-4 gap-y-1.5 text-xs">
                <div class="flex items-center gap-1.5">
                  <dt class="text-muted-foreground">{m.workers_column_models()}</dt>
                  <dd class="font-technical tabular-nums">{worker.installed_model_count}</dd>
                </div>
                <div class="flex items-center gap-1.5">
                  <dt class="text-muted-foreground">{m.workers_column_routes()}</dt>
                  <dd class="font-technical tabular-nums">{worker.route_count}</dd>
                </div>
              </dl>
            </div>
            <div class="flex items-start gap-1">
              <Button variant="ghost" size="sm" href={resolve('/workers/[id]', { id: worker.id })}>
                {m.workers_open_short()}
              </Button>
              {@render workerActions(worker)}
            </div>
          </div>
        {/each}
      </div>
    {/if}
  </section>
</div>

<WorkerCreateDialog bind:open={createOpen} />

<WorkerDownloadSettingsSheet bind:open={downloadSettingsOpen} />

<WorkerQuotaSwitchDialog
  bind:open={quotaSwitchOpen}
  targetWorker={quotaTargetWorker}
  currentOnlineWorker={quotaCurrentOnlineWorker}
  maxOnlineWorkers={quotaMaxOnlineWorkers} />

<AlertDialog.Root
  open={deleteConfirmOpen}
  onOpenChange={(nextOpen: boolean) => {
    if (!deleting) deleteConfirmOpen = nextOpen
  }}>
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
      <AlertDialog.Cancel disabled={deleting}>{m.common_cancel()}</AlertDialog.Cancel>
      <AlertDialog.Action
        variant="destructive"
        disabled={deleting || !deleteTarget}
        onclick={() => deleteTarget && void executeDelete(deleteTarget)}>
        {#if deleting}<Spinner data-icon="inline-start" />{/if}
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
@media (min-width: 768px) {
  .workers-page {
    min-height: 0;
    height: calc(100svh - 4.75rem);
    overflow: hidden;
  }

  .workers-workspace {
    display: flex;
    min-height: 0;
    flex: 1;
    flex-direction: column;
  }
}
</style>
