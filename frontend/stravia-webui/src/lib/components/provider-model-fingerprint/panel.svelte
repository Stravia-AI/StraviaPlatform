<script lang="ts">
import { createQuery, useQueryClient } from '@tanstack/svelte-query'
import { adminSdk } from '#lib/admin-sdk.js'
import {
  fingerprintBankGet,
  fingerprintBankRefresh,
  providerFingerprintGet,
  providerFingerprintProbe,
  providerFingerprintTargetUpdate,
  type FingerprintDetail,
  type FingerprintTargetUpdate,
} from '#lib/generated/admin/index.js'
import { localizeBackendErrorMessage } from '#lib/backend-error.js'
import * as m from '#lib/paraglide/messages.js'
import { Button } from '#lib/components/ui/button/index.js'
import ExtensionSlot from '#lib/components/extension-slot.svelte'
import Parameters from './parameters.svelte'
import Result from './result.svelte'
import { localeState } from '#lib/localization.svelte.js'
import { actionError, bankVersionLabel, bankVersionTitle, canRefreshBank, dirty, targetForm, valid } from './state.js'

let {
  providerId,
  modelId,
  capabilities,
  disabled,
}: { providerId: string; modelId: string; capabilities: readonly string[]; disabled: boolean } = $props()
const client = useQueryClient()
const path = $derived({ provider_id: providerId })
const query = $derived({ model_id: modelId })
const detailKey = $derived(['provider-fingerprint', providerId, modelId])
const bankKey = ['fingerprint-bank']
const bank = createQuery(() => ({
  queryKey: bankKey,
  // 详情返回前模板只读取 bank.isError，按访问属性通知会漏掉先完成的成功响应。
  notifyOnChangeProps: 'all',
  queryFn: async ({ signal }) => (await fingerprintBankGet({ ...adminSdk, signal })).data.data,
  retry: false,
}))
function refreshList() {
  return client.invalidateQueries({ queryKey: ['provider-models', providerId] })
}
const detail = createQuery(() => ({
  queryKey: detailKey,
  queryFn: async ({ signal }) => {
    const next = (await providerFingerprintGet({ ...adminSdk, path, query, signal })).data.data
    if (
      !signal.aborted &&
      !next.status.active_probe &&
      client.getQueryData<FingerprintDetail>(detailKey)?.status.active_probe
    )
      void refreshList()
    return next
  },
  retry: false,
  refetchInterval: (q) => (q.state.data?.status.active_probe && !q.state.error ? 2000 : false),
}))
let draft = $state.raw<FingerprintTargetUpdate>()
let busy = $state<'bank' | 'save' | 'probe' | 'reload'>()
let error = $state('')
const locked = $derived(disabled || !!busy || !!detail.data?.status.active_probe)
const bankAvailable = $derived(bank.data?.available === true)
const bankStatus = $derived.by(() => {
  if (bank.isPending) return m.common_loading()
  if (!bankAvailable) return m.common_unavailable()
  if (bank.data?.read_only) return m.fp_read_only()
})
async function onChanged() {
  await Promise.all([detail.refetch(), refreshList()])
}
async function run(action: NonNullable<typeof busy>) {
  if (busy) return
  busy = action
  error = ''
  try {
    if (action === 'reload') {
      const [result] = await Promise.all([detail.refetch(), bank.refetch()])
      if (result.isSuccess) draft = undefined
      return
    }
    if (action === 'bank') {
      const next = (await fingerprintBankRefresh(adminSdk)).data.data
      await client.cancelQueries({ queryKey: bankKey })
      client.setQueryData(bankKey, next)
      await onChanged()
    } else if (action === 'save' && draft) {
      const next = (await providerFingerprintTargetUpdate({ ...adminSdk, path, body: draft })).data.data
      await client.cancelQueries({ queryKey: detailKey })
      client.setQueryData(detailKey, next)
      draft = undefined
      await refreshList()
    } else if (action === 'probe' && detail.data) {
      const { active_probe } = (await providerFingerprintProbe({ ...adminSdk, path, body: query })).data.data
      await client.cancelQueries({ queryKey: detailKey })
      client.setQueryData<FingerprintDetail>(
        detailKey,
        (current) => current && { ...current, status: { ...current.status, active_probe, state: 'checking' } },
      )
      await onChanged()
    }
  } catch (cause) {
    error =
      actionError(cause, action === 'bank') ??
      (action === 'bank' ? m.fp_refresh_failed() : localizeBackendErrorMessage(cause))
    if (action === 'probe') await onChanged()
  } finally {
    busy = undefined
  }
}
</script>

