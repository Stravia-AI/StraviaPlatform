<script lang="ts">
import CopyIcon from '@lucide/svelte/icons/copy'
import ExternalLinkIcon from '@lucide/svelte/icons/external-link'
import LinkIcon from '@lucide/svelte/icons/link'
import MoreHorizontalIcon from '@lucide/svelte/icons/more-horizontal'
import RefreshCwIcon from '@lucide/svelte/icons/refresh-cw'
import RotateCcwIcon from '@lucide/svelte/icons/rotate-ccw'
import type { FocusEventHandler } from 'svelte/elements'
import { toast } from 'svelte-sonner'
import { isTauri } from '#lib/admin-client.js'
import { localizeBackendErrorMessage } from '#lib/backend-error.js'
import { copyText } from '#lib/clipboard.js'
import { openExternalUrl } from '#lib/open-external.js'
import * as m from '#lib/paraglide/messages.js'
import { Button } from '#lib/components/ui/button/index.js'
import * as DropdownMenu from '#lib/components/ui/dropdown-menu/index.js'
import { Input } from '#lib/components/ui/input/index.js'
import { Spinner } from '#lib/components/ui/spinner/index.js'

type Action = 'open' | 'refresh' | 'copy' | 'view' | 'help'
interface Props {
  actionLabel: string
  linkLabel: string
  stillHeldMessage?: string
  requestLinks: () => Promise<{ actionUrl?: string; learnMoreUrl?: string } | null>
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
  requestLinks,
  refreshStatus,
  canOpen = true,
  showLearnMore,
  disabled,
  onManualReset,
}: Props = $props()
const linkId = $props.id()
let pending = $state<Action | null>(null)
let displayed = $state('')
let displayedHelp = $state(false)
let feedback = $state('')
let menuTrigger = $state<HTMLButtonElement | null>(null)
const busy = $derived(Boolean(pending || disabled))
const selectLink: FocusEventHandler<HTMLInputElement> = ({ currentTarget }) => currentTarget.select()

// 浏览器只允许在点击栈中开窗。不能安全地准备等待页时，仍取新链接供手动打开。
function openWaitingTab(title: string): Window | null {
  let tab: Window | null = null
  try {
    tab = window.open('about:blank', '_blank')
    if (!tab) return null
    tab.opener = null
    const doc = tab.document
    const policy = doc.createElement('meta')
    policy.name = 'referrer'
    policy.content = 'no-referrer'
    doc.head.append(policy)
    doc.title = title
    const status = doc.createElement('p')
    status.textContent = m.common_loading()
    doc.body.append(status, doc.createElement('progress'))
    return tab
  } catch {
    tab?.close()
    return null
  }
}

async function run(action: Action): Promise<void> {
  if (busy) return
  pending = action
  displayed = ''
  feedback = ''
  displayedHelp = action === 'help'
  const navigate = action === 'open' || action === 'help'
  let tab: Window | null = null
  try {
    if (navigate && !isTauri) {
      tab = openWaitingTab(action === 'help' ? m.allowances_verification_learn_more() : actionLabel)
    }
    if (action === 'refresh') {
      const result = await refreshStatus()
      if (result) feedback = result.message || stillHeldMessage || m.account_hold_still_held()
      return
    }
    const links = await requestLinks()
    if (!links) return
    const url = action === 'help' ? links.learnMoreUrl : links.actionUrl
    if (!url) {
      feedback = m.account_hold_no_fresh_link()
    } else if (navigate) {
      try {
        if (isTauri) await openExternalUrl(url)
        else if (tab && !tab.closed) {
          tab.location.replace(url)
          tab = null
        } else {
          displayed = url
          feedback = m.allowances_verification_open_failed()
        }
      } catch {
        displayed = url
        feedback = m.allowances_verification_open_failed()
      }
    } else if (action === 'copy') {
      try {
        await copyText(url, menuTrigger ?? document.body)
        toast.success(m.common_copied_clipboard())
      } catch {
        displayed = url
        feedback = m.common_not_copy_clipboard()
      }
    } else {
      displayed = url
    }
  } catch (error) {
    feedback = localizeBackendErrorMessage(error)
  } finally {
    tab?.close()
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
                if (displayed) displayed = ''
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
