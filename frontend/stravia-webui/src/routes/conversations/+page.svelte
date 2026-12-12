<script lang="ts">
import { page } from '$app/state'
import { onMount } from 'svelte'
import { getConsoleChats, setConsoleChat } from '#lib/console-chat.svelte.js'
import History from '#lib/components/console-chat-history.svelte'
import Chat from '#lib/components/console-chat-view.svelte'
const chat = getConsoleChats().forProject(null)
setConsoleChat(chat)
onMount(() => {
  void chat.start()
})
</script>

{#if page.url.searchParams.has('conversation')}<Chat />{:else}<History />{/if}
