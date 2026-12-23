<script lang="ts">
import * as m from '#lib/paraglide/messages.js'
import { snapshot } from '$app/navigation'
import { page } from '$app/state'
import type { ComponentProps } from 'svelte'
import { onDestroy, onMount } from 'svelte'
import { pluginNeedsReload, pluginSync } from '#lib/plugin-sync.js'
import PluginProgressNotification from './PluginProgressNotification.svelte'
import { createQuery, useQueryClient } from '@tanstack/svelte-query'
import XIcon from '@lucide/svelte/icons/x'
import ChevronDownIcon from '@lucide/svelte/icons/chevron-down'
import CornerDownRightIcon from '@lucide/svelte/icons/corner-down-right'
import CircleAlertIcon from '@lucide/svelte/icons/circle-alert'
import MoreHorizontalIcon from '@lucide/svelte/icons/more-horizontal'
import RefreshCwIcon from '@lucide/svelte/icons/refresh-cw'
import UploadIcon from '@lucide/svelte/icons/upload'
import { toast } from 'svelte-sonner'

import { admin } from '#lib/admin-client.js'
import { formatLogTime } from '#lib/format.js'
import { localeState } from '#lib/localization.svelte.js'
import { marketplaceStatus } from '#lib/marketplace-status.js'
import { openExternalUrl } from '#lib/open-external.js'
import type { MarketplaceEntry, MarketplaceRelease, MarketplaceProgress, PluginSourceSummary } from '#lib/types.js'
import PluginSources from './PluginSources.svelte'
import SearchCombobox from '#lib/components/search-combobox.svelte'
import ResourceToolbar from '#lib/components/resource-toolbar.svelte'
import ResourceNoResults from '#lib/components/resource-no-results.svelte'
import { createResourceSearch } from '#lib/resource-search.svelte.js'
import { Skeleton } from '#lib/components/ui/skeleton/index.js'
import { localizeBackendErrorMessage, localizeMarketplaceError } from '#lib/backend-error.js'

import type {
  BundledPluginSummary,
  PluginBindingImpact,
  PluginNetworkPermission,
  PluginPreview,
  PluginSource,
  PluginSummary,
} from '#lib/types.js'
import PageHeader from '#lib/components/page-header.svelte'
import RoutePage from '#lib/components/route-page.svelte'
import ProviderMark from '#lib/components/provider-mark.svelte'
import RequestFailure from '#lib/components/request-failure.svelte'
import StatusIndicator from '#lib/components/status-indicator.svelte'
import TechnicalValue from '#lib/components/technical-value.svelte'
import * as Alert from '#lib/components/ui/alert/index.js'
import * as AlertDialog from '#lib/components/ui/alert-dialog/index.js'
import { Badge } from '#lib/components/ui/badge/index.js'
import { Button } from '#lib/components/ui/button/index.js'
import { Checkbox } from '#lib/components/ui/checkbox/index.js'
import * as Dialog from '#lib/components/ui/dialog/index.js'
import * as DropdownMenu from '#lib/components/ui/dropdown-menu/index.js'
import { Label } from '#lib/components/ui/label/index.js'
import * as Sheet from '#lib/components/ui/sheet/index.js'
import { INTERACTIVE_TOAST_OPTIONS } from '#lib/components/ui/sonner/options.js'
import * as Tabs from '#lib/components/ui/tabs/index.js'
import { Spinner } from '#lib/components/ui/spinner/index.js'
import { syncQueryParams } from '#lib/url-query-nav.js'
import { parseEnumParam } from '#lib/url-query-state.js'
import { cn } from '#lib/utils.js'
import { isPlainObject, parseString, readViewState, writeViewState } from '#lib/view-state-storage.js'

const MAX_PLUGIN_BYTES = 64 * 1024 * 1024
const queryClient = useQueryClient()
const pluginsQuery = createQuery(() => ({ queryKey: ['vendor-plugins'], queryFn: admin.vendorPlugins.list }))

const sync = pluginSync(queryClient)

let fileInput = $state<HTMLInputElement | null>(null)
let selectedFiles = $state<FileList>()
let fileDragDepth = $state(0)
let importQueue = $state<File[]>([])
let importError = $state<string>()
let importing = $state(false)
let restoringVendorId = $state<string>()
let restoreError = $state<{ vendorId: string; message: string }>()
let preview = $state<PluginPreview>()
let previewPreviousSource = $state<PluginSource>()
let previewOpen = $state(false)
let confirmError = $state<string>()
let confirming = $state(false)
let allowDataDiscard = $state(false)
let uninstallTarget = $state<PluginSummary>()
let uninstallOpen = $state(false)
let uninstalling = $state(false)
let uninstallError = $state<string>()
let detailOpen = $state(false)
let detailTrigger: HTMLElement | undefined
let detailContent = $state<HTMLElement | null>(null)
let previewCancel = $state<HTMLButtonElement | null>(null)

// 默认初始焦点会落在首个 TechnicalValue 的 Tooltip 触发器上：脚本聚焦会弹出气泡遮住内容，并让第一次 Escape 只关气泡。
function focusDetailClose(event: Event): void {
  event.preventDefault()
  requestAnimationFrame(() => detailContent?.querySelector<HTMLElement>('[data-slot="sheet-close"]')?.focus())
}

function focusPreviewCancel(event: Event): void {
  event.preventDefault()
  requestAnimationFrame(() => previewCancel?.focus())
}

type MarketRow = {
  key: string
  vendorId: string
  entry?: MarketplaceEntry
  source?: PluginSourceSummary
  installed?: PluginSummary
  bundled?: BundledPluginSummary
}
const PLUGIN_TABS = ['all', 'installed', 'updates'] as const
type PluginTab = (typeof PLUGIN_TABS)[number]

interface VendorPluginsSnapshot {
  sourceFilter: string
}

const VIEW_STORAGE_KEY = 'stravia:vendor-plugins:view-v1'

function parseVendorPluginsView(value: unknown): Partial<VendorPluginsSnapshot> | undefined {
  if (!isPlainObject(value)) return undefined
  const parsed: Partial<VendorPluginsSnapshot> = {}
  const sourceFilter = parseString(value.sourceFilter)
  if (sourceFilter !== undefined) parsed.sourceFilter = sourceFilter
  return parsed
}

const storedView = readViewState(VIEW_STORAGE_KEY, parseVendorPluginsView)
const marketQuery = createQuery(() => ({
  queryKey: ['plugin-marketplace'],
  queryFn: async () => {
    const view = await admin.pluginMarketplace.get()
    const cached = queryClient.getQueryData<PluginSummary[]>(['vendor-plugins'])
    if (
      view.auto_updates.some(
        (update) =>
          !cached?.some(
            (plugin) =>
              plugin.vendor_id === update.vendor_id &&
              plugin.version === update.installed_version &&
              plugin.origin?.source_id === update.source_id,
          ),
      )
    ) {
      await queryClient.invalidateQueries({ queryKey: ['vendor-plugins'] })
    }
    return view
  },
  refetchInterval: (query) =>
    query.state.data?.refreshing ||
    query.state.data?.pending_auto_updates.length ||
    query.state.data?.auto_updates.some((update) => update.state === 'preparing')
      ? 2_000
      : query.state.data?.sources.some((source) => source.auto_update)
        ? 15_000
        : false,
}))
let sourceOpen = $state(false)
let sourceFilter = $state(storedView?.sourceFilter ?? '')
let tab = $derived<PluginTab>(parseEnumParam(page.url.searchParams, 'tab', PLUGIN_TABS, 'all'))

function selectTab(next: string): void {
  if (!(PLUGIN_TABS as readonly string[]).includes(next)) return
  const target = next as PluginTab
  tab = target
  void syncQueryParams({ tab: target }, { defaults: { tab: 'all' } })
}

snapshot<VendorPluginsSnapshot>({
  id: 'vendor-plugins',
  capture: () => ({ sourceFilter }),
  restore: (value) => {
    sourceFilter = value.sourceFilter
  },
})

$effect(() => {
  writeViewState<VendorPluginsSnapshot>(VIEW_STORAGE_KEY, { sourceFilter })
})
let detailKey = $state<string>()
let preparing = $state(false)
let progress = $state<MarketplaceProgress>()
let repairQueue = $state.raw<string[]>([])
let replacementVendor: string | undefined
let retryPreview: (() => void) | undefined
let previewGeneration = 0
let checkedNow = $state(Date.now())
onMount(() => {
  const timer = setInterval(() => (checkedNow = Date.now()), 30_000)
  return () => clearInterval(timer)
})
function checkedLabel(time: number): string {
  const minutes = Math.floor((checkedNow - time) / 60_000)
  if (minutes < 1) return m.market_checked_now()
  const unit = minutes < 60 ? 'minute' : minutes < 1440 ? 'hour' : 'day'
  const count = Math.floor(minutes / (unit === 'minute' ? 1 : unit === 'hour' ? 60 : 1440))
  return m.market_last_checked({ time: new Intl.RelativeTimeFormat(localeState.current).format(-count, unit) })
}
let refreshError = $state<string>()
let refreshing = $state(false)
let abort: AbortController | undefined
let destroyed = false
let progressToastId = 'plugin-install-progress'
function beginPreview(): number {
  // 旧预览的重试回调随代次失效，不能等新预览成功后才移除通知。
  confirmError = undefined
  retryPreview = undefined
  previewPreviousSource = undefined
  uninstallTarget = undefined
  uninstallError = undefined
  startProgress()
  return ++previewGeneration
}
function startProgress(): void {
  toast.dismiss(progressToastId)
  progressToastId = `plugin-install-progress-${Date.now()}`
}

onDestroy(() => {
  destroyed = true
  previewGeneration++
  abort?.abort()
  toast.dismiss(progressToastId)
})

function retryCurrentPreview(retry: () => void): () => void {
  const generation = previewGeneration
  return () => {
    if (generation === previewGeneration && !importBusy) retry()
  }
}

