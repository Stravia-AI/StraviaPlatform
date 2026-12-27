import { createMutation, hashKey, useQueryClient, type QueryKey } from '@tanstack/svelte-query'
import { snapshotWriter } from '#lib/snapshot-policy.js'

/** 同一查询键串行提交。轮到当前写入时才检查跨挂载核验锁并读取最新快照。 */
export function createSnapshotWriter<T>(key: () => QueryKey, options: { detached?: boolean } = {}) {
  type Write = (current: T | undefined) => Promise<T>
  const client = useQueryClient()
  const mutation = createMutation(() => {
    const queryKey = key()
    const [scope, id = ''] = queryKey
    if (typeof scope !== 'string' || typeof id !== 'string' || queryKey.length > 2)
      throw new TypeError('Expected a snapshot scope and optional resource ID')
    const writer = snapshotWriter(client, scope, options)
    return {
      mutationKey: queryKey,
      scope: { id: hashKey(queryKey) },
      networkMode: 'always' as const,
      mutationFn: (write: Write) => writer.save(id, () => write(client.getQueryData<T>(queryKey))),
    }
  })
  return (write: Write) => mutation.mutateAsync(write)
}
