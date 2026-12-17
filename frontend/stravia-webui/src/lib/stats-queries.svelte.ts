import { createQuery } from '@tanstack/svelte-query'
import { admin } from '#lib/admin-client.js'
import { experimentalFeatures } from '#lib/experimental-features.svelte.js'
import * as m from '#lib/paraglide/messages.js'
import type { StatsFilter, StatsWindow, StatsModelGroupBy } from '#lib/types/stats.js'
import type { ActivityPlan } from '#lib/stats-chart.js'
import { deriveStatsFilter, type StatsSelectionState } from '#lib/stats-workers.js'

interface Scope {
  projectId?: string
  selection: StatsSelectionState
  window: StatsWindow
  trendBucketSeconds: number
  modelGroupBy: StatsModelGroupBy
  activityPlan: ActivityPlan
  activityEnabled: boolean
}

/** Create one observer set per mounted workspace. Read scope through reactive getters;
 * every request captures the same window and filter as its query key. */
export function createStatsQueries(scope: Scope) {
  const projectId = $derived(scope.projectId)
  const projectScoped = $derived(projectId !== undefined)
  const window = $derived(scope.window)
  const projectSelection = $derived(scope.selection.projects)
  // 明细可用于切换筛选维度。仅密钥明细支持按单个项目归属查询，不能合并不同项目的同名密钥。
  const keyProjectId = $derived.by(() => {
    if (projectScoped) return projectId
    const selected = Object.keys(projectSelection).filter((id) => projectSelection[id])
    return selected.length === 1 ? selected[0] : undefined
  })
  const providersQuery = createQuery(() => ({
    enabled: !projectScoped,
    queryKey: ['stats-providers', window.start_at, window.end_at, projectId],
    queryFn: ({ queryKey }) => admin.stats.providers({ start_at: Number(queryKey[1]), end_at: Number(queryKey[2]) }),
    refetchInterval: 30_000,
  }))
  const apiKeysQuery = createQuery(() => {
    const view = window
    const id = keyProjectId
    return {
      queryKey: ['stats-api-keys', view, id],
      queryFn: () => admin.stats.apiKeys(view, id),
      refetchInterval: 30_000,
    }
  })
  const projectsStatsQuery = createQuery(() => ({
    enabled: !projectScoped,
    queryKey: ['stats-projects', window.start_at, window.end_at, projectId],
    queryFn: ({ queryKey }) => admin.stats.projects({ start_at: Number(queryKey[1]), end_at: Number(queryKey[2]) }),
    refetchInterval: 30_000,
  }))
  const workersEnabled = $derived(!projectScoped && experimentalFeatures.isEnabled('workers'))
  const workersListQuery = createQuery(() => ({
    queryKey: ['workers'],
    queryFn: admin.workers.list,
    enabled: workersEnabled,
    refetchInterval: 30_000,
  }))
  const workersStatsQuery = createQuery(() => ({
    queryKey: ['stats-workers', window.start_at, window.end_at],
    queryFn: ({ queryKey }) => admin.stats.workers({ start_at: Number(queryKey[1]), end_at: Number(queryKey[2]) }),
    enabled: workersEnabled,
    refetchInterval: 30_000,
  }))
  const providerIds = $derived(providersQuery.data?.flatMap(({ provider_id }) => (provider_id ? [provider_id] : [])))
  const apiKeyIds = $derived(apiKeysQuery.data?.map(({ api_key_id }) => api_key_id))
  const workerIds = $derived(
    workersEnabled ? workersStatsQuery.data?.flatMap(({ worker_id }) => (worker_id ? [worker_id] : [])) : [],
  )
  const statsFilter = $derived<StatsFilter | undefined>(
    projectId !== undefined
      ? { project_ids: [projectId] }
      : deriveStatsFilter(scope.selection, { providerIds, apiKeyIds, workerIds }),
  )
  const activityQuery = createQuery(() => {
    const plan = scope.activityPlan
    const filter = statsFilter
    const range = { start_at: plan.startMs, end_at: plan.endMs }
    return {
      queryKey: ['stats-series', range, plan.bucketMs / 1_000, filter],
      queryFn: () => admin.stats.series(range, plan.bucketMs / 1_000, filter),
      enabled: scope.activityEnabled,
      refetchInterval: 30_000,
    }
  })
  const overviewQuery = createQuery(() => {
    const view = window
    const filter = statsFilter
    return {
      queryKey: ['stats-overview', view, filter],
      queryFn: () => admin.stats.overview(view, filter),
      refetchInterval: 30_000,
    }
  })
  const seriesQuery = createQuery(() => {
    const trendBucketSeconds = scope.trendBucketSeconds
    const view = window
    const filter = statsFilter
    return {
      queryKey: ['stats-series', view, trendBucketSeconds, filter],
      queryFn: () => admin.stats.series(view, trendBucketSeconds, filter),
      refetchInterval: 30_000,
    }
  })
  const modelsQuery = createQuery(() => {
    const view = window
    const filter = statsFilter
    const groupBy = scope.modelGroupBy
    return {
      queryKey: ['stats-models', view, filter, groupBy],
      queryFn: () => admin.stats.models(view, filter, groupBy),
      refetchInterval: 30_000,
    }
  })
  const anyError = $derived(
    overviewQuery.error ??
      seriesQuery.error ??
      activityQuery.error ??
      providersQuery.error ??
      apiKeysQuery.error ??
      projectsStatsQuery.error ??
      (workersEnabled ? (workersStatsQuery.error ?? workersListQuery.error) : null) ??
      modelsQuery.error,
  )
  const analyticsFetching = $derived.by(() => {
    const overview = overviewQuery.isFetching
    const series = seriesQuery.isFetching
    const activity = activityQuery.isFetching
    const providers = providersQuery.isFetching
    const apiKeys = apiKeysQuery.isFetching
    const projects = projectsStatsQuery.isFetching
    const workers = workersEnabled && (workersStatsQuery.isFetching || workersListQuery.isFetching)
    const models = modelsQuery.isFetching
    return overview || series || activity || providers || apiKeys || projects || workers || models
  })
  const failedAnalyticsLabels = $derived.by(() => {
    const labels: string[] = []
    if (overviewQuery.error) labels.push(m.stats_summary())
    if (seriesQuery.error) labels.push(m.stats_time_series())
    if (activityQuery.error && activityQuery.error !== seriesQuery.error) labels.push(m.stats_token_activity())
    if (modelsQuery.error) labels.push(m.common_models())
    if (providersQuery.error) labels.push(m.common_model_services())
    if (workersEnabled && (workersStatsQuery.error || workersListQuery.error)) labels.push(m.stats_workers())
    if (apiKeysQuery.error) labels.push(m.app_shell_nav_api_keys())
    if (projectsStatsQuery.error) labels.push(m.app_shell_nav_projects())
    return labels
  })
  function retryAll(): void {
    const tasks: Promise<unknown>[] = [
      overviewQuery.refetch(),
      seriesQuery.refetch(),
      activityQuery.refetch(),
      apiKeysQuery.refetch(),
      modelsQuery.refetch(),
    ]
    if (!projectScoped) tasks.push(providersQuery.refetch(), projectsStatsQuery.refetch())
    if (workersEnabled) {
      tasks.push(workersListQuery.refetch(), workersStatsQuery.refetch())
    }
    void Promise.all(tasks)
  }
  return {
    overviewQuery,
    modelsQuery,
    seriesQuery,
    activityQuery,
    providersQuery,
    apiKeysQuery,
    projectsStatsQuery,
    workersListQuery,
    workersStatsQuery,
    retryAll,
    get keyProjectId() {
      return keyProjectId
    },
    get workersEnabled() {
      return workersEnabled
    },
    get statsFilter() {
      return statsFilter
    },
    get anyError() {
      return anyError
    },
    get analyticsFetching() {
      return analyticsFetching
    },
    get failedAnalyticsLabels() {
      return failedAnalyticsLabels
    },
  }
}
