<script lang="ts">
import * as m from '#lib/paraglide/messages.js'
import { goto } from '$app/navigation'
import { resolve } from '$app/paths'
import { DraftGuard } from '#lib/draft-guard.svelte.js'
import DraftDiscardDialog from '#lib/components/draft-discard-dialog.svelte'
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
import ListOrderedIcon from '@lucide/svelte/icons/list-ordered'
import MergeIcon from '@lucide/svelte/icons/merge'
import MessageSquareIcon from '@lucide/svelte/icons/message-square'
import MicIcon from '@lucide/svelte/icons/mic'
import OrbitIcon from '@lucide/svelte/icons/orbit'
import PlusIcon from '@lucide/svelte/icons/plus'
import SearchIcon from '@lucide/svelte/icons/search'
import SlidersHorizontalIcon from '@lucide/svelte/icons/sliders-horizontal'
import Trash2Icon from '@lucide/svelte/icons/trash-2'
import UserRoundPlusIcon from '@lucide/svelte/icons/user-round-plus'
import { onMount, tick, untrack, type ComponentProps } from 'svelte'
import { toast } from 'svelte-sonner'
import { isCommitted } from '#lib/project-commit.js'
import { admin, currencyQueryOptions, commitRoute, rereadCommittedRoute } from '#lib/admin-client.js'
import { isResourceConflictError } from '#lib/auth.js'
import { modelIdFromCatalogId } from '#lib/catalog-model-id.js'
import { localizeBackendErrorMessage, unrepresentableThinkingTarget } from '#lib/backend-error.js'
import { experimentalFeatures } from '#lib/experimental-features.svelte.js'
import { createTargetRuntime } from './model-editor/target-runtime.svelte.js'
import { createTargetLanes } from './model-editor/target-lanes.svelte.js'
import { createTargetEditor } from './model-editor/target-editor.svelte.js'
import { createTargetLoader } from './model-editor/target-loader.js'
import { idNameOption, type SearchComboboxOption } from '#lib/search-combobox-option.js'
import { formatList } from '#lib/format.js'
import { currencyForKind, formatMoney, hasMoneyRecords } from '#lib/money.js'
import { liveStatsWindow } from '#lib/stats-window.js'
import { effectiveModelDisplayName, routePurposeLabels } from '#lib/logical-model.js'
import { isTextPurpose, textModelMetadata } from '#lib/worker-text.js'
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
  ThinkingLevel,
  ThinkingLevelMapping,
  WorkerModelInventoryItem,
} from '#lib/types.js'
import {
  buildRouteTargets,
  countDistinctTargetAccounts,
  createRouteTarget,
  createRouteTargetForms,
  extractTargetGroupConfig,
  groupLaneTargetsByModel,
  groupModelAlternatives,
  hasOtherSameTypeProvidersForModel,
  inheritGroupConfigForNewTarget,
  applyThinkingReset,
  mergeThinkingDefaults,
  isWorkerModelSelectable,
  providersForRoutePurpose,
  removeRouteTarget,
  routeSupportedThinkingLevels,
  summarizeTargetGroupConfig,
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
import TargetStatusMark from './model-editor/target-status-mark.svelte'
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
  embedding: OrbitIcon,
  rerank: ListOrderedIcon,
} satisfies Record<RoutePurpose, typeof MessageSquareIcon>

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

const targets = $state<RouteTargetForm[]>(
  untrack(() => createRouteTargetForms(initialModel, initialProviderId, initialModelId)),
)
let saving = $state(false)
let writeLocked = $state(false)
let saveError = $state('')

let deleteConfirmOpen = $state(false)
let deleting = $state(false)
let conflictOpen = $state(false)
let conflictAction = $state<'save' | 'delete'>('save')
let conflictTitle = $state('')
let conflictBlockers = $state<ResourceBlocker[]>([])
let conflictRetrying = $state(false)

const loader = createTargetLoader(() => form.purpose, acceptDefaults)
const targetEditor = createTargetEditor({
  targets,
  route: initialModel,
  loader,
  providers: () => providers,
  workers: () => workers,
  unwritableThinkingLevels,
  acceptImmediateThinkingMap,
  writeThinkingMap,
})
const targetEditorTarget = $derived(targetEditor.target)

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

function draftTarget(target: RouteTargetForm, overridesOnly = false) {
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
    thinkingLevelMap: (overridesOnly
      ? target.thinkingLevelMap.filter((row) => row.source === 'overridden')
      : target.thinkingLevelMap
    ).map((row) => ({ ...row, control: { ...row.control } })),
  }
}

function draftSnapshot() {
  return {
    form: { ...form },
    billing: {
      mode: billing.mode,
      amount: billing.amount,
      currency: billing.currency,
      peak: $state.snapshot(billing.peak),
      price: $state.snapshot(billing.price),
    },
    targets: targets.map((target) => draftTarget(target)).toSorted((left, right) => left.key.localeCompare(right.key)),
  }
}

let savedDraft = $state.raw(untrack(draftSnapshot))
const draftChanged = $derived(JSON.stringify(draftSnapshot()) !== JSON.stringify(savedDraft))

const guard = new DraftGuard({ dirty: () => draftChanged, busy: () => saving || deleting })
// Parent and child edits are independent. Only overrides (not asynchronous generated defaults) are edits.
let targetBaseline = $state.raw<RouteTargetForm>()
const targetGuard = new DraftGuard({
  dirty: () =>
    Boolean(
      targetEditorTarget &&
      targetBaseline &&
      JSON.stringify(draftTarget(targetEditorTarget, true)) !== JSON.stringify(draftTarget(targetBaseline, true)),
    ),
  busy: () => targetEditor.saving,
})

const workersEnabled = $derived(experimentalFeatures.isEnabled('workers'))
const hasExistingWorkerTargets = $derived(targets.some((target) => target.backendKind === 'worker'))
const workerOnly = $derived(isTextPurpose(form.purpose))
const workersQueryEnabled = $derived(workersEnabled || hasExistingWorkerTargets)
const selectablePurposes = $derived(
  workersQueryEnabled || isTextPurpose(initialModel?.purpose)
    ? routePurposes
    : routePurposes.filter((purpose) => !isTextPurpose(purpose)),
)
const workersQuery = createQuery(() => ({
  queryKey: ['workers'],
  queryFn: admin.workers.list,
  enabled: workersQueryEnabled,
}))
const workers = $derived(workersQueryEnabled ? (workersQuery.data ?? []) : [])

