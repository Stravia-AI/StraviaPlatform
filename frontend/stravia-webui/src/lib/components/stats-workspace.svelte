<script lang="ts">
import RoutePage from '#lib/components/route-page.svelte'
import ChevronRightIcon from '@lucide/svelte/icons/chevron-right'
import XIcon from '@lucide/svelte/icons/x'
import { onMount, untrack, type Snippet } from 'svelte'
import { goto } from '$app/navigation'
import { resolve } from '$app/paths'
import { page } from '$app/state'
import { keyLabeler } from '#lib/key-label.js'
import { STATS_QUARTER_MS, liveStatsWindow, localStatsDateTime, parseLocalStatsDateTime } from '#lib/stats-window.js'
import {
  isPlainObject,
  parseBoolean,
  parseEnum,
  parseFiniteNumber,
  parseSortingState,
  readViewState,
  writeViewState,
} from '#lib/view-state-storage.js'
import type { StatsFilter, StatsWindow } from '#lib/types/stats.js'
import * as Dialog from '#lib/components/ui/dialog/index.js'
import * as Field from '#lib/components/ui/field/index.js'
import { Input } from '#lib/components/ui/input/index.js'
import * as Popover from '#lib/components/ui/popover/index.js'
import { SegmentedControl, type SegmentedControlOption } from '#lib/components/ui/segmented-control/index.js'
import * as Tooltip from '#lib/components/ui/tooltip/index.js'
import * as m from '#lib/paraglide/messages.js'
import RequestFailure from '#lib/components/request-failure.svelte'
import { createQuery } from '@tanstack/svelte-query'
import { renderSnippet, type RowSelectionState, type SortingState } from '@tanstack/svelte-table'
import { admin } from '#lib/admin-client.js'
import { localizeBackendErrorMessage } from '#lib/backend-error.js'
import { getDataTableLabels } from '#lib/data-table-labels.js'
import { experimentalFeatures } from '#lib/experimental-features.svelte.js'
import {
  formatCompactCount,
  formatCompactLogTime,
  formatDuration,
  formatList,
  formatLogTime,
  formatPercent,
  formatTime,
  formatTps,
} from '#lib/format.js'
import {
  detectPhysicalMetricsVisibility,
  formatAudioDuration,
  formatCharCount,
  formatImageCount,
  formatPhysicalMetricsSummary,
} from '#lib/physical-metrics.js'
import {
  buildActivityGrid,
  buildAvailabilityChart,
  buildAvailabilitySummary,
  buildLatencyChart,
  planActivityGrid,
  seriesBucketSeconds,
  sumTokenBreakdown,
  tokenBreakdown,
  type AvailabilityMode,
  type DonutSlice,
  type TokenCategoryKey,
} from '#lib/stats-chart.js'
import { formatLowerBoundMoney, formatMoney, hasMoneyRecords } from '#lib/money.js'
import { STATS_TOP_N, sortStatsRows, visibleStatsRows } from '#lib/stats-table.js'
import {
  clearStatsSelection,
  deriveStatsFilter,
  shouldShowWorkersStatsSection,
  toggleStatsSelection,
  workerStatsSubtext,
} from '#lib/stats-workers.js'
import type {
  ApiKeyStats,
  ProjectStats,
  ModelStats,
  ProviderStats,
  StatsModelGroupBy,
  StatsOverview,
  WorkerStats,
} from '#lib/types.js'
import type { WorkerSummaryView } from '#lib/types/worker.js'
import MetricStrip from '#lib/components/metric-strip.svelte'
import AvailabilityChart from '#lib/components/availability-chart.svelte'
import AvailabilitySummary from '#lib/components/availability-summary.svelte'
import LatencySpeedChart from '#lib/components/latency-speed-chart.svelte'
import LatencySpeedSummary from '#lib/components/latency-speed-summary.svelte'
import StatsDonut from '#lib/components/stats-donut.svelte'
import TokenActivityBars from '#lib/components/token-activity-bars.svelte'
import TokenActivityGrid from '#lib/components/token-activity-grid.svelte'
import TokenActivityLegend from '#lib/components/token-activity-legend.svelte'
import PageHeader from '#lib/components/page-header.svelte'
import StatusIndicator from '#lib/components/status-indicator.svelte'
import { Button } from '#lib/components/ui/button/index.js'
import { DataTable, createDataTableColumnHelper, type DataTableCell } from '#lib/components/ui/data-table/index.js'
import TimeWindowControls from '#lib/components/time-window-controls.svelte'
import { Skeleton } from '#lib/components/ui/skeleton/index.js'

// The workspace shell keys this page by resolved project. Never recover scope from saved filters.
let { projectId }: { projectId?: string } = $props()
const projectScoped = $derived(projectId !== undefined)

const STATS_STORAGE_KEY = 'stravia:stats:view-v1'
const HOUR_MS = 3_600_000
const STATS_PRESET_HOURS = ['6', '24', '72', '168', '360', '720', '2160', '8760'] as const
const STATS_MODEL_GROUP_BYS = ['route', 'upstream'] as const
const STATS_USAGE_TABS = ['api-keys', 'projects'] as const
type StatsPresetHours = (typeof STATS_PRESET_HOURS)[number]
type StatsHours = StatsPresetHours | ''
type StatsUsageTab = (typeof STATS_USAGE_TABS)[number]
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

interface StatsPersistedViewState {
  hours: StatsHours
  spanMs: number
  live: boolean
  window?: StatsWindow
  modelGroupBy: StatsModelGroupBy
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

interface StatsRestoredViewState {
  hours: StatsHours
  spanMs: number
  live: boolean
  window: StatsWindow
  modelGroupBy?: StatsModelGroupBy
  usageTab?: StatsUsageTab
  providerSorting?: SortingState
  apiKeySorting?: SortingState
  projectSorting?: SortingState
  workerSorting?: SortingState
  showAllProviders?: boolean
  showAllApiKeys?: boolean
  showAllProjects?: boolean
  showAllWorkers?: boolean
}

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
function projectViewStorage(): Storage | undefined {
  try {
    return globalThis.sessionStorage
  } catch {
    return undefined
  }
}
const projectStorage = projectViewStorage()
// Use the switcher's absolute pair or rolling duration before any remembered presentation state.
function initialView(): StatsRestoredViewState | undefined {
  if (!projectScoped) return readViewState(STATS_STORAGE_KEY, parseStatsViewState)
  const saved = readViewState(STATS_STORAGE_KEY, parseStatsViewState, projectStorage)
  const query = page.url.searchParams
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
const storedView = untrack(initialView)
let hours = $state<StatsHours>(storedView?.hours ?? '24')
let spanMs = $state(storedView?.spanMs ?? 24 * HOUR_MS)
let live = $state(storedView?.live ?? true)
let window = $state.raw<StatsWindow>(storedView?.window ?? liveStatsWindow(24 * HOUR_MS))
let modelGroupBy = $state<StatsModelGroupBy>(
  untrack(() => (projectScoped ? 'route' : (storedView?.modelGroupBy ?? 'route'))),
)
let usageTab = $state<StatsUsageTab>(untrack(() => (projectScoped ? 'api-keys' : (storedView?.usageTab ?? 'api-keys'))))
const activeUsageTab = $derived<StatsUsageTab>(projectScoped ? 'api-keys' : usageTab)
const usageTabOptions = $derived<readonly SegmentedControlOption<StatsUsageTab>[]>([
  { value: 'api-keys', label: m.app_shell_nav_api_keys() },
  { value: 'projects', label: m.app_shell_nav_projects() },
])
const usageSectionTitleId = $derived(activeUsageTab === 'projects' ? 'analytics-project-title' : 'analytics-key-title')
let openModelTooltipKey = $state<string | null>(null)
let hoveredModelKey = $state<string | null>(null)
let selectedModelKey = $state<string | null>(null)
let otherModelsOpen = $state(false)
let rangeOpen = $state(false)
let draftStart = $state('')
let draftEnd = $state('')
const draftStartMs = $derived(parseLocalStatsDateTime(draftStart))
const draftEndMs = $derived(parseLocalStatsDateTime(draftEnd))
// 每个问题就地显示在出问题的字段下；整刻钟规则本身只在对话框说明里出现一次。
const startIssue = $derived(draftStartMs == null ? m.stats_range_time_invalid() : null)
const endIssue = $derived.by(() => {
  if (draftEndMs == null) return m.stats_range_time_invalid()
  if (draftStartMs != null && draftEndMs <= draftStartMs) return m.stats_range_order_invalid()
  if (draftEndMs > liveStatsWindow(spanMs).end_at) return m.stats_range_future_invalid()
  return null
})
const validDraftRange = $derived(startIssue == null && endIssue == null)
const hoursNumber = $derived(spanMs / HOUR_MS)
const trendBucketSeconds = $derived(seriesBucketSeconds(spanMs))
let activityWidth = $state(0)
let activityHeight = $state(0)
const activityPlan = $derived(
  planActivityGrid({
    startMs: window.start_at,
    endMs: window.end_at,
    widthPx: activityWidth,
    heightPx: activityHeight,
  }),
)

// 供应商、执行节点与 API 密钥三者互斥：长期汇总桶只按单一维度累计，无法组合筛选。
// 选择以行 id 记录；供应商与执行节点只有 id 非空的行可选。
let providerSelection = $state.raw<RowSelectionState>({})
let apiKeySelection = $state.raw<RowSelectionState>({})
const bookmarkedProjects: RowSelectionState = untrack(() => {
  if (projectScoped) return {}
  const query = page.url.searchParams
  const ids = query.get('project_ids') ?? query.get('project_id')
  return ids
    ? Object.fromEntries(
        ids
          .split(',')
          .filter(Boolean)
          .map((id) => [id, true]),
      )
    : {}
})
let projectSelection = $state.raw<RowSelectionState>(bookmarkedProjects)
let workerSelection = $state.raw<RowSelectionState>({})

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
const providerStats = $derived(providersQuery.data ?? [])
const apiKeyStats = $derived(apiKeysQuery.data ?? [])
const projectStats = $derived(projectsStatsQuery.data ?? [])
const registeredWorkers = $derived(workersEnabled ? (workersListQuery.data ?? []) : [])
const registeredWorkersById = $derived(
  new Map<string, WorkerSummaryView>(registeredWorkers.map((worker) => [worker.id, worker])),
)
const workerStats = $derived(workersEnabled ? (workersStatsQuery.data ?? []) : [])
const showWorkersSection = $derived(
  workersEnabled &&
    (workersStatsQuery.isError || shouldShowWorkersStatsSection(registeredWorkers.length, workerStats.length)),
)

const statsFilter = $derived<StatsFilter | undefined>(
  projectId !== undefined
    ? { project_ids: [projectId] }
    : deriveStatsFilter(
        {
          providers: providerSelection,
          apiKeys: apiKeySelection,
          workers: workersEnabled ? workerSelection : {},
          projects: projectSelection,
        },
        {
          providerIds: providersQuery.data?.flatMap((provider) => (provider.provider_id ? [provider.provider_id] : [])),
          apiKeyIds: apiKeysQuery.data?.flatMap((apiKey) => (apiKey.api_key_id ? [apiKey.api_key_id] : [])),
          workerIds: workersEnabled
            ? workersStatsQuery.data?.flatMap((worker) => (worker.worker_id ? [worker.worker_id] : []))
            : [],
          // A selected project may have no traffic in the new window. Never widen it to all projects.
        },
      ),
)
const filteredByProviders = $derived(statsFilter != null && 'provider_ids' in statsFilter)
const filteredByWorkers = $derived(statsFilter != null && 'worker_ids' in statsFilter)
const filteredByProjects = $derived(statsFilter != null && 'project_ids' in statsFilter)
const filtered = $derived(statsFilter != null)
const selectedCount = $derived(
  statsFilter == null
    ? 0
    : 'provider_ids' in statsFilter
      ? statsFilter.provider_ids.length
      : 'worker_ids' in statsFilter
        ? statsFilter.worker_ids.length
        : 'project_ids' in statsFilter
          ? statsFilter.project_ids.length
          : statsFilter.api_key_ids.length,
)

const activityQuery = createQuery(() => {
  const plan = activityPlan
  const filter = statsFilter
  const range = { start_at: plan.startMs, end_at: plan.endMs }
  return {
    queryKey: ['stats-series', range, plan.bucketMs / 1_000, filter],
    queryFn: () => admin.stats.series(range, plan.bucketMs / 1_000, filter),
    enabled: activityWidth > 0 && activityHeight > 0,
    refetchInterval: 30_000,
  }
})
const activityGrid = $derived(buildActivityGrid(activityQuery.data ?? [], activityPlan))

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
  const groupBy = modelGroupBy
  return {
    queryKey: ['stats-models', view, filter, groupBy],
    queryFn: () => admin.stats.models(view, filter, groupBy),
    refetchInterval: 30_000,
  }
})
onMount(() => {
  const timer = setInterval(() => {
    if (!live || document.hidden) return
    const current = liveStatsWindow(spanMs)
    if (current.end_at !== window.end_at) window = current
  }, 30_000)
  return () => {
    clearInterval(timer)
  }
})
function syncProjectWindow(): void {
  if (!projectScoped) return
  const query = live ? 'duration_ms=' + spanMs : 'start_at=' + window.start_at + '&end_at=' + window.end_at
  void goto(resolve(page.url.pathname + '?' + query), { replace: true, reset: false })
}
function selectPreset(value: string): void {
  const preset = parseEnum(value, STATS_PRESET_HOURS)
  if (!preset) return
  hours = preset
  spanMs = Number(preset) * HOUR_MS
  live = true
  window = liveStatsWindow(spanMs)
  syncProjectWindow()
}
function shiftWindow(direction: -1 | 1): void {
  const end_at = window.end_at + direction * spanMs
  if (end_at > liveStatsWindow(spanMs).end_at) return
  live = false
  window = { start_at: window.start_at + direction * spanMs, end_at }
  syncProjectWindow()
}
function returnLive(): void {
  live = true
  window = liveStatsWindow(spanMs)
  syncProjectWindow()
}
function openRange(): void {
  draftStart = localStatsDateTime(window.start_at)
  draftEnd = localStatsDateTime(window.end_at)
  rangeOpen = true
}
function applyRange(): void {
  if (!validDraftRange || draftStartMs == null || draftEndMs == null) return
  spanMs = draftEndMs - draftStartMs
  hours = ''
  window = { start_at: draftStartMs, end_at: draftEndMs }
  live = false
  syncProjectWindow()
  rangeOpen = false
}

