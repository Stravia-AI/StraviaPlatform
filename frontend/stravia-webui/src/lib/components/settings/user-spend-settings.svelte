<script lang="ts">
import { createQuery, useQueryClient } from '@tanstack/svelte-query'
import { toast } from 'svelte-sonner'
import { admin } from '#lib/admin-client.js'
import { localizeBackendErrorMessage } from '#lib/backend-error.js'
import RequestFailure from '#lib/components/request-failure.svelte'
import SettingRow from '#lib/components/setting-row.svelte'
import SettingsSection from '#lib/components/settings/settings-section.svelte'
import FormSheet from '#lib/components/form-sheet.svelte'
import SpendFields from '#lib/components/spend-fields.svelte'
import SpendSummary from '#lib/components/spend-summary.svelte'
import * as AlertDialog from '#lib/components/ui/alert-dialog/index.js'
import { Button } from '#lib/components/ui/button/index.js'
import { Skeleton } from '#lib/components/ui/skeleton/index.js'
import { formatAmount } from '#lib/money.js'
import * as m from '#lib/paraglide/messages.js'
import { createSpendEditor } from '#lib/spend-editor.svelte.js'
import { resetTime, spendChanges, spendDraft, spendRefresh } from '#lib/spend.js'
import type { UserSpend } from '#lib/types.js'

const client = useQueryClient()
const queryKey = ['user-spend']
const quota = createQuery(() => ({ queryKey, queryFn: admin.userSpend.get, ...spendRefresh }))
const current = $derived(quota.data)
let initial = $state.raw<UserSpend>()
let draft = $state(spendDraft())
let open = $state(false)
let confirm = $state(false)
let saving = $state(false)
let error = $state('')
const editor = createSpendEditor(
  () => draft,
  () => !!current,
  () => current,
)

function edit() {
  initial = current
  draft = spendDraft(initial)
  error = ''
  open = true
}

async function submit(reset: boolean) {
  if (saving || !current?.can_manage || (!reset && editor.issue)) return
  saving = true
  error = ''
  try {
    const result = reset ? await admin.userSpend.reset() : await admin.userSpend.save(spendChanges(draft, initial))
    client.setQueryData(queryKey, result)
    open = false
    confirm = false
    toast.success(reset ? m.spend_reset_done() : m.common_saved())
  } catch (cause) {
    const reason = localizeBackendErrorMessage(cause)
    if (reset) toast.error(reason)
    else error = reason
  } finally {
    saving = false
  }
}
</script>

<SettingsSection id="user-spend" title={m.user_spend_title()}>
  {#if quota.error || editor.currency.error}
    {@const failure = quota.error ? quota : editor.currency}
    <div class="p-4">
      <RequestFailure
        message={localizeBackendErrorMessage(failure.error)}
        retry={() => void failure.refetch()}
        retrying={failure.isFetching} />
    </div>
  {:else if !current || !editor.symbol}
    <div class="p-4" aria-busy="true"><Skeleton class="h-9" /></div>
  {:else}
    <SettingRow
      title={m.user_spend_limit()}
      description={m.user_spend_help()}
      onedit={current.can_manage ? edit : undefined}>
      {#if current.spend_limit == null}
        {m.api_key_editor_unlimited()}
      {:else}
        <SpendSummary source={current} symbol={editor.symbol} />
      {/if}
    </SettingRow>
    <SettingRow title={m.spend_spent()} value={formatAmount(current.spend.spent, editor.symbol)}>
      {#if current.can_manage}
        <Button variant="outline" size="sm" disabled={saving} onclick={() => (confirm = true)}>
          {m.spend_reset()}
        </Button>
      {/if}
    </SettingRow>
    {#if current.spend_available != null}
      <SettingRow title={m.api_keys_available_balance()} value={formatAmount(current.spend_available, editor.symbol)} />
    {/if}
    {#if current.spend.reset_at}
      <SettingRow title={m.spend_last_reset()} value={resetTime(current.spend.reset_at)} />
    {/if}
  {/if}
</SettingsSection>

<FormSheet
  bind:open
  title={m.user_spend_limit()}
  draft={() => draft}
  submitLabel={m.common_save()}
  submitDisabled={!!editor.issue}
  {saving}
  {error}
  onsubmit={() => submit(false)}>
  <SpendFields id="user-spend-limit" bind:draft {editor} />
</FormSheet>

<AlertDialog.Root bind:open={confirm}>
  <AlertDialog.Content>
    <AlertDialog.Header>
      <AlertDialog.Title>{m.spend_reset_title()}</AlertDialog.Title>
      <AlertDialog.Description>{m.user_spend_reset_confirm()}</AlertDialog.Description>
    </AlertDialog.Header>
    <AlertDialog.Footer>
      <AlertDialog.Cancel>{m.common_cancel()}</AlertDialog.Cancel>
      <AlertDialog.Action disabled={saving} onclick={() => void submit(true)}>{m.spend_reset()}</AlertDialog.Action>
    </AlertDialog.Footer>
  </AlertDialog.Content>
</AlertDialog.Root>
