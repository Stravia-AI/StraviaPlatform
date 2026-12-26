import type { QueryClient, QueryKey, QueryObserverResult } from '@tanstack/svelte-query'

/** 重连仅恢复 fetching，失效标记要等成功回读才清除。普通后台轮询不锁编辑器。 */
export function projectSnapshotStale(client: QueryClient, queryKey: QueryKey, query: QueryObserverResult): boolean {
  return (
    query.isRefetchError ||
    query.isPaused ||
    (query.isFetching && client.getQueryState(queryKey)?.isInvalidated === true)
  )
}

type ProjectChange = { action: 'create' } | { action: 'delete' | 'update' | 'reset'; id: string }

/** 写入完成后只刷新读取端；不重试原请求，尤其不能再次清零消费。 */
export async function recoverCommittedProject(
  error: unknown,
  client: QueryClient,
  target: ProjectChange,
  onCommitted: () => void,
): Promise<'uncommitted' | 'refreshed' | 'stale'> {
  if (!isCommitted(error)) {
    return 'uncommitted'
  }
  onCommitted()
  return refreshProject(client, target)
}

export async function refreshProject(client: QueryClient, target: ProjectChange): Promise<'refreshed' | 'stale'> {
  const keys: QueryKey[] = [['projects']]
  if (target.action !== 'create') {
    const queryKey = ['project', target.id]
    if (target.action === 'delete') client.removeQueries({ queryKey })
    else keys.push(queryKey)
    if (target.action === 'update') keys.push(['project-models', target.id])
  }
  return refreshSnapshots(client, keys)
}

export function isCommitted(error: unknown): boolean {
  return !!error && typeof error === 'object' && 'commit_state' in error && error.commit_state === 'committed'
}

/** 只刷新读取端。即使某个读取失败，也必须让其余受影响的快照失效。 */
export async function refreshSnapshots(client: QueryClient, keys: QueryKey[]): Promise<'refreshed' | 'stale'> {
  const invalidate = async (queryKey: QueryKey) => {
    const active = client.getQueryCache().findAll({ queryKey, type: 'active' })
    const revisions = active.map((query) => query.state.dataUpdateCount)
    await client.invalidateQueries({ queryKey }, { throwOnError: true })
    // paused 也会正常 resolve；只有活跃查询真正收到新结果才算刷新成功。
    return active.every(({ state }, index) => state.status === 'success' && state.dataUpdateCount > revisions[index])
  }
  const results = await Promise.allSettled(keys.map(invalidate))
  return results.some((result) => result.status === 'rejected' || !result.value) ? 'stale' : 'refreshed'
}
