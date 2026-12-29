<script lang="ts">
import * as m from '#lib/paraglide/messages.js'
import { DraftGuard } from '#lib/draft-guard.svelte.js'
import DraftDiscardDialog from '#lib/components/draft-discard-dialog.svelte'
import SearchIcon from '@lucide/svelte/icons/search'
import { untrack } from 'svelte'
import { SvelteMap, SvelteSet } from 'svelte/reactivity'
import { admin } from '#lib/admin-client.js'
import { localizeBackendErrorMessage } from '#lib/backend-error.js'
import type {
  Provider,
  ProviderModelSummary,
  RoutePurpose,
  TargetBackendKind,
  WorkerModelInventoryItem,
  WorkerSummaryView,
} from '#lib/types.js'
import {
  filterBatchAddCandidates,
  formatBinaryBytes,
  isWorkerModelSelectable,
  sameTypeProvidersForBatchAdd,
  workerModelCompositeKey,
  workerModelSupportsPurpose,
  type RouteTargetGroupScope,
} from '../route-targets-form.js'
import { workerModelCapabilityLabels, workerSearchOption } from './worker-model-badges.js'
import { isTextPurpose, textModelMetadata } from '#lib/worker-text.js'
import SearchCombobox from '#lib/components/search-combobox.svelte'
import StatusIndicator from '@dawnroof/ui/components/status-indicator'
import { Badge } from '#lib/components/ui/badge/index.js'
import { Button } from '#lib/components/ui/button/index.js'
import { Checkbox } from '#lib/components/ui/checkbox/index.js'
import * as Empty from '#lib/components/ui/empty/index.js'
import * as Field from '#lib/components/ui/field/index.js'
import * as InputGroup from '#lib/components/ui/input-group/index.js'
import { SegmentedControl, type SegmentedControlOption } from '#lib/components/ui/segmented-control/index.js'
import * as Sheet from '#lib/components/ui/sheet/index.js'
import { Spinner } from '#lib/components/ui/spinner/index.js'

interface Props {
  open: boolean
  sessionId: number
  initialSource?: TargetBackendKind
  model: string
  modelDisplayName: string
  providerType: string
  providerTypeLabel?: string
  scope: RouteTargetGroupScope
  layerNumber: number | null
  purpose: RoutePurpose | null
  providers: Provider[]
  workers: WorkerSummaryView[]
  allowWorkers?: boolean
  existingProviderIds: ReadonlySet<string>
  existingInRouteIds: ReadonlySet<string>
  existingWorkerDestinations: ReadonlySet<string>
  knownInventories: ReadonlyMap<string, ProviderModelSummary[]>
  knownWorkerInventories: ReadonlyMap<string, WorkerModelInventoryItem[]>
  onClose: () => void
  onSubmit: (providerIds: string[], loadedInventories: ReadonlyMap<string, ProviderModelSummary[]>) => void
  onSubmitWorkers: (
    workerId: string,
    items: WorkerModelInventoryItem[],
    loadedInventory: WorkerModelInventoryItem[],
  ) => void
}

let {
  open,
  sessionId,
  initialSource = 'provider',
  model,
  modelDisplayName,
  providerType,
  providerTypeLabel = '',
  scope,
  layerNumber,
  purpose,
  providers,
  workers,
  allowWorkers = true,
  existingProviderIds,
  existingInRouteIds,
  existingWorkerDestinations,
  knownInventories,
  knownWorkerInventories,
  onClose,
  onSubmit,
  onSubmitWorkers,
}: Props = $props()

let source = $state<TargetBackendKind>('provider')
let search = $state('')
const selectedIds = new SvelteSet<string>()
const fetchedInventories = new SvelteMap<string, ProviderModelSummary[]>()
let loadingInventories = $state(false)
let failedInventoryCount = $state(0)

