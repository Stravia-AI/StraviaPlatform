<script lang="ts">
import * as m from '#lib/paraglide/messages.js'
import { beforeNavigate, goto } from '$app/navigation'
import { resolve } from '$app/paths'
import type { Path } from '$app/types'
import { createQuery, useQueryClient } from '@tanstack/svelte-query'
import ArrowDownIcon from '@lucide/svelte/icons/arrow-down'
import ArrowUpIcon from '@lucide/svelte/icons/arrow-up'
import AudioLinesIcon from '@lucide/svelte/icons/audio-lines'
import CheckIcon from '@lucide/svelte/icons/check'
import CirclePlusIcon from '@lucide/svelte/icons/circle-plus'
import CpuIcon from '@lucide/svelte/icons/cpu'
import EllipsisIcon from '@lucide/svelte/icons/ellipsis'
import GripVerticalIcon from '@lucide/svelte/icons/grip-vertical'
import ImageIcon from '@lucide/svelte/icons/image'
import MergeIcon from '@lucide/svelte/icons/merge'
import MessageSquareIcon from '@lucide/svelte/icons/message-square'
import MicIcon from '@lucide/svelte/icons/mic'
import PlusIcon from '@lucide/svelte/icons/plus'
import SearchIcon from '@lucide/svelte/icons/search'
import SlidersHorizontalIcon from '@lucide/svelte/icons/sliders-horizontal'
import Trash2Icon from '@lucide/svelte/icons/trash-2'
import { tick, untrack } from 'svelte'
import { SvelteMap } from 'svelte/reactivity'
import { toast } from 'svelte-sonner'
import { admin, currencyQueryOptions, invalidateRouteCatalogs } from '#lib/admin-client.js'
import { isResourceConflictError } from '#lib/auth.js'
import { modelIdFromCatalogId } from '#lib/catalog-model-id.js'
import { localizeBackendErrorMessage, unrepresentableThinkingTarget } from '#lib/backend-error.js'
import { startDragAutoscroll } from '#lib/drag-autoscroll.js'
import { experimentalFeatures } from '#lib/experimental-features.svelte.js'
import { beginPointerDrag } from '#lib/pointer-drag.js'
import { idNameOption, type SearchComboboxOption } from '#lib/search-combobox-option.js'
import { formatList } from '#lib/format.js'
import { currencyForKind, formatMoney, hasMoneyRecords } from '#lib/money.js'
import { liveStatsWindow } from '#lib/stats-window.js'
import { effectiveModelDisplayName, routePurposeLabels } from '#lib/logical-model.js'
import { protocolDisplayName, resolveProtocol } from '#lib/protocol.js'
import {
  billingModeLabel,
  billingUnitHelp,
  billingUnitSuffix,
  buildRouteBilling,
  isUnitBillingMode,
  orderedBillingModesForPurpose,
  routeBillingDraftFromModel,
  supportsUnitPeakPricing,
  validateUnitBillingAmount,
  type RouteBillingMode,
} from '#lib/route-billing-form.js'
import { routePurposes, type RoutePurpose } from '#lib/types.js'
import PeakPricingEditor from '#lib/components/peak-pricing-editor.svelte'
import PriceEditor from '#lib/components/price-editor.svelte'
import ResourceConflictDialog from '#lib/components/ResourceConflictDialog.svelte'

import {
  thinkingControlContext,
  unrepresentableThinkingLevels,
  type ThinkingControlContext,
} from '#lib/thinking-control.js'
import type {
  CurrencyKind,
  Provider,
  ProviderModelSummary,
  ResourceBlocker,
  Route,
  RouteSelectionStrategy,
  TargetBackendKind,
  TargetRuntimeStatus,
  ThinkingLevel,
  ThinkingLevelMapping,
  WorkerModelInventoryItem,
} from '#lib/types.js'
import {
  addRouteTarget,
  buildRouteTargets,
  countDistinctTargetAccounts,
  createRouteTarget,
  createRouteTargetForms,
  extractTargetGroupConfig,
  groupLaneTargetsByModel,
  groupModelAlternatives,
  hasOtherSameTypeProvidersForModel,
  inheritGroupConfigForNewTarget,
  isTargetConfigured,
  isWorkerModelSelectable,
  mergeLaneIntoUpper,
  moveModelGroupToDock,
  moveModelGroupToInsertion,
  moveModelGroupToLane,
  moveRouteTargetToDock,
  moveRouteTargetToInsertion,
  moveTargetToLaneWithInheritance,
  priorityLanes,
  providersForRoutePurpose,
  removeRouteTarget,
  reorderRouteTargetBefore,
  routeSupportedThinkingLevels,
  stepModelGroup,
  stepTargetSplitMerge,
  summarizeTargetGroupConfig,
  swapAdjacentLanes,
  targetProviderType,
  THINKING_LEVELS,
  updateModelGroupConfig,
  workerModelCompositeKey,
  workerModelSupportsPurpose,
  type RouteTargetForm,
  type RouteTargetGroupScope,
  type RouteTargetInsertion,
  type RouteTargetModelGroup,
  type TargetGroupConfig,
} from './route-targets-form.js'

import BatchAddSheet from './model-editor/batch-add-sheet.svelte'
import GroupConfigSheet from './model-editor/group-config-sheet.svelte'
import TargetDetailSheet from './model-editor/target-detail-sheet.svelte'
import ModelSpecification from '#lib/components/model-specification.svelte'
import EditorActions from '#lib/components/editor-actions.svelte'
import PageHeader from '#lib/components/page-header.svelte'
import RoutePage from '#lib/components/route-page.svelte'
import SearchCombobox from '#lib/components/search-combobox.svelte'
import SettingRow from '#lib/components/setting-row.svelte'
import StatusIndicator from '#lib/components/status-indicator.svelte'
import * as AlertDialog from '#lib/components/ui/alert-dialog/index.js'
import { Badge } from '#lib/components/ui/badge/index.js'
import { Button } from '#lib/components/ui/button/index.js'
import * as DropdownMenu from '#lib/components/ui/dropdown-menu/index.js'
import * as Field from '#lib/components/ui/field/index.js'
import { Input } from '#lib/components/ui/input/index.js'
import * as InputGroup from '#lib/components/ui/input-group/index.js'
import { SegmentedControl, type SegmentedControlOption } from '#lib/components/ui/segmented-control/index.js'
import * as Select from '#lib/components/ui/select/index.js'
import { Spinner } from '#lib/components/ui/spinner/index.js'
import { Switch } from '#lib/components/ui/switch/index.js'
import * as Tooltip from '#lib/components/ui/tooltip/index.js'

interface Props {
  model?: Route
  providers: Provider[]
  initialProviderId?: string
  initialModelId?: string
  onSaved?: () => void
}

type ActiveDrag = { kind: 'target'; key: string } | { kind: 'group'; key: string; keys: string[]; model: string } | null

interface GroupSheetState {
  open: boolean
  sessionId: number
  scope: RouteTargetGroupScope
  model: string
  providerType: string
}

interface BatchAddSheetState {
  open: boolean
  sessionId: number
  initialSource: TargetBackendKind
  scope: RouteTargetGroupScope
  model: string
  providerType: string
}

const UNSPECIFIED_THINKING_LEVEL = 'unspecified'
const purposeIcons = {
  inference: MessageSquareIcon,
  image_generation: ImageIcon,
  web_search: SearchIcon,
  audio_speech: AudioLinesIcon,
  audio_transcription: MicIcon,
} satisfies Record<RoutePurpose, typeof MessageSquareIcon>

const DROP_ZONE_SELECTOR = [
  '[data-slot="target-priority-connector"]',
  '[data-slot="target-card"][data-enabled="true"]',
  '[data-slot="target-lane"]',
  '[data-slot="target-dock"]',
].join(', ')

let { model, providers, initialProviderId = '', initialModelId = '', onSaved }: Props = $props()
const initialModel = untrack(() => model)
const queryClient = useQueryClient()

let form = $state({
  modelId: initialModel?.model_id ?? '',
  purpose: initialModel ? initialModel.purpose : 'inference',
  displayName: initialModel?.display_name ?? '',
  balance: initialModel?.balance ?? 'traffic_equalization',
  enabled: initialModel?.is_enabled ?? true,
  defaultThinkingLevel: initialModel?.default_thinking_level ?? UNSPECIFIED_THINKING_LEVEL,
})

let billing = $state(untrack(() => routeBillingDraftFromModel(initialModel?.billing)))
let billingTouched = $state(false)
let billingErrors = $state<string[]>([])
const billingCurrencyQuery = createQuery(() => currencyQueryOptions())
const routeCosts = createQuery(() => ({
  queryKey: ['stats-models', 'route-cost-30d'],
  queryFn: () => admin.stats.models(liveStatsWindow(30 * 86_400_000), undefined, 'route'),
  enabled: Boolean(initialModel),
}))
// Stats track the immutable route UUID, not the editable client-facing model ID.
const usage = $derived(routeCosts.data?.find((item) => item.model_id === initialModel?.id && !item.deleted))
const customCurrency = $derived(billingCurrencyQuery.data ?? null)
const billingModes = $derived(orderedBillingModesForPurpose(form.purpose))
const billingAmountIssue = $derived(isUnitBillingMode(billing.mode) ? validateUnitBillingAmount(billing.amount) : '')

let targets = $state<RouteTargetForm[]>(
  untrack(() => createRouteTargetForms(initialModel, initialProviderId, initialModelId)),
)
const workerInventoryCache = new SvelteMap<string, WorkerModelInventoryItem[]>()
let saving = $state(false)
let saveError = $state('')
let initialized = $state(false)

let deleteConfirmOpen = $state(false)
let deleting = $state(false)
let conflictOpen = $state(false)
let conflictAction = $state<'save' | 'delete'>('save')
let conflictTitle = $state('')
let conflictBlockers = $state<ResourceBlocker[]>([])
let conflictRetrying = $state(false)

let targetEditorOpen = $state(false)
let targetEditorTarget = $state<RouteTargetForm>()
let targetEditorIsNew = $state(false)
let targetEditorInitiallyEnabled = $state(false)
let targetEditorClosing = false

let groupSheet = $state<GroupSheetState>({
  open: false,
  sessionId: 0,
  scope: { enabled: false },
  model: '',
  providerType: '',
})

let batchAddSheet = $state<BatchAddSheetState>({
  open: false,
  sessionId: 0,
  initialSource: 'provider',
  scope: { enabled: false },
  model: '',
  providerType: '',
})

let activeDrag = $state<ActiveDrag>(null)
let leaveConfirmOpen = $state(false)
let pendingNavigation = $state<() => void | Promise<void>>()

function draftTarget(target: RouteTargetForm) {
  return {
    key: target.key,
    id: target.id,
    backendKind: target.backendKind,
    providerId: target.providerId,
    workerId: target.workerId,
    engineId: target.engineId,
    model: target.model,
    enabled: target.enabled,
    priority: target.priority,
    configMode: target.configMode,
    firstTokenTimeoutSeconds: target.firstTokenTimeoutSeconds,
    targetRetryBudget: target.targetRetryBudget,
    targetCooldownSeconds: target.targetCooldownSeconds,
    maxQueueWaitMs: target.maxQueueWaitMs,
    thinkingLevelMap: target.thinkingLevelMap.map((row) => ({ ...row, control: { ...row.control } })),
  }
}

function draftSnapshot() {
  const editedTarget = targetEditorOpen ? targetEditorTarget : undefined
  return {
    form: { ...form },
    billing: {
      mode: billing.mode,
      amount: billing.amount,
      currency: billing.currency,
      peak: $state.snapshot(billing.peak),
      price: $state.snapshot(billing.price),
    },
    targets: targets
      .map((target) => draftTarget(editedTarget?.key === target.key ? editedTarget : target))
      .toSorted((left, right) => left.key.localeCompare(right.key)),
  }
}

let savedDraft = $state.raw(untrack(draftSnapshot))
const draftChanged = $derived(JSON.stringify(draftSnapshot()) !== JSON.stringify(savedDraft))

beforeNavigate((navigation) => {
  if (navigation.shallow && navigation.type === 'goto') return
  if (!draftChanged) return

  navigation.cancel()

  if (navigation.willUnload || !navigation.to?.url) return

  const { pathname, search, hash } = navigation.to.url
  const href = `${pathname.slice(resolve('').length)}${search}${hash}` as Path

  pendingNavigation = navigation.type === 'popstate' ? () => history.go(navigation.delta) : () => goto(resolve(href))

  leaveConfirmOpen = true
})

const workersEnabled = $derived(experimentalFeatures.isEnabled('workers'))
const hasExistingWorkerTargets = $derived(targets.some((target) => target.backendKind === 'worker'))
const workersQueryEnabled = $derived(workersEnabled || hasExistingWorkerTargets)
const workersQuery = createQuery(() => ({
  queryKey: ['workers'],
  queryFn: admin.workers.list,
  enabled: workersQueryEnabled,
}))
const workers = $derived(workersQueryEnabled ? (workersQuery.data ?? []) : [])

const availableProviders = $derived(providersForRoutePurpose(providers, form.purpose))
const providerById = $derived(new Map(providers.map((provider) => [provider.id, provider] as const)))
const targetLanes = $derived(priorityLanes(targets))
const enabledTargetCount = $derived(targets.filter((target) => target.enabled).length)
const disabledTargets = $derived(targets.filter((target) => !target.enabled))
const disabledGroups = $derived(groupLaneTargetsByModel(disabledTargets, { enabled: false }, providers))
const disabledDuplicatedModels = $derived(duplicatedModelsInGroups(disabledGroups))
const isDragging = $derived(activeDrag !== null)
const draggedKeys = $derived.by(() => {
  if (!activeDrag) return new Set<string>()
  return activeDrag.kind === 'target' ? new Set([activeDrag.key]) : new Set(activeDrag.keys)
})

const knownInventories = $derived(
  new Map(
    targets
      .filter(
        (target) =>
          target.backendKind === 'provider' && target.providerId && !target.loading && target.inventory.length > 0,
      )
      .toReversed()
      .map((target) => [target.providerId, target.inventory] as const),
  ),
)

const knownWorkerInventories = $derived(
  new Map<string, WorkerModelInventoryItem[]>([
    ...workerInventoryCache,
    ...targets
      .filter(
        (target) =>
          target.backendKind === 'worker' && target.workerId && !target.loading && target.workerInventory.length > 0,
      )
      .map((target) => [target.workerId, target.workerInventory] as const),
  ]),
)

const existingWorkerDestinations = $derived(
  new Set(
    targets
      .filter((target) => target.backendKind === 'worker' && target.workerId && target.engineId && target.model.trim())
      .map((target) => `${target.workerId}\u0000${workerModelCompositeKey(target.engineId, target.model.trim())}`),
  ),
)

$effect(() => {
  if (isDragging) return startDragAutoscroll()
})

const canonicalModelsQuery = createQuery(() => ({
  queryKey: ['catalog', 'canonical-models'],
  queryFn: () => admin.catalog.canonicalModels(),
}))

const canonicalModels = $derived(canonicalModelsQuery.data?.models ?? [])

const providerDescriptorsQuery = createQuery(() => ({
  queryKey: ['provider-descriptors'],
  queryFn: admin.providers.descriptors,
  retry: false,
}))

const providerDescriptorNames = $derived(
  new Map(
    (providerDescriptorsQuery.data ?? []).map(
      (descriptor) => [descriptor.provider_id, descriptor.display_name] as const,
    ),
  ),
)

// Destination runtime status is a read-only projection of the saved route's circuit state;
// it refreshes on its own cadence and never writes back into the form draft.
const TARGET_STATUS_REFRESH_MS = 2_000
const savedRouteId = $derived(model?.model_id ?? '')
const targetStatusesQuery = createQuery(() => ({
  queryKey: ['model-target-statuses', savedRouteId],
  queryFn: () => admin.models.targetStatuses(savedRouteId),
  enabled: Boolean(savedRouteId),
  refetchInterval: (query) => (query.state.status === 'error' ? false : TARGET_STATUS_REFRESH_MS),
  retry: false,
}))
const targetStatusesFailed = $derived(Boolean(savedRouteId) && targetStatusesQuery.isError)
const targetStatusMap = $derived.by(() => {
  const statuses = Object.create(null) as Record<string, TargetRuntimeStatus>
  if (targetStatusesFailed) return statuses
  for (const status of targetStatusesQuery.data ?? []) {
    if (status.target_id) statuses[status.target_id] = status
  }
  return statuses
})

