import { needsRebase } from '#lib/resource-writes.js'
import * as m from '#lib/paraglide/messages.js'
import type { QueryClient } from '@tanstack/svelte-query'
import type { ComponentProps } from 'svelte'
import { toast } from 'svelte-sonner'
import { admin } from '#lib/admin-client.js'
import { localizeBackendErrorMessage, localizeMarketplaceError } from '#lib/backend-error.js'
import { type pluginSync } from '#lib/plugin-sync.js'
import { INTERACTIVE_TOAST_OPTIONS } from '#lib/components/ui/sonner/options.js'
import type {
  MarketplaceProgress,
  MarketplaceRelease,
  MarketplaceView,
  PluginPreview,
  PluginSource,
  PluginSummary,
} from '#lib/types.js'
import PluginProgressNotification from './PluginProgressNotification.svelte'
import {
  canUninstall,
  formatSize,
  hostBlocksRelease,
  isBundled,
  MAX_PLUGIN_BYTES,
  progressLabel,
  rowIcon,
  rowName,
  type MarketRow,
} from './marketplace-rows.js'

type PluginSyncController = ReturnType<typeof pluginSync>

interface Options {
  queryClient: QueryClient
  sync: PluginSyncController
  pluginsData: () => PluginSummary[] | undefined
  marketData: () => MarketplaceView | undefined
  rows: () => MarketRow[]
  bundledRows: () => MarketRow[]
  detailOpen: () => boolean
  closeDetail: () => void
  closeSwitchDialog: () => void
  refetchPlugins: () => Promise<{ data?: PluginSummary[]; error: unknown }>
  clearFileInput: () => void
}

