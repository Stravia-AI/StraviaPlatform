<script lang="ts">
import * as m from '#lib/paraglide/messages.js'
import { onMount, tick, untrack } from 'svelte'
import { SvelteSet } from 'svelte/reactivity'
import { afterNavigate, beforeNavigate, snapshot } from '$app/navigation'
import { page } from '$app/state'
import { formatLogTime } from '#lib/format.js'
import { interactionDisplayStatus } from '#lib/observation-chain-visibility.js'
import { keyLabeler } from '#lib/key-label.js'
import { createQuery, useQueryClient } from '@tanstack/svelte-query'
import { SvelteFlowProvider } from '@xyflow/svelte'
import MaximizeIcon from '@lucide/svelte/icons/maximize'
import MinimizeIcon from '@lucide/svelte/icons/minimize'
import MoreHorizontalIcon from '@lucide/svelte/icons/more-horizontal'
import RefreshCwIcon from '@lucide/svelte/icons/refresh-cw'
import SlidersHorizontalIcon from '@lucide/svelte/icons/sliders-horizontal'
import { toast } from 'svelte-sonner'

import { admin } from '#lib/admin-client.js'
import { provideObservationContents } from '#lib/observation-contents-client.js'
import { ObservationContents } from '#lib/observation-contents.js'
import type { ObservationWorkspaceApi } from '#lib/observation-workspace.js'
import { localizeBackendErrorMessage } from '#lib/backend-error.js'
import { experimentalFeatures } from '#lib/experimental-features.svelte.js'
import { HIT_HIGHLIGHT_QUERY, HIT_HIGHLIGHT_VALUE } from '#lib/credential-hit-records.js'
import { credentialRulesQuery, customCredentialRulesQuery } from '#lib/credential-protection-queries.js'
import { logicalModelOption } from '#lib/logical-model.js'
import {
  clientErrorTypeLabel,
  observationStatusLabel,
  PLATFORM_ERROR_DOMAINS,
  platformErrorDomainLabel,
  upstreamErrorOutcomeLabel,
} from '#lib/observation-labels.js'
import { observationOutputPreview } from '#lib/observation-conversation.js'
import { shouldShowWorkerFilter } from '#lib/observation-worker.js'
import { navigateToBundle, subscribeToInteractionLive, subscribeToObservations } from '#lib/observation-stream.js'
import { idNameOption } from '#lib/search-combobox-option.js'
import {
  isValidObservationRange,
  OBSERVATION_MIN_RUN_STOPS,
  OBSERVATION_PRESET_MINUTES,
  OBSERVATION_TABS,
  ObservationWorkspace,
  type ObservationTab,
  type ObservationWorkspacePersistedState,
} from '#lib/observation-workspace.svelte.js'
import { syncQueryParams } from '#lib/url-query-nav.js'
import { parseEnumParam } from '#lib/url-query-state.js'
import {
  isPlainObject,
  parseBoolean,
  parseEnum,
  parseFiniteNumber,
  parseString,
  readViewState,
  writeViewState,
} from '#lib/view-state-storage.js'
import type {
  ClientErrorSummary,
  ClientErrorType,
  InteractionSummary,
  UpstreamErrorOutcome,
  UpstreamErrorSummary,
} from '#lib/types.js'
import InteractionCanvas from '#lib/components/interaction-canvas.svelte'
import ObservationInspector from '#lib/components/observation-inspector.svelte'
import ClientErrorTable from '#lib/components/client-error-table.svelte'
import UpstreamErrorTable from '#lib/components/upstream-error-table.svelte'
import PlatformErrorsPanel from '#lib/components/platform-errors-panel.svelte'
import PageHeader from '#lib/components/page-header.svelte'
import RoutePage from '#lib/components/route-page.svelte'
import StatusIndicator from '#lib/components/status-indicator.svelte'
import RequestFailure from '#lib/components/request-failure.svelte'
import SearchCombobox from '#lib/components/search-combobox.svelte'
import TimeWindowControls from '#lib/components/time-window-controls.svelte'
import * as Alert from '#lib/components/ui/alert/index.js'
import type { ClearHistoryResult } from '#lib/types/observation.js'
import ClearHistoryDialog from '#lib/components/clear-history-dialog.svelte'
import { Button } from '#lib/components/ui/button/index.js'
import * as Dialog from '#lib/components/ui/dialog/index.js'
import * as DropdownMenu from '#lib/components/ui/dropdown-menu/index.js'
import * as Empty from '#lib/components/ui/empty/index.js'
import * as Field from '#lib/components/ui/field/index.js'
import { Input } from '#lib/components/ui/input/index.js'
import * as Select from '#lib/components/ui/select/index.js'
import * as Sheet from '#lib/components/ui/sheet/index.js'
import { Slider } from '#lib/components/ui/slider/index.js'
import * as Tabs from '#lib/components/ui/tabs/index.js'

// The project route keys this component by ID. Capture the scope for the lifetime of
// all requests, including deep links without forest filters and later event pages.
let { projectId: routeProject }: { projectId?: string } = $props()
const projectId = untrack(() => routeProject)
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
const queryClient = useQueryClient()
let rangeOpen = $state(false)
let draftStart = $state('')
let draftEnd = $state('')
let workspaceEl = $state<HTMLElement>()
let fullscreenButton = $state<HTMLButtonElement | null>(null)
let fullscreen = $state(false)
// 检查器默认宽度（rem）；按所在工作区钳制，不随 viewport 变化。
let inspectorWidth = $state(40)
let persistedInspectorWidth = $state(40)
let workspaceWidth = $state(0)
let canvas = $state<{
  focusLatest(): Promise<void>
  fitAfterAllLoaded(): Promise<void>
  focusNode(id: string): Promise<void>
}>()
let filterOpen = $state(false)
let filterTitle = $state<HTMLElement | null>(null)
let filterTrigger = $state<HTMLElement | null>(null)
let clearOpen = $state(false)
let clearResult = $state<ClearHistoryResult>()

const workersEnabled = $derived(experimentalFeatures.isEnabled('workers'))
const providersQuery = createQuery(() => ({ queryKey: ['providers'], queryFn: admin.providers.list }))
const workersQuery = createQuery(() => ({
  queryKey: ['workers'],
  queryFn: admin.workers.list,
  enabled: workersEnabled,
}))
const modelsQuery = createQuery(() => ({
  queryKey: projectId ? ['project-models', projectId] : ['models'],
  queryFn: async () => (projectId ? admin.projects.models(projectId) : admin.models.list()),
}))
const keysQuery = createQuery(() => ({
  queryKey: projectId ? ['api-keys', { projectId }] : ['api-keys'],
  queryFn: projectId ? () => admin.apiKeys.listByProject(projectId) : admin.apiKeys.list,
}))
const projectsQuery = createQuery(() => ({ queryKey: ['projects'], queryFn: admin.projects.list, enabled: !projectId }))

const keyLabel = $derived(
  keyLabeler(
    keysQuery.data ?? [],
    (key) => key.name,
    (key) => key.id,
  ),
)
const TAB_QUERY_DEFAULTS = { tab: 'interactions' } as const
const WORKER_QUERY_DEFAULTS = { worker: 'all' } as const
const LOGS_STORAGE_KEY = 'stravia:logs:workspace-v1'
const OBSERVATION_STATUS_FILTERS = ['all', 'running', 'waiting_client', 'completed', 'interrupted'] as const
const CLIENT_ERROR_TYPE_FILTERS = ['all', 'failed', 'rejected'] as const
const UPSTREAM_ERROR_OUTCOME_FILTERS = ['all', 'recovered', 'caused_failure', 'in_progress', 'interrupted'] as const
const OBSERVATION_PRESET_DURATIONS_MS = OBSERVATION_PRESET_MINUTES.map((minutes) => minutes * 60_000)

type ObservationStatusFilter = (typeof OBSERVATION_STATUS_FILTERS)[number]

interface LogsPageSnapshot {
  workspace: ObservationWorkspacePersistedState
  inspectorWidth: number
}

interface LogsPersistedViewState {
  providerFilter?: string
  workerFilter?: string
  modelFilter?: string
  apiKeyFilter?: string
  projectFilter?: string
  statusFilter?: ObservationStatusFilter
  minRunStop?: number
  clientErrorTypeFilter?: ClientErrorType | 'all'
  upstreamErrorOutcomeFilter?: UpstreamErrorOutcome | 'all'
  durationMs?: number
  customRange?: boolean
  windowStart?: number
  windowEnd?: number
  inspectorWidth?: number
}

