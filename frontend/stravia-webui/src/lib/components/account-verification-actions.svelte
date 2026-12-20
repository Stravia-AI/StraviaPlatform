<script lang="ts">
import CopyIcon from '@lucide/svelte/icons/copy'
import ExternalLinkIcon from '@lucide/svelte/icons/external-link'
import LinkIcon from '@lucide/svelte/icons/link'
import MoreHorizontalIcon from '@lucide/svelte/icons/more-horizontal'
import RefreshCwIcon from '@lucide/svelte/icons/refresh-cw'
import RotateCcwIcon from '@lucide/svelte/icons/rotate-ccw'
import { onDestroy } from 'svelte'
import type { FocusEventHandler } from 'svelte/elements'
import { toast } from 'svelte-sonner'
import { isTauri } from '#lib/admin-client.js'
import { localizeBackendErrorMessage } from '#lib/backend-error.js'
import { copyText } from '#lib/clipboard.js'
import { openExternalUrl } from '#lib/open-external.js'
import * as m from '#lib/paraglide/messages.js'
import type { VerificationLinks } from '#lib/provider-account-hold.js'
import { Button } from '#lib/components/ui/button/index.js'
import * as DropdownMenu from '#lib/components/ui/dropdown-menu/index.js'
import { Input } from '#lib/components/ui/input/index.js'
import { Spinner } from '#lib/components/ui/spinner/index.js'

type Action = 'open' | 'refresh' | 'copy' | 'view' | 'help'
interface Props {
  actionLabel: string
  linkLabel: string
  stillHeldMessage?: string
  challengeKey: string
  storedLinks?: VerificationLinks
  requestLinks: () => Promise<VerificationLinks | null>
  refreshStatus: () => Promise<{ message?: string } | null>
  canOpen?: boolean
  showLearnMore?: boolean
  disabled?: boolean
  onManualReset?: () => void
}

let {
  actionLabel,
  linkLabel,
  stillHeldMessage,
  challengeKey,
  storedLinks,
  requestLinks,
  refreshStatus,
  canOpen = true,
  showLearnMore,
  disabled,
  onManualReset,
}: Props = $props()
const linkId = $props.id()
let pending = $state<Action | null>(null)
let displayedUrl = $state('')
let displayedFor = $state('')
let displayedHelp = $state(false)
// 轮询可能替换挂起；撤下旧操作入口，但保留本次刷新的反馈。
const displayed = $derived(displayedFor === challengeKey ? displayedUrl : '')
let feedback = $state('')
let menuTrigger = $state<HTMLButtonElement | null>(null)
const busy = $derived(Boolean(pending || disabled))
const selectLink: FocusEventHandler<HTMLInputElement> = ({ currentTarget }) => currentTarget.select()

let destroyed = false
onDestroy(() => {
  destroyed = true
})

async function run(action: Action): Promise<void> {
  if (busy) return
  pending = action
  displayedUrl = ''
  displayedFor = challengeKey
  feedback = ''
  displayedHelp = action === 'help'
  const navigate = action === 'open' || action === 'help'
  try {
    if (action === 'refresh') {
      const result = await refreshStatus()
      if (result) feedback = result.message || stillHeldMessage || m.account_hold_still_held()
      return
    }
    const field = action === 'help' ? 'learnMoreUrl' : 'actionUrl'
    const stored = storedLinks?.[field]
    const links = stored ? storedLinks : await requestLinks()
    if (!links || destroyed) return
    const url = links[field]
    if (!url) {
      feedback = m.account_hold_no_fresh_link()
    } else if (navigate) {
      try {
        await openExternalUrl(url)
        // noopener 即使成功也可能返回 null。异步取链后保留手动入口，不推断是否被拦截。
        if (!isTauri && !stored) displayedUrl = url
      } catch {
        displayedUrl = url
        feedback = m.allowances_verification_open_failed()
      }
    } else if (action === 'copy') {
      try {
        await copyText(url, menuTrigger ?? document.body)
        toast.success(m.common_copied_clipboard())
      } catch {
        displayedUrl = url
        feedback = m.common_not_copy_clipboard()
      }
    } else {
      displayedUrl = url
    }
  } catch (error) {
    feedback = localizeBackendErrorMessage(error)
  } finally {
    pending = null
  }
}
</script>

