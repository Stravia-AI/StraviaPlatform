<script lang="ts">
import * as m from '#lib/paraglide/messages.js'
import { createQuery } from '@tanstack/svelte-query'
import { createSettingWrite } from './setting-write.js'

import { admin } from '#lib/admin-client.js'
import { localizeBackendErrorMessage } from '#lib/backend-error.js'
import InlineSettingInput from '#lib/components/inline-setting-input.svelte'
import RequestFailure from '#lib/components/request-failure.svelte'
import SettingRow from '#lib/components/setting-row.svelte'
import SettingsSection from '#lib/components/settings/settings-section.svelte'
import ClearHistoryDialog from '#lib/components/clear-history-dialog.svelte'
import { Button } from '#lib/components/ui/button/index.js'
import { Skeleton } from '#lib/components/ui/skeleton/index.js'

let clearOpen = $state(false)
const queryKey = ['setting', 'log_retention_days'] as const
const retentionQuery = createQuery(() => ({
  queryKey,
  queryFn: ({ signal }) => admin.settings.get('log_retention_days', signal),
}))

const retention = $derived(
  retentionQuery.data?.setting.key === 'log_retention_days' ? String(retentionQuery.data.setting.value) : undefined,
)

function validate(draft: string): string | undefined {
  const value = Number(draft.trim())
  return Number.isInteger(value) && value >= 1 && value <= 365
    ? undefined
    : m.settings_retention_must_whole_number_between_1_365()
}

const save = createSettingWrite(queryKey, async (next: string) => {
  return admin.settings.set(retentionQuery.data!.revision, { key: 'log_retention_days', value: Number(next) })
})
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
  {/if}
  {#if retention !== undefined}
    <SettingRow
      title={m.settings_retention_period_days()}
      labelFor="log-retention"
      description={m.settings_history_retention_description()}
      controlSize="number">
      {#snippet children({ titleId, descriptionId })}
        <InlineSettingInput
          id="log-retention"
          type="number"
          min={1}
          max={365}
          labelledby={titleId}
          describedby={descriptionId}
          value={retention}
          {validate}
          onSave={async (next: string) => {
            await save(next)
            return String(Number(next))
          }} />
      {/snippet}
    </SettingRow>
  {:else if retentionQuery.isPending}
    <div class="p-4" aria-busy="true"><Skeleton class="h-9" /></div>
  {/if}
  <SettingRow title={m.common_request_history()} description={m.settings_clear_scope()}>
    <Button variant="outline" size="sm" onclick={() => (clearOpen = true)}>{m.observation_clear_history()}</Button>
  </SettingRow>
</SettingsSection>

<ClearHistoryDialog bind:open={clearOpen} />
