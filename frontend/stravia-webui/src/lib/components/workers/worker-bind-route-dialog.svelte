<script lang="ts">
import { projectSnapshotStale } from '#lib/project-commit.js'
import * as m from '#lib/paraglide/messages.js'
import { resolve } from '$app/paths'
import { createQuery, useQueryClient } from '@tanstack/svelte-query'
import PlusIcon from '@lucide/svelte/icons/plus'
import { untrack } from 'svelte'
import { toast } from 'svelte-sonner'

import { admin, commitRoute } from '#lib/admin-client.js'
import { localizeBackendErrorMessage } from '#lib/backend-error.js'
import { effectiveModelDisplayName, logicalModelSecondaryId, routePurposeLabels } from '#lib/logical-model.js'
import { textModelMetadata, textCapabilityLabels, workerBindingBlocker } from '#lib/worker-text.js'
import type { SearchComboboxOption } from '#lib/search-combobox-option.js'
import type { WorkerDetailView, WorkerModelInventoryItem } from '#lib/types/worker.js'
import SearchCombobox from '#lib/components/search-combobox.svelte'
import TechnicalValue from '#lib/components/technical-value.svelte'
import { Badge } from '#lib/components/ui/badge/index.js'
import { Button } from '#lib/components/ui/button/index.js'
import * as Dialog from '#lib/components/ui/dialog/index.js'
import * as Field from '#lib/components/ui/field/index.js'
import * as InputGroup from '#lib/components/ui/input-group/index.js'
import { Input } from '#lib/components/ui/input/index.js'
import { Spinner } from '#lib/components/ui/spinner/index.js'

interface Props {
  open?: boolean
  worker: WorkerDetailView
  /** When set, pre-selects (and optionally locks) this specific installed model. */
  preselectedModel?: WorkerModelInventoryItem | null
  /** Locks the model picker to `preselectedModel` when opened from a specific model row. */
  lockModel?: boolean
  onBound?: (routeId: string) => void
}

let { open = $bindable(false), worker, preselectedModel = null, lockModel = false, onBound }: Props = $props()

const queryClient = useQueryClient()

const routesQuery = createQuery(() => ({ queryKey: ['models'], queryFn: admin.models.list, enabled: open }))
const stale = $derived(!routesQuery.isSuccess || projectSnapshotStale(queryClient, ['models'], routesQuery))

const workerModelsQuery = createQuery(() => ({
  queryKey: ['worker-models', worker.id],
  queryFn: () => admin.workers.models.list(worker.id),
  enabled: open,
}))

let selectedModelKey = $state('')
let selectedRouteId = $state('')
let bindPriority = $state('1')
let bindMaxQueueWait = $state('')
let binding = $state(false)
let bindError = $state('')

const installedModels = $derived<WorkerModelInventoryItem[]>(
  (workerModelsQuery.data ?? []).filter(
    (item) =>
      !workerBindingBlocker(worker, item) &&
      (!lockModel || (item.engine_id === preselectedModel?.engine_id && item.model_id === preselectedModel.model_id)),
  ),
)

const installedModelOptions = $derived<SearchComboboxOption[]>(
  installedModels.map((item) => ({
    value: `${item.engine_id}::${item.model_id}`,
    label: item.display_name?.trim() || item.model_id,
    detail: `${item.engine_id} · ${item.model_id}`,
    keywords: [item.model_id, item.engine_id, ...(item.capabilities.supported_purposes ?? [])],
  })),
)

const activeModel = $derived.by(() => {
  const sep = selectedModelKey.indexOf('::')
  if (sep < 1) return null
  const eng = selectedModelKey.slice(0, sep)
  const mod = selectedModelKey.slice(sep + 2)
  return installedModels.find((item) => item.engine_id === eng && item.model_id === mod) ?? null
})

const text = $derived(activeModel && textModelMetadata(activeModel.capabilities))

const existingRouteOptions = $derived.by<SearchComboboxOption[]>(() => {
  const routes = routesQuery.data ?? []
  const supportedPurposes = activeModel?.capabilities.supported_purposes ?? []
  const filtered = routes.filter((route) => route.purpose && supportedPurposes.includes(route.purpose))
  return filtered.map((route) => ({
    value: route.model_id,
    label: effectiveModelDisplayName(route),
    detail: logicalModelSecondaryId(route) ?? (route.purpose ? routePurposeLabels[route.purpose]() : undefined),
    keywords: [route.model_id, route.display_name ?? '', route.purpose ?? ''],
  }))
})

let initializedForOpen = false