function parseLogsViewState(value: unknown): LogsPersistedViewState | undefined {
  if (!isPlainObject(value)) return undefined
  const parsed: LogsPersistedViewState = {}
  const providerFilter = parseString(value.providerFilter)
  if (providerFilter) parsed.providerFilter = providerFilter
  const workerFilter = parseString(value.workerFilter)
  if (workerFilter) parsed.workerFilter = workerFilter
  const modelFilter = parseString(value.modelFilter)
  if (modelFilter) parsed.modelFilter = modelFilter
  const apiKeyFilter = parseString(value.apiKeyFilter)
  if (apiKeyFilter) parsed.apiKeyFilter = apiKeyFilter
  const projectFilter = parseString(value.projectFilter)
  if (projectFilter) parsed.projectFilter = projectFilter
  const statusFilter = parseEnum(value.statusFilter, OBSERVATION_STATUS_FILTERS)
  if (statusFilter !== undefined) parsed.statusFilter = statusFilter
  const minRunStop = parseFiniteNumber(value.minRunStop)
  if (
    minRunStop !== undefined &&
    Number.isInteger(minRunStop) &&
    minRunStop >= 0 &&
    minRunStop < OBSERVATION_MIN_RUN_STOPS.length
  ) {
    parsed.minRunStop = minRunStop
  }
  const clientErrorTypeFilter = parseEnum(value.clientErrorTypeFilter, CLIENT_ERROR_TYPE_FILTERS)
  if (clientErrorTypeFilter !== undefined) parsed.clientErrorTypeFilter = clientErrorTypeFilter
  const upstreamErrorOutcomeFilter = parseEnum(value.upstreamErrorOutcomeFilter, UPSTREAM_ERROR_OUTCOME_FILTERS)
  if (upstreamErrorOutcomeFilter !== undefined) parsed.upstreamErrorOutcomeFilter = upstreamErrorOutcomeFilter
  const customRange = parseBoolean(value.customRange)
  const durationMs = parseFiniteNumber(value.durationMs)
  const windowStart = parseFiniteNumber(value.windowStart)
  const windowEnd = parseFiniteNumber(value.windowEnd)
  if (customRange === true) {
    if (windowStart !== undefined && windowEnd !== undefined && isValidObservationRange(windowStart, windowEnd)) {
      parsed.customRange = true
      parsed.windowStart = windowStart
      parsed.windowEnd = windowEnd
      parsed.durationMs = windowEnd - windowStart
    }
  } else if (durationMs !== undefined && OBSERVATION_PRESET_DURATIONS_MS.includes(durationMs)) {
    parsed.customRange = false
    parsed.durationMs = durationMs
  }
  const width = parseFiniteNumber(value.inspectorWidth)
  if (width !== undefined && width > 0) parsed.inspectorWidth = width
  return parsed
}

function toObservationTab(value: string): ObservationTab {
  if (projectId && value === 'platform-errors') return 'interactions'
  return (OBSERVATION_TABS as readonly string[]).includes(value) ? (value as ObservationTab) : 'interactions'
}

function parseTabFromUrl(params: Pick<URLSearchParams, 'get'>): ObservationTab {
  if (params.get('interaction')) return 'interactions'
  return toObservationTab(parseEnumParam(params, 'tab', OBSERVATION_TABS, 'interactions'))
}

function parseWorkerFromUrl(params: Pick<URLSearchParams, 'get'>): string {
  const value = params.get('worker')?.trim()
  return value ? value : 'all'
}

function syncTabQuery(tab: ObservationTab): Promise<void> {
  return syncQueryParams({ tab }, { defaults: TAB_QUERY_DEFAULTS })
}

function syncWorkerQuery(worker: string): Promise<void> {
  return syncQueryParams({ worker }, { defaults: WORKER_QUERY_DEFAULTS })
}

const ws = new ObservationWorkspace(
  api,
  (sequence, update, connected) => subscribeToObservations(sequence, update, connected, projectId),
  {
    focusLatest: async () => {
      if (ws.activeTab !== 'interactions') return
      await tick()
      await canvas?.focusLatest()
    },
    focusNode: async (id) => {
      if (ws.activeTab !== 'interactions') return
      await tick()
      await canvas?.focusNode(id)
    },
    fitAfterAllLoaded: async () => {
      if (ws.activeTab !== 'interactions') return
      await tick()
      await canvas?.fitAfterAllLoaded()
    },
    onError: (error) => {
      if (!disposed) toast.error(localizeBackendErrorMessage(error))
    },
  },
  (id, update) => subscribeToInteractionLive(id, update, undefined, projectId),
)

let platformPanel = $state<{
  results: { loaded: number; total: number; refreshing: boolean; refresh: () => Promise<unknown> }
}>()
const platformActive = $derived(ws.activeTab === 'platform-errors')
const initialDomain = $derived(parseEnumParam(page.url.searchParams, 'domain', PLATFORM_ERROR_DOMAINS, 'all'))
const initialSubject = $derived(page.url.searchParams.get('subject_id'))
let platformDomain = $derived<string>(initialDomain)
let platformSubject = $derived(initialSubject)
let draftDomain = $state('all')
let draftSubject = $state<string | null>(null)
const filterCount = $derived(
  platformActive ? Number(platformDomain !== 'all') + Number(!!platformSubject) : ws.activeFilterCount,
)

function openFilters(): void {
  if (platformActive) {
    draftDomain = platformDomain
    draftSubject = platformSubject
  }
  filterOpen = true
}

function clearFilters(): void {
  if (platformActive) {
    draftDomain = 'all'
    draftSubject = null
  } else ws.clearFilters()
}

function applyFilters(): void {
  filterOpen = false
  if (platformActive) {
    platformDomain = draftDomain
    platformSubject = draftSubject
    return
  }
  void ws.applyFilters()
  void syncWorkerQuery(ws.workerFilter)
}

// Include one-off requests in a project's first view; the global workspace retains its saved threshold.
const selectedKey = $derived(keysQuery.data?.find((item) => item.id === ws.apiKeyFilter))
if (projectId) ws.restoreState({ minRunStop: 0 })
const initialUrlTab = parseTabFromUrl(page.url.searchParams)
const initialUrlWorker = parseWorkerFromUrl(page.url.searchParams)
if (initialUrlTab !== 'interactions' || initialUrlWorker !== 'all') {
  ws.restoreState({
    ...(initialUrlTab !== 'interactions' ? { activeTab: initialUrlTab } : {}),
    ...(initialUrlWorker !== 'all' ? { workerFilter: initialUrlWorker } : {}),
  })
}

const workerNames = $derived(
  new Map((workersEnabled ? (workersQuery.data ?? []) : []).map((worker) => [worker.id, worker.name])),
)
const urlWorkerParam = $derived(page.url.searchParams.get('worker')?.trim() || '')
const showWorkerFilter = $derived(
  workersEnabled && shouldShowWorkerFilter((workersQuery.data ?? []).length, ws.workerFilter, urlWorkerParam),
)

const mountedTabs = new SvelteSet<ObservationTab>([toObservationTab(ws.activeTab)])
$effect(() => {
  const tab = toObservationTab(ws.activeTab)
  untrack(() => {
    if (!mountedTabs.has(tab)) mountedTabs.add(tab)
  })
})

let snapshotRestored = false
let lastRestoredSnapshotKey = ''
let storageReady = $state(false)
let workspaceStarted = false
let disposed = false
let afterNavReady = false
let pendingTabSync: ObservationTab | null = null
let userTabSyncTarget: ObservationTab | null = null
let userTabSyncSeq = 0
let uiActionSeq = 0
let lastSamePathLinkSeq = 0
let lastUserTabChangeSeq = 0

function flushSyncTabQuery(tab: ObservationTab): void {
  void Promise.resolve()
    .then(() => Promise.resolve())
    .then(() => {
      if (!disposed) void syncTabQuery(tab)
    })
}

async function syncUserTabQuery(tab: ObservationTab): Promise<void> {
  const seq = ++userTabSyncSeq
  userTabSyncTarget = tab
  try {
    await syncTabQuery(tab)
  } finally {
    if (seq === userTabSyncSeq && parseTabFromUrl((page.shallow?.url ?? page.url).searchParams) === tab) {
      userTabSyncTarget = null
    }
  }
}

