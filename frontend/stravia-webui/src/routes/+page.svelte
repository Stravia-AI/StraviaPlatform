<script lang="ts">
import { goto } from '$app/navigation'
import { resolve } from '$app/paths'
import { page } from '$app/state'
import { projectPath } from '#lib/project-workspace.js'
import { getConsoleChats } from '#lib/console-chat.svelte.js'
import RoutePage from '@dawnroof/ui/components/route-page'
import { localizeBackendErrorMessage } from '#lib/backend-error.js'
import * as m from '#lib/paraglide/messages.js'
import { Button } from '#lib/components/ui/button/index.js'
import * as Empty from '#lib/components/ui/empty/index.js'

const { store } = getConsoleChats()
let error = $state('')
let missing = $state(false)
async function locate(id: string) {
  error = ''
  missing = false
  const here = page.url
  try {
    const owner = await store.projectFor(id)
    if (here !== page.url) return
    if (!owner) {
      missing = true
      return
    }
    await goto(resolve(projectPath(owner, 'chat') + '?conversation=' + encodeURIComponent(id)), { replaceState: true })
  } catch (cause) {
    error = localizeBackendErrorMessage(cause)
  }
}
const id = $derived(page.url.searchParams.get('conversation'))
$effect(() => {
  if (id !== null) void locate(id)
})
</script>

<svelte:head>
  {#if missing}<title>{m.console_chat_missing()} · Stravia</title>{/if}
</svelte:head>
<RoutePage variant="reading">
  {#if missing}
    <Empty.Root>
      <Empty.Header>
        <Empty.Title><h1>{m.console_chat_missing()}</h1></Empty.Title>
        <Empty.Description>{m.console_chat_missing_description()}</Empty.Description>
      </Empty.Header>
      <Empty.Content>
        <Button href={resolve('/projects?task=chat')}>{m.console_chat_start_new()}</Button>
      </Empty.Content>
    </Empty.Root>
  {:else if error}<p role="alert">{error}</p>
    <Button onclick={() => void locate(id!)}>{m.console_chat_retry()}</Button>
  {:else}<p role="status">{m.console_chat_loading()}</p>{/if}
</RoutePage>
