<script lang="ts">
import * as m from '#lib/paraglide/messages.js'
import { goto } from '$app/navigation'
import { resolve } from '$app/paths'
import { createQuery, useQueryClient } from '@tanstack/svelte-query'
import { renderSnippet } from '@tanstack/svelte-table'
import ExternalLinkIcon from '@lucide/svelte/icons/external-link'
import MoreHorizontalIcon from '@lucide/svelte/icons/more-horizontal'
import PlusIcon from '@lucide/svelte/icons/plus'
import ResourceToolbar from '#lib/components/resource-toolbar.svelte'
import ResourceNoResults from '#lib/components/resource-no-results.svelte'
import { createResourceSearch, enabledFilter, type ResourceFilter } from '#lib/resource-search.svelte.js'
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
  destinationFailureLabels,
  routeDestinationSeverity,
  summarizeRouteDestinations,
} from '#lib/route-destinations.js'
import ModelMark from '#lib/components/model-mark.svelte'
import { liveStatsWindow } from '#lib/stats-window.js'
import type { ResourceBlocker, Route } from '#lib/types.js'
import PageHeader from '#lib/components/page-header.svelte'
import RoutePage from '#lib/components/route-page.svelte'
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
  type DataTableController,
  type DataTableRowPointerEvent,
} from '#lib/components/ui/data-table/index.js'

import * as DropdownMenu from '#lib/components/ui/dropdown-menu/index.js'
import * as Empty from '#lib/components/ui/empty/index.js'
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

let table = $state<DataTableController<Route>>()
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
const workersById = $derived(new Map(workers.map((worker) => [worker.id, worker])))
const requestsQuery = createQuery(() => ({
  queryKey: ['stats-models', 'route-requests-24h'],
  queryFn: () => admin.stats.models(liveStatsWindow(86_400_000), undefined, 'route'),
  enabled: models.length > 0,
}))
const requests = $derived(
  new Map(
    (requestsQuery.data ?? []).flatMap((row) =>
      row.model_id && !row.deleted ? [[row.model_id, row.request_count] as const] : [],
    ),
  ),
)
const search = createResourceSearch({
  scope: () => 'admin/models',
  rows: () => models,
  text: modelSearchText,
  filters: modelFilters,
})
const visibleModels = $derived(
  table
    ?.getTable()
    .getCenterRows()
    .map((row) => row.original) ?? search.rows,
)
// 只有一个供应商时直接进入它的模型清单；否则先到供应商列表选择。
const providerModelsHref = $derived(
  providers.length === 1 ? `/admin/providers/${encodeURIComponent(providers[0].id)}?view=models` : '/admin/providers',
)

// 有模型时先列出身份；空目录的创建指引才需要等所有后端。
// 分别订阅，避免短路时错过先完成的查询。
const resourceStatus = $derived.by(() => {
  const modelStatus = modelsQuery.status
  const providerStatus = providersQuery.status
  const workerStatus = workersEnabled ? workersQuery.status : 'success'
  if (models.length > 0 || modelStatus === 'error') return 'ready'
  if (modelStatus === 'pending' || providerStatus === 'pending' || workerStatus === 'pending') return 'pending'
  if (providerStatus === 'error' || workerStatus === 'error') return 'error'
  return 'empty'
})
const resourcesEmpty = $derived(resourceStatus === 'empty')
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
    size: 222,
    enableHiding: false,
  }),
  // 客户端 ID 与展示名联读，保留按 ID 单独排序。
  modelColumnHelper.accessor('model_id', {
    header: () => m.models_client_model_id(),
    meta: { label: () => m.models_client_model_id() },
    enableHiding: false,
  }),
  modelColumnHelper.accessor((model) => destinationState(model).severity, {
    id: 'destinations',
    header: () => m.models_destinations(),
    cell: (context) => renderSnippet(modelDestinations, context.row.original),
    meta: { label: () => m.models_destinations(), width: 'fill' },
    size: 250,
  }),
  modelColumnHelper.display({
    id: 'purpose',
    header: () => m.route_purpose_label(),
    cell: (context) => renderSnippet(purposeState, context.row.original),
    enableSorting: false,
    meta: { label: () => m.route_purpose_label(), width: 'compact' },
    size: 76,
  }),
  modelColumnHelper.accessor('context_window', {
    header: () => m.model_specification_context(),
    cell: (context) => renderSnippet(modelContext, context.row.original),
    meta: { label: () => m.model_specification_context(), align: 'end', width: 'compact' },
    size: 92,
  }),
  modelColumnHelper.accessor('is_enabled', {
    header: () => m.common_status(),
    cell: (context) => renderSnippet(modelStatus, context.row.original),
    meta: { label: () => m.common_status(), width: 'compact' },
    size: 92,
  }),
  modelColumnHelper.display({
    id: 'actions',
    header: () => m.common_actions(),
    cell: (context) => renderSnippet(modelActionsCell, context),
    enableHiding: false,
    enableSorting: false,
    meta: { label: () => m.common_actions(), align: 'end', exportable: false, width: 'compact' },
    size: 60,
  }),
])

