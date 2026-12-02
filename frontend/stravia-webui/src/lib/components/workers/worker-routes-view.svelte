<script lang="ts">
import * as m from '#lib/paraglide/messages.js'
import { resolve } from '$app/paths'
import { createQuery, useQueryClient } from '@tanstack/svelte-query'
import PlusIcon from '@lucide/svelte/icons/plus'
import UnlinkIcon from '@lucide/svelte/icons/unlink'
import { toast } from 'svelte-sonner'

import { admin, isResourceConflictError } from '#lib/admin-client.js'
import { localizeBackendErrorMessage } from '#lib/backend-error.js'
import { effectiveModelDisplayName, logicalModelSecondaryId } from '#lib/logical-model.js'
import type { SearchComboboxOption } from '#lib/search-combobox-option.js'
import type { Route, WorkerTarget, WorkerTargetRuntimeStatus } from '#lib/types/route.js'
import type { ResourceBlocker, WorkerDetailView } from '#lib/types/worker.js'
import RequestFailure from '#lib/components/request-failure.svelte'
import ResourceConflictDialog from '#lib/components/ResourceConflictDialog.svelte'
import SearchCombobox from '#lib/components/search-combobox.svelte'
import StatusIndicator from '#lib/components/status-indicator.svelte'
import * as AlertDialog from '#lib/components/ui/alert-dialog/index.js'
import { Badge } from '#lib/components/ui/badge/index.js'
import { Button } from '#lib/components/ui/button/index.js'
import * as Dialog from '#lib/components/ui/dialog/index.js'
import * as Field from '#lib/components/ui/field/index.js'
import * as InputGroup from '#lib/components/ui/input-group/index.js'
import { Input } from '#lib/components/ui/input/index.js'
import { Spinner } from '#lib/components/ui/spinner/index.js'

interface Props {
  worker: WorkerDetailView
}

let { worker }: Props = $props()

const queryClient = useQueryClient()

const routesQuery = createQuery(() => ({
  queryKey: ['models'],
  queryFn: admin.models.list,
}))

const workerModelsQuery = createQuery(() => ({
  queryKey: ['worker-models', worker.id],
  queryFn: () => admin.workers.listModels(worker.id),
}))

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

// ── Quick Bind to Route Dialog ──

let bindOpen = $state(false)
let selectedModelKey = $state('')
let selectedRouteId = $state('')
let bindPriority = $state('1')
let bindMaxQueueWait = $state('')
let binding = $state(false)
let bindError = $state('')

const installedModelOptions = $derived<SearchComboboxOption[]>(
  (workerModelsQuery.data ?? []).map((item) => ({
    value: `${item.engine_id}::${item.model_id}`,
    label: item.display_name?.trim() || item.model_id,
    detail: `${item.engine_id} · ${item.model_id}`,
    keywords: [item.model_id, item.engine_id, ...(item.capabilities.supported_purposes ?? [])],
  })),
)

const existingRouteOptions = $derived<SearchComboboxOption[]>(
  (routesQuery.data ?? []).map((route) => ({
    value: route.model_id,
    label: effectiveModelDisplayName(route),
    detail: logicalModelSecondaryId(route) ?? (route.purpose ?? undefined),
    keywords: [route.model_id, route.display_name ?? '', route.purpose ?? ''],
  })),
)

function openBindDialog(): void {
  const firstModel = installedModelOptions[0]?.value ?? ''
  selectedModelKey = firstModel
  selectedRouteId = ''
  bindPriority = '1'
  bindMaxQueueWait = ''
  bindError = ''
  bindOpen = true
}

function handleBindOpenChange(nextOpen: boolean): void {
  if (binding) return
  bindOpen = nextOpen
  if (!nextOpen) bindError = ''
}

