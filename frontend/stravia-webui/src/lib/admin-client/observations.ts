import { observationData } from '#lib/observation-snapshot.js'
import { weakEtagsMatch } from '#lib/observation-contents.js'
import { adminSdk, observationFetch } from '#lib/admin-sdk.js'
import {
  observationInteractionForest,
  observationContents,
  observationDebug,
  observationDebugClear,
  observationPlatformErrorList,
  observationPlatformErrorDetail,
  observationPlatformErrorBundle,
  observationHistoryClear,
  observationInteractionBundle,
  observationRejectionBundle,
  performanceRecording,
  performanceRecordingUpdate,
  performanceExport,
  observationInteractionDetail,
  observationInteractionEvents,
  observationInteractionChanges,
  observationClientErrorList,
  observationClientErrorGroups,
  observationClientErrorDetail,
  observationUpstreamErrorList,
  observationUpstreamErrorDetail,
} from '#lib/generated/admin/index.js'
import type { StatsWindow } from '#lib/types/stats.js'
import type {
  ForestPage,
  ForestQuery,
  RootChangesQuery,
  RootChangesPage,
  ClientErrorQuery,
  ClientErrorPage,
  ClientErrorGroup,
  ClientErrorDetail,
  ClientErrorSummary,
  UpstreamErrorQuery,
  UpstreamErrorPage,
  UpstreamErrorDetail,
  InteractionDetail,
  InteractionEventsQuery,
  InteractionEventsPage,
  ObservationContentsPage,
  ObservationContentsResponse,
  DebugState,
  PerformanceRecordingState,
  PlatformErrorDetail,
  PlatformErrorPage,
  PlatformErrorQuery,
  ClearHistoryResult,
  DownloadTicket,
  BundleResourceKind,
} from '#lib/types.js'