function purposeLabel(model: Route): string {
  return model.purpose ? routePurposeLabels[model.purpose]() : m.route_purpose_missing()
}

const destinationOptions = $derived({
  available: { id: 'available', label: m.resource_available(), tone: 'healthy' },
  partial: { id: 'partial', label: m.resource_partial(), tone: 'warning' },
  fallback: { id: 'fallback', label: m.resource_fallback(), tone: 'warning' },
  unavailable: { id: 'unavailable', label: m.resource_unavailable(), tone: 'error', quick: true },
  none: { id: 'none', label: m.resource_no_targets(), tone: 'neutral' },
  unknown: { id: 'unknown', label: m.resource_unknown_targets(), tone: 'neutral' },
  failed: { id: 'failed', label: m.models_target_status_failed(), tone: 'neutral' },
} as const)

function summarizeModel(model: Route) {
  let enabled = 0
  let missing = false
  let failed = false
  let mismatch = false
  for (const target of model.targets) {
    if (!target.enabled) continue
    enabled++
    mismatch ||= target.purpose_mismatch
    if (target.backend_kind === 'worker') {
      failed ||= workersEnabled && workersQuery.isError
      const worker = workersById.get(target.worker_id)
      missing ||= !worker?.admin_state || !worker.connection_state
    } else {
      failed ||= providersQuery.isError
      missing ||= !providerNames.has(target.provider_id)
    }
  }
  if (!enabled || missing || failed) {
    const option = !enabled ? destinationOptions.none : failed ? destinationOptions.failed : destinationOptions.unknown
    return { ...option, severity: -1, details: '' }
  }
  const summary = summarizeRouteDestinations(model, providers, workers)
  const severity = routeDestinationSeverity(summary)
  const option = destinationOptions[(['available', 'partial', 'fallback', 'unavailable'] as const)[severity]]
  const preferred = summary.preferred
  const available = (preferred?.kind === 'multiple' ? preferred.count : preferred ? 1 : 0) + summary.fallbackTargets
  const details = !preferred
    ? destinationFailureLabels(summary.unavailableReasons).join(' · ')
    : mismatch
      ? m.route_purpose_mismatch()
      : ''
  return { ...option, severity, details, label: enabled > 1 ? `${option.label} ${available}/${enabled}` : option.label }
}

const summaries = $derived(new Map(models.map((model) => [model.id, summarizeModel(model)])))
function destinationState(model: Route) {
  return summaries.get(model.id)!
}

function modelProviders(model: Route) {
  return Array.from(
    new Set(model.targets.flatMap((target) => (target.backend_kind === 'worker' ? [] : [target.provider_id]))),
  )
}

function inputCapability(model: Route) {
  if (model.supports_image_input === true) return 'image'
  if (model.supports_image_input === false && model.purpose === 'inference') return 'text'
}

