import * as m from '#lib/paraglide/messages.js'
import type { ComponentProps } from 'svelte'
import { marketplaceStatus } from '#lib/marketplace-status.js'
import type StatusIndicator from '@dawnroof/ui/components/status-indicator'
import type {
  BundledPluginSummary,
  MarketplaceEntry,
  MarketplaceProgress,
  MarketplaceRelease,
  MarketplaceView,
  PluginBindingImpact,
  PluginNetworkPermission,
  PluginSource,
  PluginSourceSummary,
  PluginSummary,
} from '#lib/types.js'
import { isPlainObject, parseString } from '#lib/view-state-storage.js'

export const MAX_PLUGIN_BYTES = 64 * 1024 * 1024

export const PLUGIN_TABS = ['all', 'installed', 'updates'] as const
export type PluginTab = (typeof PLUGIN_TABS)[number]

export interface VendorPluginsSnapshot {
  sourceFilter: string
}

export const VIEW_STORAGE_KEY = 'stravia:vendor-plugins:view-v1'

export type MarketRow = {
  key: string
  vendorId: string
  entry?: MarketplaceEntry
  source?: PluginSourceSummary
  installed?: PluginSummary
  bundled?: BundledPluginSummary
}

export type StatusTone = NonNullable<ComponentProps<typeof StatusIndicator>['tone']>
export type RowStatus = { id: string; label: string; tone: StatusTone; pending?: true }
export type AutoUpdateList = MarketplaceView['auto_updates']

export function parseVendorPluginsView(value: unknown): Partial<VendorPluginsSnapshot> | undefined {
  if (!isPlainObject(value)) return undefined
  const parsed: Partial<VendorPluginsSnapshot> = {}
  const sourceFilter = parseString(value.sourceFilter)
  if (sourceFilter !== undefined) parsed.sourceFilter = sourceFilter
  return parsed
}

export function sourceTimestampMs(timestamp: number): number {
  return timestamp < 100_000_000_000 ? timestamp * 1000 : timestamp
}

export function checkedLabel(time: number, now: number, locale: string): string {
  const minutes = Math.floor((now - time) / 60_000)
  if (minutes < 1) return m.market_checked_now()
  const unit = minutes < 60 ? 'minute' : minutes < 1440 ? 'hour' : 'day'
  const count = Math.floor(minutes / (unit === 'minute' ? 1 : unit === 'hour' ? 60 : 1440))
  return m.market_last_checked({ time: new Intl.RelativeTimeFormat(locale).format(-count, unit) })
}

export function formatSize(bytes: number): string {
  return bytes >= 1024 * 1024 ? `${(bytes / (1024 * 1024)).toFixed(1)} MiB` : `${Math.ceil(bytes / 1024)} KiB`
}

export function progressLabel(progress: MarketplaceProgress | undefined): string {
  switch (progress?.stage) {
    case 'download':
      return m.market_downloading()
    case 'verify':
      return m.market_verifying()
    case 'decompress':
      return m.market_decompressing()
    case 'admission':
      return m.market_admission()
    default:
      return m.market_preparing()
  }
}

/** 只合并同 Vendor 的本地或随附安装与官方候选，不建立市场来源或更新关系。 */
export function sharesOfficialRow(
  row: Pick<MarketRow, 'entry' | 'source' | 'installed'>,
): row is { entry: MarketplaceEntry; installed: PluginSummary } {
  return (
    row.entry !== undefined &&
    row.source?.official === true &&
    (row.installed?.source === 'builtin' || row.installed?.source === 'local')
  )
}

export function buildMarketRows(
  entries: readonly MarketplaceEntry[],
  missingBundled: readonly BundledPluginSummary[],
  sources: readonly PluginSourceSummary[],
  plugins: readonly PluginSummary[],
): MarketRow[] {
  const result: MarketRow[] = entries.map((entry) => {
    const source = sources.find((item) => item.id === entry.source_id)
    const installed = plugins.find((plugin) => plugin.vendor_id === entry.vendor_id)
    const bundled =
      !installed && source?.official === true
        ? missingBundled.find((item) => item.vendor_id === entry.vendor_id)
        : undefined
    const item = { entry, source, installed, bundled }
    return {
      // 目录首次出现或消失时，沿用独立安装行的 key，保持已打开的详情。
      key: sharesOfficialRow(item) ? `installed:${entry.vendor_id}` : `${entry.source_id}:${entry.vendor_id}`,
      vendorId: entry.vendor_id,
      ...item,
    }
  })
  for (const installed of plugins) {
    if (!result.some((row) => row.vendorId === installed.vendor_id && attachedVersion(row) !== undefined)) {
      result.push({
        key: `installed:${installed.vendor_id}`,
        vendorId: installed.vendor_id,
        installed,
        source: sources.find((source) => source.id === installed.origin?.source_id),
      })
    }
  }
  for (const bundled of missingBundled) {
    if (!result.some((row) => row.vendorId === bundled.vendor_id && row.bundled !== undefined)) {
      result.push({ key: `bundled:${bundled.vendor_id}`, vendorId: bundled.vendor_id, bundled })
    }
  }
  return result
}

