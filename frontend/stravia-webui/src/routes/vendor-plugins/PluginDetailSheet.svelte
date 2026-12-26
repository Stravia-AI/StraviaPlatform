<script lang="ts">
import * as m from '#lib/paraglide/messages.js'
import { openExternalUrl } from '#lib/open-external.js'
import type { MarketplaceRelease, PluginPreview, PluginSummary } from '#lib/types.js'
import RequestFailure from '#lib/components/request-failure.svelte'
import TechnicalValue from '#lib/components/technical-value.svelte'
import { Badge } from '#lib/components/ui/badge/index.js'
import { Button } from '#lib/components/ui/button/index.js'
import * as Sheet from '#lib/components/ui/sheet/index.js'
import PluginStatusDisplay from './PluginStatusDisplay.svelte'
import {
  canRestoreBuiltin,
  canUninstall,
  formatSize,
  rowName,
  rowRelease,
  rowStatus,
  sourceLabel,
  type AutoUpdateList,
  type MarketRow,
} from './marketplace-rows.js'

interface Props {
  open: boolean
  row: MarketRow | undefined
  trigger: HTMLElement | undefined
  autoUpdates: AutoUpdateList | undefined
  importBusy: boolean
  restoreError: { vendorId: string; message: string } | undefined
  locked: (vendorId: string) => boolean
  cannotPrepare: (row: MarketRow, release: MarketplaceRelease) => boolean
  onPrepare: (row: MarketRow, release: MarketplaceRelease) => void
  onReviewBundled: (pending: PluginPreview) => void
  onRestoreBuiltin: (vendorId: string) => void
  onOpenUninstall: (plugin: PluginSummary) => void
}

let {
  open = $bindable(false),
  row: detailRow,
  trigger: detailTrigger,
  autoUpdates,
  importBusy,
  restoreError,
  locked,
  cannotPrepare,
  onPrepare,
  onReviewBundled,
  onRestoreBuiltin,
  onOpenUninstall,
}: Props = $props()

let detailContent = $state<HTMLElement | null>(null)

// 默认初始焦点会落在首个 TechnicalValue 的 Tooltip 触发器上：脚本聚焦会弹出气泡遮住内容，并让第一次 Escape 只关气泡。
function focusDetailClose(event: Event): void {
  event.preventDefault()
  requestAnimationFrame(() => detailContent?.querySelector<HTMLElement>('[data-slot="sheet-close"]')?.focus())
}
</script>

<Sheet.Root bind:open>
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
    {#if detailRow}
      {@const row = detailRow}
      {@const release = rowRelease(row)}
      <Sheet.Header><Sheet.Title class="wrap-anywhere">{rowName(row)}</Sheet.Title></Sheet.Header>
      <div class="route-overlay-body @container flex flex-col gap-6">
        <div class="flex flex-col gap-3">
          <div class="flex flex-wrap items-start gap-x-4 gap-y-2">
            <TechnicalValue class="text-xs text-muted-foreground" value={row.vendorId} copyable />
            <div class="min-w-0 wrap-anywhere">
              <PluginStatusDisplay status={rowStatus(row, autoUpdates)} {row} {autoUpdates} showReason />
            </div>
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
                      onclick={() => onPrepare(row, version)}>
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
            onclick={() => onReviewBundled(row.installed!.pending_update!)}>
            {m.vendor_plugins_review_update()}
          </Button>{:else if !row.installed && row.bundled?.pending_update}<Button
            disabled={importBusy || locked(row.vendorId)}
            onclick={() => onReviewBundled(row.bundled!.pending_update!)}>
            {m.vendor_plugins_review_update()}
          </Button>{/if}{#if row.installed && canRestoreBuiltin(row.installed)}<Button
            variant="outline"
            disabled={importBusy || locked(row.vendorId)}
            onclick={() => onRestoreBuiltin(row.vendorId)}>
            {m.vendor_plugins_restore_builtin()}
          </Button>{:else if !row.installed && row.bundled && !row.bundled.pending_update}<Button
            variant="outline"
            disabled={importBusy || locked(row.vendorId)}
            onclick={() => onRestoreBuiltin(row.vendorId)}>
            {m.vendor_plugins_restore_builtin()}
          </Button>{/if}{#if row.installed && canUninstall(row.installed)}<Button
            variant="outline"
            disabled={importBusy || locked(row.vendorId)}
            onclick={() => onOpenUninstall(row.installed!)}>
            {m.vendor_plugins_uninstall_action()}
          </Button>{/if}
      </Sheet.Footer>
    {/if}
  </Sheet.Content>
</Sheet.Root>

<style>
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
