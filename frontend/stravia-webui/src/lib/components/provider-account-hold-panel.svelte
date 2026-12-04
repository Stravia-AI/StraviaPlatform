<script lang="ts">
import * as m from '#lib/paraglide/messages.js'
import type { FocusEventHandler } from 'svelte/elements'
import { useQueryClient } from '@tanstack/svelte-query'
import BanIcon from '@lucide/svelte/icons/ban'
import CopyIcon from '@lucide/svelte/icons/copy'
import ExternalLinkIcon from '@lucide/svelte/icons/external-link'
import LinkIcon from '@lucide/svelte/icons/link'
import RefreshCwIcon from '@lucide/svelte/icons/refresh-cw'
import RotateCcwIcon from '@lucide/svelte/icons/rotate-ccw'
import TriangleAlertIcon from '@lucide/svelte/icons/triangle-alert'
import { toast } from 'svelte-sonner'
import { admin, isTauri } from '#lib/admin-client.js'
import { localizeBackendErrorMessage } from '#lib/backend-error.js'
import { copyText } from '#lib/clipboard.js'
import { formatLogTime } from '#lib/format.js'
import { localeState } from '#lib/localization.svelte.js'
import { openExternalUrl } from '#lib/open-external.js'
import {
  accountHoldActionLabel,
  accountHoldDescription,
  accountHoldLinkInputLabel,
  accountHoldReasonLabel,
  resolveEffectiveAccountHoldLinks,
  syncAccountHoldResolution,
} from '#lib/provider-account-hold.js'
import type { ProviderAccountHold, ProviderAccountHoldResumeResult, ProviderAllowanceVerification } from '#lib/types.js'
import { cn } from '#lib/utils.js'
import * as Alert from '#lib/components/ui/alert/index.js'
import * as AlertDialog from '#lib/components/ui/alert-dialog/index.js'
import { Button, buttonVariants } from '#lib/components/ui/button/index.js'
import { Input } from '#lib/components/ui/input/index.js'
import { Spinner } from '#lib/components/ui/spinner/index.js'

interface Props {
  providerId: string
  providerName: string
  hold: ProviderAccountHold
  fallbackAccountLabel?: string
  fallbackVerification?: ProviderAllowanceVerification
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
  fallbackVerification,
  descriptionPrefix,
  testId,
  class: className,
  onResult,
}: Props = $props()

const queryClient = useQueryClient()
const uid = $props.id()
const linkInputId = `${uid}-link`
const cancelResetId = `${uid}-cancel-reset`

let verifying = $state(false)
let resetting = $state(false)
let manualResetOpen = $state(false)
let linkVisible = $state(false)
let feedback = $state<{ tone: 'warning' | 'destructive'; text: string } | null>(null)
let resetDialogError = $state('')

const busy = $derived(verifying || resetting)
const isSuspended = $derived(hold.reason === 'account_suspended')
const title = $derived(accountHoldReasonLabel(hold.reason))
const accountLabel = $derived(hold.account_label?.trim() || fallbackAccountLabel?.trim() || undefined)
const links = $derived(resolveEffectiveAccountHoldLinks(hold, fallbackVerification))
const actionUrl = $derived(links.actionUrl)
const learnMoreUrl = $derived(links.learnMoreUrl)
const actionLabel = $derived(accountHoldActionLabel(hold.reason))
const linkInputLabel = $derived(accountHoldLinkInputLabel(hold.reason))
const description = $derived(accountHoldDescription(hold.reason, Boolean(actionUrl)))
const heldSince = $derived(
  hold.held_at ? m.account_hold_held_since({ time: formatLogTime(hold.held_at, localeState.current) }) : '',
)

const selectLinkInput: FocusEventHandler<HTMLInputElement> = ({ currentTarget }) => currentTarget.select()

async function handleExternalLinkClick(event: MouseEvent, url: string, revealOnFailure: boolean): Promise<void> {
  if (!isTauri) return
  event.preventDefault()
  try {
    await openExternalUrl(url)
  } catch {
    if (revealOnFailure) linkVisible = true
    toast.error(m.allowances_verification_open_failed())
  }
}

async function copyActionUrl(url: string, trigger: HTMLElement): Promise<void> {
  try {
    await copyText(url, trigger)
    toast.success(m.common_copied_clipboard())
  } catch {
    linkVisible = true
    toast.error(m.common_not_copy_clipboard())
  }
}

