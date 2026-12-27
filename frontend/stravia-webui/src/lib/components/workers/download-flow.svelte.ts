import { needsVerification } from '#lib/resource-writes.js'
import { useQueryClient } from '@tanstack/svelte-query'
import { onDestroy } from 'svelte'
import { toast } from 'svelte-sonner'
import { admin, isLicenseAcceptanceRequiredError, workerWriteGuard, runWorkerWrite } from '#lib/admin-client.js'
import { localizeBackendErrorMessage } from '#lib/backend-error.js'
import type { EnqueueModelDownloadRequest, HardwareFitEstimate, HubKind } from '#lib/types/worker.js'
import type { LicenseGateContext, LiveDownloadJob } from '#lib/worker-models-workspace.js'

/** Immutable request retained through the optional memory and license confirmations. */
export interface PendingDownloadIntent {
  displayName: string
  payload: EnqueueModelDownloadRequest
  hardwareFit?: HardwareFitEstimate | null
  licenseUrl?: string | null
  hub?: HubKind | null
  repoId?: string | null
  licenseId?: string | null
  stayOnCurrentTab?: boolean
}

type Gate =
  | { kind: 'memory'; intent: PendingDownloadIntent }
  | { kind: 'license'; intent: PendingDownloadIntent; context: LicenseGateContext; accepted: boolean }

/** One worker-scoped enqueue flow. A failed confirmation stays open for retry with the same payload. */
export function createDownloadFlow(workerId: string, onCreated: (job: LiveDownloadJob, stay: boolean) => void) {
  const client = useQueryClient()
  const locked = workerWriteGuard(client, 'worker-downloads')
  let gate = $state.raw<Gate | undefined>()
  let error = $state.raw<unknown>()
  let pending = $state(false)
  let disposed = false
  onDestroy(() => {
    disposed = true
  })

  function dismiss() {
    if (pending) return
    gate = undefined
    error = undefined
  }

  async function enqueue(intent: PendingDownloadIntent) {
    if (pending || locked(workerId) || disposed) return
    pending = true
    error = undefined
    try {
      await runWorkerWrite(client, 'worker-downloads', workerId, async () => {
        if (gate?.kind === 'license' && !gate.accepted) {
          await admin.workers.models.acceptLicense(workerId, {
            model_source_key: gate.context.modelSourceKey,
            license_id: gate.context.licenseId,
          })
          if (disposed) return
          gate = { ...gate, accepted: true }
        }
        const job = await admin.workers.downloads.enqueue(workerId, intent.payload)
        if (disposed) return
        gate = undefined
        onCreated(job, Boolean(intent.stayOnCurrentTab))
      })
    } catch (cause) {
      if (disposed) return
      if (isLicenseAcceptanceRequiredError(cause)) {
        gate = {
          kind: 'license',
          intent,
          accepted: false,
          context: {
            modelDisplayName: intent.displayName,
            modelSourceKey: cause.modelSourceKey,
            licenseId: cause.licenseId || intent.licenseId || 'unknown',
            licenseClass: cause.licenseClass,
            licenseUrl: cause.licenseUrl ?? intent.licenseUrl,
            hub: intent.hub,
            repoId: intent.repoId ?? intent.payload.source_metadata?.source_repo ?? null,
            gated: cause.gated,
            gatedTokenConfigured: cause.gatedTokenConfigured,
          },
        }
      } else if (needsVerification(cause)) {
        gate = undefined
        toast.error(localizeBackendErrorMessage(cause))
      } else if (gate) {
        error = cause
      } else {
        toast.error(localizeBackendErrorMessage(cause))
      }
    } finally {
      pending = false
    }
  }

  return {
    get memory() {
      return gate?.kind === 'memory' ? gate.intent : null
    },
    get license() {
      return gate?.kind === 'license' ? gate.context : null
    },
    get locked() {
      return locked(workerId)
    },
    get pending() {
      return pending
    },
    get error() {
      return error
    },
    dismiss,
    submit(intent: PendingDownloadIntent) {
      if (gate || pending || locked(workerId) || disposed) return
      if (intent.hardwareFit?.tier === 'insufficient_memory') gate = { kind: 'memory', intent }
      else void enqueue(intent)
    },
    confirm: () => {
      if (gate) void enqueue(gate.intent)
    },
  }
}
