import type { SortingState } from '@tanstack/svelte-table'
import type { StatsModelGroupBy, StatsWindow } from '#lib/types/stats.js'
import { STATS_QUARTER_MS, liveStatsWindow } from '#lib/stats-window.js'
import {
  isPlainObject,
  parseBoolean,
  parseEnum,
  parseFiniteNumber,
  parseSortingState,
  readViewState,
  writeViewState,
} from '#lib/view-state-storage.js'

const STATS_STORAGE_KEY = 'stravia:stats:view-v1'
export const HOUR_MS = 3_600_000
export const STATS_PRESET_HOURS = ['6', '24', '72', '168', '360', '720', '2160', '8760'] as const
const STATS_MODEL_GROUP_BYS = ['route', 'upstream'] as const
const STATS_USAGE_TABS = ['api-keys', 'projects'] as const
type StatsPresetHours = (typeof STATS_PRESET_HOURS)[number]
type StatsHours = StatsPresetHours | ''
export type StatsUsageTab = (typeof STATS_USAGE_TABS)[number]
const PROVIDER_SORT_IDS = [
  'provider',
  'upstream_request_count',
  'upstream_error_count',
  'errorRate',
  'avg_output_tps',
  'allocated_cost',
] as const
const API_KEY_SORT_IDS = [
  'apiKey',
  'request_count',
  'total_input_tokens',
  'total_output_tokens',
  'total_tokens',
  'cache_read_tokens',
  'cache_write_tokens',
  'billing',
  'last_used_at',
] as const
const PROJECT_SORT_IDS = [
  'project',
  'request_count',
  'total_input_tokens',
  'total_output_tokens',
  'total_tokens',
  'cache_read_tokens',
  'cache_write_tokens',
  'billing',
  'last_used_at',
] as const
const WORKER_SORT_IDS = [
  'worker',
  'upstream_request_count',
  'upstream_error_count',
  'avg_duration_ms',
  'image_count',
  'input_characters',
  'audio_duration_ms',
  'allocated_cost',
] as const

interface StatsPersistedViewState extends StatsTableView {
  hours: StatsHours
  spanMs: number
  live: boolean
  window?: StatsWindow
  modelGroupBy: StatsModelGroupBy
}

/** Presentation preferences shared by wide and narrow breakdowns. */
export interface StatsTableView {
  usageTab: StatsUsageTab
  providerSorting: SortingState
  apiKeySorting: SortingState
  projectSorting: SortingState
  workerSorting: SortingState
  showAllProviders: boolean
  showAllApiKeys: boolean
  showAllProjects: boolean
  showAllWorkers: boolean
}

/** One atomic window choice; the span is always the difference between the bounds. */
export interface StatsRange {
  hours: StatsHours
  live: boolean
  window: StatsWindow
}

type StatsRestoredViewState = StatsRange & Partial<StatsPersistedViewState>