function targetRuntimeStatus(target: RouteTargetForm): TargetRuntimeStatus | undefined {
  if (!target.persisted || !target.id) return undefined
  const status = targetStatusMap[target.id]
  const modelId = target.model.trim()
  if (!status || status.model !== modelId) return undefined
  if (target.backendKind === 'worker') {
    if (status.backend_kind !== 'worker') return undefined
    if (status.worker_id !== target.workerId || status.engine_id !== target.engineId) return undefined
    return status
  }
  if (status.backend_kind !== 'provider' || status.provider_id !== target.providerId) return undefined
  return status
}

function targetStateLabel(state: TargetRuntimeStatus['state'], cooldownMs: number | null): string {
  const label = {
    available: m.model_editor_target_status_available(),
    cooling_down: m.model_editor_target_status_cooling_down(),
    half_open: m.model_editor_target_status_half_open(),
    probing: m.model_editor_target_status_probing(),
  }[state]
  const seconds = cooldownMs === null ? 0 : Math.ceil(cooldownMs / 1000)
  return state === 'cooling_down' && seconds > 0
    ? m.model_editor_target_status_cooldown_remaining({ label, seconds })
    : label
}

function isTargetProviderDisabled(target: RouteTargetForm, status = targetRuntimeStatus(target)): boolean {
  if (target.backendKind !== 'provider') return false
  if (status?.backend_kind === 'provider' && status.provider_disabled !== undefined) {
    return status.provider_disabled
  }
  const provider = providerById.get(target.providerId)
  return Boolean(provider && !provider.is_enabled)
}

function targetHasRuntimeError(status: TargetRuntimeStatus | undefined, providerDisabled = false): boolean {
  if (!status) return false
  if (status.backend_kind === 'worker') return !status.worker_online
  return !providerDisabled && Boolean(status.credential_invalid)
}

const balanceOptions = $derived<readonly SegmentedControlOption<RouteSelectionStrategy>[]>([
  { value: 'traffic_equalization', label: m.model_editor_traffic_equalization() },
  { value: 'latency_preference', label: m.model_editor_latency_preference() },
])

function strategyHelp(strategy: RouteSelectionStrategy): string {
  switch (strategy) {
    case 'traffic_equalization':
      return m.model_editor_traffic_equalization_help()
    case 'latency_preference':
      return m.model_editor_latency_preference_help()
  }
}

$effect(() => {
  if (!initialized) {
    initialized = true
    for (const target of targets) {
      if (target.backendKind === 'worker') {
        if (target.workerId) void loadWorkerInventory(target)
      } else if (target.providerId) {
        void loadInventory(target, true)
      }
    }
  }
})

function modelCandidates(target: RouteTargetForm): ProviderModelSummary[] {
  const purpose = form.purpose
  return purpose ? target.inventory.filter((item) => item.route_purposes?.includes(purpose)) : []
}

function selectedWorkerModel(target: RouteTargetForm): WorkerModelInventoryItem | undefined {
  if (target.backendKind !== 'worker') return undefined
  const inventory =
    target.workerInventory.length > 0 ? target.workerInventory : (workerInventoryCache.get(target.workerId) ?? [])
  return inventory.find((item) => item.engine_id === target.engineId && item.model_id === target.model)
}

function workerModelCandidates(target: RouteTargetForm): WorkerModelInventoryItem[] {
  const purpose = form.purpose
  if (!purpose) return []
  return target.workerInventory.filter(
    (item) =>
      isWorkerModelSelectable(item, purpose) ||
      (target.persisted && item.engine_id === target.engineId && item.model_id === target.model),
  )
}

function targetPurposeMismatch(target: RouteTargetForm): boolean {
  if (!form.purpose || !target.model) return false
  if (target.backendKind === 'worker') {
    const savedTarget = initialModel?.targets.find(
      (item) =>
        target.persisted &&
        item.backend_kind === 'worker' &&
        item.id === target.id &&
        item.worker_id === target.workerId &&
        item.engine_id === target.engineId &&
        item.model === target.model,
    )
    if (savedTarget) {
      return !savedTarget.route_purposes.includes(form.purpose)
    }
    if (target.loading) return false
    const workerModel = selectedWorkerModel(target)
    if (workerModel) return !workerModelSupportsPurpose(workerModel, form.purpose)
    return false
  }
  const savedTarget = initialModel?.targets.find(
    (item) =>
      target.persisted &&
      item.backend_kind === 'provider' &&
      item.id === target.id &&
      item.provider_id === target.providerId &&
      item.model === target.model,
  )
  if (savedTarget) {
    return !savedTarget.route_purposes.includes(form.purpose)
  }
  if (target.loading) return false
  const summary = selectedSummary(target)
  if (summary) return !summary.route_purposes?.includes(form.purpose)
  return false
}

const purposeBlockers = $derived(targets.filter(targetPurposeMismatch))
const bindingBlocker = $derived.by(() => {
  if (!form.purpose || form.purpose === model?.purpose) return
  if (model?.web_search_bound && form.purpose !== 'web_search') return 'web_search'
})

function selectedSummary(target: RouteTargetForm, modelId = target.model): ProviderModelSummary | undefined {
  return target.inventory.find((item) => item.id === modelId)
}

async function loadInventory(
  target: RouteTargetForm,
  initializeDraft = false,
  preserveThinkingMap = false,
): Promise<void> {
  if (!target.providerId) return
  target.loading = true
  target.validationError = ''
  try {
    target.inventory = (await admin.providers.models(target.providerId)).models
    if (target.model) {
      const summary = selectedSummary(target)
      target.custom = !summary
      if (summary?.name.trim()) target.modelName = summary.name.trim()
      if (summary && !target.persisted && (!preserveThinkingMap || target.thinkingLevelMap.length === 0)) {
        await loadThinkingMap(target)
        // 初次加载的映射不是表单编辑；只推进该字段基线，保留加载期间的其他草稿。
        if (initializeDraft) acceptImmediateThinkingMap(target, target.thinkingLevelMap)
      }
    }
  } catch (error) {
    target.inventory = []
    target.validationError = localizeBackendErrorMessage(error)
  } finally {
    target.loading = false
  }
}

const workerInventoryGenerations = new WeakMap<RouteTargetForm, number>()

function bumpWorkerInventoryGeneration(target: RouteTargetForm): number {
  const next = (workerInventoryGenerations.get(target) ?? 0) + 1
  workerInventoryGenerations.set(target, next)
  return next
}

async function loadWorkerInventory(target: RouteTargetForm): Promise<void> {
  const generation = bumpWorkerInventoryGeneration(target)
  const requestedWorkerId = target.workerId
  if (!requestedWorkerId || target.backendKind !== 'worker') {
    target.loading = false
    return
  }
  const cached = workerInventoryCache.get(requestedWorkerId)
  if (cached) {
    target.loading = false
    target.workerInventory = [...cached]
    const matched = selectedWorkerModel(target)
    if (matched?.display_name?.trim()) target.modelName = matched.display_name.trim()
    return
  }
  target.loading = true
  target.validationError = ''
  try {
    const items = await admin.workers.listModels(requestedWorkerId)
    workerInventoryCache.set(requestedWorkerId, items)
    if (
      workerInventoryGenerations.get(target) !== generation ||
      target.workerId !== requestedWorkerId ||
      target.backendKind !== 'worker'
    ) {
      return
    }
    target.workerInventory = [...items]
    const matched = selectedWorkerModel(target)
    if (matched?.display_name?.trim()) target.modelName = matched.display_name.trim()
  } catch (error) {
    if (
      workerInventoryGenerations.get(target) !== generation ||
      target.workerId !== requestedWorkerId ||
      target.backendKind !== 'worker'
    ) {
      return
    }
    target.workerInventory = []
    target.validationError = m.model_editor_worker_models_load_failed({ error: localizeBackendErrorMessage(error) })
  } finally {
    if (workerInventoryGenerations.get(target) === generation) {
      target.loading = false
    }
  }
}

function changeBackendKind(target: RouteTargetForm, backendKind: TargetBackendKind): void {
  if (target.backendKind === backendKind) return
  bumpWorkerInventoryGeneration(target)
  target.loading = false
  target.backendKind = backendKind
  target.providerId = ''
  target.workerId = ''
  target.engineId = ''
  target.model = ''
  target.modelName = null
  target.inventory = []
  target.workerInventory = []
  target.custom = false
  target.persisted = false
  target.validationError = ''
  target.thinkingLevelMap = []
  target.maxQueueWaitMs = null
  if (backendKind === 'worker' && workers.length === 1) {
    void changeWorker(target, workers[0].id)
  }
}

async function changeWorker(target: RouteTargetForm, workerId: string): Promise<void> {
  if (target.workerId === workerId) return
  target.workerId = workerId
  target.engineId = ''
  target.model = ''
  target.modelName = null
  target.workerInventory = []
  target.persisted = false
  target.validationError = ''
  await loadWorkerInventory(target)
}

function selectWorkerModel(target: RouteTargetForm, engineId: string, modelId: string): void {
  target.engineId = engineId
  target.model = modelId
  target.validationError = ''
  const matched = selectedWorkerModel(target)
  target.modelName = matched?.display_name?.trim() || null
}

async function changeProvider(target: RouteTargetForm, providerId: string): Promise<void> {
  if (target.providerId === providerId) return
  target.providerId = providerId
  target.model = ''
  target.modelName = null
  target.inventory = []
  target.custom = false
  target.persisted = false
  target.validationError = ''
  target.thinkingLevelMap = []
  await loadInventory(target)
}

async function selectModel(target: RouteTargetForm, modelId: string): Promise<void> {
  target.model = modelId
  target.custom = false
  target.validationError = ''
  target.thinkingLevelMap = []
  const summary = selectedSummary(target)
  target.modelName = summary?.name.trim() || null
  const scope: RouteTargetGroupScope = target.enabled
    ? { enabled: true, priority: target.priority }
    : { enabled: false }
  const peers = targets.filter((candidate) => candidate.key !== target.key)
  const inherited = target.configMode === 'shared' && inheritGroupConfigForNewTarget(peers, target, scope, providers)
  if (form.purpose === 'inference' && (!inherited || target.thinkingLevelMap.length === 0)) {
    await loadThinkingMap(target)
  }
}

async function loadThinkingMap(target: RouteTargetForm): Promise<void> {
  if (target.backendKind !== 'provider' || form.purpose !== 'inference' || !target.providerId || !target.model) return
  target.loading = true
  try {
    const detail = await admin.providers.model(target.providerId, target.model)
    target.thinkingLevelMap = detail.thinking_level_map?.map((row) => ({ ...row, control: { ...row.control } })) ?? []
  } catch (error) {
    target.validationError = m.model_editor_model_details_load_failed({ error: localizeBackendErrorMessage(error) })
  } finally {
    target.loading = false
  }
}

function useInventory(target: RouteTargetForm): void {
  target.custom = false
  target.model = ''
  target.modelName = null
  target.validationError = ''
}

function addTarget(initialKind?: TargetBackendKind): void {
  const kind: TargetBackendKind =
    initialKind ?? (workersEnabled && providers.length === 0 && workers.length > 0 ? 'worker' : 'provider')
  const target = addRouteTarget(targets)
  if (kind === 'worker') {
    target.backendKind = 'worker'
    if (workers.length === 1) target.workerId = workers[0].id
  }
  editTarget(target, true)
}

function cloneTarget(target: RouteTargetForm): RouteTargetForm {
  return {
    ...target,
    inventory: [...target.inventory],
    workerInventory: [...target.workerInventory],
    thinkingLevelMap: target.thinkingLevelMap.map((row) => ({ ...row, control: { ...row.control } })),
  }
}

function editTarget(target: RouteTargetForm, isNew = false): void {
  groupSheet.open = false
  batchAddSheet.open = false
  targetEditorClosing = false
  targetEditorTarget = cloneTarget(target)
  targetEditorIsNew = isNew
  targetEditorInitiallyEnabled = target.enabled
  targetEditorOpen = true
  if (targetEditorTarget.backendKind === 'worker') {
    if (targetEditorTarget.workerId && (target.loading || targetEditorTarget.workerInventory.length === 0)) {
      void loadWorkerInventory(targetEditorTarget)
    }
  } else if (targetEditorTarget.providerId && (target.loading || targetEditorTarget.inventory.length === 0)) {
    void loadInventory(targetEditorTarget)
  }
}

function closeTargetEditor(save: boolean): void {
  const target = targetEditorTarget
  if (save && target?.enabled && target.backendKind === 'provider' && form.purpose === 'inference') {
    const levels = unwritableThinkingLevels(target)
    if (levels.length > 0) {
      target.validationError = m.model_editor_thinking_enable_blocked({ levels: formatList(levels) })
      return
    }
  }
  targetEditorClosing = true
  if (target) {
    const index = targets.findIndex((candidate) => candidate.key === target.key)
    if (save && index >= 0) {
      const previous = targets[index]
      const scopeChanged =
        previous.enabled !== target.enabled ||
        previous.priority !== target.priority ||
        previous.model.trim() !== target.model.trim() ||
        targetProviderType(previous, providers) !== targetProviderType(target, providers)
      if (scopeChanged && target.configMode === 'shared') {
        const nextScope: RouteTargetGroupScope = target.enabled
          ? { enabled: true, priority: target.priority }
          : { enabled: false }
        const peers = targets.filter((candidate) => candidate.key !== target.key)
        inheritGroupConfigForNewTarget(peers, target, nextScope, providers)
      }
      Object.assign(targets[index], cloneTarget(target))
    } else if (!save && targetEditorIsNew && index >= 0) {
      removeRouteTarget(targets, index)
    }
  }
  targetEditorTarget = undefined
  targetEditorIsNew = false
  targetEditorInitiallyEnabled = false
  targetEditorOpen = false
}

function deleteEditedTarget(): void {
  const target = targetEditorTarget
  if (!target || target.enabled) return
  targetEditorClosing = true
  const index = targets.findIndex((candidate) => candidate.key === target.key)
  if (index >= 0) removeRouteTarget(targets, index)
  targetEditorTarget = undefined
  targetEditorIsNew = false
  targetEditorOpen = false
}

function removeDisabledTarget(target: RouteTargetForm): void {
  if (target.enabled) return
  const index = targets.findIndex((candidate) => candidate.key === target.key)
  if (index >= 0) removeRouteTarget(targets, index)
}

function acceptImmediateThinkingMap(target: RouteTargetForm, thinkingLevelMap: ThinkingLevelMapping[]): void {
  const nextMap = thinkingLevelMap.map((row) => ({ ...row, control: { ...row.control } }))
  target.thinkingLevelMap = nextMap
  const currentTarget = targets.find((candidate) => candidate.key === target.key)
  if (currentTarget) currentTarget.thinkingLevelMap = nextMap
  savedDraft = {
    ...savedDraft,
    targets: savedDraft.targets.map((candidate) =>
      candidate.key === target.key ? { ...candidate, thinkingLevelMap: nextMap } : candidate,
    ),
  }
}

async function discardDraftAndLeave(): Promise<void> {
  const navigate = pendingNavigation

  pendingNavigation = undefined
  leaveConfirmOpen = false

  if (!navigate) return

  savedDraft = draftSnapshot()
  await tick()
  await navigate()
}

function keepEditing(): void {
  pendingNavigation = undefined
}

function targetIndex(target: RouteTargetForm): number {
  return targets.findIndex((candidate) => candidate.key === target.key)
}

function targetProviderLabel(target: RouteTargetForm): string {
  if (target.backendKind === 'worker') {
    const workerName = workers.find((worker) => worker.id === target.workerId)?.name?.trim() || target.workerId
    if (!workerName) return m.model_editor_unconfigured_target()
    return target.engineId ? `${workerName} · ${target.engineId}` : workerName
  }
  return (
    providers.find((provider) => provider.id === target.providerId)?.name ||
    target.providerId ||
    m.model_editor_unconfigured_target()
  )
}

function shortProtocolLabel(raw: string): string {
  const resolved = resolveProtocol(raw)
  switch (resolved) {
    case 'openai-compatible':
      return 'OpenAI Compatible'
    case 'open-responses':
      return 'Open Responses'
    case 'anthropic-messages':
      return 'Anthropic'
    case 'google-gemini':
      return 'Google Gemini'
    case 'bedrock-converse':
      return 'Bedrock'
    case 'cohere-chat':
      return 'Cohere'
    case 'watsonx-text-chat':
      return 'watsonx.ai'
    case 'gateway-language-model':
      return 'Vercel AI Gateway'
    default:
      return protocolDisplayName(raw) ?? raw
  }
}

