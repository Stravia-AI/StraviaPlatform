import * as m from '#lib/paraglide/messages.js'
import { SvelteSet } from 'svelte/reactivity'
import { toast } from 'svelte-sonner'
import { admin } from '#lib/admin-client.js'
import { localizeBackendErrorMessage } from '#lib/backend-error.js'
import type {
  Provider,
  ProviderModelSummary,
  Route,
  TargetBackendKind,
  ThinkingLevel,
  ThinkingLevelMapping,
  WorkerModelInventoryItem,
  WorkerSummaryView,
} from '#lib/types.js'
import {
  createRouteTarget,
  extractTargetGroupConfig,
  groupLaneTargetsByModel,
  inheritGroupConfigForNewTarget,
  targetProviderType,
  updateModelGroupConfig,
  type RouteTargetForm,
  type RouteTargetGroupScope,
  type RouteTargetLane,
  type TargetGroupConfig,
} from '../route-targets-form.js'
import {
  groupDisplayName,
  groupModelSummary,
  layerNumberForScope,
  matchesScope,
  providerTypeLabel,
  routeProviderIdsForModel,
  selectedSummary,
  type BatchAddSheetState,
  type GroupSheetState,
} from './target-display.js'
import type { TargetLoader } from './target-loader.js'

interface Options {
  targets: RouteTargetForm[]
  loader: TargetLoader
  providers: () => Provider[]
  availableProviders: () => Provider[]
  providerById: () => ReadonlyMap<string, Provider>
  workers: () => WorkerSummaryView[]
  providerDescriptorNames: () => ReadonlyMap<string, string>
  targetLanes: () => RouteTargetLane[]
  savedRouteId: () => string
  writeThinkingMap: (write: () => Promise<Route>) => Promise<Route>
  applyServerGroupThinkingResponse: (
    updated: Route,
    affectedIds: ReadonlySet<string>,
    level?: ThinkingLevel,
  ) => ThinkingLevelMapping[] | null
}

function resolveGroupServerPriority(scope: RouteTargetGroupScope, members: RouteTargetForm[]): number | null {
  if (scope.enabled) return scope.priority
  const persisted = members.filter((member) => member.persisted && Boolean(member.id))
  if (persisted.length === 0) return null
  return persisted[0].priority
}

