import { sortLogicalModels } from '#lib/logical-model.js'
import { isTextPurpose } from '#lib/worker-text.js'
import { declarationChanges } from './operations.js'
import type {
  BindRouteInput,
  ProviderModelChanges,
  ProviderModelDetail,
  ProviderModelOperation,
  ProviderModelSummary,
  Route,
  RoutePurpose,
} from '#lib/types.js'

export type BindDestinationMode = 'existing' | 'create'

export interface BindConfirmation {
  mode: BindDestinationMode
  routeId: string
  operations?: ProviderModelOperation[]
}

// 声明与绑定是两次独立提交。先记录已保存状态，重试时仅重做绑定。
export async function confirmProviderBind<T>(params: {
  purpose: RoutePurpose
  operations?: ProviderModelOperation[]
  saved?: RoutePurpose[]
  load: () => Promise<Pick<ProviderModelDetail, 'metadata' | 'revision'>>
  update: (changes: ProviderModelChanges, revision: number) => Promise<Pick<ProviderModelDetail, 'route_purposes'>>
  onSaved: (purposes: RoutePurpose[] | undefined) => void
  bind: () => Promise<T>
}): Promise<T | undefined> {
  let purposes = params.saved
  if (!purposes?.length && params.operations) {
    const { metadata, revision } = await params.load()
    const result = await params.update(declarationChanges(params.operations, metadata.modalities), revision)
    purposes = supportedRoutePurposes(result)
    // 空结果仍须刷新模型，但不能锁定声明或跳过下一次保存。
    params.onSaved(purposes.length ? purposes : undefined)
  }
  if (purposes && !purposes.includes(params.purpose)) return undefined
  return params.bind()
}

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
  embedding: 'embedding',
  rerank: 'rerank',
}

// 与 Core 一致：精确 ID 优先，限定名按完整名称折叠 ASCII 大小写，短名只接受唯一尾段。
function fold(id: string): string {
  return id.trim().replace(/[A-Z]/g, (letter) => letter.toLowerCase())
}

export type ResolveModel = (id: string) => string | undefined

export function modelResolver(models: readonly Pick<ProviderModelSummary, 'id'>[]): ResolveModel {
  const exact = new Set<string>()
  const aliases = new Map<string, string | undefined>()
  function index(key: string, id: string) {
    if (key) aliases.set(key, aliases.has(key) ? undefined : id)
  }
  for (const { id } of models) {
    exact.add(id)
    const key = fold(id)
    index(key, id)
    if (key.includes('/')) index(key.slice(key.lastIndexOf('/') + 1), id)
  }
  return (input) => {
    const id = input.trim()
    if (exact.has(id)) return id
    const key = fold(id)
    if (aliases.has(key)) return aliases.get(key)
    if (!key.includes('/')) return undefined
    const candidate = aliases.get(key.slice(key.lastIndexOf('/') + 1))
    return candidate?.includes('/') ? undefined : candidate
  }
}

export function supportedRoutePurposes(model: Pick<ProviderModelSummary, 'route_purposes'>): RoutePurpose[] {
  return Array.isArray(model.route_purposes) ? model.route_purposes.filter((purpose) => !isTextPurpose(purpose)) : []
}

export function needsDeclaration(model: Pick<ProviderModelSummary, 'available' | 'route_purposes'>): boolean {
  return model.available && supportedRoutePurposes(model).length === 0
}

