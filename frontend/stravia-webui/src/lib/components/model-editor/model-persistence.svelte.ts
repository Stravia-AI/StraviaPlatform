import { isCommitted, verifyUncertain } from '#lib/resource-writes.js'
import * as m from '#lib/paraglide/messages.js'
import { goto } from '$app/navigation'
import { resolve } from '$app/paths'
import type { QueryClient } from '@tanstack/svelte-query'
import { tick, untrack } from 'svelte'
import { SvelteMap } from 'svelte/reactivity'
import { toast } from 'svelte-sonner'
import { admin, commitRoute, rereadCommittedRoute } from '#lib/admin-client.js'
import { isResourceConflictError } from '#lib/auth.js'
import { localizeBackendErrorMessage, unrepresentableThinkingTarget } from '#lib/backend-error.js'
import { DraftGuard } from '#lib/draft-guard.svelte.js'
import { formatList } from '#lib/format.js'
import { effectiveModelDisplayName } from '#lib/logical-model.js'
import { buildRouteBilling, type RouteBillingDraft } from '#lib/route-billing-form.js'
import type {
  Provider,
  ResourceBlocker,
  Route,
  ThinkingLevel,
  ThinkingLevelMapping,
  WorkerSummaryView,
} from '#lib/types.js'
import { textModelMetadata } from '#lib/worker-text.js'
import {
  applyThinkingReset,
  buildRouteTargets,
  mergeThinkingDefaults,
  type RouteTargetForm,
} from '../route-targets-form.js'
import {
  draftTarget,
  formatPurposeBlockerSummary,
  selectedWorkerModel,
  UNSPECIFIED_THINKING_LEVEL,
  unwritableThinkingLevels,
  type ModelEditorDraftSnapshot,
  type ModelEditorFormState,
} from './target-display.js'
import { LocalizedTargetError, type TargetLoader } from './target-loader.js'

interface Options {
  queryClient: QueryClient
  initialModel?: Route
  form: () => ModelEditorFormState
  billing: () => RouteBillingDraft
  targets: RouteTargetForm[]
  loader: TargetLoader
  providers: () => Provider[]
  providerById: () => ReadonlyMap<string, Provider>
  workers: () => WorkerSummaryView[]
  workerOnly: () => boolean
  purposeBlockers: () => RouteTargetForm[]
  savedRouteId: () => string
  targetEditorTarget: () => RouteTargetForm | undefined
  editTarget: (target: RouteTargetForm) => void
  onBillingTouch: () => void
  onBillingErrors: (errors: string[]) => void
  onSaved: () => (() => void) | undefined
}

