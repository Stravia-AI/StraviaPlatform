<script lang="ts">
import * as m from '#lib/paraglide/messages.js'
import ChevronDownIcon from '@lucide/svelte/icons/chevron-down'
import CornerDownRightIcon from '@lucide/svelte/icons/corner-down-right'
import MoreHorizontalIcon from '@lucide/svelte/icons/more-horizontal'
import { openExternalUrl } from '#lib/open-external.js'
import type { MarketplaceRelease, PluginPreview, PluginSummary } from '#lib/types.js'
import { cn } from '#lib/utils.js'
import ProviderMark from '#lib/components/provider-mark.svelte'
import { Button } from '#lib/components/ui/button/index.js'
import * as DropdownMenu from '#lib/components/ui/dropdown-menu/index.js'
import PluginStatusDisplay from './PluginStatusDisplay.svelte'
import {
  attachedVersion,
  canRestoreBuiltin,
  canUninstall,
  isBundled,
  repository,
  rowAutoUpdate,
  rowIcon,
  rowName,
  rowRelease,
  rowStatus,
  sourceLabel,
  type AutoUpdateList,
  type MarketRow,
} from './marketplace-rows.js'
import { localizeMarketplaceError } from '#lib/backend-error.js'

interface Props {
  managedRows: readonly MarketRow[]
  bundledRows: readonly MarketRow[]
  bundledRepository: string | undefined
  bundledVersions: string
  expanded: boolean
  importBusy: boolean
  syncPending: boolean
  autoUpdates: AutoUpdateList | undefined
  locked: (vendorId: string) => boolean
  cannotPrepare: (row: MarketRow, release: MarketplaceRelease) => boolean
  onToggleBundled: () => void
  onRepairAll: () => void
  onOpenDetail: (row: MarketRow, trigger: HTMLElement) => void
  onReviewBundled: (pending: PluginPreview) => void
  onPrepare: (row: MarketRow, release: MarketplaceRelease) => void
  onRestoreBuiltin: (vendorId: string) => void
  onPickPluginFile: (vendorId: string) => void
  onSwitchSource: (row: MarketRow) => void
  onOpenUninstall: (plugin: PluginSummary) => void
}

let {
  managedRows,
  bundledRows,
  bundledRepository,
  bundledVersions,
  expanded,
  importBusy,
  syncPending,
  autoUpdates,
  locked,
  cannotPrepare,
  onToggleBundled,
  onRepairAll,
  onOpenDetail,
  onReviewBundled,
  onPrepare,
  onRestoreBuiltin,
  onPickPluginFile,
  onSwitchSource,
  onOpenUninstall,
}: Props = $props()
</script>

{#snippet menuLabel(title: string, description: string)}
  <span class="flex min-w-0 flex-col gap-0.5 wrap-anywhere">
    <span>{title}</span><span class="text-xs text-muted-foreground">{description}</span>
  </span>
{/snippet}

{#snippet statusReason(row: MarketRow)}
  {@const release = rowRelease(row)}
  {@const automatic = rowAutoUpdate(row, autoUpdates)}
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

{#snippet pluginRow(row: MarketRow)}
  {@const current = attachedVersion(row)}
  {@const plugin = current ? row.installed : undefined}
  {@const release = rowRelease(row)}
  {@const status = rowStatus(row, autoUpdates)}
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
          onclick={(event) => onOpenDetail(row, event.currentTarget)}>
          {rowName(row)}
        </button>
        <PluginStatusDisplay {status} />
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
        <Button size="sm" disabled={importBusy || locked(row.vendorId)} onclick={() => onReviewBundled(pending)}>
          {m.vendor_plugins_review_update()}
        </Button>
      {:else if marketAction && release && !builtin && (!row.installed || (plugin?.origin && row.entry?.update))}
        <Button size="sm" disabled={cannotPrepare(row, release)} onclick={() => onPrepare(row, release)}>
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
                onSelect={() => onRestoreBuiltin(row.vendorId)}>
                {@render menuLabel(
                  builtin ? m.market_repair() : m.vendor_plugins_restore_builtin(),
                  m.market_repair_hint(),
                )}
              </DropdownMenu.Item>
            {/if}
            {#if local}
              <DropdownMenu.Item
                disabled={importBusy || locked(row.vendorId)}
                onSelect={() => onPickPluginFile(row.vendorId)}>
                {@render menuLabel(m.market_replace_file(), m.market_file_hint())}
              </DropdownMenu.Item>
            {:else if plugin?.origin && marketAction && release}
              {@const reinstall = row.entry?.releases.find((item) => item.version === current) ?? release}
              <DropdownMenu.Item disabled={cannotPrepare(row, reinstall)} onSelect={() => onPrepare(row, reinstall)}>
                {@render menuLabel(m.market_reinstall(), m.market_reinstall_hint({ version: reinstall.version }))}
              </DropdownMenu.Item>
            {/if}
            {#if plugin || builtin}
              <DropdownMenu.Item disabled={importBusy || locked(row.vendorId)} onSelect={() => onSwitchSource(row)}>
                {@render menuLabel(m.market_replace_source(), m.market_switch_hint())}
              </DropdownMenu.Item>
            {:else if row.installed && marketAction && release}
              <DropdownMenu.Item disabled={cannotPrepare(row, release)} onSelect={() => onPrepare(row, release)}>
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
                onSelect={() => onOpenUninstall(plugin)}>
                {@render menuLabel(m.vendor_plugins_uninstall_action(), m.market_uninstall_hint())}
              </DropdownMenu.Item>
            {/if}
          </DropdownMenu.Group>
        </DropdownMenu.Content>
      </DropdownMenu.Root>
    </div>
  </li>
{/snippet}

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
          <Button variant="ghost" size="sm" aria-expanded={expanded} onclick={onToggleBundled}>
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
        <Button variant="ghost" size="sm" disabled={importBusy || syncPending} onclick={onRepairAll}>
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
</style>
