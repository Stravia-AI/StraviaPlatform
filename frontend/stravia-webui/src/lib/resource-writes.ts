import { hashKey, type QueryClient, type QueryKey, type QueryObserverResult } from '@tanstack/svelte-query'
import { SvelteMap } from 'svelte/reactivity'

// 明确的提交态优先于 HTTP。partial 不能作为完整成功推进草稿，也不能直接重试。
export function writeOutcome(error: unknown): 'committed' | 'unknown' | 'none' {
  if (!error || typeof error !== 'object') return 'unknown'
  const state =
    ('commit_state' in error ? error.commit_state : undefined) ??
    ('commitState' in error ? error.commitState : undefined)
  if (state === 'committed' || state === 'none') return state
  if (state != null) return 'unknown'
  if (
    'code' in error &&
    typeof error.code === 'string' &&
    ['CATALOG_SCOPE_REFRESH_FAILED', 'resource_in_use', 'worker_quota_exceeded'].includes(error.code)
  )
    return 'none'
  const status = 'status' in error ? error.status : undefined
  return typeof status === 'number' && status >= 400 && status < 500 && status !== 408 && status !== 409
    ? 'none'
    : 'unknown'
}

export function isCommitted(error: unknown) {
  return writeOutcome(error) === 'committed'
}

export function needsVerification(error: unknown) {
  return writeOutcome(error) !== 'none'
}

// 版本冲突即使确定未写入，旧基线也不可复用。
export function needsRebase(error: unknown) {
  return (
    needsVerification(error) ||
    (error !== null && typeof error === 'object' && 'status' in error && error.status === 409)
  )
}

// 没有完整写响应时，不推进草稿或假报成功；所有已缓存的相关窗口分别等待真实回读。
export async function verifyUncertain(client: QueryClient, error: unknown, keys: QueryKey[]) {
  if (writeOutcome(error) !== 'unknown') return
  const group = resourceWrites(client, 'uncertain-snapshots')
  for (const queryKey of keys) {
    for (const query of client.getQueryCache().findAll({ queryKey })) {
      group.track(hashKey(query.queryKey), { key: query.queryKey })
    }
  }
  await Promise.all(keys.map((queryKey) => client.cancelQueries({ queryKey })))
  await refreshSnapshots(client, keys)
}

export function snapshotStale(client: QueryClient, queryKey: QueryKey, query: QueryObserverResult): boolean {
  return (
    resourceWrites(client, 'uncertain-snapshots').locked(hashKey(queryKey)) ||
    query.isRefetchError ||
    query.isPaused ||
    (query.isFetching && client.getQueryState(queryKey)?.isInvalidated === true)
  )
}

export async function refreshSnapshots(
  client: QueryClient,
  keys: QueryKey[],
  refetchType: 'active' | 'all' = 'active',
): Promise<'refreshed' | 'stale'> {
  const invalidate = async (queryKey: QueryKey) => {
    const active = client.getQueryCache().findAll({ queryKey, type: 'active' })
    const revisions = active.map((query) => query.state.dataUpdateCount)
    await client.invalidateQueries({ queryKey, refetchType }, { throwOnError: true })
    return active.every(({ state }, index) => state.status === 'success' && state.dataUpdateCount > revisions[index])
  }
  const results = await Promise.allSettled(keys.map(invalidate))
  return results.some((result) => result.status === 'rejected' || !result.value) ? 'stale' : 'refreshed'
}

type Phase = 'writing' | 'refresh' | 'stale'
type Plan = {
  key: QueryKey
  others?: QueryKey[]
  accept?: (key: QueryKey, data: unknown) => boolean
  missing?: (error: unknown) => void | (() => void)
  inactive?: boolean
}
type Verification = { primary: string; remaining: Set<string>; plan: Plan }
const sessions = new WeakMap<QueryClient, Map<string, ResourceWrites>>()

// 生命周期跟随 QueryClient，而非组件、路由或某个会被 GC 的 Query 对象。
export function resourceWrites(client: QueryClient, scope: string) {
  const groups = sessions.get(client) ?? new Map<string, ResourceWrites>()
  if (!sessions.has(client)) {
    sessions.set(client, groups)
    client.getQueryCache().subscribe((event) => {
      const key = event.query.queryKey as QueryKey
      if (event.type === 'updated') {
        const action = event.action
        if (action.type === 'success' && !action.manual) {
          for (const group of groups.values()) group.observe(key, 'success', action.data)
        } else if (action.type === 'error') {
          for (const group of groups.values()) group.observe(key, 'error', action.error)
        }
      } else if (
        event.type === 'removed' ||
        ((event.type === 'observerRemoved' || event.type === 'observerOptionsUpdated') && !event.query.isActive())
      ) {
        for (const group of groups.values()) {
          if (group.observe(key, 'inactive') && event.type !== 'removed') event.query.invalidate()
        }
      }
    })
  }
  let group = groups.get(scope)
  if (!group) {
    group = new ResourceWrites(client)
    groups.set(scope, group)
  }
  return group
}

