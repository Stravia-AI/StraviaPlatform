<script lang="ts">
import * as m from '#lib/paraglide/messages.js'
import { goto } from '$app/navigation'
import { resolve } from '$app/paths'
import { createQuery, useQueryClient } from '@tanstack/svelte-query'
import { renderSnippet } from '@tanstack/svelte-table'
import ExternalLinkIcon from '@lucide/svelte/icons/external-link'
import MoreHorizontalIcon from '@lucide/svelte/icons/more-horizontal'
import PlusIcon from '@lucide/svelte/icons/plus'
import SearchIcon from '@lucide/svelte/icons/search'
import { toast } from 'svelte-sonner'
import { admin, invalidateRouteCatalogs } from '#lib/admin-client.js'
import { isResourceConflictError } from '#lib/auth.js'
import { localizeBackendErrorMessage } from '#lib/backend-error.js'
import { getDataTableLabels } from '#lib/data-table-labels.js'
import { experimentalFeatures } from '#lib/experimental-features.svelte.js'
import { effectiveModelDisplayName, routePurposeLabels, sortLogicalModels } from '#lib/logical-model.js'
import { formatSpecificationTokens } from '#lib/model-specification.js'
import { openExternalUrl } from '#lib/open-external.js'

import {
  formatRouteDestinations,
  routeDestinationSeverity,
  summarizeRouteDestinations,
  type RouteDestinationSummary,
} from '#lib/route-destinations.js'
import { cn } from '#lib/utils.js'
import type { ResourceBlocker, Route } from '#lib/types.js'
import PageHeader from '#lib/components/page-header.svelte'
import RequestFailure from '#lib/components/request-failure.svelte'
import ResourceConflictDialog from '#lib/components/ResourceConflictDialog.svelte'
import StatusIndicator from '#lib/components/status-indicator.svelte'
import TechnicalValue from '#lib/components/technical-value.svelte'
import * as AlertDialog from '#lib/components/ui/alert-dialog/index.js'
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

const modelPickerUrl = 'https://model-picker.stravia.cn/'
const queryClient = useQueryClient()
const workersEnabled = $derived(experimentalFeatures.isEnabled('workers'))
const modelsQuery = createQuery(() => ({ queryKey: ['models'], queryFn: admin.models.list }))
const providersQuery = createQuery(() => ({ queryKey: ['providers'], queryFn: admin.providers.list }))
const workersQuery = createQuery(() => ({
  queryKey: ['workers'],
  queryFn: admin.workers.list,
  enabled: workersEnabled,
}))
const apiKeysQuery = createQuery(() => ({ queryKey: ['api-keys'], queryFn: admin.apiKeys.list }))
const projectsQuery = createQuery(() => ({ queryKey: ['projects'], queryFn: admin.projects.list }))

const mediaUnderstandingQuery = createQuery(() => ({
  queryKey: ['media-understanding-config'],
  queryFn: admin.mediaUnderstanding.get,
}))

let query = $state('')
let deleteTarget = $state<Route>()
let deleteOpen = $state(false)
let actingModelId = $state<string>()
let conflictOpen = $state(false)
let conflictRoute = $state<Route>()
let conflictBlockers = $state<ResourceBlocker[]>([])
let conflictRetrying = $state(false)

const models = $derived(sortLogicalModels(modelsQuery.data ?? []))
const providers = $derived(providersQuery.data ?? [])
const workers = $derived(workersEnabled ? (workersQuery.data ?? []) : [])
const hasBackends = $derived(providers.length > 0 || workers.length > 0)
const providerNames = $derived(new Map(providers.map((provider) => [provider.id, provider.name])))
const workerNames = $derived(new Map(workers.map((worker) => [worker.id, worker.name])))
const normalizedQuery = $derived(query.trim().toLocaleLowerCase())
const visibleModels = $derived(
  normalizedQuery ? models.filter((model) => modelSearchText(model).includes(normalizedQuery)) : models,
)
// 只有一个供应商时直接进入它的模型清单；否则先到供应商列表选择。
const providerModelsHref = $derived(
  providers.length === 1 ? `/admin/providers/${encodeURIComponent(providers[0].id)}?view=models` : '/admin/providers',
)

