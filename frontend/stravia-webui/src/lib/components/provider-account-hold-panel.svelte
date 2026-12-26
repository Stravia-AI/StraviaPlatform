<script lang="ts">
import * as m from '#lib/paraglide/messages.js'
import { useQueryClient } from '@tanstack/svelte-query'
import BanIcon from '@lucide/svelte/icons/ban'
import ChevronRightIcon from '@lucide/svelte/icons/chevron-right'
import TriangleAlertIcon from '@lucide/svelte/icons/triangle-alert'
import { toast } from 'svelte-sonner'
import { providerWriteOutcome } from '#lib/provider-connection-draft.js'
import { admin, pendingProviderWrites, verifyProviderSnapshot } from '#lib/admin-client.js'
import { localizeBackendErrorMessage } from '#lib/backend-error.js'
import { formatLogTime } from '#lib/format.js'
import { localeState } from '#lib/localization.svelte.js'
import {
  accountHoldActionLabel,
  accountHoldDescription,
  accountHoldLinkInputLabel,
  accountHoldReasonLabel,
  storedAppealLinks,
  syncAccountHoldResolution,
  verificationLinks,
} from '#lib/provider-account-hold.js'
import type { ProviderAccountHold, ProviderAccountHoldResumeResult, ProviderAllowanceVerification } from '#lib/types.js'
import { cn } from '#lib/utils.js'
import AccountVerificationActions from '#lib/components/account-verification-actions.svelte'
import * as Alert from '#lib/components/ui/alert/index.js'
import * as AlertDialog from '#lib/components/ui/alert-dialog/index.js'
import { Button } from '#lib/components/ui/button/index.js'

interface Props {
  providerId: string
  providerName: string
  hold?: ProviderAccountHold
  fallbackAccountLabel?: string
  legacyVerification?: ProviderAllowanceVerification
  refreshAllowance?: () => Promise<{ message?: string } | null>
  disabled?: boolean
  collapsible?: boolean
  open?: boolean
  descriptionPrefix?: string
  testId?: string
  class?: string
  onResult?: (result: ProviderAccountHoldResumeResult) => void
}

let {
  providerId,
  providerName,
  hold,
  fallbackAccountLabel,
  legacyVerification,
  refreshAllowance,
  disabled,
  collapsible = false,
  open = $bindable(true),
  descriptionPrefix,
  testId,
  class: className,
  onResult,
}: Props = $props()

const queryClient = useQueryClient()
const verifying = pendingProviderWrites(queryClient)
async function resume(id: string, force: boolean) {
  if (verifying.has(id)) return null
  let result
  try {
    result = await admin.providers.resumeAccountHold(id, force)
  } catch (error) {
    const outcome = providerWriteOutcome(error)
    if (outcome === 'none') throw error
    const status = await verifyProviderSnapshot(queryClient, 'providers', id, [
      ['provider', id],
      ['provider-allowances'],
      ['provider-allowance', id],
    ])
    toast.warning(
      outcome === 'unknown'
        ? m.providers_write_unknown()
        : status === 'stale'
          ? m.operation_refresh_failed()
          : m.operation_committed(),
    )
    return null
  }
  if ((await syncAccountHoldResolution(queryClient, id, result)) === 'stale') {
    toast.warning(m.operation_refresh_failed())
    return null
  }
  return result
}
const cancelResetId = $props.id()
let resetting = $state(false)
let manualResetOpen = $state(false)
let resetDialogError = $state('')
const isAppeal = $derived(legacyVerification?.kind === 'appeal')
const reason = $derived(hold?.reason ?? (isAppeal ? 'appeal_required' : 'verification_required'))
const isSuspended = $derived(reason === 'account_suspended')
const challengeKey = $derived(hold ? `${reason}:${hold.held_at}:${hold.updated_at}` : reason)
const copy = $derived.by(() =>
  hold
    ? {
        title: accountHoldReasonLabel(reason),
        description: accountHoldDescription(reason),
        actionLabel: accountHoldActionLabel(reason),
        linkLabel: accountHoldLinkInputLabel(reason),
        stillHeldMessage: isSuspended
          ? m.account_hold_description_suspended()
          : reason === 'appeal_required'
            ? m.account_hold_appeal_unconfirmed()
            : m.account_hold_still_held(),
      }
    : {
        title: isAppeal ? m.allowances_verification_appeal_title() : m.allowances_verification_title(),
        description: isAppeal
          ? m.allowances_verification_appeal_description()
          : m.allowances_verification_description(),
        actionLabel: isAppeal ? m.allowances_verification_open_appeal_link() : m.allowances_verification_open_link(),
        linkLabel: accountHoldLinkInputLabel(reason),
        stillHeldMessage: m.account_hold_still_held(),
      },
)
const accountLabel = $derived(hold?.account_label?.trim() || fallbackAccountLabel?.trim())
const heldSince = $derived(
  hold?.held_at ? m.account_hold_held_since({ time: formatLogTime(hold.held_at, localeState.current) }) : '',
)
const bodyVisible = $derived(!collapsible || open)

async function requestHoldLinks() {
  const id = providerId
  const key = challengeKey
  const links = await admin.providers.accountHoldLinks(id)
  if (providerId !== id || challengeKey !== key) return null
  return verificationLinks(links.action_url, links.learn_more_url)
}

async function refreshHold() {
  const id = providerId
  const result = await resume(id, false)
  if (!result) return null
  if (providerId !== id) return null
  onResult?.(result)
  if (result.status === 'still_held') {
    return { message: result.message?.trim() || undefined }
  }
  if (result.status === 'resumed') toast.success(m.account_hold_resumed({ provider: providerName }))
  else toast.info(m.account_hold_already_cleared())
  return null
}

