import { admin } from '#lib/admin-client.js'
import { localizeBackendErrorMessage } from '#lib/backend-error.js'
import { formatList } from '#lib/format.js'
import * as m from '#lib/paraglide/messages.js'
import type {
  Provider,
  Route,
  TargetBackendKind,
  ThinkingLevel,
  ThinkingLevelMapping,
  WorkerSummaryView,
} from '#lib/types.js'
import {
  createRouteTarget,
  inheritGroupConfigForNewTarget,
  removeRouteTarget,
  targetProviderType,
  type RouteTargetForm,
  type RouteTargetGroupScope,
} from '../route-targets-form.js'
import type { TargetLoader } from './target-loader.js'

interface Options {
  targets: RouteTargetForm[]
  route?: Route
  loader: TargetLoader
  providers: () => Provider[]
  workers: () => WorkerSummaryView[]
  unwritableThinkingLevels: (target: RouteTargetForm) => ThinkingLevel[]
  writeThinkingMap: (write: () => Promise<Route>) => Promise<Route>
  acceptImmediateThinkingMap: (target: RouteTargetForm, map: ThinkingLevelMapping[], level?: ThinkingLevel) => void
}

/** Isolate one destination drawer from the route draft until confirmation, except explicit server writes. */
export function createTargetEditor({
  targets,
  route,
  loader,
  providers,
  workers,
  unwritableThinkingLevels,
  acceptImmediateThinkingMap,
  writeThinkingMap,
}: Options) {
  let draft = $state<RouteTargetForm>()
  let original = $state.raw<RouteTargetForm>()
  let saving = $state(false)

  function open(target?: RouteTargetForm, kind: TargetBackendKind = 'provider') {
    original = target
    // Inventories are replaced, never edited. Only the map needs an independent deep copy.
    draft = target
      ? { ...target, thinkingLevelMap: $state.snapshot(target.thinkingLevelMap) }
      : createRouteTarget(targets, { backendKind: kind })
    if (!target && kind === 'worker' && workers().length === 1) draft.workerId = workers()[0].id
    const inventory = draft.backendKind === 'worker' ? draft.workerInventory : draft.inventory
    if (draft.loading || inventory.length === 0) void loader.load(draft)
  }

  function inherit(target: RouteTargetForm) {
    if (target.configMode !== 'shared') return false
    const scope: RouteTargetGroupScope = target.enabled
      ? { enabled: true, priority: target.priority }
      : { enabled: false }
    return inheritGroupConfigForNewTarget(targets, target, scope, providers())
  }

  function close(save: boolean) {
    if (saving || !draft) return
    if (save) {
      if (draft.loading) return
      const levels = draft.enabled ? unwritableThinkingLevels(draft) : []
      if (levels.length) {
        draft.validationError = m.model_editor_thinking_enable_blocked({ levels: formatList(levels) })
        return
      }
      if (
        !original ||
        original.enabled !== draft.enabled ||
        original.priority !== draft.priority ||
        original.model.trim() !== draft.model.trim() ||
        targetProviderType(original, providers()) !== targetProviderType(draft, providers())
      ) {
        inherit(draft)
      }
      if (original) {
        loader.cancel(original)
        Object.assign(original, draft)
      } else targets.push(draft)
    } else loader.cancel(draft)
    draft = undefined
    original = undefined
  }

  function remove() {
    if (!original || !draft || draft.enabled || saving) return
    const index = targets.indexOf(original)
    if (removeRouteTarget(targets, index)) loader.cancel(original)
    close(false)
  }

  function clearModel(target: RouteTargetForm) {
    loader.cancel(target)
    target.model = ''
    target.engineId = ''
    target.modelName = null
    target.persisted = false
    target.custom = false
    target.validationError = ''
    target.thinkingLevelMap = []
  }

  function changeBackendKind(target: RouteTargetForm, kind: TargetBackendKind) {
    if (target.backendKind === kind) return
    clearModel(target)
    target.backendKind = kind
    target.providerId = ''
    target.workerId = ''
    target.inventory = []
    target.workerInventory = []
    target.maxQueueWaitMs = null
    if (kind === 'worker' && workers().length === 1) void changeWorker(target, workers()[0].id)
  }

  function changeWorker(target: RouteTargetForm, workerId: string) {
    if (target.workerId !== workerId) {
      clearModel(target)
      target.workerId = workerId
    }
    target.workerInventory = []
    void loader.load(target)
  }

  function selectWorkerModel(target: RouteTargetForm, engineId: string, modelId: string) {
    if (target.model !== modelId || target.engineId !== engineId) clearModel(target)
    target.engineId = engineId
    target.model = modelId
    const item = target.workerInventory.find((item) => item.engine_id === engineId && item.model_id === modelId)
    target.modelName = item?.display_name?.trim() || null
  }

  function changeProvider(target: RouteTargetForm, providerId: string) {
    if (target.providerId !== providerId) {
      clearModel(target)
      target.providerId = providerId
    }
    target.inventory = []
    void loader.load(target)
  }

  function selectModel(target: RouteTargetForm, modelId: string) {
    const changed = target.model !== modelId
    if (changed) clearModel(target)
    else loader.cancel(target)
    target.model = modelId
    target.modelName = target.inventory.find((item) => item.id === modelId)?.name?.trim() || null
    if (target.persisted || (changed && inherit(target) && target.thinkingLevelMap.length > 0)) return
    void loader.load(target, 'details')
  }

  function editCustomModel(target: RouteTargetForm, value: string) {
    clearModel(target)
    target.custom = true
    target.model = value
  }

  async function updateThinkingMap(target: RouteTargetForm, level?: ThinkingLevel) {
    if (saving || !route || !target.id || !target.persisted || draft !== target) return
    saving = true
    target.validationError = ''
    try {
      const id = target.id
      const updated = await writeThinkingMap(() =>
        level
          ? admin.models.resetThinkingMapping(route.model_id, id, level)
          : admin.models.regenerateThinkingMap(route.model_id, id),
      )
      const fresh = updated.targets.find((candidate) => candidate.id === target.id)
      if (fresh && draft === target) acceptImmediateThinkingMap(target, fresh.thinking_level_map, level)
    } catch (error) {
      if (draft === target) target.validationError = localizeBackendErrorMessage(error)
    } finally {
      saving = false
    }
  }

  return {
    get target() {
      return draft
    },
    get saving() {
      return saving
    },
    get isNew() {
      return !original
    },
    get initiallyEnabled() {
      return original?.enabled ?? false
    },
    open,
    close,
    remove,
    changeBackendKind,
    changeWorker,
    selectWorkerModel,
    changeProvider,
    selectModel,
    clearModel,
    editCustomModel,
    updateThinkingMap,
  }
}
