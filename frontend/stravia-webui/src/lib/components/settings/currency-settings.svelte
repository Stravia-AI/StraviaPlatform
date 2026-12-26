<script lang="ts">
import * as m from '#lib/paraglide/messages.js'
import { createQuery, useQueryClient } from '@tanstack/svelte-query'
import { toast } from 'svelte-sonner'
import { createSettingWrite } from './setting-write.js'

import { validRate } from '#lib/account-response.js'
import {
  admin,
  currencyQueryKey,
  currencyQueryOptions,
  pendingProviderWrites,
  verifyProviderSnapshot,
  accountNeedsVerification,
} from '#lib/admin-client.js'
import { formatAmountNumber } from '#lib/money.js'
import RequestFailure from '#lib/components/request-failure.svelte'
import SettingRow from '#lib/components/setting-row.svelte'
import FormSheet from '#lib/components/form-sheet.svelte'
import SettingsSection from '#lib/components/settings/settings-section.svelte'
import * as AlertDialog from '#lib/components/ui/alert-dialog/index.js'
import * as Field from '#lib/components/ui/field/index.js'
import { Input } from '#lib/components/ui/input/index.js'
import { Skeleton } from '#lib/components/ui/skeleton/index.js'

const queryClient = useQueryClient()
const currencyQuery = createQuery(() => currencyQueryOptions())
const saveCurrency = createSettingWrite(currencyQueryKey, admin.currency.save)
const currency = $derived(currencyQuery.data ?? null)

let editorOpen = $state(false)
let symbolDraft = $state('')
let rateDraft = $state('')
const writing = pendingProviderWrites(queryClient, 'currency-writing')
const verifying = pendingProviderWrites(queryClient, 'currency')
const saving = $derived(writing.has('custom'))
const blocked = $derived(verifying.has('custom'))
const verify = () =>
  verifyProviderSnapshot(queryClient, 'currency', 'custom', [
    ['api-keys'],
    ['user-spend'],
    ['stats-overview'],
    ['stats-series'],
    ['stats-providers'],
    ['stats-models'],
    ['stats-api-keys'],
  ])
let error = $state('')
let confirmOpen = $state(false)

const symbolIssue = $derived.by(() => {
  const length = symbolDraft.trim().length
  return length < 1 || length > 8 ? m.currency_symbol_invalid() : ''
})
const rateIssue = $derived.by(() => {
  const value = rateDraft.trim()
  return !validRate(value) ? m.currency_rate_invalid() : ''
})
const canSave = $derived(!symbolIssue && !rateIssue)

function openEditor(): void {
  symbolDraft = currency?.symbol ?? ''
  rateDraft = currency?.usd_rate ?? ''
  error = ''
  editorOpen = true
}

function requestSave(): void {
  if (saving || blocked || !canSave) return
  if (!currency) {
    confirmOpen = true
    return
  }
  void save()
}

async function save(): Promise<void> {
  if (saving || blocked || !canSave) return
  writing.add('custom')
  error = ''
  try {
    await saveCurrency({ symbol: symbolDraft.trim(), usd_rate: rateDraft.trim() })
  } catch (cause) {
    error = m.account_request_failed()
    if (accountNeedsVerification(cause)) void verify()
    return
  } finally {
    confirmOpen = false
    writing.delete('custom')
  }
  if ((await verify()) === 'stale') {
    if (editorOpen) error = m.account_request_failed()
    return
  }
  editorOpen = false
  toast.success(m.currency_saved())
}
</script>

<SettingsSection id="currency" title={m.currency_custom_currency()}>
  {#if currencyQuery.error || blocked}
    <div class="p-4">
      <RequestFailure
        title={m.currency_not_loaded()}
        message={m.account_request_failed()}
        retry={() => void verify()}
        retrying={currencyQuery.isFetching} />
    </div>
  {:else if currencyQuery.isPending}
    <div class="flex flex-col gap-3 p-4" aria-busy="true"><Skeleton class="h-9" /></div>
  {:else}
    <SettingRow
      title={m.currency_display_currency()}
      hint={currency ? undefined : m.currency_usd_default_help()}
      value={currency
        ? m.currency_summary({ symbol: currency.symbol, rate: formatAmountNumber(currency.usd_rate) })
        : m.currency_not_configured()}
      onedit={openEditor} />
  {/if}
</SettingsSection>

<FormSheet
  bind:open={editorOpen}
  title={currency ? m.currency_edit() : m.currency_set()}
  draft={() => ({ symbol: symbolDraft, rate: rateDraft })}
  submitLabel={m.currency_save()}
  submitDisabled={!canSave || blocked}
  {saving}
  {error}
  footerNote={currency ? m.currency_rate_change_help() : undefined}
  onsubmit={requestSave}
  onclose={() => (error = '')}>
  {#if blocked}<RequestFailure
      title={m.currency_not_loaded()}
      message={m.account_request_failed()}
      retry={() => void verify()}
      retrying={currencyQuery.isFetching} />{/if}
  <Field.Field data-invalid={symbolIssue ? true : undefined}>
    <Field.FieldLabel for="currency-symbol">{m.currency_symbol()}</Field.FieldLabel>
    <Input
      id="currency-symbol"
      bind:value={symbolDraft}
      aria-invalid={!!symbolIssue}
      aria-describedby={symbolIssue && symbolDraft
        ? 'currency-symbol-help currency-symbol-error'
        : 'currency-symbol-help'}
      maxlength={8}
      disabled={saving || blocked}
      placeholder="¥"
      autocomplete="off" />
    <Field.FieldDescription id="currency-symbol-help">{m.currency_symbol_help()}</Field.FieldDescription>
    {#if symbolIssue && symbolDraft.length > 0}<Field.FieldError id="currency-symbol-error">
        {symbolIssue}
      </Field.FieldError>{/if}
  </Field.Field>
  <Field.Field data-invalid={rateIssue ? true : undefined}>
    <Field.FieldLabel for="currency-rate">{m.currency_rate()}</Field.FieldLabel>
    <Input
      id="currency-rate"
      bind:value={rateDraft}
      aria-invalid={!!rateIssue}
      aria-describedby={rateIssue && rateDraft ? 'currency-rate-help currency-rate-error' : 'currency-rate-help'}
      inputmode="decimal"
      disabled={saving || blocked}
      class="font-technical"
      placeholder="7.2"
      autocomplete="off" />
    <Field.FieldDescription id="currency-rate-help">{m.currency_rate_help()}</Field.FieldDescription>
    {#if rateIssue && rateDraft.length > 0}<Field.FieldError id="currency-rate-error">
        {rateIssue}
      </Field.FieldError>{/if}
  </Field.Field>
</FormSheet>

<AlertDialog.Root bind:open={confirmOpen} pending={saving}>
  <AlertDialog.Content>
    <AlertDialog.Header>
      <AlertDialog.Title>{m.currency_first_save_title()}</AlertDialog.Title>
      <AlertDialog.Description>{m.currency_first_save_body()}</AlertDialog.Description>
    </AlertDialog.Header>
    {#if error}<Field.Error>{error}</Field.Error>{/if}
    <AlertDialog.Footer>
      <AlertDialog.Cancel>{m.common_cancel()}</AlertDialog.Cancel>
      <AlertDialog.Action onclick={() => void save()}>
        {m.currency_first_save_confirm()}
      </AlertDialog.Action>
    </AlertDialog.Footer>
  </AlertDialog.Content>
</AlertDialog.Root>
