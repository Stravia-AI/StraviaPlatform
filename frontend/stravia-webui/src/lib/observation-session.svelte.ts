import { onDestroy, tick } from 'svelte'
import { toast } from 'svelte-sonner'
import { admin } from '#lib/admin-client.js'
import { localizeBackendErrorMessage } from '#lib/backend-error.js'
import { provideObservationContents } from '#lib/observation-contents-client.js'
import { ObservationContents } from '#lib/observation-contents.js'
import { navigateToBundle, subscribeToInteractionLive, subscribeToObservations } from '#lib/observation-stream.js'
import { ObservationWorkspace, type ObservationWorkspaceApi } from '#lib/observation-workspace.svelte.js'

/** Mounted pane commands and counters. A pane is unavailable until its tab has been opened. */
export interface ObservationViewportHandle {
  readonly canvas?: {
    focusLatest(): Promise<void>
    fitAfterAllLoaded(): Promise<void>
    focusNode(id: string): Promise<void>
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
  const observations = admin.observations
  const api: ObservationWorkspaceApi = projectId
    ? {
        forest: (query) => observations.forest({ ...query, project_id: projectId }),
        changes: (query) => observations.changes({ ...query, filters: { ...query.filters, project_id: projectId } }),
        clientErrors: (query) => observations.clientErrors({ ...query, project_id: projectId }),
        upstreamErrors: (query) => observations.upstreamErrors({ ...query, project_id: projectId }),
        interaction: (id, query) => observations.interaction(id, { ...query, project_id: projectId }),
        interactionEvents: (id, query) => observations.interactionEvents(id, query, projectId),
        clientError: (kind, id) => observations.clientError(kind, id, projectId),
        upstreamError: (id) => observations.upstreamError(id, projectId),
      }
    : observations
  provideObservationContents(new ObservationContents((ids, etag) => observations.contents(ids, etag, projectId)))
  const ws = new ObservationWorkspace(
    api,
    (sequence, update, connected) => subscribeToObservations(sequence, update, connected, projectId),
    {
      focusLatest: async () => {
        if (ws.activeTab !== 'interactions') return
        await tick()
        await viewport()?.canvas?.focusLatest()
      },
      focusNode: async (id) => {
        if (ws.activeTab !== 'interactions') return
        await tick()
        await viewport()?.canvas?.focusNode(id)
      },
      fitAfterAllLoaded: async () => {
        if (ws.activeTab !== 'interactions') return
        await tick()
        await viewport()?.canvas?.fitAfterAllLoaded()
      },
      onError: (error) => {
        if (!disposed) toast.error(localizeBackendErrorMessage(error))
      },
    },
    (id, update) => subscribeToInteractionLive(id, update, undefined, projectId),
  )

  async function downloadBundle(): Promise<void> {
    const target = ws.bundleTarget()
    if (!target) return
    try {
      const ticket = await observations.issueBundleTicket(target.kind, target.id, undefined, projectId)
      if (!disposed) await navigateToBundle(ticket)
    } catch (error) {
      toast.error(localizeBackendErrorMessage(error))
    }
  }

  onDestroy(() => {
    disposed = true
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
      void ws.start()
      clock = setInterval(() => {
        now = Date.now()
        ws.advanceClock()
      }, 1000)
    },
  }
}
