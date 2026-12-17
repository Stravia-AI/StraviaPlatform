<script lang="ts">
import RotateCcwIcon from '@lucide/svelte/icons/rotate-ccw'
import { toast } from 'svelte-sonner'
import { allowanceNow } from '#lib/allowance-clock.js'
import * as AlertDialog from '#lib/components/ui/alert-dialog/index.js'
import { Badge } from '#lib/components/ui/badge/index.js'
import { buttonVariants } from '#lib/components/ui/button/index.js'
import { formatLogTime } from '#lib/format.js'
import { localeState } from '#lib/localization.svelte.js'
import * as m from '#lib/paraglide/messages.js'
import type {
  ProviderAllowanceReadEntry,
  ProviderAllowanceResetControllerOutcome,
} from '#lib/provider-allowance-read.js'
import type { ProviderAllowanceResetGrant } from '#lib/types/provider-allowance.js'

let {
  entry,
  onreset,
}: {
  entry: ProviderAllowanceReadEntry
  onreset: (id: string, grantId: string) => Promise<ProviderAllowanceResetControllerOutcome>
} = $props()
const providerId = $derived(entry.target.provider_id)
const grants = $derived(entry.snapshot?.resets?.grants)
const providerName = $derived(entry.target.provider_name || providerId)

function resetGrantReason(grant: ProviderAllowanceResetGrant): string | undefined {
  if (grant.expires_at != null && grant.expires_at <= allowanceNow()) return m.allowances_grant_expired()
  if (grant.remaining === 0) return m.allowances_grant_exhausted()
  if (grant.usable) return undefined
  switch (grant.unavailable_reason) {
    case 'expired':
      return m.allowances_grant_expired()
    case 'not_started':
      return m.allowances_grant_not_started()
    case 'paused':
      return m.allowances_grant_paused()
    case 'not_limited':
      return m.allowances_grant_not_limited()
    case 'cooldown':
      return m.allowances_grant_cooldown()
    case 'ineligible':
      return m.allowances_grant_ineligible()
    case 'exhausted':
      return m.allowances_grant_exhausted()
    default:
      return m.allowances_grant_unavailable()
  }
}

async function resetGrant(grantId: string): Promise<void> {
  const result = await onreset(providerId, grantId)
  if (result.status === 'ignored') return
  if (result.status === 'failed') {
    const unknownRequest =
      result.error != null &&
      typeof result.error === 'object' &&
      'code' in result.error &&
      result.error.code === 'PROVIDER_ALLOWANCE_RESET_UNKNOWN_REQUEST'
    toast.error(unknownRequest ? m.allowances_reset_unknown_request() : m.allowances_reset_uncertain())
    if (result.refreshError) toast.warning(m.allowances_reset_uncertain_refresh_failed())
    return
  }
  switch (result.outcome) {
    case 'reset':
      toast.success(m.allowances_reset_success())
      break
    case 'already_used':
      toast.info(m.allowances_reset_already_used())
      break
    case 'not_limited':
      toast.info(m.allowances_reset_not_limited())
      break
    case 'cooldown':
      toast.info(m.allowances_reset_cooldown())
      break
    case 'ineligible':
      toast.info(m.allowances_reset_ineligible())
      break
    case 'unavailable':
      toast.info(m.allowances_reset_unavailable())
      break
  }
  if (result.refreshError) toast.warning(m.allowances_reset_refresh_failed())
}
</script>

