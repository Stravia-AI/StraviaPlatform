<script lang="ts">
import { providerWriteOutcome } from '#lib/provider-connection-draft.js'
import { pendingProviderWrites, verifyProviderSnapshot } from '#lib/admin-client.js'
import * as m from '#lib/paraglide/messages.js'
import { beforeNavigate, goto, onNavigate, snapshot } from '$app/navigation'
import { resolve } from '$app/paths'
import type { Path } from '$app/types'
import { page } from '$app/state'
import { createMutation, createQuery, useIsMutating, useQueryClient } from '@tanstack/svelte-query'
import { renderSnippet, type ColumnFiltersState, type SortingState } from '@tanstack/svelte-table'
import MoreHorizontalIcon from '@lucide/svelte/icons/more-horizontal'
import PlusIcon from '@lucide/svelte/icons/plus'
import RefreshCwIcon from '@lucide/svelte/icons/refresh-cw'
import PlayIcon from '@lucide/svelte/icons/play'
import SlidersHorizontalIcon from '@lucide/svelte/icons/sliders-horizontal'
import { onDestroy, tick, untrack } from 'svelte'
import { SvelteMap } from 'svelte/reactivity'
import SearchIcon from '@lucide/svelte/icons/search'
import { SvelteURLSearchParams } from 'svelte/reactivity'
import { toast } from 'svelte-sonner'
import { admin, capabilitiesQueryOptions, commitRoute } from '#lib/admin-client.js'
import type {
  ProviderModelCatalogAvailabilityExtraSlotProps,
  ProviderModelCatalogFiltersSlotProps,
} from '#lib/extensions/registry.js'
import AvailabilityExtra from './provider-model-fingerprint/availability.svelte'
import { stateOf } from './provider-model-fingerprint/state.js'
import { createInventory } from './provider-model-catalog/inventory.svelte.js'

import { getModelChanges, summaryDescription, sourceLabel, modelChangeReason } from '#lib/model-changes.js'
import { Switch } from '#lib/components/ui/switch/index.js'
import { localizeBackendErrorMessage } from '#lib/backend-error.js'
import { ProviderModelEditing } from '#lib/provider-model-editing.svelte.js'
import type { ProviderModelEditingOperation } from '#lib/provider-model-editing.js'
import { getDataTableLabels } from '#lib/data-table-labels.js'
import {
  isPlainObject,
  parseColumnFiltersState,
  parseEnum,
  parseFiniteNumber,
  parseSortingState,
  parseString,
  readViewState,
  writeViewState,
} from '#lib/view-state-storage.js'
import { formatLogTime } from '#lib/format.js'
import { formatSpecificationTokens } from '#lib/model-specification.js'
import ModalityIcons from '#lib/components/modality-icons.svelte'
import { localeState } from '#lib/localization.svelte.js'
import {
  emptySpecificationFilter,
  matchesSpecification,
  specificationFilterCount,
  type SpecificationFilter,
} from '#lib/model-specification-filter.js'
import ModelSpecificationFilter from '#lib/components/model-specification-filter.svelte'
import type {
  BindRouteInput,
  Provider,
  Route,
  RoutePurpose,
  ProviderModelSelectionPolicy,
  ProviderModelSummary,
  ProviderModelSyncSummary,
} from '#lib/types.js'
import type { ProviderModelSubmission } from '#lib/components/price-form.js'
import EditorActions from '#lib/components/editor-actions.svelte'
import ProviderModelEditor from '#lib/components/provider-model-editor.svelte'
import { Badge } from '#lib/components/ui/badge/index.js'
import { Button } from '#lib/components/ui/button/index.js'
import {
  DataTable,
  createDataTableColumnHelper,
  type DataTableCellContext,
  type DataTableFilterGroup,
} from '#lib/components/ui/data-table/index.js'
import { resourceRows } from '#lib/components/ui/data-table/row-interaction.js'

import * as DropdownMenu from '#lib/components/ui/dropdown-menu/index.js'
import * as InputGroup from '#lib/components/ui/input-group/index.js'
import * as Empty from '#lib/components/ui/empty/index.js'
import RequestFailure from '#lib/components/request-failure.svelte'
import StatusIndicator from '#lib/components/status-indicator.svelte'
import TechnicalValue from '#lib/components/technical-value.svelte'
import { allCatalogFilterValue, catalogFilterOptions } from './provider-model-catalog/filter-options'
import {
  findCompatibleMatchingRoute,
  modelResolver,
  needsBindConfirmation,
  unusedPurposesForProviderModel,
  type BindDestinationMode,
} from './provider-model-catalog/bind-plan.js'
import { Spinner } from '#lib/components/ui/spinner/index.js'
import AddModelDialog from './provider-model-catalog/add-model-dialog.svelte'
import BatchBindDialog from './provider-model-catalog/batch-bind-dialog.svelte'
import { batchBindRows, type BatchBindRow } from './provider-model-catalog/batch-bind-plan.js'
import CatalogConfirmations from './provider-model-catalog/confirmations.svelte'
import CatalogEditorDrawer from './provider-model-catalog/editor-drawer.svelte'
import CatalogFilterSheet from './provider-model-catalog/filter-sheet.svelte'
import ManualModelDialog from './provider-model-catalog/manual-model-dialog.svelte'
import RpmLimit from './provider-model-catalog/rpm-limit.svelte'
import RpmForm from './provider-model-catalog/rpm-form.svelte'
import ModelCellEditor from './provider-model-catalog/model-cell-editor.svelte'

interface Props {
  provider: Provider
  providers: Provider[]
  routes: Route[]
  routeReferencesReady: boolean
  syncing: boolean
  onSync: (providerId: string) => Promise<ProviderModelSyncSummary | undefined>
}

type AvailabilityFilter = 'all' | 'available' | 'unavailable'
type SourceFilter = 'all' | 'discovered' | 'manual'
type ReferenceFilter = 'all' | 'referenced' | 'unreferenced'

const CATALOG_VIEW_STATE_KEY = 'stravia:provider-model-catalog:view-v1'
const CATALOG_FILTER_COLUMN_IDS = ['availability', 'source_kind', 'usage', 'specification'] as const
const CATALOG_SORTING_COLUMN_IDS = [
  'model',
  'specification',
  'output',
  'modalities',
  'efforts',
  'availability',
  'rpm',
  'source_kind',
  'usage',
] as const
const CATALOG_FILTER_OPTIONS = {
  availability: ['available', 'unavailable'],
  source_kind: ['discovered', 'manual'],
  usage: ['referenced', 'unreferenced'],
} as const
const FILTER_OPERATORS = ['and', 'or'] as const

interface ProviderModelCatalogSnapshot {
  providerId: string
  search: string
  columnFilters: ColumnFiltersState
  sorting?: SortingState
}

interface ProviderModelCatalogViewState {
  providerId?: string
  search: string
  columnFilters?: ColumnFiltersState
  sorting?: SortingState
}

function defaultCatalogColumnFilters(): ColumnFiltersState {
  return [
    {
      id: 'availability',
      value: {
        operator: 'and',
        constraints: [{ value: 'available', matchMode: 'equals' }],
      } satisfies DataTableFilterGroup,
    },
  ]
}

function cloneColumnFilters(filters: ColumnFiltersState): ColumnFiltersState {
  return JSON.parse(JSON.stringify($state.snapshot(filters))) as ColumnFiltersState
}

function cloneSorting(next: SortingState): SortingState {
  return $state.snapshot(next).map((entry) => ({ id: entry.id, desc: entry.desc }))
}