function providerTypeLabel(providerType: string): string {
  const normalized = providerType.trim()
  if (!normalized) return ''
  if (normalized.startsWith('worker:')) {
    const parts = normalized.split(':')
    const workerId = parts[1] ?? ''
    const engineId = parts.slice(2).join(':')
    const workerName = workers.find((worker) => worker.id === workerId)?.name?.trim() || workerId
    return engineId ? `${workerName} · ${engineId}` : workerName
  }
  if (normalized === 'custom') return m.provider_options_custom()
  if (normalized.startsWith('custom:')) {
    const protocol = normalized.slice('custom:'.length).trim()
    return protocol ? `${m.provider_options_custom()} · ${shortProtocolLabel(protocol)}` : m.provider_options_custom()
  }
  const descriptorName = providerDescriptorNames.get(normalized)
  if (descriptorName) return descriptorName
  if (normalized.startsWith('provider:') || normalized.startsWith('unknown:')) {
    const id = normalized.slice(normalized.indexOf(':') + 1)
    return providers.find((provider) => provider.id === id)?.name || id
  }
  if (resolveProtocol(normalized)) return shortProtocolLabel(normalized)
  return normalized
}

function duplicatedModelsInGroups(groups: readonly RouteTargetModelGroup[]): Set<string> {
  const counts: Record<string, number> = {}
  for (const group of groups) {
    const modelId = group.model.trim()
    if (!modelId) continue
    counts[modelId] = (counts[modelId] ?? 0) + 1
  }
  return new Set(
    Object.entries(counts)
      .filter(([, count]) => count > 1)
      .map(([modelId]) => modelId),
  )
}

function routeProviderIdsForModel(modelId: string): Set<string> {
  const normalized = modelId.trim()
  if (!normalized) return new Set<string>()
  return new Set(
    targets
      .filter(
        (candidate) =>
          candidate.backendKind === 'provider' && candidate.providerId && candidate.model.trim() === normalized,
      )
      .map((candidate) => candidate.providerId),
  )
}

function targetModelIdentity(
  target: RouteTargetForm,
  summary: ProviderModelSummary | undefined,
): { label: string; technical: boolean } {
  const modelId = target.model.trim()
  if (target.backendKind === 'worker') {
    const workerModel = selectedWorkerModel(target)
    const name = workerModel?.display_name?.trim() || target.modelName?.trim()
    if (name) return { label: name, technical: name === modelId }
    return modelId
      ? { label: modelId, technical: true }
      : { label: m.model_editor_choose_worker_model(), technical: false }
  }
  const name = summary?.name.trim() || target.modelName?.trim()
  if (name) return { label: name, technical: name === modelId }
  return modelId ? { label: modelId, technical: true } : { label: m.model_editor_choose_model(), technical: false }
}

function groupModelSummary(group: RouteTargetModelGroup): ProviderModelSummary | undefined {
  for (const member of group.targets) {
    if (member.backendKind !== 'provider') continue
    const summary = selectedSummary(member)
    if (summary) return summary
  }
  return undefined
}

function groupDisplayName(group: RouteTargetModelGroup, summary: ProviderModelSummary | undefined): string {
  const fromSummary = summary?.name.trim()
  if (fromSummary) return fromSummary
  for (const member of group.targets) {
    if (member.backendKind === 'worker') {
      const workerName = selectedWorkerModel(member)?.display_name?.trim()
      if (workerName) return workerName
    }
  }
  const fromTarget = group.targets.find((member) => member.modelName?.trim())?.modelName?.trim()
  if (fromTarget) return fromTarget
  return group.model.trim() || m.model_editor_choose_model()
}

function formatThinkingRange(levels: readonly ThinkingLevel[]): string {
  if (levels.length === 0) return ''
  if (levels.length === 1) return levels[0]
  return `${levels[0]}–${levels[levels.length - 1]}`
}

function formatGroupConfigSummary(
  config: TargetGroupConfig,
  options?: { isWorker?: boolean; maxQueueWaitMs?: number | null },
): string {
  const summary = summarizeTargetGroupConfig(config)
  const parts = [
    `${summary.timeoutSeconds}${m.model_editor_unit_seconds()}`,
    m.model_editor_summary_retries({ count: summary.retryBudget }),
    `${summary.cooldownSeconds}${m.model_editor_unit_seconds()}`,
  ]
  if (options?.isWorker) {
    if (options.maxQueueWaitMs != null) {
      parts.push(m.model_editor_summary_queue_wait({ ms: options.maxQueueWaitMs }))
    }
  } else if (form.purpose === 'inference') {
    const range = formatThinkingRange(summary.enabledThinkingLevels)
    if (range) parts.push(m.model_editor_thinking_summary_prefix({ range }))
  }
  return parts.join(' · ')
}

function layerStatsLabel(groupCount: number, accountCount: number): string {
  if (groupCount > 1) return m.model_editor_layer_stats({ groups: groupCount, accounts: accountCount })
  return accountCount === 1
    ? m.model_editor_layer_stats_single_account()
    : m.model_editor_layer_stats_single_group({ accounts: accountCount })
}

function targetIssueLabels(target: RouteTargetForm, summary: ProviderModelSummary | undefined): string[] {
  const labels: string[] = []
  if (target.backendKind === 'worker') {
    const workerModel = selectedWorkerModel(target)
    if (target.persisted && workerModel && workerModel.install_state !== 'ready') {
      labels.push(m.model_editor_worker_model_unavailable())
    }
    return labels
  }
  if (target.persisted && summary && !summary.available) labels.push(m.model_editor_model_no_longer_available())
  if (form.purpose === 'inference' && !target.loading && unwritableThinkingLevels(target, summary).length > 0) {
    labels.push(m.model_editor_thinking_map_unwritable())
  }
  return labels
}

function targetConfigured(target: RouteTargetForm): boolean {
  return isTargetConfigured(target)
}

function matchesScope(target: RouteTargetForm, scope: RouteTargetGroupScope): boolean {
  if (!scope.enabled) return !target.enabled
  return target.enabled && target.priority === scope.priority
}

function layerNumberForScope(scope: RouteTargetGroupScope): number | null {
  if (!scope.enabled) return null
  const idx = targetLanes.findIndex((lane) => lane.priority === scope.priority)
  return idx >= 0 ? idx + 1 : null
}

// Derived state for TargetDetailSheet's group context
const targetEditorGroupPeers = $derived.by(() => {
  const edited = targetEditorTarget
  if (!edited || !edited.model.trim() || !edited.providerId.trim()) {
    return { count: 0, sharedPeerConfig: undefined as TargetGroupConfig | undefined }
  }
  const normalized = edited.model.trim()
  const editedType = targetProviderType(edited, providers)
  const scope: RouteTargetGroupScope = edited.enabled
    ? { enabled: true, priority: edited.priority }
    : { enabled: false }
  const peers = targets.filter(
    (candidate) =>
      candidate.key !== edited.key &&
      matchesScope(candidate, scope) &&
      candidate.model.trim() === normalized &&
      targetProviderType(candidate, providers) === editedType,
  )
  const sharedPeer = peers.find((candidate) => candidate.configMode === 'shared')
  return { count: peers.length + 1, sharedPeerConfig: sharedPeer ? extractTargetGroupConfig(sharedPeer) : undefined }
})

const targetEditorProviderTypeLabel = $derived(
  targetEditorTarget?.providerId ? providerTypeLabel(targetProviderType(targetEditorTarget, providers)) : '',
)

// Derived state for GroupConfigSheet
const activeGroupMembers = $derived.by(() => {
  if (!groupSheet.open) return [] as RouteTargetForm[]
  const normalized = groupSheet.model.trim()
  return targets.filter(
    (candidate) =>
      matchesScope(candidate, groupSheet.scope) &&
      candidate.model.trim() === normalized &&
      targetProviderType(candidate, providers) === groupSheet.providerType,
  )
})

const activeGroupData = $derived.by(() => {
  if (activeGroupMembers.length === 0) return undefined
  const groups = groupLaneTargetsByModel(activeGroupMembers, groupSheet.scope, providers)
  return groups[0]
})

const activeGroupSummary = $derived(activeGroupData ? groupModelSummary(activeGroupData) : undefined)
const activeGroupModelName = $derived(
  activeGroupData ? groupDisplayName(activeGroupData, activeGroupSummary) : groupSheet.model,
)
const activeGroupLayerNumber = $derived(layerNumberForScope(groupSheet.scope))
const activeGroupProviderTypeLabel = $derived(providerTypeLabel(groupSheet.providerType))

// Derived state for BatchAddSheet
const batchAddExistingProviders = $derived.by(() => {
  if (!batchAddSheet.open) return new Set<string>()
  const normalized = batchAddSheet.model.trim()
  return new Set(
    targets
      .filter(
        (candidate) =>
          matchesScope(candidate, batchAddSheet.scope) &&
          candidate.model.trim() === normalized &&
          targetProviderType(candidate, providers) === batchAddSheet.providerType,
      )
      .map((candidate) => candidate.providerId),
  )
})

const batchAddRouteProviders = $derived.by(() => {
  if (!batchAddSheet.open) return new Set<string>()
  return routeProviderIdsForModel(batchAddSheet.model)
})

const batchAddProviders = $derived.by(() => {
  const availableIds = new Set(availableProviders.map((provider) => provider.id))
  const extraBound = providers.filter(
    (provider) => !availableIds.has(provider.id) && batchAddRouteProviders.has(provider.id),
  )
  return extraBound.length > 0 ? [...availableProviders, ...extraBound] : availableProviders
})

const batchAddModelName = $derived.by(() => {
  const normalized = batchAddSheet.model.trim()
  const sample =
    targets.find(
      (candidate) =>
        candidate.model.trim() === normalized &&
        targetProviderType(candidate, providers) === batchAddSheet.providerType,
    ) ?? targets.find((candidate) => candidate.model.trim() === normalized)
  if (!sample) return normalized
  const summary = selectedSummary(sample)
  return summary?.name.trim() || sample.modelName?.trim() || normalized
})
const batchAddLayerNumber = $derived(layerNumberForScope(batchAddSheet.scope))
const batchAddProviderTypeLabel = $derived(providerTypeLabel(batchAddSheet.providerType))

function openGroupConfig(scope: RouteTargetGroupScope, modelId: string, providerType: string): void {
  targetEditorOpen = false
  targetEditorTarget = undefined
  batchAddSheet.open = false
  groupSheet = { open: true, sessionId: groupSheet.sessionId + 1, scope, model: modelId, providerType }
}

function openBatchAdd(
  scope: RouteTargetGroupScope,
  modelId: string,
  providerType: string,
  initialSource: TargetBackendKind = 'provider',
): void {
  if (initialSource === 'provider' && (!modelId.trim() || !providerType.trim())) return
  targetEditorOpen = false
  targetEditorTarget = undefined
  groupSheet.open = false
  batchAddSheet = {
    open: true,
    sessionId: batchAddSheet.sessionId + 1,
    initialSource,
    scope,
    model: modelId,
    providerType,
  }
}

function openWorkerBatchAddForLane(scope: RouteTargetGroupScope): void {
  openBatchAdd(scope, '', '', 'worker')
}

async function prepareGroupModel(member: RouteTargetForm, modelId: string) {
  // 先在临时目标上继承目标组配置或加载新模型的默认映射；取消抽屉不改动路由草稿。
  const draft = createRouteTarget([], { key: member.key, providerId: member.providerId, model: modelId })
  const inherited = inheritGroupConfigForNewTarget(targets, draft, groupSheet.scope, providers)
  if (!inherited) await loadThinkingMap(draft)
  if (draft.validationError) throw new Error(draft.validationError)
  return { model: modelId, inherited, config: extractTargetGroupConfig(draft) }
}

function handleApplyGroupConfig(nextConfig: TargetGroupConfig, overwriteCustom: boolean, nextModel: string): void {
  const result = updateModelGroupConfig(targets, groupSheet.scope, groupSheet.model, nextConfig, {
    nextModel,
    overwriteCustom,
    providerType: groupSheet.providerType,
    providers,
  })
  groupSheet.open = false
  if (result.updatedCount > 0) {
    toast.success(m.model_editor_group_updated_toast({ count: result.updatedCount }))
  }
}

function resolveGroupServerPriority(scope: RouteTargetGroupScope, members: RouteTargetForm[]): number | null {
  if (scope.enabled) return scope.priority
  const persisted = members.filter((member) => member.persisted && Boolean(member.id))
  if (persisted.length === 0) return null
  return persisted[0].priority
}

function applyServerGroupThinkingResponse(
  updated: Route,
  affectedIds: ReadonlySet<string>,
): ThinkingLevelMapping[] | null {
  let firstMap: ThinkingLevelMapping[] | null = null
  const updatedById = new Map(updated.targets.map((item) => [item.id, item]))
  const nextSavedTargets = savedDraft.targets.map((saved) => {
    if (!saved.id || !affectedIds.has(saved.id)) return saved
    const fresh = updatedById.get(saved.id)
    if (!fresh) return saved
    const cloned = fresh.thinking_level_map.map((row) => ({ ...row, control: { ...row.control } }))
    return { ...saved, thinkingLevelMap: cloned }
  })
  for (const target of targets) {
    if (!target.id || !affectedIds.has(target.id)) continue
    const fresh = updatedById.get(target.id)
    if (!fresh) continue
    const cloned = fresh.thinking_level_map.map((row) => ({ ...row, control: { ...row.control } }))
    target.thinkingLevelMap = cloned
    if (!firstMap) firstMap = cloned
  }
  savedDraft = { ...savedDraft, targets: nextSavedTargets }
  return firstMap
}

async function handleRegenerateGroupThinking(overwriteCustom: boolean): Promise<ThinkingLevelMapping[] | null> {
  if (!savedRouteId) return null
  const affected = overwriteCustom
    ? activeGroupMembers
    : activeGroupMembers.filter((member) => member.configMode === 'shared')
  const priority = resolveGroupServerPriority(groupSheet.scope, affected)
  if (priority === null) return null
  try {
    const updated = await admin.models.regenerateGroupThinkingMap(savedRouteId, {
      enabled: groupSheet.scope.enabled,
      priority,
      model: groupSheet.model,
      provider_type: groupSheet.providerType || undefined,
      include_custom: overwriteCustom,
    })
    const affectedIds = new Set(affected.map((member) => member.id).filter((id): id is string => Boolean(id)))
    return applyServerGroupThinkingResponse(updated, affectedIds)
  } catch (error) {
    throw new Error(localizeBackendErrorMessage(error))
  }
}

async function handleResetGroupThinkingRow(
  level: ThinkingLevel,
  overwriteCustom: boolean,
): Promise<ThinkingLevelMapping[] | null> {
  if (!savedRouteId) return null
  const affected = overwriteCustom
    ? activeGroupMembers
    : activeGroupMembers.filter((member) => member.configMode === 'shared')
  const priority = resolveGroupServerPriority(groupSheet.scope, affected)
  if (priority === null) return null
  try {
    const updated = await admin.models.resetGroupThinkingMapping(savedRouteId, {
      enabled: groupSheet.scope.enabled,
      priority,
      model: groupSheet.model,
      provider_type: groupSheet.providerType || undefined,
      level,
      include_custom: overwriteCustom,
    })
    const affectedIds = new Set(affected.map((member) => member.id).filter((id): id is string => Boolean(id)))
    return applyServerGroupThinkingResponse(updated, affectedIds)
  } catch (error) {
    throw new Error(localizeBackendErrorMessage(error))
  }
}

function handleBatchAddSubmit(
  providerIds: string[],
  loadedInventories: ReadonlyMap<string, ProviderModelSummary[]>,
): void {
  const scope = batchAddSheet.scope
  const modelId = batchAddSheet.model.trim()
  const modelName = batchAddModelName !== modelId ? batchAddModelName : null
  batchAddSheet.open = false
  if (providerIds.length === 0 || !modelId) return

  const created: { target: RouteTargetForm; inherited: boolean }[] = []
  for (const providerId of providerIds) {
    const preloaded = loadedInventories.get(providerId)
    const draft = createRouteTarget(targets, {
      providerId,
      model: modelId,
      modelName,
      enabled: scope.enabled,
      priority: scope.enabled ? scope.priority : 0,
      configMode: 'shared',
      inventory: preloaded ? [...preloaded] : [],
    })
    const inherited = inheritGroupConfigForNewTarget(targets, draft, scope, providers)
    targets.push(draft)
    created.push({ target: draft, inherited })
  }

  void Promise.all(
    created.map(async ({ target, inherited }) => {
      if (target.inventory.length > 0) {
        const summary = selectedSummary(target)
        target.custom = !summary
        const trimmedName = summary?.name?.trim()
        if (trimmedName) target.modelName = trimmedName
        if (summary && (!inherited || target.thinkingLevelMap.length === 0)) {
          await loadThinkingMap(target)
        }
      } else {
        await loadInventory(target, false, inherited)
      }
    }),
  )

  toast.success(m.model_editor_batch_add_added_toast({ count: created.length }))
}

