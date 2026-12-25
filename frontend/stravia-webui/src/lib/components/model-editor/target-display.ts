import * as m from '#lib/paraglide/messages.js'
import { formatList } from '#lib/format.js'
import { protocolDisplayName, resolveProtocol } from '#lib/protocol.js'
import {
  thinkingControlContext,
  unrepresentableThinkingLevels,
  type ThinkingControlContext,
} from '#lib/thinking-control.js'
import type {
  Provider,
  ProviderModelSummary,
  Route,
  RoutePurpose,
  RouteSelectionStrategy,
  TargetBackendKind,
  ThinkingLevel,
  WorkerModelInventoryItem,
  WorkerSummaryView,
} from '#lib/types.js'
import { isTextPurpose } from '#lib/worker-text.js'
import type { RouteBillingDraft } from '#lib/route-billing-form.js'
import {
  isWorkerModelSelectable,
  summarizeTargetGroupConfig,
  workerModelSupportsPurpose,
  type RouteTargetForm,
  type RouteTargetGroupScope,
  type RouteTargetInsertion,
  type RouteTargetLane,
  type RouteTargetModelGroup,
  type TargetGroupConfig,
} from '../route-targets-form.js'

export const UNSPECIFIED_THINKING_LEVEL = 'unspecified'

export interface ModelEditorFormState {
  modelId: string
  purpose: RoutePurpose | null
  displayName: string
  balance: RouteSelectionStrategy
  enabled: boolean
  defaultThinkingLevel: string
}

export interface GroupSheetState {
  open: boolean
  sessionId: number
  scope: RouteTargetGroupScope
  model: string
  providerType: string
}

export interface BatchAddSheetState {
  open: boolean
  sessionId: number
  initialSource: TargetBackendKind
  scope: RouteTargetGroupScope
  model: string
  providerType: string
}

export type DraftTargetSnapshot = ReturnType<typeof draftTarget>

export interface ModelEditorDraftSnapshot {
  form: ModelEditorFormState
  billing: {
    mode: RouteBillingDraft['mode']
    amount: RouteBillingDraft['amount']
    currency: RouteBillingDraft['currency']
    peak: RouteBillingDraft['peak']
    price: RouteBillingDraft['price']
  }
  targets: DraftTargetSnapshot[]
}

export function strategyHelp(strategy: RouteSelectionStrategy): string {
  switch (strategy) {
    case 'traffic_equalization':
      return m.model_editor_traffic_equalization_help()
    case 'latency_preference':
      return m.model_editor_latency_preference_help()
  }
}

export function draftTarget(target: RouteTargetForm, overridesOnly = false) {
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

export function selectedSummary(target: RouteTargetForm, modelId = target.model): ProviderModelSummary | undefined {
  return target.inventory.find((item) => item.id === modelId)
}

export function modelCandidates(target: RouteTargetForm, purpose: RoutePurpose | null): ProviderModelSummary[] {
  return purpose ? target.inventory.filter((item) => item.route_purposes?.includes(purpose)) : []
}

export function selectedWorkerModel(target: RouteTargetForm): WorkerModelInventoryItem | undefined {
  if (target.backendKind !== 'worker') return undefined
  return target.workerInventory.find((item) => item.engine_id === target.engineId && item.model_id === target.model)
}

export function workerModelCandidates(
  target: RouteTargetForm,
  purpose: RoutePurpose | null,
): WorkerModelInventoryItem[] {
  if (!purpose) return []
  return target.workerInventory.filter((item) => isWorkerModelSelectable(item, purpose))
}

export function targetPurposeMismatch(
  target: RouteTargetForm,
  purpose: RoutePurpose | null,
  initialModel?: Route,
): boolean {
  if (!purpose || !target.model) return false
  const workerOnly = isTextPurpose(purpose)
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
      return (workerOnly && savedTarget.purpose_mismatch) || !savedTarget.route_purposes.includes(purpose)
    }
    if (target.loading) return false
    const workerModel = selectedWorkerModel(target)
    if (workerModel) return !workerModelSupportsPurpose(workerModel, purpose)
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
    return !savedTarget.route_purposes.includes(purpose)
  }
  if (target.loading) return false
  const summary = selectedSummary(target)
  if (summary) return !summary.route_purposes?.includes(purpose)
  return false
}

export function targetProviderLabel(
  target: RouteTargetForm,
  providerById: ReadonlyMap<string, Provider>,
  workers: readonly WorkerSummaryView[],
): string {
  if (target.backendKind === 'worker') {
    const workerName = workers.find((worker) => worker.id === target.workerId)?.name?.trim() || target.workerId
    if (!workerName) return m.model_editor_unconfigured_target()
    return target.engineId ? `${workerName} · ${target.engineId}` : workerName
  }
  return providerById.get(target.providerId)?.name || target.providerId || m.model_editor_unconfigured_target()
}

