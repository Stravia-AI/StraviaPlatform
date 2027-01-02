import { chainNames } from '#lib/observation-chain-names.js'
import { SvelteSet } from 'svelte/reactivity'
import {
  ObservationWorkspaceController,
  type ObservationFilters,
  type ObservationWorkspaceApi,
  type ObservationWorkspaceHooks,
  type ObservationWorkspacePersistedState,
  type ObservationWorkspaceSnapshot,
  type ObservationWorkspaceSubscribe,
  type ObservationWorkspaceSubscribeLive,
} from '#lib/observation-workspace.js'
import type {
  ClientErrorDetail,
  ClientErrorSummary,
  ClientErrorType,
  ForestRoot,
  InteractionDetail,
  InteractionSummary,
  LiveContentBlock,
  UpstreamErrorDetail,
  UpstreamErrorOutcome,
  UpstreamErrorSummary,
} from '#lib/types/observation.js'

export {
  isObservationDuration,
  isValidObservationRange,
  OBSERVATION_DEFAULT_MIN_RUN_STOP,
  OBSERVATION_MAX_WINDOW_MS,
  OBSERVATION_MIN_RUN_STOPS,
  OBSERVATION_PRESET_MINUTES,
  OBSERVATION_TABS,
} from '#lib/observation-workspace.js'
export type {
  ObservationTab,
  ObservationWorkspaceApi,
  ObservationWorkspaceHooks,
  ObservationWorkspacePersistedState,
  ObservationWorkspaceSnapshot,
} from '#lib/observation-workspace.js'

/** Shared inspector geometry. Width callbacks use rem; the workspace is measured
 * in CSS pixels. Commit writes the user's preference only after resizing ends. */
export interface ObservationInspectorLayout {
  width: number
  containerWidth: number
  onwidthchange: (width: number) => void
  onwidthcommit: (width: number) => void
  portalTarget?: HTMLElement
}

/**
 * ObservationWorkspaceController 的 Svelte 壳：把推送快照镜像为 $state 字段，
 * 方法逐字透传。编排语义全部在控制器里；这里不新增逻辑。
 */
export class ObservationWorkspace {
  windowStart = $state(0)
  windowEnd = $state(0)
  durationMs = $state(0)
  customRange = $state(false)
  liveWindow = $state(true)
  activeTab = $state('interactions')
  providerFilter = $state('all')
  workerFilter = $state('all')
  modelFilter = $state('all')
  apiKeyFilter = $state('all')
  projectFilter = $state('all')
  statusFilter = $state('all')
  minRunStop = $state(0)
  minRunsFilter = $state(1)
  canvasEpoch = $state(0)
  canvasFiltering = $state(false)
  revealedInteractions = $state.raw<ReadonlySet<string>>(new SvelteSet())
  activeFilterCount = $state(0)
  canvasRoots = $state.raw<ForestRoot[]>([])
  readonly chainNames = $derived(chainNames(this.canvasRoots.map((root) => root.id)))
  latestInteraction = $state.raw<InteractionSummary>()
  selectedPath = $state.raw<Set<string>>(new SvelteSet())
  selectedMigrated = $state.raw<string>()
  migratedRoots = $state.raw<ReadonlySet<string>>(new SvelteSet())
  selectedInteraction = $state.raw<InteractionSummary>()
  interactionDetail = $state.raw<InteractionDetail>()
  detailLoading = $state(false)
  olderLoading = $state(false)
  selectedLiveBlocks = $state.raw<LiveContentBlock[]>([])
  liveContentEpoch = $state(0)
  selectedLiveActive = $state(false)
  liveTerminalEpoch = $state(0)
  detailError = $state.raw<unknown>()
  liveGaps = $state.raw<string[]>([])
  liveCapacityGaps = $state.raw<string[]>([])
  streamConnected = $state(false)
  followPaused = $state(false)
  hasNewActivity = $state(false)
  fitProgress = $state.raw<number>()
  loading = $state(true)
  loadingMore = $state(false)
  loadError = $state.raw<unknown>()
  nextCursor = $state.raw<string | null>()
  rootTotal = $state(0)
  clientErrorTypeFilter = $state<ClientErrorType | 'all'>('all')
  selectedClientError = $state.raw<ClientErrorSummary>()
  clientErrorDetail = $state.raw<ClientErrorDetail>()
  clientErrorDetailError = $state.raw<unknown>()
  clientErrorDetailLoading = $state(false)
  clientErrors = $state.raw<ClientErrorSummary[]>([])
  clientErrorTotal = $state(0)
  clientErrorCursor = $state.raw<string | null>()
  clientErrorLoading = $state(false)
  clientErrorAppendFailed = $state(false)
  clientErrorError = $state.raw<unknown>()
  upstreamErrorOutcomeFilter = $state<UpstreamErrorOutcome | 'all'>('all')
  selectedUpstreamError = $state.raw<UpstreamErrorSummary>()
  upstreamErrorDetail = $state.raw<UpstreamErrorDetail>()
  upstreamErrorDetailError = $state.raw<unknown>()
  upstreamErrorDetailLoading = $state(false)
  upstreamErrors = $state.raw<UpstreamErrorSummary[]>([])
  upstreamErrorTotal = $state(0)
  upstreamErrorCursor = $state.raw<string | null>()
  upstreamErrorLoading = $state(false)
  upstreamErrorAppendFailed = $state(false)
  upstreamErrorError = $state.raw<unknown>()

