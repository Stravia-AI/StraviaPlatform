<script lang="ts">
import * as m from '#lib/paraglide/messages.js'
import SearchIcon from '@lucide/svelte/icons/search'
import { untrack } from 'svelte'
import { SvelteMap, SvelteSet } from 'svelte/reactivity'
import { admin } from '#lib/admin-client.js'
import type { Provider, ProviderModelSummary, RoutePurpose } from '#lib/types.js'
import {
  filterBatchAddCandidates,
  sameTypeProvidersForBatchAdd,
  type RouteTargetGroupScope,
} from '../route-targets-form.js'
import { Badge } from '#lib/components/ui/badge/index.js'
import { Button } from '#lib/components/ui/button/index.js'
import { Checkbox } from '#lib/components/ui/checkbox/index.js'
import * as Empty from '#lib/components/ui/empty/index.js'
import * as InputGroup from '#lib/components/ui/input-group/index.js'
import * as Sheet from '#lib/components/ui/sheet/index.js'
import { Spinner } from '#lib/components/ui/spinner/index.js'

interface Props {
  open: boolean
  sessionId: number
  model: string
  modelDisplayName: string
  providerType: string
  providerTypeLabel?: string
  scope: RouteTargetGroupScope
  layerNumber: number | null
  purpose: RoutePurpose | null
  providers: Provider[]
  existingProviderIds: ReadonlySet<string>
  existingInRouteIds: ReadonlySet<string>
  knownInventories: ReadonlyMap<string, ProviderModelSummary[]>
  onClose: () => void
  onSubmit: (providerIds: string[], loadedInventories: ReadonlyMap<string, ProviderModelSummary[]>) => void
}

let {
  open,
  sessionId,
  model,
  modelDisplayName,
  providerType,
  providerTypeLabel = '',
  scope,
  layerNumber,
  purpose,
  providers,
  existingProviderIds,
  existingInRouteIds,
  knownInventories,
  onClose,
  onSubmit,
}: Props = $props()

let search = $state('')
const selectedIds = new SvelteSet<string>()
const fetchedInventories = new SvelteMap<string, ProviderModelSummary[]>()
let loadingInventories = $state(false)
let failedInventoryCount = $state(0)
let lastSessionId = -1
let fetchGeneration = 0

function fetchMissingInventories(): void {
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

  const generation = ++fetchGeneration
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
    if (generation !== fetchGeneration) return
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

$effect(() => {
  if (!open) {
    fetchGeneration += 1
    loadingInventories = false
    return
  }
  if (sessionId === lastSessionId) return
  lastSessionId = sessionId
  search = ''
  selectedIds.clear()
  untrack(() => fetchMissingInventories())
})

const mergedInventories = $derived(
  new Map<string, ProviderModelSummary[]>([...fetchedInventories, ...knownInventories]),
)

const sameTypeProviders = $derived(sameTypeProvidersForBatchAdd(providers, providerType))
const otherSameTypeProvidersCount = $derived(
  sameTypeProviders.filter((provider) => !existingProviderIds.has(provider.id) && !existingInRouteIds.has(provider.id))
    .length,
)

const providerEntries = $derived(
  filterBatchAddCandidates({
    providers,
    providerType,
    model,
    purpose,
    existingInGroupIds: existingProviderIds,
    existingInRouteIds,
    inventories: mergedInventories,
    search,
  }),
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

function handleSubmit(): void {
  if (selectedIds.size === 0) return
  const loaded = new Map(
    [...selectedIds].flatMap((id) => {
      const inventory = mergedInventories.get(id)
      return Array.isArray(inventory) ? ([[id, inventory]] as const) : []
    }),
  )
  onSubmit([...selectedIds], loaded)
}
</script>

<Sheet.Root
  {open}
  onOpenChange={(nextOpen) => {
    if (!nextOpen) onClose()
  }}>
  <Sheet.Content
    side="right"
    data-slot="batch-add-sheet"
    class="w-full! gap-0 overflow-hidden p-0 sm:max-w-lg!"
    closeLabel={m.common_close()}>
    <Sheet.Header class="border-b pr-12">
      <Sheet.Title class="wrap-anywhere">{m.model_editor_batch_add_title({ model: modelDisplayName })}</Sheet.Title>
      {#if showTechnicalModelId}
        <p class="truncate font-technical text-xs text-muted-foreground">{model}</p>
      {/if}
      <div class="mt-1 flex flex-wrap items-center gap-1.5">
        <Badge variant={scope.enabled && layerNumber === 1 ? 'default' : 'secondary'}>{scopeLabel()}</Badge>
        {#if providerTypeLabel}
          <Badge variant="outline" data-slot="batch-add-provider-type">{providerTypeLabel}</Badge>
        {/if}
      </div>
      <Sheet.Description>
        {m.model_editor_batch_add_subtitle({ scope: scopeLabel() })}
      </Sheet.Description>
    </Sheet.Header>

    <div class="route-overlay-body flex flex-col gap-3">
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
                    <span class="block truncate font-medium text-foreground">{entry.provider.name}</span>
                    <span class="block truncate font-technical text-xs text-muted-foreground">{entry.provider.id}</span>
                  </div>
                </div>
                <div class="flex shrink-0 items-center gap-1.5">
                  {#if entry.alreadyInGroup}
                    <Badge variant="secondary">{m.model_editor_batch_add_already_in_group()}</Badge>
                  {:else if entry.alreadyInOtherScope}
                    <Badge variant="secondary">{m.model_editor_batch_add_in_other_scope()}</Badge>
                  {:else if entry.hasSyncedModel}
                    <Badge variant="outline" class="border-success/40 text-success">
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
    </div>

    <div class="route-overlay-footer">
      <span class="mr-auto text-xs text-muted-foreground tabular-nums">
        {m.model_editor_batch_add_selected_count({ count: selectedIds.size })}
      </span>
      <Button type="button" variant="outline" onclick={onClose}>{m.common_cancel()}</Button>
      <Button type="button" disabled={selectedIds.size === 0} onclick={handleSubmit}>
        {selectedIds.size === 1
          ? m.model_editor_batch_add_submit_single()
          : m.model_editor_batch_add_submit({ count: selectedIds.size })}
      </Button>
    </div>
  </Sheet.Content>
</Sheet.Root>
