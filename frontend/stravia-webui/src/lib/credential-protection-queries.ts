import { resourceWrites } from '#lib/resource-writes.js'
import { infiniteQueryOptions, type QueryClient, type QueryFunctionContext } from '@tanstack/svelte-query'

import { admin } from '#lib/admin-client.js'
import { HIT_REUSE_PAGE_SIZE } from '#lib/credential-hit-records.js'

export const CUSTOM_CREDENTIAL_RULES_KEY = ['credential-protection-custom-rules']
export const CREDENTIAL_RULES_KEY = ['credential-protection-rules']

// 每个管理缓存独立；创建、单规则与内置全集的锁均跨页面挂载保留。
export function ruleWrites(client: QueryClient) {
  const group = resourceWrites(client, 'credential-rules')
  return {
    pending: group.pending,
    write(id: string, action: () => Promise<unknown>, verified?: (ok: boolean) => void) {
      const key = id === 'builtin' ? CREDENTIAL_RULES_KEY : CUSTOM_CREDENTIAL_RULES_KEY
      return group.write(id, action, {
        always: true,
        detached: true,
        refresh: async (saved) => {
          const result = await group.verify(id, { key, inactive: true })
          if (saved) verified?.(result === 'refreshed')
        },
      })
    },
  }
}

/** 凭据保护页与请求记录里的命中高亮共用同一份缓存。 */
export const credentialRulesQuery = (enabled = true) => ({
  queryKey: CREDENTIAL_RULES_KEY,
  queryFn: ({ signal }: QueryFunctionContext) => admin.credentialProtection.rules(signal),
  retry: false,
  enabled,
})

export const customCredentialRulesQuery = (enabled = true) => ({
  queryKey: CUSTOM_CREDENTIAL_RULES_KEY,
  queryFn: ({ signal }: QueryFunctionContext) => admin.credentialProtection.customRules.list(signal),
  retry: false,
  enabled,
})

/** 仅缓存遮罩。明文由侧栏单次请求，绝不交给 QueryClient。 */
export const credentialHitDetailQuery = (recordId: string | null, index: number, enabled: boolean) => ({
  queryKey: ['credential-protection-hit-detail', recordId, index, 'masked'],
  queryFn: ({ signal }: QueryFunctionContext) => {
    if (recordId === null) throw new Error('Hit detail requested without a record')
    return admin.credentialProtection.hit(recordId, index, {}, signal)
  },
  enabled: enabled && recordId !== null,
  retry: false,
})

/** 后续复用与当前选中的命中下标无关；首次展开时才取第一页，之后按游标追加并保留已加载页。 */
export const credentialHitReusesQuery = (recordId: string | null, enabled: boolean) =>
  infiniteQueryOptions({
    queryKey: ['credential-protection-hit-reuses', recordId],
    queryFn: ({ pageParam, signal }) => {
      if (recordId === null) throw new Error('Reuse history requested without a record')
      return admin.credentialProtection.reuses(recordId, { cursor: pageParam, limit: HIT_REUSE_PAGE_SIZE }, signal)
    },
    initialPageParam: undefined as string | undefined,
    getNextPageParam: (lastPage) => lastPage.next_cursor ?? undefined,
    enabled: enabled && recordId !== null,
    retry: false,
  })