function handleBatchAddWorkers(
  workerId: string,
  items: WorkerModelInventoryItem[],
  loadedInventory: WorkerModelInventoryItem[],
): void {
  const scope = batchAddSheet.scope
  batchAddSheet.open = false
  if (!workerId || items.length === 0) return
  if (loadedInventory.length > 0) {
    workerInventoryCache.set(workerId, loadedInventory)
  }
  for (const item of items) {
    const draft = createRouteTarget(targets, {
      backendKind: 'worker',
      workerId,
      engineId: item.engine_id,
      model: item.model_id,
      modelName: item.display_name?.trim() || null,
      enabled: scope.enabled,
      priority: scope.enabled ? scope.priority : 0,
      configMode: 'shared',
      workerInventory: [...loadedInventory],
    })
    targets.push(draft)
  }
  toast.success(m.model_editor_batch_add_added_toast({ count: items.length }))
}

// ==================== Unified Pointer Drag Engine ====================

async function dropSingleTarget(key: string, zone: Element): Promise<void> {
  const slot = zone.getAttribute('data-slot')
  if (!slot) return
  if (slot === 'target-dock') {
    if (!moveRouteTargetToDock(targets, key)) {
      toast.error(m.model_editor_last_enabled_target_required())
    }
    return
  }

  const target = targets.find((candidate) => candidate.key === key)
  if (!target) return

  if (slot === 'target-priority-connector') {
    if (!targetConfigured(target)) {
      toast.error(m.model_editor_complete_target_before_enabling())
      return
    }
    if (!target.enabled && (await blockEnableForUnwritableThinking(target))) return
    const insertion = insertionFromZone(zone)
    if (!insertion) return
    if (!moveRouteTargetToInsertion(targets, key, insertion)) {
      toast.error(m.model_editor_cannot_create_priority_layer())
    }
    return
  }

  const priority = Number(zone.closest('[data-slot="target-lane"]')?.getAttribute('data-priority'))
  if (!Number.isFinite(priority)) return
  const beforeKey = slot === 'target-card' ? (zone.getAttribute('data-key') ?? undefined) : undefined

  if (beforeKey && target.enabled && target.priority === priority) {
    reorderRouteTargetBefore(targets, key, beforeKey)
    return
  }
  if (!target.enabled && (await blockEnableForUnwritableThinking(target))) return
  const moved = moveTargetToLaneWithInheritance(targets, key, priority, providers)
  if (!moved.ok) {
    toast.error(m.model_editor_complete_target_before_enabling())
    return
  }
  if (moved.inheritedFromGroup) {
    toast.info(m.model_editor_group_inherited_toast({ provider: targetProviderLabel(target) }))
  }
}

async function dropModelGroup(keys: readonly string[], zone: Element): Promise<void> {
  const slot = zone.getAttribute('data-slot')
  if (!slot) return
  if (slot === 'target-dock') {
    if (!moveModelGroupToDock(targets, keys)) {
      toast.error(m.model_editor_last_enabled_target_required())
    }
    return
  }

  const members = targets.filter((candidate) => keys.includes(candidate.key))
  if (members.length === 0) return
  if (members.some((member) => !targetConfigured(member))) {
    toast.error(m.model_editor_complete_target_before_enabling())
    return
  }
  for (const member of members) {
    if (!member.enabled && (await blockEnableForUnwritableThinking(member))) return
  }

  if (slot === 'target-priority-connector') {
    const insertion = insertionFromZone(zone)
    if (!insertion) return
    if (!moveModelGroupToInsertion(targets, keys, insertion)) {
      toast.error(m.model_editor_cannot_create_priority_layer())
    }
    return
  }

  const priority = Number(zone.closest('[data-slot="target-lane"]')?.getAttribute('data-priority'))
  if (!Number.isFinite(priority)) return
  const moved = moveModelGroupToLane(targets, keys, priority, providers)
  if (!moved.ok) {
    toast.error(m.model_editor_complete_target_before_enabling())
    return
  }
  if (moved.syncedShared > 0) {
    toast.info(m.model_editor_group_synced_toast({ count: moved.syncedShared }))
  }
}

function insertionFromZone(zone: Element): RouteTargetInsertion | null {
  const position = zone.getAttribute('data-position') ?? ''
  if (position === 'top' || position === 'empty') return { position: 'top' }
  if (position === 'bottom') return { position: 'bottom' }
  const upperPriority = Number(zone.getAttribute('data-upper-priority'))
  const lowerPriority = Number(zone.getAttribute('data-lower-priority'))
  if (!Number.isFinite(upperPriority) || !Number.isFinite(lowerPriority)) return null
  return { position: 'between', upperPriority, lowerPriority }
}

function startTargetPointerDrag(event: PointerEvent, target: RouteTargetForm, fromHandle: boolean): void {
  if (!fromHandle) {
    if (event.pointerType === 'touch') return
    if ((event.target as Element | null)?.closest('button, a, input, select')) return
  } else {
    event.stopPropagation()
  }
  const source = (event.currentTarget as HTMLElement).closest<HTMLElement>('[data-slot="target-card"]')
  if (!source) return
  beginPointerDrag(event, {
    source,
    zoneSelector: DROP_ZONE_SELECTOR,
    onStart: () => {
      activeDrag = { kind: 'target', key: target.key }
    },
    onDrop: async (zone) => {
      try {
        if (zone) await dropSingleTarget(target.key, zone)
      } finally {
        activeDrag = null
      }
    },
    onCancel: () => {
      activeDrag = null
    },
  })
}

function startGroupPointerDrag(event: PointerEvent, group: RouteTargetModelGroup): void {
  event.stopPropagation()
  const source = (event.currentTarget as HTMLElement).closest<HTMLElement>('[data-slot="target-model-group"]')
  if (!source) return
  const keys = group.targets.map((member) => member.key)
  beginPointerDrag(event, {
    source,
    zoneSelector: DROP_ZONE_SELECTOR,
    onStart: () => {
      activeDrag = { kind: 'group', key: group.key, keys, model: group.model }
    },
    onDrop: async (zone) => {
      try {
        if (zone) await dropModelGroup(keys, zone)
      } finally {
        activeDrag = null
      }
    },
    onCancel: () => {
      activeDrag = null
    },
  })
}

function handleStepSingleTarget(target: RouteTargetForm, direction: 'up' | 'down'): void {
  const result = stepTargetSplitMerge(targets, target.key, direction, providers)
  if (result.ok && result.inheritedFromGroup) {
    toast.info(m.model_editor_group_inherited_toast({ provider: targetProviderLabel(target) }))
  }
}

function handleRemoveTarget(target: RouteTargetForm): void {
  const index = targets.findIndex((candidate) => candidate.key === target.key)
  if (index < 0) return
  if (!removeRouteTarget(targets, index)) {
    toast.error(m.model_editor_last_enabled_target_required())
  }
}

function handleTargetCardKeydown(event: KeyboardEvent, target: RouteTargetForm): void {
  if (event.target !== event.currentTarget) return
  if (event.key === 'Enter' || event.key === ' ') {
    event.preventDefault()
    editTarget(target)
    return
  }
  if (
    !event.ctrlKey &&
    !event.metaKey &&
    !event.shiftKey &&
    (event.key === 'ArrowUp' || event.key === 'ArrowDown') &&
    target.enabled
  ) {
    event.preventDefault()
    handleStepSingleTarget(target, event.key === 'ArrowUp' ? 'up' : 'down')
  }
}

// ==================== Layer & Group Quick Actions ====================

function handleSwapLanes(upperPriority: number, lowerPriority: number): void {
  swapAdjacentLanes(targets, upperPriority, lowerPriority)
}

function handleMergeLaneIntoUpper(lowerPriority: number, upperPriority: number): void {
  const result = mergeLaneIntoUpper(targets, lowerPriority, upperPriority, providers)
  if (result.syncedShared > 0) {
    toast.info(m.model_editor_group_synced_toast({ count: result.syncedShared }))
  }
}

function handleStepGroup(group: RouteTargetModelGroup, direction: 'up' | 'down'): void {
  stepModelGroup(
    targets,
    group.targets.map((member) => member.key),
    direction,
  )
}

function handleMoveGroupToExistingLayer(group: RouteTargetModelGroup, targetPriority: number): void {
  const moved = moveModelGroupToLane(
    targets,
    group.targets.map((member) => member.key),
    targetPriority,
    providers,
  )
  if (!moved.ok) {
    toast.error(m.model_editor_complete_target_before_enabling())
    return
  }
  if (moved.syncedShared > 0) {
    toast.info(m.model_editor_group_synced_toast({ count: moved.syncedShared }))
  }
}

function handleSplitGroupToNewLayer(group: RouteTargetModelGroup, laneIndex: number): void {
  const keys = group.targets.map((member) => member.key)
  const currentLane = targetLanes[laneIndex]
  if (!currentLane) return
  const insertion: RouteTargetInsertion =
    laneIndex < targetLanes.length - 1
      ? { position: 'between', upperPriority: currentLane.priority, lowerPriority: targetLanes[laneIndex + 1].priority }
      : { position: 'bottom' }
  if (!moveModelGroupToInsertion(targets, keys, insertion)) {
    toast.error(m.model_editor_cannot_create_priority_layer())
  }
}

function handleDisableGroup(group: RouteTargetModelGroup): void {
  if (
    !moveModelGroupToDock(
      targets,
      group.targets.map((member) => member.key),
    )
  ) {
    toast.error(m.model_editor_last_enabled_target_required())
  }
}

function insertionLabel(insertion: RouteTargetInsertion, upperLayer: number | null, lowerLayer: number | null): string {
  if (insertion.position === 'top') return m.model_editor_insert_higher_priority()
  if (insertion.position === 'bottom') return m.model_editor_insert_lower_priority()
  if (upperLayer !== null && lowerLayer !== null) {
    return m.model_editor_insert_between_layers({ upper: upperLayer, lower: lowerLayer })
  }
  return m.model_editor_insert_new_priority()
}

// ==================== Thinking Levels & Validation ====================

function targetSupportsThinkingLevel(target: RouteTargetForm, level: ThinkingLevel): boolean {
  return target.thinkingLevelMap.some((row) => row.level === level && row.control.type !== 'hidden')
}

const supportedThinkingLevels = $derived(routeSupportedThinkingLevels(targets))
const defaultThinkingLevelUnsupported = $derived(
  form.defaultThinkingLevel !== UNSPECIFIED_THINKING_LEVEL &&
    !supportedThinkingLevels.includes(form.defaultThinkingLevel as ThinkingLevel),
)

function defaultThinkingLevelLabel(): string {
  return form.defaultThinkingLevel === UNSPECIFIED_THINKING_LEVEL
    ? m.model_editor_thinking_level_provider_default()
    : form.defaultThinkingLevel
}

function targetLabel(target: RouteTargetForm, index: number): string {
  const destination = m.model_editor_destination_value({ index: index + 1 })
  const backendLabel = targetProviderLabel(target)
  const modelId = target.model.trim()
  return [destination, backendLabel, modelId].filter(Boolean).join(' · ')
}

function thinkingLevelBlockers(level: ThinkingLevel): string[] {
  return targets.flatMap((target, index) =>
    !target.enabled ? [] : targetSupportsThinkingLevel(target, level) ? [] : [targetLabel(target, index)],
  )
}

function targetThinkingContext(
  target: RouteTargetForm,
  summary: ProviderModelSummary | undefined = selectedSummary(target),
): ThinkingControlContext {
  return thinkingControlContext(
    providers.find((provider) => provider.id === target.providerId),
    summary?.specification?.reasoning_efforts,
  )
}

function unwritableThinkingLevels(target: RouteTargetForm, summary = selectedSummary(target)): ThinkingLevel[] {
  if (target.backendKind !== 'provider' || form.purpose !== 'inference') return []
  return unrepresentableThinkingLevels(target.thinkingLevelMap, targetThinkingContext(target, summary))
}

async function blockEnableForUnwritableThinking(target: RouteTargetForm): Promise<boolean> {
  if (target.backendKind !== 'provider' || form.purpose !== 'inference') return false
  if (target.thinkingLevelMap.length === 0 && target.providerId && target.model.trim()) {
    await loadThinkingMap(target)
  }
  const levels = unwritableThinkingLevels(target)
  if (levels.length === 0) return false
  toast.error(m.model_editor_thinking_enable_blocked({ levels: formatList(levels) }))
  activeDrag = null
  editTarget(target)
  return true
}

async function resetThinkingRow(target: RouteTargetForm, level: ThinkingLevel): Promise<void> {
  if (!initialModel || !target.id) return
  target.validationError = ''
  try {
    const updated = await admin.models.resetThinkingMapping(initialModel.model_id, target.id, level)
    acceptImmediateThinkingMap(
      target,
      updated.targets.find((candidate) => candidate.id === target.id)?.thinking_level_map ?? target.thinkingLevelMap,
    )
  } catch (error) {
    target.validationError = localizeBackendErrorMessage(error)
  }
}

async function regenerateThinkingMap(target: RouteTargetForm): Promise<void> {
  if (!initialModel || !target.id) return

  target.validationError = ''
  try {
    const updated = await admin.models.regenerateThinkingMap(initialModel.model_id, target.id)
    acceptImmediateThinkingMap(
      target,
      updated.targets.find((candidate) => candidate.id === target.id)?.thinking_level_map ?? target.thinkingLevelMap,
    )
  } catch (error) {
    target.validationError = localizeBackendErrorMessage(error)
  }
}

// ==================== Save & Delete Model ====================

async function saveModel(): Promise<void> {
  saveError = ''
  billingErrors = []
  billingTouched = true
  const builtBilling = buildRouteBilling(billing)
  if (builtBilling.errors.length > 0) {
    billingErrors = builtBilling.errors
    saveError = builtBilling.errors[0] ?? m.billing_price_invalid()
    return
  }
  if (!form.purpose) {
    saveError = m.route_purpose_reconfigure()
    return
  }
  const purposeChanged = initialModel?.purpose !== form.purpose
  if (purposeChanged && purposeBlockers.length > 0) {
    saveError = `${m.route_purpose_blockers()} ${formatList(
      purposeBlockers.map((target) => `${targetProviderLabel(target)} · ${target.model}`),
    )}`
    toast.error(saveError)
    return
  }
  const targetsChanged = !initialModel || JSON.stringify(draftSnapshot().targets) !== JSON.stringify(savedDraft.targets)
  const result = targetsChanged ? buildRouteTargets(targets, providers, { purpose: form.purpose }) : undefined
  if (result?.error && result.error !== 'incomplete-target' && result.error !== 'no-enabled-target') {
    toast.error(m.model_editor_invalid_target_controls())
    return
  }
  const cleanTargets = result?.targets
  if (!form.modelId.trim() || (targetsChanged && (!cleanTargets?.some((target) => target.enabled) || result?.error))) {
    toast.error(m.model_editor_enabled_destination_required())
    return
  }

  const blocked =
    targetsChanged && form.purpose === 'inference'
      ? targets.find(
          (target) =>
            target.enabled && target.backendKind === 'provider' && unwritableThinkingLevels(target).length > 0,
        )
      : undefined
  if (blocked) {
    toast.error(m.model_editor_thinking_enable_blocked({ levels: formatList(unwritableThinkingLevels(blocked)) }))
    editTarget(blocked)
    return
  }

  saving = true
  try {
    if (targetsChanged) {
      for (const target of targets) {
        if (target.backendKind !== 'provider') continue
        const modelId = target.model.trim()
        const needsSnapshot =
          target.custom && !target.persisted && !target.inventory.some((providerModel) => providerModel.id === modelId)
        if (needsSnapshot) {
          await admin.providers.createManualModel(
            target.providerId,
            modelId,
            JSON.stringify({ id: modelId, name: modelId }),
          )
        }
      }
    }

    const input = {
      model_id: form.modelId.trim(),
      purpose: form.purpose,
      display_name: form.displayName.trim() || null,
      balance: form.balance,
      default_thinking_level:
        form.purpose === 'inference' && form.defaultThinkingLevel !== UNSPECIFIED_THINKING_LEVEL
          ? (form.defaultThinkingLevel as ThinkingLevel)
          : null,
      billing: builtBilling.billing,
    }

    if (initialModel) {
      await admin.models.update(initialModel.model_id, {
        ...input,
        ...(purposeChanged ? {} : { purpose: undefined }),
        is_enabled: form.enabled,
        ...(targetsChanged ? { targets: cleanTargets! } : {}),
      })
    } else {
      const created = await admin.models.create({ ...input, targets: cleanTargets! })
      if (!form.enabled) {
        try {
          await admin.models.update(created.model_id, { is_enabled: false })
        } catch {
          await invalidateRouteCatalogs(queryClient)
          toast.error(m.model_editor_model_was_added_but_not_disabled_review_status())
          savedDraft = draftSnapshot()
          await tick()
          await goto(resolve(`admin/models/${encodeURIComponent(created.model_id)}`))
          return
        }
      }
    }
    conflictOpen = false
    conflictBlockers = []
    await Promise.all([
      invalidateRouteCatalogs(queryClient),
      queryClient.invalidateQueries({ queryKey: ['api-keys'] }),
      queryClient.invalidateQueries({ queryKey: ['providers'] }),
    ])
    savedDraft = draftSnapshot()
    await tick()
    toast.success(m.model_editor_model_saved())
    onSaved?.()
    if (!onSaved) await goto(resolve('admin/models'))
  } catch (error) {
    if (isResourceConflictError(error)) {
      conflictAction = 'save'
      conflictTitle = m.resource_conflict_update_route_title({
        name: initialModel ? effectiveModelDisplayName(initialModel) : form.modelId.trim() || m.common_model(),
      })
      conflictBlockers = error.blockers
      conflictOpen = true
      if (initialModel) {
        void queryClient.invalidateQueries({ queryKey: ['models', initialModel.model_id] })
      }
      return
    }
    saveError = localizeBackendErrorMessage(error)
    toast.error(saveError)
    const failed = unrepresentableThinkingTarget(error)
    const target = failed
      ? targets.find(
          (candidate) =>
            candidate.backendKind === 'provider' &&
            candidate.providerId === failed.providerId &&
            candidate.model === failed.modelId,
        )
      : undefined
    if (target) {
      target.validationError = localizeBackendErrorMessage(error)
      editTarget(target)
    }
  } finally {
    saving = false
  }
}

