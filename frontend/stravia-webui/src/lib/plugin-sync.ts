import type { QueryClient } from '@tanstack/svelte-query'
import type { MarketplaceView, PluginSummary } from './types/plugin.js'
import { resourceWrites } from '#lib/resource-writes.js'
import { admin } from './admin-client.js'

export function pluginSync(client: QueryClient) {
  return new PluginSync(client)
}

class PluginSync {
  private readonly groups
  constructor(private readonly client: QueryClient) {
    this.groups = {
      vendors: resourceWrites(client, 'plugin-vendors'),
      sources: resourceWrites(client, 'plugin-sources'),
    }
  }
  get vendors() {
    return this.groups.vendors.pending
  }
  get sources() {
    return this.groups.sources.pending
  }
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
    let refreshed = false
    await this.groups[target].write(id, action, {
      always: true,
      rebase: true,
      detached: 'failure',
      refresh: async () => {
        refreshed = await this.reload()
      },
    })
    return refreshed
  }

  // 一次完整回读可以覆盖此前结束的多次写入，不能解锁未结束的写入。
  async reload() {
    const batch = [this.groups.vendors.beginBatch(), this.groups.sources.beginBatch()]
    const keys = ['vendor-plugins', 'plugin-marketplace']
    const needSources = [...this.sources.values()].some((phase) => phase !== 'writing')
    if (needSources) keys.push('plugin-sources')
    const finish = (success: boolean) => {
      for (const group of batch) group.finish(success)
      return success
    }
    try {
      await Promise.all(keys.map((key) => this.client.cancelQueries({ queryKey: [key] })))
      const [installed, market, sources] = await Promise.all([
        admin.vendorPlugins.list(),
        admin.pluginMarketplace.get(),
        needSources ? admin.pluginSources.list() : undefined,
      ])
      if (!batch.every((group) => group.current())) return false
      this.client.setQueryData(['vendor-plugins'], installed)
      this.client.setQueryData(['plugin-marketplace'], market)
      if (sources) this.client.setQueryData(['plugin-sources'], sources)
      return finish(true)
    } catch {
      return batch.every((group) => group.current()) && finish(false)
    }
  }
}
