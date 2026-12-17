import type { RowSelectionState } from '@tanstack/svelte-table'
import type { StatsFilter, WorkerStats } from '#lib/types/stats.js'
import type { WorkerSummaryView } from '#lib/types/worker.js'

export type StatsSelectionDimension = 'providers' | 'apiKeys' | 'workers' | 'projects'

export interface StatsSelectionState {
  providers: RowSelectionState
  apiKeys: RowSelectionState
  workers: RowSelectionState
  projects: RowSelectionState
}

/** Full, unsliced dimension IDs, omitted while loading. Project scope is independent of traffic. */
export interface AvailableStatsSelectionIds {
  providerIds?: readonly string[]
  apiKeyIds?: readonly string[]
  workerIds?: readonly string[]
}

/** 零 Worker 纯云端不变量：仅当已注册至少一个节点或当前时间窗有节点流量时展示 Workers 统计表。 */
export function shouldShowWorkersStatsSection(registeredWorkersCount: number, workerStatsCount: number): boolean {
  return registeredWorkersCount > 0 || workerStatsCount > 0
}

export function clearStatsSelection(): StatsSelectionState {
  return { providers: {}, apiKeys: {}, workers: {}, projects: {} }
}

/** 单行点选切换；选中某个维度的行时清空另外几个互斥维度。 */
export function toggleStatsSelection(
  state: StatsSelectionState,
  dimension: StatsSelectionDimension,
  id: string,
  selected: boolean,
): StatsSelectionState {
  const nextDimension = { ...state[dimension] }
  if (selected) nextDimension[id] = true
  else delete nextDimension[id]
  return applyStatsSelectionChange(state, dimension, nextDimension)
}

/** 表格整批选择变更；非空时清空另外几个互斥维度。 */
export function applyStatsSelectionChange(
  state: StatsSelectionState,
  dimension: StatsSelectionDimension,
  next: RowSelectionState,
): StatsSelectionState {
  if (!Object.values(next).some(Boolean)) {
    return { ...state, [dimension]: {} }
  }
  return {
    providers: dimension === 'providers' ? next : {},
    apiKeys: dimension === 'apiKeys' ? next : {},
    workers: dimension === 'workers' ? next : {},
    projects: dimension === 'projects' ? next : {},
  }
}

function selectedIds(selection: RowSelectionState, rowIds: readonly string[] | undefined): string[] {
  const ids = Object.keys(selection)
  if (ids.length === 0) return ids
  const rows = rowIds && new Set(rowIds)
  return ids.filter((id) => selection[id] && (rows == null || rows.has(id))).sort()
}

/**
 * 推导互斥的 StatsFilter；项目即使没有流量也不扩大范围，其余已选 id 与当前窗口内的行取交集，
 * 行尚未加载时先按已选 id 请求，避免窗口切换时闪现未筛选数据。
 */
export function deriveStatsFilter(
  state: StatsSelectionState,
  available: AvailableStatsSelectionIds,
): StatsFilter | undefined {
  const providerIds = selectedIds(state.providers, available.providerIds)
  if (providerIds.length > 0) return { provider_ids: providerIds }
  const workerIds = selectedIds(state.workers, available.workerIds)
  if (workerIds.length > 0) return { worker_ids: workerIds }
  const projectIds = selectedIds(state.projects, undefined)
  if (projectIds.length > 0) return { project_ids: projectIds }
  const apiKeyIds = selectedIds(state.apiKeys, available.apiKeyIds)
  return apiKeyIds.length > 0 ? { api_key_ids: apiKeyIds } : undefined
}

/**
 * 为 Workers 统计表行生成紧凑的等宽次行标识（节点 ID 与已激活组件/引擎）。
 * 展示名与 ID 一致且无组件摘要时返回 null，避免重复信息。
 */
export function workerStatsSubtext(
  worker: Pick<WorkerStats, 'worker_id' | 'worker_name'>,
  summary?: Pick<WorkerSummaryView, 'installed_components'> | null,
): string | null {
  const parts: string[] = []
  const workerId = worker.worker_id?.trim()
  const workerName = worker.worker_name?.trim()
  if (workerId && workerId !== workerName) {
    parts.push(workerId)
  }
  const engines = (summary?.installed_components ?? [])
    .filter((component) => component.active && component.component_id.trim())
    .map((component) => component.component_id.trim())
  if (engines.length > 0) {
    parts.push([...new Set(engines)].join(', '))
  }
  return parts.length > 0 ? parts.join(' · ') : null
}
