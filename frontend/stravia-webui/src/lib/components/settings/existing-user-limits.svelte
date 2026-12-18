<script lang="ts">
import { createQuery, useQueryClient } from '@tanstack/svelte-query'
import { toast } from 'svelte-sonner'
import { admin, currencyQueryOptions } from '#lib/admin-client.js'
import { localizeBackendErrorMessage } from '#lib/backend-error.js'
import RequestFailure from '#lib/components/request-failure.svelte'
import SettingRow from '#lib/components/setting-row.svelte'
import SettingsSection from '#lib/components/settings/settings-section.svelte'
import SpendSummary from '#lib/components/spend-summary.svelte'
import * as AlertDialog from '#lib/components/ui/alert-dialog/index.js'
import { buttonVariants } from '#lib/components/ui/button/index.js'
import { displayCurrency, formatAmountNumber } from '#lib/money.js'
import * as m from '#lib/paraglide/messages.js'
import { spendRefresh } from '#lib/spend.js'

const client = useQueryClient()
const spendKey = ['user-spend'] as const
const rpmKey = ['user-quota', 'rpm'] as const
const spend = createQuery(() => ({ queryKey: spendKey, queryFn: admin.userSpend.get, ...spendRefresh }))
const rpm = createQuery(() => ({ queryKey: rpmKey, queryFn: admin.userRpm.get }))
const currency = createQuery(() => currencyQueryOptions())
// 消费查询失败时仅展示可单独解除的 RPM，写入仍由服务端独立授权。
const canRemove = $derived(spend.data?.can_manage ?? spend.isError)
let removing = $state(false)

async function removeLimit(kind: 'spend' | 'rpm') {
  if (removing || !canRemove) return
  removing = true
  try {
    if (kind === 'spend') {
      client.setQueryData(spendKey, await admin.userSpend.removeLimit())
    } else {
      client.setQueryData(rpmKey, await admin.userRpm.removeLimit())
    }
    toast.success(m.user_limit_removed())
  } catch (cause) {
    toast.error(localizeBackendErrorMessage(cause))
  } finally {
    removing = false
  }
}
</script>

{#snippet removeButton(kind: 'spend' | 'rpm', title: string, impact: string)}
  {#if canRemove}
    <AlertDialog.Root>
      <AlertDialog.Trigger
        class={buttonVariants({ variant: 'outline', size: 'sm' })}
        disabled={removing}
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
          <AlertDialog.Action disabled={removing} onclick={() => removeLimit(kind)}>
            {m.user_limit_remove()}
          </AlertDialog.Action>
        </AlertDialog.Footer>
      </AlertDialog.Content>
    </AlertDialog.Root>
  {/if}
{/snippet}

{#if spend.error || rpm.error || spend.data?.spend_limit != null || rpm.data?.rpm_limit != null}
  <SettingsSection id="user-limits" title={m.user_limits_title()}>
    {#if spend.error}
      <RequestFailure
        title={m.user_spend_limit()}
        message={localizeBackendErrorMessage(spend.error)}
        retry={() => spend.refetch()}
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
    {#if rpm.error}
      <RequestFailure
        title={m.user_rpm_limit()}
        message={localizeBackendErrorMessage(rpm.error)}
        retry={() => rpm.refetch()}
        retrying={rpm.isFetching} />
    {:else if rpm.data?.rpm_limit != null}
      <SettingRow title={m.user_rpm_limit()} value={m.rpm_value({ limit: rpm.data.rpm_limit })}>
        {@render removeButton('rpm', m.user_rpm_remove(), m.user_rpm_remove_impact())}
      </SettingRow>
    {/if}
  </SettingsSection>
{/if}
