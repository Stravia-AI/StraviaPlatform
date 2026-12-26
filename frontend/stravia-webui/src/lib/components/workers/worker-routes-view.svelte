<script lang="ts">
import { projectSnapshotStale } from '#lib/project-commit.js'
import * as m from '#lib/paraglide/messages.js'
import { resolve } from '$app/paths'
import { createQuery, useQueryClient } from '@tanstack/svelte-query'
import PlusIcon from '@lucide/svelte/icons/plus'
import UnlinkIcon from '@lucide/svelte/icons/unlink'
import { toast } from 'svelte-sonner'

import { admin, commitRoute, isResourceConflictError } from '#lib/admin-client.js'
import { localizeBackendErrorMessage } from '#lib/backend-error.js'
import { effectiveModelDisplayName, logicalModelSecondaryId, routePurposeLabels } from '#lib/logical-model.js'
import { isTextPurpose } from '#lib/worker-text.js'
import type { Route, WorkerTarget, WorkerTargetRuntimeStatus } from '#lib/types/route.js'
import type { ResourceBlocker, WorkerDetailView } from '#lib/types/worker.js'
import RequestFailure from '#lib/components/request-failure.svelte'
import ResourceConflictDialog from '#lib/components/ResourceConflictDialog.svelte'
import StatusIndicator from '#lib/components/status-indicator.svelte'
import WorkerBindRouteDialog from './worker-bind-route-dialog.svelte'
import * as AlertDialog from '#lib/components/ui/alert-dialog/index.js'
import { Badge } from '#lib/components/ui/badge/index.js'
import { Button } from '#lib/components/ui/button/index.js'
import { Spinner } from '#lib/components/ui/spinner/index.js'

interface Props {
  worker: WorkerDetailView
}

let { worker }: Props = $props()

const queryClient = useQueryClient()

const routesQuery = createQuery(() => ({ queryKey: ['models'], queryFn: admin.models.list }))
const stale = $derived(!routesQuery.isSuccess || projectSnapshotStale(queryClient, ['models'], routesQuery))

interface RouteReference {
  route: Route
  target: WorkerTarget
}

const routeReferences = $derived<RouteReference[]>(
  (routesQuery.data ?? []).flatMap((route) =>
    route.targets
      .filter((target): target is WorkerTarget => target.backend_kind === 'worker' && target.worker_id === worker.id)
      .map((target) => ({ route, target })),
  ),
)

const referencedRouteIds = $derived([...new Set(routeReferences.map((ref) => ref.route.model_id))].sort())

const targetStatusesQuery = createQuery(() => ({
  queryKey: ['worker-route-target-statuses', worker.id, referencedRouteIds],
  queryFn: async () => {
    const entries = await Promise.all(
      referencedRouteIds.map(async (routeModelId) => {
        try {
          const statuses = await admin.models.targetStatuses(routeModelId)
          return [routeModelId, statuses] as const
        } catch {
          return [routeModelId, []] as const
        }
      }),
    )
    const byTargetId: Record<string, WorkerTargetRuntimeStatus> = {}
    for (const [, statuses] of entries) {
      for (const status of statuses) {
        if (status.backend_kind === 'worker') {
          byTargetId[status.target_id] = status
        }
      }
    }
    return byTargetId
  },
  enabled: referencedRouteIds.length > 0,
  refetchInterval: 15_000,
}))

function targetStatusPresentation(status: WorkerTargetRuntimeStatus | undefined): {
  tone: 'healthy' | 'warning' | 'error' | 'neutral'
  label: string
} {
  if (!status) {
    return {
      tone: worker.connection_state === 'online' ? 'neutral' : 'warning',
      label:
        worker.connection_state === 'online'
          ? m.workers_route_status_unknown()
          : m.model_editor_target_status_worker_offline(),
    }
  }
  if (!status.worker_online) {
    return { tone: 'warning', label: m.model_editor_target_status_worker_offline() }
  }
  if (!status.model_ready) {
    return { tone: 'warning', label: m.model_editor_target_status_worker_model_unavailable() }
  }
  if (status.state === 'cooling_down') {
    return { tone: 'error', label: m.workers_route_status_cooling_down() }
  }
  if (status.state === 'half_open' || status.state === 'probing') {
    return { tone: 'warning', label: m.workers_route_status_probing() }
  }
  return { tone: 'healthy', label: m.model_editor_target_status_worker_ready() }
}

// ── Quick Bind to Route Dialog (shared component) ──

let bindOpen = $state(false)

function openBindDialog(): void {
  bindOpen = true
}

// ── Unbind Confirmation + 409 Conflict Dialog ──

let unbindTarget = $state<RouteReference | null>(null)
let unbindOpen = $state(false)
let unbinding = $state(false)

