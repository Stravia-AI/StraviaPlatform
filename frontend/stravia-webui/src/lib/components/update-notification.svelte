<script lang="ts">
import * as m from '#lib/paraglide/messages.js'
import DownloadIcon from '@lucide/svelte/icons/download'
import FileTextIcon from '@lucide/svelte/icons/file-text'
import XIcon from '@lucide/svelte/icons/x'

import * as Alert from '#lib/components/ui/alert/index.js'
import { Button } from '#lib/components/ui/button/index.js'
import type { AvailableUpdate } from '#lib/product-update.js'

let {
  update,
  downloadSupported,
  onDismiss,
  onDownload,
  onViewNotes,
  onSkip,
}: {
  update: AvailableUpdate
  downloadSupported: boolean
  onDismiss: () => void
  onDownload: () => void
  onViewNotes: () => void
  onSkip: () => void
} = $props()
</script>

<Alert.Root role="status" class="w-full">
  <Alert.Title class="pr-8">{m.settings_update_notification_title()}</Alert.Title>
  <Button
    type="button"
    class="absolute top-2 right-2"
    size="icon-sm"
    variant="ghost"
    aria-label={m.common_close()}
    onclick={onDismiss}>
    <XIcon />
  </Button>
  <Alert.Description>
    <p>{m.settings_update_notification_body({ version: update.version })}</p>
    <div class="flex flex-wrap items-center gap-2">
      {#if downloadSupported && update.download_available}
        <Button type="button" size="sm" onclick={onDownload}>
          <DownloadIcon data-icon="inline-start" />{m.settings_update_download()}
        </Button>
        <Button type="button" variant="outline" size="sm" onclick={onViewNotes}>
          {m.settings_update_whats_new()}
        </Button>
      {:else}
        <Button type="button" size="sm" onclick={onViewNotes}>
          <FileTextIcon data-icon="inline-start" />{m.settings_update_view_release()}
        </Button>
      {/if}
      <Button type="button" variant="ghost" size="sm" onclick={onSkip}>
        {m.settings_update_skip()}
      </Button>
    </div>
  </Alert.Description>
</Alert.Root>