const availableProviders = $derived(providersForRoutePurpose(providers, form.purpose))
const providerById = $derived(new Map(providers.map((provider) => [provider.id, provider] as const)))
const lanes = createTargetLanes({
  targets,
  providers: () => providers,
  targetProviderLabel,
  editTarget,
  blockEnableForUnwritableThinking,
})
const {
  startTargetPointerDrag,
  startGroupPointerDrag,
  handleStepSingleTarget,
  handleTargetCardKeydown,
  handleSwapLanes,
  handleMergeLaneIntoUpper,
  handleStepGroup,
  handleMoveGroupToExistingLayer,
  handleSplitGroupToNewLayer,
  handleDisableGroup,
} = lanes
const activeDrag = $derived(lanes.activeDrag)
const isDragging = $derived(activeDrag !== null)
const draggedKeys = $derived(lanes.draggedKeys)
const targetLanes = $derived(lanes.targetLanes)
const disabledTargets = $derived(lanes.disabledTargets)
const enabledTargetCount = $derived(targets.length - disabledTargets.length)
const disabledGroups = $derived(lanes.dock.groups)
const disabledDuplicatedModels = $derived(lanes.dock.duplicatedModels)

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
  new Map(
    targets
      .filter(
        (target) =>
          target.backendKind === 'worker' && target.workerId && !target.loading && target.workerInventory.length > 0,
      )
      .map((target) => [target.workerId, target.workerInventory] as const),
  ),
)

const existingWorkerDestinations = $derived(
  new Set(
    targets
      .filter((target) => target.backendKind === 'worker' && target.workerId && target.engineId && target.model.trim())
      .map((target) => `${target.workerId}\u0000${workerModelCompositeKey(target.engineId, target.model.trim())}`),
  ),
)