let conflictOpen = $state(false)
let conflictTarget = $state<RouteReference | null>(null)
let conflictBlockers = $state<ResourceBlocker[]>([])
let conflictRetrying = $state(false)

function askUnbind(ref: RouteReference): void {
  if (unbinding) return
  unbindTarget = ref
  unbindOpen = true
}

async function executeUnbind(ref: RouteReference, fromConflictRetry = false): Promise<void> {
  if (stale || unbinding || conflictRetrying) return
  if (fromConflictRetry) conflictRetrying = true
  else unbinding = true
  try {
    const { warning } = await commitRoute(
      queryClient,
      () =>
        admin.models.unbind({
          backend_kind: 'worker',
          route_id: ref.route.model_id,
          worker_id: worker.id,
          engine_id: ref.target.engine_id,
          model: ref.target.model,
        }),
      [['worker', worker.id], ['workers'], ['worker-models', worker.id]],
    )
    if (warning) toast.warning(warning === 'stale' ? m.operation_refresh_failed() : m.operation_committed())
    else toast.success(m.workers_routes_unbind_success({ route: ref.route.model_id }))
    unbindOpen = false
    conflictOpen = false
    unbindTarget = null
    conflictTarget = null
    conflictBlockers = []
  } catch (error) {
    if (isResourceConflictError(error)) {
      unbindOpen = false
      conflictTarget = ref
      conflictBlockers = error.blockers
      conflictOpen = true
    } else {
      toast.error(localizeBackendErrorMessage(error))
    }
  } finally {
    unbinding = false
    conflictRetrying = false
  }
}
</script>

