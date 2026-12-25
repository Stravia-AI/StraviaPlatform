<script lang="ts">
import * as m from '#lib/paraglide/messages.js'
import { snapshot } from '$app/navigation'
import { page } from '$app/state'
import { onDestroy, onMount } from 'svelte'
import { createQuery, useQueryClient } from '@tanstack/svelte-query'
import CircleAlertIcon from '@lucide/svelte/icons/circle-alert'
import MoreHorizontalIcon from '@lucide/svelte/icons/more-horizontal'
import RefreshCwIcon from '@lucide/svelte/icons/refresh-cw'
import UploadIcon from '@lucide/svelte/icons/upload'
import XIcon from '@lucide/svelte/icons/x'
import { admin } from '#lib/admin-client.js'
import { localizeBackendErrorMessage } from '#lib/backend-error.js'
import { formatLogTime } from '#lib/format.js'
import { localeState } from '#lib/localization.svelte.js'
import { pluginSync } from '#lib/plugin-sync.js'
import { createResourceSearch } from '#lib/resource-search.svelte.js'
import type { MarketplaceRelease, PluginSummary } from '#lib/types.js'
import { syncQueryParams } from '#lib/url-query-nav.js'
import { parseEnumParam } from '#lib/url-query-state.js'
import { cn } from '#lib/utils.js'
import { readViewState, writeViewState } from '#lib/view-state-storage.js'
import PageHeader from '#lib/components/page-header.svelte'
import RequestFailure from '#lib/components/request-failure.svelte'
import ResourceNoResults from '#lib/components/resource-no-results.svelte'
import ResourceToolbar from '#lib/components/resource-toolbar.svelte'
import RoutePage from '#lib/components/route-page.svelte'
import SearchCombobox from '#lib/components/search-combobox.svelte'
import * as Alert from '#lib/components/ui/alert/index.js'
import { Badge } from '#lib/components/ui/badge/index.js'
import { Button } from '#lib/components/ui/button/index.js'
import * as DropdownMenu from '#lib/components/ui/dropdown-menu/index.js'
import { Skeleton } from '#lib/components/ui/skeleton/index.js'
import { Spinner } from '#lib/components/ui/spinner/index.js'
import * as Tabs from '#lib/components/ui/tabs/index.js'
import PluginDetailSheet from './PluginDetailSheet.svelte'
import PluginListSection from './PluginListSection.svelte'
import PluginPreviewDialog from './PluginPreviewDialog.svelte'
import PluginSources from './PluginSources.svelte'
import PluginSwitchSourceDialog from './PluginSwitchSourceDialog.svelte'
import PluginUninstallDialog from './PluginUninstallDialog.svelte'
import {
  attachedVersion,
  buildMarketRows,
  checkedLabel,
  hasUpdate,
  isBundled,
  parseVendorPluginsView,
  PLUGIN_TABS,
  repository,
  rowAutoUpdate,
  rowName,
  rowRelease,
  rowStatus,
  sharesOfficialRow,
  sourceLabel,
  sourceTimestampMs,
  sourceType,
  VIEW_STORAGE_KEY,
  type MarketRow,
  type PluginTab,
  type VendorPluginsSnapshot,
} from './marketplace-rows.js'
import { createPluginWorkflow } from './plugin-workflow.svelte.js'

const queryClient = useQueryClient()
const pluginsQuery = createQuery(() => ({ queryKey: ['vendor-plugins'], queryFn: admin.vendorPlugins.list }))
const sync = pluginSync(queryClient)

let fileInput = $state<HTMLInputElement | null>(null)
let selectedFiles = $state<FileList>()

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
let detailOpen = $state(false)
let detailTrigger = $state<HTMLElement>()
let detailKey = $state<string>()
let switchKey = $state<string>()
let listExpanded = $state(false)
let resultsExpanded = $state(true)
let checkedNow = $state(Date.now())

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

onMount(() => {
  const timer = setInterval(() => (checkedNow = Date.now()), 30_000)
  return () => clearInterval(timer)
})

const plugins = $derived(pluginsQuery.data ?? [])
const sources = $derived(marketQuery.data?.sources ?? [])
const autoUpdates = $derived(marketQuery.data?.auto_updates)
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