export function shortProtocolLabel(raw: string): string {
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

export function providerTypeLabel(
  providerType: string,
  providerById: ReadonlyMap<string, Provider>,
  workers: readonly WorkerSummaryView[],
  providerDescriptorNames: ReadonlyMap<string, string>,
): string {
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

export function routeProviderIdsForModel(targets: readonly RouteTargetForm[], modelId: string): Set<string> {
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

export function targetModelIdentity(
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

export function groupModelSummary(group: RouteTargetModelGroup): ProviderModelSummary | undefined {
  for (const member of group.targets) {
    if (member.backendKind !== 'provider') continue
    const summary = selectedSummary(member)
    if (summary) return summary
  }
  return undefined
}

export function groupDisplayName(group: RouteTargetModelGroup, summary: ProviderModelSummary | undefined): string {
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

export function formatThinkingRange(levels: readonly ThinkingLevel[]): string {
  if (levels.length === 0) return ''
  if (levels.length === 1) return levels[0]
  return `${levels[0]}–${levels[levels.length - 1]}`
}

export function formatGroupConfigSummary(
  config: TargetGroupConfig,
  purpose: RoutePurpose | null,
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
  } else if (purpose === 'inference') {
    const range = formatThinkingRange(summary.enabledThinkingLevels)
    if (range) parts.push(m.model_editor_thinking_summary_prefix({ range }))
  }
  return parts.join(' · ')
}

export function layerStatsLabel(groupCount: number, accountCount: number): string {
  if (groupCount > 1) return m.model_editor_layer_stats({ groups: groupCount, accounts: accountCount })
  return accountCount === 1
    ? m.model_editor_layer_stats_single_account()
    : m.model_editor_layer_stats_single_group({ accounts: accountCount })
}

export function targetThinkingContext(
  target: RouteTargetForm,
  providers: readonly Provider[],
  summary: ProviderModelSummary | undefined = selectedSummary(target),
): ThinkingControlContext {
  return thinkingControlContext(
    providers.find((provider) => provider.id === target.providerId),
    summary?.specification?.reasoning_efforts,
  )
}

export function unwritableThinkingLevels(
  target: RouteTargetForm,
  purpose: RoutePurpose | null,
  providers: readonly Provider[],
  summary = selectedSummary(target),
): ThinkingLevel[] {
  if (target.backendKind !== 'provider' || purpose !== 'inference') return []
  return unrepresentableThinkingLevels(target.thinkingLevelMap, targetThinkingContext(target, providers, summary))
}

export function targetIssueLabels(
  target: RouteTargetForm,
  summary: ProviderModelSummary | undefined,
  purpose: RoutePurpose | null,
  providers: readonly Provider[],
): string[] {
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
  if (
    purpose === 'inference' &&
    !target.loading &&
    unwritableThinkingLevels(target, purpose, providers, summary).length > 0
  ) {
    labels.push(m.model_editor_thinking_map_unwritable())
  }
  return labels
}

export function matchesScope(target: RouteTargetForm, scope: RouteTargetGroupScope): boolean {
  if (!scope.enabled) return !target.enabled
  return target.enabled && target.priority === scope.priority
}

export function layerNumberForScope(
  scope: RouteTargetGroupScope,
  targetLanes: readonly RouteTargetLane[],
): number | null {
  if (!scope.enabled) return null
  const idx = targetLanes.findIndex((lane) => lane.priority === scope.priority)
  return idx >= 0 ? idx + 1 : null
}

export function insertionLabel(
  insertion: RouteTargetInsertion,
  upperLayer: number | null,
  lowerLayer: number | null,
): string {
  if (insertion.position === 'top') return m.model_editor_insert_higher_priority()
  if (insertion.position === 'bottom') return m.model_editor_insert_lower_priority()
  if (upperLayer !== null && lowerLayer !== null) {
    return m.model_editor_insert_between_layers({ upper: upperLayer, lower: lowerLayer })
  }
  return m.model_editor_insert_new_priority()
}

export function targetSupportsThinkingLevel(target: RouteTargetForm, level: ThinkingLevel): boolean {
  return target.thinkingLevelMap.some((row) => row.level === level && row.control.type !== 'hidden')
}

export function targetLabel(
  target: RouteTargetForm,
  index: number,
  providerById: ReadonlyMap<string, Provider>,
  workers: readonly WorkerSummaryView[],
): string {
  const destination = m.model_editor_destination_value({ index: index + 1 })
  const backendLabel = targetProviderLabel(target, providerById, workers)
  const modelId = target.model.trim()
  return [destination, backendLabel, modelId].filter(Boolean).join(' · ')
}

export function thinkingLevelBlockers(
  targets: readonly RouteTargetForm[],
  level: ThinkingLevel,
  providerById: ReadonlyMap<string, Provider>,
  workers: readonly WorkerSummaryView[],
): string[] {
  return targets.flatMap((target, index) =>
    !target.enabled
      ? []
      : targetSupportsThinkingLevel(target, level)
        ? []
        : [targetLabel(target, index, providerById, workers)],
  )
}

export function formatPurposeBlockerSummary(
  purposeBlockers: readonly RouteTargetForm[],
  providerById: ReadonlyMap<string, Provider>,
  workers: readonly WorkerSummaryView[],
): string {
  return `${m.route_purpose_blockers()} ${formatList(
    purposeBlockers.map((target) => `${targetProviderLabel(target, providerById, workers)} · ${target.model}`),
  )}`
}