async function deleteCurrentModel(): Promise<void> {
  if (!initialModel) return
  deleting = true
  try {
    await admin.models.delete(initialModel.model_id)
    deleteConfirmOpen = false
    conflictOpen = false
    conflictBlockers = []
    await Promise.all([
      invalidateRouteCatalogs(queryClient),
      queryClient.invalidateQueries({ queryKey: ['api-keys'] }),
      queryClient.invalidateQueries({ queryKey: ['web-search-config'] }),
      queryClient.invalidateQueries({ queryKey: ['media-understanding-config'] }),
    ])
    savedDraft = draftSnapshot()
    await tick()
    toast.success(m.models_model_deleted())
    await goto(resolve('admin/models'))
  } catch (error) {
    if (isResourceConflictError(error)) {
      deleteConfirmOpen = false
      conflictAction = 'delete'
      conflictTitle = m.resource_conflict_delete_route_title({ name: effectiveModelDisplayName(initialModel) })
      conflictBlockers = error.blockers
      conflictOpen = true
      return
    }
    toast.error(localizeBackendErrorMessage(error))
  } finally {
    deleting = false
  }
}

async function retryConflictAction(): Promise<void> {
  conflictRetrying = true
  try {
    if (conflictAction === 'delete') {
      await deleteCurrentModel()
    } else {
      await saveModel()
    }
  } finally {
    conflictRetrying = false
  }
}
</script>