<div
  class="grid min-w-0 grid-cols-1 items-start gap-6 border-t pt-5 text-sm @min-[52rem]/model-editor:grid-cols-[minmax(0,4fr)_minmax(0,3fr)]">
  {#if detail.data}
    {@const current = detail.data}
    {@const form = targetForm(current, draft)}
    {@const changed = dirty(current, form)}
    {@const status = current.status}
    {@const extra = { providerId, modelId, capabilities, disabled: locked, fingerprintStatus: status, onChanged }}
    <section class="flex min-w-0 flex-col gap-4">
      <div class="flex items-center justify-between gap-2">
        <h3 class="font-semibold">{m.fp_title()}</h3>
        {#if changed}<Button
            type="button"
            size="sm"
            variant="outline"
            disabled={locked || !valid(form)}
            onclick={() => run('save')}>
            {m.common_save()}
          </Button>{/if}
      </div>
      <Parameters
        {form}
        {status}
        models={bank.data?.models ?? []}
        disabled={locked}
        onChange={(next: FingerprintTargetUpdate) => (draft = dirty(current, next) ? next : undefined)} />
      <div class="flex flex-wrap items-center gap-2 text-xs text-muted-foreground">
        <span class="wrap-anywhere" title={bankVersionTitle(bank.data?.bank_version, bank.data?.bank_sha256)}>
          {[
            m.fp_bank(),
            bankStatus,
            bank.data?.bank_version && bankVersionLabel(bank.data.bank_version, localeState.current),
          ]
            .filter(Boolean)
            .join(' · ')}
        </span>
        <Button
          type="button"
          size="xs"
          variant="outline"
          disabled={locked || !canRefreshBank(bank)}
          onclick={() => run('bank')}>
          {busy === 'bank' ? m.fp_refreshing() : m.fp_refresh()}
        </Button>
      </div>
      <ExtensionSlot
        slot="provider-model-editor:verification-extra"
        {capabilities}
        props={{ ...extra, bankAvailable }} />
    </section>
    <section class="flex min-w-0 flex-col gap-4 @min-[52rem]/model-editor:border-s @min-[52rem]/model-editor:ps-5">
      <div class="flex flex-wrap items-center justify-between gap-2">
        <h3 class="font-semibold">{m.fp_result()}</h3>
        <Button
          type="button"
          size="sm"
          variant="outline"
          disabled={locked || changed || !bankAvailable || !status.resolved_target_id || detail.isError}
          onclick={() => run('probe')}>
          {m.fp_start()}
        </Button>
      </div>
      {#if changed}<p class="text-xs text-muted-foreground">{m.fp_save_first()}</p>
      {:else if !bankAvailable && !bank.isPending}<p class="text-xs text-muted-foreground">{m.fp_bank_unavailable()}</p>
      {:else if !status.resolved_target_id}<p class="text-xs text-muted-foreground">{m.fp_choose()}</p>{/if}
      <Result {status} />
      <ExtensionSlot slot="provider-model-editor:verification-result-extra" {capabilities} props={extra} />
    </section>
  {:else if detail.isPending}<p role="status">{m.fp_title()} · {m.common_loading()}</p>{/if}
  {#if error || detail.isError || bank.isError}
    <div class="col-span-full flex items-center gap-2" role="alert">
      {error || (detail.isError ? localizeBackendErrorMessage(detail.error) : m.fp_bank_load_failed())}
      <Button type="button" size="xs" variant="outline" disabled={!!busy} onclick={() => run('reload')}>
        {m.common_refresh()}
      </Button>
    </div>
  {/if}
</div>
