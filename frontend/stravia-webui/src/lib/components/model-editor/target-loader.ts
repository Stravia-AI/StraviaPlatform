import { admin } from '#lib/admin-client.js'
import { backendErrorDetail, localizeBackendErrorMessage } from '#lib/backend-error.js'
import * as m from '#lib/paraglide/messages.js'
import type { RoutePurpose, ThinkingLevelMapping } from '#lib/types.js'
import { mergeThinkingDefaults, type RouteTargetForm } from '../route-targets-form.js'

export class LocalizedTargetError extends Error {
  static refreshFailed(cause?: unknown) {
    return new LocalizedTargetError(m.operation_refresh_failed(), cause)
  }
  constructor(
    readonly localizedMessage: string,
    cause: unknown,
  ) {
    super(localizedMessage, { cause })
  }
}

export function localizeTargetError(error: unknown, fallback?: string) {
  const localized = error instanceof LocalizedTargetError
  return {
    summary: localized ? error.localizedMessage : localizeBackendErrorMessage(error, undefined, fallback),
    rawDetail: backendErrorDetail(localized ? error.cause : error),
  }
}

/** Load or supersede one draft's inventory/details. False denotes failure or supersession; current errors stay on the draft. */
export interface TargetLoader {
  load: (target: RouteTargetForm, stage?: 'inventory' | 'details') => Promise<boolean>
  cancel: (target: RouteTargetForm) => void
}

/** A route owns a loader. Each draft object (including each reopened sheet) owns one request chain. */
export function createTargetLoader(
  purpose: () => RoutePurpose | null,
  acceptDefaults: (target: RouteTargetForm, defaults: ThinkingLevelMapping[]) => void,
): TargetLoader {
  const requests = new WeakMap<RouteTargetForm, symbol>()

  function cancel(target: RouteTargetForm) {
    requests.delete(target)
    target.loading = false
    target.loadError = ''
    target.loadErrorCause = undefined
  }

  async function load(target: RouteTargetForm, stage: 'inventory' | 'details' = 'inventory'): Promise<boolean> {
    cancel(target)
    const { providerId, workerId, backendKind, model, engineId, thinkingLevelMap } = target
    if (backendKind === 'worker' ? !workerId : !providerId) return false
    const request = Symbol()
    requests.set(target, request)
    const current = () =>
      requests.get(target) === request &&
      target.backendKind === backendKind &&
      target.providerId === providerId &&
      target.workerId === workerId &&
      target.engineId === engineId &&
      target.model === model
    target.loading = true
    try {
      if (backendKind === 'worker') {
        const items = await admin.workers.models.list(workerId)
        if (!current()) return false
        target.workerInventory = items
        const name = items.find((item) => item.engine_id === engineId && item.model_id === model)?.display_name?.trim()
        if (name) target.modelName = name
        return true
      }
      if (stage === 'inventory') {
        const { models } = await admin.providers.models(providerId)
        if (!current()) return false
        if (!Array.isArray(models)) {
          target.loadError = m.providers_connection_check_reason_invalid_response()
          return false
        }
        target.inventory = models
        if (!model) return true
        const summary = models.find((item) => item.id === model)
        target.custom = !summary
        if (!summary) return true
        const name = summary.name?.trim()
        if (name) target.modelName = name
        if (target.persisted || thinkingLevelMap.length > 0) return true
        stage = 'details'
      }
      if (!model || purpose() !== 'inference') return true
      const detail = await admin.providers.model(providerId, model)
      if (!current()) return false
      // Replacing the array adopts a group config. In-place edits instead own just the edited levels.
      if (purpose() === 'inference' && target.thinkingLevelMap === thinkingLevelMap) {
        const defaults = detail.thinking_level_map ?? []
        target.thinkingLevelMap = mergeThinkingDefaults(thinkingLevelMap, defaults)
        acceptDefaults(target, defaults)
      }
      return true
    } catch (error) {
      if (!current()) return false
      const message = localizeBackendErrorMessage(error)
      if (backendKind === 'worker') target.loadError = m.model_editor_worker_models_load_failed({ error: message })
      else if (stage === 'inventory') target.loadError = message
      else if (purpose() === 'inference' && target.thinkingLevelMap === thinkingLevelMap) {
        target.loadError = m.model_editor_model_details_load_failed({ error: message })
      }
      if (target.loadError) target.loadErrorCause = error
      return false
    } finally {
      if (current()) {
        requests.delete(target)
        target.loading = false
      }
    }
  }

  return { load, cancel }
}