let selectedWorkerId = $state('')
let workerSearch = $state('')
const selectedWorkerModelKeys = new SvelteSet<string>()
const fetchedWorkerInventories = new SvelteMap<string, WorkerModelInventoryItem[]>()
let loadingWorkerModels = $state(false)
let workerModelsError = $state('')

let lastSessionId = -1
let generation = 0

const hasProviderGroupContext = $derived(!isTextPurpose(purpose) && Boolean(model.trim() && providerType.trim()))
const sourceOptions = $derived<readonly SegmentedControlOption<TargetBackendKind>[]>([
  { value: 'provider', label: m.model_editor_target_source_provider(), disabled: !hasProviderGroupContext },
  { value: 'worker', label: m.model_editor_target_source_worker() },
])

function fetchMissingInventories(): void {
  const request = ++generation
  const session = sessionId
  if (!hasProviderGroupContext) {
    loadingInventories = false
    return
  }
  const sameType = sameTypeProvidersForBatchAdd(providers, providerType)
  const missing = sameType.filter(
    (provider) =>
      !existingProviderIds.has(provider.id) &&
      !existingInRouteIds.has(provider.id) &&
      !knownInventories.has(provider.id) &&
      !fetchedInventories.has(provider.id),
  )
  failedInventoryCount = 0
  if (missing.length === 0) {
    loadingInventories = false
    return
  }

  loadingInventories = true
  void Promise.all(
    missing.map(async (provider) => {
      try {
        const list = await admin.providers.models(provider.id)
        return { providerId: provider.id, models: list.models, failed: false } as const
      } catch {
        return { providerId: provider.id, models: null, failed: true } as const
      }
    }),
  ).then((results) => {
    if (!open || source !== 'provider' || session !== sessionId || request !== generation) return
    let failures = 0
    for (const result of results) {
      if (result.failed || !result.models) {
        failures += 1
      } else {
        fetchedInventories.set(result.providerId, result.models)
      }
    }
    failedInventoryCount = failures
    loadingInventories = false
  })
}

function fetchWorkerInventory(workerId: string): void {
  const request = ++generation
  const session = sessionId
  const current = () =>
    open && source === 'worker' && session === sessionId && request === generation && workerId === selectedWorkerId
  workerModelsError = ''
  if (!workerId) {
    loadingWorkerModels = false
    return
  }
  if (knownWorkerInventories.has(workerId) || fetchedWorkerInventories.has(workerId)) {
    loadingWorkerModels = false
    return
  }

  loadingWorkerModels = true
  void admin.workers.models
    .list(workerId)
    .then((items) => {
      if (!current()) return
      fetchedWorkerInventories.set(workerId, items)
      loadingWorkerModels = false
    })
    .catch((error) => {
      if (!current()) return
      workerModelsError = localizeBackendErrorMessage(error)
      loadingWorkerModels = false
    })
}

$effect(() => {
  if (!open) {
    generation += 1
    loadingInventories = false
    loadingWorkerModels = false
    return
  }
  if (sessionId === lastSessionId) return
  lastSessionId = sessionId
  fetchedInventories.clear()
  fetchedWorkerInventories.clear()
  const nextSource: TargetBackendKind = !allowWorkers ? 'provider' : !hasProviderGroupContext ? 'worker' : initialSource
  source = nextSource
  search = ''
  selectedIds.clear()
  workerSearch = ''
  selectedWorkerModelKeys.clear()
  workerModelsError = ''
  selectedWorkerId = workers.length === 1 ? workers[0].id : ''
  untrack(() => {
    if (nextSource === 'provider') fetchMissingInventories()
    else if (selectedWorkerId) fetchWorkerInventory(selectedWorkerId)
  })
})

$effect(() => {
  if (!allowWorkers && source !== 'provider') {
    source = 'provider'
    if (open) {
      untrack(() => fetchMissingInventories())
    }
  }
})