const overview = $derived(overviewQuery.data)
const hasTraffic = $derived((overview?.total_requests ?? 0) > 0)
const modelStats = $derived(modelsQuery.data ?? [])
const tableLabels = $derived(getDataTableLabels())

function clearSelection(): void {
  const empty = clearStatsSelection()
  providerSelection = empty.providers
  apiKeySelection = empty.apiKeys
  workerSelection = empty.workers
  projectSelection = empty.projects
}
// 手机列表没有 DataTable，选择动作在此复用；互斥规则与表格的 onSelectionChange 一致。
function applySelectionToggle(
  dimension: 'providers' | 'apiKeys' | 'workers' | 'projects',
  id: string,
  selected: boolean,
): void {
  const next = toggleStatsSelection(
    { providers: providerSelection, apiKeys: apiKeySelection, workers: workerSelection, projects: projectSelection },
    dimension,
    id,
    selected,
  )
  providerSelection = next.providers
  apiKeySelection = next.apiKeys
  workerSelection = next.workers
  projectSelection = next.projects
}
const providerSelectable = (provider: ProviderStats): boolean =>
  provider.provider_id != null && provider.provider_id !== ''
// 空 id 表示未知或已删除的对象，后端无法按它筛选。
const apiKeySelectable = (apiKey: ApiKeyStats): boolean => !projectScoped && apiKey.api_key_id !== ''
const projectSelectable = (project: ProjectStats): boolean => project.project_id !== ''
const workerSelectable = (worker: WorkerStats): boolean => worker.worker_id != null && worker.worker_id !== ''

// 表格不渲染复选框列，选中态由行底色（加 aria-selected / aria-pressed）表达；
// `data-[state=selected]` 变体只命中被选中的行，所以对所有行返回同一个类即可。
const selectedRowClass = (): string => 'data-[state=selected]:bg-accent'
// 手机行向两侧外扩，让选中底色铺满内容区而不是贴着文字。
const MOBILE_SELECTABLE = 'cursor-pointer'
function activateOnKey(event: KeyboardEvent, action: () => void): void {
  if (event.target !== event.currentTarget || (event.key !== 'Enter' && event.key !== ' ')) return
  event.preventDefault()
  action()
}

function providerLabel(provider: ProviderStats): string {
  return `${provider.provider || provider.provider_id || '—'}${provider.deleted ? ` · ${m.stats_deleted_resource()}` : ''}`
}
const keyLabel = $derived(
  keyLabeler(
    apiKeyStats,
    (key) => key.api_key_name,
    (key) => key.api_key_id,
  ),
)
function apiKeyLabel(apiKey: ApiKeyStats): string {
  const label = keyLabel(apiKey)
  return `${label}${apiKey.deleted ? ` · ${m.stats_deleted_resource()}` : ''}`
}
function projectLabel(project: ProjectStats): string {
  return `${project.project_name || project.project_id}${project.deleted ? ` · ${m.stats_deleted_resource()}` : ''}`
}
function workerLabel(worker: WorkerStats): string {
  return `${worker.worker_name || worker.worker_id || '—'}${worker.deleted ? ` · ${m.stats_deleted_resource()}` : ''}`
}
function modelLabel(item: ModelStats): string {
  return `${item.model || item.model_id || '—'}${item.deleted ? ` · ${m.stats_deleted_resource()}` : ''}`
}

// 排序作用于完整集合，再取前 N 项；表格只展示结果，不自行排序。
let providerSorting = $state.raw<SortingState>(storedView?.providerSorting ?? [])
let apiKeySorting = $state.raw<SortingState>(storedView?.apiKeySorting ?? [])
let projectSorting = $state.raw<SortingState>(storedView?.projectSorting ?? [])
let workerSorting = $state.raw<SortingState>(storedView?.workerSorting ?? [])
let modelMediaSorting = $state.raw<SortingState>([])
let showAllProviders = $state(storedView?.showAllProviders ?? false)
let showAllApiKeys = $state(storedView?.showAllApiKeys ?? false)
let showAllProjects = $state(storedView?.showAllProjects ?? false)
let showAllWorkers = $state(storedView?.showAllWorkers ?? false)
let showAllPhysicalModels = $state(false)

$effect(() => {
  const currentWindow = live ? undefined : { start_at: window.start_at, end_at: window.end_at }
  writeViewState<StatsPersistedViewState>(
    STATS_STORAGE_KEY,
    {
      hours,
      spanMs,
      live,
      ...(currentWindow ? { window: currentWindow } : {}),
      modelGroupBy,
      usageTab,
      providerSorting,
      apiKeySorting,
      projectSorting,
      workerSorting,
      showAllProviders,
      showAllApiKeys,
      showAllProjects,
      showAllWorkers,
    },
    projectScoped ? projectStorage : undefined,
  )
})

// 上游错误率按该供应商自身的尝试计；没有上游请求时保持未知（“—”），不补成 0%。
function providerErrorRate(provider: ProviderStats): number | null {
  return provider.upstream_request_count > 0 ? provider.upstream_error_count / provider.upstream_request_count : null
}

function formatProviderErrorRate(provider: ProviderStats): string {
  const rate = providerErrorRate(provider)
  return rate == null ? '—' : formatPercent(rate)
}

function workerErrorRate(worker: WorkerStats): number | null {
  return worker.upstream_request_count > 0 ? worker.upstream_error_count / worker.upstream_request_count : null
}

function formatWorkerErrorRate(worker: WorkerStats): string {
  const rate = workerErrorRate(worker)
  return rate == null ? '—' : formatPercent(rate)
}

function workerCostAmount(worker: WorkerStats): WorkerStats['allocated_cost'] {
  return worker.allocated_cost ?? worker.cost
}

function formatWorkerCost(worker: WorkerStats): string {
  const amount = workerCostAmount(worker)
  return hasMoneyRecords(amount) ? formatMoney(amount, worker.currency) : '—'
}

const providerRows = $derived(
  sortStatsRows(providerStats, providerSorting, {
    provider: providerLabel,
    upstream_request_count: (provider) => provider.upstream_request_count,
    upstream_error_count: (provider) => provider.upstream_error_count,
    errorRate: providerErrorRate,
    avg_output_tps: (provider) => provider.avg_output_tps,
    allocated_cost: (provider) => (provider.allocated_cost ? Number(provider.allocated_cost.amount) : null),
  }),
)
const apiKeyRows = $derived(
  sortStatsRows(apiKeyStats, apiKeySorting, {
    apiKey: apiKeyLabel,
    request_count: (apiKey) => apiKey.request_count,
    total_input_tokens: (apiKey) => apiKey.total_input_tokens,
    total_output_tokens: (apiKey) => apiKey.total_output_tokens,
    cache_read_tokens: (apiKey) => apiKey.cache_read_tokens,
    cache_write_tokens: (apiKey) => apiKey.cache_write_tokens,
    billing: (apiKey) => (hasMoneyRecords(apiKey.billing) ? Number(apiKey.billing.amount) : null),
    last_used_at: (apiKey) => apiKey.last_used_at,
  }),
)
const projectRows = $derived(
  sortStatsRows(projectStats, projectSorting, {
    project: projectLabel,
    request_count: (project) => project.request_count,
    total_input_tokens: (project) => project.total_input_tokens,
    total_output_tokens: (project) => project.total_output_tokens,
    cache_read_tokens: (project) => project.cache_read_tokens,
    cache_write_tokens: (project) => project.cache_write_tokens,
    billing: (project) => (hasMoneyRecords(project.billing) ? Number(project.billing.amount) : null),
    last_used_at: (project) => project.last_used_at,
  }),
)
const workerRows = $derived(
  sortStatsRows(workerStats, workerSorting, {
    worker: workerLabel,
    upstream_request_count: (worker) => worker.upstream_request_count,
    upstream_error_count: (worker) => worker.upstream_error_count,
    avg_duration_ms: (worker) => worker.avg_duration_ms,
    image_count: (worker) => worker.image_count,
    input_characters: (worker) => worker.input_characters,
    audio_duration_ms: (worker) => worker.audio_duration_ms,
    allocated_cost: (worker) => {
      const amount = workerCostAmount(worker)
      return hasMoneyRecords(amount) ? Number(amount.amount) : null
    },
  }),
)
const workerPhysicalVisibility = $derived(detectPhysicalMetricsVisibility(workerStats))
// 物理指标仅在未筛选的路由模型统计中返回；筛选或切换底层模型聚合时不展示该表，避免占位数据闪现。
const physicalModelStats = $derived(
  filtered || modelGroupBy !== 'route' ? [] : modelStats.filter((item) => detectPhysicalMetricsVisibility([item]).any),
)
const modelPhysicalVisibility = $derived(detectPhysicalMetricsVisibility(physicalModelStats))
const physicalModelRows = $derived(
  sortStatsRows(physicalModelStats, modelMediaSorting, {
    model: modelLabel,
    request_count: (item) => item.request_count,
    image_count: (item) => item.image_count ?? 0,
    input_characters: (item) => item.input_characters ?? 0,
    audio_duration_ms: (item) => item.audio_duration_ms ?? 0,
    avg_duration_ms: (item) => item.avg_duration_ms,
    cost: (item) => (hasMoneyRecords(item.cost) ? Number(item.cost.amount) : null),
  }),
)
const visibleProviders = $derived(visibleStatsRows(providerRows, showAllProviders))
const visibleApiKeys = $derived(visibleStatsRows(apiKeyRows, showAllApiKeys))
const visibleProjects = $derived(visibleStatsRows(projectRows, showAllProjects))
const visibleWorkers = $derived(visibleStatsRows(workerRows, showAllWorkers))
const visiblePhysicalModels = $derived(visibleStatsRows(physicalModelRows, showAllPhysicalModels))