const canonicalModelsQuery = createQuery(() => ({
  queryKey: ['catalog', 'canonical-models'],
  queryFn: ({ signal }) => admin.catalog.canonicalModels(signal),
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

const savedRouteId = $derived(model?.model_id ?? '')
type TargetMark = ComponentProps<typeof TargetStatusMark>
const runtime = createTargetRuntime(
  () => savedRouteId,
  () => providerById,
  targetPurposeMismatch,
)
const { targetStatusesQuery, targetPresentation, targetProviderReason } = runtime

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

onMount(() => {
  for (const target of targets) void loader.load(target)
  return () => {
    for (const target of targets) loader.cancel(target)
    if (targetEditorTarget) loader.cancel(targetEditorTarget)
  }
})

function modelCandidates(target: RouteTargetForm): ProviderModelSummary[] {
  const purpose = form.purpose
  return purpose ? target.inventory.filter((item) => item.route_purposes?.includes(purpose)) : []
}

function selectedWorkerModel(target: RouteTargetForm): WorkerModelInventoryItem | undefined {
  if (target.backendKind !== 'worker') return undefined
  return target.workerInventory.find((item) => item.engine_id === target.engineId && item.model_id === target.model)
}

function workerModelCandidates(target: RouteTargetForm): WorkerModelInventoryItem[] {
  const purpose = form.purpose
  if (!purpose) return []
  return target.workerInventory.filter((item) => isWorkerModelSelectable(item, purpose))
}

function targetPurposeMismatch(target: RouteTargetForm): boolean {
  if (!form.purpose || !target.model) return false
  if (workerOnly && target.backendKind !== 'worker') return true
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
      return (workerOnly && savedTarget.purpose_mismatch) || !savedTarget.route_purposes.includes(form.purpose)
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

function acceptDefaults(target: RouteTargetForm, defaults: ThinkingLevelMapping[]) {
  // Only a new, URL-prefilled target belongs to the clean draft. Never advance unrelated fields.
  const saved = savedDraft.targets.find((candidate) => candidate.key === target.key)
  if (!saved || saved.id || saved.providerId !== target.providerId || saved.model !== target.model) return
  const original = targets.find((candidate) => candidate.key === target.key)
  if (!original || original.model !== target.model || original.providerId !== target.providerId) return
  if (original !== target) {
    if (targetEditorTarget !== target) return
    loader.cancel(original)
    original.inventory = target.inventory
    original.modelName = target.modelName
    original.custom = target.custom
    original.thinkingLevelMap = mergeThinkingDefaults(original.thinkingLevelMap, defaults)
  }
  savedDraft = {
    ...savedDraft,
    targets: savedDraft.targets.map((item) =>
      item === saved ? { ...item, thinkingLevelMap: mergeThinkingDefaults(item.thinkingLevelMap, defaults) } : item,
    ),
  }
}

function addTarget(initialKind?: TargetBackendKind): void {
  const kind: TargetBackendKind = workerOnly
    ? 'worker'
    : (initialKind ?? (workersEnabled && providers.length === 0 && workers.length > 0 ? 'worker' : 'provider'))
  targetEditor.open(undefined, kind)
  targetBaseline = { ...targetEditorTarget!, thinkingLevelMap: [] }
}

function editTarget(target: RouteTargetForm) {
  groupSheet.open = false
  batchAddSheet.open = false
  targetBaseline = target
  targetEditor.open(target)
}
function handleRemoveTarget(target: RouteTargetForm): void {
  const index = targets.indexOf(target)
  if (removeRouteTarget(targets, index)) loader.cancel(target)
  else toast.error(m.model_editor_last_enabled_target_required())
}

function acceptImmediateThinkingMap(target: RouteTargetForm, map: ThinkingLevelMapping[], level?: ThinkingLevel): void {
  target.thinkingLevelMap = applyThinkingReset(target.thinkingLevelMap, map, level)
  const original = targets.find((candidate) => candidate.key === target.key)
  if (original) original.thinkingLevelMap = applyThinkingReset(original.thinkingLevelMap, map, level)
  savedDraft = {
    ...savedDraft,
    targets: savedDraft.targets.map((candidate) =>
      candidate.key === target.key
        ? { ...candidate, thinkingLevelMap: applyThinkingReset(candidate.thinkingLevelMap, map, level) }
        : candidate,
    ),
  }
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
  return providerById.get(target.providerId)?.name || target.providerId || m.model_editor_unconfigured_target()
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
    return providerById.get(id)?.name || id
  }
  if (resolveProtocol(normalized)) return shortProtocolLabel(normalized)
  return normalized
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
  const name = summary?.name?.trim() || target.modelName?.trim()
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
  const fromSummary = summary?.name?.trim()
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
  if (target.loadError) labels.push(target.loadError)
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
  return summary?.name?.trim() || sample.modelName?.trim() || normalized
})
const batchAddLayerNumber = $derived(layerNumberForScope(batchAddSheet.scope))
const batchAddProviderTypeLabel = $derived(providerTypeLabel(batchAddSheet.providerType))

function openGroupConfig(scope: RouteTargetGroupScope, modelId: string, providerType: string): void {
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
  if (!inherited) await loader.load(draft, 'details')
  if (draft.loadError) throw new Error(draft.loadError)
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
  level?: ThinkingLevel,
): ThinkingLevelMapping[] | null {
  let firstMap: ThinkingLevelMapping[] | null = null
  const updatedById = new Map(updated.targets.map((item) => [item.id, item]))
  const nextSavedTargets = savedDraft.targets.map((saved) => {
    if (!saved.id || !affectedIds.has(saved.id)) return saved
    const fresh = updatedById.get(saved.id)
    if (!fresh) return saved
    return { ...saved, thinkingLevelMap: applyThinkingReset(saved.thinkingLevelMap, fresh.thinking_level_map, level) }
  })
  for (const target of targets) {
    if (!target.id || !affectedIds.has(target.id)) continue
    const fresh = updatedById.get(target.id)
    if (!fresh) continue
    target.thinkingLevelMap = applyThinkingReset(target.thinkingLevelMap, fresh.thinking_level_map, level)
    firstMap ??= target.thinkingLevelMap
  }
  savedDraft = { ...savedDraft, targets: nextSavedTargets }
  return firstMap
}

// 即时写入只推进受影响的映射基线，不能吞掉其他未保存编辑。
async function writeThinkingMap(write: () => Promise<Route>): Promise<Route> {
  if (writeLocked || saving || deleting) throw new Error(m.operation_refresh_failed())
  const id = savedRouteId
  let updated: Route
  try {
    updated = await write()
    void queryClient.invalidateQueries({ queryKey: ['models'], exact: true })
  } catch (error) {
    if (!isCommitted(error)) throw error
    try {
      updated = await rereadCommittedRoute(queryClient, id)
    } catch {
      writeLocked = true
      saveError = m.operation_refresh_failed()
      throw new Error(saveError)
    }
    toast.warning(m.operation_committed())
  }
  queryClient.setQueryData(['models', id], updated)
  return updated
}

async function handleRegenerateGroupThinking(overwriteCustom: boolean): Promise<ThinkingLevelMapping[] | null> {
  if (!savedRouteId) return null
  const affected = overwriteCustom
    ? activeGroupMembers
    : activeGroupMembers.filter((member) => member.configMode === 'shared')
  const priority = resolveGroupServerPriority(groupSheet.scope, affected)
  if (priority === null) return null
  try {
    const updated = await writeThinkingMap(() =>
      admin.models.regenerateGroupThinkingMap(savedRouteId, {
        enabled: groupSheet.scope.enabled,
        priority,
        model: groupSheet.model,
        provider_type: groupSheet.providerType || undefined,
        include_custom: overwriteCustom,
      }),
    )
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
    const updated = await writeThinkingMap(() =>
      admin.models.resetGroupThinkingMapping(savedRouteId, {
        enabled: groupSheet.scope.enabled,
        priority,
        model: groupSheet.model,
        provider_type: groupSheet.providerType || undefined,
        level,
        include_custom: overwriteCustom,
      }),
    )
    const affectedIds = new Set(affected.map((member) => member.id).filter((id): id is string => Boolean(id)))
    return applyServerGroupThinkingResponse(updated, affectedIds, level)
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

  for (const providerId of providerIds) {
    const preloaded = loadedInventories.get(providerId)
    const draft = createRouteTarget(targets, {
      providerId,
      model: modelId,
      modelName,
      enabled: scope.enabled,
      priority: scope.enabled ? scope.priority : 0,
      configMode: 'shared',
      inventory: preloaded ?? [],
    })
    inheritGroupConfigForNewTarget(targets, draft, scope, providers)
    targets.push(draft)
    // Svelte tracks the inserted proxy, not the object passed to push.
    const target = targets[targets.length - 1]
    if (!target.inventory.length) void loader.load(target)
    else {
      const summary = selectedSummary(target)
      target.custom = !summary
      if (summary?.name?.trim()) target.modelName = summary.name.trim()
      if (summary && !target.thinkingLevelMap.length) void loader.load(target, 'details')
    }
  }
  toast.success(m.model_editor_batch_add_added_toast({ count: providerIds.length }))
}

function handleBatchAddWorkers(
  workerId: string,
  items: WorkerModelInventoryItem[],
  loadedInventory: WorkerModelInventoryItem[],
): void {
  const scope = batchAddSheet.scope
  batchAddSheet.open = false
  if (!workerId || items.length === 0) return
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
      workerInventory: loadedInventory,
    })
    targets.push(draft)
  }
  toast.success(m.model_editor_batch_add_added_toast({ count: items.length }))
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
    if (!(await loader.load(target, 'details'))) {
      if (target.loadError) toast.error(target.loadError)
      return true
    }
  }
  const levels = unwritableThinkingLevels(target)
  if (levels.length === 0) return false
  toast.error(m.model_editor_thinking_enable_blocked({ levels: formatList(levels) }))
  editTarget(target)
  return true
}

// ==================== Save & Delete Model ====================