function modelFilters(): ResourceFilter<Route>[] {
  const providerIds = new Set(models.flatMap(modelProviders))
  const purposes = new Map(models.map((model) => [model.purpose ?? 'missing', purposeLabel(model)]))
  const states = new Set(models.map((model) => destinationState(model).id))
  return [
    {
      id: 'targets',
      label: m.resource_targets(),
      options: Object.values(destinationOptions).filter(
        (option) => option.id === 'unavailable' || states.has(option.id),
      ),
      values: (model) => destinationState(model).id,
    },
    {
      id: 'input',
      label: m.resource_input(),
      options: [
        { id: 'image', label: m.resource_images(), quick: true },
        { id: 'text', label: m.resource_text_only() },
      ],
      values: inputCapability,
    },
    {
      id: 'context',
      label: m.model_specification_context(),
      options: [
        { id: 'long', label: m.resource_long_context(), quick: true },
        { id: 'short', label: m.resource_short_context() },
      ],
      values: (model) => (model.context_window == null ? null : model.context_window >= 200000 ? 'long' : 'short'),
    },
    {
      id: 'providers',
      label: m.common_model_service(),
      picker: { placeholder: m.model_changes_all_services(), emptyText: m.common_no_matching_providers() },
      options: Array.from(providerIds, (id) => ({ id, label: providerNames.get(id) ?? id })),
      values: modelProviders,
    },
    {
      id: 'purpose',
      label: m.route_purpose_label(),
      options: Array.from(purposes, ([id, label]) => ({ id, label })),
      values: (model) => model.purpose ?? 'missing',
    },
    enabledFilter(models, (model) => model.is_enabled),
  ]
}

