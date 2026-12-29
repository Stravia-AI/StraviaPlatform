<script lang="ts">
import * as m from '#lib/paraglide/messages.js'
import { useQueryClient } from '@tanstack/svelte-query'
import TriangleAlertIcon from '@lucide/svelte/icons/triangle-alert'
import { toast } from 'svelte-sonner'

import { admin, changeWorkerSlot, workerSwitchPending, verifyWorkerFailure } from '#lib/admin-client.js'
import { localizeBackendErrorMessage } from '#lib/backend-error.js'
import {
  DESKTOP_WORKER_STATE_QUERY_KEY,
  disableDesktopWorker,
  enableDesktopWorker,
  isDesktopWorkerAvailable,
} from '#lib/desktop-worker.js'
import { localizeDesktopWorkerError, type QuotaOnlineWorkerRef } from '#lib/desktop-worker-presentation.js'
import type { OnlineWorkerRef } from '#lib/types/worker.js'
import * as AlertDialog from '#lib/components/ui/alert-dialog/index.js'
import { Button } from '#lib/components/ui/button/index.js'
import WorkerSwitchVerification from './worker-switch-verification.svelte'
import { Spinner } from '#lib/components/ui/spinner/index.js'

interface Props {
  open?: boolean
  targetWorker: OnlineWorkerRef | null
  currentOnlineWorker: QuotaOnlineWorkerRef | null
  /** Direction of the switch: activating/enrolling a remote worker, or enabling the Desktop local Sidecar. */
  targetKind?: 'remote' | 'local_sidecar'
  /**
   * Newly registered workers have no credential yet. In that case only release the current slot.
   */
  activateTarget?: boolean
  maxOnlineWorkers?: number
  onSwitched?: () => void | Promise<void>
}

let {
  open = $bindable(false),
  targetWorker,
  currentOnlineWorker,
  targetKind = 'remote',
  activateTarget = true,
  maxOnlineWorkers = 1,
  onSwitched,
}: Props = $props()

const queryClient = useQueryClient()
let busyAction = $state<'disable-and-switch' | 'drain' | null>(null)
let errorMessage = $state('')

const busy = $derived(busyAction !== null)
const workerIds = $derived([currentOnlineWorker?.id, targetWorker?.id].filter((id) => id !== undefined))
const verifying = $derived(workerSwitchPending(queryClient, workerIds))
const desktopAvailable = isDesktopWorkerAvailable()
const isTargetLocalSidecar = $derived(desktopAvailable && targetKind === 'local_sidecar')
const isCurrentLocalSidecar = $derived(desktopAvailable && currentOnlineWorker?.deployment_mode === 'managed_sidecar')

const descriptionText = $derived.by(() => {
  const current = currentOnlineWorker?.name ?? ''
  const target = targetWorker?.name ?? ''
  if (isTargetLocalSidecar) {
    return m.workers_quota_switch_remote_to_local_desc({ current, max: maxOnlineWorkers })
  }
  if (isCurrentLocalSidecar) {
    return activateTarget
      ? m.workers_quota_switch_local_to_remote_desc({ current, target, max: maxOnlineWorkers })
      : m.workers_quota_switch_local_to_remote_enroll_desc({ current, target, max: maxOnlineWorkers })
  }
  if (activateTarget) return m.workers_quota_switch_remote_description({ current, target })
  return m.workers_quota_switch_description({ current, target, max: maxOnlineWorkers })
})

const assetsPreservedText = $derived(
  isCurrentLocalSidecar ? m.workers_quota_switch_local_assets_preserved() : m.workers_quota_switch_assets_preserved(),
)

const drainButtonLabel = $derived(
  isTargetLocalSidecar ? m.workers_quota_switch_drain_remote() : m.workers_quota_switch_drain_current(),
)

const primaryButtonLabel = $derived.by(() => {
  if (isTargetLocalSidecar) return m.workers_quota_switch_disable_remote_and_enable_local()
  if (isCurrentLocalSidecar) {
    return activateTarget
      ? m.workers_quota_switch_disable_local_and_activate()
      : m.workers_quota_switch_disable_local_only()
  }
  return activateTarget ? m.workers_quota_switch_disable_and_activate() : m.workers_quota_switch_disable_current_only()
})

function handleOpenChange(nextOpen: boolean): void {
  if (busy) return
  open = nextOpen
  if (!nextOpen) errorMessage = ''
}

async function invalidateWorkerQueries(ids: string[], includeDesktop = false): Promise<void> {
  const uniqueIds = [...new Set(ids.filter(Boolean))]
  await Promise.all([
    queryClient.invalidateQueries({ queryKey: ['workers'] }),
    ...uniqueIds.map((id) => queryClient.invalidateQueries({ queryKey: ['worker', id] })),
    ...(includeDesktop ? [queryClient.invalidateQueries({ queryKey: DESKTOP_WORKER_STATE_QUERY_KEY })] : []),
  ])
}