function showProgress(props: ComponentProps<typeof PluginProgressNotification>): void {
  if (destroyed) return
  const id = progressToastId
  toast.custom(PluginProgressNotification, {
    ...INTERACTIVE_TOAST_OPTIONS,
    id,
    dismissible: Boolean(props.done || props.onRetry),
    duration: props.done ? 4000 : Number.POSITIVE_INFINITY,
    componentProps: { ...props, onClose: () => toast.dismiss(id) },
  })
}
function sourceTimestampMs(timestamp: number): number {
  return timestamp < 100_000_000_000 ? timestamp * 1000 : timestamp
}
const plugins = $derived(pluginsQuery.data ?? [])
const lockedVendors = $derived(sync.lockedVendors(marketQuery.data, plugins))
function locked(id: string) {
  return sync.vendors.has(id) || sync.vendors.has('*') || lockedVendors.has(id)
}
const sources = $derived(marketQuery.data?.sources ?? [])
const enabledSources = $derived(sources.filter((source) => source.enabled))
const latestCheckedAt = $derived.by(() => {
  let latest: number | undefined
  for (const source of enabledSources) {
    if (source.succeeded_at == null || source.succeeded_at <= 0) continue
    const timestamp = sourceTimestampMs(source.succeeded_at)
    if (latest === undefined || timestamp > latest) latest = timestamp
  }
  return latest
})
const checkingUpdates = $derived(refreshing || Boolean(marketQuery.data?.refreshing))
const rows = $derived.by(() => {
  const entries = marketQuery.data?.entries ?? []
  const missingBundled = marketQuery.data?.bundled ?? []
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
})
function hasUpdate(row: MarketRow): boolean {
  if ((attachedVersion(row) && row.installed?.pending_update) || row.bundled?.pending_update) return true
  const automatic = rowAutoUpdate(row)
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
const repositoryRows = $derived(
  sourceFilter
    ? rows.filter((row) => (row.entry?.source_id ?? row.installed?.origin?.source_id) === sourceFilter)
    : rows,
)
const updates = $derived(repositoryRows.filter(hasUpdate))
const scopedRows = $derived(
  tab === 'updates'
    ? updates
    : tab === 'installed'
      ? repositoryRows.filter((row) => attachedVersion(row) !== undefined)
      : repositoryRows,
)
const search = createResourceSearch<MarketRow>({
  scope: () => JSON.stringify(['vendor-plugins', sourceFilter, tab]),
  rows: () => scopedRows,
  text: (row) =>
    [
      rowName(row),
      row.vendorId,
      repository(row),
      sharesOfficialRow(row) ? sourceLabel(row.installed.source) : undefined,
      attachedVersion(row),
      rowRelease(row)?.version,
      rowAutoUpdate(row)?.target_version,
      rowStatus(row).label,
    ].join(' '),
  filters: () => {
    const statuses: Record<string, string> = {}
    for (const row of scopedRows) {
      const { id, label } = rowStatus(row)
      statuses[id] = id === 'host-upgrade' ? m.market_host_upgrade() : id === 'update' ? m.market_updates() : label
    }
    return [
      {
        id: 'origin',
        label: m.market_source_type(),
        values: sourceType,
        options: [
          { id: 'official', label: m.market_official_source() },
          { id: 'builtin', label: m.vendor_plugins_source_builtin() },
          { id: 'local', label: m.vendor_plugins_source_local() },
          { id: 'other', label: m.market_other_source() },
        ].filter((option) => scopedRows.some((row) => sourceType(row) === option.id)),
      },
      {
        id: 'status',
        label: m.market_version_status(),
        values: (row) => rowStatus(row).id,
        options: Object.entries(statuses).map(([id, label]) => ({ id, label })),
      },
    ]
  },
})
function sourceType(row: MarketRow): string {
  if (isBundled(row)) return 'builtin'
  if (attachedVersion(row) && row.installed?.source === 'local') return 'local'
  return row.source?.official ? 'official' : 'other'
}
function isBundled(row: MarketRow): boolean {
  // 官方目录不是内置清单；本地覆盖和已不再随应用分发的插件仍由用户管理。
  return Boolean(
    row.bundled || (attachedVersion(row) && row.installed?.source === 'builtin' && row.installed.builtin_version),
  )
}
const bundledRows = $derived(search.rows.filter(isBundled))
const managedRows = $derived(search.rows.filter((row) => !isBundled(row)))
const bundledRepository = $derived(sources.find((source) => source.official)?.repository)
const bundledVersions = $derived(
  [...new Set(bundledRows.map((row) => row.installed?.builtin_version ?? row.bundled?.version))].join(', '),
)
const filtered = $derived(search.active || tab === 'updates' || Boolean(sourceFilter))
let listExpanded = $state(false)
let resultsExpanded = $state(true)
const expanded = $derived(filtered ? resultsExpanded : listExpanded)
function toggleBundled(): void {
  if (filtered) resultsExpanded = !resultsExpanded
  else listExpanded = !listExpanded
}
const detailRow = $derived(rows.find((row) => row.key === detailKey))
/** 只合并同 Vendor 的本地或随附安装与官方候选，不建立市场来源或更新关系。 */
function sharesOfficialRow(
  row: Pick<MarketRow, 'entry' | 'source' | 'installed'>,
): row is { entry: MarketplaceEntry; installed: PluginSummary } {
  return (
    row.entry !== undefined &&
    row.source?.official === true &&
    (row.installed?.source === 'builtin' || row.installed?.source === 'local')
  )
}
function rowName(row: MarketRow): string {
  if (sharesOfficialRow(row)) return row.installed.name
  return (
    row.entry?.latest?.display_name ??
    row.entry?.releases[0]?.display_name ??
    row.installed?.name ??
    row.bundled?.name ??
    row.vendorId
  )
}
function rowIcon(row: MarketRow): string | null | undefined {
  return sharesOfficialRow(row)
    ? (row.installed.icon_svg ?? row.entry.latest?.icon_svg)
    : (row.entry?.latest?.icon_svg ?? row.installed?.icon_svg ?? row.bundled?.icon_svg)
}
function rowRelease(row: MarketRow): MarketplaceRelease | undefined {
  return row.entry?.update ?? row.entry?.latest ?? row.entry?.releases[0] ?? undefined
}
/** 安装版本只在所属行展示，不在其他仓库的候选行重复。 */
function attachedVersion(row: MarketRow): string | undefined {
  return row.installed &&
    (!row.entry || row.installed.origin?.source_id === row.entry.source_id || sharesOfficialRow(row))
    ? row.installed.version
    : undefined
}
type StatusTone = NonNullable<ComponentProps<typeof StatusIndicator>['tone']>
type RowStatus = { id: string; label: string; tone: StatusTone; pending?: true }
function rowAutoUpdate(row: MarketRow) {
  if (row.installed?.source !== 'marketplace' || attachedVersion(row) === undefined) return undefined
  return marketQuery.data?.auto_updates.find(
    (update) => update.vendor_id === row.vendorId && update.source_id === row.installed?.origin?.source_id,
  )
}
/** 实际准入已判定当前宿主无法运行的目标版本：状态列已说明原因，手动重试只会得到误导性的错误。 */
function hostBlocksRelease(row: MarketRow, release: MarketplaceRelease): boolean {
  const automatic = rowAutoUpdate(row)
  return automatic?.state === 'host_incompatible' && automatic.target_version === release.version
}
function rowStatus(row: MarketRow): RowStatus {
  if ((attachedVersion(row) && row.installed?.pending_update) || row.bundled?.pending_update) {
    return { id: 'pending_update', label: m.vendor_plugins_status_pending(), tone: 'warning' }
  }
  if (!row.installed && row.bundled && !row.entry) {
    return { id: 'unavailable', label: m.vendor_plugins_status_unavailable(), tone: 'warning' }
  }
  let status = marketplaceStatus(row.entry, row.source, row.installed)
  // Source/trust failures remain visible; otherwise the actual component evaluation outranks catalog metadata.
  if (!['conflict', 'source-error', 'source-disabled', 'source-removed'].includes(status)) {
    switch (rowAutoUpdate(row)?.state) {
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
        label: hasUpdate(row) ? m.market_update_requires_host_upgrade() : m.market_host_upgrade(),
        tone: 'warning',
      }
    case 'latest':
    case 'installed':
      return { id: 'installed', label: m.vendor_plugins_status_ready(), tone: 'healthy' }
    default:
      return { id: 'available', label: m.market_available(), tone: 'neutral' }
  }
}
function repository(row: MarketRow): string {
  return (
    row.source?.repository ??
    row.installed?.origin?.repository ??
    (row.installed ? sourceLabel(row.installed.source) : row.bundled ? m.vendor_plugins_source_builtin() : '')
  )
}
function cannotPrepare(row: MarketRow, release: MarketplaceRelease): boolean {
  return (
    !pluginsQuery.data ||
    locked(row.vendorId) ||
    importBusy ||
    !row.source?.enabled ||
    !!row.source.error ||
    release.conflict ||
    !release.compatible ||
    hostBlocksRelease(row, release)
  )
}
let switchKey = $state<string>()
const switchRow = $derived(rows.find((row) => row.key === switchKey))
const alternatives = $derived(
  rows.filter(
    (row) =>
      row.vendorId === switchRow?.vendorId &&
      row.entry &&
      row.entry.source_id !== switchRow?.installed?.origin?.source_id,
  ),
)
function switchSource(row: MarketRow): void {
  switchKey = row.key
}
async function refreshMarket(): Promise<void> {
  if (checkingUpdates) return
  refreshing = true
  refreshError = undefined
  try {
    await sync.write('vendors', '*', () => admin.pluginMarketplace.refresh({}))
  } catch (error) {
    refreshError = localizeMarketplaceError(error)
  } finally {
    try {
      await queryClient.invalidateQueries({ queryKey: ['plugin-marketplace'] })
    } catch (error) {
      refreshError ??= localizeMarketplaceError(error)
    } finally {
      refreshing = false
    }
  }
}
async function prepare(row: MarketRow, release: MarketplaceRelease): Promise<void> {
  if (!row.entry || cannotPrepare(row, release)) return
  const generation = beginPreview()
  switchKey = undefined
  const controller = new AbortController()
  detailOpen = false
  preparing = true
  progress = undefined
  abort = controller
  const plugin = { name: rowName(row), version: release.version, svg: rowIcon(row) }
  const onCancel = () => controller.abort()
  const retry = () => {
    const latest = rows.find((item) => item.key === row.key)
    const candidate = latest?.entry?.releases.find((item) => item.version === release.version)
    if (latest && candidate && !cannotPrepare(latest, candidate)) void prepare(latest, candidate)
    else toast.error(m.market_error_preview_expired())
  }
  showProgress({ ...plugin, stage: progressLabel(), onCancel })
  try {
    const result = await admin.pluginMarketplace.prepareInstall(
      {
        source_id: row.entry.source_id,
        release_id: release.release_id,
        vendor_id: row.vendorId,
        version: release.version,
        catalog_sha256: release.catalog_sha256,
      },
      (value) => {
        if (controller.signal.aborted || generation !== previewGeneration) return
        progress = value
        const bytes =
          value.stage === 'download' && value.received !== undefined
            ? value.total
              ? `${formatSize(value.received)} / ${formatSize(value.total)}`
              : formatSize(value.received)
            : undefined
        const percent =
          value.stage === 'download' && value.total && value.received != null
            ? Math.min(100, Math.round((value.received * 100) / value.total))
            : undefined
        showProgress({ ...plugin, stage: progressLabel(), bytes, percent, onCancel })
      },
      controller.signal,
    )
    if (!controller.signal.aborted && generation === previewGeneration) {
      showPreview(result, retry)
    }
  } catch (error) {
    if (!controller.signal.aborted && generation === previewGeneration) {
      showProgress({
        ...plugin,
        stage: localizeMarketplaceError(error),
        retained: row.installed?.version,
        onRetry: retryCurrentPreview(retry),
      })
    }
  } finally {
    if (generation === previewGeneration) {
      if (controller.signal.aborted) toast.dismiss(progressToastId)
      preparing = false
      abort = undefined
    }
  }
}
function progressLabel(): string {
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

function formatSize(bytes: number): string {
  return bytes >= 1024 * 1024 ? `${(bytes / (1024 * 1024)).toFixed(1)} MiB` : `${Math.ceil(bytes / 1024)} KiB`
}
const fileDragActive = $derived(fileDragDepth > 0)
const importBusy = $derived(
  importing || previewOpen || importQueue.length > 0 || preparing || !!restoringVendorId || uninstallOpen,
)

const dataDiscardRequired = $derived((preview?.discarded_data.length ?? 0) > 0)
const retiredConnections = $derived(preview?.retired_channel_providers ?? [])
const applyBlocked = $derived(retiredConnections.length > 0 || (dataDiscardRequired && !allowDataDiscard))
// 同源更新不重复显示「原来源」；只有跨来源替换或从随附/本地迁出时才需要提示。
const previewSourceChanged = $derived(
  preview?.previous_origin
    ? preview.previous_origin.source_id !== preview.origin?.source_id
    : previewPreviousSource !== undefined && previewPreviousSource !== preview?.target_source,
)
const addedPermissions = $derived(preview?.network_permissions.filter((item) => item.added) ?? [])
const retainedPermissions = $derived(preview?.network_permissions.filter((item) => !item.added) ?? [])
const removedPermissions = $derived(preview?.removed_network_permissions ?? [])
const networkChanges = $derived(addedPermissions.length + removedPermissions.length)
const discardKindCount = $derived(
  preview?.discarded_data.reduce((total, discard) => total + discard.kinds.length, 0) ?? 0,
)
const sessionsCancelled = $derived(
  Boolean(preview?.cancels_active_operations && (preview?.affected_auth_sessions ?? 0) > 0),
)
const hasRisks = $derived(
  Boolean(preview) &&
    (retiredConnections.length > 0 ||
      dataDiscardRequired ||
      networkChanges > 0 ||
      (preview?.affected_bindings.length ?? 0) > 0 ||
      Boolean(preview?.cancels_active_operations) ||
      sessionsCancelled ||
      ((preview?.affected_providers.length ?? 0) > 0 && !preview?.inherits_credentials)),
)
const networkTileValue = $derived.by(() => {
  if (!preview || networkChanges === 0) return m.vendor_plugins_preview_impact_none()
  const parts: string[] = []
  if (addedPermissions.length > 0) parts.push(`+${addedPermissions.length}`)
  if (removedPermissions.length > 0) parts.push(`−${removedPermissions.length}`)
  return parts.join(' / ')
})
const safeNotes = $derived.by(() => {
  if (!preview) return []
  const notes: string[] = []
  if (preview.affected_providers.length === 0) {
    notes.push(m.vendor_plugins_preview_no_connections())
  } else if (preview.inherits_credentials) {
    notes.push(m.vendor_plugins_preview_safe_credentials({ count: preview.affected_providers.length }))
  }
  if (!preview.cancels_active_operations) {
    notes.push(m.vendor_plugins_preview_safe_operations())
  }
  if (!sessionsCancelled) {
    notes.push(m.vendor_plugins_preview_auth_sessions_none())
  }
  if (preview.affected_bindings.length === 0) {
    notes.push(m.vendor_plugins_preview_binding_none())
  }
  if (preview.discarded_data.length === 0) {
    notes.push(m.vendor_plugins_preview_data_compatible())
  }
  return notes
})

function sourceLabel(source: PluginSource): string {
  return source === 'builtin'
    ? m.vendor_plugins_source_builtin()
    : source === 'marketplace'
      ? m.plugin_sources_title()
      : m.vendor_plugins_source_local()
}

function capabilityLabel(capability: string): string {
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

function bindingLabel(binding: PluginBindingImpact): string {
  return m.vendor_plugins_binding_model_value({
    route: binding.route_id,
    provider: binding.provider_id,
    model: binding.upstream_model,
  })
}

function canRestoreBuiltin(plugin: PluginSummary): boolean {
  return Boolean(
    plugin.builtin_version &&
    !plugin.pending_update &&
    (plugin.source !== 'builtin' || plugin.status !== 'ready' || plugin.version !== plugin.builtin_version),
  )
}

function canUninstall(plugin: PluginSummary): boolean {
  return plugin.vendor_id !== 'base' && !plugin.builtin_version
}

function pickPluginFile(vendorId?: string): void {
  if (importBusy) return
  importError = undefined
  replacementVendor = vendorId
  switchKey = undefined
  if (fileInput) {
    fileInput.multiple = !vendorId
    fileInput.click()
  }
}

function dragHasFiles(event: DragEvent): boolean {
  return Boolean(event.dataTransfer?.types.includes('Files'))
}

function guardFileDragDefault(event: DragEvent): void {
  if (dragHasFiles(event)) event.preventDefault()
}

function handleFileDragEnter(event: DragEvent): void {
  if (!dragHasFiles(event) || importBusy) return
  fileDragDepth += 1
}

function handleFileDragOver(event: DragEvent): void {
  if (!dragHasFiles(event)) return
  event.preventDefault()
  if (event.dataTransfer) event.dataTransfer.dropEffect = 'copy'
}

function handleFileDragLeave(event: DragEvent): void {
  if (!dragHasFiles(event)) return
  fileDragDepth = Math.max(0, fileDragDepth - 1)
}

function handleFileDrop(event: DragEvent): void {
  if (!dragHasFiles(event)) return
  event.preventDefault()
  fileDragDepth = 0
  importPluginFiles(Array.from(event.dataTransfer?.files ?? []))
}

function showPreview(value: PluginPreview, retry: () => void): void {
  if (locked(value.vendor_id)) {
    importQueue = []
    repairQueue = []
    toast.error(m.vendor_plugins_load_failed())
    return
  }
  toast.dismiss(progressToastId)
  retryPreview = retry
  preview = value
  previewPreviousSource = value.previous_version
    ? plugins.find((plugin) => plugin.vendor_id === value.vendor_id)?.source
    : undefined
  allowDataDiscard = false
  confirmError = undefined
  previewOpen = true
}

function setPreviewOpen(open: boolean): void {
  if (!open && confirming) return
  previewOpen = open
  if (!open) {
    previewGeneration++
    preview = undefined
    previewPreviousSource = undefined
    allowDataDiscard = false
    confirmError = undefined
    repairQueue = []
    retryPreview = undefined
    toast.dismiss(progressToastId)
    advanceImportQueue()
  }
}

function importPluginFiles(files: File[], vendorId?: string): void {
  const [first, ...rest] = files
  if (!first || importBusy) return
  importError = undefined
  importQueue = rest
  void importPlugin(first, vendorId)
}

function advanceImportQueue(): void {
  const [next, ...rest] = importQueue
  importQueue = rest
  if (next) void importPlugin(next)
}

async function importPlugin(file: File | undefined, vendorId?: string): Promise<void> {
  selectedFiles = undefined
  if (fileInput) fileInput.value = ''
  if (!file || importing) return
  const generation = beginPreview()

  let next: PluginPreview | undefined
  if (file.size > MAX_PLUGIN_BYTES) {
    importError = `${file.name}: ${m.vendor_plugins_file_too_large()}`
  } else {
    importing = true
    try {
      next = await admin.vendorPlugins.import(file)
    } catch (error) {
      if (generation === previewGeneration) importError = `${file.name}: ${localizeBackendErrorMessage(error)}`
    } finally {
      if (generation === previewGeneration) importing = false
    }
  }
  if (generation !== previewGeneration) return
  if (next) {
    if (vendorId && next.vendor_id !== vendorId) {
      importError = m.market_wrong_file({ expected: vendorId, actual: next.vendor_id })
      return
    }
    showPreview(next, () => void importPlugin(file, vendorId))
  } else {
    advanceImportQueue()
  }
}

function reviewBundled(pending: PluginPreview): void {
  if (importBusy || locked(pending.vendor_id)) return
  beginPreview()
  // 常驻的启动预览不会随连接删除而更新；重新读取影响范围，不能复用旧的阻塞清单。
  if (pending.retired_channel_providers?.length) void restoreBuiltin(pending.vendor_id)
  else showPreview(pending, () => void restoreBuiltin(pending.vendor_id))
}

function repairAll(): void {
  const [first, ...rest] = bundledRows.map((row) => row.vendorId)
  if (!first || importBusy) return
  repairQueue = rest
  void restoreBuiltin(first)
}
async function restoreBuiltin(vendorId: string): Promise<void> {
  if (importBusy || locked(vendorId)) return
  const generation = beginPreview()
  restoringVendorId = vendorId
  restoreError = undefined
  // 批次开始后仍可切换标签和筛选，进度与取消入口不依赖当前可见行。
  const row = rows.find((item) => item.vendorId === vendorId && isBundled(item))
  if (row && !detailOpen) {
    showProgress({
      name: rowName(row),
      version: row.bundled?.version ?? row.installed!.builtin_version!,
      svg: rowIcon(row),
      stage: m.vendor_plugins_restoring(),
      onCancel: () => {
        // 恢复接口只生成预览；取消后释放操作锁，迟到的响应不再有权修改下一批操作。
        if (generation !== previewGeneration || !restoringVendorId) return
        previewGeneration++
        restoringVendorId = undefined
        repairQueue = []
        toast.dismiss(progressToastId)
      },
    })
  }
  try {
    const result = await admin.vendorPlugins.restoreBuiltin(vendorId)
    if (generation === previewGeneration) showPreview(result, () => void restoreBuiltin(vendorId))
  } catch (error) {
    if (generation !== previewGeneration) return
    toast.dismiss(progressToastId)
    repairQueue = []
    restoreError = { vendorId, message: localizeBackendErrorMessage(error) }
  } finally {
    if (generation === previewGeneration) restoringVendorId = undefined
  }
}

function openUninstall(plugin: PluginSummary): void {
  if (importBusy || locked(plugin.vendor_id) || !canUninstall(plugin)) return
  beginPreview()
  uninstallTarget = plugin
  uninstallError = undefined
  uninstallOpen = true
}

function setUninstallOpen(open: boolean): void {
  if (uninstalling) return
  uninstallOpen = open
  if (!open) {
    uninstallTarget = undefined
    uninstallError = undefined
  }
}

async function refreshPluginRuntimeQueries(): Promise<void> {
  await Promise.all([
    queryClient.invalidateQueries({ queryKey: ['provider-descriptors'] }),
    queryClient.invalidateQueries({ queryKey: ['providers'] }),
    queryClient.invalidateQueries({ queryKey: ['provider-models'] }),
    queryClient.invalidateQueries({ queryKey: ['provider-allowances'] }),
    queryClient.invalidateQueries({ queryKey: ['provider-allowance'] }),
    queryClient.invalidateQueries({ queryKey: ['model-target-statuses'] }),
    queryClient.invalidateQueries({ queryKey: ['models'] }),
    queryClient.invalidateQueries({ queryKey: ['web-provider-kinds'] }),
    queryClient.invalidateQueries({ queryKey: ['web-providers'] }),
    queryClient.invalidateQueries({ queryKey: ['web-access-settings'] }),
    queryClient.invalidateQueries({ queryKey: ['web-search-config'] }),
    queryClient.invalidateQueries({ queryKey: ['web-search-external-routes'] }),
    queryClient.invalidateQueries({ queryKey: ['media-understanding-config'] }),
    queryClient.invalidateQueries({ queryKey: ['media-generation-config'] }),
    queryClient.invalidateQueries({ queryKey: ['media-generation-eligible-routes'] }),
    queryClient.invalidateQueries({ queryKey: ['oauth-session'] }),
  ])
}

async function uninstallPlugin(): Promise<void> {
  const target = uninstallTarget
  if (!target || locked(target.vendor_id) || uninstalling || !canUninstall(target)) return

  uninstalling = true
  uninstallError = undefined
  try {
    await sync.write('vendors', target.vendor_id, () => admin.vendorPlugins.uninstall(target.vendor_id))
    void refreshPluginRuntimeQueries()
    uninstallOpen = false
    uninstallTarget = undefined
    detailOpen = false
    toast.success(m.vendor_plugins_uninstalled())
  } catch (error) {
    if (pluginNeedsReload(error)) {
      uninstallOpen = false
      uninstallTarget = undefined
      detailOpen = false
      toast.error(localizeBackendErrorMessage(error))
    } else uninstallError = localizeBackendErrorMessage(error)
  } finally {
    uninstalling = false
  }
}

function retryQueuedImport(): void {
  if (!confirmError || !retryPreview || confirming || importing) return
  const retry = retryPreview
  retryPreview = undefined
  previewOpen = false
  preview = undefined
  confirmError = undefined
  retry()
}

async function confirmPreview(): Promise<void> {
  const current = preview
  if (!current || locked(current.vendor_id) || confirming || confirmError || applyBlocked) return
  const generation = previewGeneration

  confirming = true
  confirmError = undefined
  const plugin = { name: current.name, version: current.new_version, svg: current.icon_svg }
  startProgress()
  showProgress({ ...plugin, stage: m.vendor_plugins_preview_confirming() })
  try {
    const refreshed = await sync.write('vendors', current.vendor_id, () =>
      admin.vendorPlugins.confirm({
        preview_id: current.id,
        allow_data_discard: dataDiscardRequired ? allowDataDiscard : false,
      }),
    )
    void refreshPluginRuntimeQueries()
    if (!destroyed && generation === previewGeneration) {
      if (!refreshed) {
        importQueue = []
        repairQueue = []
      }
      previewOpen = false
      preview = undefined
      retryPreview = undefined
      showProgress({ ...plugin, stage: m.vendor_plugins_update_applied(), done: true, percent: 100 })
      const [next, ...rest] = repairQueue
      repairQueue = rest
      if (next) void restoreBuiltin(next)
      else advanceImportQueue()
    }
  } catch (error) {
    if (!destroyed && generation === previewGeneration) {
      if (pluginNeedsReload(error)) {
        previewOpen = false
        preview = undefined
        retryPreview = undefined
        detailOpen = false
        importQueue = []
        repairQueue = []
        allowDataDiscard = false
        toast.dismiss(progressToastId)
        toast.error(localizeBackendErrorMessage(error))
        return
      }
      const retry = retryPreview
      if (retry && !importQueue.length) {
        const installed = await pluginsQuery.refetch()
        if (destroyed || generation !== previewGeneration) return
        previewOpen = false
        preview = undefined
        detailOpen = false
        repairQueue = []
        retryPreview = undefined
        const retained =
          !installed.error &&
          installed.data?.some(
            (item) => item.vendor_id === current.vendor_id && item.version === current.previous_version,
          )
            ? current.previous_version
            : undefined
        showProgress({
          ...plugin,
          stage: localizeBackendErrorMessage(error),
          retained,
          onRetry: retryCurrentPreview(retry),
        })
      } else {
        // 确认可能已消费预览 ID。保留剩余文件，重试必须重新上传并审阅当前文件。
        toast.dismiss(progressToastId)
        confirmError = localizeBackendErrorMessage(error)
      }
    }
  } finally {
    confirming = false
  }
}

function networkPermissionContext(permission: PluginNetworkPermission): string[] {
  const context: string[] = []
  if (permission.provider_id) {
    context.push(m.vendor_plugins_preview_network_provider({ provider: permission.provider_id }))
  }
  if (permission.configuration_field) {
    context.push(m.vendor_plugins_preview_network_field({ field: permission.configuration_field }))
  }
  return context
}
</script>

{#snippet statusBadge(status: RowStatus)}
  {#if status.pending}
    <span class="inline-flex min-h-5 items-center gap-1.5 text-xs font-medium text-muted-foreground" role="status">
      <Spinner class="size-3.5" aria-hidden="true" />{status.label}
    </span>
  {:else}
    <StatusIndicator compact label={status.label} tone={status.tone} />
  {/if}
{/snippet}
{#snippet statusReason(row: MarketRow)}
  {@const release = rowRelease(row)}
  {@const automatic = rowAutoUpdate(row)}
  <!-- 自动更新可能被阻塞在不同于目录候选的版本。 -->
  {#if automatic?.target_version && automatic.target_version !== release?.version}
    <p class="mt-0.5 text-xs text-muted-foreground">
      {m.market_auto_update_target()}: <span class="font-technical tabular-nums">{automatic.target_version}</span>
    </p>
  {/if}
  {#if automatic?.reason}
    <p class="mt-0.5 text-xs text-muted-foreground">{localizeMarketplaceError(automatic.reason)}</p>
  {/if}
  {#if release && !release.compatible}
    <p class="mt-0.5 text-xs text-muted-foreground">
      {release.incompatibility ?? release.compatibility.host_version_req}
    </p>
  {/if}
{/snippet}
{#snippet menuLabel(title: string, description: string)}
  <span class="flex min-w-0 flex-col gap-0.5 wrap-anywhere">
    <span>{title}</span><span class="text-xs text-muted-foreground">{description}</span>
  </span>
{/snippet}
{#snippet pluginRow(row: MarketRow)}
  {@const current = attachedVersion(row)}
  {@const plugin = current ? row.installed : undefined}
  {@const release = rowRelease(row)}
  {@const status = rowStatus(row)}
  {@const builtin = isBundled(row)}
  {@const pending = plugin?.pending_update ?? row.bundled?.pending_update}
  {@const local = plugin?.source === 'local'}
  {@const sourceIssue = status.id.startsWith('source-') || status.id === 'conflict'}
  {@const marketAction = row.entry && release && row.vendorId !== 'base'}
  <li class="plugin-row" data-resource-row>
    <ProviderMark class="size-9" name={rowName(row)} svg={rowIcon(row)} logo={row.vendorId} />
    <div class="flex min-w-0 flex-col gap-1">
      <div class="flex flex-wrap items-center gap-x-2 gap-y-0.5">
        <button
          type="button"
          data-row-primary
          disabled={importBusy}
          class="min-w-0 cursor-pointer text-start font-medium wrap-anywhere"
          onclick={(event) => {
            detailTrigger = event.currentTarget
            detailKey = row.key
            detailOpen = true
          }}>
          {rowName(row)}
        </button>
        {@render statusBadge(status)}
      </div>
      <div class={cn('text-xs', sourceIssue ? 'text-warning' : 'text-muted-foreground')}>
        {#if builtin}
          {m.vendor_plugins_source_builtin()} · {row.vendorId}
        {:else if local}
          <span>{m.vendor_plugins_source_local()}</span> · {m.market_local_hint()}
        {:else}
          {#if row.source}{row.source.official ? m.plugin_sources_official() : m.market_external()} ·
          {/if}{repository(row)}
          {#if plugin?.origin && !sourceIssue}
            · {m.market_current_source()}{/if}
        {/if}
      </div>
      {@render statusReason(row)}
      {#if row.entry && row.installed && !current}
        <p class="text-xs text-muted-foreground">
          <CornerDownRightIcon class="me-1 inline size-3" aria-hidden="true" />{m.market_replacement({
            repository: row.installed.origin?.repository ?? sourceLabel(row.installed.source),
          })}
        </p>
      {/if}
    </div>
    <div class="plugin-actions flex min-w-0 flex-wrap items-center justify-end gap-2">
      {#if current || release || row.bundled}
        <span
          role="group"
          aria-label={current ? m.market_current_version() : m.market_candidate_version()}
          class="font-technical text-xs text-muted-foreground tabular-nums">
          {current ?? row.bundled?.version ?? release?.version}
        </span>
      {/if}
      {#if pending}
        <Button size="sm" disabled={importBusy || locked(row.vendorId)} onclick={() => reviewBundled(pending)}>
          {m.vendor_plugins_review_update()}
        </Button>
      {:else if marketAction && release && !builtin && (!row.installed || (plugin?.origin && row.entry?.update))}
        <Button size="sm" disabled={cannotPrepare(row, release)} onclick={() => prepare(row, release)}>
          {plugin ? m.market_update() : m.market_install()}
        </Button>
      {/if}
      <DropdownMenu.Root>
        <DropdownMenu.Trigger>
          {#snippet child({ props })}
            <Button {...props} variant="ghost" size="icon" aria-label={m.market_row_actions({ name: rowName(row) })}>
              <MoreHorizontalIcon />
            </Button>
          {/snippet}
        </DropdownMenu.Trigger>
        <DropdownMenu.Content class="w-64 max-w-[calc(100vw-2rem)]" align="end">
          <DropdownMenu.Group>
            {#if builtin || (plugin && canRestoreBuiltin(plugin))}
              <DropdownMenu.Item
                disabled={importBusy || locked(row.vendorId)}
                onSelect={() => void restoreBuiltin(row.vendorId)}>
                {@render menuLabel(
                  builtin ? m.market_repair() : m.vendor_plugins_restore_builtin(),
                  m.market_repair_hint(),
                )}
              </DropdownMenu.Item>
            {/if}
            {#if local}
              <DropdownMenu.Item
                disabled={importBusy || locked(row.vendorId)}
                onSelect={() => pickPluginFile(row.vendorId)}>
                {@render menuLabel(m.market_replace_file(), m.market_file_hint())}
              </DropdownMenu.Item>
            {:else if plugin?.origin && marketAction && release}
              {@const reinstall = row.entry?.releases.find((item) => item.version === current) ?? release}
              <DropdownMenu.Item disabled={cannotPrepare(row, reinstall)} onSelect={() => void prepare(row, reinstall)}>
                {@render menuLabel(m.market_reinstall(), m.market_reinstall_hint({ version: reinstall.version }))}
              </DropdownMenu.Item>
            {/if}
            {#if plugin || builtin}
              <DropdownMenu.Item disabled={importBusy || locked(row.vendorId)} onSelect={() => switchSource(row)}>
                {@render menuLabel(m.market_replace_source(), m.market_switch_hint())}
              </DropdownMenu.Item>
            {:else if row.installed && marketAction && release}
              <DropdownMenu.Item disabled={cannotPrepare(row, release)} onSelect={() => void prepare(row, release)}>
                {@render menuLabel(m.market_replace_source(), m.market_use_source({ repository: repository(row) }))}
              </DropdownMenu.Item>
            {/if}
            {#if row.source}
              <DropdownMenu.Item onSelect={() => void openExternalUrl(row.source!.url)}>
                {@render menuLabel(m.market_open_repository(), m.market_repository_hint())}
              </DropdownMenu.Item>
            {/if}
            {#if plugin && canUninstall(plugin)}
              <DropdownMenu.Separator />
              <DropdownMenu.Item
                variant="destructive"
                disabled={importBusy || locked(row.vendorId)}
                onSelect={() => openUninstall(plugin)}>
                {@render menuLabel(m.vendor_plugins_uninstall_action(), m.market_uninstall_hint())}
              </DropdownMenu.Item>
            {/if}
          </DropdownMenu.Group>
        </DropdownMenu.Content>
      </DropdownMenu.Root>
    </div>
  </li>
{/snippet}
{#snippet pageActions()}
  {#if marketQuery.data && enabledSources.length > 0}
    <span
      class="market-checked text-xs text-muted-foreground tabular-nums"
      title={latestCheckedAt != null ? formatLogTime(latestCheckedAt, localeState.current) : undefined}>
      {latestCheckedAt != null ? checkedLabel(latestCheckedAt) : m.market_never_checked()}
    </span>
  {/if}
  <div class="market-tools flex flex-wrap items-center gap-2">
    <Button
      variant="outline"
      disabled={checkingUpdates || sync.pending}
      aria-busy={checkingUpdates}
      onclick={refreshMarket}>
      {#if checkingUpdates}<Spinner data-icon="inline-start" />{:else}<RefreshCwIcon
          data-icon="inline-start" />{/if}{m.market_check_updates()}
    </Button>
    <Button variant="outline" onclick={() => (sourceOpen = true)}>{m.plugin_sources_title()}</Button>
    <DropdownMenu.Root>
      <DropdownMenu.Trigger>
        {#snippet child({ props })}
          <Button {...props} variant="outline" size="icon" aria-label={m.common_more_actions()}>
            <MoreHorizontalIcon />
          </Button>
        {/snippet}
      </DropdownMenu.Trigger>
      <DropdownMenu.Content class="w-48" align="end">
        <DropdownMenu.Item disabled={importBusy || sync.pending} onSelect={() => pickPluginFile()}>
          <UploadIcon />{m.vendor_plugins_import_title()}
        </DropdownMenu.Item>
      </DropdownMenu.Content>
    </DropdownMenu.Root>
  </div>
{/snippet}
<svelte:head><title>{m.vendor_plugins_title()} · Stravia</title></svelte:head>
<svelte:window ondragover={guardFileDragDefault} ondrop={guardFileDragDefault} />
<RoutePage
  resource="list"
  class="relative max-w-[920px] gap-4"
  role="group"
  aria-label={m.vendor_plugins_title()}
  ondragenter={handleFileDragEnter}
  ondragover={handleFileDragOver}
  ondragleave={handleFileDragLeave}
  ondrop={handleFileDrop}>
  <PageHeader title={m.vendor_plugins_title()} actions={pageActions} />
  {#if sync.failed}
    <RequestFailure message={m.vendor_plugins_load_failed()} retry={() => sync.reload()} />
  {/if}
  <input
    bind:this={fileInput}
    bind:files={selectedFiles}
    id="vendor-plugin-file"
    type="file"
    accept=".wasm,.wasm.zst,application/wasm,application/zstd"
    multiple
    class="hidden"
    onchange={() => importPluginFiles(Array.from(selectedFiles ?? []), replacementVendor)} />
  <Tabs.Root bind:value={() => tab, selectTab} class="min-w-0 gap-4">
    <div class="route-tab-bar">
      <Tabs.List variant="line" class="route-tabs" aria-label={m.vendor_plugins_title()}>
        <Tabs.Trigger value="all">{m.market_all()}</Tabs.Trigger>
        <Tabs.Trigger value="installed">{m.market_installed()}</Tabs.Trigger>
        <Tabs.Trigger value="updates">
          {m.market_updates()}
          {#if marketQuery.data && pluginsQuery.data}<Badge variant="outline">{updates.length}</Badge>{/if}
        </Tabs.Trigger>
      </Tabs.List>
    </div>
    <section class="route-section flex flex-col gap-4">
      {#if pluginsQuery.error}<RequestFailure
          title={m.vendor_plugins_load_failed()}
          message={localizeBackendErrorMessage(pluginsQuery.error)}
          retry={() => pluginsQuery.refetch()} />{/if}
      {#if marketQuery.error}<RequestFailure
          message={localizeBackendErrorMessage(marketQuery.error)}
          retry={() => marketQuery.refetch()} />{/if}
      {#if refreshError || importError}<Alert.Root variant="destructive">
          <CircleAlertIcon /><Alert.Description>{refreshError ?? importError}</Alert.Description>
        </Alert.Root>{/if}
      {#if restoreError}
        <RequestFailure title={m.vendor_plugins_restore_failed()} message={restoreError.message} />
      {/if}
      <ResourceToolbar
        {search}
        label={m.market_search()}
        resetExtraFilter={sourceFilter ? () => (sourceFilter = '') : undefined}>
        {#snippet extraFilter()}
          <SearchCombobox
            id="marketplace-source-filter"
            class="w-full min-w-0"
            value={sourceFilter}
            options={sources.map((source) => ({ value: source.id, label: source.repository }))}
            placeholder={m.market_all_sources()}
            ariaLabel={m.market_all_sources()}
            emptyText={m.market_no_results()}
            clearLabel={m.common_table_clear_filter()}
            onValueChange={(value: string) => (sourceFilter = value)} />
        {/snippet}
        {#snippet actions()}
          {#if sourceFilter}
            <Button variant="secondary" size="sm" class="min-w-0 max-w-full" onclick={() => (sourceFilter = '')}>
              <span class="truncate">
                {sources.find((item) => item.id === sourceFilter)?.repository ?? sourceFilter}
              </span>
              <XIcon data-icon="inline-end" aria-label={m.common_table_clear_filter()} />
            </Button>
          {/if}
        {/snippet}
      </ResourceToolbar>
      {#each sources.filter((source) => source.error || (source.enabled && !source.succeeded_at && !source.refreshing && !refreshing)) as source (source.id)}
        <p class={cn('flex items-center gap-1.5 text-sm', source.error ? 'text-warning' : 'text-muted-foreground')}>
          {#if source.error}<CircleAlertIcon class="size-4 shrink-0" aria-hidden="true" />{/if}{source.repository}: {source.error
            ? m.market_cached_error()
            : m.market_not_checked()}{#if source.succeeded_at}
            — {m.plugin_sources_last_success({
              date: formatLogTime(sourceTimestampMs(source.succeeded_at), localeState.current),
            })}{/if}
        </p>
      {/each}
      {#each PLUGIN_TABS as panel (panel)}
        <Tabs.Content value={panel}>
          {#if panel === tab}
            {#if pluginsQuery.isPending || (marketQuery.isPending && !search.rows.length)}
              <Skeleton class="h-20 w-full" />
            {:else if search.rows.length}
              <div class="flex flex-col gap-5">
                {#if managedRows.length}
                  <section>
                    <h2 class="mb-2 text-xs font-semibold text-muted-foreground">
                      {m.market_managed({ count: managedRows.length })}
                    </h2>
                    <ul class="plugin-list" aria-label={m.vendor_plugins_title()}>
                      {#each managedRows as row (row.key)}{@render pluginRow(row)}{/each}
                    </ul>
                  </section>
                {/if}
                {#if bundledRows.length}
                  <section>
                    <div class="mb-2 flex flex-wrap items-center gap-x-3 gap-y-1 text-xs text-muted-foreground">
                      <h2>
                        <Button variant="ghost" size="sm" aria-expanded={expanded} onclick={toggleBundled}>
                          <ChevronDownIcon
                            data-icon="inline-start"
                            class={cn('motion-safe:transition-transform', !expanded && '-rotate-90')} />
                          {m.market_builtin_count({ count: bundledRows.length })}
                        </Button>
                      </h2>
                      <span class="ms-auto">
                        {#if bundledRepository}{bundledRepository} ·
                        {/if}{bundledVersions} · {m.market_with_app()}
                      </span>
                      <Button variant="ghost" size="sm" disabled={importBusy || sync.pending} onclick={repairAll}>
                        {m.market_repair_all()}
                      </Button>
                    </div>
                    {#if expanded}
                      <ul class="plugin-list" aria-label={m.vendor_plugins_source_builtin()}>
                        {#each bundledRows as row (row.key)}{@render pluginRow(row)}{/each}
                      </ul>
                    {/if}
                  </section>
                {/if}
              </div>
            {:else if !pluginsQuery.error && !marketQuery.error}
              {#if search.active}
                <ResourceNoResults {search} />
              {:else}
                <div class="py-10 text-center text-muted-foreground">
                  {sourceFilter || tab !== 'all'
                    ? m.market_no_results()
                    : sources.length > 0 && sources.every((source) => source.error)
                      ? m.market_all_failed()
                      : m.market_empty()}
                  <Button variant="link" disabled={checkingUpdates || sync.pending} onclick={refreshMarket}>
                    {m.market_check_updates()}
                  </Button>
                </div>
              {/if}
            {/if}
          {/if}
        </Tabs.Content>
      {/each}
    </section>
  </Tabs.Root>
  {#if fileDragActive}<div
      class="pointer-events-none absolute inset-0 z-40 flex items-center justify-center rounded-lg border-2 border-dashed border-primary bg-background/90">
      {m.vendor_plugins_drop_hint()}
    </div>{/if}
</RoutePage>
<PluginSources bind:open={sourceOpen} />
<Dialog.Root
  open={Boolean(switchRow)}
  onOpenChange={(open) => {
    if (!open) switchKey = undefined
  }}>
  {#if switchRow}
    {@const target = switchRow}
    <Dialog.Layout class="sm:max-w-md">
      {#snippet header()}<Dialog.Title>{m.market_replace_source()} · {rowName(target)}</Dialog.Title>{/snippet}
      <div class="flex flex-col gap-2">
        {#each alternatives as option (option.key)}
          {@const release = rowRelease(option)}
          {#if release && option.vendorId !== 'base'}
            <Button
              variant="outline"
              class="h-auto whitespace-normal"
              disabled={cannotPrepare(option, release)}
              onclick={() => prepare(option, release)}>
              {repository(option)} · {release.version}
            </Button>
          {/if}
        {/each}
        <Button variant="outline" onclick={() => pickPluginFile(target.vendorId)}>
          <UploadIcon data-icon="inline-start" />{m.market_replace_file()}
        </Button>
        <Button
          variant="ghost"
          onclick={() => {
            switchKey = undefined
            sourceOpen = true
          }}>
          {m.plugin_sources_title()}
        </Button>
      </div>
    </Dialog.Layout>
  {/if}
</Dialog.Root>
<Sheet.Root bind:open={detailOpen}>
  <Sheet.Content
    bind:ref={detailContent}
    side="right"
    width="40rem"
    closeLabel={m.common_close()}
    onOpenAutoFocus={focusDetailClose}
    onCloseAutoFocus={(event: Event) => {
      if (detailTrigger?.isConnected) {
        event.preventDefault()
        detailTrigger.focus()
      }
    }}>
    {#if detailRow}{@const row = detailRow}{@const release = rowRelease(row)}
      <Sheet.Header><Sheet.Title class="wrap-anywhere">{rowName(row)}</Sheet.Title></Sheet.Header>
      <div class="route-overlay-body @container flex flex-col gap-6">
        <div class="flex flex-col gap-3">
          <div class="flex flex-wrap items-start gap-x-4 gap-y-2">
            <TechnicalValue class="text-xs text-muted-foreground" value={row.vendorId} copyable />
            <div class="min-w-0 wrap-anywhere">{@render statusBadge(rowStatus(row))}{@render statusReason(row)}</div>
          </div>
          {#if release?.description}<p class="text-pretty">{release.description}</p>{/if}
        </div>
        {#if row.source || release?.authors?.length}<dl class="market-detail-list">
            {#if row.source}
              <dt>{m.plugin_sources_repository()}</dt>
              <dd class="flex min-w-0 flex-wrap items-center gap-2">
                <button
                  type="button"
                  class="min-w-0 text-start wrap-anywhere text-primary underline-offset-4 hover:underline"
                  onclick={() => void openExternalUrl(row.source!.url)}>
                  {row.source.repository}
                </button>
                {#if row.source.official}<Badge variant="outline">{m.plugin_sources_official()}</Badge>{/if}
              </dd>
              <dt>{m.plugin_sources_fingerprint()}</dt>
              <dd class="min-w-0"><TechnicalValue value={row.source.fingerprint} copyable wrap /></dd>
            {/if}
            {#if release?.authors?.length}
              <dt>{m.market_authors()}</dt>
              <dd>{release.authors.join(', ')}</dd>
            {/if}
          </dl>{/if}
        {#if row.installed}<section class="flex flex-col gap-3" aria-labelledby="market-detail-installed">
            <h3 id="market-detail-installed" class="text-sm font-semibold">{m.market_installed()}</h3>
            <dl class="market-detail-list">
              <dt>{m.vendor_plugins_actual_version()}</dt>
              <dd class="font-technical tabular-nums">{row.installed.version}</dd>
              <dt>{m.vendor_plugins_source_label()}</dt>
              <dd class="min-w-0">
                {#if row.installed.origin}<span class="break-words">{row.installed.origin.repository}</span> ·
                  <button
                    type="button"
                    class="font-technical text-primary underline-offset-4 hover:underline"
                    onclick={() => void openExternalUrl(row.installed!.origin!.release_url)}>
                    {row.installed.origin.release_tag}
                  </button>{:else}{sourceLabel(row.installed.source)}{/if}
                {#if row.installed.source === 'local'}<p class="text-xs text-muted-foreground">
                    {m.market_local_unverified()}
                  </p>{/if}
              </dd>
              {#if row.installed.origin}
                <dt>{m.plugin_sources_fingerprint()}</dt>
                <dd class="min-w-0">
                  <TechnicalValue value={row.installed.origin.public_key_fingerprint} copyable wrap />
                </dd>
              {/if}
              {#if row.installed.digest}
                <dt>{m.market_component_digest()}</dt>
                <dd class="min-w-0"><TechnicalValue value={row.installed.digest} copyable wrap /></dd>
              {/if}
              {#if row.installed.builtin_version && row.installed.source !== 'builtin'}
                <dt>{m.vendor_plugins_bundled_version()}</dt>
                <dd class="font-technical tabular-nums">{row.installed.builtin_version}</dd>
              {/if}
              {#if row.installed.installed_at}
                <dt>{m.market_installed_at()}</dt>
                <dd class="font-technical tabular-nums">
                  {new Date(row.installed.installed_at).toLocaleString()}
                </dd>
              {/if}
            </dl>
          </section>{/if}
        {#if !row.installed && row.bundled}<section class="flex flex-col gap-3" aria-labelledby="market-detail-bundled">
            <h3 id="market-detail-bundled" class="text-sm font-semibold">{m.vendor_plugins_source_builtin()}</h3>
            <dl class="market-detail-list">
              <dt>{m.vendor_plugins_bundled_version()}</dt>
              <dd class="font-technical tabular-nums">{row.bundled.version}</dd>
            </dl>
            {#if row.bundled.pending_update}
              <p class="text-sm text-warning">{m.vendor_plugins_pending_builtin_update()}</p>
            {/if}
          </section>{/if}
        {#if row.entry}<section class="flex flex-col gap-3" aria-labelledby="market-detail-versions">
            <h3 id="market-detail-versions" class="text-sm font-semibold">{m.market_versions()}</h3>
            {#if row.entry.incomplete}<p class="text-sm text-warning">{m.market_incomplete()}</p>{/if}
            {#if row.entry.conflict}<p class="text-sm text-warning">{m.market_conflict()}</p>{/if}
            <ul class="divide-y border-y">
              {#each row.entry.releases as version (`${version.release_id}:${version.version}`)}<li
                  class="flex flex-wrap items-center justify-between gap-x-4 gap-y-2 py-2.5">
                  <div class="min-w-0">
                    <button
                      type="button"
                      class="font-technical wrap-anywhere text-primary tabular-nums underline-offset-4 hover:underline"
                      onclick={() => void openExternalUrl(version.release_url)}>
                      {version.version}
                    </button>
                    <span class="text-xs text-muted-foreground tabular-nums">
                      · {new Date(version.published_at).toLocaleDateString()} · {formatSize(version.artifact.size)}
                    </span>
                    {#if version.conflict}<p class="text-xs text-warning">{m.market_conflict()}</p>{/if}
                    {#if !version.compatible}<p class="text-xs text-warning">
                        {m.market_host_upgrade()}: {version.incompatibility ?? version.compatibility.host_version_req}
                      </p>{/if}
                  </div>
                  {#if row.vendorId !== 'base'}<Button
                      size="sm"
                      variant="outline"
                      disabled={cannotPrepare(row, version)}
                      onclick={() => prepare(row, version)}>
                      {m.market_install_version()}
                    </Button>{/if}
                </li>{/each}
            </ul>
          </section>{/if}
        {#if row.installed?.error}<RequestFailure message={row.installed.error} />{/if}
        {#if restoreError?.vendorId === row.vendorId}<RequestFailure message={restoreError.message} />{/if}
      </div>
      <Sheet.Footer class="border-t">
        {#if row.installed?.pending_update}<Button
            disabled={importBusy || locked(row.vendorId)}
            onclick={() => reviewBundled(row.installed!.pending_update!)}>
            {m.vendor_plugins_review_update()}
          </Button>{:else if !row.installed && row.bundled?.pending_update}<Button
            disabled={importBusy || locked(row.vendorId)}
            onclick={() => reviewBundled(row.bundled!.pending_update!)}>
            {m.vendor_plugins_review_update()}
          </Button>{/if}{#if row.installed && canRestoreBuiltin(row.installed)}<Button
            variant="outline"
            disabled={importBusy || locked(row.vendorId)}
            onclick={() => restoreBuiltin(row.vendorId)}>
            {m.vendor_plugins_restore_builtin()}
          </Button>{:else if !row.installed && row.bundled && !row.bundled.pending_update}<Button
            variant="outline"
            disabled={importBusy || locked(row.vendorId)}
            onclick={() => restoreBuiltin(row.vendorId)}>
            {m.vendor_plugins_restore_builtin()}
          </Button>{/if}{#if row.installed && canUninstall(row.installed)}<Button
            variant="outline"
            disabled={importBusy || locked(row.vendorId)}
            onclick={() => openUninstall(row.installed!)}>
            {m.vendor_plugins_uninstall_action()}
          </Button>{/if}
      </Sheet.Footer>
    {/if}
  </Sheet.Content>
</Sheet.Root>

<AlertDialog.Root bind:open={() => uninstallOpen, setUninstallOpen} pending={uninstalling}>
  {#if uninstallTarget}
    <AlertDialog.Content class="max-h-[calc(100svh-2rem)] overflow-y-auto sm:max-w-lg">
      <AlertDialog.Header>
        <AlertDialog.Title>
          {m.vendor_plugins_uninstall_title({ name: uninstallTarget.name })}
        </AlertDialog.Title>
        <AlertDialog.Description>{m.vendor_plugins_uninstall_description()}</AlertDialog.Description>
      </AlertDialog.Header>

      <div class="flex flex-col gap-3">
        <Alert.Root>
          <Alert.Title>{m.vendor_plugins_uninstall_retained_title()}</Alert.Title>
          <Alert.Description>{m.vendor_plugins_uninstall_retained_description()}</Alert.Description>
        </Alert.Root>
        <Alert.Root variant="warning">
          <CircleAlertIcon />
          <Alert.Title>{m.vendor_plugins_uninstall_interruptions_title()}</Alert.Title>
          <Alert.Description>{m.vendor_plugins_uninstall_interruptions_description()}</Alert.Description>
        </Alert.Root>
        {#if uninstallError}
          <RequestFailure title={m.vendor_plugins_uninstall_failed()} message={uninstallError} />
        {/if}
      </div>

      <AlertDialog.Footer>
        <AlertDialog.Cancel>{m.common_cancel()}</AlertDialog.Cancel>
        <AlertDialog.Action
          variant="destructive"
          disabled={locked(uninstallTarget.vendor_id)}
          onclick={() => void uninstallPlugin()}>
          {uninstalling ? m.vendor_plugins_uninstalling() : m.vendor_plugins_uninstall_confirm()}
        </AlertDialog.Action>
      </AlertDialog.Footer>
    </AlertDialog.Content>
  {/if}
</AlertDialog.Root>

<Dialog.Root bind:open={() => previewOpen, setPreviewOpen}>
  {#if preview}
    <Dialog.Layout class="sm:max-w-xl" showCloseButton={!confirming} onOpenAutoFocus={focusPreviewCancel}>
      {#snippet header()}
        <Dialog.Title>{m.vendor_plugins_preview_title()}</Dialog.Title>
        {#if repairQueue.length}<Dialog.Description>
            {m.market_repair_remaining({ count: repairQueue.length })}
          </Dialog.Description>{/if}
      {/snippet}

      <div class="@container flex flex-col gap-4">
        <div class="flex min-w-0 flex-col gap-3">
          <div class="flex flex-wrap items-center gap-x-3 gap-y-1">
            <ProviderMark
              class="size-7 rounded-md text-xs"
              name={preview.name}
              svg={preview.icon_svg}
              logo={preview.vendor_id} />
            <div class="min-w-0">
              <h2 class="wrap-anywhere font-medium">{preview.name}</h2>
              <p class="font-technical wrap-anywhere text-xs text-muted-foreground">{preview.vendor_id}</p>
            </div>
            <span class="ms-auto flex min-w-0 flex-wrap items-center gap-2 wrap-anywhere text-sm tabular-nums">
              {#if preview.is_downgrade}<Badge variant="destructive">{m.vendor_plugins_preview_downgrade()}</Badge>{/if}
              {preview.previous_version
                ? m.vendor_plugins_preview_version_change({
                    previous: preview.previous_version,
                    next: preview.new_version,
                  })
                : m.vendor_plugins_preview_new_install({ version: preview.new_version })}
            </span>
          </div>
          <dl class="market-detail-list">
            <dt>{m.vendor_plugins_source_label()}</dt>
            <dd class="min-w-0">
              {#if preview.origin}<span class="break-words">{preview.origin.repository}</span> ·
                <button
                  type="button"
                  class="font-technical text-primary underline-offset-4 hover:underline"
                  onclick={() => void openExternalUrl(preview!.origin!.release_url)}>
                  {preview.origin.release_tag}
                </button>{:else}{sourceLabel(preview.target_source)}{/if}
            </dd>
            {#if preview.origin}
              <dt>{m.plugin_sources_fingerprint()}</dt>
              <dd class="min-w-0">
                <TechnicalValue value={preview.origin.public_key_fingerprint} copyable />
              </dd>
            {/if}
            {#if previewSourceChanged}
              <dt>{m.market_previous_source()}</dt>
              <dd class="min-w-0 break-words">
                {preview.previous_origin?.repository ??
                  (previewPreviousSource ? sourceLabel(previewPreviousSource) : '')}
              </dd>
            {/if}
            <dt>{m.vendor_plugins_preview_author()}</dt>
            <dd>
              {preview.author ?? m.vendor_plugins_preview_author_unknown()}
              <p class="text-xs text-muted-foreground">{m.vendor_plugins_preview_author_unverified()}</p>
            </dd>
          </dl>
        </div>

        <div class="grid grid-cols-3 gap-2">
          <div class={cn('rounded-lg border p-3', networkChanges > 0 && 'border-warning/50')}>
            <p class="text-xs text-muted-foreground">{m.vendor_plugins_preview_impact_network()}</p>
            <p
              class={cn(
                'font-structural mt-1 text-base font-semibold tabular-nums',
                networkChanges > 0 && 'text-warning',
              )}>
              {networkTileValue}
            </p>
          </div>
          <div class={cn('rounded-lg border p-3', dataDiscardRequired && 'border-destructive/50')}>
            <p class="text-xs text-muted-foreground">{m.vendor_plugins_preview_impact_data()}</p>
            <p
              class={cn(
                'font-structural mt-1 text-base font-semibold tabular-nums',
                dataDiscardRequired && 'text-destructive',
              )}>
              {dataDiscardRequired
                ? m.vendor_plugins_preview_impact_data_count({ count: discardKindCount })
                : m.vendor_plugins_preview_impact_none()}
            </p>
          </div>
          <div
            class={cn(
              'rounded-lg border p-3',
              (preview.affected_bindings.length > 0 || sessionsCancelled) && 'border-warning/50',
            )}>
            <p class="text-xs text-muted-foreground">{m.vendor_plugins_preview_impact_scope()}</p>
            <p
              class={cn(
                'font-structural mt-1 text-base font-semibold',
                (preview.affected_bindings.length > 0 || sessionsCancelled) && 'text-warning',
              )}>
              {m.vendor_plugins_preview_scope_value({
                bindings: preview.affected_bindings.length,
                sessions: sessionsCancelled ? preview.affected_auth_sessions : 0,
              })}
            </p>
          </div>
        </div>

        {#if hasRisks}
          <section class="rounded-lg border border-warning/50 p-3" aria-labelledby="preview-risks-title">
            <h3 id="preview-risks-title" class="text-sm font-medium">
              {m.vendor_plugins_preview_risks_title()}
            </h3>
            <ul class="mt-2 flex flex-col gap-2.5 text-sm">
              {#if retiredConnections.length > 0}
                <li class="min-w-0">
                  <p class="font-medium">{m.vendor_plugins_retired_channels()}</p>
                  <ul class="mt-1 flex flex-col gap-1">
                    {#each retiredConnections as provider (provider.id)}
                      <li class="break-words">
                        {provider.name}
                        <span class="font-technical text-xs text-muted-foreground"> · {provider.id}</span>
                      </li>
                    {/each}
                  </ul>
                </li>
              {/if}
              {#each preview.discarded_data as discard (discard.provider.id)}
                <li class="min-w-0">
                  <p class="break-words">
                    <span class="font-medium">{discard.provider.name}</span>
                    <span class="font-technical text-xs text-muted-foreground"> · {discard.provider.id}</span>
                  </p>
                  <p class="mt-0.5 text-xs break-words text-muted-foreground">{discard.kinds.join(' · ')}</p>
                  {#if discard.recovery_actions.length > 0}
                    <p class="mt-0.5 text-xs break-words text-muted-foreground">
                      {m.vendor_plugins_preview_recovery_hint({ actions: discard.recovery_actions.join(' · ') })}
                    </p>
                  {/if}
                </li>
              {/each}
              {#if addedPermissions.length > 0}
                <li class="min-w-0">
                  <p class="font-medium">{m.vendor_plugins_preview_network_added_list()}</p>
                  <ul class="mt-1 flex flex-col gap-1">
                    {#each addedPermissions as permission (`${permission.origin}:${permission.provider_id ?? ''}:${permission.configuration_field ?? ''}`)}
                      {@const context = networkPermissionContext(permission)}
                      <li class="min-w-0">
                        <span class="font-technical text-xs break-all">{permission.origin}</span>
                        {#if context.length > 0}
                          <span class="text-xs text-muted-foreground"> · {context.join(' · ')}</span>
                        {/if}
                      </li>
                    {/each}
                  </ul>
                </li>
              {/if}
              {#if removedPermissions.length > 0}
                <li class="min-w-0">
                  <p class="font-medium">{m.vendor_plugins_preview_network_removed_list()}</p>
                  <ul class="mt-1 flex flex-col gap-1">
                    {#each removedPermissions as origin (origin)}
                      <li class="font-technical min-w-0 text-xs break-all">{origin}</li>
                    {/each}
                  </ul>
                </li>
              {/if}
              {#if preview.affected_bindings.length > 0}
                <li class="min-w-0">
                  <p class="font-medium">
                    {m.vendor_plugins_preview_binding_lost({ count: preview.affected_bindings.length })}
                  </p>
                  <ul class="mt-1 flex flex-col gap-1">
                    {#each preview.affected_bindings as binding (`${binding.route_id}:${binding.provider_id}:${binding.capability}:${binding.upstream_model}`)}
                      <li class="min-w-0 text-xs">
                        <span class="font-technical break-words">{bindingLabel(binding)}</span>
                        <span class="text-muted-foreground"> · {capabilityLabel(binding.capability)}</span>
                      </li>
                    {/each}
                  </ul>
                  {#if !retiredConnections.length}
                    <p class="mt-1 text-xs text-muted-foreground">{m.vendor_plugins_preview_binding_warning()}</p>
                  {/if}
                </li>
              {/if}
              {#if preview.cancels_active_operations}
                <li class="min-w-0">
                  <p class="font-medium">
                    {m.vendor_plugins_preview_operations_cancelled({ count: preview.active_operations })}
                  </p>
                  <p class="mt-0.5 text-xs text-muted-foreground">
                    {m.vendor_plugins_preview_cancellation_limit()}
                  </p>
                </li>
              {/if}
              {#if sessionsCancelled}
                <li class="min-w-0">
                  <p class="font-medium">
                    {m.vendor_plugins_preview_auth_sessions_cancelled({ count: preview.affected_auth_sessions })}
                  </p>
                </li>
              {/if}
              {#if preview.affected_providers.length > 0 && !preview.inherits_credentials}
                <li class="min-w-0">
                  <p class="font-medium">{m.vendor_plugins_preview_credentials_not_inherited()}</p>
                </li>
              {/if}
            </ul>
          </section>
        {/if}

        {#if safeNotes.length > 0}
          <p class="text-xs text-muted-foreground">
            <span class="font-medium text-foreground">{m.vendor_plugins_preview_unaffected_label()}</span>
            · {safeNotes.join(' · ')}
          </p>
        {/if}

        {#if retainedPermissions.length > 0}
          <div class="min-w-0 text-xs" data-slot="plugin-retained-network">
            <p class="font-medium">{m.vendor_plugins_preview_network_retained_list()}</p>
            <ul class="mt-1 flex flex-col gap-1">
              {#each retainedPermissions as permission (`${permission.origin}:${permission.provider_id ?? ''}:${permission.configuration_field ?? ''}`)}
                {@const context = networkPermissionContext(permission)}
                <li class="min-w-0">
                  <span class="font-technical break-all">{permission.origin}</span>
                  {#if context.length > 0}
                    <span class="text-muted-foreground"> · {context.join(' · ')}</span>
                  {/if}
                </li>
              {/each}
            </ul>
          </div>
        {/if}

        {#if dataDiscardRequired}
          <div class="flex items-start gap-3 rounded-lg border border-warning/40 p-3">
            <Checkbox id="allow-plugin-data-discard" bind:checked={allowDataDiscard} disabled={confirming} />
            <Label for="allow-plugin-data-discard" class="leading-5 font-normal">
              {m.vendor_plugins_preview_allow_data_discard()}
            </Label>
          </div>
        {/if}

        {#if confirmError}
          <RequestFailure title={m.vendor_plugins_preview_failed()} message={confirmError} />
        {/if}
      </div>

      {#snippet footer()}
        <Button bind:ref={previewCancel} variant="outline" disabled={confirming} onclick={() => setPreviewOpen(false)}>
          {m.common_cancel()}
        </Button>
        {#if confirmError}
          <Button onclick={retryQueuedImport}>{m.common_retry()}</Button>
        {:else}
          <Button
            disabled={confirming || applyBlocked || !preview || locked(preview.vendor_id)}
            aria-busy={confirming}
            onclick={confirmPreview}>
            {#if confirming}<Spinner data-icon="inline-start" />{/if}
            {confirming
              ? m.vendor_plugins_preview_confirming()
              : preview?.origin
                ? m.market_confirm_install({ name: preview.name, version: preview.new_version })
                : m.vendor_plugins_preview_confirm()}
          </Button>
        {/if}
      {/snippet}
    </Dialog.Layout>
  {/if}
</Dialog.Root>

<style>
.plugin-list {
  background: color-mix(in srgb, var(--card) 84%, transparent);
  backdrop-filter: blur(14px);
  border: 1px solid var(--border);
  border-radius: 0.75rem;
  box-shadow: 0 2px 10px color-mix(in srgb, var(--foreground) 5%, transparent);
}
.plugin-row {
  display: grid;
  grid-template-columns: 2.25rem minmax(0, 1fr) fit-content(40%);
  align-items: center;
  gap: 0.75rem;
  padding: 0.6875rem 0.875rem;
  font-size: 0.875rem;
}
.plugin-row + .plugin-row {
  border-top: 1px solid var(--border);
}
.plugin-row:hover {
  background: color-mix(in srgb, var(--accent) 48%, transparent);
}
.plugin-row:first-child {
  border-radius: 0.75rem 0.75rem 0 0;
}
.plugin-row:last-child {
  border-end-start-radius: 0.75rem;
  border-end-end-radius: 0.75rem;
}
@container route-page (width < 32rem) {
  .plugin-row {
    grid-template-columns: 2.25rem minmax(0, 1fr);
    gap: 0.25rem 0.625rem;
    padding: 0.75rem;
  }
  .plugin-actions {
    grid-column: 2;
    justify-content: start;
  }
}
@container route-page (width < 48rem) {
  :global(.route-page-header):has(.market-tools) {
    flex-direction: row;
    gap: 0.5rem;
    align-items: center;
  }
  :global(.route-page-header > div):has(> .market-tools) {
    display: contents;
  }
  .market-checked {
    order: 1;
    width: 100%;
  }
  .market-tools {
    flex: 1 1 auto;
    justify-content: flex-end;
  }
  .market-tools :global(button:not([aria-label])) {
    flex: auto;
    white-space: normal;
    height: auto;
    min-height: var(--resource-control-height);
  }
}

/* 详情里的标签与值成对排列；窄 Sheet 时改为上下堆叠，避免长指纹挤压标签列。 */
.market-detail-list {
  overflow-wrap: anywhere;
  display: grid;
  grid-template-columns: minmax(7rem, max-content) minmax(0, 1fr);
  gap: 0.5rem 1rem;
  align-items: baseline;
  font-size: 0.8125rem;
}
.market-detail-list :global(dt) {
  color: var(--muted-foreground);
  font-size: 0.75rem;
}
@container (max-width: 26rem) {
  .market-detail-list {
    grid-template-columns: minmax(0, 1fr);
    gap: 0.125rem;
  }
  .market-detail-list :global(dd) {
    margin-bottom: 0.5rem;
  }
}
</style>