function handleSourceChange(nextSource: TargetBackendKind): void {
  if (!allowWorkers && nextSource === 'worker') return
  if (nextSource === source) return
  source = nextSource
  if (nextSource === 'provider') {
    fetchMissingInventories()
  } else {
    if (!selectedWorkerId && workers.length === 1) {
      selectedWorkerId = workers[0].id
    }
    fetchWorkerInventory(selectedWorkerId)
  }
}

function handleWorkerChange(workerId: string): void {
  selectedWorkerId = workerId
  selectedWorkerModelKeys.clear()
  workerModelsError = ''
  fetchWorkerInventory(workerId)
}

const mergedInventories = $derived(
  new Map<string, ProviderModelSummary[]>([...fetchedInventories, ...knownInventories]),
)

const sameTypeProviders = $derived(sameTypeProvidersForBatchAdd(providers, providerType))
const otherSameTypeProvidersCount = $derived(
  sameTypeProviders.filter((provider) => !existingProviderIds.has(provider.id) && !existingInRouteIds.has(provider.id))
    .length,
)

const providerEntries = $derived(
  hasProviderGroupContext
    ? filterBatchAddCandidates({
        providers,
        providerType,
        model,
        purpose,
        existingInGroupIds: existingProviderIds,
        existingInRouteIds,
        inventories: mergedInventories,
        search,
      })
    : [],
)

const selectableEntries = $derived(providerEntries.filter((entry) => entry.selectable))
const allSelectableChecked = $derived(
  selectableEntries.length > 0 && selectableEntries.every((entry) => selectedIds.has(entry.provider.id)),
)
const showTechnicalModelId = $derived(Boolean(model.trim() && modelDisplayName !== model.trim()))

const emptyReason = $derived.by(() => {
  if (search.trim()) return m.model_editor_batch_add_empty()
  return otherSameTypeProvidersCount === 0
    ? m.model_editor_batch_add_all_added()
    : m.model_editor_batch_add_no_other_with_model()
})

const activeWorkerInventory = $derived(
  selectedWorkerId
    ? (fetchedWorkerInventories.get(selectedWorkerId) ?? knownWorkerInventories.get(selectedWorkerId) ?? [])
    : [],
)

const workerModelEntries = $derived.by(() => {
  if (!selectedWorkerId) return []
  const query = workerSearch.trim().toLowerCase()
  return activeWorkerInventory
    .filter((item) => {
      if (!workerModelSupportsPurpose(item, purpose)) return false
      if (!query) return true
      const name = (item.display_name ?? '').toLowerCase()
      return (
        name.includes(query) ||
        item.model_id.toLowerCase().includes(query) ||
        item.engine_id.toLowerCase().includes(query)
      )
    })
    .map((item) => {
      const compositeKey = workerModelCompositeKey(item.engine_id, item.model_id)
      const routeKey = `${selectedWorkerId}\u0000${compositeKey}`
      const alreadyInRoute = existingWorkerDestinations.has(routeKey)
      const ready = item.install_state === 'ready' && item.selection_policy !== 'force_disabled'
      const selectable = !alreadyInRoute && isWorkerModelSelectable(item, purpose)
      return { item, compositeKey, alreadyInRoute, ready, selectable }
    })
    .toSorted((left, right) => {
      const rank = (entry: { selectable: boolean; alreadyInRoute: boolean }) =>
        entry.selectable ? 0 : entry.alreadyInRoute ? 1 : 2
      const diff = rank(left) - rank(right)
      if (diff !== 0) return diff
      const leftLabel = left.item.display_name?.trim() || left.item.model_id
      const rightLabel = right.item.display_name?.trim() || right.item.model_id
      return leftLabel.localeCompare(rightLabel)
    })
})

const selectableWorkerEntries = $derived(workerModelEntries.filter((entry) => entry.selectable))
const allSelectableWorkersChecked = $derived(
  selectableWorkerEntries.length > 0 &&
    selectableWorkerEntries.every((entry) => selectedWorkerModelKeys.has(entry.compositeKey)),
)