// 先读取全部查询状态，避免短路跳过订阅后错过先完成的依赖。
const resourcesPending = $derived.by(() => {
  const models = modelsQuery.isPending
  const providers = providersQuery.isPending
  return models || providers
})
const resourcesFetching = $derived.by(() => {
  const models = modelsQuery.isFetching
  const providers = providersQuery.isFetching
  return models || providers
})
const resourceError = $derived.by(() => {
  const models = modelsQuery.error
  const providers = providersQuery.error

  return models ?? providers
})
const resourcesEmpty = $derived(
  !resourcesPending && modelsQuery.data !== undefined && providersQuery.data !== undefined && models.length === 0,
)

const apiKeys = $derived(apiKeysQuery.data ?? [])
const projects = $derived(projectsQuery.data ?? [])
const projectsById = $derived(new Map(projects.map((project) => [project.id, project])))
const modelTableLabels = $derived({
  ...getDataTableLabels(),
  search: m.models_table_search(),
  noResults: m.models_table_no_results(),
})
const modelColumnHelper = createDataTableColumnHelper<Route>()

const modelColumns = modelColumnHelper.columns([
  modelColumnHelper.accessor((model) => effectiveModelDisplayName(model), {
    id: 'display-name',
    header: () => m.models_display_name(),
    cell: (context) => renderSnippet(modelDisplayNameCell, context),
    meta: { label: () => m.models_display_name(), width: 'fill' },
    size: 140,
  }),
  modelColumnHelper.display({
    id: 'purpose',
    header: () => m.route_purpose_label(),
    cell: (context) => renderSnippet(purposeState, context.row.original),
    enableSorting: false,
    meta: { label: () => m.route_purpose_label(), width: 'compact' },
    size: 100,
  }),
  modelColumnHelper.accessor('model_id', {
    header: () => m.models_client_model_id(),
    cell: (context) => renderSnippet(modelIdCell, context),
    meta: { label: () => m.models_client_model_id() },
    size: 190,
  }),
  modelColumnHelper.accessor('context_window', {
    header: () => m.model_specification_context(),
    cell: (context) => renderSnippet(modelContextCell, context),
    meta: { label: () => m.model_specification_context(), align: 'end', width: 'compact' },
    size: 130,
  }),
  // 按严重度排序：表格默认顺序已按名称排好，稳定排序使同级保持名称顺序。
  modelColumnHelper.accessor((model) => routeDestinationSeverity(destinationSummary(model)), {
    id: 'destinations',
    header: () => m.models_destinations(),
    cell: (context) => renderSnippet(modelDestinationsCell, context),
    meta: { label: () => m.models_destinations(), width: 'fill' },
    size: 200,
  }),
  modelColumnHelper.accessor('is_enabled', {
    header: () => m.common_status(),
    cell: (context) => renderSnippet(modelStatusCell, context),
    meta: { label: () => m.common_status(), width: 'compact' },
    size: 130,
  }),
  modelColumnHelper.display({
    id: 'actions',
    header: () => m.common_actions(),
    cell: (context) => renderSnippet(modelActionsCell, context),
    enableHiding: false,
    enableSorting: false,
    meta: { label: () => m.common_actions(), align: 'end', exportable: false, width: 'compact' },
    size: 64,
  }),
])

function purposeLabel(model: Route): string {
  return model.purpose ? routePurposeLabels[model.purpose]() : m.route_purpose_missing()
}

function modelSearchText(model: Route): string {
  const fields = [
    effectiveModelDisplayName(model),
    model.model_id,
    model.id,
    model.is_enabled ? m.common_enabled_status() : m.common_disabled_status(),
    model.purpose,
    purposeLabel(model),
  ]
  for (const target of model.targets) {
    if (target.backend_kind === 'worker') {
      fields.push(
        target.model,
        target.model_name ?? '',
        target.worker_id,
        target.engine_id,
        workerNames.get(target.worker_id) ?? '',
      )
    } else {
      fields.push(
        target.model,
        target.model_name ?? '',
        target.provider_id,
        providerNames.get(target.provider_id) ?? '',
      )
    }
  }
  return fields.join(' ').toLocaleLowerCase()
}

