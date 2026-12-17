<script lang="ts">
import { onDestroy } from 'svelte'
import { toast } from 'svelte-sonner'
import BotIcon from '@lucide/svelte/icons/bot'
import { admin } from '#lib/admin-client.js'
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
}

let { projectId, keyId, input, client, disabled }: Props = $props()
let confirming = $state(false)
let copying = $state(false)
let pending: AbortController | undefined

/** 切换配置或改为手动复制时，取消尚未签发的提示词，避免覆盖用户的新选择。 */
export function cancelCopy(): void {
  pending?.abort()
}

onDestroy(cancelCopy)

// WebKit requires write() during the click, before awaiting the signed URL.
async function writeDeferred(clipboard: Clipboard, data: Promise<Blob>): Promise<void> {
  await clipboard.write([new ClipboardItem({ 'text/plain': data })])
}

async function copyPrompt(): Promise<void> {
  if (copying || disabled || !input || !keyId) return
  const clipboard = navigator.clipboard
  const deferred = typeof ClipboardItem === 'function' && typeof clipboard?.write === 'function'
  if (!deferred && typeof clipboard?.writeText !== 'function') {
    toast.error(m.connect_agent_prompt_clipboard_failed())
    return
  }
  copying = true
  pending = new AbortController()
  const { signal } = pending
  let issuanceFailed = false
  try {
    const prompt = admin.connectClients.createPrompt(projectId, keyId, input, signal).then(
      (url) => {
        signal.throwIfAborted()
        if (disabled) throw new Error('Connection plan unavailable')
        return m.connect_agent_prompt({ client, url })
      },
      (error) => {
        issuanceFailed = true
        throw error
      },
    )
    if (deferred) {
      const data = prompt.then((text) => new Blob([text], { type: 'text/plain' }))
      await Promise.all([data, writeDeferred(clipboard, data)])
    } else {
      await clipboard.writeText(await prompt)
    }
    if (!signal.aborted) toast.success(m.connect_agent_prompt_copied())
  } catch {
    if (!signal.aborted && !disabled) {
      toast.error(issuanceFailed ? m.connect_agent_prompt_failed() : m.connect_agent_prompt_clipboard_failed())
    }
  } finally {
    pending.abort()
    pending = undefined
    copying = false
  }
}
</script>

<Button disabled={disabled || copying} onclick={() => (confirming = true)}>
  {#if copying}<Spinner data-icon="inline-start" />{:else}<BotIcon data-icon="inline-start" />{/if}
  {m.connect_copy_agent_prompt()}
</Button>
<AlertDialog.Root bind:open={confirming}>
  <AlertDialog.Content>
    <AlertDialog.Header>
      <AlertDialog.Title>{m.connect_agent_prompt_confirm({ client })}</AlertDialog.Title>
      <AlertDialog.Description>{m.connect_agent_prompt_warning()}</AlertDialog.Description>
    </AlertDialog.Header>
    <AlertDialog.Footer>
      <AlertDialog.Cancel>{m.common_cancel()}</AlertDialog.Cancel>
      <AlertDialog.Action disabled={disabled || copying} onclick={() => void copyPrompt()}>
        {m.connect_copy_agent_prompt()}
      </AlertDialog.Action>
    </AlertDialog.Footer>
  </AlertDialog.Content>
</AlertDialog.Root>