function scopeLabel(): string {
  return scope.enabled && layerNumber !== null
    ? m.model_editor_layer_value({ index: layerNumber })
    : m.model_editor_disabled()
}

function toggleProvider(providerId: string, checked: boolean): void {
  if (checked) selectedIds.add(providerId)
  else selectedIds.delete(providerId)
}

function toggleSelectAll(): void {
  if (allSelectableChecked) {
    for (const entry of selectableEntries) selectedIds.delete(entry.provider.id)
  } else {
    for (const entry of selectableEntries) selectedIds.add(entry.provider.id)
  }
}

function toggleWorkerModel(compositeKey: string, checked: boolean): void {
  if (checked) selectedWorkerModelKeys.add(compositeKey)
  else selectedWorkerModelKeys.delete(compositeKey)
}

function toggleSelectAllWorkerModels(): void {
  if (allSelectableWorkersChecked) {
    for (const entry of selectableWorkerEntries) selectedWorkerModelKeys.delete(entry.compositeKey)
  } else {
    for (const entry of selectableWorkerEntries) selectedWorkerModelKeys.add(entry.compositeKey)
  }
}

function handleSubmit(): void {
  if (source === 'worker') {
    if (!selectedWorkerId || selectedWorkerModelKeys.size === 0) return
    const items = activeWorkerInventory.filter((item) =>
      selectedWorkerModelKeys.has(workerModelCompositeKey(item.engine_id, item.model_id)),
    )
    if (items.length === 0) return
    onSubmitWorkers(selectedWorkerId, items, activeWorkerInventory)
    return
  }
  if (selectedIds.size === 0) return
  const loaded = new Map(
    [...selectedIds].flatMap((id) => {
      const inventory = mergedInventories.get(id)
      return Array.isArray(inventory) ? ([[id, inventory]] as const) : []
    }),
  )
  onSubmit([...selectedIds], loaded)
}

const activeSelectedCount = $derived(source === 'worker' ? selectedWorkerModelKeys.size : selectedIds.size)
const guard = new DraftGuard({
  dirty: () => open && (selectedIds.size > 0 || selectedWorkerModelKeys.size > 0),
  busy: () => false,
})
</script>