<div class="relative z-10 grid min-w-0 gap-2">
  <div class="flex min-w-0 flex-wrap items-center gap-2">
    {#if canOpen}
      <Button
        size="sm"
        data-testid="account-hold-action-link"
        disabled={busy}
        aria-busy={pending === 'open'}
        onclick={() => void run('open')}>
        {#if pending === 'open'}<Spinner data-icon="inline-start" />{:else}<ExternalLinkIcon
            data-icon="inline-start" />{/if}
        {actionLabel}
      </Button>
    {/if}
    <Button
      size="sm"
      variant={canOpen ? 'outline' : 'default'}
      data-testid="account-hold-refresh"
      disabled={busy}
      aria-busy={pending === 'refresh'}
      onclick={() => void run('refresh')}>
      {#if pending === 'refresh'}<Spinner data-icon="inline-start" />{:else}<RefreshCwIcon
          data-icon="inline-start" />{/if}
      {m.account_hold_refresh()}
    </Button>
    <DropdownMenu.Root>
      <DropdownMenu.Trigger disabled={busy}>
        {#snippet child({ props })}
          <Button
            {...props}
            bind:ref={menuTrigger}
            size="icon-sm"
            variant="ghost"
            aria-label={m.common_more_actions()}
            title={m.common_more_actions()}
            data-testid="account-hold-more">
            {#if pending && pending !== 'open' && pending !== 'refresh'}<Spinner />{:else}<MoreHorizontalIcon />{/if}
          </Button>
        {/snippet}
      </DropdownMenu.Trigger>
      <DropdownMenu.Content align="end">
        <DropdownMenu.Group>
          {#if canOpen}
            <DropdownMenu.Item
              onSelect={() => {
                if (displayed) displayedUrl = ''
                else void run('view')
              }}>
              <LinkIcon />{displayed ? m.allowances_verification_hide_link() : m.allowances_verification_view_link()}
            </DropdownMenu.Item>
            <DropdownMenu.Item onSelect={() => void run('copy')}>
              <CopyIcon />{m.allowances_verification_copy_link()}
            </DropdownMenu.Item>
          {/if}
          {#if showLearnMore}
            <DropdownMenu.Item onSelect={() => void run('help')}>
              <ExternalLinkIcon />{m.allowances_verification_learn_more()}
            </DropdownMenu.Item>
          {/if}
        </DropdownMenu.Group>
        {#if onManualReset}
          {#if canOpen || showLearnMore}<DropdownMenu.Separator />{/if}
          <DropdownMenu.Group>
            <DropdownMenu.Item data-testid="account-hold-manual-reset" onSelect={onManualReset}>
              <RotateCcwIcon />{m.account_hold_manual_reset()}
            </DropdownMenu.Item>
          </DropdownMenu.Group>
        {/if}
      </DropdownMenu.Content>
    </DropdownMenu.Root>
  </div>
  {#if feedback}
    <p role="alert" data-testid="account-hold-feedback" class="text-xs break-words text-warning">{feedback}</p>
  {/if}
  {#if displayed}
    <div class="grid min-w-0 gap-1">
      <label for={linkId} class="text-xs text-muted-foreground">
        {displayedHelp ? m.allowances_verification_learn_more() : linkLabel}
      </label>
      {#if !isTauri}
        <a
          href={displayed}
          target="_blank"
          rel="external noopener noreferrer"
          referrerpolicy="no-referrer"
          class="w-fit text-xs text-primary underline underline-offset-2">
          {displayedHelp ? m.allowances_verification_learn_more() : actionLabel}
        </a>
      {/if}
      <Input
        id={linkId}
        class="font-technical text-xs md:text-xs"
        readonly
        spellcheck={false}
        value={displayed}
        onfocus={selectLink} />
    </div>
  {/if}
</div>
