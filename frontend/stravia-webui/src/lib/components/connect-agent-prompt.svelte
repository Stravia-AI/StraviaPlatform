<script lang="ts">
import { onDestroy } from 'svelte'
import type { MouseEventHandler } from 'svelte/elements'
import { toast } from 'svelte-sonner'
import BotIcon from '@lucide/svelte/icons/bot'
import { admin } from '#lib/admin-client.js'
import { CopyGestureRequired, copyText } from '#lib/clipboard.js'
import type { ConnectClientApplyRequest } from '#lib/connect.js'
import * as m from '#lib/paraglide/messages.js'
import * as AlertDialog from '#lib/components/ui/alert-dialog/index.js'
import { Button } from '#lib/components/ui/button/index.js'
import { Spinner } from '#lib/components/ui/spinner/index.js'

interface Props {
  projectId: string
  keyId: string | undefined
  input: ConnectClientApplyRequest | undefined
  client: string
  disabled: boolean
  onForbidden: (error: unknown) => void
}

let { projectId, keyId, input, client, disabled, onForbidden }: Props = $props()
let confirming = $state(false)
let copying = $state(false)
let trigger = $state<HTMLButtonElement | null>(null)
let pending: AbortController | undefined
// 只为下一次点击短暂保留提示词，不在页面展示链接。
let retry = $state.raw<{ text: string; until: number }>()
let expiry: ReturnType<typeof setTimeout> | undefined

function setConfirming(open: boolean): void {
  confirming = open
  if (!open) {
    clearTimeout(expiry)
    retry = undefined
  }
}

/** 切换配置或改为手动复制时，取消尚未签发的提示词，避免覆盖用户的新选择。 */
export function cancelCopy(): void {
  pending?.abort()
  setConfirming(false)
}

onDestroy(cancelCopy)
$effect(() => {
  if (disabled || !input || !keyId) cancelCopy()
})

const confirmCopy: MouseEventHandler<HTMLElement> = ({ currentTarget }) => void copyPrompt(currentTarget)

async function copyPrompt(action: HTMLElement): Promise<void> {
  if (copying || disabled || !input || !keyId || !trigger) return
  if (retry && Date.now() >= retry.until) {
    setConfirming(false)
    return
  }
  copying = true
  pending = new AbortController()
  const { signal } = pending
  const until = Date.now() + 60_000
  let issuanceFailed = false
  const prompt =
    retry?.text ??
    admin.connectClients.createPrompt(projectId, keyId, input, signal).then(
      (url) => {
        signal.throwIfAborted()
        if (disabled) throw new Error('Connection plan unavailable')
        return m.connect_agent_prompt({ client, url })
      },
      (error: unknown) => {
        issuanceFailed = true
        if (!signal.aborted && error && typeof error === 'object' && 'status' in error && error.status === 403)
          onForbidden(error)
        throw error
      },
    )
  try {
    await copyText(prompt, retry ? action : trigger)
    if (!signal.aborted) toast.success(m.connect_agent_prompt_copied())
  } catch (error) {
    if (signal.aborted || disabled) return
    if (error instanceof CopyGestureRequired && Date.now() < until) {
      const text = await prompt
      if (signal.aborted || disabled) return
      retry = { text, until }
      expiry = setTimeout(() => setConfirming(false), until - Date.now())
      confirming = true
    } else {
      toast.error(issuanceFailed ? m.connect_agent_prompt_failed() : m.connect_agent_prompt_clipboard_failed())
    }
  } finally {
    pending.abort()
    pending = undefined
    copying = false
  }
}
</script>

<Button bind:ref={trigger} disabled={disabled || copying} onclick={() => (confirming = true)}>
  {#if copying}<Spinner data-icon="inline-start" />{:else}<BotIcon data-icon="inline-start" />{/if}
  {m.connect_copy_agent_prompt()}
</Button>
<AlertDialog.Root bind:open={() => confirming, setConfirming}>
  <AlertDialog.Content>
    <AlertDialog.Header>
      <AlertDialog.Title>
        {retry ? m.connect_agent_prompt_ready() : m.connect_agent_prompt_confirm({ client })}
      </AlertDialog.Title>
      <AlertDialog.Description class="whitespace-pre-line">{m.connect_agent_prompt_warning()}</AlertDialog.Description>
    </AlertDialog.Header>
    <AlertDialog.Footer>
      <AlertDialog.Cancel>{m.common_cancel()}</AlertDialog.Cancel>
      <AlertDialog.Action disabled={disabled || copying} onclick={confirmCopy}>
        {m.connect_copy_agent_prompt()}
      </AlertDialog.Action>
    </AlertDialog.Footer>
  </AlertDialog.Content>
</AlertDialog.Root>
