import { onDestroy, tick } from 'svelte'
import { toast } from 'svelte-sonner'
import { bindObservationVisibility, observationRequests } from '#lib/observation-session-visibility.js'
import { admin } from '#lib/admin-client.js'
import { localizeBackendErrorMessage } from '#lib/backend-error.js'
import { provideObservationContents } from '#lib/observation-contents-client.js'
import { ObservationContents } from '#lib/observation-contents.js'
import { navigateToBundle, subscribeToInteractionLive, subscribeToObservations } from '#lib/observation-stream.js'
import { ObservationWorkspace } from '#lib/observation-workspace.svelte.js'

/** Mounted pane commands and counters. A pane is unavailable until its tab has been opened. */
export interface ObservationViewportHandle {
  readonly canvas?: {
    focusLatest(): Promise<void>
    fitAfterAllLoaded(): Promise<void>
    focusNode(id: string, automatic?: boolean): Promise<void>
  }
  readonly platformPanel?: {
    readonly results: {
      readonly loaded: number
      readonly total: number
      readonly refreshing: boolean
      refresh(): Promise<unknown>
    }
  }
}

/** Create once during page initialization. All HTTP and stream reads use the route's immutable scope.
 * Start after restoring the history entry. Teardown cancels both subscriptions and the clock;
 * request errors are presented by the workspace or toasted while the session is active. */
export function createObservationSession(
  projectId: string | undefined,
  viewport: () => ObservationViewportHandle | undefined,
): { ws: ObservationWorkspace; downloadBundle: () => Promise<void>; readonly now: number; start: () => void } {
  let disposed = false
  let now = $state(Date.now())
  let clock: ReturnType<typeof setInterval> | undefined
  let unbindVisibility: (() => void) | undefined
  const requests = observationRequests(projectId, (): string => ws.projectFilter)
  const contents = new ObservationContents(requests.contents, undefined, clearSensitive)
  provideObservationContents(contents)
  const ws: ObservationWorkspace = new ObservationWorkspace(
    requests.api,
    (sequence, update, connected) => subscribeToObservations(sequence, update, connected, projectId, clearSensitive),
    {
      focusLatest: async () => {
        if (ws.activeTab !== 'interactions') return
        await tick()
        await viewport()?.canvas?.focusLatest()
      },
      focusNode: async (id, automatic) => {
        if (ws.activeTab !== 'interactions') return
        await tick()
        await viewport()?.canvas?.focusNode(id, automatic)
      },
      fitAfterAllLoaded: async () => {
        if (ws.activeTab !== 'interactions') return
        await tick()
        await viewport()?.canvas?.fitAfterAllLoaded()
      },
      clearContents: (refreshing) => (refreshing ? contents.refreshAuthentication() : contents.clear()),
      cancelRequests: () => {
        if (requests.signal.aborted) return
        requests.abort()
        requests.resume()
      },
      onError: (error) => {
        if (!disposed) toast.error(localizeBackendErrorMessage(error))
      },
    },
    (id, update, connected) => subscribeToInteractionLive(id, update, connected, projectId, clearSensitive),
  )

  let issuing = false
  async function downloadBundle(): Promise<void> {
    if (issuing || disposed || document.hidden) return
    const target = ws.bundleTarget()
    const signal = requests.signal
    if (!target || signal.aborted) return
    const scope = requests.scope()
    const current = () => {
      const selected = ws.bundleTarget()
      return (
        !disposed &&
        !signal.aborted &&
        !document.hidden &&
        scope === requests.scope() &&
        selected?.selection === target.selection &&
        selected.id === target.id &&
        selected.kind === target.kind
      )
    }
    issuing = true
    try {
      const ticket = await admin.observations.issueBundleTicket(target.kind, target.id, undefined, scope, signal)
      await navigateToBundle(ticket, current)
    } catch (error) {
      if (current()) toast.error(localizeBackendErrorMessage(error))
    } finally {
      issuing = false
    }
  }

  function clearSensitive() {
    if (!disposed) ws.clearSensitive()
  }

  onDestroy(() => {
    disposed = true
    contents.clear()
    if (unbindVisibility) unbindVisibility()
    else requests.abort()
    clearInterval(clock)
    ws.dispose()
  })

  return {
    ws,
    downloadBundle,
    get now() {
      return now
    },
    start() {
      if (clock !== undefined || disposed) return
      unbindVisibility = bindObservationVisibility(ws, document, requests)
      clock = setInterval(() => {
        now = Date.now()
        if (!document.hidden) ws.advanceClock()
      }, 1000)
    },
  }
}