{#snippet priorityConnector(
  insertion: RouteTargetInsertion,
  position: string,
  upperLayer: number | null,
  lowerLayer: number | null,
)}
  {@const isBetween = insertion.position === 'between'}
  {@const label = insertionLabel(insertion, upperLayer, lowerLayer)}
  <div
    data-slot="target-priority-connector"
    data-position={position}
    data-upper-priority={insertion.position === 'between' ? insertion.upperPriority : undefined}
    data-lower-priority={insertion.position === 'between' ? insertion.lowerPriority : undefined}
    class={[
      'relative mx-auto flex w-full items-center justify-center rounded-lg border transition-[border-color,background-color,color] duration-150 motion-reduce:transition-none',
      'h-6',
      isDragging
        ? 'border-dashed border-primary/60 bg-primary/5 text-primary data-[drag-over=true]:border-primary data-[drag-over=true]:bg-primary/20'
        : 'border-transparent text-muted-foreground',
    ]}
    role="group"
    aria-label={label}>
    {#if isDragging}
      <span class="inline-flex items-center gap-1.5 rounded-md bg-background/90 px-2.5 py-0.5 text-xs font-medium">
        <PlusIcon class="size-3.5" aria-hidden="true" />
        {label}
      </span>
    {:else if isBetween}
      <span class="inline-flex items-center gap-1.5 text-xs text-muted-foreground">
        <ArrowDownIcon class="size-3.5" aria-hidden="true" />
        {m.model_editor_layer_fallback_connector()}
      </span>
    {/if}
  </div>
{/snippet}

{#snippet targetStatus(target: RouteTargetForm)}
  {@const status = targetRuntimeStatus(target)}
  {@const mismatch = targetPurposeMismatch(target)}
  {@const providerDisabled = isTargetProviderDisabled(target, status)}
  {#if mismatch}
    <StatusIndicator compact tone="error" label={m.route_purpose_mismatch()} />
  {:else if providerDisabled}
    <StatusIndicator compact tone="neutral" label={m.model_editor_target_status_provider_disabled()} />
  {:else if status}
    {#if status.backend_kind === 'worker'}
      {@const statusTone = !status.worker_online
        ? 'error'
        : !status.model_ready || status.state !== 'available'
          ? 'warning'
          : 'healthy'}
      {@const statusLabel = !status.worker_online
        ? m.model_editor_target_status_worker_offline()
        : !status.model_ready
          ? m.model_editor_target_status_worker_model_unavailable()
          : status.state !== 'available'
            ? targetStateLabel(status.state, status.cooldown_remaining_ms)
            : m.model_editor_target_status_worker_ready()}
      <span data-slot="worker-runtime-status" class="inline-flex flex-wrap items-center gap-1.5">
        <StatusIndicator compact tone={statusTone} label={statusLabel} />
        {#if status.worker_online}
          <span
            data-slot="worker-queue-depth-chip"
            class={[
              'inline-flex items-center rounded border px-1.5 py-0.5 font-technical text-[11px] leading-tight tabular-nums',
              status.active_queue_depth > 0
                ? 'border-warning/40 bg-warning/10 text-warning'
                : 'border-border/75 bg-muted/35 text-muted-foreground',
            ]}>
            {m.model_editor_target_status_worker_queue({ count: status.active_queue_depth })}
          </span>
        {/if}
      </span>
    {:else}
      {@const statusLabel = status.credential_invalid
        ? m.model_editor_target_status_credential_invalid()
        : status.allowance_suspended
          ? m.allowances_suspended()
          : targetStateLabel(status.state, status.cooldown_remaining_ms)}
      {@const statusTone = status.credential_invalid
        ? 'error'
        : status.allowance_suspended
          ? 'warning'
          : status.state === 'available'
            ? 'healthy'
            : 'warning'}
      {#if statusTone === 'healthy'}
        <span class="route-status route-status--compact" data-tone="healthy" role="status" title={statusLabel}>
          <span class="route-status__mark" aria-hidden="true"></span>
          <span class="sr-only">{statusLabel}</span>
        </span>
      {:else}
        <StatusIndicator compact tone={statusTone} label={statusLabel} />
      {/if}
    {/if}
  {/if}
{/snippet}

{#snippet disabledTargetCard(target: RouteTargetForm, disambiguatingTypeLabel = '')}
  {@const isWorker = target.backendKind === 'worker'}
  {@const summary = isWorker ? undefined : selectedSummary(target)}
  {@const issueLabels = targetIssueLabels(target, summary)}
  {@const modelIdentity = targetModelIdentity(target, summary)}
  {@const mismatch = targetPurposeMismatch(target)}
  {@const providerDisabled = isTargetProviderDisabled(target)}
  {@const isCustom = target.configMode === 'custom'}
  {@const hasError = mismatch || issueLabels.length > 0}
  <div class="relative min-w-0">
    <div
      role="button"
      tabindex="0"
      aria-label={m.model_editor_edit_destination_value({ index: targetIndex(target) + 1 })}
      data-slot="target-card"
      data-enabled="false"
      data-backend-kind={target.backendKind}
      data-provider-disabled={providerDisabled ? 'true' : undefined}
      data-key={target.key}
      data-config-mode={target.configMode}
      class={[
        'group flex w-full min-w-0 cursor-grab select-none flex-col items-start rounded-md border bg-background px-2.5 py-2 pr-10 text-left transition-[border-color,background-color,opacity] hover:border-primary/40 focus-visible:outline-none focus-visible:ring-[3px] focus-visible:ring-ring/50 active:cursor-grabbing motion-reduce:transition-none',
        hasError
          ? 'border-destructive/50 bg-destructive/[0.04]'
          : providerDisabled
            ? 'border-dashed border-border bg-muted/25'
            : isCustom
              ? 'border-warning/50 bg-warning/[0.04]'
              : 'border-border',
        draggedKeys.has(target.key) && 'opacity-50',
      ]}
      onpointerdown={(event) => startTargetPointerDrag(event, target, false)}
      onclick={() => editTarget(target)}
      onkeydown={(event) => handleTargetCardKeydown(event, target)}>
      <div class="flex w-full min-w-0 flex-wrap items-center gap-x-2 gap-y-1">
        <span
          data-slot="target-drag-handle"
          role="presentation"
          class="-my-1 -ml-1 flex size-7 shrink-0 touch-none items-center justify-center text-muted-foreground"
          onpointerdown={(event) => startTargetPointerDrag(event, target, true)}>
          <GripVerticalIcon class="size-3.5" aria-hidden="true" />
        </span>
        {#if isWorker}
          <span
            data-slot="target-worker-badge"
            class="inline-flex shrink-0 items-center gap-1 rounded border border-border bg-muted/40 px-1.5 py-0.5 text-[11px] font-medium leading-tight text-foreground">
            <CpuIcon class="size-3" aria-hidden="true" />
            {m.model_editor_worker_badge()}
          </span>
        {/if}
        <span
          class={[
            'min-w-0 font-medium wrap-anywhere',
            modelIdentity.technical && 'font-technical text-sm',
            providerDisabled && 'text-muted-foreground',
          ]}>
          {modelIdentity.label}
        </span>
        <span class="text-muted-foreground" aria-hidden="true">·</span>
        <span class="min-w-0 truncate text-sm text-muted-foreground">
          {targetProviderLabel(target)}
        </span>
        {#if providerDisabled}
          <StatusIndicator compact tone="neutral" label={m.model_editor_target_status_provider_disabled()} />
        {/if}
        {#if disambiguatingTypeLabel}
          <span
            data-slot="target-provider-type"
            class="inline-flex max-w-[12rem] shrink-0 items-center truncate rounded border border-border/75 bg-muted/40 px-1.5 py-0.5 text-[11px] leading-tight text-muted-foreground">
            {disambiguatingTypeLabel}
          </span>
        {/if}
        {#if isCustom}
          <span
            class="inline-flex shrink-0 items-center rounded border border-warning/40 bg-warning/10 px-1.5 py-0.5 text-[11px] font-medium leading-none text-warning">
            {m.model_editor_custom_badge()}
          </span>
        {/if}
        {#if mismatch}
          <StatusIndicator compact label={m.route_purpose_mismatch()} tone="error" />
        {/if}
      </div>
      {#if issueLabels.length > 0}
        <div class="mt-1.5 flex w-full min-w-0 flex-wrap gap-1.5 pl-6">
          {#each issueLabels as label (label)}
            <Badge variant="destructive">{label}</Badge>
          {/each}
        </div>
      {/if}
    </div>
    <Button
      type="button"
      variant="ghost"
      size="icon"
      class="absolute right-1 top-1/2 size-8 -translate-y-1/2"
      aria-label={m.model_editor_remove_destination_value({ index: targetIndex(target) + 1 })}
      onclick={() => removeDisabledTarget(target)}>
      <Trash2Icon />
    </Button>
  </div>
{/snippet}

<RoutePage variant="settings" class="@min-[64rem]/shell-content:[--route-column-width:76rem]">
  <PageHeader title={initialModel ? initialModel.display_name?.trim() || initialModel.model_id : m.common_add_model()}>
    {#snippet meta()}
      {#if initialModel}
        <StatusIndicator
          compact
          label={initialModel.is_enabled ? m.common_enabled_status() : m.common_disabled_status()}
          tone={initialModel.is_enabled ? 'healthy' : 'neutral'} />
        <span class="text-xs text-muted-foreground tabular-nums">
          {m.providers_cost_column()}: {routeCosts.isError
            ? m.providers_cost_not_loaded()
            : usage && hasMoneyRecords(usage.cost)
              ? formatMoney(usage.cost, usage.currency)
              : '—'}
        </span>
      {/if}
    {/snippet}
    {#snippet actions()}
      {#if initialModel}
        <Button
          type="button"
          variant="outline"
          class="text-destructive hover:text-destructive"
          disabled={deleting || saving}
          onclick={() => (deleteConfirmOpen = true)}>
          <Trash2Icon data-icon="inline-start" />{m.models_delete_model()}
        </Button>
      {/if}
    {/snippet}
  </PageHeader>

  <form
    class="flex min-w-0 flex-1 flex-col gap-5 @2xl/route-page:gap-7"
    onsubmit={(event) => {
      event.preventDefault()
      void saveModel()
    }}>
    <div
      class="grid min-w-0 grid-cols-1 items-start gap-5 @min-[64rem]/route-page:grid-cols-[minmax(0,5fr)_minmax(0,3fr)] @min-[64rem]/route-page:gap-8">
      <section class="route-section @container/model-contract" aria-labelledby="route-contract-title">
        <div class="route-section-header">
          <div class="flex min-w-0 items-center gap-2">
            <h2 id="route-contract-title" class="route-section-title">{m.model_editor_client_model()}</h2>
            <Field.Help hint={m.model_editor_set_model_name_request_type_client_apps_use()} />
          </div>
        </div>
        <!-- 设置列够宽（≥42rem）时两两并排：Model ID｜显示名称、用途｜请求发送方式；开关行独占一行。 -->
        <Field.Group
          class="gap-3 @2xl/model-contract:grid @2xl/model-contract:grid-cols-2 @2xl/model-contract:gap-y-4 @2xl/model-contract:gap-x-6">
          <SettingRow
            title={m.common_enable_action()}
            layout="inline"
            class="min-h-9 py-0 @2xl/model-contract:col-span-2">
            {#snippet children({ titleId })}
              <div data-slot="model-enabled-control" class="flex shrink-0 items-center">
                <Switch
                  id="route-enabled"
                  aria-labelledby={titleId}
                  aria-label={m.common_enable_action()}
                  bind:checked={() => form.enabled, (checked: boolean) => (form.enabled = checked)} />
              </div>
            {/snippet}
          </SettingRow>
          <Field.Field>
            <Field.Label for="route-model-id">{m.model_editor_model_id()}</Field.Label>
            <SearchCombobox
              id="route-model-id"
              value={form.modelId}
              options={canonicalModels.map(idNameOption)}
              freeText
              placeholder={m.model_editor_model_id_placeholder()}
              emptyText={m.common_no_matching_models()}
              ariaLabel={m.model_editor_model_id()}
              clearLabel={m.model_editor_clear_selected_model()}
              onValueChange={(value: string, option?: SearchComboboxOption) => {
                form.modelId = option ? modelIdFromCatalogId(option.value) : value
                if (option) form.displayName = option.label
              }}
              onClear={() => (form.displayName = '')} />
          </Field.Field>
          <Field.Field>
            <Field.Label for="route-display-name">{m.model_editor_model_name()}</Field.Label>
            <Input
              id="route-display-name"
              bind:value={form.displayName}
              placeholder={m.model_editor_model_name_placeholder()} />
          </Field.Field>
          <Field.Field size="setting">
            <Field.Label for="route-purpose">{m.route_purpose_label()}</Field.Label>
            <Select.Root
              type="single"
              bind:value={
                () => form.purpose ?? undefined, (value: RoutePurpose | undefined) => (form.purpose = value ?? null)
              }>
              <Select.Trigger id="route-purpose" class="w-full" aria-label={m.route_purpose_label()}>
                {#if form.purpose}
                  {@const Icon = purposeIcons[form.purpose]}
                  <span class="flex min-w-0 items-center gap-2">
                    <Icon class="text-muted-foreground" aria-hidden="true" />
                    {routePurposeLabels[form.purpose]()}
                  </span>
                {:else}
                  {m.route_purpose_placeholder()}
                {/if}
              </Select.Trigger>
              <Select.Content>
                <Select.Group>
                  {#each routePurposes as value (value)}
                    {@const Icon = purposeIcons[value]}
                    {@const label = routePurposeLabels[value]()}
                    <Select.Item {value} {label} class="pr-1.5 [&_.cn-select-item-indicator-icon]:hidden">
                      <Icon class="text-muted-foreground" aria-hidden="true" />{label}
                    </Select.Item>
                  {/each}
                </Select.Group>
              </Select.Content>
            </Select.Root>
          </Field.Field>
          <Field.Field>
            <Field.Label id="route-balance-label" hint={strategyHelp(form.balance)}>
              {m.model_editor_how_requests_sent()}
            </Field.Label>
            <SegmentedControl
              id="route-balance"
              options={balanceOptions}
              value={form.balance}
              onValueChange={(value: RouteSelectionStrategy) => {
                form.balance = value
              }}
              ariaLabelledby="route-balance-label"
              disabled={saving} />
          </Field.Field>
        </Field.Group>
        {#if initialModel && !initialModel.purpose}
          <p class="mt-3 text-sm text-warning" role="status">{m.route_purpose_reconfigure()}</p>
        {/if}
        {#if bindingBlocker}
          <p class="mt-3 text-sm text-warning" role="status">
            {m.backend_error_route_web_search_bound()}
            <a class="underline underline-offset-2" href={resolve('admin/web-search')}>
              {m.route_purpose_open_search()}
            </a>
          </p>
        {/if}
        {#if saveError}<p class="mt-3 text-sm text-destructive" role="alert">{saveError}</p>{/if}
      </section>

      <section
        class="route-section @container/billing @min-[64rem]/route-page:border-s @min-[64rem]/route-page:ps-6"
        aria-labelledby="route-billing-title">
        <div class="route-section-header">
          <div class="flex min-w-0 items-center gap-2">
            <h2 id="route-billing-title" class="route-section-title">{m.billing_section()}</h2>
            <Field.Help hint={m.billing_help()} />
          </div>
        </div>
        <Field.Group>
          <Field.Field size="setting">
            <Field.FieldLabel for="route-billing-mode">{m.billing_mode()}</Field.FieldLabel>
            <Select.Root
              type="single"
              value={billing.mode}
              disabled={saving}
              onValueChange={(value: string) => {
                if (!value) return
                const nextMode = value as RouteBillingMode
                billing.mode = nextMode
                if (!supportsUnitPeakPricing(nextMode)) {
                  billing.peak = null
                }
                billingErrors = []
              }}>
              <Select.Trigger id="route-billing-mode" class="w-full" aria-label={m.billing_mode()}>
                {billingModeLabel(billing.mode)}
              </Select.Trigger>
              <Select.Content>
                <Select.Group>
                  {#each billingModes as mode (mode)}
                    <Select.Item value={mode}>{billingModeLabel(mode)}</Select.Item>
                  {/each}
                </Select.Group>
              </Select.Content>
            </Select.Root>
          </Field.Field>
        </Field.Group>
        <p id="route-billing-mode-help" class="mt-3 text-sm text-muted-foreground">{m.billing_charged_to_key_help()}</p>
        {#if isUnitBillingMode(billing.mode)}
          {@const unitSuffix = billingUnitSuffix(billing.mode)}
          {@const unitHelp = billingUnitHelp(billing.mode)}
          <div class="mt-4 grid gap-4 @min-[24rem]/billing:grid-cols-2">
            <Field.Field
              size="setting"
              data-invalid={billingAmountIssue && (billingTouched || billing.amount.length > 0) ? true : undefined}>
              <Field.FieldLabel for="route-billing-amount">{m.billing_amount()}</Field.FieldLabel>
              <InputGroup.Root>
                <InputGroup.Addon align="inline-start">
                  <InputGroup.Text class="font-technical">
                    {currencyForKind(billing.currency, customCurrency).symbol}
                  </InputGroup.Text>
                </InputGroup.Addon>
                <InputGroup.Input
                  id="route-billing-amount"
                  bind:value={billing.amount}
                  oninput={() => (billingTouched = true)}
                  inputmode="decimal"
                  class="font-technical tabular-nums"
                  placeholder="0.00"
                  autocomplete="off"
                  disabled={saving} />
                <InputGroup.Addon align="inline-end">
                  <InputGroup.Text class="font-technical text-xs">{unitSuffix}</InputGroup.Text>
                </InputGroup.Addon>
              </InputGroup.Root>
              <Field.FieldDescription>{unitHelp}</Field.FieldDescription>
              {#if billingAmountIssue && (billingTouched || billing.amount.length > 0)}
                <Field.FieldError>{billingAmountIssue}</Field.FieldError>
              {/if}
            </Field.Field>
            {#if customCurrency}
              <Field.Field size="setting">
                <Field.FieldLabel for="route-billing-currency">{m.billing_currency()}</Field.FieldLabel>
                <Select.Root
                  type="single"
                  value={billing.currency}
                  disabled={saving}
                  onValueChange={(value: string) => value && (billing.currency = value as CurrencyKind)}>
                  <Select.Trigger id="route-billing-currency" class="w-full" aria-label={m.billing_currency()}>
                    {billing.currency === 'custom' ? customCurrency.symbol : m.pricing_currency_usd()}
                  </Select.Trigger>
                  <Select.Content>
                    <Select.Group>
                      <Select.Item value="usd">{m.pricing_currency_usd()}</Select.Item>
                      <Select.Item value="custom">{customCurrency.symbol}</Select.Item>
                    </Select.Group>
                  </Select.Content>
                </Select.Root>
              </Field.Field>
            {/if}
          </div>
          {#if supportsUnitPeakPricing(billing.mode)}
            <PeakPricingEditor
              bind:value={billing.peak}
              disabled={saving}
              idPrefix="route-billing-unit"
              onTouch={() => (billingTouched = true)}
              class="mt-4 border-t border-dashed pt-4" />
          {/if}
          {#if billingErrors.length > 0}
            <ul class="mt-3 list-disc pl-5 text-sm text-destructive" role="alert">
              {#each billingErrors as issue (issue)}<li>{issue}</li>{/each}
            </ul>
          {/if}
        {:else if billing.mode === 'per_token'}
          <div class="mt-4">
            <PriceEditor bind:value={billing.price} {customCurrency} idPrefix="route-billing-price" disabled={saving} />
            {#if billingErrors.length > 0}
              <ul class="mt-3 list-disc pl-5 text-sm text-destructive" role="alert">
                {#each billingErrors as issue (issue)}<li>{issue}</li>{/each}
              </ul>
            {/if}
          </div>
        {/if}
      </section>
    </div>

    <section class="route-section border-t pt-5" aria-labelledby="route-targets-title">
      <div class={['route-section-header items-center', targetLanes.length > 0 && 'mb-1']}>
        <div class="flex min-w-0 items-center gap-2">
          <h2 id="route-targets-title" class="route-section-title">{m.model_editor_request_destinations()}</h2>
          {#if savedRouteId}<Field.Help hint={m.model_editor_target_status_refresh_note()} />{/if}
        </div>
        <div class="flex flex-wrap items-center gap-2">
          {#if workersEnabled && workers.length > 0}
            <Button
              type="button"
              variant="outline"
              onclick={() =>
                openWorkerBatchAddForLane(
                  targetLanes[0]
                    ? { enabled: true, priority: targetLanes[0].priority }
                    : { enabled: true, priority: 0 },
                )}>
              <CpuIcon data-icon="inline-start" />{m.model_editor_batch_add_lane_action()}
            </Button>
          {/if}
          <Button type="button" variant="outline" onclick={() => addTarget()}>
            <CirclePlusIcon data-icon="inline-start" />{m.model_editor_add_destination()}
          </Button>
        </div>
      </div>

      {#if savedRouteId && targetStatusesFailed}
        <div class="mb-3 flex items-center gap-3">
          <StatusIndicator
            class="min-w-0 flex-1"
            tone="error"
            label={m.model_editor_target_status_unavailable({
              error: localizeBackendErrorMessage(targetStatusesQuery.error),
            })} />
          <Button
            type="button"
            variant="outline"
            size="sm"
            disabled={targetStatusesQuery.isFetching}
            onclick={() => void targetStatusesQuery.refetch()}>
            {#if targetStatusesQuery.isFetching}<Spinner data-icon="inline-start" />{/if}
            {m.common_retry()}
          </Button>
        </div>
      {/if}

      {#if targets.length > 0}
        <div class="flex flex-col gap-4">
          <div
            data-slot="target-lane-stack"
            class="relative min-w-0"
            role="group"
            aria-label={m.model_editor_enabled_targets()}>
            {#if targetLanes.length === 0}
              <div
                data-slot="target-priority-connector"
                data-position="empty"
                class={[
                  'relative mx-auto flex min-h-16 w-full items-center justify-center rounded-lg border border-dashed transition-[border-color,background-color,color] duration-150 motion-reduce:transition-none',
                  isDragging
                    ? 'border-primary/60 bg-primary/5 text-primary data-[drag-over=true]:border-primary data-[drag-over=true]:bg-primary/20'
                    : 'border-border/80 bg-muted/20 text-muted-foreground',
                ]}
                role="group"
                aria-label={m.model_editor_insert_higher_priority()}>
                <span class="inline-flex items-center gap-2 text-sm">
                  <PlusIcon class="size-4" aria-hidden="true" />
                  {m.model_editor_insert_higher_priority()}
                </span>
              </div>
            {:else}
              {@render priorityConnector({ position: 'top' }, 'top', null, null)}
              <div class="flex flex-col">
                {#each targetLanes as lane, laneIndex (lane.priority)}
                  {@const laneScope = { enabled: true as const, priority: lane.priority }}
                  {@const groups = groupLaneTargetsByModel(lane.targets, laneScope, providers)}
                  {@const laneDuplicatedModels = duplicatedModelsInGroups(groups)}
                  <section
                    data-slot="target-lane"
                    data-priority={lane.priority}
                    class={[
                      'overflow-hidden rounded-lg border bg-card/40 transition-[border-color,background-color] duration-150 motion-reduce:transition-none',
                      isDragging
                        ? 'border-dashed border-primary/60 bg-primary/[0.025] data-[drag-over=true]:border-primary data-[drag-over=true]:bg-primary/10'
                        : 'border-border',
                    ]}
                    aria-label={m.model_editor_layer_value({ index: laneIndex + 1 })}>
                    <div
                      class="flex flex-wrap items-center justify-between gap-2 border-b border-border bg-muted/30 px-2.5 py-1">
                      <div class="flex min-w-0 items-center gap-2">
                        <span
                          class={[
                            'inline-flex items-center rounded-md px-2 py-0.5 font-technical text-xs font-medium tabular-nums',
                            laneIndex === 0
                              ? 'bg-primary text-primary-foreground'
                              : 'border border-border bg-background text-foreground',
                          ]}>
                          {m.model_editor_layer_value({ index: laneIndex + 1 })}
                        </span>
                        <span data-slot="target-lane-stats" class="text-xs text-muted-foreground tabular-nums">
                          {layerStatsLabel(groups.length, countDistinctTargetAccounts(lane.targets))}
                        </span>
                      </div>
                      <div class="flex shrink-0 items-center gap-1">
                        {#if workersEnabled && workers.length > 0}
                          <Button
                            type="button"
                            variant="ghost"
                            size="xs"
                            onclick={() => openWorkerBatchAddForLane(laneScope)}>
                            <CpuIcon data-icon="inline-start" />
                            {m.model_editor_batch_add_lane_action()}
                          </Button>
                        {/if}
                        {#if laneIndex > 0}
                          <Button
                            type="button"
                            variant="ghost"
                            size="xs"
                            onclick={() =>
                              handleMergeLaneIntoUpper(lane.priority, targetLanes[laneIndex - 1].priority)}>
                            <MergeIcon data-icon="inline-start" />
                            {m.model_editor_layer_merge_upper()}
                          </Button>
                        {/if}
                        <Button
                          type="button"
                          variant="ghost"
                          size="icon-xs"
                          disabled={laneIndex === 0}
                          aria-label={m.model_editor_layer_move_up()}
                          title={m.model_editor_layer_move_up()}
                          onclick={() => handleSwapLanes(targetLanes[laneIndex - 1].priority, lane.priority)}>
                          <ArrowUpIcon />
                        </Button>
                        <Button
                          type="button"
                          variant="ghost"
                          size="icon-xs"
                          disabled={laneIndex === targetLanes.length - 1}
                          aria-label={m.model_editor_layer_move_down()}
                          title={m.model_editor_layer_move_down()}
                          onclick={() => handleSwapLanes(lane.priority, targetLanes[laneIndex + 1].priority)}>
                          <ArrowDownIcon />
                        </Button>
                      </div>
                    </div>

                    <div class="divide-y divide-border">
                      {#each groups as group (group.key)}
                        {@const isWorkerGroup = group.targets[0]?.backendKind === 'worker'}
                        {@const groupSummary = groupModelSummary(group)}
                        {@const groupName = groupDisplayName(group, groupSummary)}
                        {@const showTechnicalId = Boolean(group.model.trim() && groupName !== group.model.trim())}
                        {@const groupTypeLabel = providerTypeLabel(group.providerType)}
                        {@const showDisambiguatingType = Boolean(
                          !isWorkerGroup && groupTypeLabel && laneDuplicatedModels.has(group.model.trim()),
                        )}
                        {@const canBatchAdd =
                          !isWorkerGroup &&
                          Boolean(group.model.trim()) &&
                          hasOtherSameTypeProvidersForModel(
                            availableProviders,
                            group.providerType,
                            routeProviderIdsForModel(group.model),
                          )}
                        {@const isPooled = !isWorkerGroup && group.targets.length >= 2}
                        {#if !isPooled}
                          {@const target = group.targets[0]}
                          {@const isWorker = target.backendKind === 'worker'}
                          {@const summary = isWorker ? undefined : selectedSummary(target)}
                          {@const status = targetRuntimeStatus(target)}
                          {@const mismatch = targetPurposeMismatch(target)}
                          {@const providerDisabled = isTargetProviderDisabled(target, status)}
                          {@const issueLabels = targetIssueLabels(target, summary)}
                          {@const modelIdentity = targetModelIdentity(target, summary)}
                          {@const isCustom = target.configMode === 'custom'}
                          {@const hasError =
                            mismatch || targetHasRuntimeError(status, providerDisabled) || issueLabels.length > 0}
                          {@const isSoloTopTarget = laneIndex === 0 && lane.targets.length === 1}
                          {@const isSoloBottomTarget =
                            laneIndex === targetLanes.length - 1 && lane.targets.length === 1}
                          {@const disableTargetBlocked = enabledTargetCount <= 1}
                          <div
                            data-slot="target-model-group"
                            data-model={group.model}
                            data-provider-type={group.providerType}
                            data-backend-kind={target.backendKind}
                            data-pooled="false"
                            class="flex min-w-0 flex-wrap items-start justify-between gap-x-2 gap-y-1 px-2 py-1.5">
                            <div
                              role="button"
                              tabindex="0"
                              aria-label={m.model_editor_edit_destination_value({ index: targetIndex(target) + 1 })}
                              data-slot="target-card"
                              data-enabled="true"
                              data-backend-kind={target.backendKind}
                              data-provider-disabled={providerDisabled ? 'true' : undefined}
                              data-key={target.key}
                              data-config-mode={target.configMode}
                              class={[
                                'group flex min-w-0 flex-1 basis-44 cursor-grab select-none items-start gap-1.5 rounded-md border px-1.5 py-1 text-left transition-[border-color,background-color,opacity] focus-visible:outline-none focus-visible:ring-[3px] focus-visible:ring-ring/50 active:cursor-grabbing data-[drag-over=true]:border-primary data-[drag-over=true]:bg-primary/10 motion-reduce:transition-none',
                                hasError
                                  ? 'border-destructive/45 bg-destructive/[0.04]'
                                  : providerDisabled
                                    ? isCustom
                                      ? 'border-dashed border-warning/45 bg-muted/25 hover:bg-muted/40'
                                      : 'border-dashed border-border bg-muted/25 hover:bg-muted/40'
                                    : isCustom
                                      ? 'border-warning/45 bg-warning/[0.04]'
                                      : 'border-transparent hover:bg-muted/50',
                                draggedKeys.has(target.key) && 'opacity-50',
                              ]}
                              onpointerdown={(event) => startTargetPointerDrag(event, target, false)}
                              onclick={() => editTarget(target)}
                              onkeydown={(event) => handleTargetCardKeydown(event, target)}>
                              <span
                                data-slot="target-drag-handle"
                                role="presentation"
                                class="-my-0.5 -ml-1 flex size-7 shrink-0 touch-none items-center justify-center rounded text-muted-foreground transition-colors group-hover:text-foreground"
                                onpointerdown={(event) => startTargetPointerDrag(event, target, true)}>
                                <GripVerticalIcon class="size-3.5" aria-hidden="true" />
                              </span>

                              <div class="flex min-w-0 flex-1 flex-col gap-0.5">
                                <div class="flex min-w-0 flex-wrap items-center gap-x-2 gap-y-0.5">
                                  {@render targetStatus(target)}
                                  {#if isWorker}
                                    <span
                                      data-slot="target-worker-badge"
                                      class="inline-flex shrink-0 items-center gap-1 rounded border border-border bg-muted/40 px-1.5 py-0.5 text-[11px] font-medium leading-tight text-foreground">
                                      <CpuIcon class="size-3" aria-hidden="true" />
                                      {m.model_editor_worker_badge()}
                                    </span>
                                  {/if}
                                  <span
                                    title={modelIdentity.label}
                                    class={[
                                      'max-w-full truncate text-sm font-medium',
                                      providerDisabled ? 'text-muted-foreground' : 'text-foreground',
                                      modelIdentity.technical && 'font-technical',
                                    ]}>
                                    {modelIdentity.label}
                                  </span>
                                  {#if showTechnicalId}
                                    <span class="max-w-full truncate font-technical text-xs text-muted-foreground">
                                      {group.model}
                                    </span>
                                  {/if}
                                  <span
                                    class={[
                                      'inline-flex max-w-[16rem] items-center truncate rounded border px-1.5 py-0.5 text-xs font-medium leading-tight',
                                      providerDisabled
                                        ? 'border-dashed border-border/75 bg-muted/20 text-muted-foreground'
                                        : 'border-border/75 bg-muted/35 text-foreground/90',
                                    ]}>
                                    {targetProviderLabel(target)}
                                  </span>
                                  {#if showDisambiguatingType && groupTypeLabel}
                                    <span
                                      data-slot="target-provider-type"
                                      class="inline-flex max-w-[12rem] items-center truncate rounded border border-border/75 bg-background px-1.5 py-0.5 text-[11px] leading-tight text-muted-foreground">
                                      {groupTypeLabel}
                                    </span>
                                  {/if}
                                  {#if isCustom}
                                    <span
                                      class="inline-flex shrink-0 items-center rounded border border-warning/40 bg-warning/10 px-1.5 py-0.5 text-[11px] font-medium leading-tight text-warning">
                                      {m.model_editor_custom_badge()}
                                    </span>
                                  {/if}
                                </div>

                                <div
                                  class="flex min-w-0 flex-wrap items-center gap-x-2.5 gap-y-1 text-xs text-muted-foreground">
                                  {#if summary}
                                    <ModelSpecification specification={summary.specification ?? {}} density="target" />
                                  {/if}
                                  <span class="font-technical text-xs text-muted-foreground tabular-nums">
                                    {formatGroupConfigSummary(group.sharedConfig, {
                                      isWorker,
                                      maxQueueWaitMs: target.maxQueueWaitMs,
                                    })}
                                  </span>
                                  {#each issueLabels as label (label)}
                                    <Badge variant="destructive">{label}</Badge>
                                  {/each}
                                </div>
                              </div>
                            </div>

                            <div class="ml-auto flex shrink-0 items-center gap-0.5 pt-0.5">
                              {#if canBatchAdd}
                                <Button
                                  type="button"
                                  variant="ghost"
                                  size="xs"
                                  class="h-6 gap-1 px-1.5 text-xs text-muted-foreground hover:text-foreground"
                                  onclick={() => openBatchAdd(laneScope, group.model, group.providerType)}>
                                  <PlusIcon data-icon="inline-start" />
                                  {m.model_editor_group_add_accounts()}
                                </Button>
                              {/if}
                              <Button
                                type="button"
                                variant="ghost"
                                size="icon-xs"
                                class="size-6"
                                disabled={isSoloTopTarget}
                                aria-label={m.model_editor_move_destination_value_up({
                                  index: targetIndex(target) + 1,
                                })}
                                title={m.model_editor_move_destination_value_up({ index: targetIndex(target) + 1 })}
                                onclick={() => handleStepSingleTarget(target, 'up')}>
                                <ArrowUpIcon />
                              </Button>
                              <Button
                                type="button"
                                variant="ghost"
                                size="icon-xs"
                                class="size-6"
                                disabled={isSoloBottomTarget}
                                aria-label={m.model_editor_move_destination_value_down({
                                  index: targetIndex(target) + 1,
                                })}
                                title={m.model_editor_move_destination_value_down({ index: targetIndex(target) + 1 })}
                                onclick={() => handleStepSingleTarget(target, 'down')}>
                                <ArrowDownIcon />
                              </Button>
                              <DropdownMenu.Root>
                                <DropdownMenu.Trigger>
                                  {#snippet child({ props })}
                                    <Button
                                      type="button"
                                      variant="ghost"
                                      size="icon-xs"
                                      class="size-6"
                                      aria-label={m.model_editor_target_more_actions({
                                        index: targetIndex(target) + 1,
                                      })}
                                      {...props}>
                                      <EllipsisIcon />
                                    </Button>
                                  {/snippet}
                                </DropdownMenu.Trigger>
                                <DropdownMenu.Content align="end">
                                  {#if targetLanes.length > 1 || lane.targets.length > 1}
                                    <DropdownMenu.Group>
                                      {#each targetLanes as destLane, destIdx (destLane.priority)}
                                        {#if destLane.priority !== lane.priority}
                                          <DropdownMenu.Item
                                            onclick={() => handleMoveGroupToExistingLayer(group, destLane.priority)}>
                                            {m.model_editor_group_move_to_layer({ index: destIdx + 1 })}
                                          </DropdownMenu.Item>
                                        {/if}
                                      {/each}
                                      {#if lane.targets.length > 1}
                                        <DropdownMenu.Item onclick={() => handleSplitGroupToNewLayer(group, laneIndex)}>
                                          {m.model_editor_group_split_layer()}
                                        </DropdownMenu.Item>
                                      {/if}
                                    </DropdownMenu.Group>
                                    <DropdownMenu.Separator />
                                  {/if}
                                  <DropdownMenu.Group>
                                    <DropdownMenu.Item
                                      disabled={disableTargetBlocked}
                                      onclick={() => handleDisableGroup(group)}>
                                      {m.model_editor_target_disable()}
                                    </DropdownMenu.Item>
                                    <DropdownMenu.Item
                                      variant="destructive"
                                      disabled={disableTargetBlocked}
                                      onclick={() => handleRemoveTarget(target)}>
                                      {m.model_editor_target_remove()}
                                    </DropdownMenu.Item>
                                  </DropdownMenu.Group>
                                </DropdownMenu.Content>
                              </DropdownMenu.Root>
                            </div>
                          </div>
                        {:else}
                          {@const isSoloTopGroup = laneIndex === 0 && groups.length === 1}
                          {@const isSoloBottomGroup = laneIndex === targetLanes.length - 1 && groups.length === 1}
                          {@const disableGroupBlocked = enabledTargetCount <= group.targets.length}
                          {@const groupBeingDragged = activeDrag?.kind === 'group' && activeDrag.key === group.key}
                          <div
                            data-slot="target-model-group"
                            data-model={group.model}
                            data-provider-type={group.providerType}
                            data-pooled="true"
                            class={['min-w-0 transition-opacity', groupBeingDragged && 'opacity-50']}>
                            <div class="flex flex-col gap-1 border-b border-border/60 bg-muted/15 px-2.5 py-1.5">
                              <div class="flex flex-wrap items-center justify-between gap-x-2 gap-y-1">
                                <div class="flex min-w-40 flex-1 flex-wrap items-center gap-x-1.5 gap-y-0.5">
                                  <span
                                    data-slot="target-group-drag-handle"
                                    role="presentation"
                                    title={m.model_editor_group_drag_hint()}
                                    class="-ml-1 flex size-6 shrink-0 cursor-grab touch-none items-center justify-center rounded text-muted-foreground transition-colors hover:bg-muted hover:text-foreground active:cursor-grabbing"
                                    onpointerdown={(event) => startGroupPointerDrag(event, group)}>
                                    <GripVerticalIcon class="size-3.5" aria-hidden="true" />
                                  </span>
                                  <span
                                    title={groupName}
                                    class={[
                                      'max-w-full truncate font-medium text-foreground',
                                      !showTechnicalId && 'font-technical text-sm',
                                    ]}>
                                    {groupName}
                                  </span>
                                  {#if showTechnicalId}
                                    <span class="max-w-full truncate font-technical text-xs text-muted-foreground">
                                      {group.model}
                                    </span>
                                  {/if}
                                  {#if groupTypeLabel}
                                    <span
                                      data-slot="target-provider-type"
                                      class="inline-flex max-w-[12rem] shrink-0 items-center truncate rounded border border-border/75 bg-background px-1.5 py-0.5 text-[11px] leading-tight text-muted-foreground">
                                      {groupTypeLabel}
                                    </span>
                                  {/if}
                                  {#if groupSummary}
                                    <ModelSpecification
                                      specification={groupSummary.specification ?? {}}
                                      density="target" />
                                  {/if}
                                </div>

                                <div class="flex shrink-0 flex-wrap items-center gap-1">
                                  <Button
                                    type="button"
                                    variant="outline"
                                    size="xs"
                                    class="h-6 gap-1 px-1.5 text-xs"
                                    onclick={() => openGroupConfig(laneScope, group.model, group.providerType)}>
                                    <SlidersHorizontalIcon data-icon="inline-start" />
                                    {m.model_editor_group_config()}
                                  </Button>
                                  {#if canBatchAdd}
                                    <Button
                                      type="button"
                                      variant="ghost"
                                      size="xs"
                                      class="h-6 gap-1 px-1.5 text-xs"
                                      onclick={() => openBatchAdd(laneScope, group.model, group.providerType)}>
                                      <PlusIcon data-icon="inline-start" />
                                      {m.model_editor_group_add_accounts()}
                                    </Button>
                                  {/if}
                                  <Button
                                    type="button"
                                    variant="ghost"
                                    size="icon-xs"
                                    class="size-6"
                                    disabled={isSoloTopGroup}
                                    aria-label={m.model_editor_group_move_up({ model: groupName })}
                                    title={m.model_editor_group_move_up({ model: groupName })}
                                    onclick={() => handleStepGroup(group, 'up')}>
                                    <ArrowUpIcon />
                                  </Button>
                                  <Button
                                    type="button"
                                    variant="ghost"
                                    size="icon-xs"
                                    class="size-6"
                                    disabled={isSoloBottomGroup}
                                    aria-label={m.model_editor_group_move_down({ model: groupName })}
                                    title={m.model_editor_group_move_down({ model: groupName })}
                                    onclick={() => handleStepGroup(group, 'down')}>
                                    <ArrowDownIcon />
                                  </Button>
                                  <DropdownMenu.Root>
                                    <DropdownMenu.Trigger>
                                      {#snippet child({ props })}
                                        <Button
                                          type="button"
                                          variant="ghost"
                                          size="icon-xs"
                                          class="size-6"
                                          aria-label={m.model_editor_group_more_actions({ model: groupName })}
                                          {...props}>
                                          <EllipsisIcon />
                                        </Button>
                                      {/snippet}
                                    </DropdownMenu.Trigger>
                                    <DropdownMenu.Content align="end">
                                      <DropdownMenu.Group>
                                        {#each targetLanes as destLane, destIdx (destLane.priority)}
                                          {#if destLane.priority !== lane.priority}
                                            <DropdownMenu.Item
                                              onclick={() => handleMoveGroupToExistingLayer(group, destLane.priority)}>
                                              {m.model_editor_group_move_to_layer({ index: destIdx + 1 })}
                                            </DropdownMenu.Item>
                                          {/if}
                                        {/each}
                                        {#if groups.length > 1}
                                          <DropdownMenu.Item
                                            onclick={() => handleSplitGroupToNewLayer(group, laneIndex)}>
                                            {m.model_editor_group_split_layer()}
                                          </DropdownMenu.Item>
                                        {/if}
                                      </DropdownMenu.Group>
                                      {#if targetLanes.length > 1 || groups.length > 1}
                                        <DropdownMenu.Separator />
                                      {/if}
                                      <DropdownMenu.Group>
                                        <DropdownMenu.Item
                                          variant="destructive"
                                          disabled={disableGroupBlocked}
                                          onclick={() => handleDisableGroup(group)}>
                                          {m.model_editor_group_disable()}
                                        </DropdownMenu.Item>
                                      </DropdownMenu.Group>
                                    </DropdownMenu.Content>
                                  </DropdownMenu.Root>
                                </div>
                              </div>

                              <div class="flex flex-wrap items-center gap-x-2 gap-y-1 pl-6 text-xs">
                                <Badge variant="secondary" class="tabular-nums">
                                  {m.model_editor_group_accounts_count({ count: group.targets.length })}
                                </Badge>
                                {#if group.customTargets.length > 0}
                                  <span
                                    class="inline-flex items-center rounded-full border border-warning/40 bg-warning/10 px-2 py-0.5 text-xs font-medium text-warning tabular-nums">
                                    {m.model_editor_group_custom_badge({ count: group.customTargets.length })}
                                  </span>
                                {/if}
                                <button
                                  type="button"
                                  class="inline-block max-w-full truncate whitespace-nowrap rounded px-1 py-0.5 text-left font-technical text-xs text-muted-foreground transition-colors hover:bg-muted hover:text-foreground focus-visible:outline-none focus-visible:ring-[3px] focus-visible:ring-ring/50"
                                  onclick={() => openGroupConfig(laneScope, group.model, group.providerType)}>
                                  {formatGroupConfigSummary(group.sharedConfig)}
                                </button>
                              </div>
                            </div>

                            <div class="flex flex-wrap gap-1.5 px-2.5 py-2">
                              {#each group.targets as target (target.key)}
                                {@const summary = selectedSummary(target)}
                                {@const status = targetRuntimeStatus(target)}
                                {@const mismatch = targetPurposeMismatch(target)}
                                {@const providerDisabled = isTargetProviderDisabled(target, status)}
                                {@const issueLabels = targetIssueLabels(target, summary)}
                                {@const modelIdentity = targetModelIdentity(target, summary)}
                                {@const isCustom = target.configMode === 'custom'}
                                {@const hasError =
                                  mismatch || targetHasRuntimeError(status, providerDisabled) || issueLabels.length > 0}
                                {@const timeoutDiffHint =
                                  isCustom &&
                                  target.firstTokenTimeoutSeconds !== group.sharedConfig.firstTokenTimeoutSeconds
                                    ? `${target.firstTokenTimeoutSeconds}${m.model_editor_unit_seconds()}`
                                    : ''}
                                <div
                                  role="button"
                                  tabindex="0"
                                  aria-label={m.model_editor_edit_destination_value({ index: targetIndex(target) + 1 })}
                                  data-slot="target-card"
                                  data-enabled="true"
                                  data-provider-disabled={providerDisabled ? 'true' : undefined}
                                  data-key={target.key}
                                  data-config-mode={target.configMode}
                                  class={[
                                    'group relative inline-flex max-w-full min-w-0 cursor-grab select-none flex-wrap items-center gap-1.5 rounded-md border px-2 py-1 text-sm transition-[border-color,background-color,opacity] hover:border-primary/50 focus-visible:outline-none focus-visible:ring-[3px] focus-visible:ring-ring/50 active:cursor-grabbing data-[drag-over=true]:border-primary data-[drag-over=true]:bg-primary/10 motion-reduce:transition-none',
                                    hasError
                                      ? 'border-destructive/50 bg-destructive/[0.04]'
                                      : providerDisabled
                                        ? isCustom
                                          ? 'border-dashed border-warning/50 bg-muted/25'
                                          : 'border-dashed border-border bg-muted/25'
                                        : isCustom
                                          ? 'border-warning/50 bg-warning/[0.04]'
                                          : 'border-border bg-card',
                                    activeDrag?.kind === 'target' && activeDrag.key === target.key && 'opacity-50',
                                  ]}
                                  onpointerdown={(event) => startTargetPointerDrag(event, target, false)}
                                  onclick={() => editTarget(target)}
                                  onkeydown={(event) => handleTargetCardKeydown(event, target)}>
                                  <span
                                    data-slot="target-drag-handle"
                                    role="presentation"
                                    class="-my-1 -ml-1 flex size-7 shrink-0 touch-none items-center justify-center text-muted-foreground"
                                    onpointerdown={(event) => startTargetPointerDrag(event, target, true)}>
                                    <GripVerticalIcon class="size-3.5" aria-hidden="true" />
                                  </span>

                                  {@render targetStatus(target)}

                                  <span
                                    class={[
                                      'min-w-0 max-w-[14rem] truncate font-medium',
                                      providerDisabled ? 'text-muted-foreground' : 'text-foreground',
                                    ]}>
                                    {targetProviderLabel(target)}
                                  </span>

                                  <span class="sr-only">{modelIdentity.label}</span>

                                  {#if isCustom}
                                    <span
                                      class="inline-flex shrink-0 items-center gap-1 rounded border border-warning/40 bg-warning/10 px-1.5 py-0.5 text-[11px] font-medium leading-none text-warning">
                                      {m.model_editor_custom_badge()}
                                      {#if timeoutDiffHint}
                                        <span class="font-technical tabular-nums">{timeoutDiffHint}</span>
                                      {/if}
                                    </span>
                                  {/if}

                                  {#each issueLabels as label (label)}
                                    <Badge variant="destructive">{label}</Badge>
                                  {/each}
                                </div>
                              {/each}
                            </div>
                          </div>
                        {/if}
                      {/each}
                    </div>
                  </section>

                  {#if laneIndex < targetLanes.length - 1}
                    {@const lowerLane = targetLanes[laneIndex + 1]}
                    {@render priorityConnector(
                      { position: 'between', upperPriority: lane.priority, lowerPriority: lowerLane.priority },
                      `between-${lane.priority}-${lowerLane.priority}`,
                      laneIndex + 1,
                      laneIndex + 2,
                    )}
                  {/if}
                {/each}
              </div>
              {@render priorityConnector({ position: 'bottom' }, 'bottom', null, null)}
            {/if}
          </div>

          <aside
            data-slot="target-dock"
            class={[
              'min-w-0 rounded-lg border border-dashed p-3 transition-[border-color,background-color] duration-150 motion-reduce:transition-none',
              isDragging
                ? 'border-primary/60 bg-primary/5 data-[drag-over=true]:border-primary data-[drag-over=true]:bg-primary/15'
                : 'border-border',
            ]}
            aria-label={m.model_editor_disabled_targets()}>
            <div class={['flex items-center justify-between gap-3 px-1', disabledTargets.length > 0 && 'mb-2.5']}>
              <div class="flex min-w-0 items-center gap-2">
                <h3 class="font-medium">{m.model_editor_disabled_targets()}</h3>
                <Field.Help hint={m.model_editor_disabled_targets_help()} />
              </div>
              <Badge variant="secondary" class="tabular-nums">{disabledTargets.length}</Badge>
            </div>
            {#if disabledTargets.length > 0}
              <div class="flex flex-col gap-2">
                {#each disabledGroups as group (group.key)}
                  {@const isWorkerGroup = group.targets[0]?.backendKind === 'worker'}
                  {@const groupTypeLabel = providerTypeLabel(group.providerType)}
                  {@const showDisambiguatingType = Boolean(
                    !isWorkerGroup && groupTypeLabel && disabledDuplicatedModels.has(group.model.trim()),
                  )}
                  {#if !isWorkerGroup && group.targets.length >= 2}
                    {@const groupSummary = groupModelSummary(group)}
                    {@const groupName = groupDisplayName(group, groupSummary)}
                    {@const groupBeingDragged = activeDrag?.kind === 'group' && activeDrag.key === group.key}
                    <div
                      data-slot="target-model-group"
                      data-model={group.model}
                      data-provider-type={group.providerType}
                      data-pooled="true"
                      class={[
                        'flex flex-col gap-1.5 rounded-md border border-border/70 bg-muted/20 p-2 transition-opacity',
                        groupBeingDragged && 'opacity-50',
                      ]}>
                      <div class="flex flex-wrap items-center justify-between gap-x-2 gap-y-1 px-0.5">
                        <div class="flex min-w-40 flex-1 flex-wrap items-center gap-1.5 text-xs">
                          <span
                            data-slot="target-group-drag-handle"
                            role="presentation"
                            title={m.model_editor_group_drag_hint()}
                            class="flex size-5 shrink-0 cursor-grab touch-none items-center justify-center rounded text-muted-foreground hover:bg-muted hover:text-foreground active:cursor-grabbing"
                            onpointerdown={(event) => startGroupPointerDrag(event, group)}>
                            <GripVerticalIcon class="size-3.5" aria-hidden="true" />
                          </span>
                          <span title={groupName} class="truncate font-medium text-muted-foreground">{groupName}</span>
                          {#if groupTypeLabel}
                            <span
                              data-slot="target-provider-type"
                              class="inline-flex max-w-[12rem] shrink-0 items-center truncate rounded border border-border/75 bg-background px-1.5 py-0.5 text-[11px] leading-tight text-muted-foreground">
                              {groupTypeLabel}
                            </span>
                          {/if}
                          <Badge variant="secondary" class="shrink-0 tabular-nums">
                            {m.model_editor_group_accounts_count({ count: group.targets.length })}
                          </Badge>
                        </div>
                        <Button
                          type="button"
                          variant="outline"
                          size="xs"
                          class="h-6 gap-1 px-1.5 text-xs"
                          onclick={() => openGroupConfig({ enabled: false }, group.model, group.providerType)}>
                          <SlidersHorizontalIcon data-icon="inline-start" />
                          {m.model_editor_group_config()}
                        </Button>
                      </div>
                      <div class="flex flex-col gap-1.5">
                        {#each group.targets as target (target.key)}
                          {@render disabledTargetCard(target)}
                        {/each}
                      </div>
                    </div>
                  {:else}
                    <div
                      data-slot="target-model-group"
                      data-model={group.model}
                      data-provider-type={group.providerType}
                      data-pooled="false"
                      class="min-w-0">
                      {#each group.targets as target (target.key)}
                        {@render disabledTargetCard(target, showDisambiguatingType ? groupTypeLabel : '')}
                      {/each}
                    </div>
                  {/if}
                {/each}
              </div>
            {/if}
          </aside>
        </div>
      {/if}

      <TargetDetailSheet
        open={targetEditorOpen}
        target={targetEditorTarget}
        index={targetEditorTarget ? targetIndex(targetEditorTarget) : 0}
        isNew={targetEditorIsNew}
        wasInitiallyEnabled={targetEditorInitiallyEnabled}
        purpose={form.purpose}
        providers={availableProviders}
        allProviders={providers}
        {workers}
        allowWorkers={workersEnabled}
        workersLoading={workersQueryEnabled && workersQuery.isPending}
        workersError={workersQueryEnabled && workersQuery.isError
          ? localizeBackendErrorMessage(workersQuery.error)
          : ''}
        otherEnabledTargetCount={targets.filter(
          (candidate) => candidate.enabled && candidate.key !== targetEditorTarget?.key,
        ).length}
        groupMemberCount={targetEditorGroupPeers.count}
        sharedPeerConfig={targetEditorGroupPeers.sharedPeerConfig}
        providerTypeLabel={targetEditorProviderTypeLabel}
        providerLabel={targetProviderLabel}
        modelDisplayName={(candidate: RouteTargetForm) =>
          targetModelIdentity(candidate, candidate.backendKind === 'provider' ? selectedSummary(candidate) : undefined)
            .label}
        {selectedSummary}
        {modelCandidates}
        {selectedWorkerModel}
        {workerModelCandidates}
        thinkingContextFor={targetThinkingContext}
        onOpenChange={(open: boolean) => {
          if (open) {
            targetEditorClosing = false
          } else if (!targetEditorClosing && targetEditorTarget) {
            closeTargetEditor(false)
          }
        }}
        onClose={closeTargetEditor}
        onDelete={deleteEditedTarget}
        onRetryWorkers={() => void workersQuery.refetch()}
        onChangeBackendKind={changeBackendKind}
        onChangeProvider={changeProvider}
        onSelectModel={selectModel}
        onChangeWorker={changeWorker}
        onSelectWorkerModel={selectWorkerModel}
        onUseInventory={useInventory}
        onResetThinkingRow={resetThinkingRow}
        onRegenerateThinkingMap={regenerateThinkingMap}
        onOpenGroupConfig={() => {
          const current = targetEditorTarget
          if (!current) return
          const scope: RouteTargetGroupScope = current.enabled
            ? { enabled: true, priority: current.priority }
            : { enabled: false }
          const modelId = current.model
          const providerType = targetProviderType(current, providers)
          closeTargetEditor(false)
          openGroupConfig(scope, modelId, providerType)
        }} />

      <GroupConfigSheet
        open={groupSheet.open && Boolean(activeGroupData)}
        sessionId={groupSheet.sessionId}
        model={groupSheet.model}
        modelDisplayName={activeGroupModelName}
        providerTypeLabel={activeGroupProviderTypeLabel}
        scope={groupSheet.scope}
        layerNumber={activeGroupLayerNumber}
        purpose={form.purpose}
        members={activeGroupMembers}
        initialConfig={activeGroupData?.sharedConfig ?? {
          firstTokenTimeoutSeconds: 120,
          targetRetryBudget: 5,
          targetCooldownSeconds: 120,
          thinkingLevelMap: [],
        }}
        specification={activeGroupSummary?.specification}
        {savedRouteId}
        providerLabel={targetProviderLabel}
        isProviderDisabled={(member: RouteTargetForm) => isTargetProviderDisabled(member)}
        modelAlternatives={(members: RouteTargetForm[]) => groupModelAlternatives(targets, members, form.purpose)}
        onPrepareModel={prepareGroupModel}
        onRetryInventory={(member: RouteTargetForm) => void loadInventory(member, false, true)}
        thinkingContextFor={(candidate: RouteTargetForm, modelId: string) =>
          targetThinkingContext(candidate, selectedSummary(candidate, modelId))}
        onClose={() => (groupSheet.open = false)}
        onApply={handleApplyGroupConfig}
        onInspectMember={(member: RouteTargetForm) => editTarget(member)}
        onRegenerateGroup={handleRegenerateGroupThinking}
        onResetGroupRow={handleResetGroupThinkingRow} />

      <BatchAddSheet
        open={batchAddSheet.open}
        sessionId={batchAddSheet.sessionId}
        initialSource={batchAddSheet.initialSource}
        model={batchAddSheet.model}
        modelDisplayName={batchAddModelName}
        providerType={batchAddSheet.providerType}
        providerTypeLabel={batchAddProviderTypeLabel}
        scope={batchAddSheet.scope}
        layerNumber={batchAddLayerNumber}
        purpose={form.purpose}
        providers={batchAddProviders}
        {workers}
        allowWorkers={workersEnabled}
        existingProviderIds={batchAddExistingProviders}
        existingInRouteIds={batchAddRouteProviders}
        {existingWorkerDestinations}
        {knownInventories}
        {knownWorkerInventories}
        onClose={() => (batchAddSheet.open = false)}
        onSubmit={handleBatchAddSubmit}
        onSubmitWorkers={handleBatchAddWorkers} />
    </section>

    {#if form.purpose === 'inference'}
      <section class="route-section border-t pt-5" aria-labelledby="route-thinking-title">
        <div class="route-section-header">
          <h2 id="route-thinking-title" class="route-section-title">{m.model_editor_thinking_section()}</h2>
        </div>
        <Field.Group class="@2xl/route-page:grid @2xl/route-page:grid-cols-[minmax(0,1fr)_18rem]">
          <Field.Field>
            <div class="flex w-fit min-w-0 items-center gap-2">
              <Field.Title>{m.model_editor_thinking_levels()}</Field.Title>
              <Field.Help hint={m.model_editor_thinking_levels_help()} />
            </div>
            <div role="group" aria-label={m.model_editor_thinking_levels()} class="flex flex-wrap gap-1.5">
              {#each THINKING_LEVELS as level (level)}
                {@const blockers = thinkingLevelBlockers(level)}
                {#if !supportedThinkingLevels.includes(level)}
                  <Tooltip.Root>
                    <Tooltip.Trigger
                      type="button"
                      data-slot="route-thinking-level"
                      data-level={level}
                      data-supported="false"
                      class="inline-flex cursor-help items-center rounded-md border border-dashed px-2 py-0.5 font-technical text-xs text-muted-foreground outline-none transition-colors hover:text-foreground focus-visible:ring-[3px] focus-visible:ring-ring/50">
                      {level}
                    </Tooltip.Trigger>
                    <Tooltip.Content side="top" sideOffset={8} class="max-w-96 flex-col items-start gap-1.5">
                      <p class="font-medium">{m.model_editor_thinking_blocked_by()}</p>
                      <ul class="flex w-full list-disc flex-col gap-0.5 pl-4 text-left">
                        {#each blockers as blocker (blocker)}
                          <li>{blocker}</li>
                        {/each}
                      </ul>
                    </Tooltip.Content>
                  </Tooltip.Root>
                {:else}
                  <span
                    data-slot="route-thinking-level"
                    data-level={level}
                    data-supported="true"
                    class="inline-flex items-center gap-1 rounded-md border border-border bg-muted/50 px-2 py-0.5 font-technical text-xs text-foreground">
                    <CheckIcon class="size-3 text-success" aria-hidden="true" />{level}
                  </span>
                {/if}
              {/each}
            </div>
          </Field.Field>
          <Field.Field size="setting">
            <Field.Label for="route-default-thinking-level" hint={m.model_editor_default_thinking_level_help()}>
              {m.model_editor_default_thinking_level()}
            </Field.Label>
            <Select.Root type="single" bind:value={form.defaultThinkingLevel}>
              <Select.Trigger
                id="route-default-thinking-level"
                class="w-full"
                aria-label={m.model_editor_default_thinking_level()}>
                {defaultThinkingLevelLabel()}
              </Select.Trigger>
              <Select.Content>
                <Select.Group>
                  <Select.Item value={UNSPECIFIED_THINKING_LEVEL}>
                    {m.model_editor_thinking_level_provider_default()}
                  </Select.Item>
                  {#each supportedThinkingLevels as level (level)}
                    <Select.Item value={level}>{level}</Select.Item>
                  {/each}
                  {#if defaultThinkingLevelUnsupported}
                    <Select.Item value={form.defaultThinkingLevel}>{form.defaultThinkingLevel}</Select.Item>
                  {/if}
                </Select.Group>
              </Select.Content>
            </Select.Root>
          </Field.Field>
        </Field.Group>
        {#if defaultThinkingLevelUnsupported}
          <p data-slot="default-thinking-level-warning" class="mt-2 text-sm text-destructive">
            {m.model_editor_default_thinking_level_unavailable({ level: form.defaultThinkingLevel })}
          </p>
        {/if}
      </section>
    {/if}

    <EditorActions data-slot="model-editor-footer">
      <Button href="/admin/models" variant="outline">{m.common_cancel()}</Button>
      <Button type="submit" disabled={saving}>
        {#if saving}<Spinner data-icon="inline-start" />{/if}{m.common_save_model()}
      </Button>
    </EditorActions>
  </form>
</RoutePage>

{#if initialModel}
  <AlertDialog.Root bind:open={deleteConfirmOpen}>
    <AlertDialog.Content>
      <AlertDialog.Header>
        <AlertDialog.Title>
          {m.models_delete_named_model({ name: effectiveModelDisplayName(initialModel) })}
        </AlertDialog.Title>
        <AlertDialog.Description>
          {m.models_removed_service_destinations({ count: initialModel.targets.length })}
        </AlertDialog.Description>
      </AlertDialog.Header>
      <AlertDialog.Footer>
        <AlertDialog.Cancel disabled={deleting}>{m.common_cancel()}</AlertDialog.Cancel>
        <AlertDialog.Action variant="destructive" disabled={deleting} onclick={() => void deleteCurrentModel()}>
          {#if deleting}<Spinner data-icon="inline-start" />{/if}
          {m.models_delete_model_label()}
        </AlertDialog.Action>
      </AlertDialog.Footer>
    </AlertDialog.Content>
  </AlertDialog.Root>
{/if}

<ResourceConflictDialog
  bind:open={conflictOpen}
  title={conflictTitle}
  blockers={conflictBlockers}
  retrying={conflictRetrying}
  onRetry={retryConflictAction} />

<AlertDialog.Root bind:open={leaveConfirmOpen}>
  <AlertDialog.Content>
    <AlertDialog.Header>
      <AlertDialog.Title>{m.model_editor_discard_unsaved_changes()}</AlertDialog.Title>
      <AlertDialog.Description>{m.model_editor_unsaved_changes_warning()}</AlertDialog.Description>
    </AlertDialog.Header>
    <AlertDialog.Footer>
      <AlertDialog.Cancel onclick={keepEditing}>{m.model_editor_keep_editing()}</AlertDialog.Cancel>
      <AlertDialog.Action variant="destructive" onclick={() => void discardDraftAndLeave()}>
        {m.model_editor_discard_changes()}
      </AlertDialog.Action>
    </AlertDialog.Footer>
  </AlertDialog.Content>
</AlertDialog.Root>