<section class="route-section" aria-labelledby="worker-routes-heading">
  <div class="route-section-header">
    <h2 id="worker-routes-heading" class="route-section-title">{m.workers_tab_routes()}</h2>
    <div class="flex flex-wrap items-center gap-2">
      <Button variant="outline" size="sm" href={resolve('admin/models/new')}>
        <PlusIcon data-icon="inline-start" />{m.workers_routes_new_route()}
      </Button>
      <Button size="sm" onclick={openBindDialog}>
        <PlusIcon data-icon="inline-start" />{m.workers_routes_bind_action()}
      </Button>
    </div>
  </div>

  {#if routesQuery.isPending}
    <div class="grid min-h-32 place-items-center"><Spinner /></div>
  {:else if routesQuery.isError}
    <RequestFailure
      title={m.workers_routes_load_failed()}
      message={localizeBackendErrorMessage(routesQuery.error)}
      retry={() => routesQuery.refetch()}
      retrying={routesQuery.isFetching} />
  {:else if routeReferences.length === 0}
    <div class="flex flex-col items-center gap-3 rounded-xl border border-dashed px-4 py-10 text-center">
      <p class="text-sm text-muted-foreground">{m.workers_routes_empty()}</p>
      <div class="flex flex-wrap items-center justify-center gap-2">
        <Button variant="outline" size="sm" onclick={openBindDialog}>{m.workers_routes_bind_action()}</Button>
        <Button variant="outline" size="sm" href={resolve('admin/models/new')}>{m.workers_routes_new_route()}</Button>
      </div>
    </div>
  {:else}
    {@const columns =
      '@min-[48rem]/worker-routes:grid-cols-[minmax(10rem,1.4fr)_minmax(10rem,1.4fr)_8rem_10rem_5.5rem]'}
    <div role="table" aria-label={m.workers_tab_routes()} class="@container/worker-routes border-y">
      <div
        role="row"
        class={[
          'hidden gap-x-6 border-b py-2 text-xs font-medium text-muted-foreground @min-[48rem]/worker-routes:grid',
          columns,
        ]}>
        <div role="columnheader">{m.providers_route_client_model()}</div>
        <div role="columnheader">{m.model_editor_worker_model_label()}</div>
        <div role="columnheader">{m.providers_route_priority()}</div>
        <div role="columnheader">{m.common_status()}</div>
        <div role="columnheader" class="text-right">{m.common_actions()}</div>
      </div>

      {#each routeReferences as ref (ref.target.id)}
        {@const runtimeStatus = targetStatusesQuery.data?.[ref.target.id]}
        {@const statusMeta = targetStatusPresentation(runtimeStatus)}
        {@const incompatible =
          isTextPurpose(ref.route.purpose) &&
          (ref.target.purpose_mismatch || (runtimeStatus?.worker_online && !runtimeStatus.model_ready))}
        <div
          role="row"
          class={['grid gap-x-6 gap-y-2 py-3 not-first:border-t @min-[48rem]/worker-routes:items-center', columns]}>
          <div role="cell" class="min-w-0">
            <span class="block text-xs text-muted-foreground @min-[48rem]/worker-routes:hidden">
              {m.providers_route_client_model()}
            </span>
            <a
              class="block font-medium hover:underline"
              href={resolve(`admin/models/${encodeURIComponent(ref.route.model_id)}`)}>
              <span class="block break-words">{effectiveModelDisplayName(ref.route)}</span>
              {#if ref.route.purpose}
                <span class="text-xs text-muted-foreground">{routePurposeLabels[ref.route.purpose]()}</span>
              {/if}
              {#if logicalModelSecondaryId(ref.route)}
                <span class="block font-technical text-xs font-normal break-all text-muted-foreground">
                  {ref.route.model_id}
                </span>
              {/if}
            </a>
          </div>

          <div role="cell" class="min-w-0">
            <span class="block text-xs text-muted-foreground @min-[48rem]/worker-routes:hidden">
              {m.model_editor_worker_model_label()}
            </span>
            <div class="flex flex-wrap items-center gap-1.5">
              <span class="font-technical text-xs break-all text-foreground">{ref.target.model}</span>
              <Badge size="compact" variant="outline" class="font-technical">{ref.target.engine_id}</Badge>
            </div>
          </div>

          <div role="cell" class="min-w-0">
            <span class="block text-xs text-muted-foreground @min-[48rem]/worker-routes:hidden">
              {m.providers_route_priority()}
            </span>
            <div class="flex flex-col gap-0.5 font-technical text-xs tabular-nums">
              <span>{m.workers_route_priority_lane({ priority: ref.target.priority })}</span>
              {#if ref.target.max_queue_wait_ms != null}
                <span class="text-muted-foreground">
                  {m.model_editor_summary_queue_wait({ ms: ref.target.max_queue_wait_ms })}
                </span>
              {/if}
            </div>
          </div>

          <div role="cell" class="min-w-0">
            <span class="block text-xs text-muted-foreground @min-[48rem]/worker-routes:hidden">
              {m.common_status()}
            </span>
            <div class="flex flex-wrap items-center gap-2">
              {#if !ref.target.enabled}
                <StatusIndicator compact tone="neutral" label={m.common_disabled_status()} />
              {:else if !incompatible}
                <StatusIndicator compact tone={statusMeta.tone} label={statusMeta.label} />
              {/if}
              {#if incompatible}
                <p class="text-xs text-warning">{m.workers_text_model_unavailable()}</p>
              {/if}
              {#if runtimeStatus && runtimeStatus.active_queue_depth > 0}
                <Badge size="compact" variant="secondary" class="font-technical tabular-nums">
                  {m.model_editor_target_status_worker_queue({ count: runtimeStatus.active_queue_depth })}
                </Badge>
              {/if}
            </div>
          </div>

          <div role="cell" class="flex @min-[48rem]/worker-routes:justify-end">
            <Button
              type="button"
              variant="ghost"
              size="sm"
              class="text-destructive hover:text-destructive"
              disabled={stale || unbinding}
              onclick={() => askUnbind(ref)}>
              <UnlinkIcon data-icon="inline-start" />{m.workers_routes_unbind_action()}
            </Button>
          </div>
        </div>
      {/each}
    </div>
  {/if}
</section>

<!-- Shared Bind to Route Dialog -->
<WorkerBindRouteDialog bind:open={bindOpen} {worker} />

<!-- Unbind Confirmation AlertDialog -->
<AlertDialog.Root bind:open={unbindOpen} pending={unbinding}>
  <AlertDialog.Content>
    <AlertDialog.Header>
      <AlertDialog.Title>
        {m.workers_routes_unbind_confirm_title({ route: unbindTarget?.route.model_id ?? '' })}
      </AlertDialog.Title>
      <AlertDialog.Description>
        {unbindTarget && unbindTarget.route.targets.length <= 1
          ? m.workers_routes_unbind_last_target_warning({ route: unbindTarget.route.model_id })
          : m.workers_routes_unbind_confirm_description({
              model: unbindTarget?.target.model ?? '',
              route: unbindTarget?.route.model_id ?? '',
            })}
      </AlertDialog.Description>
    </AlertDialog.Header>
    <AlertDialog.Footer>
      <AlertDialog.Cancel>{m.common_cancel()}</AlertDialog.Cancel>
      <AlertDialog.Action
        variant="destructive"
        disabled={!unbindTarget}
        onclick={() => unbindTarget && void executeUnbind(unbindTarget)}>
        {m.workers_routes_unbind_action()}
      </AlertDialog.Action>
    </AlertDialog.Footer>
  </AlertDialog.Content>
</AlertDialog.Root>

<ResourceConflictDialog
  bind:open={conflictOpen}
  title={m.workers_routes_unbind_conflict_title({ route: conflictTarget?.route.model_id ?? '' })}
  description={m.workers_routes_unbind_conflict_description()}
  blockers={conflictBlockers}
  retrying={conflictRetrying}
  onRetry={conflictTarget ? () => executeUnbind(conflictTarget!, true) : undefined} />