$effect(() => {
  if (!open) {
    initializedForOpen = false
    bindError = ''
    return
  }
  if (!initializedForOpen) {
    initializedForOpen = true
    const preKey = preselectedModel
      ? `${preselectedModel.engine_id}::${preselectedModel.model_id}`
      : untrack(() => installedModelOptions[0]?.value ?? '')
    selectedModelKey = preKey
    selectedRouteId = ''
    bindPriority = '1'
    bindMaxQueueWait = ''
    bindError = ''
  }
})

$effect(() => {
  if (open && !selectedModelKey && installedModelOptions.length > 0) {
    selectedModelKey = installedModelOptions[0].value
  }
})

function handleOpenChange(nextOpen: boolean): void {
  if (binding) return
  open = nextOpen
  if (!nextOpen) bindError = ''
}

async function submitBind(event: SubmitEvent): Promise<void> {
  event.preventDefault()
  if (stale || binding) return
  if (!activeModel || (selectedRouteId && !existingRouteOptions.some((option) => option.value === selectedRouteId))) {
    bindError = m.workers_routes_bind_select_model_required()
    return
  }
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
    const model = activeModel
    const { warning, value: bound } = await commitRoute(
      queryClient,
      () =>
        admin.models.bind({
          backend_kind: 'worker',
          ...(selectedRouteId.trim() ? { route_id: selectedRouteId.trim() } : {}),
          worker_id: worker.id,
          engine_id: model.engine_id,
          model: model.model_id,
          purpose: text?.purpose,
          priority: priorityNum,
          ...(maxQueueWaitMs !== null ? { max_queue_wait_ms: maxQueueWaitMs } : {}),
        }),
      [['worker', worker.id], ['workers'], ['worker-models', worker.id]],
    )
    open = false
    if (warning || !bound)
      return void toast.warning(warning === 'stale' ? m.operation_refresh_failed() : m.operation_committed())
    toast.success(m.workers_routes_bind_success({ route: bound.model_id }))
    onBound?.(bound.model_id)
  } catch (error) {
    bindError = localizeBackendErrorMessage(error)
  } finally {
    binding = false
  }
}
</script>

<Dialog.Root {open} onOpenChange={handleOpenChange}>
  <Dialog.Content
    data-slot="worker-bind-route-dialog"
    class="max-w-[calc(100%-2rem)]! sm:max-w-lg! shadow-lg"
    showCloseButton={!binding}>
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
        <Button type="button" variant="outline" onclick={() => handleOpenChange(false)}>{m.common_close()}</Button>
      </Dialog.Footer>
    {:else}
      <form class="flex min-w-0 flex-col gap-4" onsubmit={submitBind}>
        <fieldset class="m-0 flex min-w-0 flex-col gap-4 border-0 p-0" disabled={binding}>
          {#if lockModel && preselectedModel}
            <div class="flex flex-col gap-1 rounded-lg border border-border bg-muted/35 px-3 py-2.5">
              <div class="flex flex-wrap items-center gap-2">
                <span class="text-sm font-medium text-foreground">
                  {preselectedModel.display_name?.trim() || preselectedModel.model_id}
                </span>
                <Badge size="compact" variant="outline" class="font-technical">{preselectedModel.engine_id}</Badge>
              </div>
              <TechnicalValue value={preselectedModel.model_id} class="text-muted-foreground" />
            </div>
          {:else}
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
                  selectedRouteId = ''
                  bindError = ''
                }} />
            </Field.Field>
          {/if}

          {#if text && activeModel}
            <div class="flex flex-wrap gap-1.5">
              {#each textCapabilityLabels(activeModel.capabilities) as label (label)}
                <Badge size="compact" variant="outline">{label}</Badge>
              {/each}
              <p class="text-xs text-muted-foreground wrap-anywhere">
                {m.workers_text_model_space({ space: text.space_id })}
              </p>
            </div>
            <p class="text-xs text-muted-foreground">{m.route_purpose_text_worker_only()}</p>
          {/if}
          <Field.Field>
            <div class="flex flex-wrap items-center justify-between gap-2">
              <Field.Label for="worker-bind-route" hint={m.workers_routes_bind_route_hint()}>
                {m.workers_routes_bind_target_route()}
              </Field.Label>
              <Button variant="link" size="xs" class="h-auto p-0 text-xs" href={resolve('admin/models/new')}>
                <PlusIcon data-icon="inline-start" />{m.workers_routes_new_route()}
              </Button>
            </div>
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
          <Button type="button" variant="outline" disabled={binding} onclick={() => handleOpenChange(false)}>
            {m.common_cancel()}
          </Button>
          <Button type="submit" disabled={stale || binding || !activeModel}>
            {#if binding}<Spinner data-icon="inline-start" />{/if}
            {m.workers_routes_bind_submit()}
          </Button>
        </Dialog.Footer>
      </form>
    {/if}
  </Dialog.Content>
</Dialog.Root>
