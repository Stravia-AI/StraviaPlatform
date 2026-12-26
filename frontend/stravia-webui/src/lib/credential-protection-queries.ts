import { SvelteMap } from 'svelte/reactivity'
import { infiniteQueryOptions, type QueryClient, type QueryFunctionContext } from '@tanstack/svelte-query'

import { admin } from '#lib/admin-client.js'
import { HIT_REUSE_PAGE_SIZE } from '#lib/credential-hit-records.js'

export const CUSTOM_CREDENTIAL_RULES_KEY = ['credential-protection-custom-rules']
export const CREDENTIAL_RULES_KEY = ['credential-protection-rules']

// 每个管理缓存独立；创建、单规则与内置全集的锁均跨页面挂载保留。
class RuleWrites {
  readonly pending = new SvelteMap<string, 'writing' | 'refresh'>()
  constructor(private readonly client: QueryClient) {}
  async write(id: string, action: () => Promise<unknown>, verified?: (ok: boolean) => void) {
    if (this.pending.has(id)) throw new Error('Rule change pending')
    this.pending.set(id, 'writing')
    try {
      await action()
    } catch (error) {
      if (
        error &&
        typeof error === 'object' &&
        ('commit_state' in error
          ? error.commit_state === 'none'
          : 'status' in error && typeof error.status === 'number' && error.status >= 400 && error.status < 500)
      )
        this.pending.delete(id)
      if (this.pending.has(id)) void this.refresh(id)
      throw error
    }
    // 保存请求已结束；核实不得一直占住表单和页面离开守卫。
    void this.refresh(id).then((ok) => verified?.(ok))
  }
  private async refresh(id: string) {
    this.pending.set(id, 'refresh')
    const queryKey = id === 'builtin' ? CREDENTIAL_RULES_KEY : CUSTOM_CREDENTIAL_RULES_KEY
    try {
      await this.client.cancelQueries({ queryKey })
      await this.client.invalidateQueries({ queryKey, refetchType: 'all' }, { throwOnError: true })
      return !this.pending.has(id)
    } catch {
      return false
    }
  }
}
const sessions = new WeakMap<QueryClient, RuleWrites>()
export function ruleWrites(client: QueryClient) {
  let session = sessions.get(client)
  if (!session) {
    session = new RuleWrites(client)
    sessions.set(client, session)
  }
  return session
}
function snapshot<T>(builtin: boolean, read: (signal: AbortSignal) => Promise<T>) {
  return async ({ client, signal }: QueryFunctionContext) => {
    const locks = sessions.get(client)?.pending
    const ready = locks ? [...locks].filter(([id, phase]) => phase === 'refresh' && (id === 'builtin') === builtin) : []
    const result = await read(signal)
    signal.throwIfAborted()
    for (const [id] of ready) locks?.delete(id)
    return result
  }
}

/** 凭据保护页与请求记录里的命中高亮共用同一份缓存。 */
export const credentialRulesQuery = (enabled = true) => ({
  queryKey: CREDENTIAL_RULES_KEY,
  queryFn: snapshot(true, admin.credentialProtection.rules),
  retry: false,
  enabled,
})

export const customCredentialRulesQuery = (enabled = true) => ({
  queryKey: CUSTOM_CREDENTIAL_RULES_KEY,
  queryFn: snapshot(false, admin.credentialProtection.customRules.list),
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
