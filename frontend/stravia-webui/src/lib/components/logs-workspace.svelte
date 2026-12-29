<script lang="ts">
import * as m from '#lib/paraglide/messages.js'
import { onMount, tick, untrack } from 'svelte'
import { afterNavigate, beforeNavigate, snapshot } from '$app/navigation'
import { page } from '$app/state'
import InteractionChainName from './interaction-chain-name.svelte'
import { formatLogTime } from '#lib/format.js'
import { interactionDisplayStatus, navigationOrder } from '#lib/observation-chain-visibility.js'
import { createQuery, useQueryClient } from '@tanstack/svelte-query'
import MaximizeIcon from '@lucide/svelte/icons/maximize'
import MinimizeIcon from '@lucide/svelte/icons/minimize'
import MoreHorizontalIcon from '@lucide/svelte/icons/more-horizontal'
import RefreshCwIcon from '@lucide/svelte/icons/refresh-cw'
import SlidersHorizontalIcon from '@lucide/svelte/icons/sliders-horizontal'
import { toast } from 'svelte-sonner'

import { admin, capabilitiesQueryOptions } from '#lib/admin-client.js'
import ExtensionSlot from '#lib/components/extension-slot.svelte'
import { createObservationSession, type ObservationViewportHandle } from '#lib/observation-session.svelte.js'
import type { ObservationFilters as AppliedFilters } from '#lib/observation-workspace.js'
import { localizeBackendErrorMessage } from '#lib/backend-error.js'
import { experimentalFeatures } from '#lib/experimental-features.svelte.js'
import { HIT_HIGHLIGHT_QUERY, HIT_HIGHLIGHT_VALUE } from '#lib/credential-hit-records.js'
import { credentialRulesQuery, customCredentialRulesQuery } from '#lib/credential-protection-queries.js'
import { observationStatusLabel, PLATFORM_ERROR_DOMAINS } from '#lib/observation-labels.js'
import {
  isValidObservationRange,
  OBSERVATION_MIN_RUN_STOPS,
  OBSERVATION_PRESET_MINUTES,
  OBSERVATION_TABS,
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
import type { ClientErrorType, InteractionSummary, UpstreamErrorOutcome } from '#lib/types.js'
import ObservationFilters from '#lib/components/observation-filters.svelte'
import ObservationViewport from '#lib/components/observation-viewport.svelte'
import ObservationDetail from '#lib/components/observation-detail.svelte'
import PageHeader from '@dawnroof/ui/components/page-header'
import RoutePage from '@dawnroof/ui/components/route-page'
import StatusIndicator from '@dawnroof/ui/components/status-indicator'
import TimeWindowControls from '#lib/components/time-window-controls.svelte'
import * as Alert from '#lib/components/ui/alert/index.js'
import type { ClearHistoryResult } from '#lib/types/observation.js'
import ClearHistoryDialog from '#lib/components/clear-history-dialog.svelte'
import { Button } from '#lib/components/ui/button/index.js'
import * as Dialog from '#lib/components/ui/dialog/index.js'
import * as DropdownMenu from '#lib/components/ui/dropdown-menu/index.js'
import * as Field from '#lib/components/ui/field/index.js'
import DateTimePicker from '#lib/components/date-time-picker.svelte'
import { localDateTime, localTimestamp } from '#lib/local-date-time.js'
import * as Select from '#lib/components/ui/select/index.js'
import * as Tabs from '#lib/components/ui/tabs/index.js'

// The project route keys this component by ID. Capture the scope for the lifetime of
// all requests, including deep links without forest filters and later event pages.
let { projectId: routeProject }: { projectId?: string } = $props()
const projectId = untrack(() => routeProject)
const capabilities = createQuery(() => ({ ...capabilitiesQueryOptions(), enabled: !projectId }))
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
let viewport = $state<{ view: ObservationViewportHandle }>()
let filters = $state<{ show(): void }>()
let filterOpen = $state(false)
let filterTrigger = $state<HTMLElement | null>(null)
let clearOpen = $state(false)
let clearResult = $state<ClearHistoryResult>()

const workersEnabled = $derived(experimentalFeatures.isEnabled('workers'))
const workersQuery = createQuery(() => ({
  queryKey: ['workers'],
  queryFn: admin.workers.list,
  enabled: workersEnabled,
}))
const TAB_QUERY_DEFAULTS = { tab: 'interactions' } as const
const FILTER_QUERY_DEFAULTS = { worker: 'all', model: 'all', type: 'all' } as const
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

function applyFilters(filters: AppliedFilters): void {
  void ws.applyFilters(filters)
  void syncQueryParams(
    {
      worker: filters.workerFilter,
      ...(projectId ? { model: filters.modelFilter } : {}),
      ...(projectId || globalErrorWindow ? { type: filters.clientErrorTypeFilter } : {}),
    },
    { defaults: FILTER_QUERY_DEFAULTS },
  )
}

const session = createObservationSession(projectId, () => viewport?.view)
const { ws } = session
const platformPanel = $derived(viewport?.view.platformPanel)
const platformActive = $derived(ws.activeTab === 'platform-errors')
const initialDomain = $derived(parseEnumParam(page.url.searchParams, 'domain', PLATFORM_ERROR_DOMAINS, 'all'))
const initialSubject = $derived(page.url.searchParams.get('subject_id'))
let platformDomain = $derived<string>(initialDomain)
let platformSubject = $derived(initialSubject)
const filterCount = $derived(
  platformActive ? Number(platformDomain !== 'all') + Number(!!platformSubject) : ws.activeFilterCount,
)

// Include one-off requests in a project's first view; the global workspace retains its saved threshold.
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
      if (workspaceStarted) void ws.applyFilters({ workerFilter: urlWorker })
      else ws.restoreState({ workerFilter: urlWorker })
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
    void viewport?.view.canvas?.focusNode(id)
    return
  }
}
const draftStartMs = $derived(localTimestamp(draftStart, true))
const draftEndMs = $derived(localTimestamp(draftEnd, true))
const validDraftRange = $derived(isValidObservationRange(draftStartMs, draftEndMs, session.now))
const newerDisabled = $derived(
  ws.liveWindow || ws.loading || (ws.customRange && ws.windowEnd + ws.durationMs > session.now),
)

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
    if (!snapshotRestored && params.has('type')) {
      ws.restoreState({ clientErrorTypeFilter: parseEnumParam(params, 'type', CLIENT_ERROR_TYPE_FILTERS, 'all') })
    }
    const durationMs = Number(params.get('duration_ms'))
    if (explicitRange) {
      ws.restoreState({ customRange: true, windowStart: start, windowEnd: end })
    } else if (OBSERVATION_PRESET_DURATIONS_MS.includes(durationMs)) {
      ws.restoreState({ customRange: false, durationMs, windowIndex: 0 })
    }
  }
  storageReady = true
  workspaceStarted = true
  session.start()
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
  return () => {
    disposed = true
    document.removeEventListener('click', onDocumentClick, true)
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

function openRange(): void {
  draftStart = localDateTime(ws.windowStart, true)
  draftEnd = localDateTime(ws.windowEnd, true)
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
      <Select.Content class="max-h-[min(60dvh,var(--bits-select-content-available-height))] overscroll-contain">
        {#if locatorOpen}
          <Select.Group>
            {#each ws.canvasRoots.flatMap((root) => root.interactions).sort(navigationOrder) as item (item.id)}
              {@const name = item.first_model_display_name?.trim() || item.first_route_id}
              <Select.Item value={item.id} label={name}>
                <span class="[overflow-wrap:anywhere]">
                  {name}
                  <InteractionChainName {item} name={ws.chainNames.get(item.root_id)} /> · {observationStatusLabel(
                    interactionDisplayStatus(item),
                  )}
                </span>
                <span class="font-technical text-xs text-muted-foreground">{formatLogTime(item.started_at)}</span>
              </Select.Item>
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
    {#if !projectId}
      <ExtensionSlot slot="request-history:actions" capabilities={capabilities.data?.capabilities ?? []} />
    {/if}
    <Button bind:ref={filterTrigger} variant="outline" onclick={() => filters?.show()}>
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

<RoutePage variant="canvas" class="logs-page route-tabbed">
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
    <div class="workspace-toolbar route-tab-bar">
      <div class="toolbar-tabs">
        <Tabs.Root class="min-w-0" value={ws.activeTab} onValueChange={handleTabChange}>
          <Tabs.List variant="line" class="route-tabs">
            <Tabs.Trigger value="interactions">{m.observation_interaction_chains()}</Tabs.Trigger>
            <Tabs.Trigger value="client-errors">{m.observation_client_errors()}</Tabs.Trigger>
            <Tabs.Trigger value="upstream-errors">{m.observation_upstream_errors()}</Tabs.Trigger>
            {#if !projectId}
              <Tabs.Trigger value="platform-errors">{m.observation_platform_errors()}</Tabs.Trigger>
            {/if}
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
        {newerDisabled}
        portalTarget={fullscreen ? workspaceEl : undefined}
        onpreset={(value: string) => void ws.choosePreset(Number(value))}
        onolder={() => void ws.changeWindow(1)}
        onnewer={() => void ws.changeWindow(-1)}
        onrange={openRange}
        trailing={windowTrailing} />
    </div>

    <ObservationViewport
      bind:this={viewport}
      {ws}
      {inspectorLayout}
      {storageReady}
      {platformDomain}
      {platformSubject}
      onfilters={applyFilters}
      oninspect={inspectInteraction}>
      {#snippet detail()}
        <ObservationDetail
          {ws}
          {inspectorLayout}
          {workerNames}
          {credentialHits}
          {clearHighlight}
          {openErrorInteraction}
          downloadBundle={session.downloadBundle} />
      {/snippet}
    </ObservationViewport>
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
          <DateTimePicker
            id="observation-start"
            portalTarget={fullscreen ? workspaceEl : undefined}
            seconds
            required
            bind:value={draftStart}
            aria-invalid={!validDraftRange}
            aria-describedby={validDraftRange ? undefined : 'observation-range-help'} />
        </Field.Field>
        <Field.Field data-invalid={!validDraftRange || undefined}>
          <Field.FieldLabel for="observation-end">{m.observation_end_time()}</Field.FieldLabel>
          <DateTimePicker
            id="observation-end"
            portalTarget={fullscreen ? workspaceEl : undefined}
            seconds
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

<ObservationFilters
  bind:this={filters}
  bind:open={filterOpen}
  {ws}
  {projectId}
  workers={workersQuery.data ?? []}
  {workersEnabled}
  {filterTrigger}
  portalTarget={inspectorLayout.portalTarget}
  bind:platformDomain
  bind:platformSubject
  onfilters={applyFilters} />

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
  @supports (backdrop-filter: blur(12px)) {
    --observation-header-opacity: 78%;
    --observation-header-filter: blur(12px);
  }
}
.workspace-toolbar :global(.window-controls) {
  padding-block: 0.25rem;
}
.toolbar-tabs {
  display: flex;
  min-width: 0;
  max-width: 100%;
  flex-wrap: wrap;
  align-items: center;
  gap: 0.5rem 0.75rem;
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
:global(.logs-page .route-page-header) {
  align-items: center;
  column-gap: 0.75rem;
}
/* 定位和筛选作为一组换行；有余量时筛选仍靠右。 */
:global(.logs-page .route-page-header > div):has(> .filter-actions) {
  flex-grow: 1;
  width: auto;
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
@container observation (width >= 48rem) {
  .workspace-toolbar.route-tab-bar {
    column-gap: 0.75rem;
  }
  .toolbar-tabs {
    align-self: flex-end;
  }
  .workspace-toolbar :global(.window-controls [data-slot='select-trigger']) {
    width: 8rem;
  }
}
@container observation (48rem <= width < 66rem) {
  .toolbar-tabs :global(.route-tabs) {
    column-gap: 1rem;
  }
}
@container observation (width < 48rem) {
  .workspace-toolbar.route-tab-bar {
    align-items: stretch;
    flex-direction: column;
    border-bottom: 0;
  }
  .toolbar-tabs {
    border-bottom: 1px solid var(--border);
  }
}
@container observation (width < 36rem) {
  .toolbar-tabs :global([data-slot='tabs']) {
    width: 100%;
    letter-spacing: -0.025em;
  }
}
</style>