beforeNavigate(({ type, to, cancel }) => {
  // SvelteKit 对 <a> 点击会延迟一帧（rAF + setTimeout）再启动 link 导航；
  // 若用户已在其后切换页签，取消该过期的同路由 link 导航，避免把 activeTab 拉回默认页签。
  if (type === 'link' && to?.url.pathname === page.url.pathname && lastUserTabChangeSeq > lastSamePathLinkSeq) {
    cancel()
  }
})

function scheduleSyncTabQuery(tab: ObservationTab): void {
  if (!afterNavReady) {
    pendingTabSync = tab
    return
  }
  flushSyncTabQuery(tab)
}

snapshot<LogsPageSnapshot>({
  id: projectId ? `logs-page:${projectId}` : 'logs-page',
  capture: () => ({ workspace: ws.captureState(), inspectorWidth }),
  restore: (value) => {
    if (!value || typeof value !== 'object') return
    const key = JSON.stringify(value)
    if (snapshotRestored && key === lastRestoredSnapshotKey) return
    snapshotRestored = true
    lastRestoredSnapshotKey = key
    if (typeof value.inspectorWidth === 'number' && Number.isFinite(value.inspectorWidth)) {
      inspectorWidth = value.inspectorWidth
      persistedInspectorWidth = value.inspectorWidth
    }
    if (value.workspace && typeof value.workspace === 'object') {
      const currentDeepLink = page.url.searchParams.get('interaction')
      const restoredTab = currentDeepLink ? 'interactions' : toObservationTab(value.workspace.activeTab)
      const urlWorker = parseWorkerFromUrl(page.url.searchParams)
      ws.restoreState({
        ...value.workspace,
        activeTab: restoredTab,
        ...(urlWorker !== 'all' ? { workerFilter: urlWorker } : {}),
      })
      if (workspaceStarted) {
        void ws.applyFilters()
        if (currentDeepLink) void ws.deepLinkInteraction(currentDeepLink)
      }
      if (!currentDeepLink) {
        scheduleSyncTabQuery(restoredTab)
      }
    }
  },
})

afterNavigate(({ shallow, type }) => {
  afterNavReady = true
  if (pendingTabSync !== null) {
    const target = pendingTabSync
    pendingTabSync = null
    flushSyncTabQuery(target)
    return
  }
  if (!shallow && type !== 'enter') {
    const urlWorker = parseWorkerFromUrl(page.url.searchParams)
    if (urlWorker !== ws.workerFilter) {
      ws.setWorkerFilter(urlWorker)
      if (workspaceStarted) void ws.applyFilters()
    }
    const urlTab = parseTabFromUrl(page.url.searchParams)
    if (userTabSyncTarget !== null) {
      if (urlTab === userTabSyncTarget) {
        userTabSyncTarget = null
      } else {
        // 在途链接导航（如侧栏重复点击 /logs）晚于用户切页签提交时，保留用户选择的页签并重新同步 URL。
        const target = userTabSyncTarget
        void Promise.resolve().then(() => {
          if (!disposed && userTabSyncTarget === target) void syncUserTabQuery(target)
        })
      }
      return
    }
    if (urlTab !== ws.activeTab) {
      void ws.tabChanged(urlTab)
    }
  }
})

const selectedOutputPreview = $derived(
  ws.interactionDetail ? observationOutputPreview(ws.interactionDetail, ws.selectedLiveBlocks) : undefined,
)
// 画布常驻挂载：roots 短暂清空（如筛选重评）时只覆盖状态层，保留视口与布局 worker。
const canvasEmpty = $derived(ws.canvasRoots.length === 0)
let locatorOpen = $state(false)
let locatorId = $state('')
const inspectorLayout = $derived({
  width: inspectorWidth,
  containerWidth: workspaceWidth,
  onwidthchange: (value: number) => (inspectorWidth = value),
  onwidthcommit: (value: number) => (persistedInspectorWidth = value),
  portalTarget: fullscreen ? workspaceEl : undefined,
})

function inspectInteraction(item: InteractionSummary): void {
  if (item.id !== highlightId) clearHighlight()
  void ws.selectInteraction(item)
}

function locateInteraction(id: string): void {
  for (const root of ws.canvasRoots) {
    const item = root.interactions.find((entry) => entry.id === id)
    if (!item) continue
    inspectInteraction(item)
    void canvas?.focusNode(id)
    return
  }
}
const draftStartMs = $derived(new Date(draftStart).getTime())
const draftEndMs = $derived(new Date(draftEnd).getTime())
const validDraftRange = $derived(isValidObservationRange(draftStartMs, draftEndMs))

let globalErrorWindow = false
onMount(() => {
  const params = page.url.searchParams
  const start = Number(params.get('start_at'))
  const end = Number(params.get('end_at'))
  const explicitRange =
    params.get('start_at')?.trim() &&
    start >= 0 &&
    Number.isSafeInteger(start) &&
    Number.isSafeInteger(end) &&
    isValidObservationRange(start, end)
  // An explicit global error window must not inherit a saved project or provider filter.
  globalErrorWindow =
    !projectId && !!explicitRange && (initialUrlTab === 'client-errors' || initialUrlTab === 'upstream-errors')
  if (!snapshotRestored) {
    const urlTab = parseTabFromUrl(page.url.searchParams)
    const urlWorker = parseWorkerFromUrl(page.url.searchParams)
    const requestedProject = !projectId && params.get('project_id')
    if (requestedProject) ws.restoreState({ projectFilter: requestedProject })
    const stored =
      projectId || requestedProject || globalErrorWindow
        ? undefined
        : readViewState(LOGS_STORAGE_KEY, parseLogsViewState)
    if (stored) {
      if (stored.inspectorWidth !== undefined) {
        inspectorWidth = stored.inspectorWidth
        persistedInspectorWidth = stored.inspectorWidth
      }
      ws.restoreState({
        activeTab: urlTab,
        providerFilter: stored.providerFilter,
        workerFilter: urlWorker !== 'all' ? urlWorker : stored.workerFilter,
        modelFilter: stored.modelFilter,
        apiKeyFilter: stored.apiKeyFilter,
        projectFilter: stored.projectFilter,
        statusFilter: stored.statusFilter,
        minRunStop: stored.minRunStop,
        clientErrorTypeFilter: stored.clientErrorTypeFilter,
        upstreamErrorOutcomeFilter: stored.upstreamErrorOutcomeFilter,
        durationMs: stored.durationMs,
        customRange: stored.customRange,
        windowIndex: 0,
        windowStart: stored.windowStart,
        windowEnd: stored.windowEnd,
      })
    } else if (urlTab !== ws.activeTab || urlWorker !== ws.workerFilter) {
      ws.restoreState({ activeTab: urlTab, workerFilter: urlWorker })
    }
  }
  const model = params.get('model')
  if (projectId && model && !snapshotRestored) ws.restoreState({ modelFilter: model })
  if (projectId || (globalErrorWindow && !snapshotRestored)) {
    const durationMs = Number(params.get('duration_ms'))
    if (explicitRange) {
      ws.restoreState({
        customRange: true,
        windowStart: start,
        windowEnd: end,
        ...(globalErrorWindow && initialUrlTab === 'client-errors'
          ? { clientErrorTypeFilter: parseEnumParam(params, 'type', CLIENT_ERROR_TYPE_FILTERS, 'all') }
          : {}),
      })
    } else if (OBSERVATION_PRESET_DURATIONS_MS.includes(durationMs)) {
      ws.restoreState({ customRange: false, durationMs, windowIndex: 0 })
    }
  }
  storageReady = true
  workspaceStarted = true
  void ws.start()
  const onDocumentClick = (event: MouseEvent): void => {
    if (event.button !== 0 || event.metaKey || event.ctrlKey || event.shiftKey || event.altKey) return
    const target = event.target instanceof Element ? event.target : null
    const anchor = target?.closest('a[href]')
    if (!(anchor instanceof HTMLAnchorElement)) return
    if (anchor.target && anchor.target !== '_self') return
    try {
      const targetUrl = new URL(anchor.href, window.location.href)
      if (targetUrl.origin === window.location.origin && targetUrl.pathname === page.url.pathname) {
        lastSamePathLinkSeq = ++uiActionSeq
      }
    } catch {
      // 无效 href 不会触发 SvelteKit 导航，直接忽略。
    }
  }
  document.addEventListener('click', onDocumentClick, true)
  const clock = setInterval(() => ws.advanceClock(), 1000)
  return () => {
    disposed = true
    document.removeEventListener('click', onDocumentClick, true)
    clearInterval(clock)
    ws.dispose()
    if (fullscreen && document.fullscreenElement === workspaceEl) {
      void document.exitFullscreen().catch((error: unknown) => toast.error(localizeBackendErrorMessage(error)))
    }
  }
})