function getModelRowId(model: Route): string {
  return model.id
}

const routeDependenciesUnavailable = $derived(
  apiKeysQuery.isPending ||
    apiKeysQuery.isError ||
    projectsQuery.isPending ||
    projectsQuery.isError ||
    mediaUnderstandingQuery.isPending ||
    mediaUnderstandingQuery.isError,
)

const deleteApiKeyReferences = $derived(
  deleteTarget
    ? apiKeys.filter((apiKey) => {
        const project = projectsById.get(apiKey.project_id)
        return Boolean(project && !project.allow_all_models && project.model_ids.includes(deleteTarget!.id))
      })
    : [],
)

const deletesWebSearchRoute = $derived(Boolean(deleteTarget?.web_search_bound))
const deletesImageUnderstandingRoute = $derived(
  Boolean(deleteTarget && mediaUnderstandingQuery.data?.image.model_id === deleteTarget.id),
)
const deletesAudioUnderstandingRoute = $derived(
  Boolean(deleteTarget && mediaUnderstandingQuery.data?.audio.model_id === deleteTarget.id),
)

function destinationSummary(model: Route): RouteDestinationSummary {
  return summarizeRouteDestinations(model, providers, workers)
}

function openModel(model: Route, event: MouseEvent): void {
  if (event.target instanceof Element && event.target.closest('a, button, [role="button"]')) return
  void goto(resolve(`admin/models/${encodeURIComponent(model.model_id)}`))
}

function handleModelTableRowClick({ event, original }: DataTableRowPointerEvent<Route>): void {
  openModel(original, event)
}

function askDelete(model: Route): void {
  deleteTarget = model
  deleteOpen = true
}

async function toggleModel(model: Route): Promise<void> {
  actingModelId = model.id
  try {
    await admin.models.update(model.model_id, { is_enabled: !model.is_enabled })
    await invalidateRouteCatalogs(queryClient)
  } catch (error) {
    toast.error(localizeBackendErrorMessage(error))
  } finally {
    actingModelId = undefined
  }
}

async function performDelete(target: Route): Promise<boolean> {
  actingModelId = target.id
  try {
    await admin.models.delete(target.model_id)
    await Promise.all([
      invalidateRouteCatalogs(queryClient),
      queryClient.invalidateQueries({ queryKey: ['api-keys'] }),
      queryClient.invalidateQueries({ queryKey: ['web-search-config'] }),
      queryClient.invalidateQueries({ queryKey: ['media-understanding-config'] }),
    ])
    deleteOpen = false
    deleteTarget = undefined
    conflictOpen = false
    conflictRoute = undefined
    conflictBlockers = []
    toast.success(m.models_model_deleted())
    return true
  } catch (error) {
    if (isResourceConflictError(error)) {
      deleteOpen = false
      conflictRoute = target
      conflictBlockers = error.blockers
      conflictOpen = true
      return false
    }
    toast.error(localizeBackendErrorMessage(error))
    return false
  } finally {
    actingModelId = undefined
  }
}

async function deleteModel(): Promise<void> {
  if (!deleteTarget) return
  await performDelete(deleteTarget)
}

async function retryConflictDelete(): Promise<void> {
  if (!conflictRoute) return
  conflictRetrying = true
  try {
    await performDelete(conflictRoute)
  } finally {
    conflictRetrying = false
  }
}
</script>

<svelte:head><title>{m.common_models()} · Stravia</title></svelte:head>

