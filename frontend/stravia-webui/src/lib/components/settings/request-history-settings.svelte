<script lang="ts">
import * as m from '#lib/paraglide/messages.js'
import { createQuery, useQueryClient } from '@tanstack/svelte-query'
import { toast } from 'svelte-sonner'

import { admin } from '#lib/admin-client.js'
import { localizeBackendErrorMessage } from '#lib/backend-error.js'
import InlineSettingInput from '#lib/components/inline-setting-input.svelte'
import RequestFailure from '#lib/components/request-failure.svelte'
import SettingRow from '#lib/components/setting-row.svelte'
import SettingsSection from '#lib/components/settings/settings-section.svelte'
import { Skeleton } from '#lib/components/ui/skeleton/index.js'
import { Switch } from '#lib/components/ui/switch/index.js'

const queryClient = useQueryClient()
const retentionQuery = createQuery(() => ({
  queryKey: ['setting', 'log_retention_days'],
  queryFn: () => admin.settings.get('log_retention_days'),
}))
const historyRecallQuery = createQuery(() => ({
  queryKey: ['history-recall-config'],
  queryFn: () => admin.historyRecall.getConfig(),
}))

const retention = $derived(retentionQuery.data === undefined ? undefined : (retentionQuery.data || '7').trim())
let historyRecallSaving = $state(false)

function validate(draft: string): string | undefined {
  const value = Number(draft.trim())
  return Number.isInteger(value) && value >= 1 && value <= 365
    ? undefined
    : m.settings_retention_must_whole_number_between_1_365()
}

async function save(next: string): Promise<string> {
  const value = String(Number.parseInt(next, 10))
  await admin.settings.set('log_retention_days', value)
  queryClient.setQueryData(['setting', 'log_retention_days'], value)
  return value
}

async function toggleHistoryRecall(checked: boolean): Promise<void> {
  if (historyRecallSaving) return
  historyRecallSaving = true
  try {
    const saved = await admin.historyRecall.updateConfig({ enabled: checked })
    queryClient.setQueryData(['history-recall-config'], saved)
    void queryClient.invalidateQueries({ queryKey: ['project-effective-config'] })
    toast.success(m.settings_history_recall_saved())
  } catch (error) {
    toast.error(localizeBackendErrorMessage(error))
  } finally {
    historyRecallSaving = false
  }
}
</script>

<SettingsSection id="logs" title={m.settings_history_retention()}>
  {#if retentionQuery.error}
    <div class="p-4">
      <RequestFailure
        title={m.settings_some_settings_not_loaded()}
        message={localizeBackendErrorMessage(retentionQuery.error)}
        retry={() => void retentionQuery.refetch()}
        retrying={retentionQuery.isFetching} />
    </div>
  {:else if retention !== undefined}
    <SettingRow
      title={m.settings_retention_period_days()}
      labelFor="log-retention"
      hint={m.settings_history_retention_description()}
      controlSize="number">
      {#snippet children({ titleId })}
        <InlineSettingInput
          id="log-retention"
          type="number"
          min={1}
          max={365}
          labelledby={titleId}
          value={retention}
          {validate}
          onSave={save} />
      {/snippet}
    </SettingRow>
  {:else}
    <div class="p-4" aria-busy="true"><Skeleton class="h-9" /></div>
  {/if}

  {#if historyRecallQuery.data !== undefined}
    <SettingRow
      title={m.settings_history_recall_default_title()}
      description={m.settings_history_recall_default_description()}
      layout="inline">
      {#snippet children({ titleId, descriptionId })}
        <Switch
          id="history-recall-global-default"
          aria-labelledby={titleId}
          aria-describedby={descriptionId}
          checked={historyRecallQuery.data.enabled}
          disabled={historyRecallSaving}
          onCheckedChange={(checked: boolean) => void toggleHistoryRecall(checked)} />
      {/snippet}
    </SettingRow>
  {:else if !historyRecallQuery.error}
    <div class="p-4" aria-busy="true"><Skeleton class="h-9" /></div>
  {/if}
</SettingsSection>