function parseStringList(value: unknown): string[] | undefined {
  if (!Array.isArray(value)) return undefined
  const list: string[] = []
  for (const item of value) {
    if (typeof item !== 'string') return undefined
    list.push(item)
  }
  return list
}

function parseSpecificationFilter(value: unknown): SpecificationFilter | undefined {
  if (!isPlainObject(value)) return undefined
  const context = value.context == null ? undefined : parseFiniteNumber(value.context)
  if (value.context != null && context === undefined) return undefined
  const inputModalities = parseStringList(value.inputModalities)
  const outputModalities = parseStringList(value.outputModalities)
  const reasoningEfforts = parseStringList(value.reasoningEfforts)
  if (!inputModalities || !outputModalities || !reasoningEfforts) return undefined
  const filter: SpecificationFilter = {
    ...(context !== undefined ? { context } : {}),
    inputModalities,
    outputModalities,
    reasoningEfforts,
  }
  return specificationFilterCount(filter) > 0 ? filter : undefined
}

function parseSelectColumnFilterValue<T extends string>(
  value: unknown,
  allowed: readonly T[],
): DataTableFilterGroup | undefined {
  const direct = parseEnum(value, allowed)
  if (direct) {
    return { operator: 'and', constraints: [{ value: direct, matchMode: 'equals' }] }
  }
  if (!isPlainObject(value) || !Array.isArray(value.constraints)) return undefined
  const operator = parseEnum(value.operator, FILTER_OPERATORS) ?? 'and'
  const constraints: DataTableFilterGroup['constraints'] = []
  for (const entry of value.constraints) {
    if (!isPlainObject(entry)) continue
    const option = parseEnum(entry.value, allowed)
    if (!option) continue
    constraints.push({ value: option, matchMode: 'equals' })
  }
  return constraints.length > 0 ? { operator, constraints } : undefined
}

function parseCatalogColumnFilters(value: unknown): ColumnFiltersState | undefined {
  const entries = parseColumnFiltersState(value, CATALOG_FILTER_COLUMN_IDS)
  if (!entries) return undefined
  const result: ColumnFiltersState = []
  for (const entry of entries) {
    if (entry.id === 'specification') {
      const spec = parseSpecificationFilter(entry.value)
      if (spec) result.push({ id: 'specification', value: spec })
    } else if (entry.id === 'availability' || entry.id === 'source_kind' || entry.id === 'usage') {
      const group = parseSelectColumnFilterValue(entry.value, CATALOG_FILTER_OPTIONS[entry.id])
      if (group) result.push({ id: entry.id, value: group })
    }
  }
  return result
}

function parseCatalogViewState(value: unknown): ProviderModelCatalogViewState | undefined {
  if (!isPlainObject(value)) return undefined
  const savedProviderId = parseString(value.providerId)
  const savedSearch = parseString(value.search)
  const savedColumnFilters = parseCatalogColumnFilters(value.columnFilters)
  const savedSorting = parseSortingState(value.sorting, CATALOG_SORTING_COLUMN_IDS)
  if (
    savedProviderId === undefined &&
    savedSearch === undefined &&
    savedColumnFilters === undefined &&
    savedSorting === undefined
  ) {
    return undefined
  }
  return {
    providerId: savedProviderId,
    search: savedSearch ?? '',
    columnFilters: savedColumnFilters,
    sorting: savedSorting,
  }
}

let { provider, providers, routes, routeReferencesReady, onSync, syncing }: Props = $props()
const providerId = $derived(provider.id)
const initialProviderId = untrack(() => providerId)
const savedViewState = readViewState(CATALOG_VIEW_STATE_KEY, parseCatalogViewState)
const queryClient = useQueryClient()
let search = $state(savedViewState?.providerId === initialProviderId ? savedViewState.search : '')
let columnFilters = $state<ColumnFiltersState>(
  savedViewState?.columnFilters !== undefined ? savedViewState.columnFilters : defaultCatalogColumnFilters(),
)
let sorting = $state<SortingState>(savedViewState?.sorting ?? [])

$effect(() => {
  writeViewState<ProviderModelCatalogViewState>(CATALOG_VIEW_STATE_KEY, {
    providerId,
    search,
    columnFilters: $state.snapshot(columnFilters),
    sorting: $state.snapshot(sorting),
  })
})

snapshot<ProviderModelCatalogSnapshot>({
  id: 'provider-model-catalog',
  capture: () => ({
    providerId,
    search,
    columnFilters: cloneColumnFilters(columnFilters),
    sorting: cloneSorting(sorting),
  }),
  restore: (value) => {
    if (!value || value.providerId !== providerId) return
    search = typeof value.search === 'string' ? value.search : ''
    columnFilters = Array.isArray(value.columnFilters) ? cloneColumnFilters(value.columnFilters) : []
    sorting = Array.isArray(value.sorting) ? cloneSorting(value.sorting) : []
  },
})
let filtersOpen = $state(false)
let manualOpen = $state(false)
let manualTemplateId = $state('')
const changesSheet = getModelChanges()
const inventory = createInventory(initialProviderId, () => syncing)
const { modelsQuery, syncStateQuery, rpmQuery } = inventory
let editor = $state<{ submit: () => void }>()
let rpmForm = $state<{ save: () => Promise<void> }>()
let rpmSaving = $state(false)
let rpmSession = $state(0)
let addingRouteModelId = $state('')
let confirmBindModel = $state<ProviderModelSummary | null>(null)
let confirmBindPreferredPurpose = $state<RoutePurpose | undefined>(undefined)
let confirmBindError = $state('')
let batchRows = $state.raw<BatchBindRow[] | null>(null)
let internalNavigation = false

const currencyQuery = createQuery(() => ({ queryKey: ['currency'], queryFn: () => admin.currency.get() }))
const customCurrency = $derived(currencyQuery.data ? { symbol: currencyQuery.data.symbol } : null)
const canonicalModelsQuery = createQuery(() => ({
  queryKey: ['catalog', 'canonical-models'],
  queryFn: ({ signal }) => admin.catalog.canonicalModels(signal),
}))
const canonicalModels = $derived(canonicalModelsQuery.data?.models ?? [])
const editing = new ProviderModelEditing({
  api: admin.providers,
  navigate: updateModelQuery,
  refresh: refreshModelData,
  settleEditor: () => {
    if (!editing.state.rpmDirty) rpmSession++
    return tick()
  },
  onSuccess: (operation: ProviderModelEditingOperation) => {
    if (operation === 'save') toast.success(m.provider_model_catalog_model_details_saved())
    else if (operation === 'restore') toast.success(m.provider_model_catalog_sync_restored())
    else if (operation === 'delete') toast.success(m.provider_model_catalog_manually_added_model_removed())
  },
  onError: (error: unknown, phase: string) => {
    if (phase !== 'refresh')
      toast.error(
        phase === 'write' && providerWriteOutcome(error) === 'unknown'
          ? m.providers_write_unknown()
          : localizeBackendErrorMessage(error),
      )
  },
})