{#snippet pageActions()}
  <Button type="button" variant="outline" onclick={() => void openExternalUrl(modelPickerUrl)}>
    <ExternalLinkIcon data-icon="inline-start" />{m.models_model_picker()}
  </Button>
  {#if models.length > 0}
    <Button
      href="/admin/models/new"
      disabled={!hasBackends || (providersQuery.isPending && (!workersEnabled || workersQuery.isPending))}>
      <PlusIcon data-icon="inline-start" />{m.common_add_model()}
    </Button>
  {/if}
{/snippet}

{#snippet modelActions(model: Route)}
  <DropdownMenu.Root>
    <DropdownMenu.Trigger>
      {#snippet child({ props })}
        <Button
          {...props}
          size="icon"
          variant="ghost"
          aria-label={m.models_more_actions_value({ name: effectiveModelDisplayName(model) })}>
          <MoreHorizontalIcon />
        </Button>
      {/snippet}
    </DropdownMenu.Trigger>
    <DropdownMenu.Content class="w-48" align="end">
      <DropdownMenu.Group>
        <DropdownMenu.Item onSelect={() => void toggleModel(model)} disabled={actingModelId === model.id}>
          {model.is_enabled ? m.models_disable_model() : m.models_enable_model()}
        </DropdownMenu.Item>
      </DropdownMenu.Group>
      <DropdownMenu.Separator />
      <DropdownMenu.Group>
        <DropdownMenu.Item variant="destructive" onSelect={() => askDelete(model)}>
          {m.models_delete_model()}
        </DropdownMenu.Item>
      </DropdownMenu.Group>
    </DropdownMenu.Content>
  </DropdownMenu.Root>
{/snippet}

{#snippet modelDisplayNameCell(context: DataTableCellContext<Route>)}
  <span class="block truncate font-medium">{effectiveModelDisplayName(context.row.original)}</span>
{/snippet}

{#snippet purposeState(model: Route)}
  <span class={['block text-xs', !model.purpose && 'text-warning']}>
    {purposeLabel(model)}
  </span>
  {#if model.targets.some((target) => target.purpose_mismatch)}
    <span class="block text-xs whitespace-normal text-warning">{m.route_purpose_mismatch()}</span>
  {/if}
{/snippet}

{#snippet modelIdCell(context: DataTableCellContext<Route>)}
  <TechnicalValue value={context.row.original.model_id} copyable />
{/snippet}

{#snippet modelContextCell(context: DataTableCellContext<Route>)}
  {@const value = context.row.original.context_window}
  <span class="font-technical tabular-nums">
    {value == null ? m.model_specification_not_registered() : formatSpecificationTokens(value)}
  </span>
{/snippet}

{#snippet modelDestinations(model: Route)}
  {@const summary = destinationSummary(model)}
  {@const text = formatRouteDestinations(summary)}
  <div class="min-w-0">
    <span
      class={cn('block truncate', !summary.preferred && 'text-warning', !model.is_enabled && 'text-muted-foreground')}>
      {text.primary}
    </span>
    {#if text.details.length > 0}
      <span class="block truncate text-xs text-muted-foreground">
        {#each text.details as detail, index (detail.text)}
          {#if index > 0}<span aria-hidden="true"> · </span>{/if}<span
            class={cn(detail.tone === 'warning' && 'text-warning')}>
            {detail.text}
          </span>
        {/each}
      </span>
    {/if}
  </div>
{/snippet}

{#snippet modelDestinationsCell(context: DataTableCellContext<Route>)}
  {@render modelDestinations(context.row.original)}
{/snippet}

{#snippet modelStatusCell(context: DataTableCellContext<Route>)}
  {@const model = context.row.original}
  <StatusIndicator
    compact
    label={model.is_enabled ? m.common_enabled_status() : m.common_disabled_status()}
    tone={model.is_enabled ? 'healthy' : 'neutral'} />
{/snippet}

{#snippet modelActionsCell(context: DataTableCellContext<Route>)}
  <div class="flex justify-end gap-1">{@render modelActions(context.row.original)}</div>
{/snippet}

<div class={['route-page', resourcesEmpty ? 'route-page-empty' : 'models-page']}>
  <PageHeader title={m.common_models()} actions={pageActions} />

  <section class="route-section models-workspace" aria-labelledby="model-route-table-title">
    <h2 id="model-route-table-title" class="sr-only">{m.models_configured_models()}</h2>

    {#if resourceError}
      <RequestFailure
        title={m.models_models_not_loaded()}
        message={localizeBackendErrorMessage(resourceError)}
        retry={() => Promise.all([modelsQuery.refetch(), providersQuery.refetch()])}
        retrying={resourcesFetching} />
    {/if}

    {#if resourcesPending}
      <div class="flex flex-col border-y" aria-label={m.models_loading_models()}>
        {#each Array(5) as _, index (index)}<div
            class="grid grid-cols-[2fr_1fr_3fr_1fr] gap-4 border-b p-3 last:border-b-0">
            <Skeleton class="h-6" /><Skeleton class="h-6" /><Skeleton class="h-6" /><Skeleton class="h-6" />
          </div>{/each}
      </div>
    {:else if resourcesEmpty}
      <Empty.Root class="mx-auto my-auto w-full max-w-xl py-10">
        <Empty.Header>
          <Empty.Title>
            {!hasBackends
              ? workersEnabled
                ? m.models_empty_no_backends()
                : m.models_connect_model_service_first()
              : m.models_no_models_configured()}
          </Empty.Title>
          <Empty.Description>
            {!hasBackends
              ? workersEnabled
                ? m.models_empty_no_backends_description()
                : m.models_connect_ai_service_adding_model()
              : m.models_empty_description()}
          </Empty.Description>
        </Empty.Header>
        <Empty.Content>
          {#if !hasBackends}
            <Button href="/admin/providers">{m.models_go_model_services()}</Button>
            {#if workersEnabled}
              <Button href="/admin/workers" variant="outline">{m.model_editor_manage_workers()}</Button>
            {/if}
          {:else if providers.length > 0}
            <Button href={providerModelsHref}>{m.models_browse_provider_models()}</Button>
            <Button href="/admin/models/new" variant="outline">{m.models_add_manually()}</Button>
          {:else}
            <Button href="/admin/models/new">{m.common_add_model()}</Button>
            {#if workersEnabled}
              <Button href="/admin/workers" variant="outline">{m.model_editor_manage_workers()}</Button>
            {/if}
          {/if}
        </Empty.Content>
      </Empty.Root>
    {:else if modelsQuery.data !== undefined && providersQuery.data !== undefined}
      <div class="route-desktop-table min-h-0 flex-1">
        <DataTable
          workbench
          stickyHeader
          data={models}
          columns={modelColumns}
          labels={modelTableLabels}
          getRowId={getModelRowId}
          ariaLabel={m.models_configured_models()}
          globalFilterEnabled
          bind:globalFilter={query}
          globalFilterText={modelSearchText}
          globalFilterPlaceholder={m.models_table_search()}
          size="small"
          stripedRows
          sortMode="multiple"
          resizableColumns
          stateKey="stravia:models:table-v1"
          onRowClick={handleModelTableRowClick} />
      </div>
      <div class="route-mobile-list">
        <InputGroup.Root class="mb-3 w-full min-w-0">
          <InputGroup.Input
            bind:value={query}
            aria-label={m.models_table_search()}
            placeholder={m.models_table_search()} />
          <InputGroup.Addon><SearchIcon /></InputGroup.Addon>
        </InputGroup.Root>
        {#each visibleModels as model (model.id)}
          <div class="route-mobile-row">
            <div class="min-w-0">
              <a
                class="block truncate font-medium"
                href={resolve(`admin/models/${encodeURIComponent(model.model_id)}`)}>
                {effectiveModelDisplayName(model)}
              </a>

              <TechnicalValue value={model.model_id} copyable />
              <dl class="mt-1 flex min-w-0 items-start gap-1.5">
                <dt class="shrink-0 text-xs text-muted-foreground">{m.route_purpose_label()}</dt>
                <dd class="min-w-0">{@render purposeState(model)}</dd>
              </dl>
              <p class="mt-1 text-xs text-muted-foreground">
                {m.model_specification_context()}:
                <span class="font-technical tabular-nums">
                  {model.context_window == null
                    ? m.model_specification_not_registered()
                    : formatSpecificationTokens(model.context_window)}
                </span>
              </p>
              <div class="mt-1 text-sm">{@render modelDestinations(model)}</div>
              <StatusIndicator
                class="mt-1"
                compact
                label={model.is_enabled ? m.common_enabled_status() : m.common_disabled_status()}
                tone={model.is_enabled ? 'healthy' : 'neutral'} />
            </div>
            <div class="flex items-start gap-1">{@render modelActions(model)}</div>
          </div>
        {:else}
          <p class="py-6 text-center text-sm text-muted-foreground" role="status">{m.models_table_no_results()}</p>
        {/each}
      </div>
    {/if}
  </section>
</div>

<AlertDialog.Root bind:open={deleteOpen}>
  <AlertDialog.Content>
    <AlertDialog.Header>
      <AlertDialog.Title>
        {m.models_delete_named_model({
          name: deleteTarget ? effectiveModelDisplayName(deleteTarget) : m.common_model(),
        })}
      </AlertDialog.Title>
      <AlertDialog.Description>
        {m.models_removed_service_destinations({ count: deleteTarget?.targets.length ?? 0 })}
      </AlertDialog.Description>
    </AlertDialog.Header>
    <div class="flex flex-col gap-3 rounded-lg border p-3">
      {#if routeDependenciesUnavailable}
        <p class="text-sm text-destructive">
          {m.models_stravia_not_check_everything_uses_model_try_again()}
        </p>
      {/if}
      <div>
        <p class="font-medium">
          {m.models_removed_api_key_permissions({ count: deleteApiKeyReferences.length })}
        </p>
        {#if deleteApiKeyReferences.length > 0}
          <ul class="mt-1 list-disc pl-5 text-sm text-muted-foreground">
            {#each deleteApiKeyReferences as apiKey (apiKey.id)}<li>{apiKey.name}</li>{/each}
          </ul>
        {/if}
      </div>
      {#if deletesWebSearchRoute}
        <p class="text-sm text-warning">
          {m.models_web_search_no_longer_has_model()}
        </p>
      {/if}
      {#if deletesImageUnderstandingRoute}
        <p class="text-sm text-warning">
          {m.models_image_understanding_no_longer_have_model_use()}
        </p>
      {/if}
      {#if deletesAudioUnderstandingRoute}
        <p class="text-sm text-warning">
          {m.models_audio_understanding_no_longer_have_model_use()}
        </p>
      {/if}
    </div>
    <AlertDialog.Footer>
      <AlertDialog.Cancel>{m.common_cancel()}</AlertDialog.Cancel>
      <AlertDialog.Action
        variant="destructive"
        disabled={routeDependenciesUnavailable}
        onclick={() => void deleteModel()}>
        {m.models_delete_model_label()}
      </AlertDialog.Action>
    </AlertDialog.Footer>
  </AlertDialog.Content>
</AlertDialog.Root>

<ResourceConflictDialog
  bind:open={conflictOpen}
  title={conflictRoute
    ? m.resource_conflict_delete_route_title({ name: effectiveModelDisplayName(conflictRoute) })
    : undefined}
  blockers={conflictBlockers}
  retrying={conflictRetrying}
  onRetry={retryConflictDelete} />

<style>
.models-page {
  /* 与壳层一致，标题按内容占位，其余高度留给模型列表。 */
  height: calc(100svh - 5rem);
}
.models-workspace {
  display: flex;
  flex: 1;
  min-height: 24rem;
  flex-direction: column;
}
@container route-page (max-width: 52rem) {
  .models-workspace {
    flex: none;
    min-height: 0;
  }
}
@media (max-width: 767px) {
  .models-page {
    height: calc(100svh - 4.5rem);
  }
}
</style>
