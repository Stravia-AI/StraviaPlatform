<script lang="ts">
import { goto } from '$app/navigation'
import { resolve } from '$app/paths'
import { page } from '$app/state'
import { projectPath } from '#lib/project-workspace.js'
import { getConsoleChats } from '#lib/console-chat.svelte.js'
import { localizeBackendErrorMessage } from '#lib/backend-error.js'
import * as m from '#lib/paraglide/messages.js'
import { Button } from '#lib/components/ui/button/index.js'

const { store } = getConsoleChats()
let error = $state('')
async function locate(id: string) {
  error = ''
  const here = page.url
  try {
    const owner = await store.projectFor(id)
    if (here !== page.url) return
    const path = owner ? projectPath(owner, 'chat') : '/conversations'
    await goto(resolve(path + '?conversation=' + encodeURIComponent(id)), { replaceState: true })
  } catch (cause) {
    error = localizeBackendErrorMessage(cause)
  }
}
const id = $derived(page.url.searchParams.get('conversation'))
$effect(() => {
  if (id !== null) void locate(id)
})
</script>

{#if error}<p role="alert">{error}</p>
  <Button onclick={() => void locate(id!)}>{m.console_chat_retry()}</Button>
{:else}<p role="status">{m.console_chat_loading()}</p>{/if}