async function verifyAndResume(): Promise<void> {
  if (busy) return
  verifying = true
  feedback = null
  try {
    const result = await admin.providers.resumeAccountHold(providerId, false)
    await syncAccountHoldResolution(queryClient, providerId, result)
    onResult?.(result)
    if (result.status === 'resumed') {
      toast.success(m.account_hold_resumed({ provider: providerName }))
    } else if (result.status === 'not_held') {
      toast.info(m.account_hold_already_cleared())
    } else {
      const detail = result.message?.trim()
      const text = detail ? m.account_hold_still_held_detail({ message: detail }) : m.account_hold_still_held()
      feedback = { tone: 'warning', text }
      toast.warning(text)
    }
  } catch (error) {
    const text = localizeBackendErrorMessage(error)
    feedback = { tone: 'destructive', text }
    toast.error(text)
  } finally {
    verifying = false
  }
}

async function confirmManualReset(): Promise<void> {
  if (busy) return
  resetting = true
  resetDialogError = ''
  feedback = null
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
  data-hold-reason={hold.reason}>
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
    <div class="flex min-w-0 flex-wrap items-center gap-2">
      {#if actionUrl}
        <a
          href={actionUrl}
          target="_blank"
          rel="external noopener noreferrer"
          data-testid="account-hold-action-link"
          class={buttonVariants({ variant: 'default', size: 'sm' })}
          onclick={(event) => void handleExternalLinkClick(event, actionUrl, true)}>
          <ExternalLinkIcon data-icon="inline-start" />
          {actionLabel}
        </a>
      {/if}

      <Button
        type="button"
        variant={actionUrl ? 'outline' : 'default'}
        size="sm"
        data-testid="account-hold-verify-resume"
        disabled={busy}
        aria-busy={verifying}
        onclick={() => void verifyAndResume()}>
        {#if verifying}
          <Spinner data-icon="inline-start" aria-hidden="true" />
          {m.account_hold_verifying()}
        {:else}
          <RefreshCwIcon data-icon="inline-start" />
          {m.account_hold_verify_resume()}
        {/if}
      </Button>

      <AlertDialog.Root
        open={manualResetOpen}
        onOpenChange={(open: boolean) => {
          if (!resetting) {
            manualResetOpen = open
            if (open) resetDialogError = ''
          }
        }}>
        <AlertDialog.Trigger
          type="button"
          data-testid="account-hold-manual-reset"
          disabled={busy}
          class={buttonVariants({ variant: 'outline', size: 'sm' })}>
          <RotateCcwIcon data-icon="inline-start" />
          {m.account_hold_manual_reset()}
        </AlertDialog.Trigger>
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

      {#if actionUrl}
        <Button
          type="button"
          variant="ghost"
          size="sm"
          class="text-muted-foreground hover:text-foreground"
          onclick={(event: MouseEvent) =>
            void copyActionUrl(
              actionUrl,
              event.currentTarget instanceof HTMLElement ? event.currentTarget : document.body,
            )}>
          <CopyIcon data-icon="inline-start" />
          {m.allowances_verification_copy_link()}
        </Button>
        <Button
          type="button"
          variant="ghost"
          size="sm"
          class="text-muted-foreground hover:text-foreground"
          aria-expanded={linkVisible}
          aria-controls={linkVisible ? linkInputId : undefined}
          onclick={() => (linkVisible = !linkVisible)}>
          <LinkIcon data-icon="inline-start" />
          {linkVisible ? m.allowances_verification_hide_link() : m.allowances_verification_view_link()}
        </Button>
      {/if}

      {#if learnMoreUrl}
        <a
          href={learnMoreUrl}
          target="_blank"
          rel="external noopener noreferrer"
          data-testid="account-hold-learn-more"
          class={cn(buttonVariants({ variant: 'ghost', size: 'sm' }), 'text-muted-foreground hover:text-foreground')}
          onclick={(event) => void handleExternalLinkClick(event, learnMoreUrl, false)}>
          {m.allowances_verification_learn_more()}
          <ExternalLinkIcon data-icon="inline-end" />
        </a>
      {/if}
    </div>

    {#if feedback}
      <p
        data-testid="account-hold-feedback"
        role={feedback.tone === 'destructive' ? 'alert' : 'status'}
        class={cn(
          'min-w-0 text-xs break-words',
          feedback.tone === 'destructive' ? 'text-destructive' : 'text-warning',
        )}>
        {feedback.text}
      </p>
    {/if}

    {#if linkVisible && actionUrl}
      <div class="grid min-w-0 gap-1 pt-0.5">
        <label for={linkInputId} class="text-xs font-medium text-muted-foreground">{linkInputLabel}</label>
        <Input
          id={linkInputId}
          class="font-technical text-xs text-foreground md:text-xs"
          readonly
          spellcheck={false}
          value={actionUrl}
          onfocus={selectLinkInput} />
      </div>
    {/if}
  </div>
</Alert.Root>