$effect(() => {
  if (!storageReady || ws.durationMs <= 0) return
  if (projectId) {
    const updates = ws.liveWindow
      ? { duration_ms: String(ws.durationMs), start_at: null, end_at: null }
      : { duration_ms: null, start_at: String(ws.windowStart), end_at: String(ws.windowEnd) }
    untrack(() => void syncQueryParams(updates))
    return
  }
  if (globalErrorWindow) return
  const customRange = ws.customRange
  writeViewState<LogsPersistedViewState>(LOGS_STORAGE_KEY, {
    providerFilter: ws.providerFilter,
    workerFilter: ws.workerFilter,
    modelFilter: ws.modelFilter,
    apiKeyFilter: ws.apiKeyFilter,
    projectFilter: ws.projectFilter,
    statusFilter: parseEnum(ws.statusFilter, OBSERVATION_STATUS_FILTERS) ?? 'all',
    minRunStop: ws.minRunStop,
    clientErrorTypeFilter: ws.clientErrorTypeFilter,
    upstreamErrorOutcomeFilter: ws.upstreamErrorOutcomeFilter,
    durationMs: ws.durationMs,
    customRange,
    ...(customRange ? { windowStart: ws.windowStart, windowEnd: ws.windowEnd } : {}),
    inspectorWidth: persistedInspectorWidth,
  })
})

$effect(() => {
  if (!fullscreen) return
  const overflow = document.body.style.overflow
  document.body.style.overflow = 'hidden'
  return () => {
    document.body.style.overflow = overflow
  }
})

// 派生值按值去重：只改 highlight 参数的导航不会重新打开 Interaction。
const deepLinkId = $derived(page.url.searchParams.get('interaction'))
$effect(() => {
  if (!deepLinkId) return
  if (untrack(() => ws.activeTab) !== 'interactions') {
    void ws.tabChanged('interactions')
  }
  void ws.deepLinkInteraction(deepLinkId)
  if (untrack(() => page.url.searchParams.has('tab'))) {
    scheduleSyncTabQuery('interactions')
  }
})

function handleTabChange(value: string): void {
  const tab = toObservationTab(value)
  lastUserTabChangeSeq = ++uiActionSeq
  mountedTabs.add(tab)
  void ws.tabChanged(tab)
  void syncUserTabQuery(tab)
}

async function openErrorInteraction(kind: 'client' | 'upstream'): Promise<void> {
  if (kind === 'client') await ws.openClientErrorInteraction()
  else await ws.openUpstreamErrorInteraction()
  if (ws.activeTab === 'interactions') {
    lastUserTabChangeSeq = ++uiActionSeq
    await syncUserTabQuery('interactions')
  }
}

// 仅从命中记录进入（highlight 参数）时高亮；离开该 Interaction 或点「清除高亮」即清除参数。
const highlightId = $derived(page.url.searchParams.get(HIT_HIGHLIGHT_QUERY) === HIT_HIGHLIGHT_VALUE ? deepLinkId : null)
const hitRulesQuery = createQuery(() => credentialRulesQuery(highlightId !== null))
const hitCustomRulesQuery = createQuery(() => customCredentialRulesQuery(highlightId !== null))
const hitRuleNames = $derived(
  new Map(
    [...(hitCustomRulesQuery.data ?? []), ...(hitRulesQuery.data?.rules ?? [])].map((rule) => [rule.id, rule.name]),
  ),
)

function clearHighlight(): void {
  if (!highlightId) return
  void syncQueryParams({ [HIT_HIGHLIGHT_QUERY]: null })
}
const credentialHits = $derived(
  highlightId !== null && ws.selectedInteraction?.id === highlightId
    ? { ruleNames: hitRuleNames, onclear: clearHighlight }
    : undefined,
)

function durationLabel(minutes: number): string {
  if (minutes < 60) return m.observation_window_minutes({ count: minutes })
  return minutes === 60 ? m.observation_window_hour() : m.observation_window_hours({ count: minutes / 60 })
}

const windowPresets = $derived(
  OBSERVATION_PRESET_MINUTES.map((minutes) => ({ value: String(minutes), label: durationLabel(minutes) })),
)
const windowSelectedLabel = $derived(
  ws.customRange ? m.observation_custom_range() : durationLabel(ws.durationMs / 60_000),
)
const windowPresetValue = $derived(ws.customRange ? '' : String(ws.durationMs / 60_000))

function localDateTime(timestamp: number): string {
  const date = new Date(timestamp)
  const pad = (value: number) => String(value).padStart(2, '0')
  return `${date.getFullYear()}-${pad(date.getMonth() + 1)}-${pad(date.getDate())}T${pad(date.getHours())}:${pad(date.getMinutes())}:${pad(date.getSeconds())}`
}

function openRange(): void {
  draftStart = localDateTime(ws.windowStart)
  draftEnd = localDateTime(ws.windowEnd)
  rangeOpen = true
}

async function applyRange(): Promise<void> {
  if (!validDraftRange) return
  rangeOpen = false
  await ws.applyRange(draftStartMs, draftEndMs)
}

async function toggleFullscreen(): Promise<void> {
  try {
    if (fullscreen) {
      if (document.fullscreenElement === workspaceEl) await document.exitFullscreen()
      fullscreen = false
      fullscreenButton?.focus()
    } else if (workspaceEl) {
      if (document.fullscreenEnabled) await workspaceEl.requestFullscreen()
      fullscreen = true
    }
  } catch (error) {
    toast.error(localizeBackendErrorMessage(error))
  }
}

async function refreshWindowAnchor(): Promise<void> {
  const refresh = ws.refreshAnchor()
  if (ws.activeTab === 'platform-errors') {
    await tick()
    void queryClient.invalidateQueries({ queryKey: ['platform-errors'] })
  }
  await refresh
}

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
</script>

<svelte:head><title>{m.common_request_history()} · Stravia</title></svelte:head>

<svelte:document
  onfullscreenchange={() => {
    fullscreen = document.fullscreenElement === workspaceEl
    if (!fullscreen) fullscreenButton?.focus()
  }} />
<svelte:window
  onkeydown={(event: KeyboardEvent) => {
    if (event.key === 'Escape' && fullscreen && !rangeOpen && !filterOpen && !event.defaultPrevented) {
      void toggleFullscreen()
    }
  }} />

