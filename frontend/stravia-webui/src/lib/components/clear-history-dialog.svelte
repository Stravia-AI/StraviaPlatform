<script lang="ts">
import * as m from '#lib/paraglide/messages.js'
import { useQueryClient } from '@tanstack/svelte-query'
import { toast } from 'svelte-sonner'
import { admin } from '#lib/admin-client.js'
import { localizeBackendErrorMessage } from '#lib/backend-error.js'
import type { ClearHistoryResult } from '#lib/types/observation.js'
import * as AlertDialog from '#lib/components/ui/alert-dialog/index.js'

let { open = $bindable(), onCleared }: { open: boolean; onCleared?: (result: ClearHistoryResult) => Promise<void> } =
  $props()
const queryClient = useQueryClient()
let clearing = $state(false)

async function clearHistory(): Promise<void> {
  clearing = true
  try {
    const result = await admin.observations.clearHistory()
    open = false
    await Promise.all([
      onCleared?.(result),
      queryClient.invalidateQueries({ queryKey: ['observation-debug'] }),
      queryClient.invalidateQueries({ queryKey: ['platform-errors'] }),
    ])
    toast.success(
      m.observation_history_cleared({
        interactions: result.deleted_interactions,
        rejections: result.deleted_rejections,
        skipped: result.skipped_active,
      }),
    )
  } catch (error) {
    toast.error(localizeBackendErrorMessage(error))
  } finally {
    clearing = false
  }
}
</script>

<AlertDialog.Root bind:open>
  <AlertDialog.Content>
    <AlertDialog.Header>
      <AlertDialog.Title>{m.observation_clear_history()}</AlertDialog.Title>
      <AlertDialog.Description>{m.observation_clear_warning()}</AlertDialog.Description>
    </AlertDialog.Header>
    <AlertDialog.Footer>
      <AlertDialog.Cancel disabled={clearing}>{m.common_cancel()}</AlertDialog.Cancel>
      <AlertDialog.Action
        variant="destructive"
        disabled={clearing}
        onclick={(event: MouseEvent) => {
          event.preventDefault()
          void clearHistory()
        }}>
        {clearing ? m.observation_clearing() : m.observation_clear_history()}
      </AlertDialog.Action>
    </AlertDialog.Footer>
  </AlertDialog.Content>
</AlertDialog.Root>
