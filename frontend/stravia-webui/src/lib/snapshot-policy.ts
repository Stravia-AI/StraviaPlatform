import type { QueryClient, QueryKey } from '@tanstack/svelte-query'
import { hasKeyBalances } from '#lib/account-response.js'
import { resourceWrites } from '#lib/resource-writes.js'

// 仅声明锁标识与主快照不一一对应的资源；其他资源直接使用查询键。
const lists = new Set(['providers', 'workers', 'worker-hub-credentials', 'currency', 'user-spend'])
function primary(scope: string, id: string) {
  return !id || lists.has(scope) ? [scope] : [scope, id]
}

export function verifyingWrites(client: QueryClient, scope: string) {
  return resourceWrites(client, scope).verifying
}

export function verifySnapshot(client: QueryClient, scope: string, id: string, others: QueryKey[] = []) {
  const key = primary(scope, id)
  return resourceWrites(client, scope).verify(id, {
    key,
    others,
    accept: scope === 'currency' ? (queryKey, data) => queryKey[0] !== 'api-keys' || hasKeyBalances(data) : undefined,
    missing:
      scope === 'worker'
        ? (error) => {
            if (!error || typeof error !== 'object' || !('status' in error) || error.status !== 404) return
            return () => {
              client.setQueryData(key, null)
              void client.invalidateQueries({ queryKey: ['workers'], exact: true })
            }
          }
        : undefined,
  })
}

export function snapshotWriter(
  client: QueryClient,
  scope: string,
  options: { detached?: boolean | 'failure'; others?: QueryKey[]; always?: boolean } = {},
) {
  const group = resourceWrites(client, scope)
  const verify = (id = '') => verifySnapshot(client, scope, id, options.others)
  return {
    locked: group.locked,
    writing: group.writing,
    verifying: group.verifying,
    failure: group.failure,
    verify,
    save<T>(id: string, action: () => Promise<T>, onVerify?: () => void) {
      return group.write(id, action, {
        publish: primary(scope, id),
        refresh: () => verify(id),
        rebase: true,
        detached: options.detached,
        always: options.always,
        rememberFailure: true,
        onVerify,
      })
    },
  }
}