export function routeReferencesProviderModel(
  route: Route,
  providerId: string,
  modelId: string,
  resolve: ResolveModel,
): boolean {
  return route.targets.some(
    (target) =>
      target.backend_kind === 'provider' && target.provider_id === providerId && resolve(target.model) === modelId,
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
  if (!exact || isTextPurpose(exact.purpose)) return undefined
  const purposes = supportedRoutePurposes(model)
  return exact.purpose != null && purposes.includes(exact.purpose) ? exact : undefined
}

/**
 * 未声明用途时先补齐声明。多用途模型在添加时必须二次确认用途；
 * 单用途模型若存在同名但用途冲突的已有路由，也走确认框以避开直接失败。
 */
export function needsBindConfirmation(
  model: Pick<ProviderModelSummary, 'id' | 'route_purposes'>,
  routes: readonly Route[],
): boolean {
  const purposes = supportedRoutePurposes(model)
  if (purposes.length !== 1) return true
  const exact = findExactRouteByModelId(routes, model.id)
  return Boolean(exact && exact.purpose !== purposes[0])
}

export function unusedPurposesForProviderModel(
  model: Pick<ProviderModelSummary, 'id' | 'route_purposes'>,
  routes: readonly Route[],
  providerId: string,
  resolve: ResolveModel,
): RoutePurpose[] {
  const purposes = supportedRoutePurposes(model)
  if (purposes.length <= 1) return []
  const usedPurposes = new Set<RoutePurpose>()
  for (const route of routes) {
    if (route.purpose && routeReferencesProviderModel(route, providerId, model.id, resolve)) {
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
  resolve: ResolveModel,
): boolean {
  return routes.some(
    (route) => route.purpose === purpose && routeReferencesProviderModel(route, providerId, modelId, resolve),
  )
}

export function compatibleRoutesForPurpose(
  routes: readonly Route[],
  providerId: string,
  modelId: string,
  purpose: RoutePurpose,
  resolve: ResolveModel,
): Route[] {
  const suffixCandidate = purposeRouteId(modelId, purpose)
  const candidates = routes.filter(
    (route) => route.purpose === purpose && !routeReferencesProviderModel(route, providerId, modelId, resolve),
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

/** 同名模型被其他用途占用时，优先采用按用途区分的 ID。 */
export function purposeRouteId(modelId: string, purpose: RoutePurpose): string {
  return `${modelId}-${PURPOSE_ROUTE_SUFFIX[purpose]}`
}

/** 从已用名称（含同批计划）中避让冲突，不修改调用方的集合。 */
export function suggestedRouteIdForPurpose(modelId: string, purpose: RoutePurpose, taken: ReadonlySet<string>): string {
  if (!taken.has(modelId)) return modelId
  const base = purposeRouteId(modelId, purpose)
  if (!taken.has(base)) return base
  let counter = 2
  while (taken.has(`${base}-${counter}`)) {
    counter += 1
  }
  return `${base}-${counter}`
}

/** 同名优先；进入用途确认时才考虑用途后缀。调用方提供已按资格过滤的路由索引。 */
export function preferredRouteForPurpose(
  modelId: string,
  purpose: RoutePurpose,
  lookup: (id: string) => Route | undefined,
  confirmPurpose: boolean,
): Route | undefined {
  const exact = lookup(modelId)
  if (exact?.purpose === purpose) return exact
  if (!confirmPurpose && !exact) return undefined
  const fallback = lookup(purposeRouteId(modelId, purpose))
  return fallback?.purpose === purpose ? fallback : undefined
}

export function defaultDestinationForPurpose(
  modelId: string,
  purpose: RoutePurpose,
  routes: readonly Route[],
  providerId: string,
  resolve: ResolveModel,
): Omit<BindSelection, 'purpose'> {
  const compatible = compatibleRoutesForPurpose(routes, providerId, modelId, purpose, resolve)
  const preferredExisting = preferredRouteForPurpose(
    modelId,
    purpose,
    (id) => findExactRouteByModelId(compatible, id),
    true,
  )
  const newRouteId = suggestedRouteIdForPurpose(modelId, purpose, new Set(routes.map((route) => route.model_id)))
  if (preferredExisting) {
    return { mode: 'existing', existingRouteId: preferredExisting.model_id, newRouteId }
  }
  return { mode: 'create', existingRouteId: compatible[0]?.model_id ?? '', newRouteId }
}

export function initialBindSelection(
  model: Pick<ProviderModelSummary, 'id' | 'route_purposes'>,
  routes: readonly Route[],
  providerId: string,
  resolve: ResolveModel,
  preferredPurpose?: RoutePurpose,
  current?: BindSelection,
): BindSelection | null {
  const purposes = supportedRoutePurposes(model)
  if (purposes.length === 0) return null
  if (current && purposes.includes(current.purpose)) return current

  let purpose: RoutePurpose
  if (preferredPurpose && purposes.includes(preferredPurpose)) {
    purpose = preferredPurpose
  } else {
    const exact = findExactRouteByModelId(routes, model.id)
    const exactUsable =
      exact?.purpose != null &&
      purposes.includes(exact.purpose) &&
      !routeReferencesProviderModel(exact, providerId, model.id, resolve)
    if (exactUsable && exact.purpose) {
      purpose = exact.purpose
    } else {
      const unused = unusedPurposesForProviderModel(model, routes, providerId, resolve)
      purpose = unused[0] ?? purposes[0]
    }
  }

  return { purpose, ...defaultDestinationForPurpose(model.id, purpose, routes, providerId, resolve) }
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