const modelEditing = $derived(editing.state)
const modelWriteError = $derived.by(() => {
  const error = modelEditing.writeError
  if (!error) return ''
  if (error === 'creation-not-saved') return m.provider_model_creation_not_saved()
  return localizeBackendErrorMessage(error)
})
const pendingModels = pendingProviderWrites(queryClient, 'provider-models')
const pendingSync = pendingProviderWrites(queryClient, 'provider-model-sync-state')
const modelLocked = $derived.by(() => {
  const pending = pendingModels.has(providerId)
  const paused = modelsQuery.isPaused
  const failed = Boolean(modelEditing.refreshError)
  const waiting = pendingSync.has(providerId)
  const syncPaused = syncStateQuery.isPaused
  return pending || paused || failed || waiting || syncPaused
})
const detailBusy = $derived(modelEditing.busy || rpmSaving)
const displayedSyncSummary = $derived(syncStateQuery.data?.last_check)
const models = $derived(modelsQuery.data?.models ?? [])
const capabilitiesQuery = createQuery(capabilitiesQueryOptions)
const capabilities = $derived(capabilitiesQuery.data?.capabilities ?? [])
let fingerprint = $state('all')
let extraValues = $state.raw<Record<string, string>>({})
let predicates = $state.raw<Record<string, (row: ProviderModelCatalogAvailabilityExtraSlotProps) => boolean>>({})
const onExtraChange: ProviderModelCatalogFiltersSlotProps['onChange'] = (key, value, matches) => {
  const values = { ...extraValues }
  const filters = { ...predicates }
  if (value) values[key] = value
  else delete values[key]
  if (value && matches) filters[key] = matches
  else delete filters[key]
  extraValues = values
  predicates = filters
}
function availabilityProps(model: ProviderModelSummary): ProviderModelCatalogAvailabilityExtraSlotProps {
  return {
    providerId,
    model,
    capabilities,
    allowanceUntil: inventory.allowanceUntil(model.id),
    routingHold: modelsQuery.data?.model_routing_holds?.[model.id],
    fingerprintStatus: modelsQuery.data?.fingerprint_statuses?.[model.id],
  }
}
const catalogRows = $derived.by(() => {
  const filters = Object.values(predicates)
  if (fingerprint === 'all' && filters.length === 0) return models
  return models.filter((model) => {
    const row = availabilityProps(model)
    return (
      (fingerprint === 'all' || stateOf(row.fingerprintStatus) === fingerprint) &&
      filters.every((matches) => matches(row))
    )
  })
})
const resolveModel = $derived(modelResolver(models))
const requestedModelId = $derived(page.url.searchParams.get('model') ?? '')
const availabilityFilter = $derived(catalogFilterValue<AvailabilityFilter>('availability', 'all'))
const sourceFilter = $derived(catalogFilterValue<SourceFilter>('source_kind', 'all'))
const referenceFilter = $derived(catalogFilterValue<ReferenceFilter>('usage', 'all'))
const specificationFilter = $derived(
  (columnFilters.find((filter) => filter.id === 'specification')?.value as SpecificationFilter | undefined) ??
    emptySpecificationFilter,
)

const filteredModels = $derived.by(() => {
  const query = search.trim().toLocaleLowerCase(localeState.current)
  return catalogRows.filter((model) => {
    const references = modelReferences(model.id)

    return (
      (!query || `${model.name} ${model.id}`.toLocaleLowerCase(localeState.current).includes(query)) &&
      (availabilityFilter === 'all' || model.available === (availabilityFilter === 'available')) &&
      (sourceFilter === 'all' || model.source_kind === sourceFilter) &&
      (referenceFilter === 'all' || references.length > 0 === (referenceFilter === 'referenced')) &&
      matchesSpecification(model.specification, specificationFilter)
    )
  })
})

const activeFilterCount = $derived(
  Number(fingerprint !== 'all') +
    Object.keys(extraValues).length +
    Number(availabilityFilter !== 'all') +
    Number(sourceFilter !== 'all') +
    Number(referenceFilter !== 'all') +
    specificationFilterCount(specificationFilter),
)
const hasActiveFilters = $derived(Boolean(search.trim()) || activeFilterCount > 0)
const selectedReferences = $derived(modelEditing.detail ? modelReferences(modelEditing.detail.id) : [])
const tableLabels = $derived(getDataTableLabels())
const providerModelColumnHelper = createDataTableColumnHelper<ProviderModelSummary>()
const filterOptions = $derived(catalogFilterOptions())

const providerModelColumns = $derived(
  providerModelColumnHelper.columns([
    providerModelColumnHelper.accessor((model) => `${model.name} ${model.id}`, {
      id: 'model',
      header: () => m.common_model(),
      cell: (context) => renderSnippet(providerModelIdentity, context.row.original),
      enableSorting: false,
      enableGlobalFilter: true,
      meta: { label: () => m.common_model(), cellClass: 'whitespace-normal py-2', width: 'fill' },
      size: 260,
    }),
    providerModelColumnHelper.accessor('specification', {
      header: () => m.model_specification_context(),
      cell: (context) => renderSnippet(providerModelSpecificationCell, context),
      filterFn: (row, _columnId, value) =>
        matchesSpecification(row.original.specification, value as SpecificationFilter),
      enableSorting: false,
      enableGlobalFilter: false,
      meta: {
        label: () => m.model_specification_title(),
        cellClass: 'whitespace-normal py-2',
        exportable: false,
        filter: { variant: 'custom', content: providerModelSpecificationFilter },
      },
      size: 150,
    }),
    providerModelColumnHelper.display({
      id: 'output',
      header: () => m.provider_model_editor_output(),
      cell: (context) => renderSnippet(providerModelOutputCell, context),
      meta: { label: () => m.provider_model_editor_output(), exportable: false },
      size: 160,
    }),
    providerModelColumnHelper.display({
      id: 'modalities',
      header: () => m.model_specification_modalities(),
      cell: (context) => renderSnippet(providerModelModalitiesCell, context),
      meta: { label: () => m.model_specification_modalities(), cellClass: 'whitespace-normal', exportable: false },
      size: 230,
    }),
    providerModelColumnHelper.display({
      id: 'efforts',
      header: () => m.model_specification_reasoning_efforts(),
      cell: (context) => renderSnippet(providerModelEffortsCell, context),
      meta: {
        label: () => m.model_specification_reasoning_efforts(),
        cellClass: 'whitespace-normal',
        width: 'fill',
        exportable: false,
      },
      size: 170,
    }),
    providerModelColumnHelper.accessor((model) => (model.available ? 'available' : 'unavailable'), {
      id: 'availability',
      header: () => m.provider_model_catalog_model_availability(),
      cell: (context) => renderSnippet(providerModelAvailabilityCell, context),
      enableSorting: false,
      enableGlobalFilter: false,
      meta: {
        label: () => m.provider_model_catalog_model_availability(),
        cellClass: 'whitespace-normal',
        filter: { variant: 'select', ...filterOptions.availability },
      },
      size: 210,
    }),
    providerModelColumnHelper.display({
      id: 'rpm',
      header: () => m.rpm_column(),
      cell: (context) => renderSnippet(providerModelRpmCell, context),
      meta: { label: () => m.rpm_column(), cellClass: 'whitespace-normal', exportable: false },
      size: 160,
    }),
    providerModelColumnHelper.accessor('source_kind', {
      header: () => m.provider_model_catalog_how_models_were_added(),
      cell: (context) => renderSnippet(providerModelSourceCell, context),
      enableSorting: false,
      enableGlobalFilter: false,
      meta: {
        label: () => m.provider_model_catalog_how_models_were_added(),
        filter: { variant: 'select', ...filterOptions.source },
      },
      size: 160,
    }),

    providerModelColumnHelper.accessor(
      (model) => (modelReferences(model.id).length > 0 ? 'referenced' : 'unreferenced'),
      {
        id: 'usage',
        header: () => m.provider_model_catalog_model_usage(),
        cell: (context) => renderSnippet(providerModelUsageCell, context),
        enableSorting: false,
        enableGlobalFilter: false,
        meta: {
          label: () => m.provider_model_catalog_model_usage(),
          cellClass: 'whitespace-normal',
          filter: { variant: 'select', ...filterOptions.reference },
        },
        size: 190,
      },
    ),
  ]),
)