async function submitBind(event: SubmitEvent): Promise<void> {
  event.preventDefault()
  if (binding) return
  const separator = selectedModelKey.indexOf('::')
  if (separator < 1) {
    bindError = m.workers_routes_bind_select_model_required()
    return
  }
  const engineId = selectedModelKey.slice(0, separator)
  const modelId = selectedModelKey.slice(separator + 2)
  const priorityNum = Number(bindPriority.trim() || '1')
  if (!Number.isInteger(priorityNum) || priorityNum < 1) {
    bindError = m.workers_policy_positive_int_error()
    return
  }
  let maxQueueWaitMs: number | null = null
  if (bindMaxQueueWait.trim()) {
    const parsedWait = Number(bindMaxQueueWait.trim())
    if (!Number.isInteger(parsedWait) || parsedWait < 0) {
      bindError = m.model_editor_max_queue_wait_constraint()
      return
    }
    maxQueueWaitMs = parsedWait
  }

  binding = true
  bindError = ''
  try {
    const bound = await admin.models.bind({
      backend_kind: 'worker',
      ...(selectedRouteId.trim() ? { route_id: selectedRouteId.trim() } : {}),
      worker_id: worker.id,
      engine_id: engineId,
      model: modelId,
      priority: priorityNum,
      ...(maxQueueWaitMs !== null ? { max_queue_wait_ms: maxQueueWaitMs } : {}),
    })
    await Promise.all([
      queryClient.invalidateQueries({ queryKey: ['models'] }),
      queryClient.invalidateQueries({ queryKey: ['worker', worker.id] }),
      queryClient.invalidateQueries({ queryKey: ['workers'] }),
      queryClient.invalidateQueries({ queryKey: ['worker-models', worker.id] }),
    ])
    toast.success(m.workers_routes_bind_success({ route: bound.model_id }))
    bindOpen = false
  } catch (error) {
    bindError = localizeBackendErrorMessage(error)
  } finally {
    binding = false
  }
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
  if (unbinding || conflictRetrying) return
  if (fromConflictRetry) conflictRetrying = true
  else unbinding = true
  try {
    await admin.models.unbind({
      backend_kind: 'worker',
      route_id: ref.route.model_id,
      worker_id: worker.id,
      engine_id: ref.target.engine_id,
      model: ref.target.model,
    })
    await Promise.all([
      queryClient.invalidateQueries({ queryKey: ['models'] }),
      queryClient.invalidateQueries({ queryKey: ['worker', worker.id] }),
      queryClient.invalidateQueries({ queryKey: ['workers'] }),
      queryClient.invalidateQueries({ queryKey: ['worker-models', worker.id] }),
    ])
    toast.success(m.workers_routes_unbind_success({ route: ref.route.model_id }))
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
      <Button variant="outline" size="sm" href={resolve('/models/new')}>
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
        <Button variant="outline" size="sm" href={resolve('/models/new')}>{m.workers_routes_new_route()}</Button>
      </div>
    </div>
  {:else}
    {@const columns = '@min-[48rem]/worker-routes:grid-cols-[minmax(10rem,1.4fr)_minmax(10rem,1.4fr)_8rem_10rem_5.5rem]'}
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
        <div
          role="row"
          class={[
            'grid gap-x-6 gap-y-2 py-3 not-first:border-t @min-[48rem]/worker-routes:items-center',
            columns,
          ]}>
          <div role="cell" class="min-w-0">
            <span class="block text-xs text-muted-foreground @min-[48rem]/worker-routes:hidden">
              {m.providers_route_client_model()}
            </span>
            <a
              class="block font-medium hover:underline"
              href={resolve('/models/[id]', { id: ref.route.model_id })}>
              <span class="block break-words">{effectiveModelDisplayName(ref.route)}</span>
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
              <Badge variant="outline" class="font-technical text-[11px]">{ref.target.engine_id}</Badge>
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
              {:else}
                <StatusIndicator compact tone={statusMeta.tone} label={statusMeta.label} />
              {/if}
              {#if runtimeStatus && runtimeStatus.active_queue_depth > 0}
                <Badge variant="secondary" class="font-technical text-[11px] tabular-nums">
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
              disabled={unbinding}
              onclick={() => askUnbind(ref)}>
              <UnlinkIcon data-icon="inline-start" />{m.workers_routes_unbind_action()}
            </Button>
          </div>
        </div>
      {/each}
    </div>
  {/if}
</section>

<!-- Bind to Route Dialog -->
<Dialog.Root open={bindOpen} onOpenChange={handleBindOpenChange}>
  <Dialog.Content class="max-w-[calc(100%-2rem)]! sm:max-w-lg! shadow-lg" showCloseButton={!binding}>
    <Dialog.Header>
      <Dialog.Title>{m.workers_routes_bind_dialog_title()}</Dialog.Title>
      <Dialog.Description>{m.workers_routes_bind_dialog_description()}</Dialog.Description>
    </Dialog.Header>

    {#if workerModelsQuery.isPending}
      <div class="grid min-h-24 place-items-center"><Spinner /></div>
    {:else if installedModelOptions.length === 0}
      <div class="flex flex-col gap-3 py-2 text-sm text-muted-foreground">
        <p>{m.workers_routes_bind_no_models()}</p>
      </div>
      <Dialog.Footer>
        <Button type="button" variant="outline" onclick={() => handleBindOpenChange(false)}>{m.common_close()}</Button>
      </Dialog.Footer>
    {:else}
      <form class="flex min-w-0 flex-col gap-4" onsubmit={submitBind}>
        <fieldset class="m-0 flex min-w-0 flex-col gap-4 border-0 p-0" disabled={binding}>
          <Field.Field>
            <Field.Label for="worker-bind-model">{m.model_editor_worker_model_label()}</Field.Label>
            <SearchCombobox
              id="worker-bind-model"
              value={selectedModelKey}
              options={installedModelOptions}
              placeholder={m.model_editor_choose_worker_model()}
              emptyText={m.model_editor_no_worker_models()}
              onValueChange={(value: string) => {
                selectedModelKey = value
              }} />
          </Field.Field>

          <Field.Field>
            <Field.Label for="worker-bind-route" hint={m.workers_routes_bind_route_hint()}>
              {m.workers_routes_bind_target_route()}
            </Field.Label>
            <SearchCombobox
              id="worker-bind-route"
              value={selectedRouteId}
              options={existingRouteOptions}
              placeholder={m.workers_routes_bind_route_placeholder()}
              emptyText={m.workers_routes_bind_no_matching_routes()}
              clearLabel={m.common_clear()}
              onValueChange={(value: string) => {
                selectedRouteId = value
              }} />
          </Field.Field>

          <div class="grid grid-cols-1 gap-4 sm:grid-cols-2">
            <Field.Field size="number">
              <Field.Label for="worker-bind-priority">{m.providers_route_priority()}</Field.Label>
              <Input
                id="worker-bind-priority"
                type="number"
                min="1"
                step="1"
                class="font-technical"
                bind:value={bindPriority} />
            </Field.Field>

            <Field.Field size="number">
              <Field.Label for="worker-bind-queue-wait" hint={m.model_editor_max_queue_wait_help()}>
                {m.model_editor_max_queue_wait()}
              </Field.Label>
              <InputGroup.Root>
                <InputGroup.Input
                  id="worker-bind-queue-wait"
                  type="number"
                  min="0"
                  step="1"
                  class="font-technical"
                  placeholder={m.model_editor_max_queue_wait_placeholder()}
                  bind:value={bindMaxQueueWait} />
                <InputGroup.Addon align="inline-end">
                  <InputGroup.Text class="font-technical text-xs">{m.model_editor_unit_ms()}</InputGroup.Text>
                </InputGroup.Addon>
              </InputGroup.Root>
            </Field.Field>
          </div>
        </fieldset>

        {#if bindError}
          <p class="text-sm text-destructive" role="alert">{bindError}</p>
        {/if}

        <Dialog.Footer class="flex-row! flex-wrap justify-end gap-2">
          <Button type="button" variant="outline" disabled={binding} onclick={() => handleBindOpenChange(false)}>
            {m.common_cancel()}
          </Button>
          <Button type="submit" disabled={binding || !selectedModelKey}>
            {#if binding}<Spinner data-icon="inline-start" />{/if}
            {m.workers_routes_bind_submit()}
          </Button>
        </Dialog.Footer>
      </form>
    {/if}
  </Dialog.Content>
</Dialog.Root>

<!-- Unbind Confirmation AlertDialog -->
<AlertDialog.Root
  open={unbindOpen}
  onOpenChange={(nextOpen: boolean) => {
    if (!unbinding) unbindOpen = nextOpen
  }}>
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
      <AlertDialog.Cancel disabled={unbinding}>{m.common_cancel()}</AlertDialog.Cancel>
      <AlertDialog.Action
        variant="destructive"
        disabled={unbinding || !unbindTarget}
        onclick={() => unbindTarget && void executeUnbind(unbindTarget)}>
        {#if unbinding}<Spinner data-icon="inline-start" />{/if}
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
