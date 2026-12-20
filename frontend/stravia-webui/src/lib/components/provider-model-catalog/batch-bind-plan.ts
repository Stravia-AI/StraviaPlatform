import { priorityLanes, targetGroupProviderType, type RouteTargetLane } from '../route-targets-form.js'
import type { BindRouteInput, Provider, ProviderModelSummary, Route, RoutePurpose, Target } from '#lib/types.js'
import {
  buildProviderBindInput,
  modelMatchKey,
  preferredRouteForPurpose,
  routeReferencesProviderModel,
  suggestedRouteIdForPurpose,
  supportedRoutePurposes,
} from './bind-plan.js'

/** 每个已提交目标对应一个结果；失败文案不参与成功判定。 */
export type BatchBindResult = { ok: true } | { ok: false; error: string }

/** 一项独立的绑定。别名路由和不同用途分别确认，避免隐式批量创建或覆盖。 */
export interface BatchBindRow {
  key: string
  providerId: string
  model: ProviderModelSummary
  route: Route | null
  routeId: string
  purpose: RoutePurpose
  sameProvider: boolean
  lanes: RouteTargetLane<Target>[]
}

/** 以打开对话框时的清单生成计划；不改写已绑定目标（包括停用目标）。 */
export function batchBindRows(
  provider: Provider,
  providers: readonly Provider[],
  models: readonly ProviderModelSummary[],
  routes: readonly Route[],
): BatchBindRow[] {
  const type = targetGroupProviderType(provider)
  const peers = new Set(
    providers.filter((p) => p.id !== provider.id && targetGroupProviderType(p) === type).map((p) => p.id),
  )
  const byId = new Map(routes.map((route) => [route.model_id, route]))
  const taken = new Set(byId.keys())
  const used = new Map<string, Set<RoutePurpose>>()
  const peerRoutes = new Map<string, Set<Route>>()
  for (const route of routes) {
    if (!route.purpose) continue
    for (const target of route.targets) {
      if (target.backend_kind !== 'provider') continue
      if (target.provider_id === provider.id) {
        const key = modelMatchKey(target.model)
        const purposes = used.get(key) ?? new Set<RoutePurpose>()
        purposes.add(route.purpose)
        used.set(key, purposes)
      } else if (target.enabled && peers.has(target.provider_id)) {
        const matches = peerRoutes.get(target.model) ?? new Set<Route>()
        matches.add(route)
        peerRoutes.set(target.model, matches)
      }
    }
  }
  const rows: BatchBindRow[] = []
  const planned = new Set<string>()
  const lookup = byId.get.bind(byId)
  for (const model of models) {
    if (!model.available) continue
    const purposes = supportedRoutePurposes(model)
    const modelKey = modelMatchKey(model.id)
    for (const purpose of purposes) {
      const matches = Array.from(peerRoutes.get(model.id) ?? []).filter(
        (route) => route.purpose === purpose && !routeReferencesProviderModel(route, provider.id, model.id),
      )
      const sameProvider = matches.length > 0
      if (!sameProvider) {
        if (used.get(modelKey)?.has(purpose)) continue
        const preferred = preferredRouteForPurpose(model.id, purpose, lookup, purposes.length > 1)
        if (preferred) matches.push(preferred)
      }
      for (const route of matches.length ? matches : [null]) {
        const routeId = route?.model_id ?? suggestedRouteIdForPurpose(model.id, purpose, taken)
        const key = JSON.stringify([routeId, modelKey])
        if (planned.has(key)) continue
        planned.add(key)
        taken.add(routeId)
        rows.push({
          key,
          providerId: provider.id,
          model,
          purpose,
          route,
          routeId,
          sameProvider,
          lanes: route ? priorityLanes(route.targets) : [],
        })
      }
    }
  }
  return rows
}

/** 已有路由必须显式传 route_id，否则 OneClick 会忽略所选层级。 */
export function batchBindInput(row: BatchBindRow, priority = row.lanes[0]?.priority): BindRouteInput {
  const input = buildProviderBindInput({
    providerId: row.providerId,
    modelId: row.model.id,
    purpose: row.purpose,
    mode: row.route ? 'existing' : 'create',
    existingRouteId: row.routeId,
    newRouteId: row.routeId,
  })
  return row.route ? { ...input, route_id: row.routeId, priority } : input
}
