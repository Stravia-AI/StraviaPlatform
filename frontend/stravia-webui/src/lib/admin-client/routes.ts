import type * as Admin from '#lib/generated/admin/types.gen.js'
import { isCommitted, refreshSnapshots, verifyUncertain } from '#lib/resource-writes.js'
import type { QueryClient, QueryKey } from '@tanstack/svelte-query'
import { adminSdk } from '#lib/admin-sdk.js'
import {
  routeList,
  routeCreate,
  routeGet,
  routeTargetStatuses,
  routeBind,
  routeBindBatch,
  routeUnbind,
  routeUpdate,
  routeDelete,
  routeResetTargetThinking,
  routeRegenerateTargetThinking,
  routeResetGroupThinking,
  routeRegenerateGroupThinking,
  type NewRoute,
  type RoutePatch,
} from '#lib/generated/admin/index.js'
import type {
  BindRouteInput,
  CreateRoute,
  Route,
  TargetGroupThinkingRegenerateInput,
  TargetGroupThinkingResetInput,
  TargetRuntimeStatus,
  UnbindRouteInput,
  UpdateRoute,
  ThinkingLevel,
} from '#lib/types.js'

import { platformLlmQueryKey } from '#lib/admin-client/system.js'

// 页面要求完整的分层计价，SDK 仍将 tiers 标记为可选。
function routeView(value: Admin.ManagedRoute): Route {
  return value as Route
}

export const models = {
  list: async () => (await routeList(adminSdk)).data.data.items as Route[],
  get: async (route_id: string, signal?: AbortSignal) =>
    routeView((await routeGet({ ...adminSdk, path: { route_id }, signal })).data.data),
  create: async (body: CreateRoute) =>
    routeView((await routeCreate({ ...adminSdk, body: body as NewRoute })).data.data),
  bind: async (body: BindRouteInput) => routeView((await routeBind({ ...adminSdk, body })).data.data),
  bindBatch: async (items: BindRouteInput[]) => {
    await routeBindBatch({ ...adminSdk, body: { items } })
  },
  unbind: async (body: UnbindRouteInput) => (await routeUnbind({ ...adminSdk, body })).data.data as Route | null,
  update: async (route_id: string, body: UpdateRoute) =>
    routeView((await routeUpdate({ ...adminSdk, path: { route_id }, body: body as RoutePatch })).data.data),
  delete: async (route_id: string) => {
    await routeDelete({ ...adminSdk, path: { route_id } })
  },
  resetThinkingMapping: async (route_id: string, target_id: string, level: ThinkingLevel) =>
    routeView(
      (await routeResetTargetThinking({ ...adminSdk, path: { route_id, target_id }, body: { level } })).data.data,
    ),
  regenerateThinkingMap: async (route_id: string, target_id: string) =>
    routeView((await routeRegenerateTargetThinking({ ...adminSdk, path: { route_id, target_id } })).data.data),
  resetGroupThinkingMapping: async (route_id: string, body: TargetGroupThinkingResetInput) =>
    routeView((await routeResetGroupThinking({ ...adminSdk, path: { route_id }, body })).data.data),
  regenerateGroupThinkingMap: async (route_id: string, body: TargetGroupThinkingRegenerateInput) =>
    routeView((await routeRegenerateGroupThinking({ ...adminSdk, path: { route_id }, body })).data.data),
  targetStatuses: async (route_id: string): Promise<TargetRuntimeStatus[]> =>
    (await routeTargetStatuses({ ...adminSdk, path: { route_id } })).data.data.items,
}

const routeCatalogKeys = [
  ['models'],
  ['project-models'],
  ['media-generation-eligible-routes'],
  ['media-generation-config'],
  ['project-effective-config'],
  ['web-search-external-routes'],
  platformLlmQueryKey,
]

export async function invalidateRouteCatalogs(client: QueryClient, options?: { throwOnError: boolean }) {
  const result = await refreshSnapshots(client, routeCatalogKeys)
  if (options?.throwOnError && result === 'stale') throw new Error('Route refresh failed')
}

/** 只捕获写入阶段的已提交错误，读取失败不能重放写入。 */
export async function commitRoute<T>(
  client: QueryClient,
  write: () => Promise<T>,
  keys: QueryKey[] = [],
  advance?: () => void,
) {
  let value: T | undefined
  let committed = false
  try {
    value = await write()
  } catch (error) {
    if (!isCommitted(error)) {
      await verifyUncertain(client, error, [...routeCatalogKeys, ...keys])
      throw error
    }
    committed = true
  }
  advance?.()
  const result = await refreshSnapshots(client, [...routeCatalogKeys, ...keys])
  return { value, committed, warning: result === 'stale' ? 'stale' : committed ? 'committed' : undefined }
}

export const routeListWriteKey = ['route-list-write'] as const

/** 失效本身不会取消未挂载的请求；先取消再标记，防止迟到的响应清除失效状态。 */
export async function discardRouteSnapshot(client: QueryClient, id: string) {
  const queryKey = ['models', id]
  await client.cancelQueries({ queryKey })
  await client.invalidateQueries({ queryKey, refetchType: 'none' })
}

/** 即时映射已提交，回读失败也不能让旧详情或列表继续作为可写快照。 */
export async function rereadCommittedRoute(client: QueryClient, id: string): Promise<Route> {
  await discardRouteSnapshot(client, id)
  void client.invalidateQueries({ queryKey: ['models'], exact: true })
  return models.get(id)
}