/** 协调模型组配置抽屉与批量添加抽屉的状态、派生上下文及组级操作。 */
export function createGroupSheets({
  targets,
  loader,
  providers,
  availableProviders,
  providerById,
  workers,
  providerDescriptorNames,
  targetLanes,
  savedRouteId,
  writeThinkingMap,
  applyServerGroupThinkingResponse,
}: Options) {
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

  const activeGroupMembers = $derived.by(() => {
    if (!groupSheet.open) return [] as RouteTargetForm[]
    const normalized = groupSheet.model.trim()
    return targets.filter(
      (candidate) =>
        matchesScope(candidate, groupSheet.scope) &&
        candidate.model.trim() === normalized &&
        targetProviderType(candidate, providers()) === groupSheet.providerType,
    )
  })

  const activeGroupData = $derived.by(() => {
    if (activeGroupMembers.length === 0) return undefined
    const groups = groupLaneTargetsByModel(activeGroupMembers, groupSheet.scope, providers())
    return groups[0]
  })

  const activeGroupSummary = $derived(activeGroupData ? groupModelSummary(activeGroupData) : undefined)
  const activeGroupModelName = $derived(
    activeGroupData ? groupDisplayName(activeGroupData, activeGroupSummary) : groupSheet.model,
  )
  const activeGroupLayerNumber = $derived(layerNumberForScope(groupSheet.scope, targetLanes()))
  const activeGroupProviderTypeLabel = $derived(
    providerTypeLabel(groupSheet.providerType, providerById(), workers(), providerDescriptorNames()),
  )

  const batchAddExistingProviders = $derived.by(() => {
    if (!batchAddSheet.open) return new SvelteSet<string>()
    const normalized = batchAddSheet.model.trim()
    return new SvelteSet(
      targets
        .filter(
          (candidate) =>
            matchesScope(candidate, batchAddSheet.scope) &&
            candidate.model.trim() === normalized &&
            targetProviderType(candidate, providers()) === batchAddSheet.providerType,
        )
        .map((candidate) => candidate.providerId),
    )
  })

  const batchAddRouteProviders = $derived.by(() => {
    if (!batchAddSheet.open) return new SvelteSet<string>()
    return new SvelteSet(routeProviderIdsForModel(targets, batchAddSheet.model))
  })

  const batchAddProviders = $derived.by(() => {
    const avail = availableProviders()
    const availableIds = new SvelteSet(avail.map((provider) => provider.id))
    const extraBound = providers().filter(
      (provider) => !availableIds.has(provider.id) && batchAddRouteProviders.has(provider.id),
    )
    return extraBound.length > 0 ? [...avail, ...extraBound] : avail
  })

  const batchAddModelName = $derived.by(() => {
    const normalized = batchAddSheet.model.trim()
    const sample =
      targets.find(
        (candidate) =>
          candidate.model.trim() === normalized &&
          targetProviderType(candidate, providers()) === batchAddSheet.providerType,
      ) ?? targets.find((candidate) => candidate.model.trim() === normalized)
    if (!sample) return normalized
    const summary = selectedSummary(sample)
    return summary?.name?.trim() || sample.modelName?.trim() || normalized
  })
  const batchAddLayerNumber = $derived(layerNumberForScope(batchAddSheet.scope, targetLanes()))
  const batchAddProviderTypeLabel = $derived(
    providerTypeLabel(batchAddSheet.providerType, providerById(), workers(), providerDescriptorNames()),
  )

  function openGroupConfig(scope: RouteTargetGroupScope, modelId: string, providerType: string): void {
    batchAddSheet.open = false
    groupSheet = { open: true, sessionId: groupSheet.sessionId + 1, scope, model: modelId, providerType }
  }

  function closeGroupConfig(): void {
    groupSheet.open = false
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

  function closeBatchAdd(): void {
    batchAddSheet.open = false
  }

  function closeAll(): void {
    groupSheet.open = false
    batchAddSheet.open = false
  }

  function openWorkerBatchAddForLane(scope: RouteTargetGroupScope): void {
    openBatchAdd(scope, '', '', 'worker')
  }

  async function prepareGroupModel(member: RouteTargetForm, modelId: string) {
    // 先在临时目标上继承目标组配置或加载新模型的默认映射；取消抽屉不改动路由草稿。
    const draft = createRouteTarget([], { key: member.key, providerId: member.providerId, model: modelId })
    const inherited = inheritGroupConfigForNewTarget(targets, draft, groupSheet.scope, providers())
    if (!inherited) await loader.load(draft, 'details')
    if (draft.loadError) throw new Error(draft.loadError)
    return { model: modelId, inherited, config: extractTargetGroupConfig(draft) }
  }

  function handleApplyGroupConfig(nextConfig: TargetGroupConfig, overwriteCustom: boolean, nextModel: string): void {
    const result = updateModelGroupConfig(targets, groupSheet.scope, groupSheet.model, nextConfig, {
      nextModel,
      overwriteCustom,
      providerType: groupSheet.providerType,
      providers: providers(),
    })
    groupSheet.open = false
    if (result.updatedCount > 0) {
      toast.success(m.model_editor_group_updated_toast({ count: result.updatedCount }))
    }
  }

  async function handleRegenerateGroupThinking(overwriteCustom: boolean): Promise<ThinkingLevelMapping[] | null> {
    const routeId = savedRouteId()
    if (!routeId) return null
    const affected = overwriteCustom
      ? activeGroupMembers
      : activeGroupMembers.filter((member) => member.configMode === 'shared')
    const priority = resolveGroupServerPriority(groupSheet.scope, affected)
    if (priority === null) return null
    try {
      const updated = await writeThinkingMap(() =>
        admin.models.regenerateGroupThinkingMap(routeId, {
          enabled: groupSheet.scope.enabled,
          priority,
          model: groupSheet.model,
          provider_type: groupSheet.providerType || undefined,
          include_custom: overwriteCustom,
        }),
      )
      const affectedIds = new SvelteSet(affected.map((member) => member.id).filter((id): id is string => Boolean(id)))
      return applyServerGroupThinkingResponse(updated, affectedIds)
    } catch (error) {
      throw new Error(localizeBackendErrorMessage(error), { cause: error })
    }
  }

  async function handleResetGroupThinkingRow(
    level: ThinkingLevel,
    overwriteCustom: boolean,
  ): Promise<ThinkingLevelMapping[] | null> {
    const routeId = savedRouteId()
    if (!routeId) return null
    const affected = overwriteCustom
      ? activeGroupMembers
      : activeGroupMembers.filter((member) => member.configMode === 'shared')
    const priority = resolveGroupServerPriority(groupSheet.scope, affected)
    if (priority === null) return null
    try {
      const updated = await writeThinkingMap(() =>
        admin.models.resetGroupThinkingMapping(routeId, {
          enabled: groupSheet.scope.enabled,
          priority,
          model: groupSheet.model,
          provider_type: groupSheet.providerType || undefined,
          level,
          include_custom: overwriteCustom,
        }),
      )
      const affectedIds = new SvelteSet(affected.map((member) => member.id).filter((id): id is string => Boolean(id)))
      return applyServerGroupThinkingResponse(updated, affectedIds, level)
    } catch (error) {
      throw new Error(localizeBackendErrorMessage(error), { cause: error })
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
      inheritGroupConfigForNewTarget(targets, draft, scope, providers())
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

  return {
    get groupSheet() {
      return groupSheet
    },
    get batchAddSheet() {
      return batchAddSheet
    },
    get activeGroupMembers() {
      return activeGroupMembers
    },
    get activeGroupData() {
      return activeGroupData
    },
    get activeGroupSummary() {
      return activeGroupSummary
    },
    get activeGroupModelName() {
      return activeGroupModelName
    },
    get activeGroupLayerNumber() {
      return activeGroupLayerNumber
    },
    get activeGroupProviderTypeLabel() {
      return activeGroupProviderTypeLabel
    },
    get batchAddExistingProviders() {
      return batchAddExistingProviders
    },
    get batchAddRouteProviders() {
      return batchAddRouteProviders
    },
    get batchAddProviders() {
      return batchAddProviders
    },
    get batchAddModelName() {
      return batchAddModelName
    },
    get batchAddLayerNumber() {
      return batchAddLayerNumber
    },
    get batchAddProviderTypeLabel() {
      return batchAddProviderTypeLabel
    },
    openGroupConfig,
    closeGroupConfig,
    openBatchAdd,
    closeBatchAdd,
    closeAll,
    openWorkerBatchAddForLane,
    prepareGroupModel,
    handleApplyGroupConfig,
    handleRegenerateGroupThinking,
    handleResetGroupThinkingRow,
    handleBatchAddSubmit,
    handleBatchAddWorkers,
  }
}