// 零个上游错误保持中性色；只有真实错误才使用 destructive。
function providerCellClass(cell: DataTableCell<ProviderStats>): string | undefined {
  const provider = cell.row.original
  if (cell.column.id === 'upstream_error_count' && provider.upstream_error_count > 0) return 'text-destructive'
  return undefined
}
function workerCellClass(cell: DataTableCell<WorkerStats>): string | undefined {
  if (cell.column.id === 'upstream_error_count' && cell.row.original.upstream_error_count > 0) return 'text-destructive'
  return undefined
}
const providerStatsColumnHelper = createDataTableColumnHelper<ProviderStats>()
const providerStatsColumns = providerStatsColumnHelper.columns([
  providerStatsColumnHelper.accessor(providerLabel, {
    id: 'provider',
    header: () => m.common_model_service(),
    meta: { label: () => m.common_model_service(), headerClass: 'w-full', cellClass: 'font-medium' },
  }),
  providerStatsColumnHelper.accessor('upstream_request_count', {
    header: () => m.common_request_count_label(),
    cell: (context) => formatCompactCount(context.getValue()),
    meta: { label: () => m.common_request_count_label(), align: 'end', cellClass: 'font-technical tabular-nums' },
  }),
  providerStatsColumnHelper.accessor('upstream_error_count', {
    header: () => m.stats_error_count(),
    meta: { label: () => m.stats_error_count(), align: 'end', cellClass: 'font-technical tabular-nums' },
  }),
  providerStatsColumnHelper.accessor(formatProviderErrorRate, {
    id: 'errorRate',
    header: () => m.stats_error_rate(),
    cell: (context) => context.getValue(),
    meta: { label: () => m.stats_error_rate(), align: 'end', cellClass: 'font-technical tabular-nums' },
  }),
  providerStatsColumnHelper.accessor('avg_output_tps', {
    header: () => m.stats_output_speed(),
    cell: (context) => formatTps(context.getValue()),
    meta: { label: () => m.stats_output_speed(), align: 'end', cellClass: 'font-technical tabular-nums' },
  }),
  providerStatsColumnHelper.accessor((provider) => formatMoney(provider.allocated_cost, provider.currency), {
    id: 'allocated_cost',
    header: () => m.cost_provider(),
    cell: (context) => context.getValue(),
    meta: { label: () => m.cost_provider(), align: 'end', cellClass: 'font-technical tabular-nums' },
  }),
])
const apiKeyStatsColumnHelper = createDataTableColumnHelper<ApiKeyStats>()
const apiKeyStatsColumns = apiKeyStatsColumnHelper.columns([
  apiKeyStatsColumnHelper.accessor(apiKeyLabel, {
    id: 'apiKey',
    header: () => m.common_api_key(),
    meta: { label: () => m.common_api_key(), headerClass: 'w-full', cellClass: 'font-medium' },
  }),
  apiKeyStatsColumnHelper.accessor('request_count', {
    header: () => m.common_request_count_label(),
    cell: (context) => formatCompactCount(context.getValue()),
    meta: { label: () => m.common_request_count_label(), align: 'end', cellClass: 'font-technical tabular-nums' },
  }),
  apiKeyStatsColumnHelper.accessor('total_input_tokens', {
    header: () => m.stats_input(),
    cell: (context) => formatCompactCount(context.getValue()),
    meta: { label: () => m.stats_input_tokens(), align: 'end', cellClass: 'font-technical tabular-nums' },
  }),
  apiKeyStatsColumnHelper.accessor('total_output_tokens', {
    header: () => m.stats_output(),
    cell: (context) => formatCompactCount(context.getValue()),
    meta: { label: () => m.stats_output_tokens(), align: 'end', cellClass: 'font-technical tabular-nums' },
  }),
  apiKeyStatsColumnHelper.accessor('cache_read_tokens', {
    header: () => m.stats_cache_read(),
    cell: (context) => formatCompactCount(context.getValue()),
    meta: { label: () => m.stats_cache_read_tokens(), align: 'end', cellClass: 'font-technical tabular-nums' },
  }),
  apiKeyStatsColumnHelper.accessor('cache_write_tokens', {
    header: () => m.stats_cache_write(),
    cell: (context) => formatCompactCount(context.getValue()),
    meta: { label: () => m.stats_cache_write_tokens(), align: 'end', cellClass: 'font-technical tabular-nums' },
  }),
  apiKeyStatsColumnHelper.accessor('billing', {
    header: () => m.stats_billed_usage(),
    cell: (context) => billedUsage(context.row.original),
    meta: { label: () => m.stats_billed_usage(), align: 'end', cellClass: 'font-technical tabular-nums' },
  }),
  apiKeyStatsColumnHelper.accessor('last_used_at', {
    header: () => m.stats_last_used(),
    cell: (context) => renderSnippet(lastUsedCell, context.getValue()),
    meta: {
      label: () => m.stats_last_used(),
      align: 'end',
      cellClass: 'font-technical text-xs text-muted-foreground tabular-nums whitespace-nowrap',
    },
  }),
])
const projectStatsColumnHelper = createDataTableColumnHelper<ProjectStats>()
const projectStatsColumns = projectStatsColumnHelper.columns([
  projectStatsColumnHelper.accessor(projectLabel, {
    id: 'project',
    header: () => m.common_project(),
    meta: { label: () => m.common_project(), headerClass: 'w-full', cellClass: 'font-medium' },
  }),
  projectStatsColumnHelper.accessor('request_count', {
    header: () => m.common_request_count_label(),
    cell: (context) => formatCompactCount(context.getValue()),
    meta: { label: () => m.common_request_count_label(), align: 'end', cellClass: 'font-technical tabular-nums' },
  }),
  projectStatsColumnHelper.accessor('total_input_tokens', {
    header: () => m.stats_input(),
    cell: (context) => formatCompactCount(context.getValue()),
    meta: { label: () => m.stats_input_tokens(), align: 'end', cellClass: 'font-technical tabular-nums' },
  }),
  projectStatsColumnHelper.accessor('total_output_tokens', {
    header: () => m.stats_output(),
    cell: (context) => formatCompactCount(context.getValue()),
    meta: { label: () => m.stats_output_tokens(), align: 'end', cellClass: 'font-technical tabular-nums' },
  }),
  projectStatsColumnHelper.accessor('cache_read_tokens', {
    header: () => m.stats_cache_read(),
    cell: (context) => formatCompactCount(context.getValue()),
    meta: { label: () => m.stats_cache_read_tokens(), align: 'end', cellClass: 'font-technical tabular-nums' },
  }),
  projectStatsColumnHelper.accessor('cache_write_tokens', {
    header: () => m.stats_cache_write(),
    cell: (context) => formatCompactCount(context.getValue()),
    meta: { label: () => m.stats_cache_write_tokens(), align: 'end', cellClass: 'font-technical tabular-nums' },
  }),
  projectStatsColumnHelper.accessor('billing', {
    header: () => m.stats_billed_usage(),
    cell: (context) => billedUsage(context.row.original),
    meta: { label: () => m.stats_billed_usage(), align: 'end', cellClass: 'font-technical tabular-nums' },
  }),
  projectStatsColumnHelper.accessor('last_used_at', {
    header: () => m.stats_last_used(),
    cell: (context) => renderSnippet(lastUsedCell, context.getValue()),
    meta: {
      label: () => m.stats_last_used(),
      align: 'end',
      cellClass: 'font-technical text-xs text-muted-foreground tabular-nums whitespace-nowrap',
    },
  }),
])
const workerStatsColumnHelper = createDataTableColumnHelper<WorkerStats>()
const workerStatsColumns = $derived(
  workerStatsColumnHelper.columns([
    workerStatsColumnHelper.accessor(workerLabel, {
      id: 'worker',
      header: () => m.stats_worker(),
      cell: ({ row }) => renderSnippet(workerIdentityCell, row.original),
      meta: { label: () => m.stats_worker(), headerClass: 'w-full', cellClass: 'font-medium' },
    }),
    workerStatsColumnHelper.accessor('upstream_request_count', {
      header: () => m.common_request_count_label(),
      cell: (context) => formatCompactCount(context.getValue()),
      meta: { label: () => m.common_request_count_label(), align: 'end', cellClass: 'font-technical tabular-nums' },
    }),
    workerStatsColumnHelper.accessor('upstream_error_count', {
      header: () => m.stats_error_count(),
      meta: { label: () => m.stats_error_count(), align: 'end', cellClass: 'font-technical tabular-nums' },
    }),
    workerStatsColumnHelper.accessor('avg_duration_ms', {
      header: () => m.common_avg_latency(),
      cell: (context) => formatDuration(context.getValue()),
      meta: { label: () => m.common_avg_latency(), align: 'end', cellClass: 'font-technical tabular-nums' },
    }),
    ...(workerPhysicalVisibility.images
      ? [
          workerStatsColumnHelper.accessor('image_count', {
            header: () => m.stats_images(),
            cell: (context) => formatImageCount(context.getValue()),
            meta: { label: () => m.stats_images(), align: 'end', cellClass: 'font-technical tabular-nums' },
          }),
        ]
      : []),
    ...(workerPhysicalVisibility.inputCharacters
      ? [
          workerStatsColumnHelper.accessor('input_characters', {
            header: () => m.stats_input_characters(),
            cell: (context) => formatCharCount(context.getValue()),
            meta: { label: () => m.stats_input_characters(), align: 'end', cellClass: 'font-technical tabular-nums' },
          }),
        ]
      : []),
    ...(workerPhysicalVisibility.audioDuration
      ? [
          workerStatsColumnHelper.accessor('audio_duration_ms', {
            header: () => m.stats_audio_duration(),
            cell: (context) => formatAudioDuration(context.getValue()),
            meta: { label: () => m.stats_audio_duration(), align: 'end', cellClass: 'font-technical tabular-nums' },
          }),
        ]
      : []),
    workerStatsColumnHelper.accessor(formatWorkerCost, {
      id: 'allocated_cost',
      header: () => m.stats_worker_cost(),
      cell: (context) => context.getValue(),
      meta: { label: () => m.stats_worker_cost(), align: 'end', cellClass: 'font-technical tabular-nums' },
    }),
  ]),
)
const modelMediaColumnHelper = createDataTableColumnHelper<ModelStats>()
const modelMediaColumns = $derived(
  modelMediaColumnHelper.columns([
    modelMediaColumnHelper.accessor(modelLabel, {
      id: 'model',
      header: () => m.common_model(),
      meta: { label: () => m.common_model(), headerClass: 'w-full', cellClass: 'font-technical font-medium' },
    }),
    modelMediaColumnHelper.accessor('request_count', {
      header: () => m.common_request_count_label(),
      cell: (context) => formatCompactCount(context.getValue()),
      meta: { label: () => m.common_request_count_label(), align: 'end', cellClass: 'font-technical tabular-nums' },
    }),
    ...(modelPhysicalVisibility.images
      ? [
          modelMediaColumnHelper.accessor((item) => item.image_count ?? 0, {
            id: 'image_count',
            header: () => m.stats_images(),
            cell: (context) => formatImageCount(context.getValue()),
            meta: { label: () => m.stats_images(), align: 'end', cellClass: 'font-technical tabular-nums' },
          }),
        ]
      : []),
    ...(modelPhysicalVisibility.inputCharacters
      ? [
          modelMediaColumnHelper.accessor((item) => item.input_characters ?? 0, {
            id: 'input_characters',
            header: () => m.stats_input_characters(),
            cell: (context) => formatCharCount(context.getValue()),
            meta: { label: () => m.stats_input_characters(), align: 'end', cellClass: 'font-technical tabular-nums' },
          }),
        ]
      : []),
    ...(modelPhysicalVisibility.audioDuration
      ? [
          modelMediaColumnHelper.accessor((item) => item.audio_duration_ms ?? 0, {
            id: 'audio_duration_ms',
            header: () => m.stats_audio_duration(),
            cell: (context) => formatAudioDuration(context.getValue()),
            meta: { label: () => m.stats_audio_duration(), align: 'end', cellClass: 'font-technical tabular-nums' },
          }),
        ]
      : []),
    modelMediaColumnHelper.accessor('avg_duration_ms', {
      header: () => m.common_avg_latency(),
      cell: (context) => formatDuration(context.getValue()),
      meta: { label: () => m.common_avg_latency(), align: 'end', cellClass: 'font-technical tabular-nums' },
    }),
    modelMediaColumnHelper.accessor(
      (item) => (hasMoneyRecords(item.cost) ? formatMoney(item.cost, item.currency) : '—'),
      {
        id: 'cost',
        header: () => m.stats_worker_cost(),
        cell: (context) => context.getValue(),
        meta: { label: () => m.stats_worker_cost(), align: 'end', cellClass: 'font-technical tabular-nums' },
      },
    ),
  ]),
)
const seriesStats = $derived(seriesQuery.data ?? [])
const latencyChart = $derived(buildLatencyChart(seriesStats, seriesStats[0]?.bucket_ms ?? trendBucketSeconds * 1_000))
const hasLatencyMetrics = $derived(latencyChart.some((point) => point.firstToken != null || point.outputTps != null))
// 未筛选与按 API 密钥筛选均展示请求级成功率；按供应商或执行节点筛选时展示上游尝试成功率。
const availabilityMode = $derived<AvailabilityMode>(filteredByProviders || filteredByWorkers ? 'upstream' : 'request')
const availabilityChart = $derived(
  buildAvailabilityChart(seriesStats, seriesStats[0]?.bucket_ms ?? trendBucketSeconds * 1_000),
)
const availabilitySummary = $derived(
  overview ? buildAvailabilitySummary(overview) : { final: null, firstPass: null, upstreamAttemptSuccess: null },
)
const hasAvailability = $derived(
  availabilityChart.some((point) =>
    availabilityMode === 'upstream' ? point.upstreamAttemptSuccess != null : point.final != null,
  ),
)

