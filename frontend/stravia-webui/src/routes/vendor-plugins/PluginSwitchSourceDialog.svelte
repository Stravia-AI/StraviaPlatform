<script lang="ts">
import * as m from '#lib/paraglide/messages.js'
import UploadIcon from '@lucide/svelte/icons/upload'
import type { MarketplaceRelease } from '#lib/types.js'
import { Button } from '#lib/components/ui/button/index.js'
import * as Dialog from '#lib/components/ui/dialog/index.js'
import { repository, rowName, rowRelease, type MarketRow } from './marketplace-rows.js'

interface Props {
  row: MarketRow | undefined
  alternatives: readonly MarketRow[]
  cannotPrepare: (row: MarketRow, release: MarketplaceRelease) => boolean
  onClose: () => void
  onPrepare: (row: MarketRow, release: MarketplaceRelease) => void
  onPickFile: (vendorId: string) => void
  onOpenSources: () => void
}

let { row: switchRow, alternatives, cannotPrepare, onClose, onPrepare, onPickFile, onOpenSources }: Props = $props()
</script>

<Dialog.Root
  open={Boolean(switchRow)}
  onOpenChange={(open) => {
    if (!open) onClose()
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
              onclick={() => onPrepare(option, release)}>
              {repository(option)} · {release.version}
            </Button>
          {/if}
        {/each}
        <Button variant="outline" onclick={() => onPickFile(target.vendorId)}>
          <UploadIcon data-icon="inline-start" />{m.market_replace_file()}
        </Button>
        <Button
          variant="ghost"
          onclick={() => {
            onClose()
            onOpenSources()
          }}>
          {m.plugin_sources_title()}
        </Button>
      </div>
    </Dialog.Layout>
  {/if}
</Dialog.Root>
