<script lang="ts">
import * as m from '#lib/paraglide/messages.js'
import type { ProviderModelDetail, ProviderModelSelectionPolicy, VendorCapability } from '#lib/types.js'
import type { ProviderModelSubmission } from '#lib/components/price-form.js'

import ProviderModelEditor from '#lib/components/provider-model-editor.svelte'
import { Badge } from '#lib/components/ui/badge/index.js'
import { Button } from '#lib/components/ui/button/index.js'
import * as Sheet from '#lib/components/ui/sheet/index.js'
import { Spinner } from '#lib/components/ui/spinner/index.js'

interface Props {
  channelCapabilities: readonly VendorCapability[]
  open?: boolean
  detail?: ProviderModelDetail
  draft: boolean
  loading: boolean
  saving: boolean
  customCurrency: { symbol: string } | null
  onOpenChange: (open: boolean) => void
  onClose: () => void
  onSave: (submission: ProviderModelSubmission) => void
  onSelectionChange: (policy: ProviderModelSelectionPolicy) => void
  onRestore: (fields: string[]) => void
  onDirtyChange: (dirty: boolean) => void
  saveError?: string
}

let {
  channelCapabilities,
  open = false,
  detail,
  draft,
  loading,
  saving,
  customCurrency,
  onOpenChange,
  onClose,
  onSave,
  onSelectionChange,
  onRestore,
  onDirtyChange,
  saveError = '',
}: Props = $props()

let editor = $state<{ submit: () => void }>()
</script>

<Sheet.Root bind:open={() => open, onOpenChange}>
  <Sheet.Content
    side="right"
    width="960px"
    class="provider-model-drawer"
    locked={saving}
    closeLabel={m.provider_model_catalog_close_model_editor()}>
    {#if detail}
      <Sheet.Header class="border-b pr-14">
        <Sheet.Title class="truncate">{detail.metadata.name || detail.id}</Sheet.Title>
        <Sheet.Description class="break-all font-technical">{detail.id}</Sheet.Description>
        <div class="flex flex-wrap gap-2">
          <Badge variant={detail.available ? 'secondary' : 'outline'}>
            {detail.available ? m.model_specification_available() : m.common_unavailable()}
          </Badge>
          <Badge variant="outline">
            {detail.source_kind === 'manual' ? m.common_added_manually() : m.common_synced()}
          </Badge>
        </div>
      </Sheet.Header>
      <div class="route-overlay-body" data-provider-model-scroll-owner>
        {#if loading}
          <div class="grid min-h-72 place-items-center"><Spinner /></div>
        {:else}
          <ProviderModelEditor
            {channelCapabilities}
            bind:this={editor}
            {detail}
            {draft}
            disabled={saving}
            {customCurrency}
            {saveError}
            {onSave}
            {onSelectionChange}
            {onRestore}
            {onDirtyChange} />
        {/if}
      </div>
      <Sheet.Footer>
        <Button variant="outline" onclick={onClose} disabled={saving}>{m.common_cancel()}</Button>
        <Button onclick={() => editor?.submit()} disabled={saving}>
          {#if saving}<Spinner data-icon="inline-start" />{/if}
          {m.common_add_model()}
        </Button>
      </Sheet.Footer>
    {/if}
  </Sheet.Content>
</Sheet.Root>