  readonly #controller: ObservationWorkspaceController

  constructor(
    api: ObservationWorkspaceApi,
    subscribe: ObservationWorkspaceSubscribe,
    hooks: ObservationWorkspaceHooks,
    subscribeLive: ObservationWorkspaceSubscribeLive,
  ) {
    this.#controller = new ObservationWorkspaceController({
      api,
      subscribe,
      subscribeLive,
      hooks,
      onSnapshot: (snapshot) => this.#applySnapshot(snapshot),
    })
  }

  start = (): Promise<void> => this.#controller.start()
  captureState = (): ObservationWorkspacePersistedState => this.#controller.captureState()
  restoreState = (state: Partial<ObservationWorkspacePersistedState>): void => this.#controller.restoreState(state)
  dispose = (): void => this.#controller.dispose()
  clearSensitive = (): void => this.#controller.clearSensitive()
  refreshAuthentication = (renewal: Promise<boolean>): Promise<void> => this.#controller.refreshAuthentication(renewal)
  advanceClock = (): void => this.#controller.advanceClock()
  followWindow = (durationMs: number): Promise<void> => this.#controller.followWindow(durationMs)
  applyRange = (startMs: number, endMs: number): Promise<void> => this.#controller.applyRange(startMs, endMs)
  changeWindow = (delta: number): Promise<void> => this.#controller.changeWindow(delta)
  refreshAnchor = (focusId?: string): Promise<void> => this.#controller.refreshAnchor(focusId)
  reloadForest = (): Promise<void> => this.#controller.reloadForest()
  refreshData = (): Promise<void> => this.#controller.refreshData()
  captureFilters = (): ObservationFilters => this.#controller.captureFilters()
  applyFilters = (filters?: Partial<ObservationFilters>): Promise<void> => this.#controller.applyFilters(filters)
  tabChanged = (value: string): Promise<void> => this.#controller.tabChanged(value)
  loadNextRootBatch = (): Promise<void> => this.#controller.loadNextRootBatch()
  fitAll = (): Promise<void> => this.#controller.fitAll()
  selectInteraction = (interaction: InteractionSummary): Promise<void> =>
    this.#controller.selectInteraction(interaction)
  selectClientError = (clientError: ClientErrorSummary): Promise<void> =>
    this.#controller.selectClientError(clientError)
  selectUpstreamError = (upstreamError: UpstreamErrorSummary): Promise<void> =>
    this.#controller.selectUpstreamError(upstreamError)
  deepLinkInteraction = (id: string): Promise<void> => this.#controller.deepLinkInteraction(id)
  closeInspector = (): void => this.#controller.closeInspector()
  loadOlderEvents = (): Promise<void> => this.#controller.loadOlderEvents()
  openClientErrorInteraction = (): Promise<void> => this.#controller.openClientErrorInteraction()
  openUpstreamErrorInteraction = (): Promise<void> => this.#controller.openUpstreamErrorInteraction()
  refreshSelectedDetail = (): Promise<void> => this.#controller.refreshSelectedDetail()
  loadClientErrors = (replace = true): Promise<void> => this.#controller.loadClientErrors(replace)
  loadUpstreamErrors = (replace = true): Promise<void> => this.#controller.loadUpstreamErrors(replace)
  focusActive = (item: InteractionSummary) => this.#controller.focusActive(item)
  pauseFollow = (): void => this.#controller.pauseFollow()
  resumeFollow = (): void => this.#controller.resumeFollow()
  bundleTarget = () => this.#controller.bundleTarget()

  #applySnapshot(snapshot: ObservationWorkspaceSnapshot): void {
    this.windowStart = snapshot.windowStart
    this.windowEnd = snapshot.windowEnd
    this.durationMs = snapshot.durationMs
    this.customRange = snapshot.customRange
    this.liveWindow = snapshot.liveWindow
    this.activeTab = snapshot.activeTab
    this.providerFilter = snapshot.providerFilter
    this.workerFilter = snapshot.workerFilter
    this.modelFilter = snapshot.modelFilter
    this.apiKeyFilter = snapshot.apiKeyFilter
    this.projectFilter = snapshot.projectFilter
    this.statusFilter = snapshot.statusFilter
    this.minRunStop = snapshot.minRunStop
    this.minRunsFilter = snapshot.minRunsFilter
    this.canvasEpoch = snapshot.canvasEpoch
    this.canvasFiltering = snapshot.canvasFiltering
    this.revealedInteractions = snapshot.revealedInteractions
    this.activeFilterCount = snapshot.activeFilterCount
    this.canvasRoots = snapshot.canvasRoots
    this.latestInteraction = snapshot.latestInteraction
    this.selectedPath = snapshot.selectedPath
    this.selectedMigrated = snapshot.selectedMigrated
    this.migratedRoots = snapshot.migratedRoots
    this.selectedInteraction = snapshot.selectedInteraction
    this.interactionDetail = snapshot.interactionDetail
    this.detailLoading = snapshot.detailLoading
    this.olderLoading = snapshot.olderLoading
    this.selectedLiveBlocks = snapshot.selectedLiveBlocks
    this.liveContentEpoch = snapshot.liveContentEpoch
    this.selectedLiveActive = snapshot.selectedLiveActive
    this.liveTerminalEpoch = snapshot.liveTerminalEpoch
    this.detailError = snapshot.detailError
    this.liveGaps = snapshot.liveGaps
    this.liveCapacityGaps = snapshot.liveCapacityGaps
    this.streamConnected = snapshot.streamConnected
    this.followPaused = snapshot.followPaused
    this.hasNewActivity = snapshot.hasNewActivity
    this.fitProgress = snapshot.fitProgress
    this.loading = snapshot.loading
    this.loadingMore = snapshot.loadingMore
    this.loadError = snapshot.loadError
    this.nextCursor = snapshot.nextCursor
    this.rootTotal = snapshot.rootTotal
    this.clientErrorTypeFilter = snapshot.clientErrorTypeFilter
    this.selectedClientError = snapshot.selectedClientError
    this.clientErrorDetail = snapshot.clientErrorDetail
    this.clientErrorDetailError = snapshot.clientErrorDetailError
    this.clientErrorDetailLoading = snapshot.clientErrorDetailLoading
    this.clientErrors = snapshot.clientErrors
    this.clientErrorTotal = snapshot.clientErrorTotal
    this.clientErrorCursor = snapshot.clientErrorCursor
    this.clientErrorLoading = snapshot.clientErrorLoading
    this.clientErrorAppendFailed = snapshot.clientErrorAppendFailed
    this.clientErrorError = snapshot.clientErrorError
    this.upstreamErrorOutcomeFilter = snapshot.upstreamErrorOutcomeFilter
    this.selectedUpstreamError = snapshot.selectedUpstreamError
    this.upstreamErrorDetail = snapshot.upstreamErrorDetail
    this.upstreamErrorDetailError = snapshot.upstreamErrorDetailError
    this.upstreamErrorDetailLoading = snapshot.upstreamErrorDetailLoading
    this.upstreamErrors = snapshot.upstreamErrors
    this.upstreamErrorTotal = snapshot.upstreamErrorTotal
    this.upstreamErrorCursor = snapshot.upstreamErrorCursor
    this.upstreamErrorLoading = snapshot.upstreamErrorLoading
    this.upstreamErrorAppendFailed = snapshot.upstreamErrorAppendFailed
    this.upstreamErrorError = snapshot.upstreamErrorError
  }
}