async function refreshPluginRuntimeQueries(queryClient: QueryClient): Promise<void> {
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

function dragHasFiles(event: DragEvent): boolean {
  return Boolean(event.dataTransfer?.types.includes('Files'))
}

/** 统一编排插件页面的市场刷新、安装预检、文件导入、内置恢复、卸载、确认预览与进度通知生命周期。 */
export function createPluginWorkflow({
  queryClient,
  sync,
  pluginsData,
  marketData,
  rows,
  bundledRows,
  detailOpen,
  closeDetail,
  closeSwitchDialog,
  refetchPlugins,
  clearFileInput,
}: Options) {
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
  let preparing = $state(false)
  let progress = $state<MarketplaceProgress>()
  let repairQueue = $state.raw<string[]>([])
  let refreshError = $state<string>()
  let refreshing = $state(false)

  let replacementVendor: string | undefined
  let retryPreview: (() => void) | undefined
  let previewGeneration = 0
  let abort: AbortController | undefined
  let destroyed = false
  let progressToastId = 'plugin-install-progress'

  const plugins = $derived(pluginsData() ?? [])
  const lockedVendors = $derived(sync.lockedVendors(marketData(), plugins))
  const checkingUpdates = $derived(refreshing || Boolean(marketData()?.refreshing))
  const fileDragActive = $derived(fileDragDepth > 0)
  const importBusy = $derived(
    importing || previewOpen || importQueue.length > 0 || preparing || !!restoringVendorId || uninstallOpen,
  )

  function locked(id: string): boolean {
    return sync.vendors.has(id) || sync.vendors.has('*') || lockedVendors.has(id)
  }

  function cannotPrepare(row: MarketRow, release: MarketplaceRelease): boolean {
    return (
      !pluginsData() ||
      locked(row.vendorId) ||
      importBusy ||
      !row.source?.enabled ||
      !!row.source.error ||
      release.conflict ||
      !release.compatible ||
      hostBlocksRelease(row, release, marketData()?.auto_updates)
    )
  }

  function startProgress(): void {
    toast.dismiss(progressToastId)
    progressToastId = `plugin-install-progress-${Date.now()}`
  }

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
    closeSwitchDialog()
    const controller = new AbortController()
    closeDetail()
    preparing = true
    progress = undefined
    abort = controller
    const plugin = { name: rowName(row), version: release.version, svg: rowIcon(row) }
    const onCancel = () => controller.abort()
    const retry = () => {
      const latest = rows().find((item) => item.key === row.key)
      const candidate = latest?.entry?.releases.find((item) => item.version === release.version)
      if (latest && candidate && !cannotPrepare(latest, candidate)) void prepare(latest, candidate)
      else toast.error(m.market_error_preview_expired())
    }
    showProgress({ ...plugin, stage: progressLabel(progress), onCancel })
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
          showProgress({ ...plugin, stage: progressLabel(progress), bytes, percent, onCancel })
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

  function prepareFilePicker(vendorId?: string): boolean {
    if (importBusy) return false
    importError = undefined
    replacementVendor = vendorId
    closeSwitchDialog()
    return true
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
    clearFileInput()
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
    const [first, ...rest] = bundledRows().map((row) => row.vendorId)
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
    const row = rows().find((item) => item.vendorId === vendorId && isBundled(item))
    if (row && !detailOpen()) {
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

  async function uninstallPlugin(): Promise<void> {
    const target = uninstallTarget
    if (!target || locked(target.vendor_id) || uninstalling || !canUninstall(target)) return

    uninstalling = true
    uninstallError = undefined
    try {
      await sync.write('vendors', target.vendor_id, () => admin.vendorPlugins.uninstall(target.vendor_id))
      void refreshPluginRuntimeQueries(queryClient)
      uninstallOpen = false
      uninstallTarget = undefined
      closeDetail()
      toast.success(m.vendor_plugins_uninstalled())
    } catch (error) {
      if (needsRebase(error)) {
        uninstallOpen = false
        uninstallTarget = undefined
        closeDetail()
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
    const dataDiscardRequired = (current?.discarded_data.length ?? 0) > 0
    const retiredConnections = current?.retired_channel_providers ?? []
    const applyBlocked = retiredConnections.length > 0 || (dataDiscardRequired && !allowDataDiscard)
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
      void refreshPluginRuntimeQueries(queryClient)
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
        if (needsRebase(error)) {
          previewOpen = false
          preview = undefined
          retryPreview = undefined
          closeDetail()
          importQueue = []
          repairQueue = []
          allowDataDiscard = false
          toast.dismiss(progressToastId)
          toast.error(localizeMarketplaceError(error))
          return
        }
        const retry = retryPreview
        if (retry && !importQueue.length) {
          const installed = await refetchPlugins()
          if (destroyed || generation !== previewGeneration) return
          previewOpen = false
          preview = undefined
          closeDetail()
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
            stage: localizeMarketplaceError(error),
            retained,
            onRetry: retryCurrentPreview(retry),
          })
        } else {
          // 确认可能已消费预览 ID。保留剩余文件，重试必须重新上传并审阅当前文件。
          toast.dismiss(progressToastId)
          confirmError = localizeMarketplaceError(error)
        }
      }
    } finally {
      confirming = false
    }
  }

  function destroy(): void {
    destroyed = true
    previewGeneration++
    abort?.abort()
    toast.dismiss(progressToastId)
  }

  return {
    get fileDragActive() {
      return fileDragActive
    },
    get importBusy() {
      return importBusy
    },
    get importError() {
      return importError
    },
    get refreshError() {
      return refreshError
    },
    get refreshing() {
      return refreshing
    },
    get checkingUpdates() {
      return checkingUpdates
    },
    get restoreError() {
      return restoreError
    },
    get preview() {
      return preview
    },
    get previewPreviousSource() {
      return previewPreviousSource
    },
    get previewOpen() {
      return previewOpen
    },
    get confirmError() {
      return confirmError
    },
    get confirming() {
      return confirming
    },
    get allowDataDiscard() {
      return allowDataDiscard
    },
    set allowDataDiscard(value: boolean) {
      allowDataDiscard = value
    },
    get repairQueueCount() {
      return repairQueue.length
    },
    get uninstallTarget() {
      return uninstallTarget
    },
    get uninstallOpen() {
      return uninstallOpen
    },
    get uninstalling() {
      return uninstalling
    },
    get uninstallError() {
      return uninstallError
    },
    get replacementVendor() {
      return replacementVendor
    },
    locked,
    cannotPrepare,
    refreshMarket,
    prepare,
    prepareFilePicker,
    guardFileDragDefault,
    handleFileDragEnter,
    handleFileDragOver,
    handleFileDragLeave,
    handleFileDrop,
    importPluginFiles,
    reviewBundled,
    repairAll,
    restoreBuiltin,
    openUninstall,
    setUninstallOpen,
    uninstallPlugin,
    setPreviewOpen,
    retryQueuedImport,
    confirmPreview,
    destroy,
  }
}