<Sheet.Root
  {open}
  onOpenChange={(nextOpen) => {
    if (!nextOpen) guard.request(onClose)
  }}>
  <Sheet.Content side="right" data-slot="batch-add-sheet" closeLabel={m.common_close()}>
    <Sheet.Header class="border-b pr-12">
      <Sheet.Title class="wrap-anywhere">
        {#if source === 'provider' && hasProviderGroupContext}
          {m.model_editor_batch_add_title({ model: modelDisplayName })}
        {:else}
          {m.model_editor_batch_add_lane_title({ scope: scopeLabel() })}
        {/if}
      </Sheet.Title>
      {#if source === 'provider' && showTechnicalModelId}
        <p class="truncate font-technical text-xs text-muted-foreground">{model}</p>
      {/if}
      <div class="mt-1 flex flex-wrap items-center gap-1.5">
        <Badge variant={scope.enabled && layerNumber === 1 ? 'default' : 'secondary'}>{scopeLabel()}</Badge>
        {#if source === 'provider' && providerTypeLabel}
          <Badge variant="outline" data-slot="batch-add-provider-type">{providerTypeLabel}</Badge>
        {/if}
      </div>
      {#if source === 'provider' && hasProviderGroupContext}
        <Sheet.Description>
          {m.model_editor_batch_add_subtitle({ scope: scopeLabel() })}
        </Sheet.Description>
      {/if}
    </Sheet.Header>

    <div class="route-overlay-body flex flex-col gap-3">
      {#if allowWorkers && !isTextPurpose(purpose)}
        <div class="flex items-center justify-between gap-2">
          <SegmentedControl
            id="batch-add-source"
            options={sourceOptions}
            value={source}
            onValueChange={handleSourceChange}
            ariaLabel={m.model_editor_target_backend_source()} />
        </div>
      {/if}

      {#if source === 'provider'}
        <div class="flex flex-wrap items-center gap-2">
          <InputGroup.Root class="min-w-0 flex-1">
            <InputGroup.Input
              type="search"
              aria-label={m.model_editor_batch_add_search_placeholder()}
              placeholder={m.model_editor_batch_add_search_placeholder()}
              bind:value={search} />
            <InputGroup.Addon><SearchIcon /></InputGroup.Addon>
          </InputGroup.Root>
          {#if selectableEntries.length > 0}
            <Button type="button" variant="outline" size="sm" onclick={toggleSelectAll}>
              {allSelectableChecked ? m.model_editor_batch_add_deselect_all() : m.model_editor_batch_add_select_all()}
            </Button>
          {/if}
        </div>

        {#if failedInventoryCount > 0 && !loadingInventories}
          <div
            role="status"
            class="flex items-center justify-between gap-2 rounded-lg border border-warning/40 bg-warning/[0.06] px-3 py-2 text-xs text-warning">
            <span>{m.model_editor_batch_add_load_failed({ count: failedInventoryCount })}</span>
            <Button type="button" variant="ghost" size="xs" onclick={fetchMissingInventories}>
              {m.common_retry()}
            </Button>
          </div>
        {/if}

        {#if loadingInventories && providerEntries.length === 0}
          <div
            class="flex min-h-40 items-center justify-center gap-2 rounded-lg border border-dashed border-border text-sm text-muted-foreground"
            role="status">
            <Spinner />
            <span>{m.model_editor_batch_add_loading_inventory()}</span>
          </div>
        {:else}
          {#if loadingInventories}
            <div class="flex items-center gap-2 text-xs text-muted-foreground" role="status">
              <Spinner />
              <span>{m.model_editor_batch_add_loading_inventory()}</span>
            </div>
          {/if}

          {#if providerEntries.length === 0}
            <Empty.Root class="min-h-40 border border-dashed">
              <Empty.Header>
                <Empty.Description>{emptyReason}</Empty.Description>
              </Empty.Header>
            </Empty.Root>
          {:else}
            <div class="divide-y rounded-lg border border-border bg-card">
              {#each providerEntries as entry (entry.provider.id)}
                {@const checked = selectedIds.has(entry.provider.id)}
                {@const checkboxId = `batch-add-provider-${entry.provider.id}`}
                <label
                  for={checkboxId}
                  class={[
                    'flex items-center justify-between gap-3 px-3 py-2.5 text-sm transition-colors',
                    entry.selectable ? 'cursor-pointer hover:bg-muted/40' : 'cursor-not-allowed opacity-60',
                  ]}>
                  <div class="flex min-w-0 items-center gap-2.5">
                    <Checkbox
                      id={checkboxId}
                      disabled={!entry.selectable}
                      bind:checked={
                        () => entry.alreadyInGroup || checked,
                        (value: boolean) => toggleProvider(entry.provider.id, value)
                      } />
                    <div class="min-w-0">
                      <span
                        class={[
                          'block truncate font-medium',
                          entry.provider.is_enabled ? 'text-foreground' : 'text-muted-foreground',
                        ]}>
                        {entry.provider.name}
                      </span>
                      <span class="block truncate font-technical text-xs text-muted-foreground">
                        {entry.provider.id}
                      </span>
                    </div>
                  </div>
                  <div class="flex shrink-0 items-center gap-1.5">
                    {#if !entry.provider.is_enabled}
                      <StatusIndicator compact tone="neutral" label={m.common_disabled_status()} />
                    {/if}
                    {#if entry.alreadyInGroup}
                      <Badge variant="secondary">{m.model_editor_batch_add_already_in_group()}</Badge>
                    {:else if entry.alreadyInOtherScope}
                      <Badge variant="secondary">{m.model_editor_batch_add_in_other_scope()}</Badge>
                    {:else if entry.hasSyncedModel}
                      <Badge variant="success">
                        {m.model_editor_batch_add_synced_model()}
                      </Badge>
                    {/if}
                  </div>
                </label>
              {/each}
            </div>

            {#if !loadingInventories && selectableEntries.length === 0 && !search.trim() && failedInventoryCount === 0}
              <p
                class="rounded-lg border border-dashed border-border px-3 py-2.5 text-center text-xs text-muted-foreground">
                {emptyReason}
              </p>
            {/if}
          {/if}
        {/if}
      {:else if workers.length === 0}
        <Empty.Root class="min-h-48 border border-dashed">
          <Empty.Header>
            <Empty.Title>{m.model_editor_no_workers_registered()}</Empty.Title>
            <Empty.Description>{m.model_editor_no_workers_hint()}</Empty.Description>
          </Empty.Header>
          <Empty.Content>
            <Button href="/admin/workers" variant="outline" size="sm">
              {m.model_editor_manage_workers()}
            </Button>
          </Empty.Content>
        </Empty.Root>
      {:else}
        <Field.Field orientation="vertical">
          <Field.Label for="batch-add-worker-select">{m.model_editor_target_source_worker()}</Field.Label>
          <SearchCombobox
            id="batch-add-worker-select"
            value={selectedWorkerId}
            options={workers.map(workerSearchOption)}
            selectedLabel={workers.find((worker) => worker.id === selectedWorkerId)?.name}
            placeholder={m.model_editor_choose_worker()}
            emptyText={m.model_editor_no_matching_workers()}
            ariaLabel={m.model_editor_target_source_worker()}
            onValueChange={handleWorkerChange} />
        </Field.Field>

        {#if selectedWorkerId}
          <div class="flex flex-wrap items-center gap-2">
            <InputGroup.Root class="min-w-0 flex-1">
              <InputGroup.Input
                type="search"
                aria-label={m.model_editor_batch_add_worker_search()}
                placeholder={m.model_editor_batch_add_worker_search()}
                bind:value={workerSearch} />
              <InputGroup.Addon><SearchIcon /></InputGroup.Addon>
            </InputGroup.Root>
            {#if selectableWorkerEntries.length > 0}
              <Button type="button" variant="outline" size="sm" onclick={toggleSelectAllWorkerModels}>
                {allSelectableWorkersChecked
                  ? m.model_editor_batch_add_deselect_all()
                  : m.model_editor_batch_add_select_all()}
              </Button>
            {/if}
          </div>

          {#if workerModelsError}
            <div
              role="alert"
              class="flex items-center justify-between gap-2 rounded-lg border border-destructive/40 bg-destructive/[0.04] px-3 py-2 text-xs text-destructive">
              <span>{m.model_editor_worker_models_load_failed({ error: workerModelsError })}</span>
              <Button
                type="button"
                variant="ghost"
                size="xs"
                onclick={() => {
                  fetchedWorkerInventories.delete(selectedWorkerId)
                  fetchWorkerInventory(selectedWorkerId)
                }}>
                {m.common_retry()}
              </Button>
            </div>
          {:else if loadingWorkerModels}
            <div
              class="flex min-h-40 items-center justify-center gap-2 rounded-lg border border-dashed border-border text-sm text-muted-foreground"
              role="status">
              <Spinner />
              <span>{m.model_editor_loading_worker_models()}</span>
            </div>
          {:else if workerModelEntries.length === 0}
            <Empty.Root class="min-h-40 border border-dashed">
              <Empty.Header>
                <Empty.Description>
                  {workerSearch.trim() ? m.model_editor_batch_add_worker_empty() : m.model_editor_no_worker_models()}
                </Empty.Description>
              </Empty.Header>
            </Empty.Root>
          {:else}
            <div class="divide-y rounded-lg border border-border bg-card">
              {#each workerModelEntries as entry (entry.compositeKey)}
                {@const checked = selectedWorkerModelKeys.has(entry.compositeKey)}
                {@const checkboxId = `batch-add-worker-model-${entry.item.engine_id}-${entry.item.model_id}`}
                {@const caps = workerModelCapabilityLabels(entry.item.capabilities)}
                {@const text = textModelMetadata(entry.item.capabilities)}
                {@const vramText = formatBinaryBytes(
                  entry.item.capabilities.estimated_vram_bytes ?? entry.item.disk_bytes,
                )}
                <label
                  for={checkboxId}
                  class={[
                    'flex items-start justify-between gap-3 px-3 py-2.5 text-sm transition-colors',
                    entry.selectable ? 'cursor-pointer hover:bg-muted/40' : 'cursor-not-allowed opacity-60',
                  ]}>
                  <div class="flex min-w-0 items-start gap-2.5">
                    <Checkbox
                      id={checkboxId}
                      class="mt-0.5"
                      disabled={!entry.selectable}
                      bind:checked={
                        () => entry.alreadyInRoute || checked,
                        (value: boolean) => toggleWorkerModel(entry.compositeKey, value)
                      } />
                    <div class="min-w-0 space-y-1">
                      <span class="block truncate font-medium text-foreground">
                        {entry.item.display_name?.trim() || entry.item.model_id}
                      </span>
                      <span class="block truncate font-technical text-xs text-muted-foreground">
                        {entry.item.engine_id} / {entry.item.model_id}
                      </span>
                      {#if text}
                        <span class="text-xs text-muted-foreground wrap-anywhere">
                          {m.workers_text_model_space({ space: text.space_id })}
                        </span>
                      {/if}
                      <div class="flex flex-wrap items-center gap-1.5">
                        <StatusIndicator
                          compact
                          tone={entry.ready ? 'healthy' : 'error'}
                          label={entry.ready
                            ? m.model_editor_worker_model_ready()
                            : m.model_editor_worker_model_unavailable()} />
                        <Badge variant="secondary" size="compact">
                          {entry.item.vram_state === 'loaded'
                            ? m.model_editor_worker_vram_loaded()
                            : m.model_editor_worker_vram_idle()}
                        </Badge>
                        {#if vramText}
                          <span class="font-technical text-xs text-muted-foreground tabular-nums">{vramText}</span>
                        {/if}
                        {#each caps as cap (cap)}
                          <Badge variant="outline" size="compact">{cap}</Badge>
                        {/each}
                      </div>
                    </div>
                  </div>
                  <div class="flex shrink-0 items-center gap-1.5">
                    {#if entry.alreadyInRoute}
                      <Badge variant="secondary">{m.model_editor_batch_add_worker_already_added()}</Badge>
                    {/if}
                  </div>
                </label>
              {/each}
            </div>
          {/if}
        {/if}
      {/if}
    </div>

    <Sheet.Footer>
      <span class="mr-auto text-xs text-muted-foreground tabular-nums">
        {m.model_editor_batch_add_selected_count({ count: activeSelectedCount })}
      </span>
      <Button type="button" variant="outline" onclick={() => guard.request(onClose)}>{m.common_cancel()}</Button>
      <Button type="button" disabled={activeSelectedCount === 0} onclick={handleSubmit}>
        {#if source === 'worker'}
          {activeSelectedCount === 1
            ? m.model_editor_batch_add_worker_submit_single()
            : m.model_editor_batch_add_worker_submit({ count: activeSelectedCount })}
        {:else}
          {activeSelectedCount === 1
            ? m.model_editor_batch_add_submit_single()
            : m.model_editor_batch_add_submit({ count: activeSelectedCount })}
        {/if}
      </Button>
    </Sheet.Footer>
  </Sheet.Content>
</Sheet.Root>

<DraftDiscardDialog {guard} />