class ResourceWrites {
  private phases = new SvelteMap<string, Phase>()
  private checks = new Map<string, Verification>()
  private failures = new SvelteMap<string, unknown>()
  constructor(private client: QueryClient) {}
  get pending(): ReadonlyMap<string, Phase> {
    return this.phases
  }
  private view(phase: Phase) {
    const phases = this.phases
    return {
      has: (id: string) => phases.get(id) === phase,
      get size() {
        return [...phases.values()].filter((value) => value === phase).length
      },
      *[Symbol.iterator]() {
        for (const [id, value] of phases) if (value === phase) yield id
      },
    }
  }
  readonly writing = this.view('writing')
  readonly verifying = this.view('refresh')
  locked = (id = '') => this.phases.has(id)
  failure = (id = '') => this.failures.get(id)

  observe(key: QueryKey, event: 'success' | 'error' | 'inactive', value?: unknown) {
    if (!this.checks.size) return false
    const hash = hashKey(key)
    let affected = false
    for (const [id, { primary, remaining, plan }] of this.checks) {
      if (!remaining.has(hash)) continue
      if (event === 'inactive' && hash === primary) continue
      if (event === 'success' && plan.accept && !plan.accept(key, value)) continue
      const missing = event === 'error' && hash === primary ? plan.missing?.(value) : undefined
      if (event === 'error' && !missing) continue
      affected = true
      remaining.delete(hash)
      if (!remaining.size) {
        this.checks.delete(id)
        this.phases.delete(id)
      }
      missing?.()
    }
    return affected
  }

  refetch() {
    return this.client.refetchQueries(
      {
        type: 'active',
        predicate: ({ queryKey }) => {
          for (const { remaining } of this.checks.values()) if (remaining.has(hashKey(queryKey))) return true
          return false
        },
      },
      { cancelRefetch: false },
    )
  }

  track(id: string, plan: Plan) {
    const primary = hashKey(plan.key)
    const check = { primary, remaining: new Set([primary]), plan }
    this.phases.set(id, 'refresh')
    this.checks.set(id, check)
    return check
  }

  // 每代写后都先取消旧 GET。主键即使未挂载也必须回读；次级键只等待当前活跃的窗口。
  async verify(id: string, plan: Plan): Promise<'refreshed' | 'stale'> {
    if (this.writing.has(id)) return 'stale'
    const keys = [plan.key, ...(plan.others ?? [])]
    const check = this.track(id, plan)
    for (const queryKey of keys) {
      for (const query of this.client.getQueryCache().findAll({ queryKey, type: 'active' }))
        check.remaining.add(hashKey(query.queryKey))
    }
    await Promise.all(keys.map((queryKey) => this.client.cancelQueries({ queryKey })))
    if (this.checks.get(id) === check) await refreshSnapshots(this.client, keys, plan.inactive ? 'all' : 'active')
    return this.locked(id) ? 'stale' : 'refreshed'
  }

  async write<T>(
    id: string,
    action: () => Promise<T>,
    options: {
      publish?: QueryKey
      refresh: (saved: boolean) => Promise<unknown>
      always?: boolean
      rebase?: boolean
      detached?: boolean | 'failure'
      onVerify?: () => void
      rememberFailure?: boolean
    },
  ) {
    if (this.locked(id)) throw new Error('Snapshot refresh required')
    this.phases.set(id, 'writing')
    this.failures.delete(id)
    const refresh = async (saved: boolean) => {
      this.phases.set(id, 'refresh')
      const read = options.refresh(saved)
      options.onVerify?.()
      if (!options.detached || (options.detached === 'failure' && saved)) await read
      else void read.catch((cause: unknown) => this.failures.set(id, cause))
    }
    let result: T
    try {
      result = await action()
      if (options.publish) {
        await this.client.cancelQueries({ queryKey: options.publish, exact: true })
        this.client.setQueryData(options.publish, result)
      }
    } catch (error) {
      if (options.rememberFailure) this.failures.set(id, error)
      if (options.rebase ? needsRebase(error) : needsVerification(error)) await refresh(false)
      else this.phases.delete(id)
      throw error
    }
    if (options.always) await refresh(true)
    else this.phases.delete(id)
    return result
  }

  // 多个独立 GET 必须整批发布；更晚开始的批次覆盖旧批次，不能解锁仍在提交的项。
  private generation = 0
  beginBatch() {
    const generation = ++this.generation
    const ids = [...this.phases].filter(([, phase]) => phase !== 'writing').map(([id]) => id)
    for (const id of ids) this.phases.set(id, 'refresh')
    return {
      current: () => this.generation === generation,
      finish: (success: boolean) => {
        if (this.generation !== generation) return
        for (const id of ids) {
          if (success) this.phases.delete(id)
          else this.phases.set(id, 'stale')
        }
      },
    }
  }
}