function modelSearchText(model: Route): string {
  const fields = [
    effectiveModelDisplayName(model),
    model.model_id,
    model.id,
    model.is_enabled ? m.common_enabled_status() : m.common_disabled_status(),
    model.purpose,
    purposeLabel(model),
    destinationState(model).label,
    model.context_window,
    model.context_window == null ? '' : formatSpecificationTokens(model.context_window),
    inputCapability(model) === 'image'
      ? m.resource_images()
      : inputCapability(model) === 'text'
        ? m.resource_text_only()
        : '',
    model.targets.some((target) => target.purpose_mismatch) ? m.route_purpose_mismatch() : '',
  ]
  for (const target of model.targets) {
    if (target.backend_kind === 'worker') {
      fields.push(
        target.model,
        target.model_name ?? '',
        target.worker_id,
        target.engine_id,
        workersById.get(target.worker_id)?.name ?? '',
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
  return fields.join(' ')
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

function modelPath(model: Route): string {
  return `admin/models/${encodeURIComponent(model.model_id)}`
}

function openModel(model: Route, event: MouseEvent): void {
  if (event.target instanceof Element && event.target.closest('a, button, [role="button"]')) return
  void goto(resolve(modelPath(model)))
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

{#snippet modelName(model: Route)}
  <a class="block justify-start! font-medium wrap-anywhere hover:underline" href={resolve(modelPath(model))}>
    {effectiveModelDisplayName(model)}
  </a>
{/snippet}

{#snippet modelId(model: Route)}
  <TechnicalValue value={model.model_id} copyable class="wrap-anywhere whitespace-normal text-muted-foreground" />
{/snippet}

{#snippet modelDisplayNameCell(context: DataTableCellContext<Route>)}
  {@const model = context.row.original}
  <div class="flex items-start gap-2">
    <ModelMark modelId={model.model_id} />
    <div class="min-w-0">{@render modelName(model)}{@render modelId(model)}</div>
  </div>
{/snippet}

{#snippet purposeState(model: Route)}
  <span class={['block text-xs font-medium', !model.purpose && 'text-warning']}>{purposeLabel(model)}</span>
{/snippet}

{#snippet modelContext(model: Route)}
  <span class="font-technical tabular-nums">
    {model.context_window == null
      ? m.model_specification_not_registered()
      : formatSpecificationTokens(model.context_window)}
  </span>
{/snippet}

{#snippet modelDestinations(model: Route)}
  {@const state = destinationState(model)}
  {@const capability = inputCapability(model)}
  {@const count = requestsQuery.isError ? undefined : requests.get(model.id)}
  <div class="flex min-w-0 flex-col items-start gap-1.5 text-xs">
    <a
      href={resolve(modelPath(model))}
      aria-label={`${state.label} · ${model.model_id}`}
      class="flex max-w-full flex-wrap items-center justify-start! gap-x-2 tabular-nums hover:underline">
      <StatusIndicator compact label={state.label} tone={state.tone} />
      {#if state.details}<span class="border-s ps-2 text-muted-foreground">{state.details}</span>{/if}
    </a>
    {#if capability || count != null}
      <span class="text-muted-foreground tabular-nums">
        {#if capability}{capability === 'image'
            ? m.models_image_input()
            : m.models_text_input()}{/if}{#if capability && count != null}<span class="mx-1">
            ·
          </span>{/if}{#if count != null}{m.models_requests_day({ count })}{/if}
      </span>
    {/if}
  </div>
{/snippet}

{#snippet modelStatus(model: Route)}
  <StatusIndicator
    compact
    label={model.is_enabled ? m.common_enabled_status() : m.common_disabled_status()}
    tone={model.is_enabled ? 'healthy' : 'neutral'} />
{/snippet}

{#snippet modelActionsCell(context: DataTableCellContext<Route>)}
  <div class="flex justify-end gap-1">{@render modelActions(context.row.original)}</div>
{/snippet}

<RoutePage variant="table" resource="list" empty={resourcesEmpty}>
  <PageHeader title={m.common_models()} actions={pageActions} />

  <section
    class={['route-section gap-3', !resourcesEmpty && 'route-table-workspace']}
    aria-labelledby="model-route-table-title">
    <h2 id="model-route-table-title" class="sr-only">{m.models_configured_models()}</h2>

    {#if modelsQuery.error}
      <RequestFailure
        title={m.models_models_not_loaded()}
        message={localizeBackendErrorMessage(modelsQuery.error)}
        retry={() => modelsQuery.refetch()}
        retrying={modelsQuery.isFetching} />
    {/if}
    {#if providersQuery.error}
      <RequestFailure
        title={m.providers_model_services_not_loaded()}
        message={localizeBackendErrorMessage(providersQuery.error)}
        retry={() => Promise.all([modelsQuery.refetch(), providersQuery.refetch()])}
        retrying={providersQuery.isFetching} />
    {/if}
    {#if workersEnabled && workersQuery.error}
      <RequestFailure
        title={m.workers_load_failed()}
        message={localizeBackendErrorMessage(workersQuery.error)}
        retry={() => workersQuery.refetch()}
        retrying={workersQuery.isFetching} />
    {/if}
    {#if models.length && requestsQuery.error}
      <RequestFailure
        title={m.models_requests_failed()}
        message={localizeBackendErrorMessage(requestsQuery.error)}
        retry={() => requestsQuery.refetch()}
        retrying={requestsQuery.isFetching} />
    {/if}

    {#if resourceStatus === 'pending'}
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
    {:else if models.length > 0}
      <ResourceToolbar
        {search}
        {table}
        columns="compact"
        label={m.models_table_search()}
        placeholder={m.resource_model_placeholder()} />
      {#snippet empty()}<ResourceNoResults {search} />{/snippet}
      <div class="route-desktop-table model-table min-h-0 flex-1">
        <DataTable
          workbench
          stickyHeader
          bind:this={table}
          data={search.rows}
          {empty}
          columns={modelColumns}
          labels={modelTableLabels}
          getRowId={getModelRowId}
          ariaLabel={m.models_configured_models()}
          size="small"
          columnVisibility={{ model_id: false }}
          sortMode="multiple"
          resizableColumns
          stateKey="stravia:models:table-v2"
          onRowClick={handleModelTableRowClick} />
      </div>
      <div class="route-mobile-list model-list">
        {#each visibleModels as model (model.id)}
          <div class="route-mobile-row gap-y-1!">
            <div class="flex min-w-0 items-center gap-2 text-sm">
              <ModelMark modelId={model.model_id} />
              {@render modelName(model)}
            </div>
            <div class="flex items-center gap-1">{@render modelStatus(model)}{@render modelActions(model)}</div>
            <div class="col-span-full flex min-w-0 flex-col gap-1">
              {@render modelId(model)}
              <dl class="flex flex-wrap items-center gap-x-3 text-xs">
                <div class="flex gap-2">
                  <dt class="text-muted-foreground">{m.route_purpose_label()}</dt>
                  <dd>{@render purposeState(model)}</dd>
                </div>
                <div class="flex gap-1">
                  <dt class="text-muted-foreground">{m.model_specification_context()}</dt>
                  <dd>{@render modelContext(model)}</dd>
                </div>
              </dl>
              {@render modelDestinations(model)}
            </div>
          </div>
        {:else}
          {@render empty()}
        {/each}
      </div>
    {/if}
  </section>
</RoutePage>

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
/* 模型 ID 与名称合列后，在窄桌面仍能完整比较目标状态。 */
@container route-page (width >= 48rem) {
  .model-table {
    display: block;
  }
  .model-list {
    display: none;
  }
}
</style>
