<script lang="ts">
import CircleHelpIcon from '@lucide/svelte/icons/circle-help'
import RefreshCwIcon from '@lucide/svelte/icons/refresh-cw'
import { toast } from 'svelte-sonner'
import { localizeBackendErrorMessage } from '#lib/backend-error.js'
import AllowanceReadings from '#lib/components/allowance-readings.svelte'
import AllowanceResetGrants from '#lib/components/allowance-reset-grants.svelte'
import StatusIndicator from '@dawnroof/ui/components/status-indicator'
import * as Alert from '#lib/components/ui/alert/index.js'
import { Badge } from '#lib/components/ui/badge/index.js'
import { Button } from '#lib/components/ui/button/index.js'
import { Spinner } from '#lib/components/ui/spinner/index.js'
import { Switch } from '#lib/components/ui/switch/index.js'
import * as Tooltip from '#lib/components/ui/tooltip/index.js'
import * as m from '#lib/paraglide/messages.js'
import {
  allowanceErrorMessage,
  allowanceLabel,
  allowanceRefreshFailure,
  allowanceStaleMessage,
  allowanceStatus,
  allowanceTime,
} from '#lib/provider-allowance-format.js'
import type { AllowanceRow, ProviderAllowanceRead } from '#lib/provider-allowance-read.svelte.js'
import type { Allowance } from '#lib/types.js'

let { allowance, reading }: { allowance: AllowanceRow; reading: ProviderAllowanceRead } = $props()
const { entry, summary } = $derived(allowance)
const snapshot = $derived(entry.snapshot)
const providerId = $derived(entry.target.provider_id)

async function refreshAllowance() {
  const result = await reading.refreshProvider(providerId)
  if (result.status === 'failed') toast.error(localizeBackendErrorMessage(result.error))
  if (result.status === 'refreshed') {
    const failure = allowanceRefreshFailure(result.snapshot)
    if (failure) toast.error(failure)
    else toast.success(m.allowances_refreshed_provider({ provider: result.snapshot.provider_name }))
  }
}
</script>

{#snippet guardControl(item: Allowance)}
  {#if snapshot?.suspension?.triggered_keys.includes(item.key)}
    <Badge variant="outline">{m.allowances_suspension_trigger()}</Badge>
  {/if}
  <span class="inline-flex items-center gap-1.5">
    <span class="text-xs" class:text-foreground={item.guarded}>{m.allowances_guard_column()}</span>
    <Tooltip.Root delayDuration={0}>
      <Tooltip.Trigger
        type="button"
        class="inline-flex shrink-0 items-center justify-center rounded-md text-muted-foreground transition-colors duration-[140ms] ease-[cubic-bezier(0.2,0,0,1)] hover:text-foreground"
        aria-label={m.allowances_guard_help_label()}>
        <CircleHelpIcon class="size-3.5" />
      </Tooltip.Trigger>
      <Tooltip.Content class="max-w-80 text-pretty">{m.allowances_guard_help()}</Tooltip.Content>
    </Tooltip.Root>
    <Switch
      bind:checked={
        () => item.guarded,
        (checked: boolean) => {
          void reading.setGuard(providerId, item.key, checked)
        }
      }
      disabled={!entry.canSaveGuards}
      aria-busy={entry.savingGuards}
      aria-label={m.allowances_guard_item({ item: allowanceLabel(item) })} />
  </span>
{/snippet}

<section class="route-section @container flex flex-col gap-4" aria-labelledby="allowance-details">
  <div class="flex flex-wrap items-center justify-between gap-3">
    <div class="flex min-w-0 flex-wrap items-center gap-x-2 gap-y-1">
      <h2 id="allowance-details" class="route-section-title">{m.allowances_detail()}</h2>
      {#if snapshot?.plan_label}
        <Badge variant="secondary" class="max-w-full">
          <span class="truncate" title={snapshot.plan_label}>{snapshot.plan_label}</span>
        </Badge>
      {/if}
      {#if snapshot?.account_label}
        <dl class="min-w-0 basis-full text-xs text-muted-foreground @2xl:basis-auto">
          <dt class="sr-only">{m.allowances_detail_account()}</dt>
          <dd class="wrap-anywhere" data-testid={`allowance-account-${providerId}`}>{snapshot.account_label}</dd>
        </dl>
      {/if}
    </div>
    <div class="flex flex-wrap items-center gap-2">
      <Button variant="outline" href="/admin/allowances">{m.allowances_title()}</Button>
      <Button variant="outline" onclick={refreshAllowance} disabled={!entry.canRefresh} aria-busy={entry.refreshing}>
        {#if entry.refreshing}<Spinner aria-hidden="true" data-icon="inline-start" />{:else}<RefreshCwIcon
            data-icon="inline-start" />{/if}{m.common_refresh()}
      </Button>
    </div>
  </div>
  {#if summary.state === 'stale' || summary.state === 'held' || summary.state === 'failed' || summary.state === 'unchecked'}
    <StatusIndicator compact {...allowanceStatus(summary, entry.refreshing)} />
  {/if}
  <AllowanceReadings
    {summary}
    detail
    fetchedAt={snapshot?.fetched_at}
    guard={snapshot?.guard_supported ? guardControl : undefined} />
  <AllowanceResetGrants {entry} onreset={reading.resetProvider} />
  {#if entry.guardError != null}
    <Alert.Root variant="destructive">
      <Alert.Description>{localizeBackendErrorMessage(entry.guardError)}</Alert.Description>
    </Alert.Root>
  {/if}
  {#if entry.refreshError != null}
    <Alert.Root variant="warning" role="status">
      <Alert.Description>
        {m.allowances_action_refresh_failed()}
        {localizeBackendErrorMessage(entry.refreshError)}
      </Alert.Description>
    </Alert.Root>
  {:else if entry.checkError}<p role="alert">{localizeBackendErrorMessage(entry.checkError)}</p>
  {:else if entry.credentialInvalid}<p>{m.allowances_credential_invalid()}</p>
  {:else if summary.state !== 'held' && snapshot?.error && snapshot.error.category !== 'verification_required'}<p>
      {allowanceErrorMessage(snapshot.error.category)}
    </p>{/if}
  {#if summary.state === 'stale'}<p>{allowanceStaleMessage(snapshot?.error?.category, true)}</p>
  {:else if snapshot?.fetched_at}
    <p class="text-xs text-muted-foreground">
      {m.allowances_last_updated({ time: allowanceTime(snapshot.fetched_at) })}
      {#if summary.windows.some(({ item }) => item.kind !== 'balance')}
        · {m.allowances_updated_hint()}{/if}
    </p>
  {/if}
  {#if snapshot?.missing_guarded_keys?.length}
    <Alert.Root variant="warning">
      <Alert.Title>{m.allowances_missing_guards()}</Alert.Title>
      <Alert.Description>
        {#each snapshot.missing_guarded_keys as key (key)}
          <div class="flex flex-wrap items-center gap-2">
            <span class="font-technical break-all">{key}</span>
            <Button
              variant="outline"
              size="sm"
              disabled={!entry.canSaveGuards}
              aria-busy={entry.savingGuards}
              onclick={() => reading.setGuard(snapshot.provider_id, key, false)}>
              {#if entry.savingGuards}<Spinner
                  aria-hidden="true" />{m.allowances_guard_saving()}{:else}{m.allowances_remove_guard({ key })}{/if}
            </Button>
          </div>
        {/each}
      </Alert.Description>
    </Alert.Root>
  {/if}
</section>
