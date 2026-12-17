<script lang="ts">
import { page } from '$app/state'
import { onMount } from 'svelte'
import { getProjectWorkspace } from '#lib/project-workspace.js'
import { getConsoleChats, setConsoleChat } from '#lib/console-chat.svelte.js'
import { apiKeyExpiryTime } from '#lib/connect.js'
import History from '#lib/components/console-chat-history.svelte'
import Chat from '#lib/components/console-chat-view.svelte'
import ConversationDialogs from '#lib/components/console-chat-dialogs.svelte'
import * as m from '#lib/paraglide/messages.js'

// ProjectScope remounts the page by ID. Never present cached key eligibility on return.
const project = getProjectWorkspace()
const chat = getConsoleChats().forProject(project().id)
setConsoleChat(chat)
let ready = $state(false)
onMount(() => {
  void (chat.snapshot.loading ? chat.start() : chat.refreshCatalog()).then(() => {
    ready = true
  })
})
$effect(() => {
  const expiry = Math.min(...chat.snapshot.keyCandidates.map((key) => apiKeyExpiryTime(key.expires_at)))
  if (!Number.isFinite(expiry)) return
  const timer = window.setTimeout(
    () => chat.refreshEligibility(),
    Math.min(Math.max(0, expiry - Date.now()), 2_147_483_647),
  )
  return () => window.clearTimeout(timer)
})
</script>

<svelte:window
  onfocus={() => {
    if (ready) void chat.refreshCatalog()
  }} />
<svelte:head>
  {#if !ready}<title>{m.console_chat_chat()} · Stravia</title>{/if}
</svelte:head>
{#if !ready}<p role="status">{m.console_chat_loading()}</p>
{:else}
  <ConversationDialogs>
    {#if page.url.searchParams.get('view') === 'history'}<History />
    {:else}<Chat />{/if}
  </ConversationDialogs>
{/if}