// 环形图按固定槽位对齐补间：同一分项在数据切换前后留在同一槽位，才能平滑变形而不是整圈重绘。
const MODEL_PALETTE = ['var(--chart-1)', 'var(--chart-2)', 'var(--chart-3)', 'var(--chart-4)', 'var(--muted)']
const MODEL_OTHER_SLOT = MODEL_PALETTE.length - 1
const modelGroupByOptions = $derived<readonly SegmentedControlOption<StatsModelGroupBy>[]>([
  { value: 'route', label: m.stats_model_group_route() },
  { value: 'upstream', label: m.stats_model_group_upstream() },
])
const modelShareHint = $derived(
  modelGroupBy === 'upstream' ? m.stats_share_upstream_attempts() : m.stats_share_all_requests(),
)

function modelSliceKey(item: ModelStats, index: number): string {
  return item.canonical_id || item.model_id || item.model || `model-${index}`
}

function modelDisplayLabel(item: ModelStats): string {
  const name = item.model || item.canonical_id || item.model_id || '—'
  return `${name}${item.deleted ? ` · ${m.stats_deleted_resource()}` : ''}`
}

const topModelEntries = $derived(
  modelStats.slice(0, MODEL_OTHER_SLOT).map((item, slot) => ({ key: modelSliceKey(item, slot), item, slot })),
)
const otherModelStats = $derived(modelStats.slice(MODEL_OTHER_SLOT))
const modelSlices = $derived.by((): DonutSlice[] => {
  const slices: DonutSlice[] = topModelEntries.map(({ key, item, slot }) => ({
    key,
    label: modelDisplayLabel(item),
    value: item.request_count,
    slot,
  }))
  const rest = otherModelStats.reduce((total, item) => total + item.request_count, 0)
  if (rest > 0) slices.push({ key: '__other__', label: m.stats_other(), value: rest, slot: MODEL_OTHER_SLOT })
  return slices
})
const modelTotal = $derived(modelSlices.reduce((total, slice) => total + slice.value, 0))

function modelForSlice(key: string): ModelStats | undefined {
  return topModelEntries.find((entry) => entry.key === key)?.item
}

// 窗口或筛选变化后，旧选中的模型若不在当前分项中自动失效，无需用 effect 同步。
const validSelectedModelKey = $derived(
  selectedModelKey != null &&
    selectedModelKey !== '__other__' &&
    modelSlices.some((slice) => slice.key === selectedModelKey)
    ? selectedModelKey
    : null,
)
const activeModelKey = $derived(hoveredModelKey ?? validSelectedModelKey)
const activeModelInfo = $derived.by(() => {
  if (activeModelKey == null) return null
  if (activeModelKey === '__other__') {
    return otherModelStats.length > 0 ? { label: m.stats_other(), tokens: sumTokenBreakdown(otherModelStats) } : null
  }
  const item = modelForSlice(activeModelKey)
  return item ? { label: modelDisplayLabel(item), tokens: sumTokenBreakdown([item]) } : null
})
const tokenBreakdownNote = $derived(activeModelInfo?.label ?? null)

function toggleModelSelection(key: string): void {
  if (key === '__other__') return
  selectedModelKey = validSelectedModelKey === key ? null : key
}

function handleModelSliceSelect(slice: DonutSlice): void {
  if (slice.key === '__other__') {
    if (otherModelStats.length > 0) otherModelsOpen = true
    return
  }
  toggleModelSelection(slice.key)
}

const TOKEN_ORDER: readonly TokenCategoryKey[] = ['input', 'output', 'cache-read', 'cache-write']
const TOKEN_PALETTE = ['var(--chart-1)', 'var(--chart-2)', 'var(--chart-3)', 'var(--chart-4)']
// 图例只写分项名；“Token”是这块面板的共同单位，不在每一项后重复。
function tokenLabel(key: TokenCategoryKey): string {
  switch (key) {
    case 'input':
      return m.stats_input()
    case 'output':
      return m.stats_output()
    case 'cache-read':
      return m.stats_cache_read()
    case 'cache-write':
      return m.stats_cache_write()
  }
}
// 悬停或选中模型时展示该模型的 Token 构成；默认展示整窗总览。
const tokenSource = $derived(activeModelInfo != null ? activeModelInfo.tokens : overview)
// 未上报的类别不计入占比，避免把"未报告"显示成 0%。
const tokenPie = $derived.by((): { slices: DonutSlice[]; total: number } | null => {
  const source = tokenSource
  if (source == null) return null
  const slices = tokenBreakdown(source).map(({ key, value }) => ({
    key,
    label: tokenLabel(key),
    value,
    slot: TOKEN_ORDER.indexOf(key),
  }))
  return { slices, total: slices.reduce((sum, slice) => sum + slice.value, 0) }
})
// 没有任何成本记录（例如所有供应商都不计算成本）时显示中性的「—」，不把无数据画成 0。
function billedUsage(row: ApiKeyStats | ProjectStats | StatsOverview | undefined): string {
  return hasMoneyRecords(row?.billing) ? formatLowerBoundMoney(row.billing, row.currency) : '—'
}
function overviewCostValue(stats: StatsOverview | undefined): string {
  return hasMoneyRecords(stats?.actual_cost) ? formatMoney(stats.actual_cost, stats.currency) : '—'
}

