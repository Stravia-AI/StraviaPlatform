import { isCommitted, refreshSnapshots, verifyUncertain } from '#lib/resource-writes.js'
import type { QueryClient, QueryKey } from '@tanstack/svelte-query'

type ProjectChange = { action: 'create' } | { action: 'delete' | 'update' | 'reset'; id: string }

/** 写入完成后只刷新读取端；不重试原请求，尤其不能再次清零消费。 */
export async function recoverCommittedProject(
  error: unknown,
  client: QueryClient,
  target: ProjectChange,
  onCommitted: () => void,
): Promise<'uncommitted' | 'refreshed' | 'stale'> {
  if (!isCommitted(error)) {
    await verifyUncertain(client, error, projectKeys(target))
    return 'uncommitted'
  }
  onCommitted()
  return refreshProject(client, target)
}

function projectKeys(target: ProjectChange) {
  const keys: QueryKey[] = [['projects']]
  if (target.action !== 'create') {
    keys.push(['project', target.id])
    if (target.action === 'update') keys.push(['project-models', target.id])
  }
  return keys
}

export async function refreshProject(client: QueryClient, target: ProjectChange): Promise<'refreshed' | 'stale'> {
  if (target.action === 'delete') {
    client.removeQueries({ queryKey: ['project', target.id] })
    return refreshSnapshots(client, [['projects']])
  }
  return refreshSnapshots(client, projectKeys(target))
}