export function rowName(row: MarketRow): string {
  if (sharesOfficialRow(row)) return row.installed.name
  return (
    row.entry?.latest?.display_name ??
    row.entry?.releases[0]?.display_name ??
    row.installed?.name ??
    row.bundled?.name ??
    row.vendorId
  )
}

export function rowIcon(row: MarketRow): string | null | undefined {
  return sharesOfficialRow(row)
    ? (row.installed.icon_svg ?? row.entry.latest?.icon_svg)
    : (row.entry?.latest?.icon_svg ?? row.installed?.icon_svg ?? row.bundled?.icon_svg)
}

export function rowRelease(row: MarketRow): MarketplaceRelease | undefined {
  return row.entry?.update ?? row.entry?.latest ?? row.entry?.releases[0] ?? undefined
}

/** 安装版本只在所属行展示，不在其他仓库的候选行重复。 */
export function attachedVersion(row: MarketRow): string | undefined {
  return row.installed &&
    (!row.entry || row.installed.origin?.source_id === row.entry.source_id || sharesOfficialRow(row))
    ? row.installed.version
    : undefined
}

export function rowAutoUpdate(row: MarketRow, autoUpdates: AutoUpdateList | undefined) {
  if (row.installed?.source !== 'marketplace' || attachedVersion(row) === undefined) return undefined
  return autoUpdates?.find(
    (update) => update.vendor_id === row.vendorId && update.source_id === row.installed?.origin?.source_id,
  )
}

/** 实际准入已判定当前宿主无法运行的目标版本：状态列已说明原因，手动重试只会得到误导性的错误。 */
export function hostBlocksRelease(
  row: MarketRow,
  release: MarketplaceRelease,
  autoUpdates: AutoUpdateList | undefined,
): boolean {
  const automatic = rowAutoUpdate(row, autoUpdates)
  return automatic?.state === 'host_incompatible' && automatic.target_version === release.version
}

export function hasUpdate(row: MarketRow, autoUpdates: AutoUpdateList | undefined): boolean {
  if ((attachedVersion(row) && row.installed?.pending_update) || row.bundled?.pending_update) return true
  const automatic = rowAutoUpdate(row, autoUpdates)
  if (automatic && automatic.state !== 'up_to_date') return true
  if (row.entry?.update && row.installed?.origin?.source_id === row.entry.source_id) return true

  const current = attachedVersion(row)
  if (!current || !row.entry || marketplaceStatus(row.entry, row.source, row.installed) !== 'host-upgrade') return false
  // Core 按版本降序返回目录；只在能定位当前版本时判断升版，构建元数据不影响优先级。
  const { releases } = row.entry
  return (
    releases[0].version.split('+', 1)[0] !== current.split('+', 1)[0] &&
    releases.some((release) => release.version === current)
  )
}

