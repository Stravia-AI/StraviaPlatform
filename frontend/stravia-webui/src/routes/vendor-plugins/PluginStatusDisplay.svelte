<script lang="ts">
import * as m from '#lib/paraglide/messages.js'
import { localizeMarketplaceError } from '#lib/backend-error.js'
import StatusIndicator from '@dawnroof/ui/components/status-indicator'
import { Spinner } from '#lib/components/ui/spinner/index.js'
import { rowAutoUpdate, rowRelease, type AutoUpdateList, type MarketRow, type RowStatus } from './marketplace-rows.js'

interface Props {
  status: RowStatus
  row?: MarketRow
  autoUpdates?: AutoUpdateList
  showReason?: boolean
}

let { status, row, autoUpdates, showReason = false }: Props = $props()

const release = $derived(row ? rowRelease(row) : undefined)
const automatic = $derived(row ? rowAutoUpdate(row, autoUpdates) : undefined)
</script>

{#if status.pending}
  <span class="inline-flex min-h-5 items-center gap-1.5 text-xs font-medium text-muted-foreground" role="status">
    <Spinner class="size-3.5" aria-hidden="true" />{status.label}
  </span>
{:else}
  <StatusIndicator compact label={status.label} tone={status.tone} />
{/if}
{#if showReason && row}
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
{/if}