export const observations = {
  clientErrorGroups: async (query: StatsWindow & { project_id: string }, signal?: AbortSignal) =>
    observationData<{ total: number; items: ClientErrorGroup[] }>(
      (await observationClientErrorGroups({ ...adminSdk, query, signal })).data,
      'groups',
    ),
  clientErrors: async (query: ClientErrorQuery, signal?: AbortSignal) =>
    observationData<ClientErrorPage>(
      (await observationClientErrorList({ ...adminSdk, signal, query })).data,
      'clientErrors',
    ),
  clientError: async (kind: ClientErrorSummary['kind'], id: string, project_id?: string, signal?: AbortSignal) =>
    observationData<ClientErrorDetail>(
      (await observationClientErrorDetail({ ...adminSdk, signal, path: { kind, id }, query: { project_id } })).data,
      'clientError',
      id,
      kind,
    ),
  upstreamErrors: async (query: UpstreamErrorQuery, signal?: AbortSignal) =>
    observationData<UpstreamErrorPage>(
      (await observationUpstreamErrorList({ ...adminSdk, signal, query })).data,
      'upstreamErrors',
    ),
  upstreamError: async (id: string, project_id?: string, signal?: AbortSignal) =>
    observationData<UpstreamErrorDetail>(
      (await observationUpstreamErrorDetail({ ...adminSdk, signal, path: { id }, query: { project_id } })).data,
      'upstreamError',
      id,
    ),
  forest: async (query: ForestQuery, signal?: AbortSignal) =>
    observationData<ForestPage>((await observationInteractionForest({ ...adminSdk, signal, query })).data, 'forest'),
  changes: async (body: RootChangesQuery, signal?: AbortSignal) =>
    observationData<RootChangesPage>(
      (await observationInteractionChanges({ ...adminSdk, signal, body })).data,
      'changes',
    ),
  interaction: async (id: string, query: ForestQuery = {}, signal?: AbortSignal) => {
    const { provider, worker, model, api_key, project_id, status, min_runs } = query
    return observationData<InteractionDetail>(
      (
        await observationInteractionDetail({
          ...adminSdk,
          signal,
          path: { id },
          query: { provider, worker, model, api_key, project_id, status, min_runs },
        })
      ).data,
      'interaction',
      id,
    )
  },
  interactionEvents: async (id: string, query: InteractionEventsQuery, project_id?: string, signal?: AbortSignal) =>
    observationData<InteractionEventsPage>(
      (await observationInteractionEvents({ ...adminSdk, signal, path: { id }, query: { ...query, project_id } })).data,
      'events',
    ),
  contents: async (
    interactionIds: string[],
    ids: number[],
    etag: string | null,
    project_id?: string,
    onReplay?: () => void,
    signal?: AbortSignal,
  ): Promise<ObservationContentsResponse> => {
    const query = { interaction_ids: interactionIds.join(','), ids: ids.join(','), project_id }
    const { data, response, error } = await observationContents({
      ...adminSdk,
      signal,
      ...(onReplay ? { fetch: observationFetch(onReplay) } : {}),
      throwOnError: false,
      query,
      headers: etag === null ? {} : { 'If-None-Match': etag },
      cache: 'no-store',
    })
    if (!response) throw error instanceof Error ? error : new Error('Observation request failed')
    if (response.status === 304) {
      const responseEtag = response.headers.get('ETag')
      if (etag !== null && weakEtagsMatch(responseEtag, etag)) return { status: 'not-modified' }
      throw new Error('Observation contents answered 304 with an unexpected ETag')
    }
    const page = observationData<ObservationContentsPage>(data, 'contents')
    return { status: 'modified', etag: response.headers.get('ETag'), contents: page.contents }
  },
  debug: async (signal?: AbortSignal) =>
    observationData<DebugState>((await observationDebug({ ...adminSdk, signal })).data, 'debug'),
  clearDebug: async () => observationData<DebugState>((await observationDebugClear(adminSdk)).data, 'debug'),
  platformErrors: async (query?: PlatformErrorQuery, signal?: AbortSignal) =>
    observationData<PlatformErrorPage>(
      (await observationPlatformErrorList({ ...adminSdk, query, signal })).data,
      'platformErrors',
    ),
  platformError: async (id: string, signal?: AbortSignal) =>
    observationData<PlatformErrorDetail>(
      (await observationPlatformErrorDetail({ ...adminSdk, path: { id }, signal })).data,
      'platformError',
      id,
    ),
  clearHistory: async () =>
    observationData<ClearHistoryResult>((await observationHistoryClear(adminSdk)).data, 'history'),
  issueBundleTicket: async (
    kind: BundleResourceKind,
    id: string,
    through_sequence?: number,
    project_id?: string,
    signal?: AbortSignal,
  ) => {
    const options = { ...adminSdk, path: { id }, body: { through_sequence }, signal }
    const result =
      kind === 'platform_op'
        ? await observationPlatformErrorBundle(options)
        : kind === 'rejected_request'
          ? await observationRejectionBundle({ ...options, query: { project_id } })
          : await observationInteractionBundle({ ...options, query: { project_id } })
    return observationData<DownloadTicket>(result.data, 'ticket')
  },
}

export const performance = {
  recordingState: async (signal?: AbortSignal) =>
    observationData<PerformanceRecordingState>((await performanceRecording({ ...adminSdk, signal })).data, 'recording'),
  setRecording: async (enabled: boolean, duration_secs?: number) =>
    observationData<PerformanceRecordingState>(
      (await performanceRecordingUpdate({ ...adminSdk, body: { enabled, duration_secs } })).data,
      'recording',
    ),
  export: async (signal?: AbortSignal): Promise<Blob> => {
    const { data }: { data: unknown } = await performanceExport({ ...adminSdk, parseAs: 'blob', signal })
    if (
      !(data instanceof Blob) ||
      data.type !== 'application/zip' ||
      data.size < 22 ||
      (await data.slice(0, 2).text()) !== 'PK'
    )
      throw new Error('Invalid performance archive')
    return data
  },
}