const rows = $derived(
  buildMarketRows(marketQuery.data?.entries ?? [], marketQuery.data?.bundled ?? [], sources, plugins),
)
const repositoryRows = $derived(
  sourceFilter
    ? rows.filter((row) => (row.entry?.source_id ?? row.installed?.origin?.source_id) === sourceFilter)
    : rows,
)
const updates = $derived(repositoryRows.filter((row) => hasUpdate(row, autoUpdates)))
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
      rowAutoUpdate(row, autoUpdates)?.target_version,
      rowStatus(row, autoUpdates).label,
    ].join(' '),
  filters: () => {
    const statuses: Record<string, string> = {}
    for (const row of scopedRows) {
      const { id, label } = rowStatus(row, autoUpdates)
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
        values: (row) => rowStatus(row, autoUpdates).id,
        options: Object.entries(statuses).map(([id, label]) => ({ id, label })),
      },
    ]
  },
})

const bundledRows = $derived(search.rows.filter(isBundled))
const managedRows = $derived(search.rows.filter((row) => !isBundled(row)))
const bundledRepository = $derived(sources.find((source) => source.official)?.repository)
const bundledVersions = $derived(
  [...new Set(bundledRows.map((row) => row.installed?.builtin_version ?? row.bundled?.version))].join(', '),
)
const filtered = $derived(search.active || tab === 'updates' || Boolean(sourceFilter))
const expanded = $derived(filtered ? resultsExpanded : listExpanded)
const detailRow = $derived(rows.find((row) => row.key === detailKey))
const switchRow = $derived(rows.find((row) => row.key === switchKey))
const alternatives = $derived(
  rows.filter(
    (row) =>
      row.vendorId === switchRow?.vendorId &&
      row.entry &&
      row.entry.source_id !== switchRow?.installed?.origin?.source_id,
  ),
)

const workflow = createPluginWorkflow({
  queryClient,
  sync,
  pluginsData: () => pluginsQuery.data,
  marketData: () => marketQuery.data,
  rows: () => rows,
  bundledRows: () => bundledRows,
  detailOpen: () => detailOpen,
  closeDetail: () => (detailOpen = false),
  closeSwitchDialog: () => (switchKey = undefined),
  refetchPlugins: () => pluginsQuery.refetch(),
  clearFileInput: () => {
    selectedFiles = undefined
    if (fileInput) fileInput.value = ''
  },
})

onDestroy(workflow.destroy)

function toggleBundled(): void {
  if (filtered) resultsExpanded = !resultsExpanded
  else listExpanded = !listExpanded
}

function pickPluginFile(vendorId?: string): void {
  if (!workflow.prepareFilePicker(vendorId)) return
  if (fileInput) {
    fileInput.multiple = !vendorId
    fileInput.click()
  }
}

function openDetail(row: MarketRow, trigger: HTMLElement): void {
  detailTrigger = trigger
  detailKey = row.key
  detailOpen = true
}
</script>

