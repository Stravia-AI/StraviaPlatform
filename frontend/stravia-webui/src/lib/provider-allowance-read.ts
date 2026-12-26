import { QueryObserver, type QueryClient } from '@tanstack/svelte-query'
import type {
  Provider,
  ProviderAllowanceGuardUpdate,
  ProviderAllowanceSnapshot,
  ProviderAllowanceTarget,
  ProviderAllowanceResetRequest,
  ProviderAllowanceResetResult,
  ProviderAllowanceResetOutcome,
} from './types'
import { providerWriteOutcome } from './provider-connection-draft'
import { createUuid } from './uuid'

// 列表接口为纯本地缓存读：空闲时按 60s 低频同步后台 30m 采样结果，后台刷新进行中时按 2s 短轮询收敛。
const TARGETS_PASSIVE_SYNC_INTERVAL = 60_000
const TARGETS_REFRESHING_SYNC_INTERVAL = 2_000
const CREDENTIAL_INVALID_MESSAGE = 'Credential invalid; allowance fetching is paused until the credential is updated.'
const providersKey = ['providers'] as const
const allowanceRefreshErrors = new WeakMap<QueryClient, Map<string, unknown>>()
const targetsKey = ['provider-allowances'] as const
const snapshotKey = (id: string) => ['provider-allowance', id] as const

type AllowanceProvider = Pick<Provider, 'id' | 'credential_status'>

export interface ProviderAllowanceReadApi {
  providers(options?: { signal?: AbortSignal }): Promise<AllowanceProvider[]>
  list(options?: { signal?: AbortSignal }): Promise<ProviderAllowanceTarget[]>
  get(id: string, signal?: AbortSignal): Promise<ProviderAllowanceSnapshot | null>
  refresh(id: string): Promise<ProviderAllowanceSnapshot>
  replaceGuards(id: string, keys: string[]): Promise<ProviderAllowanceGuardUpdate>
  reset(id: string, request: ProviderAllowanceResetRequest): Promise<ProviderAllowanceResetResult>
}

export interface ProviderAllowanceReadEntry {
  target: ProviderAllowanceTarget
  snapshot?: ProviderAllowanceSnapshot
  pending: boolean
  unchecked: boolean
  failed: boolean
  refreshing: boolean
  credentialInvalid: boolean
  canRefresh: boolean
  canSaveGuards: boolean
  canRetry: boolean
  guardError?: unknown
  refreshError?: unknown
  /** Failure of an explicit check, distinct from a failed read following a confirmed guard save. */
  checkError?: unknown
  savingGuards: boolean
  resetting: boolean
  canReset: boolean
  pendingResetGrantId?: string
}

export interface ProviderAllowanceReadSnapshot {
  entries: ProviderAllowanceReadEntry[]
  loading: boolean
  loadError: unknown
  hasTargets: boolean
  fetching: boolean
  refreshAllDisabled: boolean
  refreshingAll: boolean
}

type ProviderAllowanceRefreshFailure = { status: 'failed'; error: unknown } | { status: 'ignored' }

/** A completed batch may still have a stale or failed upstream sample; report the first in target order. */
export type ProviderAllowanceRefreshOutcome =
  | { status: 'refreshed' }
  | { status: 'incomplete'; snapshot: ProviderAllowanceSnapshot }
  | ProviderAllowanceRefreshFailure

export type ProviderAllowanceResetControllerOutcome =
  | { status: 'completed'; outcome: ProviderAllowanceResetOutcome; refreshError?: unknown }
  | { status: 'failed'; error: unknown; refreshError?: unknown }
  | { status: 'ignored' }

interface ProviderAllowanceReadDeps {
  client: QueryClient
  api: ProviderAllowanceReadApi
  onSnapshot?: (snapshot: ProviderAllowanceReadSnapshot) => void
  now?: () => number
  storage?: Pick<Storage, 'getItem' | 'setItem' | 'removeItem'>
  randomUUID?: () => string
}

function invalidSnapshot(snapshot: ProviderAllowanceSnapshot | undefined): boolean {
  return snapshot?.error?.category === 'authentication' && snapshot.error.message === CREDENTIAL_INVALID_MESSAGE
}