function getProviderModelRowId(model: ProviderModelSummary): string {
  return model.id
}

$effect(() => {
  void editing.select(providerId, requestedModelId)
})

beforeNavigate((navigation) => {
  if (navigation.shallow && navigation.type === 'goto') return
  if (internalNavigation) return
  if (!detailBusy && !modelEditing.dirty) return

  navigation.cancel()

  // SvelteKit 对卸载取消使用原生提示；页内导航复用同一丢弃确认。
  if (navigation.willUnload || detailBusy || !navigation.to) return
  const { pathname, search, hash } = navigation.to.url
  const destination = resolve(`${pathname.slice(resolve('').length)}${search}${hash}` as Path)
  const delta = navigation.type === 'popstate' ? navigation.delta : null
  editing.requestLeave(() => {
    if (delta != null) window.history.go(delta)
    else return goto(destination)
  })
})

onDestroy(editing.dispose)

type ModelReference = { route: Route; target: Route['targets'][number] }
const referencesByModel = $derived.by(() => {
  const index = new SvelteMap<string, ModelReference[]>()
  for (const route of routes) {
    for (const target of route.targets) {
      if (target.backend_kind !== 'provider' || target.provider_id !== providerId) continue
      const id = resolveModel(target.model)
      if (!id) continue
      const entries = index.get(id)
      if (entries) entries.push({ route, target })
      else index.set(id, [{ route, target }])
    }
  }
  return index
})
const noReferences: ModelReference[] = []
function modelReferences(modelId: string): ModelReference[] {
  return referencesByModel.get(modelId) ?? noReferences
}

function routeForModel(model: ProviderModelSummary): Route | undefined {
  return findCompatibleMatchingRoute(model, routes)
}

function catalogFilterValue<TValue extends string>(columnId: string, fallback: TValue): TValue {
  const value = columnFilters.find((filter) => filter.id === columnId)?.value
  const candidate =
    value && typeof value === 'object' && 'constraints' in value && Array.isArray(value.constraints)
      ? (value as DataTableFilterGroup).constraints[0]?.value
      : value

  return typeof candidate === 'string' ? (candidate as TValue) : fallback
}

function setCatalogFilter(columnId: string, value: string, emptyValue = allCatalogFilterValue): void {
  const remaining = columnFilters.filter((filter) => filter.id !== columnId)
  columnFilters =
    value === emptyValue
      ? remaining
      : [
          ...remaining,
          {
            id: columnId,
            value: { operator: 'and', constraints: [{ value, matchMode: 'equals' }] } satisfies DataTableFilterGroup,
          },
        ]
}

function clearFilters(): void {
  fingerprint = 'all'
  extraValues = {}
  predicates = {}
  search = ''
  columnFilters = []
}

function setSpecificationFilter(value: SpecificationFilter): void {
  const remaining = columnFilters.filter((filter) => filter.id !== 'specification')
  columnFilters = specificationFilterCount(value) ? [...remaining, { id: 'specification', value }] : remaining
}

function modelEditorSearch(modelId: string): string {
  const search = new SvelteURLSearchParams(page.url.search)
  search.set('view', 'models')
  search.set('model', modelId)
  return search.toString()
}

function openBindConfirmation(model: ProviderModelSummary, preferredPurpose?: RoutePurpose): void {
  if (!routeReferencesReady || addingRouteModelId) return
  confirmBindModel = model
  confirmBindPreferredPurpose = preferredPurpose
  confirmBindError = ''
}

function closeBindConfirmation(): void {
  if (addingRouteModelId) return
  confirmBindModel = null
  confirmBindPreferredPurpose = undefined
  confirmBindError = ''
}

onNavigate(() => {
  batchRows = null
})

// 提交和后续刷新共用在途状态，离页后重新挂载也不能拿旧路由快照再次提交。
const batchKey = ['bind-batch', initialProviderId]
const batchWrites = useIsMutating({ mutationKey: batchKey, exact: true })
const batchMutation = createMutation(() => ({
  mutationKey: batchKey,
  networkMode: 'always' as const,
  mutationFn: async (inputs: BindRouteInput[]) => {
    const { warning } = await commitRoute(queryClient, () => admin.models.bindBatch(inputs))
    if (warning) toast.error(m.provider_batch_refresh_failed())
  },
}))

async function addModelToRoute(model: ProviderModelSummary): Promise<void> {
  if (!routeReferencesReady || addingRouteModelId) return
  if (needsBindConfirmation(model, routes)) {
    openBindConfirmation(model)
    return
  }

  addingRouteModelId = model.id
  try {
    const existingRoute = routeForModel(model)
    const { warning } = await commitRoute(queryClient, () =>
      admin.models.bind({ backend_kind: 'provider', provider_id: providerId, model: model.id }),
    )
    if (warning) return void toast.warning(warning === 'stale' ? m.operation_refresh_failed() : m.operation_committed())
    if (existingRoute) {
      toast.success(m.provider_model_catalog_model_target_added({ id: model.id }))
    } else {
      toast.success(m.provider_model_catalog_model_route_created({ id: model.id }))
    }
  } catch (error) {
    toast.error(localizeBackendErrorMessage(error))
  } finally {
    addingRouteModelId = ''
  }
}

async function confirmAddModelToRoute(
  input: BindRouteInput,
  meta: { mode: BindDestinationMode; routeId: string },
): Promise<void> {
  if (!routeReferencesReady || !confirmBindModel || addingRouteModelId) return
  addingRouteModelId = confirmBindModel.id
  confirmBindError = ''
  try {
    const { value: bound, warning } = await commitRoute(queryClient, () => admin.models.bind(input))
    confirmBindModel = null
    confirmBindPreferredPurpose = undefined
    if (warning || !bound)
      return void toast.warning(warning === 'stale' ? m.operation_refresh_failed() : m.operation_committed())
    const displayId = bound.model_id || meta.routeId
    if (meta.mode === 'existing') {
      toast.success(m.provider_model_catalog_model_target_added({ id: displayId }))
    } else {
      toast.success(m.provider_model_catalog_model_route_created({ id: displayId }))
    }
  } catch (error) {
    confirmBindError = localizeBackendErrorMessage(error)
  } finally {
    addingRouteModelId = ''
  }
}

function availabilityReason(model: ProviderModelSummary): string | null {
  if (model.available) return null
  if (model.selection_policy === 'force_disabled') return m.provider_model_catalog_hidden_adding_models()
  return m.provider_model_catalog_service_no_longer_offers_model()
}

async function updateModelQuery(modelId?: string): Promise<void> {
  const search = new SvelteURLSearchParams(page.url.search)
  if (modelId) search.set('model', modelId)
  else search.delete('model')
  internalNavigation = true
  try {
    await goto(resolve(`admin/providers/${encodeURIComponent(providerId)}?${search}`), { replace: true, reset: false })
  } finally {
    internalNavigation = false
  }
}

async function refreshModelData(operation: ProviderModelEditingOperation): Promise<void> {
  const result = await verifyProviderSnapshot(queryClient, 'provider-models', initialProviderId, [
    ['models'],
    ...(operation === 'selection' ? [] : [['providers']]),
  ])
  if (result === 'stale') throw new Error(m.operation_refresh_failed())
}