{#snippet confirmation(grantId: string, label?: string)}
  {@const cancelId = label ? `allowance-reset-cancel-${providerId}-${grantId}` : `allowance-retry-cancel-${providerId}`}
  <AlertDialog.Content
    onOpenAutoFocus={(event: Event) => {
      event.preventDefault()
      document.getElementById(cancelId)?.focus()
    }}>
    <AlertDialog.Header>
      <AlertDialog.Title>
        {label
          ? m.allowances_grant_confirm_title({ provider: providerName, grant: label })
          : m.allowances_grant_retry_title({ provider: providerName })}
      </AlertDialog.Title>
      <AlertDialog.Description>
        {label ? m.allowances_grant_confirm_description() : m.allowances_grant_retry_description()}
      </AlertDialog.Description>
    </AlertDialog.Header>
    <AlertDialog.Footer>
      <AlertDialog.Cancel id={cancelId}>{m.allowances_grant_cancel()}</AlertDialog.Cancel>
      <AlertDialog.Action variant="destructive" disabled={!entry.canReset} onclick={() => resetGrant(grantId)}>
        {label ? m.allowances_grant_confirm() : m.allowances_grant_retry()}
      </AlertDialog.Action>
    </AlertDialog.Footer>
  </AlertDialog.Content>
{/snippet}

{#if grants?.length || entry.pendingResetGrantId || entry.resetting}
  <section class="flex min-w-0 flex-col gap-2" aria-labelledby="reset-grants">
    <h3 id="reset-grants" class="flex items-center gap-2 text-sm font-semibold">
      <RotateCcwIcon class="size-4 text-muted-foreground" aria-hidden="true" />
      {m.allowances_reset_grants()}
    </h3>
    {#if entry.resetting}
      <p class="text-sm" role="status">{m.allowances_grant_busy()}</p>
    {:else if entry.pendingResetGrantId}
      {@const pendingGrantId = entry.pendingResetGrantId}
      <div class="flex flex-wrap items-center gap-2 py-2" role="status">
        <p>{m.allowances_grant_pending()}</p>
        {#if !entry.canReset}<p>{m.allowances_grant_stale()}</p>{/if}
        <AlertDialog.Root>
          <AlertDialog.Trigger disabled={!entry.canReset} class={buttonVariants({ variant: 'outline', size: 'sm' })}>
            {m.allowances_grant_retry()}
          </AlertDialog.Trigger>
          {@render confirmation(pendingGrantId)}
        </AlertDialog.Root>
      </div>
    {:else if !entry.canReset && !entry.savingGuards && !entry.refreshing}
      <p class="text-sm" role="status">{m.allowances_grant_stale()}</p>
    {/if}
    {#if grants?.length}
      <ul
        class="flex min-w-0 flex-col divide-y divide-border/70 rounded-xl border bg-card/60 px-3 wrap-anywhere tabular-nums @lg:px-4">
        {#each grants as grant (grant.id)}
          {@const reason = resetGrantReason(grant)}
          {@const label =
            entry.target.channel === 'codex' && grant.label === 'Full reset'
              ? m.allowances_grant_full_reset()
              : grant.label || m.allowances_reset_grants()}
          <li
            class="grid grid-cols-[minmax(0,1fr)_auto] items-center gap-x-3 gap-y-1 py-3 @lg:grid-cols-[minmax(0,1fr)_auto_auto] @lg:gap-x-6">
            <div class="flex min-w-0 flex-wrap items-center gap-x-2 gap-y-1 text-sm font-medium">
              <span>{label}</span>
              {#if reason}<Badge variant="outline">{reason}</Badge>{/if}
            </div>
            <span class="col-start-1 row-start-2 text-xs text-muted-foreground">
              {grant.expires_at != null
                ? m.allowances_grant_expires({ time: formatLogTime(grant.expires_at, localeState.current) })
                : m.allowances_grant_no_expiry()}
            </span>
            <span
              class="col-start-2 row-start-1 text-end text-sm font-semibold @lg:row-span-2 @lg:row-start-1"
              class:text-muted-foreground={reason != null}>
              {m.allowances_grant_remaining({ count: String(grant.remaining) })}
            </span>
            <AlertDialog.Root>
              <AlertDialog.Trigger
                disabled={!entry.canReset || Boolean(entry.pendingResetGrantId) || reason != null}
                class={buttonVariants({
                  variant: 'outline',
                  size: 'sm',
                  class: 'justify-self-end @lg:col-start-3 @lg:row-span-2 @lg:row-start-1',
                })}>
                {m.allowances_grant_reset()}
              </AlertDialog.Trigger>
              {@render confirmation(grant.id, label)}
            </AlertDialog.Root>
          </li>
        {/each}
      </ul>
    {/if}
  </section>
{/if}
