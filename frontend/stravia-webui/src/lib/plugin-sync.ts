import type { QueryClient } from '@tanstack/svelte-query'
import type { MarketplaceView, PluginSummary } from './types/plugin.js'
import { SvelteMap } from 'svelte/reactivity'
import { admin } from './admin-client.js'

/** 传输中断或服务端不能确认提交时，旧预览不再授权重试。 */
export function pluginNeedsReload(error: unknown): boolean {
  if (!error || typeof error !== 'object') return true
  if ('status' in error && error.status === 409) return true
  return !('commit_state' in error) || error.commit_state !== 'none'
}

// 生命周期与管理缓存一致。切页不会丢掉未核实的写入，也不会把不同客户端的锁串起来。
const sessions = new WeakMap<QueryClient, PluginSync>()
export function pluginSync(client: QueryClient) {
  let sync = sessions.get(client)
  if (!sync) {
    sync = new PluginSync(client)
    sessions.set(client, sync)
  }
  return sync
}

type Phase = 'writing' | 'reading' | 'stale'
class PluginSync {
  readonly vendors = new SvelteMap<string, Phase>()
  readonly sources = new SvelteMap<string, Phase>()
  private revision = 0
  constructor(private readonly client: QueryClient) {}
  // 单源变更也会触发其他来源的自动更新。一次市场 GET 成功不代表后台安装已完成。
  lockedVendors(market: MarketplaceView | undefined, plugins: PluginSummary[]) {
    const blocked = new Set(market?.pending_auto_updates)
    const automatic = new Set<string>()
    for (const source of market?.sources ?? []) if (source.auto_update) automatic.add(source.id)
    const statuses = new Map<string, MarketplaceView['auto_updates'][number]>()
    for (const update of market?.auto_updates ?? []) statuses.set(update.vendor_id, update)
    for (const plugin of plugins) {
      const origin = plugin.origin?.source_id
      const update = statuses.get(plugin.vendor_id)
      if (
        plugin.source === 'marketplace' &&
        origin &&
        (this.sources.has(origin) || (this.sources.size > 0 && automatic.has(origin)))
      ) {
        blocked.add(plugin.vendor_id)
      }
      if (
        update &&
        (update.state === 'preparing' || update.installed_version !== plugin.version || update.source_id !== origin)
      ) {
        blocked.add(plugin.vendor_id)
      }
      statuses.delete(plugin.vendor_id)
    }
    for (const id of statuses.keys()) blocked.add(id)
    if (this.sources.size) {
      for (const entry of market?.entries ?? []) if (this.sources.has(entry.source_id)) blocked.add(entry.vendor_id)
    }
    return blocked
  }

  get pending() {
    return this.vendors.size > 0 || this.sources.size > 0
  }
  get failed() {
    return [...this.vendors.values(), ...this.sources.values()].includes('stale')
  }

  async write(target: 'vendors' | 'sources', id: string, action: () => Promise<unknown>) {
    const locks = this[target]
    if (locks.has(id)) throw new Error('Plugin change pending')
    locks.set(id, 'writing')
    try {
      await action()
    } catch (error) {
      if (pluginNeedsReload(error)) {
        locks.set(id, 'reading')
        void this.reload()
      } else locks.delete(id)
      throw error
    }
    locks.set(id, 'reading')
    return this.reload()
  }

  // 一次完整回读可以覆盖此前结束的多次写入，不能解锁未结束的写入。
  async reload() {
    const revision = ++this.revision
    for (const locks of [this.sources, this.vendors]) {
      for (const [id, phase] of locks) if (phase === 'stale') locks.set(id, 'reading')
    }
    const keys = ['vendor-plugins', 'plugin-marketplace']
    const needSources = [...this.sources.values()].some((phase) => phase !== 'writing')
    if (needSources) keys.push('plugin-sources')
    const finish = (success: boolean) => {
      for (const locks of [this.sources, this.vendors]) {
        for (const [id, phase] of locks) {
          if (phase === 'writing') continue
          if (success) locks.delete(id)
          else locks.set(id, 'stale')
        }
      }
      return success
    }
    try {
      await Promise.all(keys.map((key) => this.client.cancelQueries({ queryKey: [key] })))
      const [installed, market, sources] = await Promise.all([
        admin.vendorPlugins.list(),
        admin.pluginMarketplace.get(),
        needSources ? admin.pluginSources.list() : undefined,
      ])
      if (revision !== this.revision) return false
      this.client.setQueryData(['vendor-plugins'], installed)
      this.client.setQueryData(['plugin-marketplace'], market)
      if (sources) this.client.setQueryData(['plugin-sources'], sources)
      return finish(true)
    } catch {
      return revision === this.revision && finish(false)
    }
  }
}
