<script lang="ts">
import { createQuery, useQueryClient } from '@tanstack/svelte-query'
import { toast } from 'svelte-sonner'
import {
  admin,
  currencyQueryOptions,
  pendingProviderWrites,
  verifyProviderSnapshot,
  accountNeedsVerification,
} from '#lib/admin-client.js'
import RequestFailure from '#lib/components/request-failure.svelte'
import SettingRow from '#lib/components/setting-row.svelte'
import SettingsSection from '#lib/components/settings/settings-section.svelte'
import SpendSummary from '#lib/components/spend-summary.svelte'
import * as AlertDialog from '#lib/components/ui/alert-dialog/index.js'
import { buttonVariants } from '#lib/components/ui/button/index.js'
import { displayCurrency, formatAmountNumber } from '#lib/money.js'
import * as m from '#lib/paraglide/messages.js'
import { spendRefresh } from '#lib/spend.js'
import { createSnapshotWriter } from '#lib/snapshot-writer.js'

const client = useQueryClient()
const spendKey = ['user-spend'] as const
const rpmKey = ['user-quota', 'rpm'] as const
const spend = createQuery(() => ({ queryKey: spendKey, queryFn: admin.userSpend.get, ...spendRefresh }))
const writeSpend = createSnapshotWriter<Awaited<ReturnType<typeof admin.userSpend.get>>>(() => spendKey)
const writeRpm = createSnapshotWriter<Awaited<ReturnType<typeof admin.userRpm.get>>>(() => rpmKey)
const rpm = createQuery(() => ({ queryKey: rpmKey, queryFn: admin.userRpm.get }))
const currency = createQuery(() => currencyQueryOptions())
// 消费查询失败时仅展示可单独解除的 RPM，写入仍由服务端独立授权。
const canRemove = $derived(spend.data?.can_manage ?? spend.isError)
const writing = pendingProviderWrites(client, 'quota-writing')
const verifying = {
  spend: pendingProviderWrites(client, 'user-spend'),
  rpm: pendingProviderWrites(client, 'user-quota'),
}
const verify = (kind: 'spend' | 'rpm') =>
  verifyProviderSnapshot(client, kind === 'spend' ? 'user-spend' : 'user-quota', kind)

async function removeLimit(kind: 'spend' | 'rpm') {
  if (writing.has(kind) || verifying[kind].has(kind) || !canRemove) return
  writing.add(kind)
  try {
    if (kind === 'spend') await writeSpend(admin.userSpend.removeLimit)
    else await writeRpm(admin.userRpm.removeLimit)
    toast.success(m.user_limit_removed())
  } catch (cause) {
    toast.error(m.account_request_failed())
    if (accountNeedsVerification(cause)) void verify(kind)
  } finally {
    writing.delete(kind)
  }
}
</script>

{#snippet removeButton(kind: 'spend' | 'rpm', title: string, impact: string)}
  {#if canRemove}
    <AlertDialog.Root>
      <AlertDialog.Trigger
        class={buttonVariants({ variant: 'outline', size: 'sm' })}
        disabled={writing.has(kind) || verifying[kind].has(kind)}
        aria-label={title}>
        {m.user_limit_remove()}
      </AlertDialog.Trigger>
      <AlertDialog.Content>
        <AlertDialog.Header>
          <AlertDialog.Title>{title}</AlertDialog.Title>
          <AlertDialog.Description>{impact}</AlertDialog.Description>
        </AlertDialog.Header>
        <AlertDialog.Footer>
          <AlertDialog.Cancel>{m.common_cancel()}</AlertDialog.Cancel>
          <AlertDialog.Action
            disabled={writing.has(kind) || verifying[kind].has(kind)}
            onclick={() => removeLimit(kind)}>
            {m.user_limit_remove()}
          </AlertDialog.Action>
        </AlertDialog.Footer>
      </AlertDialog.Content>
    </AlertDialog.Root>
  {/if}
{/snippet}

{#if verifying.spend.has('spend') || verifying.rpm.has('rpm') || spend.error || rpm.error || spend.data?.spend_limit != null || rpm.data?.rpm_limit != null}
  <SettingsSection id="user-limits" title={m.user_limits_title()}>
    {#if spend.error || verifying.spend.has('spend')}
      <RequestFailure
        title={m.user_spend_limit()}
        message={m.account_request_failed()}
        retry={() => verify('spend')}
        retrying={spend.isFetching} />
    {:else if spend.data?.spend_limit != null}
      <SettingRow
        title={m.user_spend_limit()}
        description={currency.isError
          ? `${formatAmountNumber(spend.data.spend_limit)} · ${m.currency_not_loaded()}`
          : undefined}>
        <SpendSummary
          source={spend.data}
          symbol={currency.isSuccess ? displayCurrency(currency.data).symbol : undefined} />
        {@render removeButton('spend', m.user_spend_remove(), m.user_spend_remove_impact())}
      </SettingRow>
    {/if}
    {#if rpm.error || verifying.rpm.has('rpm')}
      <RequestFailure
        title={m.user_rpm_limit()}
        message={m.account_request_failed()}
        retry={() => verify('rpm')}
        retrying={rpm.isFetching} />
    {:else if rpm.data?.rpm_limit != null}
      <SettingRow title={m.user_rpm_limit()} value={m.rpm_value({ limit: rpm.data.rpm_limit })}>
        {@render removeButton('rpm', m.user_rpm_remove(), m.user_rpm_remove_impact())}
      </SettingRow>
    {/if}
  </SettingsSection>
{/if}