function parseStatsViewState(value: unknown): StatsRestoredViewState | undefined {
  if (!isPlainObject(value)) return undefined
  const presetHours = parseEnum(value.hours, STATS_PRESET_HOURS)
  const savedLive = parseBoolean(value.live)
  const savedSpanMs = parseFiniteNumber(value.spanMs)

  let restoredHours: StatsHours = '24'
  let restoredSpanMs = 24 * HOUR_MS
  let restoredLive = true
  let restoredWindow = liveStatsWindow(restoredSpanMs)

  let restoredFixed = false
  if (savedLive === false && isPlainObject(value.window)) {
    const startAt = parseFiniteNumber(value.window.start_at)
    const endAt = parseFiniteNumber(value.window.end_at)
    if (startAt !== undefined && endAt !== undefined && startAt < endAt) {
      const rangeSpanMs = endAt - startAt
      if (Number.isFinite(rangeSpanMs) && rangeSpanMs > 0 && endAt <= liveStatsWindow(rangeSpanMs).end_at) {
        restoredHours = presetHours && Number(presetHours) * HOUR_MS === rangeSpanMs ? presetHours : ''
        restoredSpanMs = rangeSpanMs
        restoredLive = false
        restoredWindow = { start_at: startAt, end_at: endAt }
        restoredFixed = true
      }
    }
  }

  if (!restoredFixed) {
    if (presetHours !== undefined) {
      restoredHours = presetHours
      restoredSpanMs = Number(presetHours) * HOUR_MS
      restoredLive = true
      restoredWindow = liveStatsWindow(restoredSpanMs)
    } else if (
      savedLive === true &&
      value.hours === '' &&
      savedSpanMs !== undefined &&
      savedSpanMs > 0 &&
      liveStatsWindow(savedSpanMs).start_at > 0
    ) {
      restoredHours = ''
      restoredSpanMs = savedSpanMs
      restoredLive = true
      restoredWindow = liveStatsWindow(restoredSpanMs)
    }
  }

  return {
    hours: restoredHours,
    spanMs: restoredSpanMs,
    live: restoredLive,
    window: restoredWindow,
    modelGroupBy: parseEnum(value.modelGroupBy, STATS_MODEL_GROUP_BYS),
    usageTab: parseEnum(value.usageTab, STATS_USAGE_TABS),
    providerSorting: parseSortingState(value.providerSorting, PROVIDER_SORT_IDS),
    apiKeySorting: parseSortingState(value.apiKeySorting, API_KEY_SORT_IDS),
    projectSorting: parseSortingState(value.projectSorting, PROJECT_SORT_IDS),
    workerSorting: parseSortingState(value.workerSorting, WORKER_SORT_IDS),
    showAllProviders: parseBoolean(value.showAllProviders),
    showAllApiKeys: parseBoolean(value.showAllApiKeys),
    showAllProjects: parseBoolean(value.showAllProjects),
    showAllWorkers: parseBoolean(value.showAllWorkers),
  }
}

// Keep project ranges per tab, so another tab's preset cannot change a project switch.
function tabStorage(): Storage | undefined {
  try {
    return globalThis.sessionStorage
  } catch {
    return undefined
  }
}

// Keep the legacy local snapshot as a default for new tabs; never re-read another tab's
// window when returning to an existing workspace. Project state stays session-only.
const GLOBAL_TAB_KEY = STATS_STORAGE_KEY + ':global'

/** Restore this tab's presentation. In a project, a valid URL range takes precedence. */
export function restoreStatsView(
  projectScoped: boolean,
  query: Pick<URLSearchParams, 'get' | 'has'>,
): StatsRestoredViewState | undefined {
  const storage = tabStorage()
  if (!projectScoped)
    return (
      (storage && readViewState(GLOBAL_TAB_KEY, parseStatsViewState, storage)) ??
      readViewState(STATS_STORAGE_KEY, parseStatsViewState)
    )
  const saved = storage && readViewState(STATS_STORAGE_KEY, parseStatsViewState, storage)
  const fixed = query.has('start_at') || query.has('end_at')
  const start = Number(query.get('start_at'))
  const end = Number(query.get('end_at'))
  const span = fixed ? end - start : Number(query.get('duration_ms'))
  const now = liveStatsWindow(span)
  if (!Number.isSafeInteger(span) || span <= 0 || span % STATS_QUARTER_MS || now.start_at < 0) return saved
  if (
    fixed &&
    (!query.get('start_at')?.trim() ||
      !Number.isSafeInteger(start) ||
      start < 0 ||
      start % STATS_QUARTER_MS ||
      end > now.end_at)
  )
    return saved
  return {
    ...saved,
    hours: parseEnum(String(span / HOUR_MS), STATS_PRESET_HOURS) ?? '',
    spanMs: span,
    live: !fixed,
    window: fixed ? { start_at: start, end_at: end } : now,
  }
}

/** Save only presentation and time, never the active selection or project ID. */
export function saveStatsView(projectScoped: boolean, state: StatsPersistedViewState): void {
  const storage = tabStorage()
  if (storage) writeViewState(projectScoped ? STATS_STORAGE_KEY : GLOBAL_TAB_KEY, state, storage)
  if (!projectScoped) writeViewState(STATS_STORAGE_KEY, state)
}