/** 管理路由草稿基线、即时思考映射回写、模型保存/删除与冲突重试状态。 */
export function createModelPersistence({
  queryClient,
  initialModel,
  form,
  billing,
  targets,
  loader,
  providers,
  providerById,
  workers,
  workerOnly,
  purposeBlockers,
  savedRouteId,
  targetEditorTarget,
  editTarget,
  onBillingTouch,
  onBillingErrors,
  onSaved,
}: Options) {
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

  function draftSnapshot(): ModelEditorDraftSnapshot {
    const currentForm = form()
    const currentBilling = billing()
    return {
      form: { ...currentForm },
      billing: {
        mode: currentBilling.mode,
        amount: currentBilling.amount,
        currency: currentBilling.currency,
        peak: $state.snapshot(currentBilling.peak),
        price: $state.snapshot(currentBilling.price),
      },
      targets: targets
        .map((target) => draftTarget(target))
        .toSorted((left, right) => left.key.localeCompare(right.key)),
    }
  }

  let savedDraft = $state.raw(untrack(draftSnapshot))
  const draftChanged = $derived(JSON.stringify(draftSnapshot()) !== JSON.stringify(savedDraft))
  const guard = new DraftGuard({ dirty: () => draftChanged, busy: () => saving || deleting })

  function acceptDefaults(target: RouteTargetForm, defaults: ThinkingLevelMapping[]) {
    // Only a new, URL-prefilled target belongs to the clean draft. Never advance unrelated fields.
    const saved = savedDraft.targets.find((candidate) => candidate.key === target.key)
    if (!saved || saved.id || saved.providerId !== target.providerId || saved.model !== target.model) return
    const original = targets.find((candidate) => candidate.key === target.key)
    if (!original || original.model !== target.model || original.providerId !== target.providerId) return
    if (original !== target) {
      if (targetEditorTarget() !== target) return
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

  function acceptImmediateThinkingMap(
    target: RouteTargetForm,
    map: ThinkingLevelMapping[],
    level?: ThinkingLevel,
  ): void {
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

  function applyServerGroupThinkingResponse(
    updated: Route,
    affectedIds: ReadonlySet<string>,
    level?: ThinkingLevel,
  ): ThinkingLevelMapping[] | null {
    let firstMap: ThinkingLevelMapping[] | null = null
    const updatedById = new SvelteMap(updated.targets.map((item) => [item.id, item]))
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
    if (writeLocked || saving || deleting) throw LocalizedTargetError.refreshFailed()
    const id = savedRouteId()
    let updated: Route
    try {
      updated = await write()
      void queryClient.invalidateQueries({ queryKey: ['models'], exact: true })
    } catch (error) {
      if (!isCommitted(error)) {
        await verifyUncertain(queryClient, error, [['models']])
        throw error
      }
      try {
        updated = await rereadCommittedRoute(queryClient, id)
      } catch (cause) {
        writeLocked = true
        const failure = LocalizedTargetError.refreshFailed(cause)
        saveError = failure.localizedMessage
        throw failure
      }
      toast.warning(m.operation_committed())
    }
    queryClient.setQueryData(['models', id], updated)
    return updated
  }

  async function saveModel(): Promise<void> {
    if (writeLocked || saving || deleting || targetEditorTarget()) return
    const currentForm = form()
    const currentBilling = billing()
    saveError = ''
    onBillingErrors([])
    onBillingTouch()
    const builtBilling = buildRouteBilling(currentBilling)
    if (builtBilling.errors.length > 0) {
      onBillingErrors(builtBilling.errors)
      saveError = builtBilling.errors[0] ?? m.billing_price_invalid()
      return
    }
    if (!currentForm.purpose) {
      saveError = m.route_purpose_reconfigure()
      return
    }
    const purposeChanged = initialModel?.purpose !== currentForm.purpose
    const blockers = purposeBlockers()
    if ((purposeChanged || workerOnly()) && blockers.length > 0) {
      saveError = formatPurposeBlockerSummary(blockers, providerById(), workers())
      toast.error(saveError)
      return
    }
    if (workerOnly()) {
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
    const currentProviders = providers()
    const targetsChanged =
      !initialModel || JSON.stringify(draftSnapshot().targets) !== JSON.stringify(savedDraft.targets)
    const result = targetsChanged
      ? buildRouteTargets(targets, currentProviders, { purpose: currentForm.purpose })
      : undefined
    if (result?.error && result.error !== 'incomplete-target' && result.error !== 'no-enabled-target') {
      toast.error(m.model_editor_invalid_target_controls())
      return
    }
    const cleanTargets = result?.targets
    if (
      !currentForm.modelId.trim() ||
      (targetsChanged && (!cleanTargets?.some((target) => target.enabled) || result?.error))
    ) {
      toast.error(m.model_editor_enabled_destination_required())
      return
    }

    const blocked =
      targetsChanged && currentForm.purpose === 'inference'
        ? targets.find(
            (target) =>
              target.enabled &&
              target.backendKind === 'provider' &&
              unwritableThinkingLevels(target, currentForm.purpose, currentProviders).length > 0,
          )
        : undefined
    if (blocked) {
      toast.error(
        m.model_editor_thinking_enable_blocked({
          levels: formatList(unwritableThinkingLevels(blocked, currentForm.purpose, currentProviders)),
        }),
      )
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
        model_id: currentForm.modelId.trim(),
        purpose: currentForm.purpose,
        display_name: currentForm.displayName.trim() || null,
        balance: currentForm.balance,
        default_thinking_level:
          currentForm.purpose === 'inference' && currentForm.defaultThinkingLevel !== UNSPECIFIED_THINKING_LEVEL
            ? (currentForm.defaultThinkingLevel as ThinkingLevel)
            : null,
        billing: builtBilling.billing,
        is_enabled: currentForm.enabled,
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
      const savedCallback = onSaved()
      savedCallback?.()
      if (!savedCallback) await goto(resolve('admin/models'))
    } catch (error) {
      if (isResourceConflictError(error)) {
        conflictAction = 'save'
        conflictTitle = m.resource_conflict_update_route_title({
          name: initialModel ? effectiveModelDisplayName(initialModel) : currentForm.modelId.trim() || m.common_model(),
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

  return {
    guard,
    get saving() {
      return saving
    },
    get writeLocked() {
      return writeLocked
    },
    get saveError() {
      return saveError
    },
    get deleteConfirmOpen() {
      return deleteConfirmOpen
    },
    set deleteConfirmOpen(value: boolean) {
      deleteConfirmOpen = value
    },
    get deleting() {
      return deleting
    },
    get conflictOpen() {
      return conflictOpen
    },
    set conflictOpen(value: boolean) {
      conflictOpen = value
    },
    get conflictTitle() {
      return conflictTitle
    },
    get conflictBlockers() {
      return conflictBlockers
    },
    get conflictRetrying() {
      return conflictRetrying
    },
    acceptDefaults,
    acceptImmediateThinkingMap,
    applyServerGroupThinkingResponse,
    writeThinkingMap,
    saveModel,
    deleteCurrentModel,
    retryConflictAction,
  }
}