async function saveModel(): Promise<void> {
  if (writeLocked || saving || deleting || targetEditorTarget) return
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
  if ((purposeChanged || workerOnly) && purposeBlockers.length > 0) {
    saveError = `${m.route_purpose_blockers()} ${formatList(
      purposeBlockers.map((target) => `${targetProviderLabel(target)} · ${target.model}`),
    )}`
    toast.error(saveError)
    return
  }
  if (workerOnly) {
    let space: string | undefined
    for (const target of targets) {
      const item = selectedWorkerModel(target)
      if (!item) continue
      const current = textModelMetadata(item.capabilities)?.space_id
      if (!current || (space && current !== space)) {
        saveError = m.route_purpose_text_worker_only()
        return
      }
      space = current
    }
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
    const snapshots = targetsChanged
      ? targets.flatMap((target) => {
          const model = target.model.trim()
          return target.backendKind === 'provider' &&
            target.custom &&
            !target.persisted &&
            !target.inventory.some((item) => item.id === model)
            ? [{ provider_id: target.providerId, model }]
            : []
        })
      : []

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
      is_enabled: form.enabled,
      ...(snapshots.length ? { snapshots } : {}),
    }
    const { warning } = await commitRoute(
      queryClient,
      () =>
        initialModel
          ? admin.models.update(initialModel.model_id, {
              ...input,
              ...(purposeChanged ? {} : { purpose: undefined }),
              ...(targetsChanged ? { targets: cleanTargets! } : {}),
            })
          : admin.models.create({ ...input, targets: cleanTargets! }),
      [['api-keys'], ['providers'], ...snapshots.map(({ provider_id }) => ['provider-models', provider_id])],
      () => {
        writeLocked = true
        savedDraft = draftSnapshot()
        conflictOpen = false
        conflictBlockers = []
        if (initialModel && initialModel.model_id !== input.model_id)
          queryClient.removeQueries({ queryKey: ['models', initialModel.model_id] })
      },
    )
    saving = false
    await tick()
    if (warning) toast.warning(warning === 'stale' ? m.operation_refresh_failed() : m.operation_committed())
    else toast.success(m.model_editor_model_saved())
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
  if (writeLocked || !initialModel || saving || deleting) return
  deleting = true
  try {
    const { warning } = await commitRoute(
      queryClient,
      () => admin.models.delete(initialModel.model_id),
      [['api-keys'], ['web-search-config'], ['media-understanding-config']],
      () => {
        writeLocked = true
        deleteConfirmOpen = false
        conflictOpen = false
        conflictBlockers = []
        savedDraft = draftSnapshot()
        queryClient.removeQueries({ queryKey: ['models', initialModel.model_id] })
      },
    )
    deleting = false
    await tick()
    if (warning) toast.warning(warning === 'stale' ? m.operation_refresh_failed() : m.operation_committed())
    else toast.success(m.models_model_deleted())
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
      isBetween ? 'min-h-6 text-center' : 'h-6',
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
        <ArrowDownIcon class="size-3.5 shrink-0" aria-hidden="true" />
        {m.model_editor_layer_fallback_connector()}
      </span>
    {/if}
  </div>
{/snippet}

{#snippet targetControls(target: RouteTargetForm, mark: TargetMark | undefined)}
  <div class="flex shrink-0 items-center">
    <span
      data-slot="target-drag-handle"
      role="presentation"
      class="flex h-8 w-6 shrink-0 cursor-grab touch-none items-center justify-center rounded text-muted-foreground transition-colors select-none group-hover:text-foreground active:cursor-grabbing pointer-coarse:size-9 @2xl/targets:h-6"
      onpointerdown={(event) => startTargetPointerDrag(event, target, true)}
      onclick={() => editTarget(target)}>
      <GripVerticalIcon class="size-4" aria-hidden="true" />
    </span>
    {#if mark}<TargetStatusMark {...mark} />{/if}
  </div>
{/snippet}

{#snippet groupGrip(group: RouteTargetModelGroup)}
  <span
    data-slot="target-group-drag-handle"
    role="presentation"
    title={m.model_editor_group_drag_hint()}
    class="-my-1 -ml-1.5 flex size-9 shrink-0 cursor-grab touch-none items-center justify-center rounded text-muted-foreground hover:bg-muted hover:text-foreground active:cursor-grabbing @2xl/targets:size-7"
    onpointerdown={(event) => startGroupPointerDrag(event, group)}>
    <GripVerticalIcon class="size-4" aria-hidden="true" />
  </span>
{/snippet}

{#snippet groupConfigAction(group: RouteTargetModelGroup)}
  <Button
    type="button"
    variant="ghost"
    size="icon"
    class="size-9 @2xl/targets:size-7"
    aria-label={m.model_editor_group_config()}
    title={m.model_editor_group_config()}
    onclick={() => openGroupConfig(group.scope, group.model, group.providerType)}>
    <SlidersHorizontalIcon />
  </Button>
{/snippet}

{#snippet targetIssues(labels: string[])}
  {#each labels as label (label)}
    <Badge variant="destructive" class="h-auto max-w-full whitespace-normal">{label}</Badge>
  {/each}
{/snippet}

{#snippet disabledTargetCard(target: RouteTargetForm, disambiguatingTypeLabel = '')}
  {@const isWorker = target.backendKind === 'worker'}
  {@const summary = isWorker ? undefined : selectedSummary(target)}
  {@const issueLabels = targetIssueLabels(target, summary)}
  {@const modelIdentity = targetModelIdentity(target, summary)}
  {@const { providerDisabled, mark } = targetPresentation(target)}
  {@const isCustom = target.configMode === 'custom'}
  {@const hasError = mark?.tone === 'error' || issueLabels.length > 0}
  <div class="relative min-w-0">
    <div
      data-slot="target-card"
      data-enabled="false"
      data-backend-kind={target.backendKind}
      data-provider-disabled={providerDisabled ? 'true' : undefined}
      data-key={target.key}
      data-config-mode={target.configMode}
      class={[
        'group flex w-full min-w-0 items-center rounded-md border bg-background pr-10 transition-[border-color,background-color,opacity] hover:border-primary/40 motion-reduce:transition-none',
        hasError
          ? 'border-destructive/50 bg-destructive/[0.04]'
          : providerDisabled
            ? 'border-dashed border-border bg-muted/25'
            : isCustom
              ? 'border-warning/50 bg-warning/[0.04]'
              : 'border-border',
        draggedKeys.has(target.key) && 'opacity-50',
      ]}>
      {@render targetControls(target, mark)}
      <div
        role="button"
        tabindex="0"
        aria-label={m.model_editor_edit_destination_value({ index: targetIndex(target) + 1 })}
        class="flex min-w-0 flex-1 cursor-grab flex-col items-start rounded-md py-2 pr-2.5 pl-1 text-left select-none active:cursor-grabbing"
        onpointerdown={(event) => startTargetPointerDrag(event, target, false)}
        onclick={() => editTarget(target)}
        onkeydown={(event) => handleTargetCardKeydown(event, target)}>
        <div class="flex w-full min-w-0 flex-wrap items-center gap-x-2 gap-y-1">
          {#if isWorker}
            <Badge size="compact" variant="outline" data-slot="target-worker-badge">
              <CpuIcon class="size-3" aria-hidden="true" />
              {m.model_editor_worker_badge()}
            </Badge>
          {/if}
          <span
            class={[
              'min-w-0 font-medium wrap-anywhere',
              modelIdentity.technical && 'font-technical text-sm',
              providerDisabled && 'text-muted-foreground',
            ]}>
            {modelIdentity.label}
          </span>
          <span class="min-w-0 max-w-full text-sm wrap-anywhere text-muted-foreground">
            {targetProviderLabel(target)}
          </span>
          {#if disambiguatingTypeLabel}
            <Badge size="compact" variant="outline" data-slot="target-provider-type" class="max-w-full truncate">
              {disambiguatingTypeLabel}
            </Badge>
          {/if}
          {#if isCustom}
            <Badge size="compact" variant="warning">
              {m.model_editor_custom_badge()}
            </Badge>
          {/if}
        </div>
        {#if issueLabels.length > 0}
          <div class="mt-1.5 flex w-full min-w-0 flex-wrap gap-1.5">
            {@render targetIssues(issueLabels)}
          </div>
        {/if}
      </div>
    </div>
    <Button
      type="button"
      variant="ghost"
      size="icon"
      class="absolute top-1/2 right-0 size-10 -translate-y-1/2 @2xl/targets:size-8"
      aria-label={m.model_editor_remove_destination_value({ index: targetIndex(target) + 1 })}
      onclick={() => handleRemoveTarget(target)}>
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
          disabled={writeLocked || deleting || saving}
          onclick={() => (deleteConfirmOpen = true)}>
          <Trash2Icon data-icon="inline-start" />{m.models_delete_model()}
        </Button>
      {/if}
    {/snippet}
  </PageHeader>

  <form
    inert={saving || deleting}
    aria-busy={saving || deleting}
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
                  {#each selectablePurposes as value (value)}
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
        {#if workerOnly}
          <p class="mt-3 text-sm text-muted-foreground">{m.route_purpose_text_worker_only()}</p>
        {/if}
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

    <section class="route-section @container/targets border-t pt-5" aria-labelledby="route-targets-title">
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

      {#if savedRouteId && runtime.failed}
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
                  {@const { groups, duplicatedModels: laneDuplicatedModels } = lanes.groupLane(lane.targets, laneScope)}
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
                    <div class="flex items-center justify-between gap-1 border-b bg-muted/30 py-0.5 pr-1 pl-2.5">
                      <div class="flex min-w-0 flex-wrap items-center gap-x-2 gap-y-0.5">
                        <span
                          class={[
                            'inline-flex shrink-0 items-center rounded-md px-2 py-0.5 font-technical text-xs font-medium whitespace-nowrap tabular-nums',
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
                      <div class="flex shrink-0 items-center">
                        {#if workersEnabled && workers.length > 0}
                          <Button
                            type="button"
                            variant="ghost"
                            size="sm"
                            class="h-9 @max-lg/targets:size-9 @2xl/targets:h-7"
                            title={m.model_editor_batch_add_lane_action()}
                            onclick={() => openWorkerBatchAddForLane(laneScope)}>
                            <CpuIcon data-icon="inline-start" />
                            <span class="@max-lg/targets:sr-only">{m.model_editor_batch_add_lane_action()}</span>
                          </Button>
                        {/if}
                        {#if laneIndex > 0}
                          <Button
                            type="button"
                            variant="ghost"
                            size="sm"
                            class="h-9 @max-xs/targets:size-9 @2xl/targets:h-7"
                            title={m.model_editor_layer_merge_upper()}
                            onclick={() =>
                              handleMergeLaneIntoUpper(lane.priority, targetLanes[laneIndex - 1].priority)}>
                            <MergeIcon data-icon="inline-start" />
                            <span class="@max-xs/targets:sr-only">{m.model_editor_layer_merge_upper()}</span>
                          </Button>
                        {/if}
                        <Button
                          type="button"
                          variant="ghost"
                          size="icon"
                          class="size-9 @2xl/targets:size-7"
                          disabled={laneIndex === 0}
                          aria-label={m.model_editor_layer_move_up()}
                          title={m.model_editor_layer_move_up()}
                          onclick={() => handleSwapLanes(targetLanes[laneIndex - 1].priority, lane.priority)}>
                          <ArrowUpIcon />
                        </Button>
                        <Button
                          type="button"
                          variant="ghost"
                          size="icon"
                          class="size-9 @2xl/targets:size-7"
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
                        {@const first = group.targets[0]}
                        {@const isWorkerGroup = first.backendKind === 'worker'}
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
                        {@const canStep = groups.length > 1}
                        {@const disableBlocked = enabledTargetCount <= group.targets.length}
                        {#snippet modelHeading(name: string, technical: boolean, muted = false)}
                          <div class="flex min-h-8 min-w-0 items-center gap-1 @2xl/targets:min-h-6">
                            {#if isPooled}{@render groupGrip(group)}{/if}
                            <span
                              title={name}
                              class={[
                                'truncate text-sm font-medium',
                                technical && 'font-technical',
                                muted && 'text-muted-foreground',
                              ]}>
                              {name}
                            </span>
                          </div>
                        {/snippet}
                        {#snippet modelLabels(providerDisabled = false)}
                          <div class="col-span-full flex min-w-0 flex-wrap items-center gap-x-1.5 gap-y-0.5">
                            {#if showTechnicalId}
                              <span
                                class="max-w-full truncate font-technical text-xs text-muted-foreground"
                                title={group.model}>
                                {group.model}
                              </span>
                            {/if}
                            {#if isWorkerGroup}
                              <Badge size="compact" variant="outline" data-slot="target-worker-badge">
                                <CpuIcon class="size-3" aria-hidden="true" />
                                {m.model_editor_worker_badge()}
                              </Badge>
                            {/if}
                            {#if !isPooled}
                              <span
                                class={[
                                  'max-w-full truncate rounded border px-1.5 py-0.5 text-xs font-medium leading-tight',
                                  providerDisabled
                                    ? 'border-dashed border-border/75 bg-muted/20 text-muted-foreground'
                                    : 'border-border/75 bg-muted/35 text-foreground/90',
                                ]}>
                                {targetProviderLabel(first)}
                              </span>
                            {/if}
                            {#if (isPooled || showDisambiguatingType) && groupTypeLabel}
                              <Badge
                                size="compact"
                                variant="outline"
                                data-slot="target-provider-type"
                                class="max-w-full truncate">
                                {groupTypeLabel}
                              </Badge>
                            {/if}
                            {#if isPooled}
                              <Badge variant="secondary" class="tabular-nums">
                                {m.model_editor_group_accounts_count({ count: group.targets.length })}
                              </Badge>
                              {#if group.customTargets.length > 0}
                                <Badge variant="warning" class="tabular-nums">
                                  {m.model_editor_group_custom_badge({ count: group.customTargets.length })}
                                </Badge>
                              {/if}
                            {:else}
                              {#if first.configMode === 'custom'}
                                <Badge size="compact" variant="warning">
                                  {m.model_editor_custom_badge()}
                                </Badge>
                              {/if}
                            {/if}
                          </div>
                        {/snippet}
                        {#snippet modelDetails(issues?: string[])}
                          {@const config = formatGroupConfigSummary(group.sharedConfig, {
                            isWorker: isWorkerGroup,
                            maxQueueWaitMs: first.maxQueueWaitMs,
                          })}
                          <div
                            class={[
                              'col-span-full flex min-w-0 flex-wrap items-center gap-x-3 gap-y-0.5 text-xs text-muted-foreground',
                              isPooled && '@lg/targets:pl-8 @2xl/targets:pl-6',
                            ]}>
                            {#if groupSummary}
                              <ModelSpecification specification={groupSummary.specification ?? {}} density="target" />
                            {/if}
                            {#if isPooled}
                              <button
                                type="button"
                                class="rounded text-left font-technical tabular-nums transition-colors hover:bg-muted hover:text-foreground focus-visible:ring-[3px] focus-visible:ring-ring/50 focus-visible:outline-none"
                                onclick={() => openGroupConfig(laneScope, group.model, group.providerType)}>
                                {config}
                              </button>
                            {:else}
                              <span class="font-technical tabular-nums">{config}</span>
                            {/if}
                            {#if issues}
                              {@render targetIssues(issues)}
                            {/if}
                          </div>
                        {/snippet}
                        <div
                          data-slot="target-model-group"
                          data-model={group.model}
                          data-provider-type={group.providerType}
                          data-backend-kind={isPooled ? undefined : first.backendKind}
                          data-pooled={isPooled ? 'true' : 'false'}
                          class={[
                            '@container/targets min-w-0 transition-opacity',
                            activeDrag?.kind === 'group' && activeDrag.key === group.key && 'opacity-50',
                          ]}>
                          <div
                            class={[
                              'grid min-w-0 items-start px-1.5 py-1',
                              isPooled ? 'grid-cols-[minmax(0,1fr)_auto]' : 'grid-cols-[auto_minmax(0,1fr)_auto]',
                              isPooled && 'border-b border-border/60 bg-muted/15',
                            ]}>
                            {#if !isPooled}
                              {@const { providerDisabled, mark } = targetPresentation(first)}
                              {@const issueLabels = targetIssueLabels(first, groupSummary)}
                              {@const modelIdentity = targetModelIdentity(first, groupSummary)}
                              {@const isCustom = first.configMode === 'custom'}
                              {@const hasError = mark?.tone === 'error' || issueLabels.length > 0}
                              <div
                                data-slot="target-card"
                                data-enabled="true"
                                data-backend-kind={first.backendKind}
                                data-provider-disabled={providerDisabled ? 'true' : undefined}
                                data-key={first.key}
                                data-config-mode={first.configMode}
                                class={[
                                  'group col-span-full row-start-1 grid min-w-0 grid-cols-subgrid items-start rounded-md border pt-0.5 transition-[border-color,background-color,opacity] data-[drag-over=true]:border-primary data-[drag-over=true]:bg-primary/10 motion-reduce:transition-none',
                                  hasError
                                    ? 'border-destructive/45 bg-destructive/[0.04]'
                                    : providerDisabled
                                      ? isCustom
                                        ? 'border-dashed border-warning/45 bg-muted/25 hover:bg-muted/40'
                                        : 'border-dashed border-border bg-muted/25 hover:bg-muted/40'
                                      : isCustom
                                        ? 'border-warning/45 bg-warning/[0.04]'
                                        : 'border-transparent hover:bg-muted/50',
                                  draggedKeys.has(first.key) && 'opacity-50',
                                ]}>
                                {@render targetControls(first, mark)}
                                <div
                                  role="button"
                                  tabindex="0"
                                  aria-label={m.model_editor_edit_destination_value({ index: targetIndex(first) + 1 })}
                                  class="col-span-2 grid min-w-0 cursor-grab grid-cols-subgrid gap-y-0.5 rounded-md pr-1.5 pb-1.5 pl-1 text-left select-none active:cursor-grabbing"
                                  onpointerdown={(event) => startTargetPointerDrag(event, first, false)}
                                  onclick={() => editTarget(first)}
                                  onkeydown={(event) => handleTargetCardKeydown(event, first)}>
                                  <div
                                    class={[
                                      'min-w-0 flex-wrap items-center gap-x-2 gap-y-0.5',
                                      showTechnicalId ? 'contents @lg/targets:flex' : 'flex',
                                    ]}>
                                    {@render modelHeading(
                                      modelIdentity.label,
                                      modelIdentity.technical,
                                      providerDisabled,
                                    )}
                                    {@render modelLabels(providerDisabled)}
                                  </div>
                                  {@render modelDetails(issueLabels)}
                                </div>
                              </div>
                            {:else}
                              <div
                                class="col-span-full row-start-1 grid min-w-0 grid-cols-subgrid gap-y-0.5 px-1.5 pt-0.5 pb-1.5">
                                <div class="contents min-w-0 flex-wrap items-center gap-x-2 gap-y-0.5 @lg/targets:flex">
                                  {@render modelHeading(groupName, !showTechnicalId)}
                                  {@render modelLabels()}
                                </div>
                                {@render modelDetails()}
                              </div>
                            {/if}

                            <div class="relative col-start-[-2] row-start-1 flex items-center text-muted-foreground">
                              {#if isPooled}
                                {@render groupConfigAction(group)}
                              {/if}
                              {#if canBatchAdd}
                                <Button
                                  type="button"
                                  variant="ghost"
                                  size="icon"
                                  class="size-9 @2xl/targets:size-7"
                                  aria-label={m.model_editor_group_add_accounts()}
                                  title={m.model_editor_group_add_accounts()}
                                  onclick={() => openBatchAdd(laneScope, group.model, group.providerType)}>
                                  <UserRoundPlusIcon />
                                </Button>
                              {/if}
                              <DropdownMenu.Root>
                                <DropdownMenu.Trigger>
                                  {#snippet child({ props })}
                                    <Button
                                      type="button"
                                      variant="ghost"
                                      size="icon"
                                      class="size-9 @2xl/targets:size-7"
                                      aria-label={isPooled
                                        ? m.model_editor_group_more_actions({ model: groupName })
                                        : m.model_editor_target_more_actions({ index: targetIndex(first) + 1 })}
                                      {...props}>
                                      <EllipsisIcon />
                                    </Button>
                                  {/snippet}
                                </DropdownMenu.Trigger>
                                <DropdownMenu.Content
                                  align="end"
                                  class="w-max max-w-[min(20rem,calc(100vw-1rem))] wrap-anywhere">
                                  {#if targetLanes.length > 1 || canStep}
                                    <DropdownMenu.Group>
                                      {#if canStep}
                                        <DropdownMenu.Item
                                          onclick={() =>
                                            isPooled
                                              ? handleStepGroup(group, 'up')
                                              : handleStepSingleTarget(first, 'up')}>
                                          <ArrowUpIcon />
                                          {isPooled
                                            ? m.model_editor_group_move_up({ model: groupName })
                                            : m.model_editor_move_destination_value_up({
                                                index: targetIndex(first) + 1,
                                              })}
                                        </DropdownMenu.Item>
                                        <DropdownMenu.Item
                                          onclick={() =>
                                            isPooled
                                              ? handleStepGroup(group, 'down')
                                              : handleStepSingleTarget(first, 'down')}>
                                          <ArrowDownIcon />
                                          {isPooled
                                            ? m.model_editor_group_move_down({ model: groupName })
                                            : m.model_editor_move_destination_value_down({
                                                index: targetIndex(first) + 1,
                                              })}
                                        </DropdownMenu.Item>
                                      {/if}
                                      {#each targetLanes as destLane, destIdx (destLane.priority)}
                                        {#if destLane.priority !== lane.priority}
                                          <DropdownMenu.Item
                                            onclick={() => handleMoveGroupToExistingLayer(group, destLane.priority)}>
                                            {m.model_editor_group_move_to_layer({ index: destIdx + 1 })}
                                          </DropdownMenu.Item>
                                        {/if}
                                      {/each}
                                      {#if canStep}
                                        <DropdownMenu.Item onclick={() => handleSplitGroupToNewLayer(group, laneIndex)}>
                                          {m.model_editor_group_split_layer()}
                                        </DropdownMenu.Item>
                                      {/if}
                                    </DropdownMenu.Group>
                                    <DropdownMenu.Separator />
                                  {/if}
                                  <DropdownMenu.Group>
                                    <DropdownMenu.Item
                                      variant={isPooled ? 'destructive' : 'default'}
                                      disabled={disableBlocked}
                                      onclick={() => handleDisableGroup(group)}>
                                      {isPooled ? m.model_editor_group_disable() : m.model_editor_target_disable()}
                                    </DropdownMenu.Item>
                                    {#if !isPooled}
                                      <DropdownMenu.Item
                                        variant="destructive"
                                        disabled={disableBlocked}
                                        onclick={() => handleRemoveTarget(first)}>
                                        {m.model_editor_target_remove()}
                                      </DropdownMenu.Item>
                                    {/if}
                                  </DropdownMenu.Group>
                                </DropdownMenu.Content>
                              </DropdownMenu.Root>
                            </div>
                          </div>

                          {#if isPooled}
                            <div class="flex flex-wrap gap-1 p-1.5">
                              {#each group.targets as target (target.key)}
                                {@const summary = selectedSummary(target)}
                                {@const { providerDisabled, mark } = targetPresentation(target)}
                                {@const issueLabels = targetIssueLabels(target, summary)}
                                {@const modelIdentity = targetModelIdentity(target, summary)}
                                {@const isCustom = target.configMode === 'custom'}
                                {@const hasError = mark?.tone === 'error' || issueLabels.length > 0}
                                {@const timeoutDiffHint =
                                  isCustom &&
                                  target.firstTokenTimeoutSeconds !== group.sharedConfig.firstTokenTimeoutSeconds
                                    ? `${target.firstTokenTimeoutSeconds}${m.model_editor_unit_seconds()}`
                                    : ''}
                                <div
                                  data-slot="target-card"
                                  data-enabled="true"
                                  data-provider-disabled={providerDisabled ? 'true' : undefined}
                                  data-key={target.key}
                                  data-config-mode={target.configMode}
                                  class={[
                                    'group flex min-h-9 max-w-full min-w-0 grow items-center rounded-md border text-sm transition-[border-color,background-color,opacity] hover:border-primary/50 data-[drag-over=true]:border-primary data-[drag-over=true]:bg-primary/10 motion-reduce:transition-none @lg/targets:grow-0 @2xl/targets:min-h-7',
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
                                  ]}>
                                  {@render targetControls(target, mark)}
                                  <div
                                    role="button"
                                    tabindex="0"
                                    aria-label={m.model_editor_edit_destination_value({
                                      index: targetIndex(target) + 1,
                                    })}
                                    class="flex min-w-0 grow cursor-grab flex-wrap items-center gap-x-1.5 gap-y-0.5 self-stretch rounded-md py-0.5 pr-1.5 pl-1 select-none active:cursor-grabbing"
                                    onpointerdown={(event) => startTargetPointerDrag(event, target, false)}
                                    onclick={() => editTarget(target)}
                                    onkeydown={(event) => handleTargetCardKeydown(event, target)}>
                                    <span
                                      class={[
                                        'mr-auto max-w-full truncate font-medium @lg/targets:max-w-[14rem]',
                                        providerDisabled ? 'text-muted-foreground' : 'text-foreground',
                                      ]}>
                                      {targetProviderLabel(target)}
                                    </span>
                                    <span class="sr-only">{modelIdentity.label}</span>
                                    {#if isCustom}
                                      <Badge size="compact" variant="warning">
                                        {m.model_editor_custom_badge()}
                                        {#if timeoutDiffHint}
                                          <span class="font-technical tabular-nums">{timeoutDiffHint}</span>
                                        {/if}
                                      </Badge>
                                    {/if}
                                    {@render targetIssues(issueLabels)}
                                  </div>
                                </div>
                              {/each}
                            </div>
                          {/if}
                        </div>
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
                      <div class="flex items-center justify-between gap-1 px-0.5 text-muted-foreground">
                        <div class="flex min-w-0 flex-1 flex-wrap items-center gap-1.5 text-xs">
                          {@render groupGrip(group)}
                          <span title={groupName} class="truncate font-medium text-muted-foreground">{groupName}</span>
                          {#if groupTypeLabel}
                            <Badge
                              size="compact"
                              variant="outline"
                              data-slot="target-provider-type"
                              class="max-w-full truncate">
                              {groupTypeLabel}
                            </Badge>
                          {/if}
                          <Badge variant="secondary" class="shrink-0 tabular-nums">
                            {m.model_editor_group_accounts_count({ count: group.targets.length })}
                          </Badge>
                        </div>
                        {@render groupConfigAction(group)}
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
        open={Boolean(targetEditorTarget)}
        target={targetEditorTarget}
        index={targetEditorTarget && !targetEditor.isNew ? targetIndex(targetEditorTarget) : targets.length}
        isNew={targetEditor.isNew}
        saving={targetEditor.saving}
        wasInitiallyEnabled={targetEditor.initiallyEnabled}
        purpose={form.purpose}
        providers={availableProviders}
        allProviders={providers}
        {workers}
        allowWorkers={workersEnabled || workerOnly}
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
        onClose={(save: boolean) => {
          if (save) targetEditor.close(true)
          else targetGuard.request(() => targetEditor.close(false))
        }}
        onDelete={() => targetGuard.request(targetEditor.remove)}
        onRetryWorkers={() => void workersQuery.refetch()}
        onRetryLoad={(target: RouteTargetForm) =>
          void loader.load(target, target.inventory.length ? 'details' : 'inventory')}
        onChangeBackendKind={targetEditor.changeBackendKind}
        onChangeProvider={targetEditor.changeProvider}
        onSelectModel={targetEditor.selectModel}
        onChangeWorker={targetEditor.changeWorker}
        onSelectWorkerModel={targetEditor.selectWorkerModel}
        onUseInventory={targetEditor.clearModel}
        onEditCustomModel={targetEditor.editCustomModel}
        onResetThinkingRow={targetEditor.updateThinkingMap}
        onRegenerateThinkingMap={targetEditor.updateThinkingMap}
        onOpenGroupConfig={() =>
          targetGuard.request(() => {
            const current = targetEditorTarget
            if (!current) return
            const scope: RouteTargetGroupScope = current.enabled
              ? { enabled: true, priority: current.priority }
              : { enabled: false }
            const modelId = current.model
            const providerType = targetProviderType(current, providers)
            targetEditor.close(false)
            openGroupConfig(scope, modelId, providerType)
          })} />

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
        isProviderDisabled={(member: RouteTargetForm) => targetProviderReason(member) === 'provider_disabled'}
        modelAlternatives={(members: RouteTargetForm[]) => groupModelAlternatives(targets, members, form.purpose)}
        onPrepareModel={prepareGroupModel}
        onRetryInventory={(member: RouteTargetForm) => void loader.load(member)}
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
        allowWorkers={workersEnabled || workerOnly}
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
      <Button type="submit" disabled={writeLocked || saving}>
        {#if saving}<Spinner data-icon="inline-start" />{/if}{m.common_save_model()}
      </Button>
    </EditorActions>
  </form>
</RoutePage>

{#if initialModel}
  <AlertDialog.Root bind:open={deleteConfirmOpen} pending={deleting}>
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
        <AlertDialog.Cancel>{m.common_cancel()}</AlertDialog.Cancel>
        <AlertDialog.Action variant="destructive" onclick={() => void deleteCurrentModel()}>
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

<DraftDiscardDialog
  {guard}
  title={m.model_editor_discard_unsaved_changes()}
  description={m.model_editor_unsaved_changes_warning()} />
<DraftDiscardDialog guard={targetGuard} />