function snapshotFetchedMs(snapshot?: ProviderAllowanceSnapshot): number | undefined {
  if (!snapshot?.fetched_at) return undefined
  const parsed = Date.parse(snapshot.fetched_at)
  return Number.isNaN(parsed) ? undefined : parsed
}

function preferTargetSnapshot(
  targetSnapshot: ProviderAllowanceSnapshot,
  observerSnapshot: ProviderAllowanceSnapshot,
  targetUpdatedAt: number,
  observerUpdatedAt: number,
): boolean {
  const targetMs = snapshotFetchedMs(targetSnapshot)
  const observerMs = snapshotFetchedMs(observerSnapshot)
  if (targetMs === undefined) {
    return observerMs === undefined && targetUpdatedAt > observerUpdatedAt
  }
  return observerMs === undefined || targetMs > observerMs
}

/**
 * 额度页的读取与写回协调。QueryClient 是唯一查询缓存；observer、读取代际和
 * 操作互斥都留在这里，页面无需知道取消查询、凭据证据或缓存发布顺序。
 */
export class ProviderAllowanceReadController {
  readonly #deps: ProviderAllowanceReadDeps
  readonly #providers: QueryObserver<AllowanceProvider[]>
  readonly #targets: QueryObserver<ProviderAllowanceTarget[]>
  readonly #snapshots = new Map<string, QueryObserver<ProviderAllowanceSnapshot | null>>()
  readonly #discoveredInvalidAt = new Map<string, number>()
  readonly #readEpochs = new Map<string, number>()
  readonly #guardReadEpochs = new Map<string, number>()
  readonly #savingGuards = new Set<string>()
  readonly #refreshingProviders = new Set<string>()
  readonly #resettingProviders = new Set<string>()
  readonly #guardErrors = new Map<string, unknown>()
  readonly #refreshErrors: Map<string, unknown>
  readonly #checkErrors = new Map<string, { error: unknown; fetchedAt: number }>()
  #metadataEpoch = 0
  #refreshingAll = false
  #started = false
  #view?: 'overview' | 'provider'
  #disposed = false
  #updatingQueries = false