export function rowStatus(row: MarketRow, autoUpdates: AutoUpdateList | undefined): RowStatus {
  if ((attachedVersion(row) && row.installed?.pending_update) || row.bundled?.pending_update) {
    return { id: 'pending_update', label: m.vendor_plugins_status_pending(), tone: 'warning' }
  }
  if (!row.installed && row.bundled && !row.entry) {
    return { id: 'unavailable', label: m.vendor_plugins_status_unavailable(), tone: 'warning' }
  }
  let status = marketplaceStatus(row.entry, row.source, row.installed)
  // Source/trust failures remain visible; otherwise the actual component evaluation outranks catalog metadata.
  if (!['conflict', 'source-error', 'source-disabled', 'source-removed'].includes(status)) {
    switch (rowAutoUpdate(row, autoUpdates)?.state) {
      case 'preparing':
        return { id: 'preparing', label: m.market_auto_update_preparing(), tone: 'neutral', pending: true }
      case 'manual_required':
        return { id: 'manual_required', label: m.market_auto_update_manual_required(), tone: 'warning' }
      case 'host_incompatible':
        status = 'host-upgrade'
        break
      case 'failed':
        return { id: 'failed', label: m.market_auto_update_failed(), tone: 'error' }
    }
  }
  if (attachedVersion(row) && row.installed?.status !== 'ready' && !status.startsWith('source-')) {
    return { id: 'error', label: m.vendor_plugins_status_error(), tone: 'error' }
  }
  // 合并行的官方候选正常时显示已安装；冲突、来源停用/异常与需升级宿主照常透出。
  switch (status === 'available' && sharesOfficialRow(row) ? 'installed' : status) {
    case 'conflict':
      return { id: 'conflict', label: m.market_conflict(), tone: 'error' }
    case 'source-error':
      return { id: 'source-error', label: m.market_source_error(), tone: 'warning' }
    case 'source-disabled':
      return { id: 'source-disabled', label: m.market_source_disabled(), tone: 'neutral' }
    case 'source-removed':
      return { id: 'source-removed', label: m.market_source_removed(), tone: 'warning' }
    case 'update':
      return {
        id: 'update',
        label: m.market_update_available({ version: row.entry!.update!.version }),
        tone: 'warning',
      }
    case 'host-upgrade':
      return {
        id: 'host-upgrade',
        label: hasUpdate(row, autoUpdates) ? m.market_update_requires_host_upgrade() : m.market_host_upgrade(),
        tone: 'warning',
      }
    case 'latest':
    case 'installed':
      return { id: 'installed', label: m.vendor_plugins_status_ready(), tone: 'healthy' }
    default:
      return { id: 'available', label: m.market_available(), tone: 'neutral' }
  }
}

export function sourceLabel(source: PluginSource): string {
  return source === 'builtin'
    ? m.vendor_plugins_source_builtin()
    : source === 'marketplace'
      ? m.plugin_sources_title()
      : m.vendor_plugins_source_local()
}

export function repository(row: MarketRow): string {
  return (
    row.source?.repository ??
    row.installed?.origin?.repository ??
    (row.installed ? sourceLabel(row.installed.source) : row.bundled ? m.vendor_plugins_source_builtin() : '')
  )
}

export function isBundled(row: MarketRow): boolean {
  // 官方目录不是内置清单；本地覆盖和已不再随应用分发的插件仍由用户管理。
  return Boolean(
    row.bundled || (attachedVersion(row) && row.installed?.source === 'builtin' && row.installed.builtin_version),
  )
}

export function sourceType(row: MarketRow): string {
  if (isBundled(row)) return 'builtin'
  if (attachedVersion(row) && row.installed?.source === 'local') return 'local'
  return row.source?.official ? 'official' : 'other'
}

export function capabilityLabel(capability: string): string {
  switch (capability) {
    case 'infer':
      return m.vendor_plugins_capability_infer()
    case 'search':
      return m.vendor_plugins_capability_search()
    case 'media_image':
      return m.vendor_plugins_capability_media_image()
    case 'compact':
      return m.vendor_plugins_capability_compact()
    case 'model_discovery':
      return m.vendor_plugins_capability_model_discovery()
    case 'auth_oauth':
      return m.vendor_plugins_capability_auth_oauth()
    case 'allowance':
      return m.vendor_plugins_capability_allowance()
    default:
      return capability
  }
}

export function bindingLabel(binding: PluginBindingImpact): string {
  return m.vendor_plugins_binding_model_value({
    route: binding.route_id,
    provider: binding.provider_id,
    model: binding.upstream_model,
  })
}

export function canRestoreBuiltin(plugin: PluginSummary): boolean {
  return Boolean(
    plugin.builtin_version &&
    !plugin.pending_update &&
    (plugin.source !== 'builtin' || plugin.status !== 'ready' || plugin.version !== plugin.builtin_version),
  )
}

export function canUninstall(plugin: PluginSummary): boolean {
  return plugin.vendor_id !== 'base' && !plugin.builtin_version
}

export function networkPermissionContext(permission: PluginNetworkPermission): string[] {
  const context: string[] = []
  if (permission.provider_id) {
    context.push(m.vendor_plugins_preview_network_provider({ provider: permission.provider_id }))
  }
  if (permission.configuration_field) {
    context.push(m.vendor_plugins_preview_network_field({ field: permission.configuration_field }))
  }
  return context
}
