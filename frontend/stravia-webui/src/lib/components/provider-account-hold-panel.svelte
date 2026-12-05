<script lang="ts">
import * as m from '#lib/paraglide/messages.js'
import { useQueryClient } from '@tanstack/svelte-query'
import BanIcon from '@lucide/svelte/icons/ban'
import TriangleAlertIcon from '@lucide/svelte/icons/triangle-alert'
import { toast } from 'svelte-sonner'
import { admin } from '#lib/admin-client.js'
import { localizeBackendErrorMessage } from '#lib/backend-error.js'
import { formatLogTime } from '#lib/format.js'
import { localeState } from '#lib/localization.svelte.js'
import {
  accountHoldActionLabel,
  accountHoldDescription,
  accountHoldLinkInputLabel,
  accountHoldReasonLabel,
  verificationLinks,
  syncAccountHoldResolution,
} from '#lib/provider-account-hold.js'
import type { ProviderAccountHold, ProviderAccountHoldResumeResult, ProviderAllowanceVerification } from '#lib/types.js'
import { cn } from '#lib/utils.js'
import AccountVerificationActions from '#lib/components/account-verification-actions.svelte'
import * as Alert from '#lib/components/ui/alert/index.js'
import * as AlertDialog from '#lib/components/ui/alert-dialog/index.js'
import { Spinner } from '#lib/components/ui/spinner/index.js'

interface Props {
  providerId: string
  providerName: string
  hold?: ProviderAccountHold
  fallbackAccountLabel?: string
  legacyVerification?: ProviderAllowanceVerification
  requestAllowanceLinks?: () => Promise<(ReturnType<typeof verificationLinks> & { message?: string }) | null>
  disabled?: boolean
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
  requestAllowanceLinks,
  disabled,
  descriptionPrefix,
  testId,
  class: className,
  onResult,
}: Props = $props()

const queryClient = useQueryClient()
const cancelResetId = $props.id()
let resetting = $state(false)
let manualResetOpen = $state(false)
let resetDialogError = $state('')
const isAppeal = $derived(legacyVerification?.kind === 'appeal')
const reason = $derived(hold?.reason ?? (isAppeal ? 'appeal_required' : 'verification_required'))
const isSuspended = $derived(reason === 'account_suspended')
const title = $derived(
  hold
    ? accountHoldReasonLabel(reason)
    : isAppeal
      ? m.allowances_verification_appeal_title()
      : m.allowances_verification_title(),
)
const accountLabel = $derived(hold?.account_label?.trim() || fallbackAccountLabel?.trim())
const description = $derived(
  hold
    ? accountHoldDescription(reason)
    : isAppeal
      ? m.allowances_verification_appeal_description()
      : m.allowances_verification_description(),
)
const heldSince = $derived(
  hold?.held_at ? m.account_hold_held_since({ time: formatLogTime(hold.held_at, localeState.current) }) : '',
)

async function requestHoldLinks() {
  const id = providerId
  const result = await admin.providers.resumeAccountHold(id, false)
  await syncAccountHoldResolution(queryClient, id, result)
  if (providerId !== id) return null
  onResult?.(result)
  if (result.status === 'still_held') {
    return {
      ...verificationLinks(result.account_hold?.action_url, result.account_hold?.learn_more_url),
      message: result.message?.trim() || undefined,
    }
  }
  if (result.status === 'resumed') toast.success(m.account_hold_resumed({ provider: providerName }))
  else toast.info(m.account_hold_already_cleared())
  return null
}

async function confirmManualReset(): Promise<void> {
  if (resetting) return
  resetting = true
  resetDialogError = ''
  try {
    const result = await admin.providers.resumeAccountHold(providerId, true)
    await syncAccountHoldResolution(queryClient, providerId, result)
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

  <Alert.Title class="flex min-w-0 flex-wrap items-baseline justify-between gap-x-3 gap-y-0.5">
    <span class="min-w-0 break-words">{title}</span>
    {#if heldSince}
      <span class="font-technical text-xs font-normal text-muted-foreground tabular-nums">{heldSince}</span>
    {/if}
  </Alert.Title>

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
      {descriptionPrefix ? `${descriptionPrefix} ${description}` : description}
    </p>
  </Alert.Description>

  <div class="relative z-10 grid min-w-0 gap-2 pt-0.5 text-foreground group-has-[>svg]/alert:col-start-2">
    <AccountVerificationActions
      actionLabel={hold
        ? accountHoldActionLabel(reason)
        : isAppeal
          ? m.allowances_verification_open_appeal_link()
          : m.allowances_verification_open_link()}
      linkLabel={accountHoldLinkInputLabel(reason)}
      canOpen={!isSuspended || Boolean(hold?.action_url)}
      showLearnMore={!isSuspended || Boolean(hold?.learn_more_url)}
      disabled={resetting || disabled}
      requestLinks={requestAllowanceLinks ?? requestHoldLinks}
      onManualReset={hold
        ? () => {
            resetDialogError = ''
            manualResetOpen = true
          }
        : undefined} />
    <AlertDialog.Root
      open={manualResetOpen}
      onOpenChange={(open: boolean) => {
        if (!resetting) {
          manualResetOpen = open
          if (open) resetDialogError = ''
        }
      }}>
      <AlertDialog.Content
        size="sm"
        onOpenAutoFocus={(event: Event) => {
          event.preventDefault()
          document.getElementById(cancelResetId)?.focus()
        }}
        onEscapeKeydown={(event: KeyboardEvent) => resetting && event.preventDefault()}>
        <AlertDialog.Header>
          <AlertDialog.Title>{m.account_hold_manual_reset_title({ provider: providerName })}</AlertDialog.Title>
          <AlertDialog.Description>{m.account_hold_manual_reset_description()}</AlertDialog.Description>
        </AlertDialog.Header>
        {#if resetDialogError}
          <p class="text-sm text-destructive" role="alert">{resetDialogError}</p>
        {/if}
        <AlertDialog.Footer>
          <AlertDialog.Cancel id={cancelResetId} disabled={resetting}>{m.common_cancel()}</AlertDialog.Cancel>
          <AlertDialog.Action
            data-testid="account-hold-manual-reset-confirm"
            disabled={resetting}
            aria-busy={resetting}
            onclick={(event: MouseEvent) => {
              event.preventDefault()
              void confirmManualReset()
            }}>
            {#if resetting}
              <Spinner data-icon="inline-start" aria-hidden="true" />
              {m.account_hold_resetting()}
            {:else}
              {m.account_hold_manual_reset_confirm()}
            {/if}
          </AlertDialog.Action>
        </AlertDialog.Footer>
      </AlertDialog.Content>
    </AlertDialog.Root>
  </div>
</Alert.Root>