async function disableAndSwitch(): Promise<void> {
  if (!currentOnlineWorker || busy || verifying) return
  if (!isTargetLocalSidecar && activateTarget && !targetWorker) return

  busyAction = 'disable-and-switch'
  errorMessage = ''
  let disabledCurrent = false
  const activationId = isCurrentLocalSidecar && activateTarget ? targetWorker?.id : undefined

  try {
    if (isTargetLocalSidecar || (!isCurrentLocalSidecar && !activateTarget)) {
      const result = await changeWorkerSlot(queryClient, currentOnlineWorker.id, { kind: 'release' })
      if (result !== 'released') {
        open = false
        toast.warning(m.workers_quota_switch_verify())
        return
      }
      disabledCurrent = true
    }
    if (isTargetLocalSidecar) {
      // Direction: Online remote worker -> Enable Desktop local Sidecar
      const nextDesktopState = await enableDesktopWorker()
      queryClient.setQueryData(DESKTOP_WORKER_STATE_QUERY_KEY, nextDesktopState)
      await invalidateWorkerQueries(
        [currentOnlineWorker.id, nextDesktopState.worker_id ?? targetWorker?.id ?? ''],
        true,
      )
      toast.success(m.workers_quota_switch_remote_to_local_success({ previous: currentOnlineWorker.name }))
      open = false
      await onSwitched?.()
      return
    }

    if (isCurrentLocalSidecar) {
      // Direction: Online Desktop local Sidecar -> Remote worker (must call disableDesktopWorker to prevent auto-respawn!)
      const nextDesktopState = await disableDesktopWorker()
      queryClient.setQueryData(DESKTOP_WORKER_STATE_QUERY_KEY, nextDesktopState)
      disabledCurrent = true
      if (activationId && targetWorker) {
        try {
          await admin.workers.activate(activationId)
        } catch (error) {
          await verifyWorkerFailure(queryClient, error, activationId)
          throw error
        }
        await invalidateWorkerQueries([currentOnlineWorker.id, targetWorker.id], true)
        toast.success(m.workers_quota_switch_success({ previous: currentOnlineWorker.name, next: targetWorker.name }))
      } else {
        await invalidateWorkerQueries([currentOnlineWorker.id, targetWorker?.id ?? ''], true)
        toast.success(m.workers_quota_switch_local_disabled_success({ previous: currentOnlineWorker.name }))
      }
      open = false
      await onSwitched?.()
      return
    }

    if (activateTarget && targetWorker) {
      const result = await changeWorkerSlot(queryClient, currentOnlineWorker.id, {
        kind: 'switch',
        target: targetWorker.id,
      })
      if (result !== 'switched') {
        open = false
        toast.warning(m.workers_quota_switch_verify())
        return
      }
      toast.success(m.workers_quota_switch_success({ previous: currentOnlineWorker.name, next: targetWorker.name }))
    } else {
      await invalidateWorkerQueries([currentOnlineWorker.id, targetWorker?.id ?? ''])
      toast.success(m.workers_quota_switch_remote_disabled_success({ previous: currentOnlineWorker.name }))
    }
    open = false
    await onSwitched?.()
  } catch (error) {
    const detail =
      isTargetLocalSidecar || isCurrentLocalSidecar
        ? localizeDesktopWorkerError(error)
        : localizeBackendErrorMessage(error)
    if (disabledCurrent) {
      if (!verifying)
        await invalidateWorkerQueries(
          [currentOnlineWorker.id, targetWorker?.id ?? ''],
          isTargetLocalSidecar || isCurrentLocalSidecar,
        )
      errorMessage = isTargetLocalSidecar
        ? m.workers_quota_switch_remote_to_local_partial_error({ previous: currentOnlineWorker.name, error: detail })
        : m.workers_quota_switch_partial_error({ previous: currentOnlineWorker.name, error: detail })
    } else {
      errorMessage = detail
    }
  } finally {
    busyAction = null
  }
}

async function drainCurrent(): Promise<void> {
  if (!currentOnlineWorker || busy || verifying) return
  const sourceId = currentOnlineWorker.id
  busyAction = 'drain'
  errorMessage = ''
  try {
    await admin.workers.drain(sourceId)
    await invalidateWorkerQueries(
      [currentOnlineWorker.id, targetWorker?.id ?? ''],
      isTargetLocalSidecar || isCurrentLocalSidecar,
    )
    toast.success(m.workers_quota_drain_started({ current: currentOnlineWorker.name }))
    open = false
    await onSwitched?.()
  } catch (error) {
    await verifyWorkerFailure(queryClient, error, sourceId)
    errorMessage = localizeBackendErrorMessage(error)
  } finally {
    busyAction = null
  }
}
</script>

<AlertDialog.Root {open} onOpenChange={handleOpenChange}>
  <AlertDialog.Content
    data-slot="worker-quota-switch-dialog"
    class="max-w-[calc(100%-2rem)]! sm:max-w-lg! shadow-popover">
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
            {descriptionText}
          </AlertDialog.Description>
          <p class="text-xs leading-relaxed text-muted-foreground">
            {assetsPreservedText}
          </p>
        </div>
      </div>
    </AlertDialog.Header>

    <WorkerSwitchVerification {workerIds} />
    {#if errorMessage}
      <p class="text-sm text-destructive" role="alert">{errorMessage}</p>
    {/if}

    <AlertDialog.Footer class="flex-row! flex-wrap justify-end gap-2">
      <AlertDialog.Cancel disabled={busy}>{m.common_cancel()}</AlertDialog.Cancel>
      <Button type="button" variant="outline" disabled={busy || verifying} onclick={() => void drainCurrent()}>
        {#if busyAction === 'drain'}<Spinner data-icon="inline-start" />{/if}
        {drainButtonLabel}
      </Button>
      <Button type="button" disabled={busy || verifying} onclick={() => void disableAndSwitch()}>
        {#if busyAction === 'disable-and-switch'}<Spinner data-icon="inline-start" />{/if}
        {primaryButtonLabel}
      </Button>
    </AlertDialog.Footer>
  </AlertDialog.Content>
</AlertDialog.Root>