const metrics = $derived.by(() => {
  const items = [
    { label: m.common_total_requests(), value: formatCompactCount(overview?.total_requests) },
    { label: m.stats_billed_usage(), value: billedUsage(overview) },
    ...(projectScoped ? [] : [{ label: m.cost_total(), value: overviewCostValue(overview) }]),
    { label: m.stats_input_tokens(), value: formatCompactCount(overview?.total_input_tokens) },
    { label: m.stats_output_tokens(), value: formatCompactCount(overview?.total_output_tokens) },
    { label: m.stats_cache_read_tokens(), value: formatCompactCount(overview?.total_cache_read_tokens) },
    { label: m.stats_cache_write_tokens(), value: formatCompactCount(overview?.total_cache_write_tokens) },
    { label: m.common_avg_latency(), value: formatDuration(overview?.avg_duration_ms) },
  ]
  if ((overview?.image_count ?? 0) > 0) {
    items.push({ label: m.stats_images(), value: formatImageCount(overview?.image_count) })
  }
  if ((overview?.input_characters ?? 0) > 0) {
    items.push({ label: m.stats_input_characters(), value: formatCharCount(overview?.input_characters) })
  }
  if ((overview?.audio_duration_ms ?? 0) > 0) {
    items.push({ label: m.stats_audio_duration(), value: formatAudioDuration(overview?.audio_duration_ms) })
  }
  return items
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
  const workers = workersEnabled && workersStatsQuery.isFetching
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

function getProviderStatsRowId(provider: ProviderStats): string {
  return provider.provider_id ?? provider.provider
}

function getApiKeyStatsRowId(apiKey: ApiKeyStats): string {
  return apiKey.api_key_id
}

function getProjectStatsRowId(project: ProjectStats): string {
  return project.project_id
}

function getWorkerStatsRowId(worker: WorkerStats): string {
  return worker.worker_id ?? worker.worker_name
}

function getModelMediaRowId(item: ModelStats): string {
  return item.model_id ?? item.model
}

function formatBucket(value: number | Date): string {
  return hoursNumber <= 24 ? formatTime(value) : formatLogTime(value)
}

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

const windowPresets = $derived([
  { value: '6', label: m.stats_last_6h() },
  { value: '24', label: m.stats_last_24h() },
  { value: '72', label: m.stats_last_3d() },
  { value: '168', label: m.stats_last_7d() },
  { value: '360', label: m.stats_last_15d() },
  { value: '720', label: m.stats_last_30d() },
  { value: '2160', label: m.stats_last_90d() },
  { value: '8760', label: m.stats_last_1y() },
])
const selectedPresetLabel = $derived(
  windowPresets.find((preset) => preset.value === hours)?.label ?? m.observation_custom_range(),
)
</script>

<svelte:head><title>{m.stats_usage()} · Stravia</title></svelte:head>

{#snippet rangeAction()}
  <TimeWindowControls
    presets={windowPresets}
    value={hours}
    selectedLabel={selectedPresetLabel}
    startMs={window.start_at}
    endMs={window.end_at}
    {live}
    selectLabel={m.stats_select_time_range()}
    rangeLabel={m.stats_date_time_range()}
    olderLabel={m.stats_previous_window()}
    newerLabel={m.stats_next_window()}
    newerDisabled={window.end_at + spanMs > liveStatsWindow(spanMs).end_at}
    onpreset={selectPreset}
    onolder={() => shiftWindow(-1)}
    onnewer={() => shiftWindow(1)}
    onrange={openRange}
    trailing={liveAction} />
{/snippet}

{#snippet liveAction()}
  {#if !live}<Button variant="ghost" size="sm" onclick={returnLive}>{m.stats_return_live()}</Button>{/if}
{/snippet}

{#snippet liveMeta()}
  <StatusIndicator
    compact
    label={analyticsFetching ? m.stats_updating_30s() : live ? m.stats_live_30s() : m.stats_fixed_window()}
    tone={anyError ? 'error' : 'healthy'} />
  {@render filterBanner()}
{/snippet}

{#snippet queryFailure(error: unknown, retry: () => unknown, retrying: boolean)}
  <RequestFailure message={localizeBackendErrorMessage(error)} {retry} {retrying} />
{/snippet}

{#snippet stateLine(text: string)}
  <p class="py-2 text-sm text-muted-foreground">{text}</p>
{/snippet}

<!-- 筛选状态放在标题行：它出现与消失不能改变页面高度，否则下方表格会在点击瞬间被推开，下一次点选落空。 -->
{#snippet filterBanner()}
  {#if filtered && !projectScoped}
    <div class="flex items-center gap-x-2 text-sm" role="status">
      <span class="font-medium">
        {filteredByProviders
          ? m.stats_filtered_by_providers({ count: selectedCount })
          : filteredByWorkers
            ? m.stats_filtered_by_workers({ count: selectedCount })
            : filteredByProjects
              ? m.stats_filtered_by_projects({ count: selectedCount })
              : m.stats_filtered_by_api_keys({ count: selectedCount })}
      </span>
      <Button type="button" variant="ghost" size="sm" onclick={clearSelection}>{m.stats_selection_clear()}</Button>
    </div>
  {/if}
{/snippet}

{#snippet comparisonScope(projectKeys = false)}
  {#if filtered && !projectScoped}
    <span class="text-xs text-muted-foreground">
      {projectKeys ? m.stats_project_keys() : m.stats_window_comparison()}
    </span>
  {/if}
{/snippet}

{#snippet lastUsedCell(value: number | string | null | undefined)}
  <span title={value != null ? formatLogTime(value) : undefined}>{formatCompactLogTime(value)}</span>
{/snippet}

{#snippet workerIdentityCell(worker: WorkerStats)}
  {@const subtext = workerStatsSubtext(worker, worker.worker_id ? registeredWorkersById.get(worker.worker_id) : null)}
  <div class="min-w-0 max-w-44">
    <p class="font-medium wrap-anywhere" title={workerLabel(worker)}>{workerLabel(worker)}</p>
    {#if subtext}
      <p class="font-technical text-xs text-muted-foreground wrap-anywhere" title={subtext}>{subtext}</p>
    {/if}
  </div>
{/snippet}

<!-- 说明只在标题行内截断，绝不换行：它出现与消失不能改变标题行高度，否则指针下的图形会被挤到别处。 -->
{#snippet sectionTitle(id: string, title: string, hint?: string, note?: string | null)}
  <div class="flex min-w-0 items-center gap-x-2">
    <div class="flex shrink-0 items-center gap-1.5">
      <h2 tabindex="-1" {id} class="route-section-title">{title}</h2>
      {#if hint}<Field.Help {hint} />{/if}
    </div>
    {#if note}
      <span class="min-w-0 truncate text-xs text-muted-foreground tabular-nums" title={note}>
        {note}
      </span>
    {/if}
  </div>
{/snippet}

{#snippet topRange(total: number, showAll: boolean, toggle: () => void)}
  {#if total > STATS_TOP_N}
    <div class="flex max-w-full min-w-0 flex-wrap items-center gap-x-3 gap-y-1">
      {#if !showAll}
        <span class="font-technical text-xs text-muted-foreground tabular-nums">
          {m.stats_top_range({ count: STATS_TOP_N, total })}
        </span>
      {/if}
      <Button type="button" variant="ghost" size="sm" onclick={toggle}>
        {showAll ? m.stats_show_top({ count: STATS_TOP_N }) : m.stats_view_all({ total })}
      </Button>
    </div>
  {/if}
{/snippet}

<RoutePage class="usage-workspace">
  <PageHeader title={m.stats_usage_statistics()} meta={liveMeta} actions={rangeAction} />
  <div class="usage-report">
    {#if anyError}
      <RequestFailure title={m.stats_some_usage_data_not_refreshed()} message={localizeBackendErrorMessage(anyError)}>
        <p>{m.stats_refresh_failed({ labels: formatList(failedAnalyticsLabels) })}</p>
        <p>{m.stats_refresh_error_help()}</p>
        <Button type="button" variant="outline" disabled={analyticsFetching} onclick={retryAll}>
          {m.stats_retry_all()}
        </Button>
      </RequestFailure>
    {/if}

    {#if overviewQuery.isPending}
      <MetricStrip
        loading
        loadingLabel={m.stats_loading_analytics_metrics()}
        placeholderCount={projectScoped ? 7 : 8} />
    {:else if overviewQuery.error && overviewQuery.data === undefined}
      <section class="route-section" aria-labelledby="analytics-summary-error">
        <h2 tabindex="-1" id="analytics-summary-error" class="route-section-title">
          {m.stats_usage_summary_unavailable()}
        </h2>
        {@render queryFailure(overviewQuery.error, overviewQuery.refetch, overviewQuery.isFetching)}
      </section>
    {:else}
      <MetricStrip {metrics} label={m.common_usage_summary()} />
      {#if overview && !hasTraffic}
        <p class="text-sm text-muted-foreground">{m.stats_send_first_request()}</p>
      {/if}
    {/if}

    <div class="report-band trends">
      <section class="route-section flex flex-col" aria-labelledby="token-activity-title">
        <div class="route-section-header gap-x-3 gap-y-1.5">
          {@render sectionTitle('token-activity-title', m.stats_token_activity(), m.stats_token_activity_help())}
          {#if activityPlan.mode === 'grid'}
            <TokenActivityLegend />
          {/if}
        </div>
        <div
          class={[
            'h-40 min-w-0 flex flex-col',
            activityPlan.mode === 'grid' && '@min-[80rem]/route-page:justify-center',
          ]}
          bind:clientWidth={activityWidth}
          bind:clientHeight={activityHeight}
          aria-busy={activityQuery.isPending}
          data-activity-start={activityPlan.startMs}
          data-activity-end={activityPlan.endMs}
          data-activity-bucket={activityPlan.bucketMs}
          data-activity-mode={activityPlan.mode}>
          {#if activityQuery.error && activityQuery.data === undefined}
            {@render queryFailure(activityQuery.error, activityQuery.refetch, activityQuery.isFetching)}
          {:else if activityWidth === 0 || activityHeight === 0 || activityQuery.isPending}
            <Skeleton class="h-full w-full" />
          {:else if activityPlan.mode === 'bar'}
            <TokenActivityBars model={activityGrid} widthPx={activityWidth} />
          {:else}
            <TokenActivityGrid model={activityGrid} cellPx={activityPlan.cellPx} />
          {/if}
        </div>
      </section>

      <section class="route-section flex flex-col" aria-labelledby="latency-trend-title">
        <div class="route-section-header">
          {@render sectionTitle('latency-trend-title', m.stats_latency_speed())}
          <LatencySpeedSummary {overview} />
        </div>
        <div class="min-w-0" aria-busy={seriesQuery.isPending || overviewQuery.isPending}>
          {#if seriesQuery.error && seriesQuery.data === undefined}
            {@render queryFailure(seriesQuery.error, seriesQuery.refetch, seriesQuery.isFetching)}
          {:else if seriesQuery.isPending}<Skeleton class="h-40" />
          {:else if hasLatencyMetrics}<div class="h-40 min-w-0">
              <LatencySpeedChart data={latencyChart} {formatBucket} />
            </div>{:else}{@render stateLine(m.stats_no_latency_speed_data())}{/if}
        </div>
      </section>
    </div>

    <!-- 占比分区：Token 构成保持紧凑，Models 留出完整模型名与变体徽章空间，其余宽度交给请求成功率趋势。 -->
    <div
      class="report-band @min-[39rem]/route-page:grid-cols-2 @min-[80rem]/route-page:grid-cols-[minmax(0,1fr)_minmax(15rem,20rem)_minmax(20rem,28rem)]">
      <section
        class="route-section @min-[39rem]/route-page:col-span-2 @min-[80rem]/route-page:col-span-1"
        aria-labelledby="availability-title">
        <div class="route-section-header">
          {@render sectionTitle(
            'availability-title',
            availabilityMode === 'upstream' ? m.stats_upstream_availability() : m.stats_availability(),
          )}
          <AvailabilitySummary summary={availabilitySummary} mode={availabilityMode} />
        </div>
        <div class="min-w-0" aria-busy={seriesQuery.isPending || overviewQuery.isPending}>
          {#if seriesQuery.error && seriesQuery.data === undefined}
            {@render queryFailure(seriesQuery.error, seriesQuery.refetch, seriesQuery.isFetching)}
          {:else if seriesQuery.isPending}<Skeleton class="h-40" />
          {:else if hasAvailability}<div class="h-40 min-w-0">
              <AvailabilityChart points={availabilityChart} mode={availabilityMode} {formatBucket} />
            </div>{:else}{@render stateLine(
              availabilityMode === 'upstream'
                ? m.stats_no_upstream_availability_data()
                : m.stats_no_availability_data(),
            )}{/if}
        </div>
      </section>

      <section class="route-section" aria-labelledby="token-breakdown-title">
        <div class="route-section-header min-h-7 flex-nowrap items-center gap-x-2">
          <div class="min-w-0 flex-1">
            {@render sectionTitle(
              'token-breakdown-title',
              m.stats_token_breakdown(),
              m.stats_token_breakdown_share(),
              tokenBreakdownNote,
            )}
          </div>
          {#if validSelectedModelKey != null}
            <button
              type="button"
              class="inline-flex size-6 shrink-0 items-center justify-center rounded-md text-muted-foreground transition-[background-color,color,transform] duration-[140ms] ease-[cubic-bezier(0.2,0,0,1)] hover:bg-accent hover:text-foreground active:scale-[0.96]"
              aria-label={m.stats_clear_model_selection()}
              title={m.stats_clear_model_selection()}
              onclick={() => (selectedModelKey = null)}>
              <XIcon class="size-3.5" aria-hidden="true" />
            </button>
          {/if}
        </div>
        <div class="min-h-40" aria-busy={activeModelInfo ? modelsQuery.isPending : overviewQuery.isPending}>
          {#if overviewQuery.error && overview === undefined && !activeModelInfo}
            {@render queryFailure(overviewQuery.error, overviewQuery.refetch, overviewQuery.isFetching)}
          {:else if overviewQuery.isPending && !activeModelInfo}<Skeleton class="h-40" />
          {:else if tokenPie && tokenPie.total > 0}
            <StatsDonut slices={tokenPie.slices} palette={TOKEN_PALETTE} ariaLabel={m.stats_token_breakdown()}>
              {#snippet center(active: DonutSlice | null)}
                <span class="font-technical text-xl font-medium tabular-nums">
                  {formatCompactCount(active ? active.value : tokenPie.total)}
                </span>
              {/snippet}
            </StatsDonut>
          {:else}{@render stateLine(
              activeModelInfo
                ? tokenPie && tokenPie.slices.length > 0
                  ? m.stats_zero_tokens()
                  : m.stats_token_usage_unavailable()
                : !hasTraffic
                  ? m.stats_no_token_data()
                  : tokenPie && tokenPie.slices.length > 0
                    ? m.stats_zero_tokens()
                    : m.stats_token_usage_unavailable(),
            )}{/if}
        </div>
      </section>

      <section class="route-section" aria-labelledby="analytics-model-title">
        <div class="route-section-header min-h-7 items-center gap-x-3 gap-y-2">
          <div class="min-w-20 flex-1">
            {@render sectionTitle('analytics-model-title', m.common_models(), modelShareHint)}
          </div>
          {#if !projectScoped}<SegmentedControl
              options={modelGroupByOptions}
              value={modelGroupBy}
              onValueChange={(value: StatsModelGroupBy) => {
                modelGroupBy = value
                openModelTooltipKey = null
                hoveredModelKey = null
                selectedModelKey = null
                otherModelsOpen = false
              }}
              ariaLabel={m.stats_model_group_by_label()}
              class="min-h-7 shrink-0 **:data-[slot=segmented-control-item]:min-h-5.5 **:data-[slot=segmented-control-item]:px-2 **:data-[slot=segmented-control-item]:text-xs" />{/if}
        </div>
        <div class="min-h-40" aria-busy={modelsQuery.isPending}>
          {#if modelsQuery.error && modelsQuery.data === undefined}
            {@render queryFailure(modelsQuery.error, modelsQuery.refetch, modelsQuery.isFetching)}
          {:else if modelsQuery.isPending}<Skeleton class="h-40" />
          {:else if modelSlices.length > 0}
            <StatsDonut
              slices={modelSlices}
              palette={MODEL_PALETTE}
              ariaLabel={modelShareHint}
              wrapLabel
              selectedKey={validSelectedModelKey}
              onactivechange={(slice: DonutSlice | null) => (hoveredModelKey = slice?.key ?? null)}
              onselect={handleModelSliceSelect}>
              {#snippet center(active: DonutSlice | null)}
                <span class="font-technical text-xl font-medium tabular-nums">
                  {formatCompactCount(active ? active.value : modelTotal)}
                </span>
              {/snippet}
              {#snippet legendExtra(slice: DonutSlice)}
                {#if slice.key === '__other__' && otherModelStats.length > 0}
                  <span
                    class="font-technical mt-px inline-flex shrink-0 items-center gap-0.5 rounded-sm border border-border/70 bg-background/70 px-1 text-[11px] leading-4 whitespace-nowrap text-muted-foreground tabular-nums dark:bg-background/50">
                    +{otherModelStats.length}
                    <ChevronRightIcon class="size-3" aria-hidden="true" />
                  </span>
                {:else if modelGroupBy === 'upstream'}
                  {@const variants = modelForSlice(slice.key)?.variants ?? []}
                  {#if variants.length > 1}
                    <span
                      class="font-technical mt-px shrink-0 rounded-sm border border-border/70 bg-background/70 px-1 text-[11px] leading-4 whitespace-nowrap text-muted-foreground tabular-nums dark:bg-background/50"
                      aria-label={m.stats_model_merged_variants_count({ count: variants.length })}>
                      ×{variants.length}
                    </span>
                  {/if}
                {/if}
              {/snippet}
              {#snippet legendItem(slice: DonutSlice, renderRow: Snippet<[boolean]>)}
                {@const item = slice.key === '__other__' ? undefined : modelForSlice(slice.key)}
                {@const variants = modelGroupBy === 'upstream' ? (item?.variants ?? []) : []}
                {#if slice.key === '__other__' && otherModelStats.length > 0}
                  <Popover.Root bind:open={otherModelsOpen}>
                    <Popover.Trigger
                      type="button"
                      class="flex w-full min-w-0 cursor-pointer items-start gap-2 rounded-sm px-1.5 py-1 text-left outline-none focus-visible:ring-2 focus-visible:ring-ring/50"
                      aria-label={m.stats_other_models_trigger({ count: otherModelStats.length })}>
                      {@render renderRow(false)}
                    </Popover.Trigger>
                    <Popover.Content
                      align="end"
                      sideOffset={6}
                      collisionPadding={16}
                      class="flex w-88 max-w-[calc(100vw-2rem)] flex-col gap-0 p-0 shadow-lg"
                      role="dialog"
                      aria-label={m.stats_other_models_title({ count: otherModelStats.length })}>
                      <Popover.Header
                        class="flex flex-row items-baseline justify-between gap-2 border-b border-border/60 px-3.5 py-2.5">
                        <Popover.Title class="text-sm font-semibold">
                          {m.stats_other_models_title({ count: otherModelStats.length })}
                        </Popover.Title>
                        <span class="font-technical shrink-0 text-xs text-muted-foreground tabular-nums">
                          {formatCompactCount(slice.value)} · {formatPercent(
                            modelTotal > 0 ? slice.value / modelTotal : 0,
                          )}
                        </span>
                      </Popover.Header>
                      <ul class="max-h-72 divide-y divide-border/50 overflow-y-auto px-3.5 py-1">
                        {#each otherModelStats as otherItem, index (`${modelSliceKey(otherItem, index + MODEL_OTHER_SLOT)}:${index}`)}
                          {@const share = modelTotal > 0 ? otherItem.request_count / modelTotal : 0}
                          {@const otherVariants = modelGroupBy === 'upstream' ? (otherItem.variants ?? []) : []}
                          <li class="py-2">
                            <div class="flex items-baseline gap-2">
                              <span
                                class="min-w-0 flex-1 break-words text-xs font-medium leading-snug text-foreground"
                                title={modelDisplayLabel(otherItem)}>
                                {modelDisplayLabel(otherItem)}
                              </span>
                              {#if otherVariants.length > 1}
                                <span
                                  class="font-technical shrink-0 rounded-sm border border-border/70 bg-muted/60 px-1 text-[11px] leading-4 text-muted-foreground tabular-nums"
                                  aria-label={m.stats_model_merged_variants_count({ count: otherVariants.length })}>
                                  ×{otherVariants.length}
                                </span>
                              {/if}
                              <span class="font-technical shrink-0 text-xs text-foreground tabular-nums">
                                {formatCompactCount(otherItem.request_count)}
                              </span>
                              <span
                                class="font-technical w-12 shrink-0 text-right text-xs text-muted-foreground tabular-nums">
                                {formatPercent(share)}
                              </span>
                            </div>
                            {#if otherVariants.length > 0}
                              <ul class="mt-1 space-y-0.5 border-l border-border/70 pl-2.5">
                                {#each otherVariants as variant, vIndex (`${variant.provider_id}:${variant.upstream_model}:${vIndex}`)}
                                  <li
                                    class="flex items-baseline justify-between gap-2 text-[11px] text-muted-foreground">
                                    <span
                                      class="min-w-0 truncate"
                                      title={`${variant.provider || variant.provider_id} · ${variant.upstream_model}`}>
                                      <span class="font-medium text-foreground/80">
                                        {variant.provider || variant.provider_id}
                                      </span>
                                      <span> · </span>
                                      <span class="font-technical">{variant.upstream_model}</span>
                                    </span>
                                    <span class="font-technical shrink-0 tabular-nums">
                                      {formatCompactCount(variant.request_count)}
                                    </span>
                                  </li>
                                {/each}
                              </ul>
                            {/if}
                          </li>
                        {/each}
                      </ul>
                    </Popover.Content>
                  </Popover.Root>
                {:else if item && variants.length > 0}
                  <Tooltip.Root
                    bind:open={
                      () => openModelTooltipKey === slice.key,
                      (open) => {
                        if (open) openModelTooltipKey = slice.key
                        else if (openModelTooltipKey === slice.key) openModelTooltipKey = null
                      }
                    }
                    delayDuration={0}
                    disableCloseOnTriggerClick>
                    <Tooltip.Trigger
                      type="button"
                      aria-pressed={validSelectedModelKey === slice.key}
                      class="flex w-full min-w-0 cursor-pointer items-start gap-2 rounded-sm px-1.5 py-1 text-left outline-none focus-visible:ring-2 focus-visible:ring-ring/50"
                      onclick={() => toggleModelSelection(slice.key)}>
                      {@render renderRow(false)}
                    </Tooltip.Trigger>
                    <Tooltip.Content class="block max-w-[min(24rem,calc(100vw-2rem))] px-3 py-2 text-left">
                      <div class="flex min-w-0 flex-col gap-1.5">
                        <div class="flex items-baseline justify-between gap-3">
                          <span class="min-w-0 font-medium break-words">{modelDisplayLabel(item)}</span>
                          <span class="font-technical shrink-0 text-background/75 tabular-nums whitespace-nowrap">
                            {formatCompactCount(item.request_count)} · {formatPercent(
                              modelTotal > 0 ? item.request_count / modelTotal : 0,
                            )}
                          </span>
                        </div>
                        <div class="border-t border-background/15 pt-1.5">
                          <p class="mb-1 text-[11px] text-background/70">{m.stats_model_variants_heading()}</p>
                          <ul class="space-y-1">
                            {#each variants as variant, vIndex (`${variant.provider_id}:${variant.upstream_model}:${vIndex}`)}
                              <li class="flex items-baseline justify-between gap-3 text-xs">
                                <span class="min-w-0 break-all">
                                  <span class="font-medium">{variant.provider || variant.provider_id}</span>
                                  <span class="text-background/60"> · </span>
                                  <span class="font-technical text-background/85">{variant.upstream_model}</span>
                                </span>
                                <span class="font-technical shrink-0 text-right tabular-nums">
                                  {formatCompactCount(variant.request_count)}
                                </span>
                              </li>
                            {/each}
                          </ul>
                        </div>
                      </div>
                    </Tooltip.Content>
                  </Tooltip.Root>
                {:else}
                  <button
                    type="button"
                    aria-pressed={validSelectedModelKey === slice.key}
                    class="flex w-full min-w-0 cursor-pointer items-start gap-2 rounded-sm px-1.5 py-1 text-left outline-none focus-visible:ring-2 focus-visible:ring-ring/50"
                    onclick={() => toggleModelSelection(slice.key)}>
                    {@render renderRow(true)}
                  </button>
                {/if}
              {/snippet}
            </StatsDonut>
          {:else}{@render stateLine(
              modelGroupBy === 'upstream' ? m.stats_no_upstream_model_traffic() : m.stats_no_model_traffic(),
            )}{/if}
        </div>
      </section>
    </div>

    <!-- 明细表格区：80rem 起与上方图表同步切为两栏，左侧承接供给/媒体窄表，右侧承接密钥/项目消费切换表。 -->
    <div
      class={[
        'report-band stats-tables items-start',
        !projectScoped && '@min-[80rem]/route-page:grid-cols-[minmax(0,2fr)_minmax(0,3fr)]',
      ]}>
      {#if !projectScoped}
        <div class="stats-supply-column">
          <section class="route-section" aria-labelledby="analytics-provider-title">
            <div class="route-section-header min-h-7 items-center gap-x-3 gap-y-2">
              <div class="flex min-w-0 flex-1 flex-wrap items-center gap-x-2.5 gap-y-1">
                {@render sectionTitle('analytics-provider-title', m.common_model_services(), m.cost_provider_help())}
                {@render comparisonScope()}
              </div>
              {@render topRange(providerStats.length, showAllProviders, () => (showAllProviders = !showAllProviders))}
            </div>
            {#if providersQuery.error && providersQuery.data === undefined}
              {@render queryFailure(providersQuery.error, providersQuery.refetch, providersQuery.isFetching)}
            {:else if providersQuery.isPending}<Skeleton class="h-40" />
            {:else if providerStats.length === 0}
              {@render stateLine(m.stats_no_model_service_traffic())}
            {:else}
              <div class="route-desktop-table">
                <DataTable
                  data={visibleProviders}
                  columns={providerStatsColumns}
                  labels={tableLabels}
                  getRowId={getProviderStatsRowId}
                  ariaLabel={m.common_model_services()}
                  cellClass={providerCellClass}
                  manualSorting
                  bind:sorting={providerSorting}
                  selectionMode="multiple"
                  showSelectionControl={false}
                  metaKeySelection={false}
                  rowSelectable={providerSelectable}
                  rowClass={selectedRowClass}
                  bind:rowSelection={providerSelection}
                  onSelectionChange={(rows: ProviderStats[]) => {
                    if (rows.length > 0) {
                      apiKeySelection = {}
                      workerSelection = {}
                      projectSelection = {}
                    }
                  }} />
              </div>
              <div class="route-mobile-list">
                {#each visibleProviders as provider (provider.provider_id ?? provider.provider)}{@const providerId =
                    provider.provider_id ?? ''}{@const selectable = providerSelectable(provider)}{@const selected =
                    selectable && Boolean(providerSelection[providerId])}
                  <div
                    class={['route-mobile-row', selectable && MOBILE_SELECTABLE, selected && 'bg-accent']}
                    role="button"
                    tabindex={selectable ? 0 : -1}
                    aria-pressed={selected}
                    aria-disabled={!selectable}
                    onclick={() => selectable && applySelectionToggle('providers', providerId, !selected)}
                    onkeydown={(event) =>
                      selectable &&
                      activateOnKey(event, () => applySelectionToggle('providers', providerId, !selected))}>
                    <div class="min-w-0">
                      <p class="font-medium wrap-anywhere">{providerLabel(provider)}</p>
                      <p class="font-technical mt-1 text-xs text-muted-foreground">
                        {formatTps(provider.avg_output_tps)} ·
                        <span class={provider.upstream_error_count > 0 ? 'text-destructive' : undefined}>
                          {provider.upstream_error_count}
                          {m.stats_errors()}
                        </span>
                        · {formatProviderErrorRate(provider)}
                      </p>
                      <p class="font-technical mt-1 text-xs text-muted-foreground">
                        {m.cost_provider()}: {formatMoney(provider.allocated_cost, provider.currency)}
                      </p>
                    </div>
                    <p class="font-technical tabular-nums">{formatCompactCount(provider.upstream_request_count)}</p>
                  </div>{/each}
              </div>
            {/if}
          </section>

          {#if showWorkersSection}
            <section
              class="route-section stats-sub-section"
              aria-labelledby="analytics-worker-title"
              data-stats-workers-section="">
              <div class="route-section-header min-h-7 items-center gap-x-3 gap-y-2">
                <div class="flex min-w-0 flex-1 flex-wrap items-center gap-x-2.5 gap-y-1">
                  {@render sectionTitle('analytics-worker-title', m.stats_workers(), m.stats_workers_help())}
                  {@render comparisonScope()}
                </div>
                {@render topRange(workerStats.length, showAllWorkers, () => (showAllWorkers = !showAllWorkers))}
              </div>
              {#if workersStatsQuery.error && workersStatsQuery.data === undefined}
                {@render queryFailure(workersStatsQuery.error, workersStatsQuery.refetch, workersStatsQuery.isFetching)}
              {:else if workersStatsQuery.isPending}<Skeleton class="h-40" />
              {:else if workerStats.length === 0}
                {@render stateLine(m.stats_no_worker_traffic())}
              {:else}
                <div class="route-desktop-table">
                  <DataTable
                    data={visibleWorkers}
                    columns={workerStatsColumns}
                    labels={tableLabels}
                    getRowId={getWorkerStatsRowId}
                    ariaLabel={m.stats_workers()}
                    cellClass={workerCellClass}
                    manualSorting
                    bind:sorting={workerSorting}
                    selectionMode="multiple"
                    showSelectionControl={false}
                    metaKeySelection={false}
                    rowSelectable={workerSelectable}
                    rowClass={selectedRowClass}
                    bind:rowSelection={workerSelection}
                    onSelectionChange={(rows: WorkerStats[]) => {
                      if (rows.length > 0) {
                        providerSelection = {}
                        apiKeySelection = {}
                        projectSelection = {}
                      }
                    }} />
                </div>
                <div class="route-mobile-list">
                  {#each visibleWorkers as worker (worker.worker_id ?? worker.worker_name)}{@const workerId =
                      worker.worker_id ?? ''}{@const selectable = workerSelectable(worker)}{@const selected =
                      selectable && Boolean(workerSelection[workerId])}{@const subtext = workerStatsSubtext(
                      worker,
                      worker.worker_id ? registeredWorkersById.get(worker.worker_id) : null,
                    )}{@const physicalSummary = formatPhysicalMetricsSummary(worker)}
                    <div
                      class={['route-mobile-row', selectable && MOBILE_SELECTABLE, selected && 'bg-accent']}
                      role="button"
                      tabindex={selectable ? 0 : -1}
                      aria-pressed={selected}
                      aria-disabled={!selectable}
                      onclick={() => selectable && applySelectionToggle('workers', workerId, !selected)}
                      onkeydown={(event) =>
                        selectable && activateOnKey(event, () => applySelectionToggle('workers', workerId, !selected))}>
                      <div class="min-w-0">
                        <p class="font-medium wrap-anywhere">{workerLabel(worker)}</p>
                        {#if subtext}
                          <p class="font-technical text-xs text-muted-foreground wrap-anywhere">{subtext}</p>
                        {/if}
                        <p class="font-technical mt-1 text-xs text-muted-foreground tabular-nums">
                          {formatDuration(worker.avg_duration_ms)} ·
                          <span class={worker.upstream_error_count > 0 ? 'text-destructive' : undefined}>
                            {worker.upstream_error_count}
                            {m.stats_errors()}
                          </span>
                          · {formatWorkerErrorRate(worker)}
                        </p>
                        {#if physicalSummary}
                          <p class="font-technical mt-1 text-xs text-muted-foreground tabular-nums">
                            {physicalSummary}
                          </p>
                        {/if}
                        <p class="font-technical mt-1 text-xs text-muted-foreground tabular-nums">
                          {m.stats_worker_cost()}: {formatWorkerCost(worker)}
                        </p>
                      </div>
                      <p class="font-technical tabular-nums">{formatCompactCount(worker.upstream_request_count)}</p>
                    </div>{/each}
                </div>
              {/if}
            </section>
          {/if}

          {#if !filtered && modelGroupBy === 'route' && physicalModelStats.length > 0}
            <section
              class="route-section stats-sub-section"
              aria-labelledby="analytics-model-media-title"
              data-stats-model-media-section="">
              <div class="route-section-header min-h-7 items-center gap-x-3 gap-y-2">
                {@render sectionTitle('analytics-model-media-title', m.stats_model_media_usage())}
                {@render topRange(
                  physicalModelStats.length,
                  showAllPhysicalModels,
                  () => (showAllPhysicalModels = !showAllPhysicalModels),
                )}
              </div>
              <div class="route-desktop-table">
                <DataTable
                  data={visiblePhysicalModels}
                  columns={modelMediaColumns}
                  labels={tableLabels}
                  getRowId={getModelMediaRowId}
                  ariaLabel={m.stats_model_media_usage()}
                  manualSorting
                  bind:sorting={modelMediaSorting} />
              </div>
              <div class="route-mobile-list">
                {#each visiblePhysicalModels as item (item.model_id ?? item.model)}{@const physicalSummary =
                    formatPhysicalMetricsSummary(item)}
                  <div class="route-mobile-row">
                    <div class="min-w-0">
                      <p class="font-technical font-medium wrap-anywhere">{modelLabel(item)}</p>
                      {#if physicalSummary}
                        <p class="font-technical mt-1 text-xs text-muted-foreground tabular-nums">{physicalSummary}</p>
                      {/if}
                      <p class="font-technical mt-1 text-xs text-muted-foreground tabular-nums">
                        {formatDuration(item.avg_duration_ms)} · {m.stats_worker_cost()}:
                        {hasMoneyRecords(item.cost) ? formatMoney(item.cost, item.currency) : '—'}
                      </p>
                    </div>
                    <p class="font-technical tabular-nums">{formatCompactCount(item.request_count)}</p>
                  </div>{/each}
              </div>
            </section>
          {/if}
        </div>
      {/if}

      <section
        class={['route-section', projectScoped ? 'col-span-full' : 'stats-usage-section']}
        aria-labelledby={usageSectionTitleId}>
        <div class="route-section-header min-h-7 items-center gap-x-3 gap-y-2">
          <div class="flex min-w-0 flex-1 flex-wrap items-center gap-x-2.5 gap-y-1">
            <h2 tabindex="-1" id={usageSectionTitleId} class="route-section-title">
              {activeUsageTab === 'projects' ? m.stats_project_usage() : m.stats_api_key_usage()}
            </h2>
            {@render comparisonScope(activeUsageTab === 'api-keys' && keyProjectId !== undefined)}
          </div>
          <div class="flex max-w-full min-w-0 flex-wrap items-center gap-x-3 gap-y-1.5">
            {#if activeUsageTab === 'projects'}
              {@render topRange(projectStats.length, showAllProjects, () => (showAllProjects = !showAllProjects))}
            {:else}
              {@render topRange(apiKeyStats.length, showAllApiKeys, () => (showAllApiKeys = !showAllApiKeys))}
            {/if}
            {#if !projectScoped}
              <SegmentedControl
                options={usageTabOptions}
                value={usageTab}
                onValueChange={(value: StatsUsageTab) => {
                  usageTab = value
                }}
                ariaLabel={m.stats_usage_group_by_label()}
                class="min-h-7 max-w-full shrink-0 **:data-[slot=segmented-control-item]:min-h-5.5 **:data-[slot=segmented-control-item]:px-2 **:data-[slot=segmented-control-item]:text-xs" />
            {/if}
          </div>
        </div>

        {#if activeUsageTab === 'projects'}
          {#if projectsStatsQuery.error && projectsStatsQuery.data === undefined}
            {@render queryFailure(projectsStatsQuery.error, projectsStatsQuery.refetch, projectsStatsQuery.isFetching)}
          {:else if projectsStatsQuery.isPending}<Skeleton class="h-40" />
          {:else if projectStats.length === 0}
            {@render stateLine(m.stats_no_project_traffic())}
          {:else}
            <div class="route-desktop-table">
              <DataTable
                data={visibleProjects}
                columns={projectStatsColumns}
                labels={tableLabels}
                getRowId={getProjectStatsRowId}
                ariaLabel={m.stats_project_usage()}
                manualSorting
                bind:sorting={projectSorting}
                selectionMode="multiple"
                showSelectionControl={false}
                metaKeySelection={false}
                rowSelectable={projectSelectable}
                rowClass={selectedRowClass}
                bind:rowSelection={projectSelection}
                onSelectionChange={(rows: ProjectStats[]) => {
                  if (rows.length > 0) {
                    providerSelection = {}
                    apiKeySelection = {}
                    workerSelection = {}
                  }
                }} />
            </div>
            <div class="route-mobile-list">
              {#each visibleProjects as project (project.project_id)}{@const selectable =
                  projectSelectable(project)}{@const selected =
                  selectable && Boolean(projectSelection[project.project_id])}
                <div
                  class={['route-mobile-row', selectable && MOBILE_SELECTABLE, selected && 'bg-accent']}
                  role="button"
                  tabindex={selectable ? 0 : -1}
                  aria-pressed={selected}
                  aria-disabled={!selectable}
                  onclick={() => selectable && applySelectionToggle('projects', project.project_id, !selected)}
                  onkeydown={(event) =>
                    selectable &&
                    activateOnKey(event, () => applySelectionToggle('projects', project.project_id, !selected))}>
                  <div class="min-w-0">
                    <p class="font-medium wrap-anywhere">{projectLabel(project)}</p>
                    <p class="font-technical mt-1 text-xs text-muted-foreground">
                      {m.observation_usage_input()}
                      {formatCompactCount(project.total_input_tokens)} · {m.observation_usage_output()}
                      {formatCompactCount(project.total_output_tokens)} ·
                      {m.observation_usage_cache_read()}
                      {formatCompactCount(project.cache_read_tokens)} · {m.observation_usage_cache_write()}
                      {formatCompactCount(project.cache_write_tokens)}
                    </p>
                    <p class="font-technical mt-1 text-xs text-muted-foreground">
                      <span title={project.last_used_at != null ? formatLogTime(project.last_used_at) : undefined}>
                        {formatCompactLogTime(project.last_used_at)}
                      </span>
                      · {m.stats_billed_usage()}: {billedUsage(project)}
                    </p>
                  </div>
                  <p class="font-technical tabular-nums">{formatCompactCount(project.request_count)}</p>
                </div>{/each}
            </div>
          {/if}
        {:else if apiKeysQuery.error && apiKeysQuery.data === undefined}
          {@render queryFailure(apiKeysQuery.error, apiKeysQuery.refetch, apiKeysQuery.isFetching)}
        {:else if apiKeysQuery.isPending}<Skeleton class="h-40" />
        {:else if apiKeyStats.length === 0}
          {@render stateLine(
            keyProjectId !== undefined && overview?.total_requests
              ? m.stats_incomplete_key_usage()
              : m.stats_no_api_key_traffic(),
          )}
        {:else}
          {#if keyProjectId !== undefined && overview && apiKeyStats.reduce((total, key) => total + key.request_count, 0) < overview.total_requests}
            {@render stateLine(m.stats_incomplete_key_usage())}
          {/if}
          <div class="route-desktop-table">
            <DataTable
              data={visibleApiKeys}
              columns={apiKeyStatsColumns}
              labels={tableLabels}
              getRowId={getApiKeyStatsRowId}
              ariaLabel={m.stats_api_key_usage()}
              manualSorting
              bind:sorting={apiKeySorting}
              selectionMode={projectScoped ? 'none' : 'multiple'}
              showSelectionControl={false}
              metaKeySelection={false}
              rowSelectable={apiKeySelectable}
              rowClass={selectedRowClass}
              bind:rowSelection={apiKeySelection}
              onSelectionChange={(rows: ApiKeyStats[]) => {
                if (rows.length > 0) {
                  providerSelection = {}
                  workerSelection = {}
                  projectSelection = {}
                }
              }} />
          </div>
          <div class="route-mobile-list">
            {#each visibleApiKeys as apiKey (apiKey.api_key_id)}{@const selectable =
                apiKeySelectable(apiKey)}{@const selected = selectable && Boolean(apiKeySelection[apiKey.api_key_id])}
              <div
                class={['route-mobile-row', selectable && MOBILE_SELECTABLE, selected && 'bg-accent']}
                role="button"
                tabindex={selectable ? 0 : -1}
                aria-pressed={selected}
                aria-disabled={!selectable}
                onclick={() => selectable && applySelectionToggle('apiKeys', apiKey.api_key_id, !selected)}
                onkeydown={(event) =>
                  selectable &&
                  activateOnKey(event, () => applySelectionToggle('apiKeys', apiKey.api_key_id, !selected))}>
                <div class="min-w-0">
                  <p class="font-medium wrap-anywhere">{apiKeyLabel(apiKey)}</p>
                  <p class="font-technical mt-1 text-xs text-muted-foreground">
                    {m.observation_usage_input()}
                    {formatCompactCount(apiKey.total_input_tokens)} · {m.observation_usage_output()}
                    {formatCompactCount(apiKey.total_output_tokens)} ·
                    {m.observation_usage_cache_read()}
                    {formatCompactCount(apiKey.cache_read_tokens)} · {m.observation_usage_cache_write()}
                    {formatCompactCount(apiKey.cache_write_tokens)}
                  </p>
                  <p class="font-technical mt-1 text-xs text-muted-foreground">
                    <span title={apiKey.last_used_at != null ? formatLogTime(apiKey.last_used_at) : undefined}>
                      {formatCompactLogTime(apiKey.last_used_at)}
                    </span>
                    · {m.stats_billed_usage()}: {billedUsage(apiKey)}
                  </p>
                </div>
                <p class="font-technical tabular-nums">{formatCompactCount(apiKey.request_count)}</p>
              </div>{/each}
          </div>
        {/if}
      </section>
    </div>
  </div>
</RoutePage>

<Dialog.Root bind:open={rangeOpen}>
  <Dialog.Content>
    <Dialog.Header>
      <Dialog.Title>{m.stats_date_time_range()}</Dialog.Title>
      <Dialog.Description>{m.stats_range_help()}</Dialog.Description>
    </Dialog.Header>
    <form
      class="flex flex-col gap-4"
      onsubmit={(event) => {
        event.preventDefault()
        applyRange()
      }}>
      <Field.FieldGroup>
        <Field.Field data-invalid={startIssue != null || undefined}>
          <Field.FieldLabel for="stats-start">{m.stats_range_start()}</Field.FieldLabel>
          <Input
            id="stats-start"
            type="datetime-local"
            step="900"
            required
            bind:value={draftStart}
            aria-invalid={startIssue != null}
            aria-describedby={startIssue ? 'stats-start-error' : undefined} />
          {#if startIssue}<Field.FieldError id="stats-start-error">{startIssue}</Field.FieldError>{/if}
        </Field.Field>
        <Field.Field data-invalid={endIssue != null || undefined}>
          <Field.FieldLabel for="stats-end">{m.stats_range_end()}</Field.FieldLabel>
          <Input
            id="stats-end"
            type="datetime-local"
            step="900"
            required
            bind:value={draftEnd}
            aria-invalid={endIssue != null}
            aria-describedby={endIssue ? 'stats-end-error' : undefined} />
          {#if endIssue}<Field.FieldError id="stats-end-error">{endIssue}</Field.FieldError>{/if}
        </Field.Field>
      </Field.FieldGroup>
      <Dialog.Footer>
        <Button type="button" variant="outline" onclick={() => (rangeOpen = false)}>{m.common_cancel()}</Button>
        <Button type="submit" disabled={!validDraftRange}>{m.stats_apply_range()}</Button>
      </Dialog.Footer>
    </form>
  </Dialog.Content>
</Dialog.Root>

<style>
:global(.usage-workspace.route-page) {
  gap: 1.625rem;
}
:global(.usage-workspace .route-page-header) {
  flex-wrap: wrap;
  row-gap: 1rem;
}
:global(.usage-workspace .route-page-header > *) {
  max-width: 100%;
}
:global(.usage-workspace .range-label) {
  white-space: normal;
  overflow-wrap: anywhere;
}
@container route-page (width >= 48rem) {
  :global(.usage-workspace .route-page-header) {
    align-items: center;
  }
}
.usage-report {
  display: grid;
  grid-template-columns: minmax(0, 1fr);
  gap: 1.5rem;
}
.usage-report :global(.route-metric-strip) {
  grid-template-columns: repeat(2, minmax(0, 1fr));
  gap: 1rem 0.75rem;
}
.usage-report :global(.route-metric-strip__item) {
  display: grid;
  grid-template-rows: subgrid;
  grid-row: span 2;
  row-gap: 0;
}
.usage-report :global(.route-metric-strip__item .font-technical) {
  font-size: clamp(1.125rem, 1rem + 0.35cqi, 1.3125rem);
}
@container route-page (width >= 39rem) {
  .usage-report :global(.route-metric-strip) {
    grid-template-columns: repeat(4, minmax(0, 1fr));
  }
}
@container route-page (width >= 84rem) {
  .usage-report :global(.route-metric-strip) {
    grid-template-columns: repeat(auto-fit, minmax(9.5rem, 1fr));
  }
}
.report-band,
.usage-report > section {
  border-block-start: 1px solid var(--border);
  padding-block-start: 1.375rem;
}
.report-band {
  display: grid;
  gap: 1.25rem clamp(1.5rem, 3cqi, 3rem);
}
.trends {
  grid-template-columns: minmax(0, 1fr);
  border-block-start: 0;
  padding-block-start: 0;
}
.trends .route-section-header {
  row-gap: 0.375rem;
}
@container route-page (width >= 80rem) {
  .trends {
    grid-template-columns: repeat(2, minmax(0, 1fr));
    row-gap: 0;
  }
  .trends > section {
    display: grid;
    grid-template-rows: subgrid;
    grid-row: span 2;
  }
}
h2 {
  scroll-margin-block-start: 1rem;
  font-size: 1rem;
  font-weight: 600;
}
.stats-supply-column {
  display: flex;
  min-width: 0;
  flex-direction: column;
  gap: 1.5rem;
}
.stats-sub-section {
  border-block-start: 1px solid var(--border);
  padding-block-start: 1.375rem;
}
@container route-page (width < 80rem) {
  .stats-usage-section {
    border-block-start: 1px solid var(--border);
    padding-block-start: 1.375rem;
  }
}
.usage-report :global([data-slot='data-table-viewport']) {
  border: 0;
}
/* 数值列按内容取宽，排序按钮不再叠加单元格的水平内边距，余量留给名称列。 */
.usage-report :global(th button) {
  padding-inline: 0.125rem;
  gap: 0.25rem;
}
@container data-table (width <= 65rem) {
  .usage-report :global(:is(th, td)) {
    padding-inline: 0.3125rem;
  }
  .usage-report :global(:is(th, td):first-child) {
    padding-inline-start: 0.625rem;
  }
  .usage-report :global(:is(th, td):last-child) {
    padding-inline-end: 0.625rem;
  }
}
@container data-table (width < 76rem) {
  .usage-report :global(th) {
    white-space: normal;
  }
  .usage-report :global(th button) {
    min-width: min-content;
    height: auto;
    flex-shrink: 1;
    font-size: 0.75rem;
    line-height: 1.4;
    text-align: inherit;
    white-space: normal;
    word-break: keep-all;
  }
}
.route-mobile-row {
  overflow-wrap: anywhere;
}
</style>
