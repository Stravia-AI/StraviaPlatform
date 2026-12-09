import { sortLogicalModels } from '#lib/logical-model.js'
import type { BindRouteInput, ProviderModelSummary, Route, RoutePurpose } from '#lib/types.js'

export type BindDestinationMode = 'existing' | 'create'

export interface BindSelection {
  purpose: RoutePurpose
  mode: BindDestinationMode
  existingRouteId: string
  newRouteId: string
}

const PURPOSE_ROUTE_SUFFIX: Record<RoutePurpose, string> = {
  inference: 'inference',
  image_generation: 'image',
  web_search: 'web-search',
  audio_speech: 'speech',
  audio_transcription: 'transcription',
}

function modelMatchKey(modelId: string): string {
  const trimmed = modelId.trim()
  const slash = trimmed.lastIndexOf('/')
  return (slash >= 0 ? trimmed.slice(slash + 1) : trimmed).toLowerCase()
}

export function supportedRoutePurposes(model: Pick<ProviderModelSummary, 'route_purposes'>): RoutePurpose[] {
  return Array.isArray(model.route_purposes) ? model.route_purposes : []
}

export function routeReferencesProviderModel(route: Route, providerId: string, modelId: string): boolean {
  const key = modelMatchKey(modelId)
  return route.targets.some(
    (target) =>
      target.backend_kind === 'provider' &&
      target.provider_id === providerId &&
      (target.model === modelId || (key !== '' && modelMatchKey(target.model) === key)),
  )
}

export function findExactRouteByModelId(routes: readonly Route[], modelId: string): Route | undefined {
  return routes.find((route) => route.model_id === modelId)
}

export function findCompatibleMatchingRoute(
  model: Pick<ProviderModelSummary, 'id' | 'route_purposes'>,
  routes: readonly Route[],
): Route | undefined {
  const exact = findExactRouteByModelId(routes, model.id)
  if (!exact) return undefined
  const purposes = supportedRoutePurposes(model)
  if (purposes.length === 0) return exact
  return exact.purpose != null && purposes.includes(exact.purpose) ? exact : undefined
}

/**
 * 多用途模型（如同时支持对话推理与联网搜索/图像生成的 GPT 模型）在添加时必须二次确认用途；
 * 单用途模型若存在同名但用途冲突的已有路由，也走确认框以避开直接失败。
 */
export function needsBindConfirmation(
  model: Pick<ProviderModelSummary, 'id' | 'route_purposes'>,
  routes: readonly Route[],
): boolean {
  const purposes = supportedRoutePurposes(model)
  if (purposes.length > 1) return true
  if (purposes.length === 1) {
    const exact = findExactRouteByModelId(routes, model.id)
    if (exact && exact.purpose !== purposes[0]) return true
  }
  return false
}

export function unusedPurposesForProviderModel(
  model: Pick<ProviderModelSummary, 'id' | 'route_purposes'>,
  routes: readonly Route[],
  providerId: string,
): RoutePurpose[] {
  const purposes = supportedRoutePurposes(model)
  if (purposes.length <= 1) return []
  const usedPurposes = new Set<RoutePurpose>()
  for (const route of routes) {
    if (route.purpose && routeReferencesProviderModel(route, providerId, model.id)) {
      usedPurposes.add(route.purpose)
    }
  }
  return purposes.filter((purpose) => !usedPurposes.has(purpose))
}

export function purposeUsedByProviderModel(
  routes: readonly Route[],
  providerId: string,
  modelId: string,
  purpose: RoutePurpose,
): boolean {
  return routes.some((route) => route.purpose === purpose && routeReferencesProviderModel(route, providerId, modelId))
}

export function compatibleRoutesForPurpose(
  routes: readonly Route[],
  providerId: string,
  modelId: string,
  purpose: RoutePurpose,
): Route[] {
  const suffixCandidate = `${modelId}-${PURPOSE_ROUTE_SUFFIX[purpose]}`
  const candidates = routes.filter(
    (route) => route.purpose === purpose && !routeReferencesProviderModel(route, providerId, modelId),
  )
  return sortLogicalModels(candidates).sort((left, right) => {
    const rank = (route: Route): number => {
      if (route.model_id === modelId) return 0
      if (route.model_id === suffixCandidate) return 1
      return 2
    }
    return rank(left) - rank(right)
  })
}

export function suggestedRouteIdForPurpose(modelId: string, purpose: RoutePurpose, routes: readonly Route[]): string {
  const taken = new Set(routes.map((route) => route.model_id))
  if (!taken.has(modelId)) return modelId
  const base = `${modelId}-${PURPOSE_ROUTE_SUFFIX[purpose]}`
  if (!taken.has(base)) return base
  let counter = 2
  while (taken.has(`${base}-${counter}`)) {
    counter += 1
  }
  return `${base}-${counter}`
}

export function defaultDestinationForPurpose(
  modelId: string,
  purpose: RoutePurpose,
  routes: readonly Route[],
  providerId: string,
): Omit<BindSelection, 'purpose'> {
  const compatible = compatibleRoutesForPurpose(routes, providerId, modelId, purpose)
  const suffixCandidate = `${modelId}-${PURPOSE_ROUTE_SUFFIX[purpose]}`
  const preferredExisting = compatible.find((route) => route.model_id === modelId || route.model_id === suffixCandidate)
  const newRouteId = suggestedRouteIdForPurpose(modelId, purpose, routes)
  if (preferredExisting) {
    return { mode: 'existing', existingRouteId: preferredExisting.model_id, newRouteId }
  }
  return { mode: 'create', existingRouteId: compatible[0]?.model_id ?? '', newRouteId }
}

export function initialBindSelection(
  model: Pick<ProviderModelSummary, 'id' | 'route_purposes'>,
  routes: readonly Route[],
  providerId: string,
  preferredPurpose?: RoutePurpose,
): BindSelection | null {
  const purposes = supportedRoutePurposes(model)
  if (purposes.length === 0) return null

  let purpose: RoutePurpose
  if (preferredPurpose && purposes.includes(preferredPurpose)) {
    purpose = preferredPurpose
  } else {
    const exact = findExactRouteByModelId(routes, model.id)
    const exactUsable =
      exact?.purpose != null &&
      purposes.includes(exact.purpose) &&
      !routeReferencesProviderModel(exact, providerId, model.id)
    if (exactUsable && exact.purpose) {
      purpose = exact.purpose
    } else {
      const unused = unusedPurposesForProviderModel(model, routes, providerId)
      purpose = unused[0] ?? purposes[0]
    }
  }

  return { purpose, ...defaultDestinationForPurpose(model.id, purpose, routes, providerId) }
}

export function buildProviderBindInput(params: {
  providerId: string
  modelId: string
  purpose: RoutePurpose
  mode: BindDestinationMode
  existingRouteId: string
  newRouteId: string
}): BindRouteInput {
  const targetRouteId = (params.mode === 'existing' ? params.existingRouteId : params.newRouteId).trim()
  return {
    backend_kind: 'provider',
    ...(targetRouteId && targetRouteId !== params.modelId ? { route_id: targetRouteId } : {}),
    purpose: params.purpose,
    provider_id: params.providerId,
    model: params.modelId,
  }
}
