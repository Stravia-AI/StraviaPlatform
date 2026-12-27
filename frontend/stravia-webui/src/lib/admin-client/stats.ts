import {
  checkedOverview,
  checkedSeries,
  checkedModels,
  checkedProviders,
  checkedApiKeyStats,
} from '#lib/account-response.js'
import { adminSdk } from '#lib/admin-sdk.js'
import { readReport, reports } from '#lib/report-response.js'
import {
  statsOverview,
  statsRuntimeResources,
  statsSeries,
  statsModels,
  statsProviders,
  statsWorkers,
  statsApiKeys,
  statsProjects,
} from '#lib/generated/admin/index.js'
import type { StatsFilter, StatsWindow } from '#lib/types/stats.js'
import type { ResourceRange } from '#lib/types/runtime-resources.js'

function statsQuery(window?: StatsWindow, filter?: StatsFilter) {
  // 后端 Query 不接受重复键，id 列表以逗号分隔；id 不含逗号。
  return {
    ...window,
    provider_ids: filter && 'provider_ids' in filter ? filter.provider_ids.join(',') : undefined,
    api_key_ids: filter && 'api_key_ids' in filter ? filter.api_key_ids.join(',') : undefined,
    worker_ids: filter && 'worker_ids' in filter ? filter.worker_ids.join(',') : undefined,
    project_ids: filter && 'project_ids' in filter ? filter.project_ids.join(',') : undefined,
  }
}

export const stats = {
  runtimeResources: async (range: ResourceRange) =>
    (
      await readReport(
        statsRuntimeResources({ ...adminSdk, query: { range }, cache: 'no-store' }),
        reports.runtimeResources,
      )
    ).data,
  overview: async (window?: StatsWindow, filter?: StatsFilter) =>
    checkedOverview(
      (await readReport(statsOverview({ ...adminSdk, query: statsQuery(window, filter) }), reports.overview)).data,
    ),
  series: async (window?: StatsWindow, bucket?: number, filter?: StatsFilter) =>
    checkedSeries(
      (await readReport(statsSeries({ ...adminSdk, query: { ...statsQuery(window, filter), bucket } }), reports.series))
        .data,
    ),
  models: async (window?: StatsWindow, filter?: StatsFilter, group_by?: 'route' | 'upstream') =>
    checkedModels(
      (
        await readReport(
          statsModels({ ...adminSdk, query: { ...statsQuery(window, filter), group_by } }),
          reports.models,
        )
      ).data,
    ),
  providers: async (query?: StatsWindow) =>
    checkedProviders((await readReport(statsProviders({ ...adminSdk, query }), reports.providers)).data),
  workers: async (query?: StatsWindow) =>
    (await readReport(statsWorkers({ ...adminSdk, query }), reports.workers)).data,
  apiKeys: async (window?: StatsWindow, project_id?: string) =>
    checkedApiKeyStats(
      (await readReport(statsApiKeys({ ...adminSdk, query: { ...window, project_id } }), reports.apiKeys)).data,
    ),
  projects: async (query?: StatsWindow) =>
    (await readReport(statsProjects({ ...adminSdk, query }), reports.projects)).data,
}