  constructor(deps: ProviderAllowanceReadDeps) {
    this.#deps = deps
    this.#refreshErrors = allowanceRefreshErrors.get(deps.client) ?? new Map<string, unknown>()
    allowanceRefreshErrors.set(deps.client, this.#refreshErrors)
    this.#providers = new QueryObserver<AllowanceProvider[]>(deps.client, {
      queryKey: providersKey,
      queryFn: async ({ signal }) => {
        const epoch = this.#metadataEpoch
        const providers = await deps.api.providers({ signal })
        return epoch === this.#metadataEpoch
          ? providers
          : (deps.client.getQueryData<AllowanceProvider[]>(providersKey) ?? providers)
      },
      refetchInterval: TARGETS_PASSIVE_SYNC_INTERVAL,
      enabled: false,
    })
    this.#targets = new QueryObserver<ProviderAllowanceTarget[]>(deps.client, {
      queryKey: targetsKey,
      retry: false,
      queryFn: async ({ signal }) => {
        const epoch = this.#metadataEpoch
        const targets = await deps.api.list({ signal })
        if (epoch !== this.#metadataEpoch)
          return deps.client.getQueryData<ProviderAllowanceTarget[]>(targetsKey) ?? targets
        if (!this.#disposed) {
          for (const target of targets) {
            if (invalidSnapshot(target.snapshot) && !this.#discoveredInvalidAt.has(target.provider_id)) {
              this.#discoveredInvalidAt.set(target.provider_id, this.#now())
            }
          }
          this.#changed()
        }
        return targets
      },
      refetchInterval: (query) =>
        query.state.data?.some((target) => target.refreshing)
          ? TARGETS_REFRESHING_SYNC_INTERVAL
          : TARGETS_PASSIVE_SYNC_INTERVAL,
      enabled: false,
    })
  }

  get snapshot(): ProviderAllowanceReadSnapshot {
    const targets = this.#targets.getCurrentResult()
    const providers = this.#providers.getCurrentResult()
    const entries = (targets.data ?? []).map((target): ProviderAllowanceReadEntry => {
      const id = target.provider_id
      const result = this.#snapshots.get(id)?.getCurrentResult()
      const invalid = this.#credentialInvalid(id)
      const observerSnapshot = result?.data ?? undefined
      const targetSnapshot = target.snapshot
      const cached =
        observerSnapshot && targetSnapshot
          ? preferTargetSnapshot(targetSnapshot, observerSnapshot, targets.dataUpdatedAt, result?.dataUpdatedAt ?? 0)
            ? targetSnapshot
            : observerSnapshot
          : (observerSnapshot ?? targetSnapshot)
      const baseSnapshot = invalid && cached?.status === 'fresh' ? { ...cached, status: 'stale' as const } : cached
      const hasHoldField = 'account_hold' in target || (baseSnapshot != null && 'account_hold' in baseSnapshot)
      const targetNewerThanObserver = targets.dataUpdatedAt > (result?.dataUpdatedAt ?? 0)
      const effectiveAccountHold =
        'account_hold' in target && (targetNewerThanObserver || !baseSnapshot || !('account_hold' in baseSnapshot))
          ? (target.account_hold ?? null)
          : (baseSnapshot?.account_hold ?? target.account_hold ?? null)
      const snapshot =
        baseSnapshot && hasHoldField && (baseSnapshot.account_hold ?? null) !== effectiveAccountHold
          ? { ...baseSnapshot, account_hold: effectiveAccountHold }
          : baseSnapshot
      const failed = snapshot == null && Boolean(result?.isError)
      const held = effectiveAccountHold != null
      const settledObserver =
        result != null &&
        result.dataUpdatedAt >= targets.dataUpdatedAt &&
        result.data !== undefined &&
        !result.isFetching
      const refreshing =
        !invalid &&
        (this.#refreshingProviders.has(id) || Boolean(result?.isFetching) || (target.refreshing && !settledObserver))
      return {
        target: snapshot
          ? {
              ...target,
              snapshot,
              suspension: snapshot.suspension,
              ...(hasHoldField ? { account_hold: effectiveAccountHold } : {}),
              refreshing,
            }
          : { ...target, refreshing },
        snapshot,
        pending: snapshot == null && refreshing && !failed && !invalid,
        unchecked: snapshot == null && !refreshing && !failed && !invalid && !held,
        failed,
        refreshing,
        credentialInvalid: invalid,
        canRefresh:
          !this.#disposed && !invalid && !providers.isPending && !refreshing && !this.#refreshingAll && !this.#busy(id),
        canSaveGuards:
          !this.#disposed && !this.#busy(id) && !this.#refreshErrors.has(id) && !result?.isPaused && !targets.isPaused,
        canRetry: !this.#disposed && Boolean(result) && !invalid && !this.#busy(id),
        guardError: this.#guardErrors.get(id),
        refreshError: this.#refreshErrors.get(id),
        checkError: this.#checkErrors.get(id)?.error ?? result?.error ?? undefined,
        savingGuards: this.#savingGuards.has(id),
        resetting: this.#resettingProviders.has(id),
        canReset:
          !this.#disposed &&
          !this.#credentialInvalid(id) &&
          !this.#busy(id) &&
          !refreshing &&
          !this.#refreshingAll &&
          !providers.isPending &&
          snapshot?.status === 'fresh' &&
          !snapshot.error &&
          !result?.isError &&
          !result?.isPaused &&
          !targets.isPaused &&
          snapshot.resets != null &&
          !this.#refreshErrors.has(id) &&
          !this.#checkErrors.has(id),
        pendingResetGrantId: this.#pendingResetGrantId(id),
      }
    })
    return {
      entries,
      loading: targets.isPending,
      loadError: targets.error,
      hasTargets: targets.data !== undefined,
      fetching: targets.isFetching,
      refreshingAll: this.#refreshingAll,
      refreshAllDisabled:
        this.#disposed ||
        this.#refreshingAll ||
        targets.isPending ||
        providers.isPending ||
        !entries.some((entry) => !entry.credentialInvalid),
    }
  }

  /** 挂载当前路由；供应商页自行观察连接列表，只被动读取额度批次。 */
  start(view: 'overview' | 'provider' = 'overview'): void {
    if (this.#disposed || this.#view === view) return
    this.#view = view
    this.#providers.setOptions({ ...this.#providers.options, enabled: view === 'overview' })
    if (!this.#started) {
      this.#started = true
      this.#targets.setOptions({ ...this.#targets.options, enabled: true })
      this.#providers.subscribe(() => this.#changed())
      this.#targets.subscribe(() => this.#changed())
    }
    this.#changed()
  }

  /** 离开页面不丢弃正在提交的操作或失败证据；最后一次写回结束即停止轮询。 */
  stop(): void {
    this.#view = undefined
    this.#changed()
  }

  dispose(): void {
    if (this.#disposed) return
    this.#disposed = true
    this.#detach()
  }

  #detach(): void {
    this.#started = false
    this.#providers.destroy()
    this.#targets.destroy()
    for (const observer of this.#snapshots.values()) observer.destroy()
    this.#snapshots.clear()
  }

  async retryTargets(): Promise<void> {
    if (!this.#disposed) await this.#targets.refetch()
  }

  async retryProvider(id: string): Promise<void> {
    if (this.#disposed || this.#credentialInvalid(id) || this.#busy(id)) return
    await this.#snapshots.get(id)?.refetch()
  }

  /** Publish the single response, including unsuccessful upstream snapshots needed by verification flows. */
  async refreshProvider(
    id: string,
  ): Promise<{ status: 'refreshed'; snapshot: ProviderAllowanceSnapshot } | ProviderAllowanceRefreshFailure> {
    if (
      !this.#started ||
      this.#disposed ||
      this.#providers.getCurrentResult().isPending ||
      this.#credentialInvalid(id) ||
      this.#busy(id) ||
      !this.#target(id)
    ) {
      return { status: 'ignored' }
    }
    this.#refreshingProviders.add(id)
    this.#changed()
    try {
      const snapshot = await this.#refreshTarget(id)
      await this.#refreshMetadata()
      return this.#disposed ? { status: 'ignored' } : { status: 'refreshed', snapshot }
    } catch (error) {
      return this.#disposed ? { status: 'ignored' } : { status: 'failed', error }
    } finally {
      this.#refreshingProviders.delete(id)
      this.#changed()
    }
  }

  async #refreshTarget(id: string): Promise<ProviderAllowanceSnapshot> {
    // A bulk refresh can overtake a background GET (including a guard read).
    // Advance before dispatch so neither its data nor its credential evidence wins.
    this.#readEpochs.set(id, (this.#readEpochs.get(id) ?? 0) + 1)
    try {
      const snapshot = await this.#deps.api.refresh(id)
      this.#publish(snapshot)
      this.#refreshErrors.delete(id)
      return snapshot
    } catch (error) {
      const previous = this.#snapshots.get(id)?.getCurrentResult().data
      const target = this.#target(id)
      this.#checkErrors.set(id, {
        error,
        fetchedAt: Math.max(
          snapshotFetchedMs(previous ?? undefined) ?? -Infinity,
          snapshotFetchedMs(target?.snapshot) ?? -Infinity,
        ),
      })
      throw error
    }
  }

  async resetProvider(id: string, grantId: string): Promise<ProviderAllowanceResetControllerOutcome> {
    const entry = this.snapshot.entries.find((item) => item.target.provider_id === id)
    const grant = entry?.snapshot?.resets?.grants.find((item) => item.id === grantId)
    const pendingRetry = entry?.pendingResetGrantId === grantId
    if (
      !this.#started ||
      !entry?.canReset ||
      (entry.pendingResetGrantId != null && !pendingRetry) ||
      (!pendingRetry &&
        (!grant?.usable || grant.remaining <= 0 || (grant.expires_at != null && grant.expires_at <= this.#now())))
    )
      return { status: 'ignored' }

    this.#resettingProviders.add(id)
    this.#readEpochs.set(id, (this.#readEpochs.get(id) ?? 0) + 1)
    this.#changed()
    let result: ProviderAllowanceResetControllerOutcome
    let submitted = false
    try {
      const storage = this.#storage()
      const key = this.#resetStorageKey(id)
      const raw = storage.getItem(key)
      const value: unknown = raw
        ? JSON.parse(raw)
        : { grant_id: grantId, request_id: (this.#deps.randomUUID ?? createUuid)() }
      if (
        value == null ||
        typeof value !== 'object' ||
        !('grant_id' in value) ||
        !('request_id' in value) ||
        typeof value.grant_id !== 'string' ||
        typeof value.request_id !== 'string' ||
        !value.request_id
      )
        throw new Error('Invalid pending allowance reset')
      const pending: ProviderAllowanceResetRequest = { grant_id: value.grant_id, request_id: value.request_id }
      if (pending.grant_id !== grantId) throw new Error('Another allowance reset is pending')
      if (!raw) storage.setItem(key, JSON.stringify(pending))
      await this.#deps.client.cancelQueries({ queryKey: snapshotKey(id) })
      if (this.#disposed) throw new Error('Allowance controller disposed before reset')
      submitted = true
      const response = await this.#deps.api.reset(id, { ...pending, retry: Boolean(raw) })
      // A definitive business outcome resolves the logical request, even if the following read fails.
      result = { status: 'completed', outcome: response.outcome }
      try {
        storage.removeItem(key)
      } catch {
        /* Retaining the ID is safer than creating a new one. */
      }
    } catch (error) {
      result = { status: 'failed', error }
    }
    try {
      if (submitted) {
        this.#publish(await this.#deps.api.refresh(id))
        this.#refreshErrors.delete(id)
        await this.#refreshMetadata()
      }
    } catch (refreshError) {
      this.#refreshErrors.set(id, refreshError)
      result = { ...result, refreshError }
    } finally {
      this.#resettingProviders.delete(id)
      this.#changed()
    }
    return result
  }

  /** Refresh eligible idle targets concurrently, publish each response, and report the first unsuccessful check. */
  async refreshAll(): Promise<ProviderAllowanceRefreshOutcome> {
    if (!this.#started || this.#disposed || this.#refreshingAll || this.#providers.getCurrentResult().isPending)
      return { status: 'ignored' }
    const pending = (this.#targets.getCurrentResult().data ?? []).filter(
      (target) => !this.#credentialInvalid(target.provider_id) && !this.#busy(target.provider_id),
    )
    if (pending.length === 0) return { status: 'ignored' }
    this.#refreshingAll = true
    for (const target of pending) this.#refreshingProviders.add(target.provider_id)
    this.#changed()
    try {
      const results: PromiseSettledResult<ProviderAllowanceSnapshot>[] = []
      const queue = pending.entries()
      const worker = async () => {
        for (const [index, target] of queue) {
          if (this.#disposed) return
          try {
            results[index] = { status: 'fulfilled', value: await this.#refreshTarget(target.provider_id) }
          } catch (reason) {
            results[index] = { status: 'rejected', reason }
          } finally {
            this.#refreshingProviders.delete(target.provider_id)
            this.#changed()
          }
        }
      }
      await Promise.all(Array.from({ length: Math.min(4, pending.length) }, worker))
      if (this.#disposed) return { status: 'ignored' }
      await this.#refreshMetadata()
      if (this.#disposed) return { status: 'ignored' }
      for (const result of results) {
        if (result.status === 'rejected') return { status: 'failed', error: result.reason }
        if (result.value.status !== 'fresh' || result.value.error)
          return { status: 'incomplete', snapshot: result.value }
      }
      return { status: 'refreshed' }
    } catch (error) {
      return this.#disposed ? { status: 'ignored' } : { status: 'failed', error }
    } finally {
      this.#refreshingAll = false
      this.#changed()
    }
  }

  async setGuard(id: string, key: string, checked: boolean): Promise<void> {
    if (!this.#started || this.#disposed || this.#busy(id) || this.#refreshErrors.has(id)) return
    const current = this.snapshot.entries.find((entry) => entry.target.provider_id === id)?.snapshot
    if (!current) return
    const keys = new Set([
      ...current.allowances.filter((item) => item.guarded).map((item) => item.key),
      ...current.missing_guarded_keys,
    ])
    if (checked) keys.add(key)
    else keys.delete(key)
    const interruptedGuardRead = this.#guardReadEpochs.has(id)
    this.#savingGuards.add(id)
    this.#guardErrors.delete(id)
    // cancelQueries 阻止旧 GET 写缓存；代际还阻止旧 GET 的凭据失效副作用。
    this.#readEpochs.set(id, (this.#readEpochs.get(id) ?? 0) + 1)
    this.#changed()
    let confirmed = false
    let epoch = this.#readEpochs.get(id) ?? 0
    try {
      await this.#deps.client.cancelQueries({ queryKey: snapshotKey(id) })
      if (this.#disposed) return
      const update = await this.#deps.api.replaceGuards(id, [...keys])
      if (this.#disposed) return
      this.#metadataEpoch += 1
      // 取消已在飞的元数据，不等待网络；防止旧 providers 更新时间洗掉新凭据证据。
      await Promise.all([
        this.#deps.client.cancelQueries({ queryKey: providersKey, exact: true }),
        this.#deps.client.cancelQueries({ queryKey: targetsKey, exact: true }),
      ])
      if (this.#disposed) return
      // 保存响应只确认配置；旧数值的时间戳与 freshness 原样保留。
      epoch = (this.#readEpochs.get(id) ?? 0) + 1
      this.#readEpochs.set(id, epoch)
      const confirmedKeys = new Set(update.keys)
      const cached = update.target.snapshot ?? current
      const snapshot = update.target.snapshot ?? {
        ...cached,
        suspension: update.target.suspension,
        allowances: cached.allowances.map((item) => ({ ...item, guarded: confirmedKeys.has(item.key) })),
        models: cached.models.map((model) => ({
          ...model,
          allowances: model.allowances.map((item) => ({ ...item, guarded: confirmedKeys.has(item.key) })),
        })),
        missing_guarded_keys: update.keys.filter((key) => !cached.allowances.some((item) => item.key === key)),
      }
      this.#deps.client.setQueryData<ProviderAllowanceTarget[]>(targetsKey, (targets) =>
        targets?.map((target) => (target.provider_id === id ? { ...update.target, snapshot } : target)),
      )
      this.#publish(snapshot, 'guards')
      this.#refreshErrors.delete(id)
      confirmed = true
    } catch (error) {
      if (providerWriteOutcome(error) !== 'none') {
        confirmed = true
        this.#refreshErrors.set(id, error)
      } else if (!this.#disposed) this.#guardErrors.set(id, error)
    } finally {
      this.#savingGuards.delete(id)
      // 先登记后续读取，再通知视图，避免离页时在写入与回读之间释放观察器。
      if (!this.#disposed && (confirmed || interruptedGuardRead)) void this.#finishGuardRefresh(id, epoch)
      this.#changed()
    }
  }

  async #finishGuardRefresh(id: string, epoch: number): Promise<void> {
    const current = () => !this.#disposed && epoch === this.#readEpochs.get(id)
    this.#guardReadEpochs.set(id, epoch)
    try {
      const result = await this.#snapshots.get(id)?.refetch({ cancelRefetch: false })
      if (this.#guardReadEpochs.get(id) === epoch) this.#guardReadEpochs.delete(id)
      if (!current()) return
      if (result?.isError) throw result.error
      if (!result?.data || result.isPaused) throw new Error('Allowance refresh incomplete')
      await this.#refreshMetadata()
      if (current()) this.#refreshErrors.delete(id)
    } catch (error) {
      if (current()) this.#refreshErrors.set(id, error)
    } finally {
      if (this.#guardReadEpochs.get(id) === epoch) this.#guardReadEpochs.delete(id)
      if (current()) {
        this.#deps.client.setQueryData<ProviderAllowanceTarget[]>(targetsKey, (targets) =>
          targets?.map((target) => (target.provider_id === id ? { ...target, refreshing: false } : target)),
        )
        this.#changed()
      }
    }
  }

  #storage(): Pick<Storage, 'getItem' | 'setItem' | 'removeItem'> {
    return this.#deps.storage ?? sessionStorage
  }

  #resetStorageKey(id: string): string {
    return `provider-allowance-reset:${id}`
  }

  #pendingResetGrantId(id: string): string | undefined {
    try {
      const raw = this.#storage().getItem(this.#resetStorageKey(id))
      if (!raw) return undefined
      const pending: unknown = JSON.parse(raw)
      return pending != null &&
        typeof pending === 'object' &&
        'grant_id' in pending &&
        typeof pending.grant_id === 'string'
        ? pending.grant_id
        : undefined
    } catch {
      return undefined
    }
  }

  #target(id: string): ProviderAllowanceTarget | undefined {
    return this.#targets.getCurrentResult().data?.find((target) => target.provider_id === id)
  }

  #busy(id: string): boolean {
    return this.#savingGuards.has(id) || this.#refreshingProviders.has(id) || this.#resettingProviders.has(id)
  }

  #now(): number {
    return (this.#deps.now ?? Date.now)()
  }

  #credentialInvalid(id: string): boolean {
    const providers = this.#providers.getCurrentResult()
    if (providers.data?.find((provider) => provider.id === id)?.credential_status === 'invalid') return true
    const discoveredAt = this.#discoveredInvalidAt.get(id) ?? 0
    return discoveredAt > 0 && providers.dataUpdatedAt <= discoveredAt
  }

  #remember(snapshot: ProviderAllowanceSnapshot): void {
    if (invalidSnapshot(snapshot)) this.#discoveredInvalidAt.set(snapshot.provider_id, this.#now())
  }

  #publish(snapshot: ProviderAllowanceSnapshot, source: 'check' | 'guards' = 'check'): void {
    if (source === 'check') this.#checkErrors.delete(snapshot.provider_id)
    if (!this.#disposed) this.#remember(snapshot)
    this.#deps.client.setQueryData(snapshotKey(snapshot.provider_id), snapshot)
    this.#changed()
  }

  async #refreshMetadata(): Promise<void> {
    await Promise.all([
      this.#deps.client.invalidateQueries({ queryKey: providersKey }, { throwOnError: true }),
      this.#deps.client.invalidateQueries({ queryKey: targetsKey, exact: true }, { throwOnError: true }),
    ])
  }

  #changed(): void {
    if (this.#disposed || !this.#started || this.#updatingQueries) return
    if (
      !this.#view &&
      !this.#refreshingAll &&
      !this.#refreshingProviders.size &&
      !this.#savingGuards.size &&
      !this.#resettingProviders.size &&
      !this.#guardReadEpochs.size
    ) {
      this.#detach()
      return
    }
    this.#updatingQueries = true
    try {
      const targets = this.#targets.getCurrentResult().data ?? []
      const ids = new Set(targets.map((target) => target.provider_id))
      for (const [id, observer] of this.#snapshots) {
        if (!ids.has(id)) {
          observer.destroy()
          this.#snapshots.delete(id)
          this.#checkErrors.delete(id)
        }
      }
      for (const target of targets) {
        const id = target.provider_id
        const invalid = this.#credentialInvalid(id)
        // Guard confirmations may republish the old sample without a successful check.
        const failure = this.#checkErrors.get(id)
        if (failure) {
          const observed = this.#snapshots.get(id)?.getCurrentResult().data
          if (
            [target.snapshot, observed].some(
              (sample) =>
                sample?.status === 'fresh' &&
                !sample.error &&
                (snapshotFetchedMs(sample) ?? -Infinity) > failure.fetchedAt,
            )
          ) {
            this.#checkErrors.delete(id)
          }
        }
        const held = 'account_hold' in target ? target.account_hold : target.snapshot?.account_hold
        // 仅等待健康账号正在进行的后台刷新；账号需要验证时，只在用户操作后重试。
        const enabled =
          this.#view === 'overview' &&
          !this.#providers.getCurrentResult().isPending &&
          !invalid &&
          !held &&
          target.snapshot?.error?.category !== 'verification_required' &&
          !this.#savingGuards.has(id) &&
          !this.#resettingProviders.has(id) &&
          target.refreshing
        let observer = this.#snapshots.get(id)
        if (!observer) {
          observer = new QueryObserver<ProviderAllowanceSnapshot | null>(this.#deps.client, {
            queryKey: snapshotKey(id),
            queryFn: async ({ signal }) => {
              const epoch = this.#readEpochs.get(id) ?? 0
              const snapshot = await this.#deps.api.get(id, signal)
              if (this.#disposed || epoch !== (this.#readEpochs.get(id) ?? 0)) {
                return this.#deps.client.getQueryData<ProviderAllowanceSnapshot | null>(snapshotKey(id)) ?? snapshot
              }
              if (snapshot) this.#remember(snapshot)
              return snapshot
            },
            enabled,
            refetchInterval: false,
            retry: (failureCount) => !this.#credentialInvalid(id) && failureCount < 3,
          })
          this.#snapshots.set(id, observer)
          observer.subscribe(() => this.#changed())
        } else if (observer.options.enabled !== enabled) {
          observer.setOptions({ ...observer.options, enabled })
        }
      }
    } finally {
      this.#updatingQueries = false
    }
    this.#deps.onSnapshot?.(this.snapshot)
  }
}