async function confirmManualReset(): Promise<void> {
  if (resetting || verifying.has(providerId)) return
  resetting = true
  resetDialogError = ''
  try {
    const id = providerId
    const result = await resume(id, true)
    if (!result || providerId !== id) {
      manualResetOpen = false
      return
    }
    onResult?.(result)
    manualResetOpen = false
    if (result.status === 'not_held') {
      toast.info(m.account_hold_already_cleared())
    } else {
      toast.success(m.account_hold_manual_reset_done({ provider: providerName }))
    }
  } catch (error) {
    const text = localizeBackendErrorMessage(error)
    resetDialogError = text
    toast.error(text)
  } finally {
    resetting = false
  }
}
</script>

<Alert.Root
  variant={isSuspended ? 'destructive' : 'warning'}
  role="status"
  class={cn(
    'gap-y-2 px-3.5 py-3 has-[>svg]:grid-cols-[auto_minmax(0,1fr)]',
    isSuspended && 'border-destructive/40 *:data-[slot=alert-description]:text-foreground',
    className,
  )}
  data-testid={testId ?? 'provider-account-hold-panel'}
  data-hold-reason={hold?.reason}>
  {#if isSuspended}
    <BanIcon aria-hidden="true" />
  {:else}
    <TriangleAlertIcon aria-hidden="true" />
  {/if}

  <Alert.Title class="flex min-w-0 flex-wrap items-center justify-between gap-x-3 gap-y-0.5">
    <span class="min-w-0 break-words">{copy.title}</span>
    <span class="inline-flex items-center gap-2">
      {#if heldSince}
        <span class="font-technical text-xs font-normal text-muted-foreground tabular-nums">{heldSince}</span>
      {/if}
      {#if collapsible}
        <Button
          size="icon-sm"
          variant="ghost"
          class="-my-1 -me-1 size-6 text-muted-foreground hover:text-foreground"
          data-testid="account-hold-toggle"
          aria-expanded={open}
          aria-label={open ? m.account_hold_collapse_details() : m.account_hold_expand_details()}
          title={open ? m.account_hold_collapse_details() : m.account_hold_expand_details()}
          onclick={() => (open = !open)}>
          <ChevronRightIcon
            class={cn(
              'size-4 transition-transform duration-[140ms] ease-[cubic-bezier(0.2,0,0,1)]',
              open && 'rotate-90',
            )}
            aria-hidden="true" />
        </Button>
      {/if}
    </span>
  </Alert.Title>

  {#if bodyVisible}
    <Alert.Description class="grid min-w-0 gap-1.5 text-pretty [&_p:not(:last-child)]:mb-0">
      {#if accountLabel}
        <div class="flex min-w-0 flex-wrap items-center gap-x-1.5 gap-y-1 text-xs text-muted-foreground">
          <span>{m.allowances_verification_account()}</span>
          <code class="font-technical rounded-sm bg-muted/60 px-1.5 py-0.5 text-foreground break-all">
            {accountLabel}
          </code>
        </div>
      {/if}
      <p class="min-w-0 text-foreground">
        {descriptionPrefix ? `${descriptionPrefix} ${copy.description}` : copy.description}
      </p>
    </Alert.Description>

    <div class="relative z-10 grid min-w-0 gap-2 pt-0.5 text-foreground group-has-[>svg]/alert:col-start-2">
      <AccountVerificationActions
        actionLabel={copy.actionLabel}
        linkLabel={copy.linkLabel}
        stillHeldMessage={copy.stillHeldMessage}
        canOpen={!isSuspended || Boolean(hold?.action_url)}
        showLearnMore={!isSuspended || Boolean(hold?.learn_more_url)}
        disabled={resetting || disabled || verifying.has(providerId)}
        {challengeKey}
        storedLinks={storedAppealLinks(hold)}
        requestLinks={requestHoldLinks}
        refreshStatus={refreshAllowance ?? refreshHold}
        onManualReset={hold
          ? () => {
              resetDialogError = ''
              manualResetOpen = true
            }
          : undefined} />
    </div>
  {/if}
  <AlertDialog.Root
    open={manualResetOpen}
    pending={resetting}
    onOpenChange={(nextOpen: boolean) => {
      if (!resetting) {
        manualResetOpen = nextOpen
        if (nextOpen) resetDialogError = ''
      }
    }}>
    <AlertDialog.Content
      size="sm"
      onOpenAutoFocus={(event: Event) => {
        event.preventDefault()
        document.getElementById(cancelResetId)?.focus()
      }}>
      <AlertDialog.Header>
        <AlertDialog.Title>{m.account_hold_manual_reset_title({ provider: providerName })}</AlertDialog.Title>
        <AlertDialog.Description>{m.account_hold_manual_reset_description()}</AlertDialog.Description>
      </AlertDialog.Header>
      {#if resetDialogError}
        <p class="text-sm text-destructive" role="alert">{resetDialogError}</p>
      {/if}
      <AlertDialog.Footer>
        <AlertDialog.Cancel id={cancelResetId}>{m.common_cancel()}</AlertDialog.Cancel>
        <AlertDialog.Action data-testid="account-hold-manual-reset-confirm" onclick={() => void confirmManualReset()}>
          {#if resetting}
            {m.account_hold_resetting()}
          {:else}
            {m.account_hold_manual_reset_confirm()}
          {/if}
        </AlertDialog.Action>
      </AlertDialog.Footer>
    </AlertDialog.Content>
  </AlertDialog.Root>
</Alert.Root>
