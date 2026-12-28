import { needsVerification, resourceWrites } from '#lib/resource-writes.js'
import { verifySnapshot, verifyingWrites } from '#lib/snapshot-policy.js'
import type { QueryClient, QueryKey } from '@tanstack/svelte-query'

import { workers } from './workers.js'
type WorkerWriteScope =
  'worker-downloads' | 'worker-models' | 'worker-components' | 'worker-download-settings' | 'worker-hub-credentials'

// 操作中与待核实分开，避免旧 GET 或切页后另一个编辑器提前解锁。
// 在组件初始化时取得两个集合。在 $derived 内首次创建 SvelteSet 会漏订阅第一次写入。
export function workerWriteGuard(client: QueryClient, scope: WorkerWriteScope) {
  return resourceWrites(client, scope).locked
}
export async function runWorkerWrite(
  client: QueryClient,
  scope: WorkerWriteScope,
  id: string,
  write: () => Promise<unknown>,
): Promise<'stale' | 'refreshed' | undefined> {
  const group = resourceWrites(client, scope)
  if (group.locked(id)) return
  let result: 'stale' | 'refreshed' | undefined
  await group.write(id, write, {
    always: true,
    refresh: async () => {
      result = await verifySnapshot(client, scope, id)
    },
  })
  return result
}

// 复用切换核实锁；凭据操作还需核实登记令牌清单。SSE 写缓存不能解除锁。
export async function verifyWorkerFailure(client: QueryClient, error: unknown, id?: string, operation?: 'rotation') {
  if (!needsVerification(error)) return
  if (operation === 'rotation' && id) {
    await refreshRotatedCredential(client, id)
    return
  }
  await verifySnapshot(
    client,
    'workers',
    id ?? '',
    id
      ? [
          ['worker', id],
          ['worker-enrollment-tokens', id],
        ]
      : [],
  )
}

// 轮换已成功或结果不明；核实用的 GET 即使返回 commit_state=none 也不能改变写入结果。
export async function refreshRotatedCredential(client: QueryClient, id: string) {
  // 详情是轮换的主快照，不是列表的临时附属查询。卸载、缓存回收均不能代替真实 GET。
  await Promise.all([
    verifySnapshot(client, 'worker', id),
    client.invalidateQueries({ queryKey: ['workers'], exact: true }),
  ])
  return !workerSwitchPending(client, id)
}

// 写入期间的普通轮询不能被当作写后核实。请求完成后再交给快照锁。
// 全局槽位写入与单节点轮换分开；不指定节点时只用于展示汇总核实入口。
export function workerSlotPending(client: QueryClient) {
  return resourceWrites(client, 'workers').pending.size > 0
}
// 在组件初始化阶段取得两个集合，避免在条件渲染中首次创建时漏订阅第一次写入。
export function workerSwitchGuard(client: QueryClient) {
  const slots = resourceWrites(client, 'workers').pending
  const details = verifyingWrites(client, 'worker')
  return (target?: string | readonly string[]) => {
    if (slots.size > 0) return true
    if (target === undefined) return details.size > 0
    return typeof target === 'string' ? details.has(target) : target.some((id) => details.has(id))
  }
}

export function workerSwitchPending(client: QueryClient, target?: string | readonly string[]) {
  return workerSwitchGuard(client)(target)
}

export function workerDetailQueryOptions(workerId: string) {
  return {
    queryKey: ['worker', workerId] as const,
    queryFn: ({ queryKey: [, id], signal }: { queryKey: readonly ['worker', string]; signal: AbortSignal }) =>
      workers.get(id, signal),
  }
}

// 核实锁比查询缓存长寿。始终按待核实 ID 发起真实读取，不能复用当前页面路由参数。
async function verifyPendingDetail(client: QueryClient, id: string) {
  try {
    await client.fetchQuery({ ...workerDetailQueryOptions(id), staleTime: 0, retry: false })
  } catch {
    // QueryCache 已处理 404；其他失败保留锁，由核实入口提示用户稍后重试。
    return
  }
}

export async function refreshWorkerSwitch(client: QueryClient, workerIds?: readonly string[]) {
  const details = verifyingWrites(client, 'worker')
  const reads: Promise<void>[] = []
  for (const id of details) {
    if (workerIds === undefined || workerIds.includes(id)) reads.push(verifyPendingDetail(client, id))
  }
  reads.push(resourceWrites(client, 'workers').refetch())
  await Promise.all(reads)
}

type WorkerSlotIntent = { kind: 'release' } | { kind: 'switch'; target: string; signal?: AbortSignal }

export async function changeWorkerSlot(client: QueryClient, current: string, intent: WorkerSlotIntent) {
  const blocked = () =>
    workerSwitchPending(client, current) || (intent.kind === 'switch' && workerSwitchPending(client, intent.target))
  if (blocked()) return 'stale'
  const details: QueryKey[] = [['worker', current]]
  if (intent.kind === 'switch') details.push(['worker', intent.target])
  try {
    await resourceWrites(client, 'workers').write<unknown>(
      current,
      () =>
        intent.kind === 'release'
          ? workers.disable(current)
          : workers.switchRemote(current, intent.target, intent.signal),
      { always: intent.kind === 'switch', refresh: () => verifySnapshot(client, 'workers', current, details) },
    )
  } catch (error) {
    if (!needsVerification(error)) throw error
    return blocked() ? 'stale' : 'verify'
  }
  if (intent.kind === 'release') return 'released'
  return blocked() ? 'stale' : 'switched'
}