{#snippet pageActions()}
  {#if marketQuery.data && enabledSources.length > 0}
    <span
      class="market-checked text-xs text-muted-foreground tabular-nums"
      title={latestCheckedAt != null ? formatLogTime(latestCheckedAt, localeState.current) : undefined}>
      {latestCheckedAt != null
        ? checkedLabel(latestCheckedAt, checkedNow, localeState.current)
        : m.market_never_checked()}
    </span>
  {/if}
  <div class="market-tools flex flex-wrap items-center gap-2">
    <Button
      variant="outline"
      disabled={workflow.checkingUpdates || sync.pending}
      aria-busy={workflow.checkingUpdates}
      onclick={() => void workflow.refreshMarket()}>
      {#if workflow.checkingUpdates}<Spinner data-icon="inline-start" />{:else}<RefreshCwIcon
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
        <DropdownMenu.Item disabled={workflow.importBusy || sync.pending} onSelect={() => pickPluginFile()}>
          <UploadIcon />{m.vendor_plugins_import_title()}
        </DropdownMenu.Item>
      </DropdownMenu.Content>
    </DropdownMenu.Root>
  </div>
{/snippet}

<svelte:head><title>{m.vendor_plugins_title()} · Stravia</title></svelte:head>
<svelte:window ondragover={workflow.guardFileDragDefault} ondrop={workflow.guardFileDragDefault} />

<RoutePage
  resource="list"
  class="relative max-w-[920px] gap-4"
  role="group"
  aria-label={m.vendor_plugins_title()}
  ondragenter={workflow.handleFileDragEnter}
  ondragover={workflow.handleFileDragOver}
  ondragleave={workflow.handleFileDragLeave}
  ondrop={workflow.handleFileDrop}>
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
    onchange={() => workflow.importPluginFiles(Array.from(selectedFiles ?? []), workflow.replacementVendor)} />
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
      {#if workflow.refreshError || workflow.importError}<Alert.Root variant="destructive">
          <CircleAlertIcon /><Alert.Description>{workflow.refreshError ?? workflow.importError}</Alert.Description>
        </Alert.Root>{/if}
      {#if workflow.restoreError}
        <RequestFailure title={m.vendor_plugins_restore_failed()} message={workflow.restoreError.message} />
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
      {#each sources.filter((source) => source.error || (source.enabled && !source.succeeded_at && !source.refreshing && !workflow.refreshing)) as source (source.id)}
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
              <PluginListSection
                {managedRows}
                {bundledRows}
                {bundledRepository}
                {bundledVersions}
                {expanded}
                importBusy={workflow.importBusy}
                syncPending={sync.pending}
                {autoUpdates}
                locked={workflow.locked}
                cannotPrepare={workflow.cannotPrepare}
                onToggleBundled={toggleBundled}
                onRepairAll={workflow.repairAll}
                onOpenDetail={openDetail}
                onReviewBundled={workflow.reviewBundled}
                onPrepare={(row: MarketRow, release: MarketplaceRelease) => void workflow.prepare(row, release)}
                onRestoreBuiltin={(vendorId: string) => void workflow.restoreBuiltin(vendorId)}
                onPickPluginFile={pickPluginFile}
                onSwitchSource={(row: MarketRow) => {
                  switchKey = row.key
                }}
                onOpenUninstall={workflow.openUninstall} />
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
                  <Button
                    variant="link"
                    disabled={workflow.checkingUpdates || sync.pending}
                    onclick={() => void workflow.refreshMarket()}>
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
  {#if workflow.fileDragActive}<div
      class="pointer-events-none absolute inset-0 z-40 flex items-center justify-center rounded-lg border-2 border-dashed border-primary bg-background/90">
      {m.vendor_plugins_drop_hint()}
    </div>{/if}
</RoutePage>

<PluginSources bind:open={sourceOpen} />

<PluginSwitchSourceDialog
  row={switchRow}
  {alternatives}
  cannotPrepare={workflow.cannotPrepare}
  onClose={() => (switchKey = undefined)}
  onPrepare={(row: MarketRow, release: MarketplaceRelease) => void workflow.prepare(row, release)}
  onPickFile={pickPluginFile}
  onOpenSources={() => (sourceOpen = true)} />

<PluginDetailSheet
  bind:open={detailOpen}
  row={detailRow}
  trigger={detailTrigger}
  {autoUpdates}
  importBusy={workflow.importBusy}
  restoreError={workflow.restoreError}
  locked={workflow.locked}
  cannotPrepare={workflow.cannotPrepare}
  onPrepare={(row: MarketRow, release: MarketplaceRelease) => void workflow.prepare(row, release)}
  onReviewBundled={workflow.reviewBundled}
  onRestoreBuiltin={(vendorId: string) => void workflow.restoreBuiltin(vendorId)}
  onOpenUninstall={workflow.openUninstall} />

<PluginUninstallDialog
  open={workflow.uninstallOpen}
  target={workflow.uninstallTarget}
  uninstalling={workflow.uninstalling}
  error={workflow.uninstallError}
  locked={workflow.locked}
  onOpenChange={workflow.setUninstallOpen}
  onConfirm={() => void workflow.uninstallPlugin()} />

<PluginPreviewDialog
  open={workflow.previewOpen}
  preview={workflow.preview}
  previewPreviousSource={workflow.previewPreviousSource}
  repairQueueCount={workflow.repairQueueCount}
  confirming={workflow.confirming}
  confirmError={workflow.confirmError}
  bind:allowDataDiscard={workflow.allowDataDiscard}
  locked={workflow.locked}
  onOpenChange={workflow.setPreviewOpen}
  onRetry={workflow.retryQueuedImport}
  onConfirm={() => void workflow.confirmPreview()} />

<style>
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
</style>
