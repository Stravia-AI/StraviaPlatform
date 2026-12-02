<script lang="ts">
import * as m from '#lib/paraglide/messages.js'
import { useQueryClient } from '@tanstack/svelte-query'
import TriangleAlertIcon from '@lucide/svelte/icons/triangle-alert'
import { toast } from 'svelte-sonner'

import { admin } from '#lib/admin-client.js'
import { localizeBackendErrorMessage } from '#lib/backend-error.js'
import type { OnlineWorkerRef } from '#lib/types/worker.js'
import * as AlertDialog from '#lib/components/ui/alert-dialog/index.js'
import { Button } from '#lib/components/ui/button/index.js'
import { Spinner } from '#lib/components/ui/spinner/index.js'

interface Props {
  open?: boolean
  targetWorker: OnlineWorkerRef | null
  currentOnlineWorker: OnlineWorkerRef | null
  maxOnlineWorkers?: number
  onSwitched?: () => void | Promise<void>
}

let {
  open = $bindable(false),
  targetWorker,
  currentOnlineWorker,
  maxOnlineWorkers = 1,
  onSwitched,
}: Props = $props()

const queryClient = useQueryClient()
let busyAction = $state<'disable-and-activate' | 'drain' | null>(null)
let errorMessage = $state('')

const busy = $derived(busyAction !== null)

function handleOpenChange(nextOpen: boolean): void {
  if (busy) return
  open = nextOpen
  if (!nextOpen) errorMessage = ''
}

async function invalidateWorkerQueries(ids: string[]): Promise<void> {
  await Promise.all([
    queryClient.invalidateQueries({ queryKey: ['workers'] }),
    ...ids.map((id) => queryClient.invalidateQueries({ queryKey: ['worker', id] })),
  ])
}

async function disableAndActivate(): Promise<void> {
  if (!targetWorker || !currentOnlineWorker || busy) return
  busyAction = 'disable-and-activate'
  errorMessage = ''
  let disabledCurrent = false
  try {
    await admin.workers.disable(currentOnlineWorker.id)
    disabledCurrent = true
    await admin.workers.activate(targetWorker.id)
    await invalidateWorkerQueries([currentOnlineWorker.id, targetWorker.id])
    toast.success(
      m.workers_quota_switch_success({
        previous: currentOnlineWorker.name,
        next: targetWorker.name,
      }),
    )
    open = false
    await onSwitched?.()
  } catch (error) {
    const detail = localizeBackendErrorMessage(error)
    if (disabledCurrent) {
      await invalidateWorkerQueries([currentOnlineWorker.id, targetWorker.id])
      errorMessage = m.workers_quota_switch_partial_error({
        previous: currentOnlineWorker.name,
        error: detail,
      })
    } else {
      errorMessage = detail
    }
  } finally {
    busyAction = null
  }
}

async function drainCurrent(): Promise<void> {
  if (!currentOnlineWorker || !targetWorker || busy) return
  busyAction = 'drain'
  errorMessage = ''
  try {
    await admin.workers.drain(currentOnlineWorker.id)
    await invalidateWorkerQueries([currentOnlineWorker.id, targetWorker.id])
    toast.success(m.workers_quota_drain_started({ current: currentOnlineWorker.name }))
    open = false
    await onSwitched?.()
  } catch (error) {
    errorMessage = localizeBackendErrorMessage(error)
  } finally {
    busyAction = null
  }
}
</script>

<AlertDialog.Root {open} onOpenChange={handleOpenChange}>
  <AlertDialog.Content class="max-w-[calc(100%-2rem)]! sm:max-w-lg! shadow-lg">
    <AlertDialog.Header class="place-items-start! text-left!">
      <div class="flex w-full items-start gap-2.5">
        <span
          class="mt-0.5 inline-flex size-6 shrink-0 items-center justify-center rounded-md bg-warning/12 text-warning"
          aria-hidden="true">
          <TriangleAlertIcon class="size-4" />
        </span>
        <div class="min-w-0 flex-1 space-y-1.5">
          <AlertDialog.Title class="font-structural text-base leading-snug font-semibold">
            {m.workers_quota_switch_title()}
          </AlertDialog.Title>
          <AlertDialog.Description class="text-pretty">
            {m.workers_quota_switch_description({
              current: currentOnlineWorker?.name ?? '',
              target: targetWorker?.name ?? '',
              max: maxOnlineWorkers,
            })}
          </AlertDialog.Description>
          <p class="text-xs leading-relaxed text-muted-foreground">
            {m.workers_quota_switch_assets_preserved()}
          </p>
        </div>
      </div>
    </AlertDialog.Header>

    {#if errorMessage}
      <p class="text-sm text-destructive" role="alert">{errorMessage}</p>
    {/if}

    <AlertDialog.Footer class="flex-row! flex-wrap justify-end gap-2">
      <AlertDialog.Cancel disabled={busy}>{m.common_cancel()}</AlertDialog.Cancel>
      <Button type="button" variant="outline" disabled={busy} onclick={() => void drainCurrent()}>
        {#if busyAction === 'drain'}<Spinner data-icon="inline-start" />{/if}
        {m.workers_quota_switch_drain_current()}
      </Button>
      <Button type="button" disabled={busy} onclick={() => void disableAndActivate()}>
        {#if busyAction === 'disable-and-activate'}<Spinner data-icon="inline-start" />{/if}
        {m.workers_quota_switch_disable_and_activate()}
      </Button>
    </AlertDialog.Footer>
  </AlertDialog.Content>
</AlertDialog.Root>
