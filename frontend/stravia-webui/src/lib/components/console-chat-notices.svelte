<script lang="ts">
import { getConsoleChat } from '#lib/console-chat.svelte.js'
import { localizeBackendErrorMessage } from '#lib/backend-error.js'
import * as m from '#lib/paraglide/messages.js'
import * as Alert from '#lib/components/ui/alert/index.js'
import { Button } from '#lib/components/ui/button/index.js'
import { Spinner } from '#lib/components/ui/spinner/index.js'

let { refreshLabel }: { refreshLabel: string } = $props()
const chat = getConsoleChat()
const snapshot = $derived(chat.snapshot)
let refreshing = $state(false)
async function refresh() {
  if (refreshing) return
  refreshing = true
  try {
    await chat.refreshCatalog()
  } finally {
    refreshing = false
  }
}
</script>

{#if snapshot.loadError}
  <Alert.Root variant="destructive">
    <Alert.Description>
      <p>{localizeBackendErrorMessage(snapshot.loadError)}</p>
      <Button variant="outline" onclick={() => void chat.start()}>{m.console_chat_retry()}</Button>
    </Alert.Description>
  </Alert.Root>
{:else if snapshot.storageError}
  <Alert.Root variant="destructive">
    <Alert.Title>{m.console_chat_storage_error()}</Alert.Title>
    <Alert.Description>{localizeBackendErrorMessage(snapshot.storageError)}</Alert.Description>
  </Alert.Root>
{/if}
{#if snapshot.catalogError}
  <Alert.Root variant="destructive">
    <Alert.Description>
      <p>{localizeBackendErrorMessage(snapshot.catalogError)}</p>
      <Button variant="outline" disabled={refreshing} onclick={() => void refresh()}>
        {#if refreshing}<Spinner data-icon="inline-start" />{/if}{refreshLabel}
      </Button>
    </Alert.Description>
  </Alert.Root>
{/if}
