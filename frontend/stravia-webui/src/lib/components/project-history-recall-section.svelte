<script lang="ts">
import * as m from '#lib/paraglide/messages.js'
import { useQueryClient } from '@tanstack/svelte-query'
import { toast } from 'svelte-sonner'

import { admin } from '#lib/admin-client.js'
import { localizeBackendErrorMessage } from '#lib/backend-error.js'
import type {
  EffectiveHistoryRecallView,
  EffectiveProjectConfigView,
  FeatureOverrideMode,
} from '#lib/types.js'
import StatusIndicator from '#lib/components/status-indicator.svelte'
import { Badge } from '#lib/components/ui/badge/index.js'
import { Button } from '#lib/components/ui/button/index.js'
import * as Card from '#lib/components/ui/card/index.js'
import { Switch } from '#lib/components/ui/switch/index.js'

interface Props {
  projectId: string
  historyRecall: EffectiveHistoryRecallView
  onUpdated?: (updated: EffectiveProjectConfigView) => void
}

let { projectId, historyRecall, onUpdated }: Props = $props()

const queryClient = useQueryClient()

let mode = $state<FeatureOverrideMode>('inherit')
let enabled = $state(false)
let saving = $state(false)
let syncedKey = $state('')

$effect(() => {
  const key = `${projectId}:${historyRecall.mode}:${historyRecall.effective.enabled}`
  if (key === syncedKey) return
  mode = historyRecall.mode
  enabled = historyRecall.effective.enabled
  syncedKey = key
})

async function save(): Promise<void> {
  saving = true
  try {
    const updated = await admin.projects.features.updateHistoryRecall(
      projectId,
      mode === 'inherit' ? { mode: 'inherit' } : { mode: 'override', config: { enabled } },
    )
    queryClient.setQueryData(['project-effective-config', projectId], updated)
    syncedKey = `${projectId}:${updated.history_recall.mode}:${updated.history_recall.effective.enabled}`
    onUpdated?.(updated)
    toast.success(m.projects_features_saved())
  } catch (error) {
    toast.error(localizeBackendErrorMessage(error))
  } finally {
    saving = false
  }
}
</script>

<Card.Root>
  <Card.Header>
    <div class="flex flex-wrap items-center justify-between gap-2">
      <div>
        <Card.Title>{m.projects_features_history_recall_title()}</Card.Title>
        <Card.Description>{m.projects_features_history_recall_description()}</Card.Description>
      </div>
      <div class="flex items-center gap-2">
        <Badge variant="outline">
          {historyRecall.mode === 'inherit'
            ? m.projects_features_mode_inherit()
            : m.projects_features_mode_override()}
        </Badge>
        <StatusIndicator
          tone={historyRecall.effective.enabled ? 'healthy' : 'neutral'}
          label={historyRecall.effective.enabled ? m.common_enabled_status() : m.common_disabled_status()} />
      </div>
    </div>
  </Card.Header>
  <Card.Content class="space-y-4">
    <div class="flex flex-wrap gap-2">
      <Button
        type="button"
        size="sm"
        variant={mode === 'inherit' ? 'default' : 'outline'}
        onclick={() => (mode = 'inherit')}>
        {m.projects_features_mode_inherit()}
      </Button>
      <Button
        type="button"
        size="sm"
        variant={mode === 'override' ? 'default' : 'outline'}
        onclick={() => (mode = 'override')}>
        {m.projects_features_mode_override()}
      </Button>
    </div>

    {#if mode === 'inherit'}
      <p class="text-sm text-muted-foreground">
        {m.projects_features_inherit_summary({
          status: (historyRecall.global_enabled ?? historyRecall.effective.enabled)
            ? m.common_enabled_status()
            : m.common_disabled_status(),
        })}
      </p>
    {:else}
      <div class="flex items-center justify-between gap-4">
        <div class="text-sm font-medium">{m.common_enabled_status()}</div>
        <Switch id="proj-history-recall-enabled" bind:checked={enabled} />
      </div>
    {/if}

    <div class="flex justify-end">
      <Button type="button" size="sm" disabled={saving} onclick={save}>
        {m.common_save()}
      </Button>
    </div>
  </Card.Content>
</Card.Root>