{#snippet liveMeta()}
  <StatusIndicator
    compact
    label={!ws.liveWindow
      ? m.observation_fixed_range()
      : ws.streamConnected
        ? m.observation_live()
        : m.observation_reconnecting()}
    tone={ws.liveWindow && ws.streamConnected ? 'healthy' : 'neutral'} />
{/snippet}

{#snippet headerActions()}
  {#if ws.activeTab === 'interactions' && (ws.canvasRoots.length > 1 || ws.canvasRoots[0]?.interactions.length > 1)}
    <Select.Root
      type="single"
      bind:open={locatorOpen}
      bind:value={locatorId}
      onOpenChangeComplete={(open) => {
        if (!open && locatorId) {
          locateInteraction(locatorId)
          locatorId = ''
        }
      }}>
      <Select.Trigger aria-label={m.observation_locate_interaction()}>
        {m.observation_locate_interaction()}
      </Select.Trigger>
      <Select.Content>
        {#if locatorOpen}
          <Select.Group>
            {#each ws.canvasRoots as root (root.id)}
              {#each root.interactions as item (item.id)}
                {@const name = item.first_model_display_name?.trim() || item.first_route_id}
                <Select.Item value={item.id} label={name}>
                  <span class="[overflow-wrap:anywhere]">
                    {name} · {observationStatusLabel(interactionDisplayStatus(item))}
                  </span>
                  <span class="font-technical text-xs text-muted-foreground">{formatLogTime(item.started_at)}</span>
                </Select.Item>
              {/each}
            {/each}
          </Select.Group>
        {/if}
      </Select.Content>
    </Select.Root>
  {/if}
  {#if !fullscreen}{@render filterActions()}{/if}
{/snippet}

{#snippet windowTrailing()}
  <Button
    variant="ghost"
    size="icon-sm"
    aria-label={m.observation_refresh_anchor()}
    onclick={() => void refreshWindowAnchor()}>
    <RefreshCwIcon />
  </Button>
  <Button
    bind:ref={fullscreenButton}
    variant="ghost"
    size="icon-sm"
    aria-label={fullscreen ? m.observation_exit_fullscreen() : m.observation_enter_fullscreen()}
    title={fullscreen ? m.observation_exit_fullscreen() : m.observation_enter_fullscreen()}
    onclick={() => void toggleFullscreen()}>
    {#if fullscreen}<MinimizeIcon />{:else}<MaximizeIcon />{/if}
  </Button>
{/snippet}

{#snippet filterActions()}
  <div class="filter-actions ms-auto flex flex-wrap items-center gap-2">
    <Button bind:ref={filterTrigger} variant="outline" onclick={openFilters}>
      <SlidersHorizontalIcon data-icon="inline-start" />{m.observation_filters()}{#if filterCount}<span>
          · {filterCount}
        </span>{/if}
    </Button>
    {#if !projectId}<DropdownMenu.Root>
        <DropdownMenu.Trigger>
          {#snippet child({ props })}
            <Button {...props} variant="outline" size="icon" aria-label={m.common_more_actions()}>
              <MoreHorizontalIcon />
            </Button>
          {/snippet}
        </DropdownMenu.Trigger>
        <DropdownMenu.Content class="w-48" align="end" portalProps={{ to: inspectorLayout.portalTarget }}>
          <DropdownMenu.Group>
            {#if platformActive && platformPanel}
              <DropdownMenu.Item
                disabled={platformPanel.results.refreshing}
                onSelect={() => void platformPanel?.results.refresh()}>
                {m.observation_platform_error_refresh()}
              </DropdownMenu.Item>
            {/if}
            {#if !fullscreen}
              <DropdownMenu.Item variant="destructive" onSelect={() => (clearOpen = true)}>
                {m.observation_clear_history()}
              </DropdownMenu.Item>
            {/if}
          </DropdownMenu.Group>
        </DropdownMenu.Content>
      </DropdownMenu.Root>{/if}
  </div>
{/snippet}

<RoutePage variant="canvas" class="logs-page">
  <PageHeader title={m.common_request_history()} meta={liveMeta} actions={headerActions} />

  {#if clearResult?.skipped_active}
    <Alert.Root variant="warning" role="status">
      <Alert.Description>{m.observation_clear_skipped_active({ count: clearResult.skipped_active })}</Alert.Description>
    </Alert.Root>
  {/if}

  <section
    bind:this={workspaceEl}
    bind:clientWidth={workspaceWidth}
    class="observation-workspace"
    class:workspace-fullscreen={fullscreen}
    aria-labelledby="observation-workspace-title">
    <h2 id="observation-workspace-title" class="sr-only">{m.observation_interaction_chains()}</h2>
    <div class="workspace-toolbar">
      <div class="toolbar-tabs">
        <Tabs.Root value={ws.activeTab} onValueChange={handleTabChange}>
          <Tabs.List>
            <Tabs.Trigger value="interactions">{m.observation_interaction_chains()}</Tabs.Trigger><Tabs.Trigger
              value="client-errors">
              {m.observation_client_errors()}
            </Tabs.Trigger><Tabs.Trigger value="upstream-errors">
              {m.observation_upstream_errors()}
            </Tabs.Trigger>{#if !projectId}<Tabs.Trigger value="platform-errors">
                {m.observation_platform_errors()}
              </Tabs.Trigger>{/if}
          </Tabs.List>
        </Tabs.Root>
        {#if ws.activeTab !== 'interactions'}
          <span class="font-technical text-xs tabular-nums whitespace-nowrap text-muted-foreground" role="status">
            {#if ws.activeTab === 'client-errors'}
              {ws.clientErrors.length} / {ws.clientErrorTotal}
            {:else if ws.activeTab === 'upstream-errors'}
              {ws.upstreamErrors.length} / {ws.upstreamErrorTotal}
            {:else if platformPanel}
              {platformPanel.results.loaded} / {platformPanel.results.total}
            {/if}
          </span>
        {/if}
        {#if fullscreen && platformActive}{@render filterActions()}{/if}
      </div>
      <TimeWindowControls
        presets={windowPresets}
        value={windowPresetValue}
        selectedLabel={windowSelectedLabel}
        startMs={ws.windowStart}
        endMs={ws.windowEnd}
        live={ws.liveWindow}
        selectLabel={m.observation_time_window()}
        rangeLabel={m.observation_choose_range()}
        olderLabel={m.observation_older_window()}
        newerLabel={m.observation_newer_window()}
        olderDisabled={ws.loading}
        newerDisabled={ws.liveWindow || ws.loading}
        portalTarget={fullscreen ? workspaceEl : undefined}
        onpreset={(value: string) => void ws.choosePreset(Number(value))}
        onolder={() => void ws.changeWindow(1)}
        onnewer={() => void ws.changeWindow(-1)}
        onrange={openRange}
        trailing={windowTrailing} />
    </div>

    {#if mountedTabs.has('interactions') || ws.activeTab === 'interactions'}
      {@const hidden = ws.activeTab !== 'interactions'}
      <div class="canvas-stage" {hidden} aria-hidden={hidden || undefined} inert={hidden || undefined}>
        {#if ws.loadError && !canvasEmpty}
          <div class="canvas-refresh-error">
            <RequestFailure message={localizeBackendErrorMessage(ws.loadError)} retry={() => ws.reloadForest()} />
          </div>
        {/if}
        <div class="canvas-host" aria-hidden={canvasEmpty || undefined} inert={canvasEmpty || undefined}>
          <SvelteFlowProvider>
            <InteractionCanvas
              bind:this={canvas}
              roots={ws.canvasRoots}
              selectedId={ws.selectedInteraction?.id}
              {selectedOutputPreview}
              selectedOutputActive={ws.selectedLiveActive}
              liveContentEpoch={ws.liveContentEpoch + ws.liveTerminalEpoch}
              selectedPath={ws.selectedPath}
              loadingMore={ws.loadingMore}
              nextCursor={ws.nextCursor}
              latestId={ws.latestInteraction?.id}
              followPaused={ws.followPaused}
              newActivityAvailable={ws.hasNewActivity}
              fitProgress={ws.fitProgress}
              onselect={inspectInteraction}
              onloadmore={() => void ws.loadNextRootBatch()}
              onfitall={() => void ws.fitAll()}
              onmanualmove={() => ws.pauseFollow()}
              onfollow={() => ws.resumeFollow()} />
          </SvelteFlowProvider>
        </div>
        {#if canvasEmpty}
          <div class="stage-state stage-state-overlay">
            {#if ws.loading}
              <p>{m.observation_loading_chains()}</p>
            {:else if ws.loadError}
              <RequestFailure message={localizeBackendErrorMessage(ws.loadError)} retry={() => ws.reloadForest()} />
            {:else}
              <Empty.Root>
                <Empty.Header>
                  <Empty.Title>
                    {ws.activeFilterCount ? m.observation_no_matching_chains() : m.observation_no_chains()}
                  </Empty.Title><Empty.Description>
                    {ws.activeFilterCount ? m.observation_clear_filters_help() : m.observation_new_requests_appear()}
                  </Empty.Description>
                </Empty.Header>{#if ws.activeFilterCount}<Empty.Content>
                    <Button
                      variant="outline"
                      onclick={() => {
                        ws.clearFilters()
                        void ws.applyFilters()
                        void syncWorkerQuery('all')
                      }}>
                      {m.observation_clear_filters()}
                    </Button>
                  </Empty.Content>{/if}
              </Empty.Root>
            {/if}
          </div>
        {/if}
        {#if ws.selectedInteraction}
          <ObservationInspector
            {...inspectorLayout}
            canvas
            selection={`interaction:${ws.selectedInteraction.id}`}
            interaction={ws.interactionDetail}
            liveBlocks={ws.selectedLiveBlocks}
            liveActive={ws.selectedLiveActive}
            liveContentEpoch={ws.liveContentEpoch + ws.liveTerminalEpoch}
            error={ws.detailError ? localizeBackendErrorMessage(ws.detailError) : undefined}
            onretry={() => void ws.refreshSelectedDetail()}
            liveGap={ws.liveGaps.includes(ws.selectedInteraction.id)}
            liveCapacity={ws.liveCapacityGaps.includes(ws.selectedInteraction.id)}
            olderLoading={ws.olderLoading}
            onolder={ws.loadOlderEvents}
            {credentialHits}
            loading={ws.detailLoading}
            onclose={() => {
              clearHighlight()
              ws.closeInspector()
            }}
            onbundle={() => void downloadBundle()}
            {workerNames}
            onlatest={ws.selectedMigrated && ws.migratedRoots.has(ws.selectedMigrated)
              ? () => void ws.refreshAnchor(ws.selectedInteraction?.id)
              : undefined} />
        {/if}
      </div>
    {/if}
    {#if mountedTabs.has('client-errors') || ws.activeTab === 'client-errors'}
      {@const hidden = ws.activeTab !== 'client-errors'}
      <div class="error-list-view" {hidden} aria-hidden={hidden || undefined} inert={hidden || undefined}>
        <div class="error-results">
          <h2 class="sr-only">{m.observation_client_errors()}</h2>
          {#if ws.clientErrorError}
            <RequestFailure
              message={localizeBackendErrorMessage(ws.clientErrorError)}
              retry={() => ws.loadClientErrors()}
              retrying={ws.clientErrorLoading} />
          {/if}
          {#if ws.clientErrorLoading && ws.clientErrors.length === 0}
            <div class="stage-state" role="status">{m.observation_loading_client_errors()}</div>
          {:else if ws.clientErrors.length === 0 && !ws.clientErrorError}<Empty.Root class="flex-1">
              <Empty.Header>
                <Empty.Title>{m.observation_no_client_errors()}</Empty.Title><Empty.Description>
                  {m.observation_no_client_errors_description()}
                </Empty.Description>
              </Empty.Header>
            </Empty.Root>
          {:else if ws.clientErrors.length > 0}
            <ClientErrorTable
              items={ws.clientErrors}
              selected={ws.selectedClientError}
              loading={ws.clientErrorLoading}
              onselect={(clientError: ClientErrorSummary) => void ws.selectClientError(clientError)} />
          {/if}
          {#if ws.clientErrorCursor}<div class="border-t p-3 text-center">
              <Button
                variant="outline"
                disabled={ws.clientErrorLoading}
                onclick={() => void ws.loadClientErrors(false)}>
                {ws.clientErrorLoading ? m.observation_loading_more() : m.observation_load_more()}
              </Button>
            </div>{/if}
        </div>
        {#if ws.selectedClientError}<ObservationInspector
            {...inspectorLayout}
            selection={`client:${ws.selectedClientError.kind}:${ws.selectedClientError.id}`}
            clientError={ws.clientErrorDetail}
            error={ws.clientErrorDetailError ? localizeBackendErrorMessage(ws.clientErrorDetailError) : undefined}
            onretry={() => void ws.refreshSelectedDetail()}
            oninteraction={ws.clientErrorDetail?.request.interaction_id
              ? () => void openErrorInteraction('client')
              : undefined}
            loading={ws.clientErrorDetailLoading}
            onclose={ws.closeInspector}
            onbundle={() => void downloadBundle()}
            {workerNames} />{/if}
      </div>
    {/if}
    {#if mountedTabs.has('upstream-errors') || ws.activeTab === 'upstream-errors'}
      {@const hidden = ws.activeTab !== 'upstream-errors'}
      <div class="error-list-view" {hidden} aria-hidden={hidden || undefined} inert={hidden || undefined}>
        <div class="error-results">
          <h2 class="sr-only">{m.observation_upstream_errors()}</h2>
          {#if ws.upstreamErrorError}
            <RequestFailure
              message={localizeBackendErrorMessage(ws.upstreamErrorError)}
              retry={() => ws.loadUpstreamErrors()}
              retrying={ws.upstreamErrorLoading} />
          {/if}
          {#if ws.upstreamErrorLoading && ws.upstreamErrors.length === 0}
            <div class="stage-state" role="status">{m.observation_loading_upstream_errors()}</div>
          {:else if ws.upstreamErrors.length === 0 && !ws.upstreamErrorError}<Empty.Root class="flex-1">
              <Empty.Header>
                <Empty.Title>{m.observation_no_upstream_errors()}</Empty.Title><Empty.Description>
                  {m.observation_no_upstream_errors_description()}
                </Empty.Description>
              </Empty.Header>
            </Empty.Root>
          {:else if ws.upstreamErrors.length > 0}
            <UpstreamErrorTable
              items={ws.upstreamErrors}
              selected={ws.selectedUpstreamError}
              loading={ws.upstreamErrorLoading}
              onselect={(upstreamError: UpstreamErrorSummary) => void ws.selectUpstreamError(upstreamError)} />
          {/if}
          {#if ws.upstreamErrorCursor}<div class="border-t p-3 text-center">
              <Button
                variant="outline"
                disabled={ws.upstreamErrorLoading}
                onclick={() => void ws.loadUpstreamErrors(false)}>
                {ws.upstreamErrorLoading ? m.observation_loading_more() : m.observation_load_more()}
              </Button>
            </div>{/if}
        </div>
        {#if ws.selectedUpstreamError}<ObservationInspector
            {...inspectorLayout}
            selection={`upstream:${ws.selectedUpstreamError.id}`}
            upstreamError={ws.upstreamErrorDetail}
            error={ws.upstreamErrorDetailError ? localizeBackendErrorMessage(ws.upstreamErrorDetailError) : undefined}
            onretry={() => void ws.refreshSelectedDetail()}
            oninteraction={ws.upstreamErrorDetail?.error.interaction_id
              ? () => void openErrorInteraction('upstream')
              : undefined}
            loading={ws.upstreamErrorDetailLoading}
            onclose={ws.closeInspector}
            onbundle={() => void downloadBundle()}
            {workerNames} />{/if}
      </div>
    {/if}

    {#if mountedTabs.has('platform-errors') || ws.activeTab === 'platform-errors'}
      {@const hidden = ws.activeTab !== 'platform-errors'}
      <div class="error-list-view" {hidden} aria-hidden={hidden || undefined} inert={hidden || undefined}>
        <h2 class="sr-only">{m.observation_platform_errors()}</h2>
        <PlatformErrorsPanel
          bind:this={platformPanel}
          {inspectorLayout}
          initialOpId={page.url.searchParams.get('op')}
          domainFilter={platformDomain}
          subjectFilter={platformSubject}
          startAt={ws.windowStart}
          endAt={ws.windowEnd}
          live={ws.liveWindow}
          durationMs={ws.durationMs}
          active={storageReady && !hidden} />
      </div>
    {/if}
  </section>
</RoutePage>

<Dialog.Root bind:open={rangeOpen}>
  <Dialog.Content portalProps={{ to: fullscreen ? workspaceEl : undefined }}>
    <Dialog.Header>
      <div class="flex items-center gap-1.5">
        <Dialog.Title>{m.observation_date_time_range()}</Dialog.Title>
        <Field.Help hint={m.observation_range_local_time()} />
      </div>
      <Dialog.Description>{m.observation_range_help()}</Dialog.Description>
    </Dialog.Header>
    <form
      class="flex flex-col gap-4"
      onsubmit={(event) => {
        event.preventDefault()
        void applyRange()
      }}>
      <Field.FieldGroup>
        <Field.Field data-invalid={!validDraftRange || undefined}>
          <Field.FieldLabel for="observation-start">{m.observation_start_time()}</Field.FieldLabel>
          <Input
            id="observation-start"
            type="datetime-local"
            step="1"
            required
            bind:value={draftStart}
            aria-invalid={!validDraftRange}
            aria-describedby={validDraftRange ? undefined : 'observation-range-help'} />
        </Field.Field>
        <Field.Field data-invalid={!validDraftRange || undefined}>
          <Field.FieldLabel for="observation-end">{m.observation_end_time()}</Field.FieldLabel>
          <Input
            id="observation-end"
            type="datetime-local"
            step="1"
            required
            bind:value={draftEnd}
            aria-invalid={!validDraftRange}
            aria-describedby={validDraftRange ? undefined : 'observation-range-help'} />
        </Field.Field>
      </Field.FieldGroup>
      {#if !validDraftRange}
        <p id="observation-range-help" class="text-sm text-destructive" role="alert">
          {m.observation_range_invalid()}
        </p>
      {/if}
      <Dialog.Footer>
        <Button variant="outline" onclick={() => (rangeOpen = false)}>{m.common_cancel()}</Button>
        <Button type="submit" disabled={!validDraftRange}>{m.observation_apply_range()}</Button>
      </Dialog.Footer>
    </form>
  </Dialog.Content>
</Dialog.Root>

<Sheet.Root bind:open={filterOpen}>
  <Sheet.Content
    portalProps={{ to: inspectorLayout.portalTarget }}
    side="right"
    class="w-full! max-w-none! sm:max-w-sm!"
    closeLabel={m.observation_close_filters()}
    aria-describedby={undefined}
    onOpenAutoFocus={(event: Event) => {
      event.preventDefault()
      filterTitle?.focus({ preventScroll: true })
    }}
    onCloseAutoFocus={(event: Event) => {
      event.preventDefault()
      filterTrigger?.focus({ preventScroll: true })
    }}>
    <Sheet.Header>
      <div class="flex items-center gap-1.5">
        <Sheet.Title bind:ref={filterTitle} tabindex={-1}>{m.observation_filters()}</Sheet.Title>
        {#if !platformActive}<Field.Help hint={m.observation_filters_description()} />{/if}
      </div>
    </Sheet.Header>
    <div class="route-overlay-body">
      {#if !platformActive}
        <Field.FieldGroup>
          <Field.Field>
            <Field.FieldLabel for="observation-provider">{m.common_model_service()}</Field.FieldLabel><SearchCombobox
              id="observation-provider"
              value={ws.providerFilter === 'all' ? '' : ws.providerFilter}
              options={(providersQuery.data ?? []).map((provider) => ({ value: provider.id, label: provider.name }))}
              placeholder={m.logs_all_model_services()}
              emptyText={m.common_no_matching_providers()}
              clearLabel={m.common_table_clear_filter()}
              onValueChange={(value: string) => ws.setProviderFilter(value || 'all')} />
          </Field.Field>
          {#if showWorkerFilter}
            <Field.Field data-worker-filter-field="">
              <Field.FieldLabel for="observation-worker">
                {m.observation_worker_filter()}
              </Field.FieldLabel><SearchCombobox
                id="observation-worker"
                value={ws.workerFilter === 'all' ? '' : ws.workerFilter}
                options={(workersQuery.data ?? []).map(idNameOption)}
                placeholder={m.logs_all_workers()}
                emptyText={m.observation_no_matching_workers()}
                clearLabel={m.common_table_clear_filter()}
                onValueChange={(value: string) => ws.setWorkerFilter(value || 'all')} />
            </Field.Field>
          {/if}
          <Field.Field>
            <Field.FieldLabel for="observation-model">{m.common_model()}</Field.FieldLabel><SearchCombobox
              id="observation-model"
              value={ws.modelFilter === 'all' ? '' : ws.modelFilter}
              options={(modelsQuery.data ?? []).map(logicalModelOption)}
              placeholder={m.common_all_models()}
              emptyText={m.common_no_matching_models()}
              clearLabel={m.common_table_clear_filter()}
              onValueChange={(value: string) => ws.setModelFilter(value || 'all')} />
          </Field.Field>
          <Field.Field>
            <Field.FieldLabel for="observation-key">{m.common_api_key()}</Field.FieldLabel><Select.Root
              type="single"
              bind:value={() => ws.apiKeyFilter, (value: string) => ws.setApiKeyFilter(value)}>
              <Select.Trigger id="observation-key" class="w-full">
                {selectedKey ? keyLabel(selectedKey) : m.observation_all()}
              </Select.Trigger><Select.Content>
                <Select.Group>
                  <Select.Item value="all">
                    {m.observation_all()}
                  </Select.Item>{#each keysQuery.data ?? [] as key (key.id)}<Select.Item
                      value={key.id}
                      label={keyLabel(key)}>
                      {keyLabel(key)}
                    </Select.Item>{/each}
                </Select.Group>
              </Select.Content>
            </Select.Root>
          </Field.Field>
          {#if !projectId}<Field.Field>
              <Field.FieldLabel for="observation-project">{m.common_project()}</Field.FieldLabel><Select.Root
                type="single"
                bind:value={() => ws.projectFilter, (value: string) => ws.setProjectFilter(value)}>
                <Select.Trigger id="observation-project" class="w-full">
                  {projectsQuery.data?.find((item) => item.id === ws.projectFilter)?.name ?? m.observation_all()}
                </Select.Trigger><Select.Content>
                  <Select.Group>
                    <Select.Item value="all">
                      {m.observation_all()}
                    </Select.Item>{#each projectsQuery.data ?? [] as project (project.id)}<Select.Item
                        value={project.id}
                        label={project.name}>
                        {project.name}
                      </Select.Item>{/each}
                  </Select.Group>
                </Select.Content>
              </Select.Root>
            </Field.Field>{/if}
          {#if ws.activeTab === 'client-errors'}<Field.Field>
              <Field.FieldLabel for="observation-client-error-type">
                {m.observation_client_error_type()}
              </Field.FieldLabel><Select.Root
                type="single"
                bind:value={
                  () => ws.clientErrorTypeFilter,
                  (value: string) => ws.setClientErrorTypeFilter(value as ClientErrorType | 'all')
                }>
                <Select.Trigger id="observation-client-error-type" class="w-full">
                  {ws.clientErrorTypeFilter === 'all'
                    ? m.observation_all()
                    : clientErrorTypeLabel(ws.clientErrorTypeFilter)}
                </Select.Trigger><Select.Content>
                  <Select.Group>
                    {#each ['all', 'failed', 'rejected'] as type (type)}<Select.Item value={type}>
                        {type === 'all' ? m.observation_all() : clientErrorTypeLabel(type)}
                      </Select.Item>{/each}
                  </Select.Group>
                </Select.Content>
              </Select.Root>
            </Field.Field>
          {:else if ws.activeTab === 'upstream-errors'}<Field.Field>
              <Field.FieldLabel for="observation-upstream-outcome">
                {m.observation_upstream_result()}
              </Field.FieldLabel><Select.Root
                type="single"
                bind:value={
                  () => ws.upstreamErrorOutcomeFilter,
                  (value: string) => ws.setUpstreamErrorOutcomeFilter(value as UpstreamErrorOutcome | 'all')
                }>
                <Select.Trigger id="observation-upstream-outcome" class="w-full">
                  {ws.upstreamErrorOutcomeFilter === 'all'
                    ? m.observation_all()
                    : upstreamErrorOutcomeLabel(ws.upstreamErrorOutcomeFilter)}
                </Select.Trigger><Select.Content>
                  <Select.Group>
                    {#each ['all', 'recovered', 'caused_failure', 'in_progress', 'interrupted'] as outcome (outcome)}<Select.Item
                        value={outcome}>
                        {outcome === 'all' ? m.observation_all() : upstreamErrorOutcomeLabel(outcome)}
                      </Select.Item>{/each}
                  </Select.Group>
                </Select.Content>
              </Select.Root>
            </Field.Field>
          {/if}
          {#if ws.activeTab === 'interactions'}<Field.Field>
              <Field.FieldLabel for="observation-status">{m.common_status()}</Field.FieldLabel><Select.Root
                type="single"
                bind:value={() => ws.statusFilter, (value: string) => ws.setStatusFilter(value)}>
                <Select.Trigger id="observation-status" class="w-full">
                  {ws.statusFilter === 'all' ? m.observation_all() : observationStatusLabel(ws.statusFilter)}
                </Select.Trigger><Select.Content>
                  <Select.Group>
                    {#each ['all', 'running', 'waiting_client', 'completed', 'interrupted'] as status (status)}<Select.Item
                        value={status}>
                        {status === 'all' ? m.observation_all() : observationStatusLabel(status)}
                      </Select.Item>{/each}
                  </Select.Group>
                </Select.Content>
              </Select.Root>
            </Field.Field>
            <Field.Field>
              <Field.FieldLabel for="observation-min-runs" hint={m.observation_min_runs_hint()}>
                {m.observation_min_runs()}
              </Field.FieldLabel>
              <div class="flex items-center gap-3">
                <Slider
                  id="observation-min-runs"
                  bind:value={() => ws.minRunStop, (value: number) => ws.setMinRunStop(value)}
                  min={0}
                  max={OBSERVATION_MIN_RUN_STOPS.length - 1}
                  step={1}
                  class="flex-1"
                  aria-label={m.observation_min_runs()} />
                <span class="font-technical w-14 shrink-0 text-right text-sm tabular-nums" aria-live="polite">
                  {ws.minRunsFilter > 1 ? ws.minRunsFilter : m.observation_all()}
                </span>
              </div>
            </Field.Field>
          {/if}
        </Field.FieldGroup>
      {:else}
        <Field.FieldGroup>
          <Field.Field>
            <Field.FieldLabel for="observation-domain">{m.observation_platform_error_domain()}</Field.FieldLabel>
            <Select.Root
              type="single"
              value={draftDomain}
              onValueChange={(value: string) => (draftDomain = value || 'all')}>
              <Select.Trigger id="observation-domain" class="w-full">
                {platformErrorDomainLabel(draftDomain)}
              </Select.Trigger>
              <Select.Content portalProps={{ to: inspectorLayout.portalTarget }}>
                <Select.Group>
                  {#each PLATFORM_ERROR_DOMAINS as domain (domain)}
                    <Select.Item value={domain}>{platformErrorDomainLabel(domain)}</Select.Item>
                  {/each}
                </Select.Group>
              </Select.Content>
            </Select.Root>
          </Field.Field>
          {#if draftSubject}
            <Field.Field>
              <span class="font-technical text-xs wrap-anywhere">
                {m.observation_platform_error_subject_filter({ subject: draftSubject })}
              </span>
              <Button variant="outline" onclick={() => (draftSubject = null)}>
                {m.observation_platform_error_clear_subject_filter()}
              </Button>
            </Field.Field>
          {/if}
        </Field.FieldGroup>
      {/if}
    </div>
    <Sheet.Footer>
      <Button variant="ghost" onclick={clearFilters}>{m.observation_clear_filters()}</Button>
      <Button onclick={applyFilters}>{m.observation_apply_filters()}</Button>
    </Sheet.Footer>
  </Sheet.Content>
</Sheet.Root>

{#if !projectId}<ClearHistoryDialog
    bind:open={clearOpen}
    onCleared={(result: ClearHistoryResult) => {
      clearResult = result
      return ws.refreshData()
    }} />{/if}

<style>
.observation-workspace {
  position: relative;
  display: flex;
  flex: 1;
  flex-direction: column;
  min-height: 0;
  overflow: hidden;
  border-radius: var(--radius-lg);
  background: var(--background);
  container: observation / inline-size;
}
/* 壳层已遮罩壁纸，画布和列表只叠一层底色；原生全屏和窗口内全屏都用实色。 */
:global(html[data-background]:not([data-background='none']))
  .observation-workspace:not(.workspace-fullscreen, :fullscreen) {
  background: color-mix(in oklab, var(--background) 24%, transparent);
  --xy-background-color: transparent;
  --observation-tabs: color-mix(in oklab, var(--muted) 68%, transparent);
  @supports (backdrop-filter: blur(12px)) {
    --observation-header-opacity: 78%;
    --observation-header-filter: blur(12px);
  }
}
.workspace-toolbar {
  display: flex;
  min-width: 0;
  flex-shrink: 0;
  min-height: 3rem;
  align-items: center;
  justify-content: space-between;
  gap: 0.75rem;
  flex-wrap: wrap;
  border-bottom: 1px solid var(--border);
  padding: 0.5rem 0.75rem;
}
.toolbar-tabs {
  display: flex;
  min-width: 0;
  max-width: 100%;
  flex-wrap: wrap;
  align-items: center;
  gap: 0.5rem 0.75rem;
}
.toolbar-tabs :global([data-slot='tabs-list']) {
  background-color: var(--observation-tabs, var(--muted));
}
.observation-workspace.workspace-fullscreen,
.observation-workspace:fullscreen {
  position: fixed;
  inset: 0;
  z-index: 40;
  width: 100%;
  height: 100dvh;
  min-height: 0;
  border: 0;
  border-radius: 0;
}
.canvas-stage {
  position: relative;
  display: flex;
  flex: 1;
  min-height: 0;
  overflow: hidden;
}
.canvas-host {
  position: relative;
  flex: 1;
  min-width: 0;
  z-index: 0;
}
/* 空态保留画布尺寸和视口；XYFlow 节点自设 visibility，需整层隐藏。 */
.canvas-host[inert] {
  opacity: 0;
}
.canvas-refresh-error {
  position: absolute;
  z-index: 10;
  top: 0;
  right: 0;
  left: 0;
}
.stage-state {
  display: grid;
  height: 100%;
  place-items: center;
  gap: 0.75rem;
  padding: 2rem;
  text-align: center;
  color: var(--muted-foreground);
  /* Windows Chromium 会在非滚动容器上残留 scrollbar-button 残影；此处无滚动语义，显式关闭 */
  scrollbar-width: none;
}
/* 覆盖常驻画布；低于检查器（z-index: 5）与刷新错误条（z-index: 10） */
.stage-state-overlay {
  position: absolute;
  inset: 0;
  z-index: 2;
}
.error-list-view {
  display: flex;
  flex: 1;
  min-height: 0;
}
.error-results {
  min-width: 0;
  display: flex;
  flex: 1;
  flex-direction: column;
  min-height: 0;
  overflow: hidden;
}
/* 三类错误列表共用工作区外角；只处理结果表，不影响详情中的表格。 */
.error-list-view :global(.desktop-table [data-slot='data-table-viewport']) {
  --data-table-header-background: color-mix(in oklab, var(--muted) 45%, var(--background));
  border: 0;
  border-radius: 0;
}
.error-list-view :global(.desktop-table [data-slot='table-container']),
.error-list-view :global(.mobile-list) {
  border-radius: 0;
}
/* 只在吸顶表头合成一次底色，避免滚动时透出行文字或每个单元格重复叠色。 */
.error-list-view :global(.desktop-table [data-slot='table-header']) {
  background-color: color-mix(
    in oklab,
    var(--data-table-header-background) var(--observation-header-opacity, 100%),
    transparent
  );
  backdrop-filter: var(--observation-header-filter, none);
  box-shadow: 0 1px 0 var(--border);
}
.error-list-view :global(.desktop-table [data-slot='table-head']) {
  background-color: transparent;
}
.error-list-view :global(.desktop-table :is(th, td):first-child) {
  padding-inline-start: 0.75rem;
}
.error-list-view :global(.desktop-table :is(th, td):last-child) {
  padding-inline-end: 0.75rem;
}
.canvas-stage[hidden],
.error-list-view[hidden] {
  display: none;
}
.error-list-view :global(:is(li, tr):has(button[aria-current='true'][data-observation-key])) {
  background: var(--accent);
}
.error-results > .border-t {
  flex-shrink: 0;
}
.error-results > .stage-state {
  flex: 1;
  min-height: 0;
  overflow-y: auto;
}
:global(.logs-page .route-page-header) {
  align-items: center;
  column-gap: 0.75rem;
}
/* 定位和筛选作为一组换行；有余量时筛选仍靠右。 */
:global(.logs-page .route-page-header > div):has(> .filter-actions) {
  flex-grow: 1;
  width: auto;
}
@container shell-content (width < 36rem) {
  :global(.logs-page.route-page) {
    gap: 1rem;
  }
}
@container route-page (width < 36rem) {
  :global(.logs-page.route-page .route-page-header) {
    flex-direction: row;
    gap: 0.5rem;
    padding-top: 0.25rem;
  }
  :global(.logs-page .route-page-header [data-slot='select-trigger']),
  .filter-actions :global(button:first-child) {
    padding-inline: 0.5rem;
  }
}
@container observation (width < 48rem) {
  .workspace-toolbar {
    gap: 0.5rem;
    align-items: stretch;
    flex-direction: column;
  }
}
@container observation (width < 34rem) {
  .workspace-toolbar {
    padding-inline: 0;
  }
  .workspace-toolbar :global(.window-controls > [data-slot='select-trigger']) {
    flex: 1 1 0;
  }
  .workspace-toolbar :global(.window-controls > [data-slot='button']) {
    padding-inline: 0.375rem;
    min-height: 2rem;
  }
  .workspace-toolbar :global(.range-label) {
    text-wrap: balance;
  }
  .toolbar-tabs :global([data-slot='tabs']) {
    width: 100%;
    min-width: 0;
  }
  .toolbar-tabs :global([data-slot='tabs-list']) {
    display: grid;
    width: 100%;
    grid-auto-flow: column;
    grid-auto-columns: 1fr;
    align-items: stretch;
  }
  .toolbar-tabs :global([data-slot='tabs-trigger']) {
    min-height: 2rem;
    padding-inline: 0.25rem;
    word-break: keep-all;
    overflow-wrap: break-word;
  }
}
</style>