function requestSync(): void {
  if (modelLocked) return
  editing.requestLeave(async () => {
    await onSync(initialProviderId)
  })
}

async function prepareManualModel(): Promise<void> {
  if (modelLocked) return
  const templateId = manualTemplateId.trim()
  if (!templateId) return
  if (
    await editing.prepareManual(
      providerId,
      templateId,
      models.map((model) => model.id),
    )
  ) {
    manualOpen = false
    manualTemplateId = ''
  }
}

function selectManualTemplate(templateId: string): void {
  manualTemplateId = templateId
}

function saveModelDetail(): void {
  if (detailBusy) return
  if (modelLocked) return
  if (modelEditing.specificationDirty) editor?.submit()
  if (modelEditing.rpmDirty) void rpmForm?.save()
}

function clearManualTemplate(): void {
  manualTemplateId = ''
}
</script>

{#snippet providerModelIdentity(model: ProviderModelSummary)}
  <a
    data-row-primary
    class="block min-w-0 text-left"
    href={resolve(`admin/providers/${encodeURIComponent(providerId)}?${modelEditorSearch(model.id)}`)}
    aria-label={`${model.name} ${model.id}`}>
    <span class="block truncate font-medium">{model.name}</span>
    <span class="block truncate font-technical text-xs text-muted-foreground">{model.id}</span>
  </a>
{/snippet}

{#snippet providerModelSpecificationFilter(value: unknown, onChange: (value: unknown) => void)}
  <ModelSpecificationFilter
    value={(value as SpecificationFilter | undefined) ?? emptySpecificationFilter}
    onChange={(next: SpecificationFilter) => onChange(specificationFilterCount(next) ? next : undefined)} />
{/snippet}

{#snippet providerModelSpecificationCell(context: DataTableCellContext<ProviderModelSummary>)}
  {@render modelLimit(context.row.original, 'context')}
{/snippet}

{#snippet providerModelOutputCell(context: DataTableCellContext<ProviderModelSummary>)}
  {@render modelLimit(context.row.original, 'output')}
{/snippet}

{#snippet modelLimit(model: ProviderModelSummary, field: 'context' | 'output', compact = false)}
  {@const value = model.specification.limit?.[field]}

  <ModelCellEditor paused={modelLocked} {providerId} {model} {field} {compact}>
    <span class="font-technical text-sm">
      {value == null ? m.model_specification_not_registered() : formatSpecificationTokens(value)}
    </span>
  </ModelCellEditor>
{/snippet}

{#snippet providerModelModalitiesCell(context: DataTableCellContext<ProviderModelSummary>)}
  {@render modelModalities(context.row.original)}
{/snippet}

{#snippet modelModalities(model: ProviderModelSummary, compact = false)}
  {@const modalities = model.specification.modalities}

  <ModelCellEditor paused={modelLocked} {providerId} {model} field="modalities" {compact}>
    <span class={['flex gap-0.5 text-xs whitespace-nowrap', compact ? 'flex-wrap gap-x-3' : 'min-w-12 flex-col']}>
      <span role="group" aria-label={m.model_specification_input()} class="flex items-center gap-1.5">
        <span class="text-muted-foreground">{m.model_specification_input()}</span>
        <ModalityIcons class="flex-nowrap" values={modalities?.input} tooltip={false} />
      </span>
      <span role="group" aria-label={m.model_specification_output()} class="flex items-center gap-1.5">
        <span class="text-muted-foreground">{m.model_specification_output()}</span>
        <ModalityIcons class="flex-nowrap" values={modalities?.output} tooltip={false} />
      </span>
    </span>
  </ModelCellEditor>
{/snippet}

{#snippet providerModelEffortsCell(context: DataTableCellContext<ProviderModelSummary>)}
  {@render modelEfforts(context.row.original)}
{/snippet}

{#snippet modelEfforts(model: ProviderModelSummary, compact = false)}
  {@const efforts = model.specification.reasoning_efforts}

  <ModelCellEditor paused={modelLocked} {providerId} {model} field="efforts" {compact}>
    <span class="line-clamp-2 break-words font-technical text-xs" title={efforts?.join(', ')}>
      {efforts?.length ? efforts.join(', ') : m.model_specification_not_registered()}
    </span>
  </ModelCellEditor>
{/snippet}

{#snippet providerModelAvailabilityCell(context: DataTableCellContext<ProviderModelSummary>)}
  {@render modelAvailability(context.row.original)}
{/snippet}

{#snippet modelAvailability(model: ProviderModelSummary, compact = false)}
  {@const reason = availabilityReason(model)}
  {@const until = inventory.allowanceUntil(model.id)}
  <div class={['flex w-46 max-w-full flex-col justify-center', !compact && 'h-12']}>
    <div class="flex items-center gap-1 whitespace-nowrap [&_[data-slot=status-indicator]]:whitespace-nowrap">
      <ModelCellEditor paused={modelLocked} {providerId} {model} field="availability" {compact}>
        {#if until !== undefined && model.available}
          <StatusIndicator compact tone="warning" label={m.model_allowance_all()} />
        {:else}
          <Badge variant={model.available ? 'secondary' : 'outline'}>
            {model.available ? m.model_specification_available() : m.common_unavailable()}
          </Badge>
        {/if}
      </ModelCellEditor>
      {#if until !== undefined}
        <Button
          variant="ghost"
          class="size-5 shrink-0 text-primary"
          aria-label={m.model_allowance_resume()}
          title={m.model_allowance_resume()}
          size="xs"
          disabled={modelLocked || inventory.resumingModelId !== null}
          aria-busy={inventory.resumingModelId === model.id}
          onclick={() => void inventory.resumeModel(model.id)}>
          {#if inventory.resumingModelId === model.id}<Spinner aria-hidden="true" />{:else}<PlayIcon
              aria-hidden="true" />{/if}
        </Button>
      {/if}
    </div>
    <AvailabilityExtra row={availabilityProps(model)} {reason} />
  </div>
{/snippet}

{#snippet providerModelRpmCell(context: DataTableCellContext<ProviderModelSummary>)}
  <RpmLimit
    {providerId}
    modelId={context.row.original.id}
    modelName={context.row.original.name}
    query={rpmQuery}
    limit={inventory.rpmLimit(context.row.original.id)} />
{/snippet}

{#snippet providerModelSourceCell(context: DataTableCellContext<ProviderModelSummary>)}
  <Badge variant="outline">
    {context.row.original.source_kind === 'manual' ? m.common_added_manually() : m.common_synced()}
  </Badge>
  {#if context.row.original.snapshot_state.type === 'unregistered'}
    <p class="mt-1 text-xs text-muted-foreground">{m.model_specification_not_registered()}</p>
  {/if}
{/snippet}

{#snippet providerModelUsageCell(context: DataTableCellContext<ProviderModelSummary>)}
  {@const model = context.row.original}
  {@const references = modelReferences(model.id)}
  {@const matchingRoute = routeForModel(model)}
  {@const unusedPurposes = unusedPurposesForProviderModel(model, routes, providerId, resolveModel)}
  {#if references.length > 0}
    <div class="inline-flex items-center gap-1">
      <a
        class="inline-flex w-fit items-center rounded-md px-2 py-1 text-sm font-medium hover:bg-muted"
        href={resolve(`admin/providers/${encodeURIComponent(providerId)}?view=routes`)}>
        {m.provider_model_catalog_used_by_models({ count: references.length })}
      </a>
      {#if routeReferencesReady && model.available && unusedPurposes.length > 0}
        <button
          type="button"
          class="inline-flex size-7 items-center justify-center rounded-md text-muted-foreground hover:bg-muted hover:text-foreground disabled:pointer-events-none disabled:opacity-50"
          aria-label={m.provider_model_catalog_add_another_purpose({ id: model.id })}
          title={m.provider_model_catalog_add_another_purpose({ id: model.id })}
          disabled={Boolean(addingRouteModelId)}
          onclick={() => openBindConfirmation(model, unusedPurposes[0])}>
          <PlusIcon class="size-3.5" />
        </button>
      {/if}
    </div>
  {:else if routeReferencesReady}
    <button
      type="button"
      class="inline-flex w-fit items-center rounded-md px-2 py-1 text-sm font-medium text-foreground hover:bg-muted disabled:pointer-events-none disabled:opacity-70"
      aria-label={m.provider_model_catalog_add_model_to_route({ id: model.id })}
      disabled={!model.available || Boolean(addingRouteModelId)}
      onclick={() => void addModelToRoute(model)}>
      {#if addingRouteModelId === model.id}<Spinner data-icon="inline-start" />{/if}
      {matchingRoute ? m.provider_model_catalog_add_destination() : m.provider_model_catalog_create_model()}
    </button>
  {:else}
    <span class="px-2 text-sm text-muted-foreground">{m.provider_model_catalog_not_used()}</span>
  {/if}
{/snippet}

{#snippet providerModelsLoading()}
  <div class="grid min-h-56 place-items-center"><Spinner /></div>
{/snippet}

{#snippet providerModelsEmpty()}
  {#if modelsQuery.isError && !modelsQuery.data}
    <RequestFailure
      message={localizeBackendErrorMessage(modelsQuery.error)}
      retry={() => modelsQuery.refetch()}
      retrying={modelsQuery.isFetching} />
  {:else}
    <Empty.Root>
      <Empty.Header>
        <Empty.Description>
          {models.length === 0
            ? m.provider_model_catalog_no_models_available()
            : m.provider_model_catalog_no_models_match_filters()}
        </Empty.Description>
      </Empty.Header>
      <Empty.Content>
        {#if models.length === 0}
          <Button variant="outline" disabled={modelLocked} onclick={() => (manualOpen = true)}>
            {m.provider_model_catalog_add_model_manually()}
          </Button>
          <Button variant="outline" onclick={requestSync} disabled={syncing || modelLocked}>
            {m.provider_model_catalog_sync_models()}
          </Button>
        {:else if hasActiveFilters}
          <Button size="sm" variant="outline" onclick={clearFilters}>{m.provider_model_catalog_clear_filters()}</Button>
        {/if}
      </Empty.Content>
    </Empty.Root>
  {/if}
{/snippet}

{#if modelEditing.refreshError}
  <RequestFailure
    message={m.provider_model_catalog_saved_refresh_failed()}
    retry={() => editing.refresh()}
    retrying={modelEditing.busy}>
    <p class="text-sm text-muted-foreground">{localizeBackendErrorMessage(modelEditing.refreshError)}</p>
  </RequestFailure>
{/if}

{#if (modelEditing.modelId || requestedModelId) && !modelEditing.draft}
  <section
    class="route-section content-column flex flex-col [&>fieldset]:mb-6 @min-[52rem]/route-page:[--route-column-width:68rem]"
    aria-labelledby="provider-model-editor-title">
    {#if modelEditing.loading || modelEditing.preparing || modelsQuery.isPending}
      <div class="grid min-h-72 place-items-center"><Spinner /></div>
    {:else if modelEditing.readError || !modelEditing.detail}
      <RequestFailure
        message={modelEditing.readError
          ? localizeBackendErrorMessage(modelEditing.readError)
          : m.backend_error_catalog_model_not_found()}
        retry={modelEditing.readError ? () => editing.retry() : undefined}
        retrying={modelEditing.loading}>
        <Button variant="outline" onclick={() => editing.close()} disabled={modelEditing.busy}>
          {m.common_cancel()}
        </Button>
      </RequestFailure>
    {:else}
      <div class="route-section-header">
        <div class="min-w-0">
          <div class="flex flex-wrap items-center gap-2">
            <h2 id="provider-model-editor-title" class="route-section-title break-all text-balance">
              {modelEditing.detail.metadata.name || modelEditing.detail.id}
            </h2>
            <Badge variant={modelEditing.detail.available ? 'secondary' : 'outline'}>
              {modelEditing.detail.available ? m.model_specification_available() : m.common_unavailable()}
            </Badge>
            <Badge variant="outline">
              {modelEditing.detail.source_kind === 'manual' ? m.common_added_manually() : m.common_synced()}
            </Badge>
          </div>
          <TechnicalValue
            value={modelEditing.detail.id}
            copyable
            class="max-w-[min(40rem,100%)] text-[0.8125rem] text-muted-foreground" />
        </div>
        <DropdownMenu.Root>
          <DropdownMenu.Trigger>
            {#snippet child({ props })}
              <Button
                {...props}
                variant="ghost"
                size="icon"
                disabled={detailBusy || modelLocked}
                aria-label={m.provider_model_catalog_model_actions()}>
                <MoreHorizontalIcon />
              </Button>
            {/snippet}
          </DropdownMenu.Trigger>
          <DropdownMenu.Content align="end" class="w-max min-w-48 max-w-[calc(100vw-2rem)]">
            <DropdownMenu.Group>
              <DropdownMenu.Item
                onSelect={() =>
                  void goto(
                    resolve(
                      `admin/models/new?provider=${encodeURIComponent(providerId)}&model=${encodeURIComponent(modelEditing.detail!.id)}`,
                    ),
                  )}>
                {m.provider_model_catalog_use_new_model()}
              </DropdownMenu.Item>

              {#if modelEditing.detail.source_kind === 'manual'}
                <DropdownMenu.Separator />
                <DropdownMenu.Item
                  variant="destructive"
                  disabled={modelLocked}
                  onSelect={() => editing.requestDelete()}>
                  {m.provider_model_catalog_remove_manually_added_model()}
                </DropdownMenu.Item>
              {/if}
            </DropdownMenu.Group>
          </DropdownMenu.Content>
        </DropdownMenu.Root>
      </div>
      <ProviderModelEditor
        {providerId}
        {capabilities}
        bind:this={editor}
        detail={modelEditing.detail}
        draft={modelEditing.draft}
        disabled={detailBusy || modelLocked}
        {customCurrency}
        onSave={(submission: ProviderModelSubmission) => void editing.save(submission)}
        onSelectionChange={(policy: ProviderModelSelectionPolicy) => void editing.changeSelection(policy)}
        onRestore={(fields: string[]) => editing.restore(fields)}
        saveError={modelWriteError}
        onDirtyChange={editing.markDirty}>
        {#snippet rpm()}
          {#key rpmSession}
            <RpmForm
              bind:this={rpmForm}
              {providerId}
              query={rpmQuery}
              modelId={modelEditing.detail!.id}
              onSubmitDetail={saveModelDetail}
              onSavingChange={(value: boolean) => (rpmSaving = value)}
              onDirtyChange={editing.markRpmDirty} />
          {/key}
        {/snippet}
      </ProviderModelEditor>
      <EditorActions>
        {#if modelEditing.dirty}
          <StatusIndicator tone="warning" label={m.provider_model_editor_unsaved()} class="me-auto" />
        {/if}
        <div class="flex gap-2">
          <Button variant="outline" onclick={() => editing.close()} disabled={detailBusy}>
            {m.common_cancel()}
          </Button>
          <Button onclick={saveModelDetail} disabled={detailBusy || modelLocked} aria-busy={detailBusy}>
            {#if detailBusy}<Spinner data-icon="inline-start" />{/if}{m.common_save_model()}
          </Button>
        </div>
      </EditorActions>
    {/if}
  </section>
{:else}
  <section class="route-section" aria-labelledby="provider-model-inventory-title" {@attach resourceRows}>
    <h2 id="provider-model-inventory-title" class="sr-only">{m.provider_model_catalog_models_service()}</h2>
    <!-- 工具栏固定两行：第一行是操作与偏好（自动同步、变更记录、手动添加、同步），第二行是上次检查结果与进行中／暂停状态。 -->
    <div class="mb-3 flex flex-col gap-2" data-testid="model-inventory-toolbar">
      <div class="flex flex-wrap items-center gap-x-4 gap-y-2" data-toolbar-row="actions">
        {#if syncStateQuery.data}
          <div class="flex items-center gap-3 text-sm">
            <Switch
              id="automatic-model-sync"
              checked={syncStateQuery.data.automatic_sync}
              disabled={inventory.preferenceSaving}
              onCheckedChange={(value: boolean) => void inventory.saveAutomaticSync(value)} />
            <label for="automatic-model-sync" class="font-medium">{m.model_changes_automatic()}</label>
            {#if inventory.preferenceSaving}<Spinner />{/if}
          </div>
        {/if}
        <div class="ms-auto flex flex-wrap gap-2">
          <div class="route-desktop-table">
            <Button variant="outline" onclick={() => (filtersOpen = true)}>
              <SlidersHorizontalIcon data-icon="inline-start" />{m.provider_model_catalog_filter_models()}
              {#if activeFilterCount > 0}<span class="font-technical">· {activeFilterCount}</span>{/if}
            </Button>
          </div>
          <Button
            variant="outline"
            disabled={!routeReferencesReady ||
              batchWrites.current > 0 ||
              modelsQuery.isPending ||
              modelsQuery.isError ||
              Boolean(addingRouteModelId)}
            onclick={() => (batchRows = batchBindRows(provider, providers, models, routes))}>
            {m.provider_batch_title()}
          </Button>
          <Button data-model-changes-trigger variant="outline" onclick={() => changesSheet.show(providerId)}>
            {m.model_changes_title()}
          </Button>

          <Button variant="outline" disabled={modelLocked} onclick={() => (manualOpen = true)}>
            <PlusIcon data-icon="inline-start" />
            {m.provider_model_catalog_add_model_manually()}
          </Button>

          <Button variant="outline" onclick={requestSync} disabled={syncing || modelLocked}>
            {#if syncing}
              <Spinner data-icon="inline-start" />
            {:else}
              <RefreshCwIcon data-icon="inline-start" />
            {/if}

            {m.provider_model_catalog_sync_models()}
          </Button>
        </div>
      </div>
      {#if displayedSyncSummary || syncStateQuery.isPending || syncStateQuery.data?.in_progress || (syncStateQuery.data?.automatic_sync && syncStateQuery.data.pause_reason)}
        <div class="flex flex-wrap items-center gap-x-4 gap-y-1 text-sm" data-toolbar-row="status">
          {#if displayedSyncSummary}
            <p class="min-w-0 text-muted-foreground">
              {m.provider_model_catalog_last_checked()}
              <time class="font-technical text-xs" datetime={displayedSyncSummary.checked_at}>
                {formatLogTime(displayedSyncSummary.checked_at)}
              </time>
              · {sourceLabel(displayedSyncSummary.source)}
              {#if summaryDescription(displayedSyncSummary)}
                · <span class="text-foreground">{summaryDescription(displayedSyncSummary)}</span>{/if}
              {#if displayedSyncSummary.error}
                · <span class="text-destructive">{modelChangeReason(displayedSyncSummary.error)}</span>{/if}
            </p>
          {:else if syncStateQuery.isPending}
            <Spinner />
          {/if}
          {#if syncStateQuery.data?.in_progress}<p role="status" class="flex items-center gap-2 text-muted-foreground">
              <Spinner />{m.model_changes_in_progress()}
            </p>{/if}
          {#if syncStateQuery.data?.automatic_sync && syncStateQuery.data.pause_reason}<p class="text-warning">
              {modelChangeReason(syncStateQuery.data.pause_reason)}
            </p>{/if}
        </div>
      {/if}
    </div>

    {#if inventory.preferenceError}<RequestFailure
        message={inventory.preferenceError}
        retry={() => inventory.saveAutomaticSync()} />{/if}
    {#if syncStateQuery.isError}<RequestFailure
        message={localizeBackendErrorMessage(syncStateQuery.error)}
        retry={() => syncStateQuery.refetch()} />{/if}

    {#if modelsQuery.isError && modelsQuery.data}
      <RequestFailure
        message={localizeBackendErrorMessage(modelsQuery.error)}
        retry={() => modelsQuery.refetch()}
        retrying={modelsQuery.isFetching} />
    {/if}

    <div class="route-desktop-table">
      <DataTable
        data={catalogRows}
        columns={providerModelColumns}
        labels={tableLabels}
        getRowId={getProviderModelRowId}
        ariaLabel={m.provider_model_catalog_models_service()}
        empty={providerModelsEmpty}
        loading={modelsQuery.isPending}
        loadingContent={providerModelsLoading}
        filterDisplay="menu"
        globalFilterEnabled
        globalFilterId="provider-model-search-desktop"
        globalFilterPlaceholder={m.provider_model_catalog_search_name_model_id()}
        bind:globalFilter={search}
        bind:columnFilters
        bind:sorting
        stripedRows />
    </div>

    <div class="route-mobile-list">
      <div class="border-y py-3">
        <InputGroup.Root>
          <InputGroup.Input
            id="provider-model-search-mobile"
            aria-label={m.provider_model_catalog_search_models()}
            bind:value={search}
            placeholder={m.provider_model_catalog_search_name_model_id()} />
          <InputGroup.Addon><SearchIcon /></InputGroup.Addon>
        </InputGroup.Root>

        <div class="mt-2 flex flex-wrap items-center justify-between gap-2">
          <Button variant="outline" onclick={() => (filtersOpen = true)}>
            <SlidersHorizontalIcon data-icon="inline-start" />
            {m.provider_model_catalog_filter_models()}
            {#if activeFilterCount > 0}<span class="font-technical">· {activeFilterCount}</span>{/if}
          </Button>
          {#if hasActiveFilters}
            <Button size="sm" variant="ghost" onclick={clearFilters}>{m.provider_model_catalog_clear_filters()}</Button>
          {/if}
        </div>
      </div>

      {#if modelsQuery.isPending}
        <div class="grid min-h-56 place-items-center"><Spinner /></div>
      {:else if (modelsQuery.isError && !modelsQuery.data) || filteredModels.length === 0}
        {@render providerModelsEmpty()}
      {:else}
        {#each filteredModels as model (model.id)}
          {@const references = modelReferences(model.id)}
          {@const matchingRoute = routeForModel(model)}
          {@const unusedPurposes = unusedPurposesForProviderModel(model, routes, providerId, resolveModel)}
          <!-- 紧凑行：身份与「添加／使用」动作成组靠前，其余规格用带标签的 dl，每项保留可见的编辑入口。 -->
          <article
            data-resource-row
            class="grid min-w-0 gap-2 border-b py-3 first:border-t"
            aria-label={`${model.name} ${model.id}`}>
            <div class="flex min-w-0 items-start justify-between gap-3">
              {@render providerModelIdentity(model)}
              <div class="flex shrink-0 items-center gap-1">
                {#if references.length > 0}
                  <a
                    class="inline-flex items-center rounded-md px-2 py-1 text-sm font-medium hover:bg-muted"
                    href={resolve(`admin/providers/${encodeURIComponent(providerId)}?view=routes`)}>
                    {m.provider_model_catalog_used_by_models({ count: references.length })}
                  </a>
                  {#if routeReferencesReady && model.available && unusedPurposes.length > 0}
                    <Button
                      type="button"
                      variant="ghost"
                      size="icon-sm"
                      aria-label={m.provider_model_catalog_add_another_purpose({ id: model.id })}
                      title={m.provider_model_catalog_add_another_purpose({ id: model.id })}
                      disabled={Boolean(addingRouteModelId)}
                      onclick={() => openBindConfirmation(model, unusedPurposes[0])}>
                      <PlusIcon class="size-3.5" />
                    </Button>
                  {/if}
                {:else if routeReferencesReady}
                  <Button
                    type="button"
                    variant="outline"
                    size="sm"
                    aria-label={m.provider_model_catalog_add_model_to_route({ id: model.id })}
                    disabled={!model.available || Boolean(addingRouteModelId)}
                    onclick={() => void addModelToRoute(model)}>
                    {#if addingRouteModelId === model.id}<Spinner data-icon="inline-start" />{/if}
                    {matchingRoute
                      ? m.provider_model_catalog_add_destination()
                      : m.provider_model_catalog_create_model()}
                  </Button>
                {:else}
                  <span class="px-2 text-sm text-muted-foreground">{m.provider_model_catalog_not_used()}</span>
                {/if}
              </div>
            </div>
            <dl class="grid min-w-0 grid-cols-2 gap-x-3 gap-y-1 text-sm">
              <div class="flex min-w-0 items-center gap-1.5">
                <dt class="shrink-0 text-xs text-muted-foreground">{m.model_specification_context()}</dt>
                <dd class="min-w-0 flex-1">{@render modelLimit(model, 'context', true)}</dd>
              </div>
              <div class="flex min-w-0 items-center gap-1.5">
                <dt class="shrink-0 text-xs text-muted-foreground">{m.rpm_column()}</dt>
                <dd class="min-w-0 flex-1">
                  <RpmLimit
                    {providerId}
                    modelId={model.id}
                    modelName={model.name}
                    query={rpmQuery}
                    limit={inventory.rpmLimit(model.id)}
                    compact />
                </dd>
              </div>
              <div class="col-span-2 flex min-w-0 items-center gap-1.5">
                <dt class="shrink-0 text-xs text-muted-foreground">{m.provider_model_editor_output()}</dt>
                <dd class="min-w-0 flex-1">{@render modelLimit(model, 'output', true)}</dd>
              </div>
              <div class="col-span-2 flex min-w-0 items-center gap-1.5">
                <dt class="shrink-0 text-xs text-muted-foreground">{m.model_specification_modalities()}</dt>
                <dd class="min-w-0 flex-1">{@render modelModalities(model, true)}</dd>
              </div>
              <div class="col-span-2 flex min-w-0 items-center gap-1.5">
                <dt class="shrink-0 text-xs text-muted-foreground">{m.model_specification_reasoning_efforts()}</dt>
                <dd class="min-w-0 flex-1">{@render modelEfforts(model, true)}</dd>
              </div>
              <div class="col-span-2 flex min-w-0 flex-wrap items-center gap-x-3 gap-y-1">
                <div class="flex min-w-0 items-center gap-1.5">
                  <dt class="shrink-0 text-xs text-muted-foreground">
                    {m.provider_model_catalog_model_availability()}
                  </dt>
                  <dd class="min-w-0">{@render modelAvailability(model, true)}</dd>
                </div>
                <div class="min-w-0">
                  <dt class="sr-only">{m.provider_model_catalog_how_models_were_added()}</dt>
                  <dd>
                    <Badge variant="outline">
                      {model.source_kind === 'manual' ? m.common_added_manually() : m.common_synced()}
                    </Badge>
                  </dd>
                </div>
              </div>
            </dl>
          </article>
        {/each}
      {/if}
    </div>
  </section>
{/if}

<CatalogFilterSheet
  bind:fingerprint
  extra={{ providerId, capabilities, value: extraValues, onChange: onExtraChange }}
  bind:open={filtersOpen}
  availability={availabilityFilter}
  source={sourceFilter}
  reference={referenceFilter}
  specification={specificationFilter}
  onSpecificationChange={setSpecificationFilter}
  onFilterChange={setCatalogFilter}
  onClear={clearFilters} />

{#if batchRows}
  {@const openedRows = batchRows}
  <BatchBindDialog
    rows={openedRows}
    {provider}
    {providers}
    onClose={() => {
      if (batchRows === openedRows) batchRows = null
    }}
    onSubmit={(inputs: BindRouteInput[]) => batchMutation.mutateAsync(inputs)} />
{/if}

<AddModelDialog
  open={Boolean(confirmBindModel)}
  model={confirmBindModel}
  {resolveModel}
  {providerId}
  {routes}
  preferredPurpose={confirmBindPreferredPurpose}
  submitting={Boolean(confirmBindModel && addingRouteModelId === confirmBindModel.id)}
  submitError={confirmBindError}
  onOpenChange={(open: boolean) => !open && closeBindConfirmation()}
  onConfirm={(input: BindRouteInput, meta: { mode: BindDestinationMode; routeId: string }) =>
    void confirmAddModelToRoute(input, meta)} />

<ManualModelDialog
  open={manualOpen}
  onOpenChange={(open: boolean) => {
    manualOpen = open
    if (!open && modelEditing.preparing) editing.close()
  }}
  bind:templateId={manualTemplateId}
  models={canonicalModels}
  modelsPending={canonicalModelsQuery.isPending}
  preparing={modelEditing.preparing}
  onSelect={selectManualTemplate}
  onClear={clearManualTemplate}
  onContinue={() => void prepareManualModel()} />

<CatalogEditorDrawer
  open={modelEditing.drawerOpen}
  detail={modelEditing.detail}
  draft={modelEditing.draft}
  loading={modelEditing.loading}
  saving={modelEditing.busy}
  onOpenChange={(open: boolean) => editing.setDrawerOpen(open)}
  onClose={() => editing.close()}
  {customCurrency}
  onSave={(submission: ProviderModelSubmission) => void editing.save(submission)}
  onSelectionChange={(policy: ProviderModelSelectionPolicy) => void editing.changeSelection(policy)}
  onRestore={(fields: string[]) => editing.restore(fields)}
  onDirtyChange={(value: boolean) => editing.markDirty(value)}
  saveError={modelWriteError} />

<CatalogConfirmations
  discardOpen={modelEditing.discardOpen}
  deleteOpen={modelEditing.deleteOpen}
  detail={modelEditing.detail}
  references={selectedReferences}
  {routeReferencesReady}
  saving={modelEditing.busy}
  onKeepEditing={() => editing.keepEditing()}
  onDiscard={() => void editing.confirmDiscard()}
  onDeleteOpenChange={(open: boolean) => editing.setDeleteOpen(open)}
  onDelete={() => void editing.delete()} />
