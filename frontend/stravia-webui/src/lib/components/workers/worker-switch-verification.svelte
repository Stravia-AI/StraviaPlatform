<script lang="ts">
import * as m from '#lib/paraglide/messages.js'
import { useQueryClient } from '@tanstack/svelte-query'
import { toast } from 'svelte-sonner'
import { refreshWorkerSwitch, workerSwitchPending } from '#lib/admin-client.js'
import { Button } from '#lib/components/ui/button/index.js'
import { Spinner } from '#lib/components/ui/spinner/index.js'

let { workerIds }: { workerIds?: readonly string[] } = $props()
const client = useQueryClient()
let refreshing = $state(false)

async function verify() {
  if (refreshing) return
  refreshing = true
  try {
    await refreshWorkerSwitch(client, workerIds)
    if (workerSwitchPending(client, workerIds)) toast.warning(m.workers_quota_switch_verify())
  } finally {
    refreshing = false
  }
}
</script>

{#if workerSwitchPending(client, workerIds)}
  <div class="flex flex-wrap items-center gap-2" role="status">
    <span class="text-sm text-muted-foreground">{m.workers_switch_pending()}</span>
    <Button variant="outline" size="sm" disabled={refreshing} onclick={() => void verify()}>
      {#if refreshing}<Spinner data-icon="inline-start" />{/if}
      {m.workers_switch_refresh()}
    </Button>
  </div>
{/if}
